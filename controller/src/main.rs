mod auth;
mod certs;
mod cgroup;
mod config;
mod images;
mod manager;
mod net;
mod numa;
mod provider;
mod reload;
mod runner;
mod scheduler;
mod selftest;
mod status;
mod storage;
mod sys;
mod update;
mod vm;
mod webhook;

use std::collections::BTreeSet;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, bail, ensure};
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::{Notify, mpsc};

use crate::config::{Config, Numa, RestoreMode};
use crate::reload::Order;
use crate::runner::Shared;
use crate::status::{State, Status};

const USAGE: &str = "usage: mvos-controller [--config FILE] <run | status | reload | restart | bake | selftest | check-config | cleanup>";

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .with_ansi(false)
        .init();
    let mut args = std::env::args().skip(1);
    let mut path = PathBuf::from("/etc/mvos/mvos.toml");
    let mut command = None;
    while let Some(a) = args.next() {
        match a.as_str() {
            "--config" | "-c" => path = args.next().context(USAGE)?.into(),
            "--version" | "-V" => {
                println!("mvos-controller {}", env!("CARGO_PKG_VERSION"));
                return Ok(());
            }
            "run" | "status" | "reload" | "restart" | "bake" | "selftest" | "check-config" | "cleanup"
                if command.is_none() =>
            {
                command = Some(a)
            }
            _ => bail!("{USAGE}"),
        }
    }
    let command = command.context(USAGE)?;
    let cfg = match command.as_str() {
        "check-config" | "reload" | "restart" => load_checked(&path)?,
        _ => Config::load(&path)?,
    };
    match command.as_str() {
        "check-config" => {
            println!("{}: ok, {} repo(s)", path.display(), cfg.repos.len());
            return Ok(());
        }
        "status" => return status::show(&cfg.global),
        "reload" => return reload::request(&cfg.global, Order::Reload).await,
        "restart" => return reload::request(&cfg.global, Order::Restart).await,
        "cleanup" => {}
        _ => require_nested_kvm(&cfg)?,
    }

    let lock = lock(&cfg.global.state_dir)?;
    cleanup_host(&cfg).await;
    if command == "cleanup" {
        return Ok(());
    }
    net::require_firewall().await?;
    if cfg.global.cgroups {
        cgroup::delegate(Path::new(cgroup::ROOT), cfg.global.numa == Numa::Auto)?;
    }
    let started = sys::unix_now();
    if command == "run" {
        Status::new(&cfg.global, State::Starting, started).save(&cfg.global.state_dir);
    }

    let shared = build_shared(cfg, command == "run").await?;
    if command == "selftest" {
        return selftest::run(&shared).await;
    }
    if command == "bake" || shared.cfg.global.restore == RestoreMode::Snapshot {
        for flavor in flavors(&shared) {
            shared.images.bake(flavor, shared.bake_slot).await?;
        }
    }
    if command == "bake" {
        return Ok(());
    }
    // Every release brings its own, and they are as large as the guests' memory.
    let used: Vec<PathBuf> = flavors(&shared).into_iter().map(|f| shared.images.snapshot_dir(f)).collect();
    shared.images.remove_other_snapshots(&used).await?;

    let nudge = Arc::new(Notify::new());
    if let Some(w) = &shared.cfg.webhook {
        webhook::serve(w, nudge.clone()).await?;
    }
    let (news_tx, news) = tokio::sync::watch::channel(update::News::default());
    if let Some(u) = &shared.cfg.update {
        tokio::spawn(update::watch(u.clone(), shared.cfg.global.state_dir.clone(), news_tx));
    }
    let mut term = signal(SignalKind::terminate())?;
    let mut int = signal(SignalKind::interrupt())?;
    let mut hup = signal(SignalKind::hangup())?;
    let mut usr1 = signal(SignalKind::user_defined1())?;
    let (orders_tx, orders) = mpsc::channel(8);
    tokio::spawn(async move {
        loop {
            let order = tokio::select! {
                _ = hup.recv() => Order::Reload,
                _ = usr1.recv() => Order::Restart,
            };
            if orders_tx.send(order).await.is_err() {
                return;
            }
        }
    });
    let end = manager::Manager::new(shared, started, news, Box::new(move || load_checked(&path)))
        .run(nudge, orders, async move {
            tokio::select! {
                _ = term.recv() => {}
                _ = int.recv() => {}
            }
        })
        .await?;
    drop(lock);
    match end {
        manager::End::Stop => Ok(()),
        // In place: the supervisor counts how often it has to start this again,
        // and gives up after a while.
        manager::End::Restart => {
            let mut args = std::env::args_os();
            let program = args.next().context("no program name")?;
            Err(std::process::Command::new(program).args(args).exec()).context("starting again")
        }
    }
}

/// The configuration, if the controller could run with it.
fn load_checked(path: &Path) -> Result<Config> {
    let cfg = Config::load(path)?;
    require_nested_kvm(&cfg)?;
    for app in cfg.repos.iter().filter_map(|r| r.github_app.as_ref()) {
        auth::App::new(app)?;
    }
    for file in cfg.repos.iter().filter_map(|r| r.token_file.as_ref()) {
        provider::read_token(file)?;
    }
    Ok(cfg)
}

/// A pool with `nested_virtualization` needs a host whose KVM offers it. Without
/// this check its guests would start and just not find the CPU feature.
fn require_nested_kvm(cfg: &Config) -> Result<()> {
    let Some((repo, pool)) =
        cfg.repos.iter().find_map(|r| r.pools.iter().find(|p| p.nested_virtualization).map(|p| (&r.name, &p.label)))
    else {
        return Ok(());
    };
    let on = ["kvm_intel", "kvm_amd"].iter().any(|module| {
        std::fs::read_to_string(format!("/sys/module/{module}/parameters/nested"))
            .is_ok_and(|v| matches!(v.trim(), "Y" | "1"))
    });
    ensure!(
        on,
        "{repo} pool {pool:?} sets nested_virtualization, but nested KVM is off on this host. In a VM, run \
         install.sh again with NESTED=1; in a container, turn it on in the host's KVM module (see README.md)"
    );
    Ok(())
}

fn flavors(shared: &Shared) -> BTreeSet<images::Flavor> {
    let pools = shared.cfg.repos.iter().enumerate().flat_map(|(ri, r)| (0..r.pools.len()).map(move |pi| (ri, pi)));
    pools.map(|(ri, pi)| shared.flavor(ri, pi)).collect()
}

async fn build_shared(cfg: Config, online: bool) -> Result<Arc<Shared>> {
    let images = images::Images::prepare(&cfg.global).await?;
    let host_id_file = cfg.global.state_dir.join("host-id");
    let host_id = match std::fs::read_to_string(&host_id_file) {
        Ok(id) => id.trim().to_string(),
        Err(_) => {
            let id = sys::random_hex(3)?;
            std::fs::write(&host_id_file, &id)?;
            id
        }
    };
    let mut clients = Vec::new();
    let mut store = None;
    // Baking needs no platform or storage credentials.
    if online {
        for repo in &cfg.repos {
            clients.push(Arc::new(provider::Client::new(repo)?));
        }
        if let Some(s) = &cfg.storage {
            let s = storage::Store::new(s)?;
            for repo in &cfg.repos {
                s.ensure_bucket(&repo.slug()).await?;
            }
            store = Some(Arc::new(s));
        }
    }
    let bake_slot = cfg.repos.len() as u32;
    let builder_slots = (0..bake_slot).collect();
    Ok(Arc::new(Shared { cfg, images: Arc::new(images), clients, store, host_id, builder_slots, bake_slot }))
}

/// Only one controller may own the state directory.
fn lock(state_dir: &Path) -> Result<std::fs::File> {
    std::fs::create_dir_all(state_dir)?;
    let file = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(state_dir.join("lock"))?;
    file.try_lock().context("another mvos-controller is already running")?;
    Ok(file)
}

/// Kill VMs and remove namespaces that a crashed controller left behind.
async fn cleanup_host(cfg: &Config) {
    let jails = cfg.global.state_dir.join("jail");
    if let Ok(entries) = std::fs::read_dir("/proc") {
        for entry in entries.flatten() {
            let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else { continue };
            // A jailed Firecracker has its chroot under our jail directory.
            if std::fs::read_link(format!("/proc/{pid}/root")).is_ok_and(|r| r.starts_with(&jails)) {
                let _ = sys::run("kill", &["-9", &pid.to_string()]).await;
            }
        }
    }
    if let Ok(list) = sys::run("ip", &["netns", "list"]).await {
        for slot in list.lines().filter_map(|l| l.split_whitespace().next()?.strip_prefix("mv")?.parse().ok()) {
            net::teardown(slot).await;
        }
    }
    for dir in ["jail", "work"] {
        let _ = vm::remove_dir(&cfg.global.state_dir.join(dir)).await;
    }
}
