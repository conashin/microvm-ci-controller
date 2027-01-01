//! The reconcile loop: compare what the platforms need with what is running.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, ensure};
use tokio::sync::{Notify, mpsc, oneshot, watch};
use tokio::task::JoinHandle;

use crate::cgroup;
use crate::config::{Config, Global, Numa, Pool, Repo, RestoreMode};
use crate::images::{Flavor, Images};
use crate::net;
use crate::numa::{self, Node, Place};
use crate::provider::{self, Client, QueuedJob, Runner};
use crate::reload::{self, Order};
use crate::runner::{self, Control, RunnerSpec, Shared, Update};
use crate::scheduler::{self, Job, PoolState};
use crate::status::{self, Change, State, Status};
use crate::storage::Store;
use crate::sys::{random_hex, unix_now};
use crate::update::{self, Calm, News};

/// A waiting runner that the platform has not seen for this long gets replaced:
/// after an outage not every runner finds its way back.
const OFFLINE_LIMIT: Duration = Duration::from_secs(5 * 60);
/// How long the last known queue stands in for one that cannot be read.
const QUEUE_KEPT: Duration = Duration::from_secs(10 * 60);
/// How long a reload waits for the memory to make a snapshot.
const ROOM_LIMIT: Duration = Duration::from_secs(30 * 60);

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
    /// The NUMA node it is bound to.
    node: Option<u32>,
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
    node: Option<u32>,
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

/// An edited `mvos.toml` while what it needs is being made. Until then the old one counts.
struct Reloading {
    cfg: Config,
    /// One per repo in `cfg`.
    clients: Vec<Arc<Client>>,
    what: String,
    /// The most a VM takes that is started to make a snapshot.
    memory_mib: u64,
    /// To tell `task` that there is room for it.
    room: Option<oneshot::Sender<()>>,
    task: JoinHandle<Result<()>>,
}

/// Create the buckets and, once there is `room`, the snapshots.
async fn prepare(
    store: Option<Arc<Store>>,
    buckets: Vec<String>,
    images: Arc<Images>,
    flavors: Vec<Flavor>,
    slot: u32,
    room: oneshot::Receiver<()>,
) -> Result<()> {
    if let Some(store) = store {
        for bucket in &buckets {
            let made = tokio::time::timeout(Duration::from_secs(60), store.ensure_bucket(bucket));
            made.await.context("the object storage does not answer")??;
        }
    }
    if !flavors.is_empty() {
        tokio::time::timeout(ROOM_LIMIT, room).await.context("there was no memory free to make a snapshot")??;
    }
    for flavor in flavors {
        images.bake(flavor, slot).await?;
    }
    Ok(())
}

/// The outcome of that, whenever there is one.
async fn prepared(reloading: &mut Option<Reloading>) -> Result<()> {
    match reloading {
        Some(r) => (&mut r.task).await.unwrap_or_else(|e| Err(e.into())),
        None => std::future::pending().await,
    }
}

/// Why `Manager::run` has returned.
#[derive(Debug, PartialEq)]
pub enum End {
    Stop,
    Restart,
}

/// Reads and checks `mvos.toml`.
pub type Load = Box<dyn Fn() -> Result<Config> + Send + Sync>;

pub struct Manager {
    shared: Arc<Shared>,
    runners: BTreeMap<u32, Active>,
    builders: HashMap<usize, Builder>,
    backoff: HashMap<(usize, usize), Backoff>,
    updates_tx: mpsc::Sender<Update>,
    updates_rx: mpsc::Receiver<Update>,
    /// Empty if VMs are not to be placed, for the reason in `numa_off` if there is one.
    nodes: Vec<Node>,
    numa_off: Option<String>,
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
    load: Load,
    reloading: Option<Reloading>,
    change: Option<Change>,
    /// Take no more jobs and start over when the last one has ended.
    restart: bool,
}

impl Manager {
    pub fn new(shared: Arc<Shared>, started: u64, news: watch::Receiver<News>, load: Load) -> Self {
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
            nodes: Vec::new(),
            numa_off: None,
            started,
            problem: None,
            errors,
            waiting,
            queues,
            news,
            calm: Calm::new(),
            installing: None,
            gave_up: None,
            load,
            reloading: None,
            change: None,
            restart: false,
        }
    }

    pub async fn run(
        mut self,
        nudge: Arc<Notify>,
        mut orders: mpsc::Receiver<Order>,
        shutdown: impl Future<Output = ()>,
    ) -> Result<End> {
        self.delete_stale_registrations().await;
        let poll = Duration::from_secs(self.shared.cfg.global.poll_seconds);
        let mut ticker = tokio::time::interval(poll);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        tokio::pin!(shutdown);
        let end = loop {
            tokio::select! {
                _ = ticker.tick() => self.reconcile().await,
                _ = nudge.notified() => self.reconcile().await,
                Some(update) = self.updates_rx.recv() => {
                    if self.apply(update) {
                        // A slot became free: refill it without waiting for the next tick.
                        self.reconcile().await;
                    }
                }
                Some(order) = orders.recv() => {
                    match order {
                        Order::Reload => self.reload(),
                        Order::Restart => self.ask_restart(),
                    }
                    self.reconcile().await;
                }
                result = prepared(&mut self.reloading) => {
                    self.finish_reload(result);
                    self.reconcile().await;
                }
                _ = &mut shutdown => break End::Stop,
            }
            if self.may_restart() {
                break End::Restart;
            }
            self.report(State::Running);
        };
        self.stop_all().await;
        if end == End::Stop {
            status::clear(&self.shared.cfg.global.state_dir);
        }
        Ok(end)
    }

    fn ask_restart(&mut self) {
        self.restart = true;
        // It does what a reload would, and need not wait for one that has made no VM yet.
        if let Some(r) = self.reloading.take_if(|r| r.memory_mib == 0 || r.room.is_some()) {
            r.task.abort();
            self.record(Err(anyhow!("a restart takes its place")));
        }
    }

    /// Whether a restart was asked for and nothing is in its way any more.
    fn may_restart(&mut self) -> bool {
        if !self.restart || !self.runners.is_empty() || self.reloading.is_some() || self.installing.is_some() {
            return false;
        }
        // It may have been edited since. Better the old one than none.
        let checked = (self.load)();
        self.restart = checked.is_ok();
        if let Err(e) = checked {
            self.record(Err(e.context("not restarting")));
        }
        self.restart
    }

    /// Note what came of a change, for the operator.
    fn record(&mut self, result: Result<String>) {
        let (ok, text) = match result {
            Ok(text) => (true, text),
            Err(e) => (false, format!("{e:#}")),
        };
        if ok {
            tracing::info!("reloaded: {text}")
        } else {
            tracing::error!("reload: {text}")
        }
        let seq = self.change.as_ref().map_or(0, |c| c.seq) + 1;
        self.change = Some(Change { seq, time: unix_now(), ok, text });
    }

    fn reload(&mut self) {
        match self.begin_reload() {
            Ok(Some(reloading)) => self.reloading = Some(reloading),
            Ok(None) => self.record(Ok("nothing has changed".into())),
            Err(e) => self.record(Err(e)),
        }
    }

    /// Compare `mvos.toml` with what is in use, and start making what it needs.
    fn begin_reload(&self) -> Result<Option<Reloading>> {
        ensure!(self.reloading.is_none(), "the reload before is not finished yet");
        ensure!(!self.restart, "a restart is waiting for jobs to end; it reads mvos.toml again");
        let old = &self.shared;
        let cfg = (self.load)()?;
        reload::check(&old.cfg, &cfg)?;
        let Some(what) = reload::describe(&old.cfg, &cfg) else { return Ok(None) };

        let mut clients = Vec::new();
        let mut buckets = Vec::new();
        for r in &cfg.repos {
            let known = old.cfg.repos.iter().zip(&old.clients).find(|(o, _)| o.name.eq_ignore_ascii_case(&r.name));
            if known.is_none() {
                buckets.push(r.slug());
            }
            let login = |r: &Repo| (r.name.clone(), r.token_file.clone(), r.github_app.clone());
            clients.push(match known {
                // It knows its token, what has not changed and how long to pause.
                Some((o, client)) if login(o) == login(r) => client.clone(),
                _ => Arc::new(Client::new(r)?),
            });
        }
        let mut flavors: Vec<Flavor> = cfg.repos.iter().flat_map(|r| &r.pools).map(Flavor::of).collect();
        flavors.sort();
        flavors.dedup();
        flavors.retain(|&f| cfg.global.restore == RestoreMode::Snapshot && !old.images.is_baked(f));
        let memory_mib = flavors.iter().map(|f| f.memory_mib as u64).max().unwrap_or(0);
        let (room, wait) = oneshot::channel();
        let task = prepare(old.store.clone(), buckets, old.images.clone(), flavors, old.bake_slot, wait);
        Ok(Some(Reloading { cfg, clients, what, memory_mib, room: Some(room), task: tokio::spawn(task) }))
    }

    fn finish_reload(&mut self, prepared: Result<()>) {
        let Some(r) = self.reloading.take() else { return };
        let result = prepared.and_then(|()| self.adopt(r.cfg.global, &r.cfg.repos, r.clients));
        self.record(result.map(|()| r.what));
    }

    /// Go on with these repos. Everything known about them is kept, and what has
    /// runners but is no longer among them leaves.
    fn adopt(&mut self, global: Global, repos: &[Repo], mut clients: Vec<Arc<Client>>) -> Result<()> {
        let old = self.shared.clone();
        let m = reload::merge(
            &old.cfg.repos,
            repos,
            |ri, pi| self.runners.values().any(|a| (a.repo, a.pool) == (ri, pi)),
            |ri| self.builders.contains_key(&ri),
        );
        let mut builder_slots = Vec::new();
        for origin in &m.origin {
            builder_slots.push(match origin {
                Some(ri) => old.builder_slots[*ri],
                None => (0..net::MAX_SLOTS)
                    .find(|s| !old.reserves(*s) && !self.runners.contains_key(s) && !builder_slots.contains(s))
                    .context("no free slot")?,
            });
        }
        clients.extend(m.origin[repos.len()..].iter().flatten().map(|&ri| old.clients[ri].clone()));

        for a in self.runners.values_mut() {
            (a.repo, a.pool) = m.pools[&(a.repo, a.pool)];
        }
        self.backoff = self.backoff.drain().filter_map(|(k, b)| Some((*m.pools.get(&k)?, b))).collect();
        let new_index = |ri: usize| m.origin.iter().position(|&origin| origin == Some(ri));
        self.builders = self.builders.drain().filter_map(|(ri, b)| Some((new_index(ri)?, b))).collect();
        let mut waiting: Vec<Vec<u32>> = m.repos.iter().map(|r| vec![0; r.pools.len()]).collect();
        for (&(ri, pi), &(nri, npi)) in &m.pools {
            waiting[nri][npi] = self.waiting[ri][pi];
        }
        self.waiting = waiting;
        self.errors = m.origin.iter().map(|o| o.and_then(|ri| self.errors[ri].take())).collect();
        self.queues = m
            .origin
            .iter()
            .map(|o| o.map(|ri| std::mem::take(&mut self.queues[ri])))
            .map(Option::unwrap_or_default)
            .collect();

        self.shared = Arc::new(Shared {
            cfg: Config { global, repos: m.repos, ..old.cfg.clone() },
            images: old.images.clone(),
            clients,
            store: old.store.clone(),
            host_id: old.host_id.clone(),
            builder_slots,
            bake_slot: old.bake_slot,
        });
        Ok(())
    }

    /// Forget what was leaving and has left.
    fn drop_departed(&mut self) {
        let cfg = &self.shared.cfg;
        if !cfg.repos.iter().any(|r| r.leaving() || r.pools.iter().any(|p| p.leaving())) {
            return;
        }
        let configured = reload::configured(&cfg.repos);
        // They come first, in the same order.
        let clients = self.shared.clients[..configured.len()].to_vec();
        if let Err(e) = self.adopt(cfg.global.clone(), &configured, clients) {
            tracing::error!("{e:#}");
        }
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
                    node: a.node,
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
        status.reloading = self.reloading.as_ref().map(|r| match (r.memory_mib, &r.room) {
            (0, _) => "preparing".into(),
            (mib, Some(_)) => format!("waiting for {mib} MiB of memory to make a snapshot"),
            (_, None) => "making snapshots".into(),
        });
        status.change = self.change.clone();
        status.restart = self.restart.then(|| {
            let busy = self.runners.values().filter(|a| a.phase == Phase::Busy).count();
            match busy {
                0 => "waiting for idle runners to stop".into(),
                _ => format!("waiting for {busy} job(s) to end; no new ones are started"),
            }
        });
        status.memory_mib = self.memory_used();
        status.numa = match &self.numa_off {
            Some(reason) => Some(format!("VMs are not placed: {reason}")),
            None => (!self.nodes.is_empty()).then(|| numa::describe(&self.nodes, &self.loads())),
        };
        status.repos = cfg
            .repos
            .iter()
            .enumerate()
            .map(|(ri, r)| status::Repo {
                name: r.name.clone(),
                error: self.errors[ri].clone(),
                builder: self.running_builders().any(|b| b == ri),
                builder_node: self.builders.get(&ri).and_then(|b| b.node),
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

    /// Read the NUMA nodes. Every time: the processors of a container can change.
    fn survey(&mut self) {
        if self.shared.cfg.global.numa == Numa::Off {
            return;
        }
        let (nodes, off) = match numa::read(numa::NODES.as_ref(), cgroup::ROOT.as_ref()) {
            Ok(nodes) => (nodes, None),
            Err(e) => (Vec::new(), Some(format!("{e:#}"))),
        };
        if let Some(reason) = &off
            && off != self.numa_off
        {
            tracing::warn!("VMs are not placed on NUMA nodes: {reason}");
        }
        (self.nodes, self.numa_off) = (nodes, off);
    }

    /// What the VMs take of the NUMA nodes.
    fn loads(&self) -> Vec<numa::Load> {
        let cfg = &self.shared.cfg;
        let runners = self.runners.values().filter_map(|a| {
            let p = &cfg.repos[a.repo].pools[a.pool];
            Some(numa::Load { node: a.node?, vcpus: p.vcpus.into(), memory_mib: p.memory_mib.into() })
        });
        let builders = self.builders.values().zip(cfg.builder.iter().cycle());
        let builders = builders.filter_map(|(b, size)| {
            Some(numa::Load { node: b.node?, vcpus: size.vcpus.into(), memory_mib: size.memory_mib.into() })
        });
        runners.chain(builders).collect()
    }

    /// Where a VM of this size goes, if that matters.
    fn place(&self, vcpus: u8, memory_mib: u32, near: Option<u32>) -> Option<Place> {
        numa::place(&self.nodes, &self.loads(), vcpus.into(), memory_mib.into(), near)
    }

    fn memory_used(&self) -> u64 {
        let builder = self.shared.cfg.builder.as_ref().map_or(0, |b| b.memory_mib as u64);
        self.runner_memory() + builder * self.running_builders().count() as u64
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
        let answers = ask_all(&shared, async |repo, client| {
            let runners = client.runners().await;
            (runners, if repo.leaving() { Ok(Vec::new()) } else { client.queued_jobs().await })
        })
        .await;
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
        self.survey();
        self.builders_tick(&queued);

        // One entry per pool, in configuration order.
        let mut keys = Vec::new();
        let mut states = Vec::new();
        let mut jobs = Vec::new();
        let now = unix_now();
        for (ri, repo) in shared.cfg.repos.iter().enumerate() {
            let mut waiting = vec![0u32; repo.pools.len()];
            for job in &queued[ri] {
                let takes = |p: &Pool| !p.leaving() && provider::pool_matches(&p.label, &job.labels);
                if let Some(pi) = repo.pools.iter().position(takes) {
                    waiting[pi] += 1;
                    let waited = Duration::from_secs(job.created.map_or(0, |t| now.saturating_sub(t)));
                    jobs.push(Job { pool: keys.len() + pi, waited });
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
                    paused: self.paused(&(ri, pi)),
                });
            }
            self.waiting[ri] = waiting;
        }
        let updating = self.yields_to_update();
        let yielding = updating || self.restart;
        if yielding {
            // Without queue and reserve, only running jobs keep their runners.
            jobs.clear();
            for s in &mut states {
                s.min_idle = 0;
            }
        }
        // VMs on their way out still hold their memory.
        let stopping = self.runners.values().filter(|a| a.phase == Phase::Stopping);
        let (held_count, mut held_mem) = stopping
            .fold((0u32, 0u64), |(n, m), a| (n + 1, m + shared.cfg.repos[a.repo].pools[a.pool].memory_mib as u64));
        if let Some(b) = &shared.cfg.builder {
            held_mem += b.memory_mib as u64 * self.builders.len().max(1) as u64;
        }
        // Not if that left nothing even without runners: then jobs could never end.
        if let Some(r) = &self.reloading
            && held_mem + r.memory_mib <= g.memory_budget_mib
        {
            held_mem += r.memory_mib;
        }
        let plan = scheduler::allocate(
            &states,
            &jobs,
            g.max_runners.saturating_sub(held_count),
            g.memory_budget_mib.saturating_sub(held_mem),
        );
        let pressure = yielding || plan.iter().any(|a| a.unmet > 0);

        // Retire first so the capacity is available to the starts below.
        for (k, &(ri, pi)) in keys.iter().enumerate() {
            let s = states[k];
            let surplus = (s.starting + s.idle + s.busy).saturating_sub(plan[k].allowed);
            if surplus > 0 {
                let now = pressure || shared.cfg.repos[ri].pools[pi].leaving();
                let delay = Duration::from_secs(if now { 0 } else { g.scale_down_delay_seconds });
                self.retire(ri, pi, surplus, delay, now).await;
            }
        }
        for (k, &(ri, pi)) in keys.iter().enumerate() {
            let s = states[k];
            let missing = plan[k].allowed.saturating_sub(s.starting + s.idle + s.busy);
            if s.paused {
                continue;
            }
            for _ in 0..missing {
                if let Err(e) = self.start(ri, pi) {
                    tracing::error!("starting a runner: {e:#}");
                }
            }
        }
        if updating && !self.restart && self.runners.is_empty() && self.installing.is_none() {
            self.install_update();
        }
        let used = self.memory_used();
        if let Some(r) = &mut self.reloading
            && used + r.memory_mib <= g.memory_budget_mib
            && let Some(room) = r.room.take()
        {
            let _ = room.send(());
        }
        self.drop_departed();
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

    /// Whether this (repo, pool) gets no new runners for now, after repeated failures.
    fn paused(&self, key: &(usize, usize)) -> bool {
        self.backoff.get(key).and_then(|b| b.until).is_some_and(|t| t > Instant::now())
    }

    fn start(&mut self, repo: usize, pool: usize) -> Result<()> {
        let shared = self.shared.clone();
        let free = |s: &u32| !shared.reserves(*s) && !self.runners.contains_key(s);
        let Some(slot) = (0..net::MAX_SLOTS).find(free) else {
            anyhow::bail!("no free slot");
        };
        let name = format!("mvos-{}-{slot}-{}", shared.host_id, random_hex(3)?);
        let (control, receiver) = watch::channel(Control::default());
        tracing::info!(runner = name, repo = shared.cfg.repos[repo].name, "starting");
        let provider_id = Arc::new(OnceLock::new());
        let p = &shared.cfg.repos[repo].pools[pool];
        let place = self.place(p.vcpus, p.memory_mib, self.builders.get(&repo).and_then(|b| b.node));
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
                node: place.as_ref().map(|p| p.node),
            },
        );
        let spec = RunnerSpec { slot, repo, pool, name, provider_id, place };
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
            let leaving = self.shared.cfg.repos[repo].leaving();
            let idle_limit = Duration::from_secs(cfg.idle_timeout_minutes * 60);
            match self.builders.get_mut(&repo) {
                Some(b) if needed => b.last_needed = Instant::now(),
                Some(b) if leaving || b.last_needed.elapsed() > idle_limit => {
                    b.control.send_modify(|c| c.stop = true);
                }
                None if needed => {
                    let used = self.runner_memory() + cfg.memory_mib as u64 * (self.builders.len() as u64 + 1);
                    if used > self.shared.cfg.global.memory_budget_mib {
                        tracing::warn!(repo = self.shared.cfg.repos[repo].name, "no memory for its builder yet");
                        continue;
                    }
                    let (control, receiver) = watch::channel(Control::default());
                    let place = self.place(cfg.vcpus, cfg.memory_mib, None);
                    let node = place.as_ref().map(|p| p.node);
                    let task = tokio::spawn(runner::run_builder(self.shared.clone(), repo, place, receiver));
                    self.builders.insert(repo, Builder { control, node, task, last_needed: Instant::now() });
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
        ask_all(&self.shared, async |_, client| match client.runners().await {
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
async fn ask_all<T>(shared: &Shared, ask: impl AsyncFn(&Repo, &Client) -> T) -> Vec<T> {
    futures_util::future::join_all(shared.cfg.repos.iter().zip(&shared.clients).map(|(r, c)| ask(r, c))).await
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
            node: None,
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
        let text = format!(
            "[global]\nrestore = \"cold\"\nstate_dir = \"{dir_s}\"\nkernel = \"{file}\"\nrootfs = \"{file}\"\nfirecracker = \"{file}\"\n{}{}",
            repo("one"),
            repo("two")
        );
        let path = dir.join("mvos.toml");
        std::fs::write(&path, text).unwrap();
        let load: Load = Box::new(move || Config::load(&path));
        let cfg = load().unwrap();
        let images = Arc::new(Images::none(&cfg.global));
        let clients = cfg.repos.iter().map(|r| Arc::new(Client::new(r).unwrap())).collect();
        let (host_id, builder_slots) = ("h".into(), vec![0, 1]);
        let shared = Arc::new(Shared { cfg, images, clients, store: None, host_id, builder_slots, bake_slot: 2 });
        (Manager::new(shared, 0, watch::channel(News::default()).1, load), dir)
    }

    fn add_runner(m: &mut Manager, slot: u32, repo: usize, phase: Phase) -> watch::Receiver<Control> {
        let (control, receiver) = watch::channel(Control::default());
        let (name, since) = (format!("r{slot}"), Instant::now());
        let a = Active {
            repo,
            pool: 0,
            name,
            phase,
            since,
            provider_id: Arc::default(),
            offline: None,
            control,
            node: None,
        };
        m.runners.insert(slot, a);
        receiver
    }

    /// Change `mvos.toml` and do what the loop does, without asking the platforms.
    async fn edit(m: &mut Manager, dir: &std::path::Path, change: impl Fn(String) -> String) -> Change {
        let path = dir.join("mvos.toml");
        std::fs::write(&path, change(std::fs::read_to_string(&path).unwrap())).unwrap();
        m.reload();
        if m.reloading.is_some() {
            let result = prepared(&mut m.reloading).await;
            m.finish_reload(result);
        }
        m.change.clone().unwrap()
    }

    #[tokio::test]
    async fn a_reload_leaves_running_jobs_and_other_repos_alone() {
        let (mut m, dir) = manager("reload", axum::Router::new()).await;
        let slots = [(3, 0, Phase::Busy), (4, 1, Phase::Idle), (5, 1, Phase::Busy)];
        let controls: Vec<_> = slots.map(|(slot, repo, phase)| add_runner(&mut m, slot, repo, phase)).into();
        let (one, two) = (m.shared.clients[0].clone(), m.shared.clients[1].clone());
        m.errors[1] = Some("e".into());
        m.waiting = vec![vec![1], vec![2]];
        m.backoff.insert((1, 0), Backoff::default());

        // One becomes another, three is new and comes first.
        let c = edit(&mut m, &dir, |t| {
            let (global, repos) = t.split_once("[[repo]]").unwrap();
            let (one, two) = repos.split_once("[[repo]]").unwrap();
            let three = one.replace("alice/one", "alice/three");
            format!("{global}[[repo]]{three}[[repo]]{two}[[repo]]{}", one.replace("1024", "2048"))
        })
        .await;
        assert_eq!((c.seq, c.ok, c.text.as_str()), (1, true, "added alice/three; changed alice/one"));
        let pools = |m: &Manager| -> Vec<(String, Vec<(u32, u32)>)> {
            let repos = m.shared.cfg.repos.iter();
            repos.map(|r| (r.name.clone(), r.pools.iter().map(|p| (p.memory_mib, p.max)).collect())).collect()
        };
        let [a, b, c] = ["alice/three", "alice/two", "alice/one"].map(String::from);
        assert_eq!(
            pools(&m),
            [(a.clone(), vec![(1024, 1)]), (b.clone(), vec![(1024, 1)]), (c.clone(), vec![(2048, 1), (1024, 0)])]
        );
        let places = |m: &Manager| m.runners.values().map(|a| (a.repo, a.pool)).collect::<Vec<_>>();
        assert_eq!(places(&m), [(2, 1), (1, 0), (1, 0)]);
        // Slots 0 to 5 are taken.
        assert_eq!(m.shared.builder_slots, [6, 1, 0]);
        assert!(Arc::ptr_eq(&m.shared.clients[1], &two) && Arc::ptr_eq(&m.shared.clients[2], &one));
        assert_eq!((&m.errors, &m.waiting), (&vec![None, Some("e".into()), None], &vec![vec![0], vec![2], vec![0, 1]]));
        assert!(m.backoff.contains_key(&(1, 0)) && m.backoff.len() == 1);
        assert_eq!(m.runner_memory(), 3072);

        // A file that cannot be used changes nothing.
        let before = pools(&m);
        let change = edit(&mut m, &dir, |t| t.replace("max = 1", "max = 0")).await;
        assert!(!change.ok && change.seq == 2 && pools(&m) == before, "{change:?}");
        let change = edit(&mut m, &dir, |t| t.replace("max = 0", "max = 1").replace("\"cold\"", "\"snapshot\"")).await;
        assert!(!change.ok && change.text.contains("controller restart") && pools(&m) == before, "{change:?}");

        // Two is removed: it stays until both of its runners are gone.
        let change = edit(&mut m, &dir, |t| {
            let t = t.replace("\"snapshot\"", "\"cold\"");
            let parts: Vec<&str> = t.split("[[repo]]").filter(|p| !p.contains("alice/two")).collect();
            parts.join("[[repo]]")
        })
        .await;
        assert_eq!(change.text, "removed alice/two");
        assert_eq!(pools(&m)[2], (b.clone(), vec![(1024, 0)]));
        assert_eq!((m.shared.builder_slots.clone(), places(&m)), (vec![6, 0, 1], vec![(1, 1), (2, 0), (2, 0)]));
        for slot in [3, 4] {
            m.runners.remove(&slot);
            m.drop_departed();
        }
        assert_eq!(pools(&m), [(a.clone(), vec![(1024, 1)]), (c.clone(), vec![(2048, 1)]), (b, vec![(1024, 0)])]);
        m.runners.remove(&5);
        m.drop_departed();
        assert_eq!(pools(&m), [(a, vec![(1024, 1)]), (c, vec![(2048, 1)])]);
        assert!(controls.iter().all(|c| !c.borrow().stop));
        assert_eq!(edit(&mut m, &dir, |t| t).await.text, "nothing has changed");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn a_runner_goes_to_the_node_of_its_builder() {
        let (mut m, dir) = manager("numa", axum::Router::new()).await;
        assert!(m.place(1, 1024, Some(0)).is_none() && m.loads().is_empty(), "off");
        m.nodes = numa::tests::nodes(2, 8);
        for (slot, repo, node) in [(3, 0, Some(0)), (4, 1, None)] {
            add_runner(&mut m, slot, repo, Phase::Busy);
            m.runners.get_mut(&slot).unwrap().node = node;
        }
        assert_eq!(numa::describe(&m.nodes, &m.loads()), "node 0 has 1 vCPUs on 8 CPUs, node 1 has 0 vCPUs on 8 CPUs");
        assert_eq!(m.place(1, 1024, None).unwrap().node, 1);
        assert_eq!(m.place(1, 1024, Some(0)).unwrap().node, 0);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn a_restart_waits_for_jobs_and_a_usable_file() {
        let (mut m, dir) = manager("restart", axum::Router::new()).await;
        assert!(!m.may_restart(), "nobody asked");
        add_runner(&mut m, 3, 0, Phase::Busy);
        m.restart = true;
        assert!(!m.may_restart());
        // It would read the file again anyway.
        assert!(!edit(&mut m, &dir, |t| t).await.ok);
        // One that waits for memory gives way, or both would wait for ever.
        let (room, wait) = oneshot::channel::<()>();
        let task = tokio::spawn(async move { Ok(wait.await?) });
        let (cfg, clients) = (m.shared.cfg.clone(), m.shared.clients.clone());
        m.reloading = Some(Reloading { cfg, clients, what: "x".into(), memory_mib: 1, room: Some(room), task });
        m.ask_restart();
        assert!(m.reloading.is_none() && m.change.as_ref().unwrap().text == "a restart takes its place");
        m.runners.clear();
        let path = dir.join("mvos.toml");
        let text = std::fs::read_to_string(&path).unwrap();
        std::fs::write(&path, "[global").unwrap();
        assert!(!m.may_restart() && !m.restart, "called off");
        assert!(m.change.as_ref().unwrap().text.starts_with("not restarting: "));
        std::fs::write(&path, text).unwrap();
        m.restart = true;
        assert!(m.may_restart());
        std::fs::remove_dir_all(dir).unwrap();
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
            controls.push(add_runner(&mut m, slot, 0, Phase::Starting));
            // As the task of the runner does.
            id.map(|id| m.runners[&slot].provider_id.set(id));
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
        let asked = ask_all(&m.shared, async |_, c| c.runners().await.is_ok());
        assert_eq!(tokio::time::timeout(Duration::from_secs(10), asked).await.unwrap(), [true, true]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_queue_that_cannot_be_read_is_not_empty() {
        let start = Instant::now();
        let at = |s: u64| start + Duration::from_secs(s);
        let job = || QueuedJob { created: None, labels: vec!["mvos".into()] };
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
