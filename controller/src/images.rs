//! Shared read-only images, blank scratch disks and golden snapshots.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};

use crate::config::{Global, Pool};
use crate::sys::run;
use crate::vm::{self, Disks, GuestEvent, Size, Vm, path_str};

/// Everything that must match for a snapshot to be reusable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Flavor {
    pub vcpus: u8,
    pub memory_mib: u32,
    pub disk_gib: u32,
    pub nested: bool,
}

impl Flavor {
    pub fn of(p: &Pool) -> Self {
        Self { vcpus: p.vcpus, memory_mib: p.memory_mib, disk_gib: p.disk_gib, nested: p.nested_virtualization }
    }

    pub fn size(&self) -> Size {
        Size { vcpus: self.vcpus, memory_mib: self.memory_mib, nested: self.nested }
    }
}

pub struct Images {
    g: Global,
    /// Hash over kernel, root filesystem, VMM binary, host kernel and CPU.
    fingerprint: String,
    /// Held while a blank disk is made, as several VMs may want the same one.
    blank: tokio::sync::Mutex<()>,
}

fn hash_file(path: &Path, into: &mut Sha256) -> Result<()> {
    use std::io::Read;
    let mut file = std::fs::File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            return Ok(());
        }
        into.update(&buf[..n]);
    }
}

/// The parts of `/proc/cpuinfo` a snapshot depends on: a restored vCPU keeps the
/// CPUID it was taken with, so another CPU type needs a new snapshot. The first
/// processor speaks for all; clock speed and the like change by themselves.
fn cpu_identity(cpuinfo: &str) -> String {
    const KEYS: [&str; 7] = ["vendor_id", "cpu family", "model", "model name", "stepping", "microcode", "flags"];
    cpuinfo
        .lines()
        .take_while(|line| !line.trim().is_empty())
        .filter(|line| KEYS.contains(&line.split(':').next().unwrap_or_default().trim_end()))
        .map(|line| format!("{line}\n"))
        .collect()
}

impl Images {
    /// Copy kernel and rootfs into the state directory (hard links into jails
    /// need one filesystem) and fingerprint them.
    pub async fn prepare(g: &Global) -> Result<Images> {
        for dir in ["images", "snapshots", "jail", "logs", "cache", "certs", "work"] {
            tokio::fs::create_dir_all(g.state_dir.join(dir)).await?;
        }
        let mut hash = Sha256::new();
        for (source, name) in [(&g.kernel, "vmlinux"), (&g.rootfs, "rootfs.ext4")] {
            let dest = g.state_dir.join("images").join(name);
            let tmp = dest.with_extension("new");
            let _ = tokio::fs::remove_file(&tmp).await;
            vm::copy_sparse(source, &tmp).await?;
            use std::os::unix::fs::PermissionsExt;
            tokio::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o444)).await?;
            // Renaming leaves jails that still hold the old inode untouched.
            tokio::fs::rename(&tmp, &dest).await?;
            hash_file(&dest, &mut hash)?;
        }
        hash_file(&g.firecracker, &mut hash)?;
        hash.update(run("uname", &["-r"]).await?);
        let cpuinfo = tokio::fs::read_to_string("/proc/cpuinfo").await.context("reading /proc/cpuinfo")?;
        hash.update(cpu_identity(&cpuinfo));
        hash.update(vm::BOOT_ARGS);
        Ok(Images { g: g.clone(), fingerprint: hex::encode(hash.finalize()), blank: Default::default() })
    }

    /// For tests that start no VM.
    #[cfg(test)]
    pub fn none(g: &Global) -> Images {
        Images { g: g.clone(), fingerprint: String::new(), blank: Default::default() }
    }

    pub async fn blank_disk(&self, gib: u32) -> Result<PathBuf> {
        let _guard = self.blank.lock().await;
        let path = self.g.state_dir.join("images").join(format!("scratch-{gib}g.ext4"));
        if !path.exists() {
            let tmp = path.with_extension("new");
            make_ext4(&tmp, gib).await?;
            tokio::fs::rename(&tmp, &path).await?;
        }
        Ok(path)
    }

    pub fn snapshot_dir(&self, flavor: Flavor) -> PathBuf {
        let key = Sha256::digest(format!("{}/{flavor:?}", self.fingerprint));
        self.g.state_dir.join("snapshots").join(&hex::encode(key)[..16])
    }

    /// Delete snapshots of other releases, other hardware or pools that are gone.
    pub async fn remove_other_snapshots(&self, used: &[PathBuf]) -> Result<()> {
        let mut entries = tokio::fs::read_dir(self.g.state_dir.join("snapshots")).await?;
        while let Some(entry) = entries.next_entry().await? {
            if !used.contains(&entry.path()) {
                tracing::info!("removing unused snapshot {}", entry.path().display());
                vm::remove_dir(&entry.path()).await?;
            }
        }
        Ok(())
    }

    pub fn is_baked(&self, flavor: Flavor) -> bool {
        self.snapshot_dir(flavor).join("vmstate").exists()
    }

    /// Cold boot one VM to the point where the guest agent waits for its
    /// metadata, and snapshot it. No credential exists at that point.
    pub async fn bake(&self, flavor: Flavor, slot: u32) -> Result<()> {
        if self.is_baked(flavor) {
            return Ok(());
        }
        let dir = self.snapshot_dir(flavor);
        tracing::info!(?flavor, "baking snapshot");
        let tmp = dir.with_extension("new");
        vm::remove_dir(&tmp).await?;
        tokio::fs::create_dir_all(&tmp).await?;
        let blank = self.blank_disk(flavor.disk_gib).await?;
        let disks = Disks { scratch: &blank, cache: None, snapshot: None };
        let mut vm = Vm::spawn(&self.g, slot, flavor.size(), disks, false, None).await?;
        let result = async {
            vm.boot(flavor.size(), false, false).await?;
            wait_ready(&mut vm, Duration::from_secs(self.g.start_timeout_seconds)).await?;
            // Let the guest settle: VMGenID needs a fully booted kernel.
            tokio::time::sleep(Duration::from_secs(2)).await;
            vm.snapshot(&tmp).await
        }
        .await;
        vm.destroy().await;
        // Where the guest spent its start-up, for slow or stuck hosts.
        let log = self.g.state_dir.join("logs").join(format!("s{slot}.log"));
        for line in std::fs::read_to_string(log).unwrap_or_default().lines().filter(|l| l.starts_with("warm-up:")) {
            tracing::info!("{}", line.trim_end());
        }
        result.with_context(|| format!("baking {flavor:?} (see {})", self.g.state_dir.join("logs").display()))?;
        vm::remove_dir(&dir).await?;
        tokio::fs::rename(&tmp, &dir).await?;
        Ok(())
    }
}

pub async fn wait_ready(vm: &mut Vm, limit: Duration) -> Result<()> {
    let ready = tokio::time::timeout(limit, async {
        while let Some(event) = vm.events.recv().await {
            if event == GuestEvent::Ready {
                return true;
            }
        }
        false
    })
    .await
    .context("guest did not become ready in time")?;
    ensure!(ready, "VM stopped before the guest became ready");
    Ok(())
}

pub async fn make_ext4(path: &Path, gib: u32) -> Result<()> {
    let _ = tokio::fs::remove_file(path).await;
    let file = tokio::fs::File::create(path).await?;
    file.set_len(gib as u64 * 1024 * 1024 * 1024).await?;
    drop(file);
    run("mkfs.ext4", &["-q", "-F", "-E", "lazy_itable_init=1", path_str(path)?]).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cpu_identity_follows_the_cpu_not_its_clock() {
        let cpu = "processor\t: 0\nvendor_id\t: GenuineIntel\nmodel\t\t: 62\nmicrocode\t: 0x42e\n\
                   cpu MHz\t\t: 2200.000\nflags\t\t: fpu vmx\nbogomips\t: 4399.99\n\nprocessor\t: 1\nflags\t\t: other\n";
        let id = cpu_identity(cpu);
        assert_eq!(id, cpu_identity(&cpu.replace("2200.000", "3300.000").replace("4399.99", "4400.00")));
        for (old, new) in [("fpu vmx", "fpu"), ("0x42e", "0x42f"), (": 62", ": 63")] {
            assert_ne!(id, cpu_identity(&cpu.replace(old, new)), "{old} -> {new}");
        }
        assert!(!id.contains("other"));
    }
}
