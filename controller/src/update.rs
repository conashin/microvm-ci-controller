//! `[update]`: notice new releases and install them while no job is running.
//!
//! `mvos-update` (l1/mvos-update) does the work. Installing stops this process,
//! so that part runs on its own and outlives it.

use std::path::Path;
use std::process::Stdio;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use tokio::process::{Child, Command};
use tokio::sync::watch;

use crate::config::Update;
use crate::sys::run;

const PROGRAM: &str = "mvos-update";
pub const LOG: &str = "/var/log/mvos/update.log";

/// What is known about a newer release.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct News {
    /// For `status`.
    pub text: Option<String>,
    /// The release that can be installed now, and since when.
    pub ready: Option<(String, Instant)>,
}

impl News {
    pub fn offers(&self, version: &str) -> bool {
        self.ready.as_ref().is_some_and(|(v, _)| v == version)
    }
}

/// Look for releases for as long as the controller runs.
pub async fn watch(cfg: Update, state_dir: std::path::PathBuf, news: watch::Sender<News>) {
    loop {
        let wait = match look(&cfg, &state_dir, &news).await {
            Ok(()) => Duration::from_secs(cfg.check_hours * 3600),
            Err(e) => {
                tracing::warn!("update: {e:#}");
                news.send_modify(|n| {
                    // What was ready before still is.
                    if n.ready.is_none() {
                        n.text = Some(format!("{e:#}"));
                    }
                });
                Duration::from_secs(3600)
            }
        };
        tokio::time::sleep(wait).await;
    }
}

async fn look(cfg: &Update, state_dir: &Path, news: &watch::Sender<News>) -> Result<()> {
    let found = run(PROGRAM, &["check"]).await.context("looking for a new release")?;
    let version = found.trim();
    if version.is_empty() {
        news.send_replace(News::default());
        return Ok(());
    }
    if news.borrow().offers(version) {
        return Ok(());
    }
    let failed = std::fs::read_to_string(state_dir.join("update/failed")).unwrap_or_default();
    let say = |text: String| news.send_replace(News { text: Some(text), ready: None });
    if let Some(reason) = failure(&failed, version) {
        say(format!("{version} was tried and does not work here: {reason}; see {LOG}"));
    } else if !cfg.install {
        say(format!("{version} is available"));
    } else {
        tracing::info!("update: downloading {version}");
        say(format!("downloading {version}"));
        run(PROGRAM, &["fetch", version]).await.with_context(|| format!("downloading {version}"))?;
        tracing::info!("update: {version} is ready");
        news.send_replace(News {
            text: Some(format!("{version} is ready and will be installed when no job is running")),
            ready: Some((version.to_string(), Instant::now())),
        });
    }
    Ok(())
}

/// Why `version` failed, if the file that `mvos-update` keeps says so.
fn failure<'a>(file: &'a str, version: &str) -> Option<&'a str> {
    let (v, reason) = file.trim().split_once(' ')?;
    (v == version).then_some(reason)
}

/// When the last job was seen, to find a quiet moment.
pub struct Calm {
    since: Option<Instant>,
}

impl Calm {
    pub fn new() -> Self {
        Self { since: None }
    }

    /// Whether to stop taking jobs in favour of a release that is `ready`.
    /// `jobs` is how many are running or queued, `None` if a platform did not say.
    pub fn yields(&mut self, cfg: &Update, ready: Instant, jobs: Option<u32>, now: Instant) -> bool {
        self.since = match jobs {
            Some(0) => self.since.or(Some(now)),
            _ => None,
        };
        let quiet = self.since.is_some_and(|t| now - t >= Duration::from_secs(cfg.idle_minutes * 60));
        quiet || now - ready >= Duration::from_secs(cfg.max_wait_hours * 3600)
    }
}

/// Start installing. This ends the controller, unless it goes wrong early.
pub fn install(version: &str, state_dir: &Path) -> Result<Child> {
    let log =
        std::fs::OpenOptions::new().create(true).append(true).open(LOG).with_context(|| format!("opening {LOG}"))?;
    // A session of its own: nothing that stops the controller may stop this.
    Command::new("setsid")
        .args([PROGRAM, "apply", version])
        .env("MVOS_STATE_DIR", state_dir)
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log)
        .spawn()
        .context("starting mvos-update")
}

#[cfg(test)]
mod tests {
    use super::*;

    const CFG: Update = Update { install: true, check_hours: 24, idle_minutes: 5, max_wait_hours: 72 };

    #[test]
    fn yields_only_after_a_quiet_spell() {
        let start = Instant::now();
        let at = |minutes: u64| start + Duration::from_secs(minutes * 60);
        let mut calm = Calm::new();
        assert!(!calm.yields(&CFG, start, Some(0), at(0)));
        assert!(!calm.yields(&CFG, start, Some(0), at(4)));
        // A job in between, or a platform that does not answer, starts it over.
        assert!(!calm.yields(&CFG, start, Some(1), at(5)));
        assert!(!calm.yields(&CFG, start, Some(0), at(6)));
        assert!(!calm.yields(&CFG, start, None, at(7)));
        assert!(!calm.yields(&CFG, start, Some(0), at(8)));
        assert!(!calm.yields(&CFG, start, Some(0), at(12)));
        assert!(calm.yields(&CFG, start, Some(0), at(13)));
        // A job that comes just then is served first.
        assert!(!calm.yields(&CFG, start, Some(1), at(14)));
    }

    #[test]
    fn a_host_that_is_never_quiet_yields_in_the_end() {
        let start = Instant::now();
        let mut calm = Calm::new();
        let hours = |h: u64| start + Duration::from_secs(h * 3600);
        assert!(!calm.yields(&CFG, start, Some(3), hours(71)));
        assert!(calm.yields(&CFG, start, Some(3), hours(72)));
    }

    #[test]
    fn only_the_release_that_failed_is_skipped() {
        let file = "0.3.1 its selftest failed\n";
        assert_eq!(failure(file, "0.3.1"), Some("its selftest failed"));
        assert_eq!(failure(file, "0.3.2"), None);
        assert_eq!(failure("", "0.3.1"), None);
    }
}
