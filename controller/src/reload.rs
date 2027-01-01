//! Taking in an edited `mvos.toml` while jobs are running.
//!
//! A runner keeps the configuration it was started with. What changes is which
//! runners the manager wants: pools that are gone or different stay on the list
//! as *leaving*, without room for new runners, until their last job has ended.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use anyhow::{Result, bail, ensure};

use crate::config::{Config, Global, Pool, Repo};
use crate::status::{self, State};
use crate::sys::run;

/// What an operator can ask of the running controller.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Order {
    /// Take in the repos of `mvos.toml`.
    Reload,
    /// Start over as soon as no job is running.
    Restart,
}

/// Refuse what was set up once and for all when the controller started.
pub fn check(old: &Config, new: &Config) -> Result<()> {
    const RESTART: &str = "takes effect with `mvos-controller restart`";
    let fixed = |g: &Global| Global {
        max_runners: 0,
        memory_budget_mib: 0,
        scale_down_delay_seconds: 0,
        idle_max_age_minutes: 0,
        ..g.clone()
    };
    ensure!(
        fixed(&old.global) == fixed(&new.global),
        "a change of [global] {RESTART}, except for max_runners, memory_budget_mib, scale_down_delay_seconds and \
         idle_max_age_minutes"
    );
    for (section, same) in [
        ("storage", old.storage == new.storage),
        ("builder", old.builder == new.builder),
        ("webhook", old.webhook == new.webhook),
        ("update", old.update == new.update),
    ] {
        ensure!(same, "a change of [{section}] {RESTART}");
    }
    for r in &new.repos {
        // Its runners are registered there, and there is one builder for both.
        if let Some(o) = find(&old.repos, r).map(|i| &old.repos[i]) {
            ensure!(
                (o.provider, &o.api_url) == (r.provider, &r.api_url),
                "{}: a change of provider or api_url {RESTART}",
                r.name
            );
        }
    }
    Ok(())
}

/// The same repository, whatever its settings.
fn find(repos: &[Repo], r: &Repo) -> Option<usize> {
    repos.iter().position(|o| o.name.eq_ignore_ascii_case(&r.name))
}

/// Everything but the pools.
fn settings(r: &Repo) -> Repo {
    Repo { pools: Vec::new(), ..r.clone() }
}

/// A pool that only finishes what it has started.
fn leaving(p: &Pool) -> Pool {
    Pool { min_idle: 0, max: 0, ..p.clone() }
}

/// The repos without what is leaving, as they are in `mvos.toml`.
pub fn configured(repos: &[Repo]) -> Vec<Repo> {
    let current = |r: &Repo| r.pools.iter().filter(|p| !p.leaving()).cloned().collect();
    repos.iter().filter(|r| !r.leaving()).map(|r| Repo { pools: current(r), ..r.clone() }).collect()
}

/// For the operator: what differs. `None` if nothing does.
pub fn describe(old: &Config, new: &Config) -> Option<String> {
    let before = configured(&old.repos);
    let names = |list: Vec<&Repo>| list.iter().map(|r| r.name.as_str()).collect::<Vec<_>>().join(", ");
    let added = new.repos.iter().filter(|r| find(&before, r).is_none()).collect();
    let changed = new.repos.iter().filter(|r| find(&before, r).is_some_and(|i| before[i] != **r)).collect();
    let removed = before.iter().filter(|r| find(&new.repos, r).is_none()).collect();
    let mut parts: Vec<String> = [("added", added), ("changed", changed), ("removed", removed)]
        .into_iter()
        .filter(|(_, list): &(_, Vec<&Repo>)| !list.is_empty())
        .map(|(what, list)| format!("{what} {}", names(list)))
        .collect();
    if old.global != new.global {
        parts.push("changed the limits in [global]".into());
    }
    if parts.is_empty() && before != new.repos {
        parts.push("changed the order of the repos".into());
    }
    (!parts.is_empty()).then(|| parts.join("; "))
}

/// The repos to go on with.
#[derive(Debug)]
pub struct Merged {
    /// The new ones, then those that are leaving.
    pub repos: Vec<Repo>,
    /// Where each of them was before.
    pub origin: Vec<Option<usize>>,
    /// Old to new (repo, pool), for all that have runners or an heir.
    pub pools: HashMap<(usize, usize), (usize, usize)>,
}

/// `used` tells whether an old pool still has runners, `builder` whether an old
/// repo has a builder.
pub fn merge(
    old: &[Repo],
    new: &[Repo],
    used: impl Fn(usize, usize) -> bool,
    builder: impl Fn(usize) -> bool,
) -> Merged {
    let mut m =
        Merged { repos: new.to_vec(), origin: new.iter().map(|r| find(old, r)).collect(), pools: HashMap::new() };
    for (oi, o) in old.iter().enumerate() {
        let mut ni = m.origin.iter().position(|&origin| origin == Some(oi));
        if ni.is_none() && (builder(oi) || (0..o.pools.len()).any(|pi| used(oi, pi))) {
            ni = Some(m.repos.len());
            m.repos.push(settings(o));
            m.origin.push(Some(oi));
        }
        let Some(ni) = ni else { continue };
        let same = settings(o) == settings(&m.repos[ni]);
        for (pi, p) in o.pools.iter().enumerate() {
            // Its runners are as good as new ones if only their number changes.
            let heir = m.repos[ni].pools.iter().position(|q| same && !p.leaving() && leaving(p) == leaving(q));
            if let Some(qi) = heir {
                m.pools.insert((oi, pi), (ni, qi));
            } else if used(oi, pi) {
                m.pools.insert((oi, pi), (ni, m.repos[ni].pools.len()));
                m.repos[ni].pools.push(leaving(p));
            }
        }
    }
    m
}

/// `mvos-controller reload` and `restart`: tell the running controller, and the
/// operator what comes of it.
pub async fn request(g: &Global, order: Order) -> Result<()> {
    let before = status::read(g)?;
    let version = env!("CARGO_PKG_VERSION");
    ensure!(
        before.version == version,
        "the running controller is {}, not {version}; use `rc-service mvos-controller restart`",
        before.version
    );
    ensure!(before.state == State::Running, "the controller is starting or stopping; try again later");
    let seen = before.change.map_or(0, |c| c.seq);
    let signal = if order == Order::Reload { "-HUP" } else { "-USR1" };
    run("kill", &[signal, &before.pid.to_string()]).await?;

    // It answers when it is done asking the platforms.
    let limit = Instant::now() + Duration::from_secs(120);
    let mut shown = None;
    loop {
        tokio::time::sleep(Duration::from_millis(300)).await;
        let now = match status::read(g) {
            Ok(now) => now,
            // Between its end and its new start.
            Err(_) if order == Order::Restart && Instant::now() < limit => continue,
            Err(e) => return Err(e),
        };
        if order == Order::Restart {
            // First, as it may have called off a reload, which is a change too.
            if now.state != State::Running || now.started != before.started {
                println!("no job is running: restarting now");
                return Ok(());
            }
            if let Some(text) = now.restart {
                println!("restart: {text}");
                return Ok(());
            }
        }
        if let Some(c) = now.change.filter(|c| c.seq > seen) {
            ensure!(c.ok, "{}", c.text);
            println!("{}", c.text);
            return Ok(());
        }
        match now.reloading {
            Some(text) => {
                if shown.as_ref() != Some(&text) {
                    println!("{text}");
                }
                shown = Some(text);
            }
            None if Instant::now() > limit => bail!("the controller does not answer; see its log"),
            None => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GLOBAL: &str = "[global]\nmax_runners = 9\n";

    fn repo(name: &str, more: &str, pools: &[(&str, u32, u32)]) -> String {
        let mut text = format!("[[repo]]\nname = \"{name}\"\nprovider = \"github\"\ntoken_file = \"/t\"\n{more}\n");
        for (label, memory, max) in pools {
            text += &format!(
                "[[repo.pool]]\nlabel = \"{label}\"\nvcpus = 1\nmemory_mib = {memory}\ndisk_gib = 4\nmax = {max}\n"
            );
        }
        text
    }

    fn config(repos: &[String]) -> Config {
        Config::parse(&format!("{GLOBAL}{}", repos.concat())).unwrap()
    }

    #[test]
    fn only_what_changed_leaves() {
        let old = config(&[
            repo("a/gone", "", &[("x", 1024, 1)]),
            repo("a/same", "", &[("x", 1024, 1)]),
            repo("a/env", "env = { A = \"1\" }", &[("x", 1024, 1)]),
            repo("a/pools", "", &[("more", 1024, 1), ("bigger", 1024, 1), ("gone", 1024, 1), ("unused", 1024, 1)]),
            repo("a/idle", "", &[("x", 1024, 1)]),
        ]);
        let new = config(&[
            repo("a/new", "", &[("x", 1024, 1)]),
            repo("a/env", "env = { A = \"2\" }", &[("x", 1024, 1)]),
            repo("a/pools", "", &[("bigger", 2048, 1), ("more", 1024, 5)]),
            repo("a/same", "", &[("x", 1024, 1)]),
        ]);
        let m = merge(&old.repos, &new.repos, |r, p| (r, p) != (3, 3) && r != 4, |_| false);
        assert_eq!(m.origin, [None, Some(2), Some(3), Some(1), Some(0)]);
        let pools: Vec<Vec<(&str, u32, u32)>> =
            m.repos.iter().map(|r| r.pools.iter().map(|p| (p.label.as_str(), p.memory_mib, p.max)).collect()).collect();
        assert_eq!(
            pools,
            [
                vec![("x", 1024, 1)],
                vec![("x", 1024, 1), ("x", 1024, 0)],
                vec![("bigger", 2048, 1), ("more", 1024, 5), ("bigger", 1024, 0), ("gone", 1024, 0)],
                vec![("x", 1024, 1)],
                vec![("x", 1024, 0)],
            ]
        );
        let mut map: Vec<_> = m.pools.into_iter().collect();
        map.sort();
        assert_eq!(
            map,
            [
                ((0, 0), (4, 0)),
                ((1, 0), (3, 0)),
                ((2, 0), (1, 1)),
                ((3, 0), (2, 1)),
                ((3, 1), (2, 2)),
                ((3, 2), (2, 3))
            ]
        );
        assert_eq!(configured(&m.repos), new.repos);
        assert_eq!(describe(&old, &new).unwrap(), "added a/new; changed a/env, a/pools; removed a/gone, a/idle");
    }

    #[test]
    fn what_has_left_is_dropped_and_may_come_back() {
        let old = config(&[repo("a/a", "", &[("x", 1024, 1)]), repo("a/b", "", &[("x", 1024, 1)])]);
        let new = config(&[repo("a/b", "", &[("x", 1024, 1)])]);
        let first = merge(&old.repos, &new.repos, |r, _| r == 0, |_| false).repos;
        assert!(first.len() == 2 && first[1].leaving());
        // Back before its job has ended: new runners, and the old one still leaves.
        let back = merge(&first, &old.repos, |r, _| r == 1, |_| false);
        assert_eq!(back.repos[0].pools.iter().map(|p| p.max).collect::<Vec<_>>(), [1, 0]);
        assert_eq!(back.pools[&(1, 0)], (0, 1));
        // The job has ended, but not yet the builder.
        let second = merge(&first, &configured(&first), |_, _| false, |r| r == 1).repos;
        assert!(second.len() == 2 && second[1].leaving() && second[1].pools.is_empty());
        assert_eq!(merge(&second, &configured(&second), |_, _| false, |_| false).repos, new.repos);
    }

    #[test]
    fn what_needs_a_restart_is_refused() {
        let text = format!("{GLOBAL}[builder]\nvcpus = 1\nmemory_mib = 1024\ncache_disk_gib = 1\n");
        let parse = |t: &str| Config::parse(&format!("{t}{}", repo("a/a", "", &[("x", 1024, 1)]))).unwrap();
        let old = parse(&text);
        assert!(describe(&old, &old).is_none());
        let limits = parse(&text.replace("= 9", "= 5"));
        check(&old, &limits).unwrap();
        assert_eq!(describe(&old, &limits).unwrap(), "changed the limits in [global]");
        for (from, to, section) in [
            ("[global]", "[global]\npoll_seconds = 3", "[global]"),
            ("cache_disk_gib = 1", "cache_disk_gib = 2", "[builder]"),
            ("[builder]", "[update]\n[builder]", "[update]"),
        ] {
            let error = check(&old, &parse(&text.replace(from, to))).unwrap_err().to_string();
            assert!(error.contains(section) && error.contains("mvos-controller restart"), "{error}");
        }
        let moved = config(&[repo("A/a", "api_url = \"http://x\"", &[("x", 1024, 1)])]);
        assert!(check(&config(&[repo("a/a", "", &[("x", 1024, 1)])]), &moved).is_err());
    }
}
