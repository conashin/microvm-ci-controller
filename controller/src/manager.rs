//! The reconcile loop: compare what the platforms need with what is running.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use anyhow::Result;
use tokio::sync::{Notify, mpsc, watch};
use tokio::task::JoinHandle;

use crate::net;
use crate::provider::{self, Client, QueuedJob, Runner};
use crate::runner::{self, Control, RunnerSpec, Shared, Update};
use crate::scheduler::{self, PoolState};
use crate::status::{self, State, Status};
use crate::sys::{random_hex, unix_now};
use crate::update::{self, Calm, News};

/// A waiting runner that the platform has not seen for this long gets replaced:
/// after an outage not every runner finds its way back.
const OFFLINE_LIMIT: Duration = Duration::from_secs(5 * 60);
/// How long the last known queue stands in for one that cannot be read.
const QUEUE_KEPT: Duration = Duration::from_secs(10 * 60);

#[derive(Debug, Clone, Copy, PartialEq)]
enum Phase {
    Starting,
    Idle,
    Busy,
    Stopping,
}

struct Active {
    repo: usize,
    pool: usize,
    name: String,
    phase: Phase,
    /// When the current phase began.
    since: Instant,
    /// Unset while the platform does not know it, and it can have no job.
    provider_id: Arc<OnceLock<u64>>,
    /// Since when the platform lists it as gone, or not at all.
    offline: Option<Instant>,
    control: watch::Sender<Control>,
}

impl Active {
    /// Take in what the platform says about this runner, `None` if it is not listed.
    fn observe(&mut self, seen: Option<&Runner>, now: Instant) {
        if let Some(r) = seen {
            let _ = self.provider_id.set(r.id);
            if r.busy {
                self.set(Phase::Busy);
            } else if r.online && self.phase == Phase::Starting {
                self.set(Phase::Idle);
            }
        }
        self.offline = match seen {
            Some(r) if r.online => None,
            _ => self.offline.or(Some(now)),
        };
    }

    fn lost(&self, now: Instant) -> bool {
        self.phase == Phase::Idle && self.offline.is_some_and(|t| now - t >= OFFLINE_LIMIT)
    }

    fn set(&mut self, phase: Phase) {
        if self.phase == phase || self.phase == Phase::Stopping {
            return;
        }
        self.phase = phase;
        self.since = Instant::now();
        match phase {
            Phase::Busy => self.control.send_modify(|c| c.busy = true),
            Phase::Stopping => self.control.send_modify(|c| c.stop = true),
            _ => {}
        }
    }
}

struct Builder {
    control: watch::Sender<Control>,
    task: JoinHandle<()>,
    last_needed: Instant,
}

/// Slow down a pool whose VMs keep failing to start.
#[derive(Default)]
struct Backoff {
    failures: u32,
    until: Option<Instant>,
}

/// The jobs a repo had waiting when the platform last said so.
#[derive(Default)]
struct Queue {
    jobs: Vec<QueuedJob>,
    read: Option<Instant>,
}

impl Queue {
    /// The jobs to provide for. No answer does not mean that there are none.
    fn update(&mut self, answer: Option<Vec<QueuedJob>>, now: Instant) -> Vec<QueuedJob> {
        if let Some(jobs) = answer {
            (self.jobs, self.read) = (jobs, Some(now));
        } else if self.read.is_some_and(|t| now - t >= QUEUE_KEPT) {
            *self = Self::default();
        }
        self.jobs.clone()
    }
}

pub struct Manager {
    shared: Arc<Shared>,
    runners: BTreeMap<u32, Active>,
    builders: HashMap<usize, Builder>,
    backoff: HashMap<(usize, usize), Backoff>,
    updates_tx: mpsc::Sender<Update>,
    updates_rx: mpsc::Receiver<Update>,
    turn: usize,
    /// Unix time the controller started.
    started: u64,
    /// For `status`: what stops all repos, what stops one, and jobs waiting per pool.
    problem: Option<String>,
    errors: Vec<Option<String>>,
    waiting: Vec<Vec<u32>>,
    queues: Vec<Queue>,
    news: watch::Receiver<News>,
    calm: Calm,
    /// The release being installed, and what does it.
    installing: Option<(String, tokio::process::Child)>,
    /// Not to be tried again before a restart.
    gave_up: Option<String>,
}

impl Manager {
    pub fn new(shared: Arc<Shared>, started: u64, news: watch::Receiver<News>) -> Self {
        let (updates_tx, updates_rx) = mpsc::channel(256);
        let errors = vec![None; shared.cfg.repos.len()];
        let queues = shared.cfg.repos.iter().map(|_| Queue::default()).collect();
        let waiting = shared.cfg.repos.iter().map(|r| vec![0; r.pools.len()]).collect();
        Self {
            shared,
            runners: BTreeMap::new(),
            builders: HashMap::new(),
            backoff: HashMap::new(),
            updates_tx,
            updates_rx,
            turn: 0,
            started,
            problem: None,
            errors,
            waiting,
            queues,
            news,
            calm: Calm::new(),
            installing: None,
            gave_up: None,
        }
    }

    pub async fn run(mut self, nudge: Arc<Notify>, shutdown: impl Future<Output = ()>) -> Result<()> {
        self.delete_stale_registrations().await;
        let poll = Duration::from_secs(self.shared.cfg.global.poll_seconds);
        let mut ticker = tokio::time::interval(poll);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        tokio::pin!(shutdown);
        loop {
            tokio::select! {
                _ = ticker.tick() => self.reconcile().await,
                _ = nudge.notified() => self.reconcile().await,
                Some(update) = self.updates_rx.recv() => {
                    if self.apply(update) {
                        // A slot became free: refill it without waiting for the next tick.
                        self.reconcile().await;
                    }
                }
                _ = &mut shutdown => break,
            }
            self.report(State::Running);
        }
        self.stop_all().await;
        status::clear(&self.shared.cfg.global.state_dir);
        Ok(())
    }

    /// Tell `mvos-controller status` what is going on.
    fn report(&self, state: State) {
        let cfg = &self.shared.cfg;
        // Instants only make sense inside this process.
        let ago = |t: Instant| unix_now().saturating_sub(t.elapsed().as_secs());
        let pool = |ri: usize, pi: usize, p: &crate::config::Pool| status::Pool {
            label: p.label.clone(),
            min_idle: p.min_idle,
            max: p.max,
            queued: self.waiting[ri][pi],
            paused_until: self
                .backoff
                .get(&(ri, pi))
                .and_then(|b| b.until?.checked_duration_since(Instant::now()))
                .map(|left| unix_now() + left.as_secs()),
            runners: self
                .runners
                .iter()
                .filter(|(_, a)| a.repo == ri && a.pool == pi)
                .map(|(&slot, a)| status::Runner {
                    name: a.name.clone(),
                    slot,
                    phase: format!("{:?}", a.phase).to_lowercase(),
                    since: ago(a.since),
                })
                .collect(),
        };
        let mut status = Status::new(&cfg.global, state, self.started);
        status.problem = self.problem.clone();
        status.update = match &self.installing {
            Some((version, _)) => Some(format!("installing {version}")),
            None => self.news.borrow().text.clone(),
        };
        if let Some(version) = self.gave_up.as_ref().filter(|&v| self.news.borrow().offers(v)) {
            status.update = Some(format!("{version} could not be installed; see {}", update::LOG));
        }
        status.memory_mib = self.runner_memory()
            + cfg.builder.as_ref().map_or(0, |b| b.memory_mib as u64) * self.running_builders().count() as u64;
        status.repos = cfg
            .repos
            .iter()
            .enumerate()
            .map(|(ri, r)| status::Repo {
                name: r.name.clone(),
                error: self.errors[ri].clone(),
                builder: self.running_builders().any(|b| b == ri),
                pools: r.pools.iter().enumerate().map(|(pi, p)| pool(ri, pi, p)).collect(),
            })
            .collect();
        status.save(&cfg.global.state_dir);
    }

    fn running_builders(&self) -> impl Iterator<Item = usize> {
        self.builders.iter().filter(|(_, b)| !b.task.is_finished()).map(|(&repo, _)| repo)
    }

    fn runner_memory(&self) -> u64 {
        self.runners.values().map(|a| self.shared.cfg.repos[a.repo].pools[a.pool].memory_mib as u64).sum()
    }

    fn apply(&mut self, update: Update) -> bool {
        match update {
            Update::Busy { slot } => {
                if let Some(a) = self.runners.get_mut(&slot) {
                    a.set(Phase::Busy);
                }
                true
            }
            Update::Done { slot, failed } => {
                if let Some(a) = self.runners.remove(&slot) {
                    let b = self.backoff.entry((a.repo, a.pool)).or_default();
                    if failed {
                        b.failures += 1;
                        let wait = Duration::from_secs(5u64.saturating_mul(1 << b.failures.min(6)));
                        b.until = Some(Instant::now() + wait);
                        tracing::warn!(runner = a.name, "failed; pausing this pool for {}s", wait.as_secs());
                    } else {
                        *b = Backoff::default();
                    }
                }
                !failed
            }
        }
    }

    /// Update phases from what the platform reports.
    fn observe(&mut self, repo: usize, seen: &[Runner]) {
        let now = Instant::now();
        for a in self.runners.values_mut().filter(|a| a.repo == repo) {
            a.observe(seen.iter().find(|r| r.name == a.name), now);
        }
    }

    async fn reconcile(&mut self) {
        self.problem = net::require_firewall().await.err().map(|e| format!("{e:#}"));
        if let Some(e) = &self.problem {
            tracing::error!("{e}");
            return;
        }
        let shared = self.shared.clone();
        let g = &shared.cfg.global;
        // Every time: reloading the firewall forgets it.
        if let Some((ip, port)) = g.registry_mirror.address()
            && let Err(e) = net::allow_service(ip, port).await
        {
            tracing::warn!("allowing the registry mirror: {e:#}");
        }
        let answers = ask_all(&shared, async |client| (client.runners().await, client.queued_jobs().await)).await;
        let mut queued: Vec<Vec<QueuedJob>> = Vec::new();
        for (i, (client, (seen, jobs))) in shared.clients.iter().zip(answers).enumerate() {
            self.errors[i] = None;
            match seen {
                Ok(seen) => {
                    self.observe(i, &seen);
                    self.delete_orphans(i, &seen).await;
                }
                Err(e) => {
                    tracing::warn!(repo = client.repo, "listing runners: {e:#}");
                    self.errors[i] = Some(format!("listing runners: {e:#}"));
                }
            }
            if let Err(e) = &jobs {
                tracing::warn!(repo = client.repo, "listing queued jobs: {e:#}");
                self.errors[i].get_or_insert(format!("listing queued jobs: {e:#}"));
            }
            queued.push(self.queues[i].update(jobs.ok(), Instant::now()));
        }
        self.expire().await;
        self.builders_tick(&queued);

        // One entry per pool, in configuration order.
        let mut keys = Vec::new();
        let mut states = Vec::new();
        for (ri, repo) in shared.cfg.repos.iter().enumerate() {
            let mut waiting = vec![0u32; repo.pools.len()];
            for job in &queued[ri] {
                if let Some(pi) = repo.pools.iter().position(|p| provider::pool_matches(&p.label, &job.labels)) {
                    waiting[pi] += 1;
                }
            }
            for (pi, pool) in repo.pools.iter().enumerate() {
                let count = |phase| {
                    self.runners.values().filter(|a| a.repo == ri && a.pool == pi && a.phase == phase).count() as u32
                };
                keys.push((ri, pi));
                states.push(PoolState {
                    min_idle: pool.min_idle,
                    max: pool.max,
                    mem_mib: pool.memory_mib as u64,
                    starting: count(Phase::Starting),
                    idle: count(Phase::Idle),
                    busy: count(Phase::Busy),
                    queued: waiting[pi],
                });
            }
            self.waiting[ri] = waiting;
        }
        let yielding = self.yields_to_update();
        if yielding {
            // Without queue and reserve, only running jobs keep their runners.
            for s in &mut states {
                (s.min_idle, s.queued) = (0, 0);
            }
        }
        // VMs on their way out still hold their memory.
        let stopping = self.runners.values().filter(|a| a.phase == Phase::Stopping);
        let (held_count, mut held_mem) = stopping
            .fold((0u32, 0u64), |(n, m), a| (n + 1, m + shared.cfg.repos[a.repo].pools[a.pool].memory_mib as u64));
        if let Some(b) = &shared.cfg.builder {
            held_mem += b.memory_mib as u64 * self.builders.len().max(1) as u64;
        }
        self.turn = self.turn.wrapping_add(1);
        let plan = scheduler::allocate(
            &states,
            g.max_runners.saturating_sub(held_count),
            g.memory_budget_mib.saturating_sub(held_mem),
            self.turn,
        );
        let pressure = yielding || plan.iter().any(|a| a.unmet > 0);

        // Retire first so the capacity is available to the starts below.
        for (k, &(ri, pi)) in keys.iter().enumerate() {
            let s = states[k];
            let surplus = (s.starting + s.idle + s.busy).saturating_sub(plan[k].allowed);
            if surplus > 0 {
                let delay = Duration::from_secs(if pressure { 0 } else { g.scale_down_delay_seconds });
                self.retire(ri, pi, surplus, delay, pressure).await;
            }
        }
        for (k, &(ri, pi)) in keys.iter().enumerate() {
            let s = states[k];
            let missing = plan[k].allowed.saturating_sub(s.starting + s.idle + s.busy);
            if self.backoff.get(&(ri, pi)).and_then(|b| b.until).is_some_and(|t| t > Instant::now()) {
                continue;
            }
            for _ in 0..missing {
                if let Err(e) = self.start(ri, pi) {
                    tracing::error!("starting a runner: {e:#}");
                }
            }
        }
        if yielding && self.runners.is_empty() && self.installing.is_none() {
            self.install_update();
        }
    }

    /// Whether to take no new jobs, because a release waits to be installed.
    fn yields_to_update(&mut self) -> bool {
        let Some(cfg) = &self.shared.cfg.update else { return false };
        if let Some((version, child)) = &mut self.installing {
            match child.try_wait() {
                Ok(None) => return true,
                // It would have stopped this process.
                ended => {
                    tracing::error!("installing {version} ended early: {ended:?}");
                    self.gave_up = Some(version.clone());
                    self.installing = None;
                }
            }
        }
        let Some((version, since)) = self.news.borrow().ready.clone() else { return false };
        if self.gave_up.as_ref() == Some(&version) {
            return false;
        }
        let busy = self.runners.values().filter(|a| a.phase == Phase::Busy).count() as u32;
        let queued: u32 = self.waiting.iter().flatten().sum();
        let known = self.errors.iter().all(Option::is_none);
        self.calm.yields(cfg, since, known.then_some(busy + queued), Instant::now())
    }

    fn install_update(&mut self) {
        let Some((version, _)) = self.news.borrow().ready.clone() else { return };
        tracing::info!("no job is running: installing {version}");
        match update::install(&version, &self.shared.cfg.global.state_dir) {
            Ok(child) => self.installing = Some((version, child)),
            Err(e) => {
                tracing::error!("{e:#}");
                self.gave_up = Some(version);
            }
        }
    }

    fn start(&mut self, repo: usize, pool: usize) -> Result<()> {
        let shared = self.shared.clone();
        let first = shared.first_runner_slot();
        let Some(slot) = (first..net::MAX_SLOTS).find(|s| !self.runners.contains_key(s)) else {
            anyhow::bail!("no free slot");
        };
        let name = format!("mvos-{}-{slot}-{}", shared.host_id, random_hex(3)?);
        let (control, receiver) = watch::channel(Control::default());
        tracing::info!(runner = name, repo = shared.cfg.repos[repo].name, "starting");
        let provider_id = Arc::new(OnceLock::new());
        self.runners.insert(
            slot,
            Active {
                repo,
                pool,
                name: name.clone(),
                phase: Phase::Starting,
                since: Instant::now(),
                provider_id: provider_id.clone(),
                offline: None,
                control,
            },
        );
        let spec = RunnerSpec { slot, repo, pool, name, provider_id };
        tokio::spawn(runner::run(shared, spec, receiver, self.updates_tx.clone()));
        Ok(())
    }

    /// Stop up to `count` waiting runners of a pool. Deregistering first means a
    /// runner that has just accepted a job is left alone.
    async fn retire(&mut self, repo: usize, pool: usize, count: u32, delay: Duration, include_starting: bool) {
        let mut candidates: Vec<(Phase, Instant, u32)> = self
            .runners
            .iter()
            .filter(|(_, a)| a.repo == repo && a.pool == pool)
            .filter(|(_, a)| {
                (a.phase == Phase::Idle && a.since.elapsed() >= delay)
                    || (include_starting && a.phase == Phase::Starting)
            })
            .map(|(slot, a)| (a.phase, a.since, *slot))
            .collect();
        // Not-yet-online runners first, then the longest idle.
        candidates.sort_by_key(|&(phase, since, _)| (phase != Phase::Starting, since));
        for (_, _, slot) in candidates.into_iter().take(count as usize) {
            self.stop_runner(slot).await;
        }
    }

    async fn stop_runner(&mut self, slot: u32) {
        let Some(a) = self.runners.get_mut(&slot) else { return };
        if let Some(&id) = a.provider_id.get()
            && let Err(e) = self.shared.clients[a.repo].delete_runner(id).await
        {
            tracing::info!(runner = a.name, "not retiring (probably busy): {e:#}");
            return;
        }
        tracing::info!(runner = a.name, "retiring");
        a.set(Phase::Stopping);
    }

    /// Runners that never came online, went offline or have idled for too long are replaced.
    async fn expire(&mut self) {
        let g = &self.shared.cfg.global;
        let start_limit = Duration::from_secs(g.start_timeout_seconds);
        let idle_limit = Duration::from_secs(g.idle_max_age_minutes * 60);
        let old: Vec<u32> = self
            .runners
            .iter()
            .filter(|(_, a)| {
                (a.phase == Phase::Starting && a.since.elapsed() > start_limit)
                    || (a.phase == Phase::Idle && a.since.elapsed() > idle_limit)
            })
            .map(|(slot, _)| *slot)
            .collect();
        for slot in old {
            self.stop_runner(slot).await;
        }
        let now = Instant::now();
        let lost: Vec<u32> = self.runners.iter().filter(|(_, a)| a.lost(now)).map(|(slot, _)| *slot).collect();
        for slot in lost {
            tracing::warn!(runner = self.runners[&slot].name, "offline for too long, replacing it");
            self.stop_runner(slot).await;
        }
    }

    /// Keep a repo's builder up while it has work, stop it after a quiet spell.
    fn builders_tick(&mut self, queued: &[Vec<QueuedJob>]) {
        let Some(cfg) = self.shared.cfg.builder.clone() else { return };
        self.builders.retain(|_, b| !b.task.is_finished());
        for repo in 0..self.shared.cfg.repos.len() {
            let needed =
                !queued[repo].is_empty() || self.runners.values().any(|a| a.repo == repo && a.phase == Phase::Busy);
            match self.builders.get_mut(&repo) {
                Some(b) if needed => b.last_needed = Instant::now(),
                Some(b) if b.last_needed.elapsed() > Duration::from_secs(cfg.idle_timeout_minutes * 60) => {
                    b.control.send_modify(|c| c.stop = true);
                }
                None if needed => {
                    let used = self.runner_memory() + cfg.memory_mib as u64 * (self.builders.len() as u64 + 1);
                    if used > self.shared.cfg.global.memory_budget_mib {
                        tracing::warn!(repo = self.shared.cfg.repos[repo].name, "no memory for its builder yet");
                        continue;
                    }
                    let (control, receiver) = watch::channel(Control::default());
                    let task = tokio::spawn(runner::run_builder(self.shared.clone(), repo, receiver));
                    self.builders.insert(repo, Builder { control, task, last_needed: Instant::now() });
                }
                _ => {}
            }
        }
    }

    /// A VM that dies without finishing a job leaves its registration behind,
    /// which the platform keeps listing as an offline runner.
    async fn delete_orphans(&self, repo: usize, seen: &[Runner]) {
        let prefix = format!("mvos-{}-", self.shared.host_id);
        let live: Vec<&str> = self.runners.values().map(|a| a.name.as_str()).collect();
        for r in orphans(seen, &prefix, &live) {
            match self.shared.clients[repo].delete_runner(r.id).await {
                Ok(()) => tracing::info!(runner = r.name, "removed its leftover registration"),
                Err(e) => tracing::warn!(runner = r.name, "removing a leftover registration: {e:#}"),
            }
        }
    }

    /// Registrations left over from a previous run of this host.
    async fn delete_stale_registrations(&self) {
        let prefix = &format!("mvos-{}-", self.shared.host_id);
        ask_all(&self.shared, async |client| match client.runners().await {
            Ok(list) => {
                for r in list.into_iter().filter(|r| r.name.starts_with(prefix)) {
                    if let Err(e) = client.delete_runner(r.id).await {
                        tracing::warn!(runner = r.name, "deleting stale registration: {e:#}");
                    }
                }
            }
            Err(e) => tracing::warn!(repo = client.repo, "listing runners: {e:#}"),
        })
        .await;
    }

    async fn stop_all(&mut self) {
        tracing::info!("shutting down {} runner(s)", self.runners.len());
        for a in self.runners.values_mut() {
            a.set(Phase::Stopping);
        }
        for b in self.builders.values() {
            b.control.send_modify(|c| c.stop = true);
        }
        self.report(State::Stopping);
        let _ = tokio::time::timeout(Duration::from_secs(60), async {
            while !self.runners.is_empty() {
                match self.updates_rx.recv().await {
                    Some(update) => {
                        self.apply(update);
                    }
                    None => break,
                }
            }
            for (_, b) in self.builders.drain() {
                let _ = b.task.await;
            }
        })
        .await;
        self.delete_stale_registrations().await;
    }
}

/// Ask the platforms of all repos at once, so that a slow one does not hold up the others.
async fn ask_all<T>(shared: &Shared, ask: impl AsyncFn(&Client) -> T) -> Vec<T> {
    futures_util::future::join_all(shared.clients.iter().map(|c| ask(c))).await
}

/// This host's runners that the platform lists as gone and that have no VM.
fn orphans<'a>(seen: &'a [Runner], prefix: &str, live: &[&str]) -> Vec<&'a Runner> {
    seen.iter()
        .filter(|r| !r.online && !r.busy && r.name.starts_with(prefix) && !live.contains(&r.name.as_str()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_waiting_runner_that_stays_offline_is_lost() {
        let start = Instant::now();
        let at = |s: u64| start + Duration::from_secs(s);
        let runner = |online, busy| Runner { id: 1, name: "r".into(), online, busy };
        let new = || Active {
            repo: 0,
            pool: 0,
            name: "r".into(),
            phase: Phase::Starting,
            since: start,
            provider_id: Arc::default(),
            offline: None,
            control: watch::channel(Control::default()).0,
        };
        let mut a = new();
        a.observe(Some(&runner(false, false)), at(0));
        assert!(!a.lost(at(900)), "one that is starting has a limit of its own");
        a.observe(Some(&runner(true, false)), at(10));
        // Offline, back for a moment, offline again, then not even listed.
        a.observe(Some(&runner(false, false)), at(20));
        a.observe(Some(&runner(true, false)), at(300));
        a.observe(Some(&runner(false, false)), at(310));
        a.observe(None, at(400));
        assert!(!a.lost(at(609)));
        assert!(a.lost(at(610)));
        // With a job it is left alone, whatever the platform sees of it.
        let mut a = new();
        a.observe(Some(&runner(true, true)), at(0));
        a.observe(Some(&runner(false, true)), at(10));
        assert!(!a.lost(at(9000)));
    }

    /// A manager for two repos on a platform that answers with `app`.
    async fn manager(name: &str, app: axum::Router) -> (Manager, std::path::PathBuf) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await });
        let dir = std::env::temp_dir().join(format!("mvos-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("file");
        std::fs::write(&file, "x").unwrap();
        let (dir_s, file) = (dir.display(), file.display());
        let repo = |name: &str| {
            format!(
                "[[repo]]\nname = \"alice/{name}\"\nprovider = \"github\"\napi_url = \"{url}\"\ntoken_file = \"{file}\"\n\
                 [[repo.pool]]\nlabel = \"l\"\nvcpus = 1\nmemory_mib = 1024\ndisk_gib = 4\nmax = 1\n"
            )
        };
        let cfg = crate::config::Config::parse(&format!(
            "[global]\nstate_dir = \"{dir_s}\"\nkernel = \"{file}\"\nrootfs = \"{file}\"\nfirecracker = \"{file}\"\n{}{}",
            repo("one"),
            repo("two")
        ))
        .unwrap();
        let images = crate::images::Images::none(&cfg.global);
        let clients = cfg.repos.iter().map(|r| Client::new(r).unwrap()).collect();
        let shared = Arc::new(Shared { cfg, images, clients, store: None, host_id: "h".into() });
        (Manager::new(shared, 0, watch::channel(News::default()).1), dir)
    }

    #[tokio::test]
    async fn a_registered_runner_is_only_stopped_if_the_platform_agrees() {
        use axum::http::StatusCode;
        // Runner 1 has just been given a job.
        let answer = |axum::extract::Path((_, id)): axum::extract::Path<(String, u64)>| async move {
            if id == 1 { StatusCode::UNPROCESSABLE_ENTITY } else { StatusCode::NO_CONTENT }
        };
        let app = axum::Router::new().route("/repos/alice/{repo}/actions/runners/{id}", axum::routing::delete(answer));
        let (mut m, dir) = manager("stop", app).await;
        let mut controls = Vec::new();
        // The platform has listed none of them yet; the third is not even registered.
        for (slot, id) in [(1, Some(1)), (2, Some(2)), (3, None)] {
            let (control, receiver) = watch::channel(Control::default());
            controls.push(receiver);
            let provider_id: Arc<OnceLock<u64>> = Arc::default();
            // As the task of the runner does.
            id.map(|id| provider_id.set(id));
            m.runners.insert(
                slot,
                Active {
                    repo: 0,
                    pool: 0,
                    name: format!("r{slot}"),
                    phase: Phase::Starting,
                    since: Instant::now(),
                    provider_id,
                    offline: None,
                    control,
                },
            );
        }
        for slot in 1..=3 {
            m.stop_runner(slot).await;
        }
        assert_eq!(controls.iter().map(|c| c.borrow().stop).collect::<Vec<_>>(), [false, true, true]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn repos_are_asked_at_the_same_time() {
        // Neither gets an answer before the other has asked.
        let both = Arc::new(tokio::sync::Barrier::new(2));
        let app = axum::Router::new().fallback(move || {
            let both = both.clone();
            async move {
                both.wait().await;
                axum::Json(serde_json::json!({"total_count": 0, "runners": []}))
            }
        });
        let (m, dir) = manager("parallel", app).await;
        let asked = ask_all(&m.shared, async |c| c.runners().await.is_ok());
        assert_eq!(tokio::time::timeout(Duration::from_secs(10), asked).await.unwrap(), [true, true]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_queue_that_cannot_be_read_is_not_empty() {
        let start = Instant::now();
        let at = |s: u64| start + Duration::from_secs(s);
        let job = || QueuedJob { labels: vec!["mvos".into()] };
        let mut q = Queue::default();
        assert_eq!(q.update(None, at(0)).len(), 0);
        assert_eq!(q.update(Some(vec![job(), job()]), at(10)).len(), 2);
        assert_eq!(q.update(None, at(609)).len(), 2);
        assert_eq!(q.update(None, at(610)).len(), 0, "too old to go by");
        q.update(Some(vec![job()]), at(620));
        assert_eq!(q.update(Some(vec![]), at(630)).len(), 0);
        assert_eq!(q.update(None, at(640)).len(), 0);
    }

    #[test]
    fn only_this_hosts_dead_runners_are_orphans() {
        let runner = |id, name: &str, online, busy| Runner { id, name: name.into(), online, busy };
        let seen = [
            runner(1, "mvos-aa-3-dead", false, false),
            runner(2, "mvos-aa-4-live", false, false), // its VM is still starting
            runner(3, "mvos-aa-5-busy", false, true),
            runner(4, "mvos-aa-6-up", true, false),
            runner(5, "mvos-bb-3-other-host", false, false),
            runner(6, "someone-elses", false, false),
        ];
        let ids: Vec<u64> = orphans(&seen, "mvos-aa-", &["mvos-aa-4-live"]).iter().map(|r| r.id).collect();
        assert_eq!(ids, [1]);
    }
}
