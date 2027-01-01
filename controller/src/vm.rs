//! One Firecracker microVM inside a jailer chroot: cold boot, snapshot, restore.
//!
//! All paths Firecracker sees are fixed names at the root of its chroot, so a
//! snapshot taken in one jail loads unchanged in any other.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use hyper_util::rt::TokioIo;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::process::{Child, Command};
use tokio::sync::mpsc;

use crate::config::Global;
use crate::net;
use crate::numa::Place;
use crate::sys::run;

pub const BOOT_ARGS: &str =
    "console=ttyS0 reboot=k panic=1 pci=off quiet loglevel=1 root=/dev/vda ro apparmor=0 init=/sbin/mvos-init";
const MAX_LINE: usize = 16 * 1024;
const MAX_LOG: u64 = 4 * 1024 * 1024;

/// Messages a guest writes to its serial console. They come from untrusted code
/// and are hints only; job results are always checked with the CI platform.
#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(tag = "event", rename_all = "kebab-case")]
pub enum GuestEvent {
    Ready,
    JobStarted {
        #[serde(default)]
        run_id: Option<String>,
    },
    Exit {
        code: i32,
    },
}

pub fn parse_console_line(line: &str) -> Option<GuestEvent> {
    let at = line.find("@@mvos ")?;
    serde_json::from_str(line[at + 7..].trim()).ok()
}

#[derive(Debug, Clone, Copy)]
pub struct Size {
    pub vcpus: u8,
    pub memory_mib: u32,
    /// Show the guest the CPU's virtualisation extensions.
    pub nested: bool,
}

/// CPUID bits a guest must not see unless it may run VMs: VMX on Intel, SVM on
/// AMD. KVM refuses the instructions to a guest without the bit, so this holds
/// even where the host has nested KVM on. Both leaves exist on either vendor.
fn hide_virtualization() -> Value {
    let clear = |leaf: &str, bitmap: &str| json!({"leaf": leaf, "subleaf": "0x0", "flags": 0, "modifiers": [{"register": "ecx", "bitmap": bitmap}]});
    json!({"cpuid_modifiers": [clear("0x1", "0b0xxxxx"), clear("0x80000001", "0b0xx")]})
}

/// Files placed in the chroot before Firecracker starts.
pub struct Disks<'a> {
    /// Writable scratch image copied into the jail (discarded with it).
    pub scratch: &'a Path,
    /// Persistent image shared into the jail (builders only).
    pub cache: Option<&'a Path>,
    /// Memory and device state to restore.
    pub snapshot: Option<(&'a Path, &'a Path)>,
}

pub struct Vm {
    pub slot: u32,
    jail: PathBuf,
    root: PathBuf,
    pub child: Child,
    cgroups: bool,
    pub events: mpsc::Receiver<GuestEvent>,
}

impl Vm {
    /// Set up the network and jail for `slot` and start an idle Firecracker process,
    /// at `place` if there is one.
    pub async fn spawn(
        g: &Global,
        slot: u32,
        size: Size,
        disks: Disks<'_>,
        builder: bool,
        place: Option<&Place>,
    ) -> Result<Vm> {
        let uid = g.uid_base + slot;
        let id = format!("s{slot}");
        let base = g.state_dir.join("jail");
        let jail = base.join("firecracker").join(&id);
        let root = jail.join("root");
        remove_dir(&jail).await?;
        tokio::fs::create_dir_all(&root).await?;

        let images = g.state_dir.join("images");
        link(&images.join("vmlinux"), &root.join("vmlinux")).await?;
        link(&images.join("rootfs.ext4"), &root.join("rootfs.ext4")).await?;
        copy_sparse(disks.scratch, &root.join("scratch.ext4")).await?;
        chown(&root.join("scratch.ext4"), uid).await?;
        if let Some(cache) = disks.cache {
            chown(cache, uid).await?;
            link(cache, &root.join("cache.ext4")).await?;
        }
        if let Some((mem, state)) = disks.snapshot {
            link(mem, &root.join("mem")).await?;
            link(state, &root.join("vmstate")).await?;
        }

        net::setup(slot, uid, builder).await?;

        let uid_s = uid.to_string();
        let mut cmd = Command::new(&g.jailer);
        cmd.args(["--id", &id, "--uid", &uid_s, "--gid", &uid_s])
            .arg("--exec-file")
            .arg(&g.firecracker)
            .arg("--chroot-base-dir")
            .arg(&base)
            .args(["--netns", &format!("/run/netns/{}", net::netns(slot))]);
        if g.cgroups {
            // Guest RAM plus room for the VMM itself.
            let mem = (size.memory_mib as u64 + 256) * 1024 * 1024;
            cmd.args(["--cgroup-version", "2", "--parent-cgroup", "mvos"])
                .args(["--cgroup", &format!("cpu.max={} 100000", size.vcpus as u64 * 100_000)])
                .args(["--cgroup", &format!("memory.max={mem}")]);
            if let Some(p) = place {
                cmd.args(["--cgroup", &format!("cpuset.cpus={}", p.cpus)]);
            }
        }
        let mut child = cmd
            .args(["--", "--api-sock", "/api.sock"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .context("starting jailer")?;

        let (tx, events) = mpsc::channel(16);
        let log = g.state_dir.join("logs").join(format!("{id}.log"));
        let _ = tokio::fs::remove_file(&log).await;
        if let Some(out) = child.stdout.take() {
            tokio::spawn(pump(out, log.clone(), Some(tx)));
        }
        if let Some(err) = child.stderr.take() {
            tokio::spawn(pump(err, log.with_extension("err"), None));
        }
        let mut vm = Vm { slot, jail, root, child, cgroups: g.cgroups, events };
        vm.wait_api().await?;
        Ok(vm)
    }

    async fn wait_api(&mut self) -> Result<()> {
        let sock = self.root.join("api.sock");
        for _ in 0..1000 {
            if UnixStream::connect(&sock).await.is_ok() {
                return Ok(());
            }
            if let Some(status) = self.child.try_wait()? {
                bail!("firecracker exited during startup: {status}");
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        bail!("firecracker API did not come up")
    }

    pub async fn api(&self, method: &str, path: &str, body: Value) -> Result<()> {
        let stream = UnixStream::connect(self.root.join("api.sock")).await?;
        let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream)).await?;
        tokio::spawn(conn);
        let request = hyper::Request::builder()
            .method(method)
            .uri(path)
            .header("host", "localhost")
            .header("content-type", "application/json")
            .body(Full::new(Bytes::from(body.to_string())))?;
        // Snapshot creation writes all guest memory, so allow for slow disks.
        let response = tokio::time::timeout(Duration::from_secs(300), sender.send_request(request))
            .await
            .with_context(|| format!("{method} {path} timed out"))??;
        let status = response.status();
        let text = response.into_body().collect().await?.to_bytes();
        ensure!(status.is_success(), "{method} {path}: {status} {}", String::from_utf8_lossy(&text));
        Ok(())
    }

    pub async fn boot(&self, size: Size, with_cache: bool, free_page_reporting: bool) -> Result<()> {
        // Only the builder has a cache disk. It tells the guest to skip what only jobs need.
        let boot_args = if with_cache { format!("{BOOT_ARGS} mvos.builder") } else { BOOT_ARGS.to_string() };
        self.api("PUT", "/boot-source", json!({"kernel_image_path": "/vmlinux", "boot_args": boot_args})).await?;
        let mut drives = vec![("rootfs", "/rootfs.ext4", true, true), ("scratch", "/scratch.ext4", false, false)];
        if with_cache {
            drives.push(("cache", "/cache.ext4", false, false));
        }
        for (id, path, is_root, read_only) in drives {
            self.api(
                "PUT",
                &format!("/drives/{id}"),
                json!({"drive_id": id, "path_on_host": path, "is_root_device": is_root, "is_read_only": read_only}),
            )
            .await?;
        }
        self.api(
            "PUT",
            "/network-interfaces/eth0",
            json!({"iface_id": "eth0", "host_dev_name": "tap0", "guest_mac": net::GUEST_MAC}),
        )
        .await?;
        self.api("PUT", "/mmds/config", json!({"version": "V2", "network_interfaces": ["eth0"]})).await?;
        self.api("PUT", "/entropy", json!({})).await?;
        self.api("PUT", "/machine-config", json!({"vcpu_count": size.vcpus, "mem_size_mib": size.memory_mib})).await?;
        if !size.nested {
            self.api("PUT", "/cpu-config", hide_virtualization()).await?;
        }
        if free_page_reporting {
            // A balloon that never inflates: the guest reports free pages and Firecracker drops them.
            self.api("PUT", "/balloon", json!({"amount_mib": 0, "deflate_on_oom": true, "free_page_reporting": true}))
                .await?;
        }
        self.api("PUT", "/actions", json!({"action_type": "InstanceStart"})).await
    }

    /// Load the snapshot linked into this jail and resume it.
    pub async fn restore(&self) -> Result<()> {
        self.api(
            "PUT",
            "/snapshot/load",
            json!({"snapshot_path": "/vmstate", "mem_backend": {"backend_type": "File", "backend_path": "/mem"}, "resume_vm": true}),
        )
        .await
    }

    pub async fn put_metadata(&self, data: &Value) -> Result<()> {
        self.api("PUT", "/mmds", json!({ "mvos": data })).await
    }

    /// Pause and write memory, device state and the matching scratch disk to `dir`.
    pub async fn snapshot(&self, dir: &Path) -> Result<()> {
        self.api("PATCH", "/vm", json!({"state": "Paused"})).await?;
        self.api(
            "PUT",
            "/snapshot/create",
            json!({"snapshot_type": "Full", "snapshot_path": "/vmstate", "mem_file_path": "/mem"}),
        )
        .await?;
        copy_sparse(&self.root.join("scratch.ext4"), &dir.join("scratch.ext4")).await?;
        for name in ["mem", "vmstate"] {
            tokio::fs::rename(self.root.join(name), dir.join(name)).await?;
            chown(&dir.join(name), 0).await?;
        }
        // Zero pages take no disk space; harmless if the tool is missing.
        let _ = run("fallocate", &["--dig-holes", path_str(&dir.join("mem"))?]).await;
        for name in ["mem", "vmstate", "scratch.ext4"] {
            set_mode(&dir.join(name), 0o444).await?;
        }
        Ok(())
    }

    /// Kill the VM and discard everything it wrote.
    pub async fn destroy(mut self) {
        let _ = self.child.kill().await;
        net::teardown(self.slot).await;
        if let Err(e) = remove_dir(&self.jail).await {
            tracing::warn!(slot = self.slot, "removing jail: {e:#}");
        }
        if self.cgroups {
            let _ = tokio::fs::remove_dir(format!("/sys/fs/cgroup/mvos/s{}", self.slot)).await;
        }
    }
}

/// Copy guest output to a size-capped log and forward protocol messages.
async fn pump(mut reader: impl AsyncRead + Unpin, log: PathBuf, events: Option<mpsc::Sender<GuestEvent>>) {
    let mut file = tokio::fs::File::create(&log).await.ok();
    let mut written = 0u64;
    let mut line = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let n = match reader.read(&mut chunk).await {
            Ok(0) | Err(_) => return,
            Ok(n) => n,
        };
        if let Some(f) = file.as_mut()
            && written < MAX_LOG
        {
            written += n as u64;
            let _ = f.write_all(&chunk[..n]).await;
        }
        for &b in &chunk[..n] {
            if b == b'\n' {
                if let Some(tx) = &events
                    && let Some(event) = parse_console_line(&String::from_utf8_lossy(&line))
                {
                    // Never block on a chatty guest.
                    let _ = tx.try_send(event);
                }
                line.clear();
            } else if line.len() < MAX_LINE {
                line.push(b);
            }
        }
    }
}

pub fn path_str(p: &Path) -> Result<&str> {
    p.to_str().with_context(|| format!("non UTF-8 path {}", p.display()))
}

pub async fn copy_sparse(from: &Path, to: &Path) -> Result<()> {
    run("cp", &["--sparse=always", "--reflink=auto", path_str(from)?, path_str(to)?]).await?;
    set_mode(to, 0o600).await
}

async fn link(from: &Path, to: &Path) -> Result<()> {
    tokio::fs::hard_link(from, to).await.with_context(|| format!("linking {} into the jail", from.display()))
}

async fn set_mode(p: &Path, mode: u32) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    tokio::fs::set_permissions(p, std::fs::Permissions::from_mode(mode)).await?;
    Ok(())
}

async fn chown(p: &Path, uid: u32) -> Result<()> {
    std::os::unix::fs::chown(p, Some(uid), Some(uid)).with_context(|| format!("chown {}", p.display()))
}

pub async fn remove_dir(p: &Path) -> Result<()> {
    match tokio::fs::remove_dir_all(p).await {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_console_protocol() {
        assert_eq!(parse_console_line("@@mvos {\"event\":\"ready\"}\r"), Some(GuestEvent::Ready));
        assert_eq!(
            parse_console_line("[ 1.0] noise @@mvos {\"event\":\"exit\",\"code\":3}"),
            Some(GuestEvent::Exit { code: 3 })
        );
        assert_eq!(
            parse_console_line("@@mvos {\"event\":\"job-started\",\"run_id\":\"42\"}"),
            Some(GuestEvent::JobStarted { run_id: Some("42".into()) })
        );
        assert_eq!(parse_console_line("@@mvos not json"), None);
        assert_eq!(parse_console_line("hello"), None);
    }
}
