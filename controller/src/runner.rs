//! The life of one runner VM (restore, register, one job, discard) and of one
//! builder VM.

use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde_json::{Value, json};
use tokio::sync::{mpsc, watch};

use crate::certs::{self, Bundle};
use crate::config::{Config, ProviderKind, RestoreMode};
use crate::images::{self, Flavor, Images};
use crate::net;
use crate::numa::Place;
use crate::provider::{Client, Credential};
use crate::storage::Store;
use crate::sys::unix_now;
use crate::vm::{Disks, GuestEvent, Size, Vm};

/// How often a waiting runner gets fresh S3 credentials.
const REFRESH: Duration = Duration::from_secs(3600);

pub struct Shared {
    pub cfg: Config,
    pub images: Arc<Images>,
    /// One per repo.
    pub clients: Vec<Arc<Client>>,
    pub store: Option<Arc<Store>>,
    pub host_id: String,
    /// One per repo, for as long as it is there: its certificates name the address.
    pub builder_slots: Vec<u32>,
    pub bake_slot: u32,
}

impl Shared {
    pub fn builder_slot(&self, repo: usize) -> u32 {
        self.builder_slots[repo]
    }

    /// Whether this slot is not for runners.
    pub fn reserves(&self, slot: u32) -> bool {
        slot == self.bake_slot || self.builder_slots.contains(&slot)
    }

    pub fn flavor(&self, repo: usize, pool: usize) -> Flavor {
        Flavor::of(&self.cfg.repos[repo].pools[pool])
    }

    fn certs(&self, repo: usize) -> Result<Bundle> {
        let r = &self.cfg.repos[repo];
        let path = self.cfg.global.state_dir.join("certs").join(format!("{}.json", r.slug()));
        certs::load_or_create(&path, &r.name, net::addrs(self.builder_slot(repo)).1.into())
    }
}

/// What the manager tells a running task.
#[derive(Debug, Clone, Copy, Default)]
pub struct Control {
    pub busy: bool,
    pub stop: bool,
}

#[derive(Debug)]
pub enum Update {
    /// The guest says it picked up a job.
    Busy { slot: u32 },
    /// The VM is gone and its slot is free. `failed` means it never did useful work.
    Done { slot: u32, failed: bool },
}

pub struct RunnerSpec {
    pub slot: u32,
    pub repo: usize,
    pub pool: usize,
    pub name: String,
    /// The platform's id of the runner, set as soon as it has one.
    pub provider_id: Arc<OnceLock<u64>>,
    /// Anywhere if there is none.
    pub place: Option<Place>,
}

struct Outcome {
    exit_code: Option<i32>,
    run_id: Option<String>,
    timed_out: bool,
    job_started: Option<Instant>,
    stopped: bool,
    /// Identifies the runner to the platform when reading the verdict.
    credential: Option<Credential>,
}

pub async fn run(
    shared: Arc<Shared>,
    spec: RunnerSpec,
    mut control: watch::Receiver<Control>,
    updates: mpsc::Sender<Update>,
) {
    let failed = match serve(&shared, &spec, &mut control, &updates).await {
        Ok(outcome) => {
            let kind = shared.cfg.repos[spec.repo].provider;
            let failed = gave_up(kind, outcome.job_started.is_some(), outcome.stopped, outcome.exit_code);
            if failed {
                // The log is reused by the next VM in this slot, so say why now.
                tokio::time::sleep(Duration::from_millis(300)).await;
                let log = shared.cfg.global.state_dir.join("logs").join(format!("s{}.log", spec.slot));
                tracing::warn!(
                    runner = spec.name,
                    exit_code = ?outcome.exit_code,
                    "the runner quit without running a job; its last output:\n{}",
                    tail(&log, 25)
                );
            }
            settle(&shared, &spec, &outcome).await;
            failed
        }
        Err(e) => {
            tracing::error!(runner = spec.name, "{e:#}");
            true
        }
    };
    if shared.cfg.builder.is_some() {
        net::revoke_builder(spec.slot, shared.builder_slot(spec.repo)).await;
    }
    let _ = updates.send(Update::Done { slot: spec.slot, failed }).await;
}

/// Did the VM end by itself without ever doing its job? GitHub's run.sh exits 0
/// even when the runner gives up, so there only a reported job start counts.
fn gave_up(kind: ProviderKind, job_started: bool, stopped: bool, exit_code: Option<i32>) -> bool {
    !job_started && !stopped && (kind == ProviderKind::Github || exit_code != Some(0))
}

/// The last `lines` non-blank lines of a guest console log, control characters removed.
fn tail(log: &Path, lines: usize) -> String {
    let bytes = std::fs::read(log).unwrap_or_default();
    let text = String::from_utf8_lossy(&bytes);
    let mut last: Vec<String> = text
        .lines()
        .rev()
        .map(|l| l.chars().filter(|c| !c.is_control()).collect::<String>())
        .filter(|l| !l.trim().is_empty())
        .take(lines)
        .collect();
    last.reverse();
    last.join("\n")
}

/// Start the VM, hand it a credential and wait until it is finished.
async fn serve(
    shared: &Shared,
    spec: &RunnerSpec,
    control: &mut watch::Receiver<Control>,
    updates: &mpsc::Sender<Update>,
) -> Result<Outcome> {
    let g = &shared.cfg.global;
    let flavor = shared.flavor(spec.repo, spec.pool);
    let snapshot_dir = shared.images.snapshot_dir(flavor);
    let restoring = g.restore == RestoreMode::Snapshot;
    let (scratch, mem, state) = if restoring {
        (snapshot_dir.join("scratch.ext4"), snapshot_dir.join("mem"), snapshot_dir.join("vmstate"))
    } else {
        (shared.images.blank_disk(flavor.disk_gib).await?, PathBuf::new(), PathBuf::new())
    };
    let disks = Disks { scratch: &scratch, cache: None, snapshot: restoring.then_some((&mem, &state)) };
    let mut vm = Vm::spawn(g, spec.slot, flavor.size(), disks, false, spec.place.as_ref()).await?;

    let result = async {
        if shared.cfg.builder.is_some() {
            net::allow_builder(spec.slot, shared.builder_slot(spec.repo)).await?;
        }
        if restoring {
            vm.restore().await?;
        } else {
            vm.boot(flavor.size(), false, false).await?;
            images::wait_ready(&mut vm, Duration::from_secs(g.start_timeout_seconds)).await?;
        }
        let stopped = || Outcome {
            exit_code: None,
            run_id: None,
            timed_out: false,
            job_started: None,
            stopped: true,
            credential: None,
        };
        if control.borrow().stop {
            return Ok(stopped());
        }
        let label = &shared.cfg.repos[spec.repo].pools[spec.pool].label;
        let work = g.state_dir.join("work").join(&spec.name);
        let client = &shared.clients[spec.repo];
        let (credential, id) =
            client.register(&spec.name, label, &g.gitea_runner, &work).await.context("registering the runner")?;
        // From here on the manager asks the platform before it stops this runner.
        // Until here it did not have to: without the credential there is no job.
        let _ = spec.provider_id.set(id);
        if control.borrow().stop {
            if let Err(e) = client.delete_runner(id).await {
                tracing::warn!(runner = spec.name, "removing its registration: {e:#}");
            }
            return Ok(stopped());
        }
        vm.put_metadata(&metadata(shared, spec, &credential).await?).await?;
        let mut outcome = watch_job(shared, spec, &mut vm, &credential, control, updates).await?;
        outcome.credential = Some(credential);
        Ok(outcome)
    }
    .await;
    vm.destroy().await;
    result
}

async fn watch_job(
    shared: &Shared,
    spec: &RunnerSpec,
    vm: &mut Vm,
    credential: &Credential,
    control: &mut watch::Receiver<Control>,
    updates: &mpsc::Sender<Update>,
) -> Result<Outcome> {
    let timeout = Duration::from_secs(shared.cfg.repos[spec.repo].pools[spec.pool].job_timeout_minutes * 60);
    let mut outcome = Outcome {
        exit_code: None,
        run_id: None,
        timed_out: false,
        job_started: None,
        stopped: false,
        credential: None,
    };
    let mut refresh = tokio::time::interval(REFRESH);
    refresh.tick().await;
    let mut events_open = true;
    loop {
        let deadline = outcome.job_started.map(|t| t + timeout);
        tokio::select! {
            event = vm.events.recv(), if events_open => match event {
                Some(GuestEvent::JobStarted { run_id }) => {
                    outcome.run_id = outcome.run_id.take().or(run_id);
                    outcome.job_started.get_or_insert_with(Instant::now);
                    let _ = updates.send(Update::Busy { slot: spec.slot }).await;
                }
                Some(GuestEvent::Exit { code }) => {
                    // First report wins; the job cannot overwrite it afterwards.
                    outcome.exit_code.get_or_insert(code);
                }
                Some(GuestEvent::Ready) => {}
                None => events_open = false,
            },
            status = vm.child.wait() => {
                status.context("waiting for firecracker")?;
                // Drain messages still buffered from the console.
                while let Ok(event) = vm.events.try_recv() {
                    if let GuestEvent::Exit { code } = event {
                        outcome.exit_code.get_or_insert(code);
                    }
                }
                return Ok(outcome);
            }
            changed = control.changed() => {
                let c = *control.borrow();
                if changed.is_err() || c.stop {
                    outcome.stopped = true;
                    return Ok(outcome);
                }
                if c.busy {
                    outcome.job_started.get_or_insert_with(Instant::now);
                }
            }
            _ = tokio::time::sleep_until(deadline.unwrap_or_else(Instant::now).into()), if deadline.is_some() => {
                tracing::warn!(runner = spec.name, "job timeout, killing the VM");
                outcome.timed_out = true;
                return Ok(outcome);
            }
            _ = refresh.tick(), if shared.store.is_some() && outcome.job_started.is_none() => {
                match metadata(shared, spec, credential).await {
                    Ok(data) => {
                        if let Err(e) = vm.put_metadata(&data).await {
                            tracing::warn!(runner = spec.name, "refreshing metadata: {e:#}");
                        }
                    }
                    Err(e) => tracing::warn!(runner = spec.name, "refreshing credentials: {e:#}"),
                }
            }
        }
    }
}

async fn metadata(shared: &Shared, spec: &RunnerSpec, credential: &Credential) -> Result<Value> {
    let repo = &shared.cfg.repos[spec.repo];
    let mut data = json!({
        "v": 1,
        "now": unix_now(),
        "role": "job",
        "name": spec.name,
        "repo": repo.name,
        "dns": shared.cfg.global.dns,
        "env": repo.env,
    });
    match credential {
        Credential::GithubJit(jit) => {
            data["provider"] = "github".into();
            data["jit"] = jit.as_str().into();
        }
        Credential::Gitea { runner_file } => {
            data["provider"] = "gitea".into();
            data["gitea"] = json!({ "runner_file": runner_file });
        }
    }
    debug_assert_eq!(repo.provider == ProviderKind::Github, matches!(credential, Credential::GithubJit(_)));
    if let Some(url) = shared.cfg.global.registry_mirror.url() {
        data["mirror"] = url.into();
    }
    if let Some(store) = &shared.store {
        let bucket = repo.slug();
        let c = store.credentials(&bucket, &spec.name).await?;
        data["s3"] = json!({
            "endpoint": store.cfg.endpoint, "region": store.cfg.region, "bucket": bucket,
            "access_key": c.access_key, "secret_key": c.secret_key, "session_token": c.session_token,
        });
    }
    if shared.cfg.builder.is_some() {
        let b = shared.certs(spec.repo)?;
        data["builder"] = json!({
            "addr": format!("tcp://{}:{}", b.server_ip, net::BUILDKIT_PORT),
            "ca": b.ca, "cert": b.client.cert, "key": b.client.key,
        });
    }
    Ok(data)
}

/// Apply the CI gate to a finished job and write down the verdict.
async fn settle(shared: &Shared, spec: &RunnerSpec, outcome: &Outcome) {
    let repo = &shared.cfg.repos[spec.repo];
    // A Gitea job can finish between two polls, so there an exit is enough.
    if outcome.job_started.is_none() && (outcome.exit_code.is_none() || repo.provider == ProviderKind::Github) {
        return; // no job ran on this VM
    }
    // Unknown when a Gitea job finishes between two polls.
    let seconds = outcome.job_started.map(|t| t.elapsed().as_secs());
    let mut conclusion = None;
    if !outcome.timed_out
        && let Some(credential) = &outcome.credential
    {
        for attempt in 0..6 {
            match shared.clients[spec.repo].job_conclusion(&spec.name, credential, outcome.run_id.as_deref()).await {
                Ok(Some(c)) => {
                    conclusion = Some(c);
                    break;
                }
                Ok(None) => {}
                Err(e) => tracing::warn!(runner = spec.name, "reading job result: {e:#}"),
            }
            tokio::time::sleep(Duration::from_secs(1 + attempt)).await;
        }
    }
    // Anything short of an explicit success from the platform fails the gate.
    let passed = !outcome.timed_out && outcome.exit_code == Some(0) && conclusion.as_deref() == Some("success");
    let mut promoted = false;
    let bucket = repo.slug();
    if let Some(store) = &shared.store {
        match store.settle_artifacts(&bucket, &spec.name, passed).await {
            Ok(p) => promoted = p,
            Err(e) => tracing::error!(runner = spec.name, "artifacts: {e:#}"),
        }
    }
    let verdict = json!({
        "time": unix_now(), "repo": repo.name, "pool": repo.pools[spec.pool].label, "runner": spec.name,
        "run_id": outcome.run_id, "conclusion": conclusion, "runner_exit_code": outcome.exit_code,
        "timed_out": outcome.timed_out, "seconds": seconds, "passed": passed, "artifacts_promoted": promoted,
        "node": spec.place.as_ref().map(|p| p.node),
    });
    tracing::info!(target: "gate", "{verdict}");
    let log = shared.cfg.global.state_dir.join("results.jsonl");
    if let Err(e) = append(&log, &format!("{verdict}\n")) {
        tracing::warn!("writing {}: {e}", log.display());
    }
    if let Some(store) = &shared.store
        && let Err(e) = store.record(&bucket, &spec.name, &verdict).await
    {
        tracing::warn!(runner = spec.name, "uploading verdict: {e:#}");
    }
}

fn append(path: &std::path::Path, line: &str) -> std::io::Result<()> {
    use std::io::Write;
    std::fs::OpenOptions::new().create(true).append(true).open(path)?.write_all(line.as_bytes())
}

/// Run one repository's BuildKit VM until told to stop or it dies.
pub async fn run_builder(
    shared: Arc<Shared>,
    repo: usize,
    place: Option<Place>,
    mut control: watch::Receiver<Control>,
) {
    if let Err(e) = serve_builder(&shared, repo, place.as_ref(), &mut control).await {
        tracing::error!(repo = shared.cfg.repos[repo].name, "builder: {e:#}");
        // Hold the slot briefly so a broken builder is not restarted in a tight loop.
        tokio::time::sleep(Duration::from_secs(30)).await;
    }
}

async fn serve_builder(
    shared: &Shared,
    repo: usize,
    place: Option<&Place>,
    control: &mut watch::Receiver<Control>,
) -> Result<()> {
    let g = &shared.cfg.global;
    let b = shared.cfg.builder.as_ref().context("no [builder] section")?;
    let slug = shared.cfg.repos[repo].slug();
    let cache = g.state_dir.join("cache").join(format!("{slug}.ext4"));
    if cache.exists() {
        // Replay the journal in case the previous VM was killed. 1 = fixed.
        let status = tokio::process::Command::new("e2fsck").arg("-p").arg(&cache).output().await?;
        if status.status.code().is_none_or(|c| c > 1) {
            tracing::warn!(repo = slug, "build cache is damaged, starting a new one");
            tokio::fs::remove_file(&cache).await?;
        }
    }
    if !cache.exists() {
        images::make_ext4(&cache, b.cache_disk_gib).await?;
    }
    let size = Size { vcpus: b.vcpus, memory_mib: b.memory_mib, nested: false };
    let blank = shared.images.blank_disk(2).await?;
    let disks = Disks { scratch: &blank, cache: Some(&cache), snapshot: None };
    let slot = shared.builder_slot(repo);
    let mut vm = Vm::spawn(g, slot, size, disks, true, place).await?;
    let result = async {
        vm.boot(size, true, b.free_page_reporting).await?;
        images::wait_ready(&mut vm, Duration::from_secs(g.start_timeout_seconds)).await?;
        let certs = shared.certs(repo)?;
        let mut data = json!({
            "v": 1, "now": unix_now(), "role": "builder", "name": format!("builder-{slug}"), "dns": g.dns,
            "tls": {"ca": certs.ca, "cert": certs.server.cert, "key": certs.server.key},
        });
        if let Some(url) = g.registry_mirror.url() {
            data["mirror"] = url.into();
        }
        vm.put_metadata(&data).await?;
        loop {
            tokio::select! {
                status = vm.child.wait() => anyhow::bail!("builder VM exited: {}", status?),
                changed = control.changed() => {
                    if changed.is_err() || control.borrow().stop {
                        break;
                    }
                }
                Some(_) = vm.events.recv() => {}
            }
        }
        // Ask the guest to flush its cache and power off.
        data["shutdown"] = true.into();
        vm.put_metadata(&data).await?;
        let _ = tokio::time::timeout(Duration::from_secs(20), vm.child.wait()).await;
        Ok(())
    }
    .await;
    vm.destroy().await;
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_github_runner_that_quits_idle_is_a_failure_whatever_its_exit_code() {
        assert!(gave_up(ProviderKind::Github, false, false, Some(0)));
        assert!(!gave_up(ProviderKind::Github, true, false, Some(0)));
        assert!(!gave_up(ProviderKind::Github, false, true, None)); // retired by us
        assert!(!gave_up(ProviderKind::Gitea, false, false, Some(0))); // quick job between polls
        assert!(gave_up(ProviderKind::Gitea, false, false, None));
    }

    #[test]
    fn console_tail_keeps_the_last_readable_lines() {
        let log = std::env::temp_dir().join(format!("mvos-tail-test-{}", std::process::id()));
        std::fs::write(&log, "old\r\n\u{1b}[31mwhy it failed\r\n\r\nExiting runner...\r\n").unwrap();
        assert_eq!(tail(&log, 2), "[31mwhy it failed\nExiting runner...");
        std::fs::remove_file(log).unwrap();
    }
}
