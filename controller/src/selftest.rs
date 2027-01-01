//! `mvos-controller selftest`: prove on this very machine that a snapshot can be
//! baked and restored repeatedly. Needs no CI platform and no object storage.

use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use serde_json::json;

use crate::config::RestoreMode;
use crate::images::{self, Flavor};
use crate::runner::Shared;
use crate::sys::unix_now;
use crate::vm::{Disks, GuestEvent, Vm};

const ROUNDS: usize = 5;
const NESTED_ROUNDS: usize = 2;

pub async fn run(shared: &Shared) -> Result<()> {
    let flavor = Flavor { vcpus: 1, memory_mib: 1024, disk_gib: 2, nested: false };
    rounds(shared, flavor, ROUNDS).await?;
    if shared.cfg.repos.iter().flat_map(|r| &r.pools).any(|p| p.nested_virtualization) {
        println!("again, with nested virtualisation:");
        rounds(shared, Flavor { nested: true, ..flavor }, NESTED_ROUNDS).await?;
    }
    println!("selftest passed");
    Ok(())
}

async fn rounds(shared: &Shared, flavor: Flavor, rounds: usize) -> Result<()> {
    let g = &shared.cfg.global;
    let slot = shared.bake_slot;
    let cold = g.restore == RestoreMode::Cold;
    if !cold {
        let started = Instant::now();
        shared.images.bake(flavor, slot).await?;
        println!("bake: {:.1}s (skipped if already baked)", started.elapsed().as_secs_f32());
    }
    for round in 1..=rounds {
        let dir = shared.images.snapshot_dir(flavor);
        let (scratch, mem, state) = if cold {
            (shared.images.blank_disk(flavor.disk_gib).await?, Default::default(), Default::default())
        } else {
            (dir.join("scratch.ext4"), dir.join("mem"), dir.join("vmstate"))
        };
        let disks = Disks { scratch: &scratch, cache: None, snapshot: (!cold).then_some((&mem, &state)) };
        let started = Instant::now();
        let mut vm = Vm::spawn(g, slot, flavor.size(), disks, false, None).await?;
        let mut ready_ms = 0;
        let result = async {
            if cold {
                vm.boot(flavor.size(), false, false).await?;
                images::wait_ready(&mut vm, Duration::from_secs(g.start_timeout_seconds)).await?;
            } else {
                vm.restore().await?;
            }
            ready_ms = started.elapsed().as_millis();
            // Docker is a property of the image, so one round is enough to check it.
            vm.put_metadata(&json!({
                "v": 1, "now": unix_now(), "role": "selftest", "name": "selftest", "dns": g.dns,
                "docker": round == 1 && !flavor.nested, "nested": flavor.nested,
            }))
            .await?;
            // Only a guard against hangs: a heavily nested host is ten times slower.
            tokio::time::timeout(Duration::from_secs(300), async {
                let mut hook = false;
                while let Some(event) = vm.events.recv().await {
                    match event {
                        GuestEvent::JobStarted { run_id } => hook = run_id.as_deref() == Some("4242"),
                        GuestEvent::Exit { code } => return Some((code, hook)),
                        GuestEvent::Ready => {}
                    }
                }
                None
            })
            .await
            .context("guest did not answer")?
            .context("VM stopped without a result")
        }
        .await;
        vm.destroy().await;
        // Problems the guest saw that are not snapshot failures (usually network).
        let log = g.state_dir.join("logs").join(format!("s{slot}.log"));
        for line in std::fs::read_to_string(log).unwrap_or_default().lines().filter(|l| l.starts_with("note:")) {
            println!("{line}");
        }
        let (code, hook) =
            result.with_context(|| format!("round {round} failed; see {}", g.state_dir.join("logs").display()))?;
        ensure!(
            code == 0,
            "round {round}: guest check failed with code {code}; see {}",
            g.state_dir.join("logs").display()
        );
        ensure!(hook, "round {round}: the job-started hook never reached the host");
        let total = started.elapsed().as_millis();
        println!(
            "round {round}/{rounds}: {} {ready_ms}ms, guest checks {}ms",
            if cold { "cold boot" } else { "restore" },
            total - ready_ms
        );
    }
    Ok(())
}
