//! `mvos-controller status`. The running controller keeps `status.json` in the
//! state directory up to date; the command reads it, so it needs no socket and
//! never disturbs the controller.

use std::fmt::Write as _;
use std::io::{Read, Seek, SeekFrom, Write as _};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::config::Global;
use crate::sys::unix_now;

const RESULTS_SHOWN: usize = 5;

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    /// Preparing images and snapshots, no runners yet.
    Starting,
    Running,
    Stopping,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Status {
    pub version: String,
    pub pid: u32,
    pub state: State,
    /// Unix times.
    pub started: u64,
    pub updated: u64,
    /// Why no runners are being started, if that is so.
    pub problem: Option<String>,
    /// About a newer release.
    #[serde(default)]
    pub update: Option<String>,
    /// How far a reload is, while there is one.
    #[serde(default)]
    pub reloading: Option<String>,
    /// What the last one came to.
    #[serde(default)]
    pub change: Option<Change>,
    /// What a restart is waiting for, if one was asked for.
    #[serde(default)]
    pub restart: Option<String>,
    /// How the VMs are spread over the NUMA nodes, or why they are not.
    #[serde(default)]
    pub numa: Option<String>,
    pub max_runners: u32,
    pub memory_mib: u64,
    pub memory_budget_mib: u64,
    pub repos: Vec<Repo>,
}

/// The answer to `mvos-controller reload`, or why a restart was called off.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Change {
    /// Counts up.
    pub seq: u64,
    pub time: u64,
    pub ok: bool,
    pub text: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Repo {
    pub name: String,
    /// What went wrong when the platform was last asked.
    pub error: Option<String>,
    pub builder: bool,
    #[serde(default)]
    pub builder_node: Option<u32>,
    pub pools: Vec<Pool>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Pool {
    pub label: String,
    pub min_idle: u32,
    /// 0 if it is leaving: `mvos.toml` has changed.
    pub max: u32,
    /// Jobs waiting on the platform.
    pub queued: u32,
    /// Unix time until which no runner is started, after repeated failures.
    pub paused_until: Option<u64>,
    pub runners: Vec<Runner>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Runner {
    pub name: String,
    pub slot: u32,
    pub phase: String,
    /// Unix time the phase began.
    pub since: u64,
    /// The NUMA node it is bound to.
    #[serde(default)]
    pub node: Option<u32>,
}

impl Status {
    pub fn new(g: &Global, state: State, started: u64) -> Self {
        Self {
            version: env!("CARGO_PKG_VERSION").into(),
            pid: std::process::id(),
            state,
            started,
            updated: unix_now(),
            problem: None,
            update: None,
            reloading: None,
            change: None,
            restart: None,
            numa: None,
            max_runners: g.max_runners,
            memory_mib: 0,
            memory_budget_mib: g.memory_budget_mib,
            repos: Vec::new(),
        }
    }

    /// Replace the file in one step, so a reader never sees half of it.
    pub fn save(&self, state_dir: &Path) {
        let path = file(state_dir);
        let tmp = path.with_extension("new");
        let result = serde_json::to_vec(self)
            .map_err(std::io::Error::from)
            .and_then(|text| std::fs::write(&tmp, text))
            .and_then(|()| std::fs::rename(&tmp, &path));
        if let Err(e) = result {
            tracing::warn!("writing {}: {e}", path.display());
        }
    }
}

fn file(state_dir: &Path) -> PathBuf {
    state_dir.join("status.json")
}

pub fn clear(state_dir: &Path) {
    let _ = std::fs::remove_file(file(state_dir));
}

/// What the running controller last said. An error if none is running.
pub fn read(g: &Global) -> Result<Status> {
    let text = match std::fs::read(file(&g.state_dir)) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => bail!("the controller is not running"),
        Err(e) => return Err(e).context("reading status.json"),
    };
    let status: Status = serde_json::from_slice(&text).context("status.json was written by another version")?;
    if !alive(status.pid) {
        bail!("the controller is not running; it last reported {} ago", age(unix_now(), status.updated));
    }
    Ok(status)
}

/// Print the state of the controller. An error, so a non-zero exit, unless it is
/// running and up to date.
pub fn show(g: &Global) -> Result<()> {
    let status = read(g)?;
    let now = unix_now();
    let text = render(&status, &last_results(&g.state_dir.join("results.jsonl")), now);
    // Not `print!`, which panics when piped into something like `head`.
    let _ = std::io::stdout().write_all(text.as_bytes());
    // One round asks each platform two questions, which may take 30 seconds each to fail.
    let limit = g.poll_seconds * 3 + 60 * (status.repos.len() as u64 + 1);
    if status.state == State::Running && now.saturating_sub(status.updated) > limit {
        bail!("the controller is stuck: its last update was {} ago", age(now, status.updated));
    }
    Ok(())
}

/// Process ids are reused, after a reboot above all, so check what it is.
fn alive(pid: u32) -> bool {
    pid != std::process::id()
        && std::fs::read_to_string(format!("/proc/{pid}/comm")).is_ok_and(|c| c.trim_end() == "mvos-controller")
}

/// The last few verdicts, newest first.
fn last_results(path: &Path) -> Vec<Value> {
    let read = || -> std::io::Result<Vec<u8>> {
        let mut f = std::fs::File::open(path)?;
        let len = f.metadata()?.len();
        f.seek(SeekFrom::Start(len.saturating_sub(16 * 1024)))?;
        let mut tail = Vec::new();
        f.read_to_end(&mut tail)?;
        Ok(tail)
    };
    let tail = read().unwrap_or_default();
    // The first line may be cut off; then it does not parse.
    let lines = String::from_utf8_lossy(&tail);
    lines.lines().rev().filter_map(|l| serde_json::from_str(l).ok()).take(RESULTS_SHOWN).collect()
}

fn age(now: u64, then: u64) -> String {
    let s = now.saturating_sub(then);
    match s {
        0..60 => format!("{s}s"),
        60..3600 => format!("{}m", s / 60),
        3600..86400 => format!("{}h{}m", s / 3600, s % 3600 / 60),
        _ => format!("{}d{}h", s / 86400, s % 86400 / 3600),
    }
}

fn render(status: &Status, results: &[Value], now: u64) -> String {
    let mut out = String::new();
    // Writing to a String cannot fail.
    let mut line = |text: String| writeln!(out, "{text}").unwrap_or_default();
    let state = match status.state {
        State::Starting => "starting (preparing images and snapshots)",
        State::Running => "running",
        State::Stopping => "stopping",
    };
    line(format!(
        "mvos-controller {}: {state}, up {}, pid {}, updated {} ago",
        status.version,
        age(now, status.started),
        status.pid,
        age(now, status.updated)
    ));
    if let Some(p) = &status.problem {
        line(format!("PROBLEM: {p}"));
    }
    if let Some(u) = &status.update {
        line(format!("update: {u}"));
    }
    if let Some(r) = &status.restart {
        line(format!("restart: {r}"));
    }
    if let Some(r) = &status.reloading {
        line(format!("reload: {r}"));
    } else if let Some(c) = &status.change {
        let failed = if c.ok { "" } else { "FAILED, " };
        line(format!("reload: {failed}{} ago: {}", age(now, c.time), c.text));
    }
    let runners: usize = status.repos.iter().flat_map(|r| &r.pools).map(|p| p.runners.len()).sum();
    line(format!(
        "runners {runners}/{}, memory {}/{} MiB",
        status.max_runners, status.memory_mib, status.memory_budget_mib
    ));
    if let Some(n) = &status.numa {
        line(format!("numa: {n}"));
    }
    let on = |node: Option<u32>| node.map_or(String::new(), |n| format!(", node {n}"));
    for repo in &status.repos {
        let builder =
            if repo.builder { format!("  (builder started{})", on(repo.builder_node)) } else { String::new() };
        line(format!("\n{}{builder}", repo.name));
        if let Some(e) = &repo.error {
            line(format!("  PROBLEM: {e}"));
        }
        for pool in &repo.pools {
            let paused = match pool.paused_until {
                Some(t) if t > now => format!(", PAUSED for {} after failures", age(t, now)),
                _ => String::new(),
            };
            if pool.max == 0 {
                line(format!("  {}: {} left from before the reload", pool.label, pool.runners.len()));
            } else {
                line(format!(
                    "  {}: {} of max {}, min_idle {}, {} queued{paused}",
                    pool.label,
                    pool.runners.len(),
                    pool.max,
                    pool.min_idle,
                    pool.queued
                ));
            }
            for r in &pool.runners {
                line(format!("    {:<9} {:>7}  {}{}", r.phase, age(now, r.since), r.name, on(r.node)));
            }
        }
    }
    if !results.is_empty() {
        line("\nlast results".into());
    }
    for r in results {
        let text = |key: &str| r[key].as_str().unwrap_or("-").to_string();
        let verdict = match (r["passed"].as_bool(), r["timed_out"].as_bool()) {
            (Some(true), _) => "passed".into(),
            (_, Some(true)) => "timed out".into(),
            _ => format!("not passed ({})", r["conclusion"].as_str().unwrap_or("no conclusion")),
        };
        let when = age(now, r["time"].as_u64().unwrap_or(now));
        line(format!("  {when:>7} ago  {} {}  {verdict}  {}", text("repo"), text("pool"), text("runner")));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sample() -> Status {
        let mut s = Status::new(&Global::default(), State::Running, 1000);
        s.updated = 8000;
        s.memory_mib = 4096;
        s.update = Some("9.9.9 is available".into());
        s.restart = Some("waiting for 1 job(s)".into());
        s.numa = Some("node 0 has 2 vCPUs".into());
        s.change = Some(Change { seq: 1, time: 7705, ok: false, text: "no such file".into() });
        s.repos.push(Repo {
            name: "alice/app".into(),
            error: Some("listing runners: 401 Unauthorized".into()),
            builder: true,
            builder_node: Some(0),
            pools: vec![Pool {
                label: "mvos".into(),
                min_idle: 1,
                max: 4,
                queued: 2,
                paused_until: Some(8045),
                runners: vec![Runner {
                    name: "mvos-aa-3-bb".into(),
                    slot: 3,
                    phase: "busy".into(),
                    since: 7700,
                    node: Some(1),
                }],
            }],
        });
        s
    }

    #[test]
    fn shows_what_an_operator_looks_for() {
        let text = serde_json::to_vec(&sample()).unwrap();
        let status: Status = serde_json::from_slice(&text).unwrap();
        let result = json!({"time": 7000, "repo": "alice/app", "pool": "mvos", "runner": "mvos-aa-1-cc",
            "conclusion": "failure", "timed_out": false, "passed": false});
        let shown = render(&status, &[result], 8005);
        for expected in [
            "running, up 1h56m",
            "updated 5s ago",
            "update: 9.9.9 is available",
            "restart: waiting for 1 job(s)",
            "reload: FAILED, 5m ago: no such file",
            "runners 1/8, memory 4096/32768 MiB",
            "numa: node 0 has 2 vCPUs",
            "alice/app  (builder started, node 0)",
            "PROBLEM: listing runners: 401",
            "mvos: 1 of max 4, min_idle 1, 2 queued, PAUSED for 40s",
            "busy           5m  mvos-aa-3-bb, node 1",
            "16m ago  alice/app mvos  not passed (failure)  mvos-aa-1-cc",
        ] {
            assert!(shown.contains(expected), "{expected:?} is missing from:\n{shown}");
        }
    }

    #[test]
    fn a_dead_or_reused_pid_is_not_the_controller() {
        assert!(!alive(std::process::id()));
        assert!(!alive(1));
        assert!(!alive(u32::MAX));
    }

    #[test]
    fn results_come_newest_first_and_a_cut_line_is_skipped() {
        let path = std::env::temp_dir().join(format!("mvos-results-test-{}", std::process::id()));
        let lines: String = (0..200).map(|i| format!("{{\"time\":{i},\"pad\":\"{}\"}}\n", "x".repeat(200))).collect();
        std::fs::write(&path, lines).unwrap();
        let times: Vec<u64> = last_results(&path).iter().filter_map(|r| r["time"].as_u64()).collect();
        assert_eq!(times, [199, 198, 197, 196, 195]);
        std::fs::remove_file(&path).unwrap();
        assert!(last_results(&path).is_empty());
    }
}
