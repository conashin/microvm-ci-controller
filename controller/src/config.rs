//! Configuration file (`mvos.toml`) and its validation.

use std::collections::{BTreeMap, HashSet};
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use sha2::{Digest, Sha256};

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub global: Global,
    pub storage: Option<Storage>,
    pub builder: Option<Builder>,
    pub webhook: Option<Webhook>,
    pub update: Option<Update>,
    #[serde(rename = "repo")]
    pub repos: Vec<Repo>,
}

#[derive(Debug, Clone, Copy, Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum Numa {
    /// VMs run on any processor.
    Off,
    /// Each VM runs on the processors of one node, if this host has several.
    Auto,
}

#[derive(Debug, Clone, Copy, Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum RestoreMode {
    /// Restore every runner from a golden snapshot.
    Snapshot,
    /// Cold boot every runner (same behaviour, about a second slower).
    Cold,
}

/// Address of the pull-through cache the L1 host runs (l1/registry.yml).
const LOCAL_MIRROR: &str = "http://10.255.0.1:5000";

/// Where guests and builders try to pull Docker Hub images from first.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(try_from = "String")]
pub enum RegistryMirror {
    /// Straight from Docker Hub.
    #[default]
    Off,
    /// The pull-through cache on this host.
    Local,
    /// The operator's own, as `http(s)://host[:port]`.
    Remote(String),
}

impl TryFrom<String> for RegistryMirror {
    type Error = String;

    fn try_from(value: String) -> Result<Self, String> {
        match value.as_str() {
            "off" => return Ok(Self::Off),
            "local" => return Ok(Self::Local),
            _ => {}
        }
        let url = value.strip_suffix('/').unwrap_or(&value);
        let host = url.strip_prefix("http://").or_else(|| url.strip_prefix("https://"));
        // It ends up in the guest's Docker and BuildKit configuration.
        let plain = |h: &str| !h.is_empty() && h.chars().all(|c| c.is_ascii_alphanumeric() || ".-:".contains(c));
        match host {
            Some(h) if plain(h) => Ok(Self::Remote(url.to_string())),
            _ => Err(format!("registry_mirror must be \"off\", \"local\" or http(s)://host[:port], not {value:?}")),
        }
    }
}

impl RegistryMirror {
    pub fn url(&self) -> Option<&str> {
        match self {
            Self::Off => None,
            Self::Local => Some(LOCAL_MIRROR),
            Self::Remote(url) => Some(url),
        }
    }

    /// A remote mirror given by address, which the guest firewall may need to
    /// let through. Names are assumed to be public: guests use public DNS.
    pub fn address(&self) -> Option<(Ipv4Addr, u16)> {
        let Self::Remote(url) = self else { return None };
        let (scheme, host) = url.split_once("://")?;
        let default = if scheme == "https" { 443 } else { 80 };
        let (ip, port) = match host.split_once(':') {
            Some((ip, port)) => (ip, port.parse().ok()?),
            None => (host, default),
        };
        Some((ip.parse().ok()?, port))
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Global {
    pub max_runners: u32,
    pub memory_budget_mib: u64,
    pub state_dir: PathBuf,
    pub kernel: PathBuf,
    pub rootfs: PathBuf,
    pub firecracker: PathBuf,
    pub jailer: PathBuf,
    pub gitea_runner: PathBuf,
    pub restore: RestoreMode,
    pub registry_mirror: RegistryMirror,
    pub cgroups: bool,
    pub numa: Numa,
    pub uid_base: u32,
    pub poll_seconds: u64,
    pub start_timeout_seconds: u64,
    pub scale_down_delay_seconds: u64,
    pub idle_max_age_minutes: u64,
    pub dns: Vec<String>,
}

impl Default for Global {
    fn default() -> Self {
        Self {
            max_runners: 8,
            memory_budget_mib: 32 * 1024,
            state_dir: "/var/lib/mvos".into(),
            kernel: "/usr/local/share/mvos/vmlinux".into(),
            rootfs: "/usr/local/share/mvos/rootfs.ext4".into(),
            firecracker: "/usr/local/bin/firecracker".into(),
            jailer: "/usr/local/bin/jailer".into(),
            gitea_runner: "/usr/local/bin/gitea-runner".into(),
            restore: RestoreMode::Snapshot,
            registry_mirror: RegistryMirror::Off,
            cgroups: true,
            numa: Numa::Off,
            uid_base: 20000,
            poll_seconds: 10,
            start_timeout_seconds: 180,
            scale_down_delay_seconds: 120,
            idle_max_age_minutes: 360,
            dns: vec!["1.1.1.1".into(), "8.8.8.8".into()],
        }
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Storage {
    /// Address guests and the controller use, e.g. `http://10.255.0.1:9000`.
    pub endpoint: String,
    #[serde(default = "default_region")]
    pub region: String,
    /// `rc` alias with admin rights, configured by the installer.
    #[serde(default = "default_alias")]
    pub rc_alias: String,
    /// Long-term IAM user that may call AssumeRole (not the root user).
    pub sts_access_key_file: PathBuf,
    pub sts_secret_key_file: PathBuf,
}

fn default_region() -> String {
    "us-east-1".into()
}
fn default_alias() -> String {
    "mvos".into()
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Builder {
    pub vcpus: u8,
    pub memory_mib: u32,
    pub cache_disk_gib: u32,
    #[serde(default = "default_builder_idle")]
    pub idle_timeout_minutes: u64,
    /// Return memory the builder guest has freed to the host (virtio-balloon).
    #[serde(default = "default_true")]
    pub free_page_reporting: bool,
}

fn default_true() -> bool {
    true
}

fn default_builder_idle() -> u64 {
    30
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Webhook {
    pub listen: String,
    pub secret_file: PathBuf,
}

/// Looking for new releases of mvos; nothing does without this section.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Update {
    /// Install them too, instead of only showing them in `status`.
    pub install: bool,
    pub check_hours: u64,
    /// How long no job must have been running or queued.
    pub idle_minutes: u64,
    /// After this, take no new jobs until it is installed.
    pub max_wait_hours: u64,
}

impl Default for Update {
    fn default() -> Self {
        Self { install: false, check_hours: 24, idle_minutes: 5, max_wait_hours: 72 }
    }
}

#[derive(Debug, Clone, Copy, Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum ProviderKind {
    Github,
    Gitea,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Repo {
    /// `owner/repo`
    pub name: String,
    pub provider: ProviderKind,
    /// API root. Defaults to `https://api.github.com`; required for Gitea
    /// (the instance URL, without `/api/v1`), which guests also use.
    pub api_url: Option<String>,
    pub token_file: Option<PathBuf>,
    /// GitHub only, instead of `token_file`.
    pub github_app: Option<GithubApp>,
    /// Extra environment variables for every job of this repo.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(rename = "pool")]
    pub pools: Vec<Pool>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GithubApp {
    /// Its client ID or its App ID.
    #[serde(deserialize_with = "number_or_string")]
    pub id: String,
    pub private_key_file: PathBuf,
}

fn number_or_string<'de, D: serde::Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Id {
        Number(u64),
        Text(String),
    }
    Ok(match Id::deserialize(d)? {
        Id::Number(n) => n.to_string(),
        Id::Text(s) => s,
    })
}

impl Repo {
    /// No longer in `mvos.toml`, but not finished (see reload.rs).
    pub fn leaving(&self) -> bool {
        self.pools.iter().all(Pool::leaving)
    }

    /// Stable, S3-safe identifier derived from `owner/repo` (bucket name, file names).
    pub fn slug(&self) -> String {
        let mut base: String =
            self.name.to_ascii_lowercase().chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect();
        base.truncate(40);
        let hash = hex::encode(Sha256::digest(self.name.to_ascii_lowercase()));
        format!("repo-{}-{}", base.trim_matches('-'), &hash[..8])
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Pool {
    /// Workflows select this pool with `runs-on: <label>`.
    pub label: String,
    pub vcpus: u8,
    pub memory_mib: u32,
    pub disk_gib: u32,
    /// Registered runners kept waiting for work.
    #[serde(default)]
    pub min_idle: u32,
    /// Most runners of this pool that may exist at once.
    pub max: u32,
    #[serde(default = "default_job_timeout")]
    pub job_timeout_minutes: u64,
    /// Let jobs of this pool run VMs of their own (`/dev/kvm`).
    #[serde(default)]
    pub nested_virtualization: bool,
}

impl Pool {
    /// Takes no new runners. `mvos.toml` cannot say that.
    pub fn leaving(&self) -> bool {
        self.max == 0
    }
}

fn default_job_timeout() -> u64 {
    60
}

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        Self::parse(&text).with_context(|| format!("in {}", path.display()))
    }

    pub fn parse(text: &str) -> Result<Self> {
        let cfg: Config = toml::from_str(text)?;
        cfg.validate()?;
        Ok(cfg)
    }

    fn validate(&self) -> Result<()> {
        let g = &self.global;
        ensure!(g.max_runners > 0, "global.max_runners must be at least 1");
        ensure!(g.poll_seconds > 0, "global.poll_seconds must be at least 1");
        ensure!(g.numa == Numa::Off || g.cgroups, "global.numa = \"auto\" needs cgroups = true");
        if let Some(u) = &self.update {
            ensure!((1..=720).contains(&u.check_hours), "update.check_hours must be 1..=720");
            ensure!(u.idle_minutes <= 1440, "update.idle_minutes must be at most 1440");
            ensure!((1..=720).contains(&u.max_wait_hours), "update.max_wait_hours must be 1..=720");
        }
        ensure!(!self.repos.is_empty(), "at least one [[repo]] is required");
        let mut names = HashSet::new();
        let mut warm_runners = 0u32;
        let mut warm_mem = 0u64;
        for r in &self.repos {
            let parts: Vec<&str> = r.name.split('/').collect();
            let ok = |s: &str| {
                !s.is_empty()
                    && s != "."
                    && s != ".."
                    && s.chars().all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
            };
            ensure!(
                parts.len() == 2 && ok(parts[0]) && ok(parts[1]),
                "repo name {:?} must look like owner/repo",
                r.name
            );
            ensure!(names.insert(r.name.to_ascii_lowercase()), "duplicate repo {}", r.name);
            if r.provider == ProviderKind::Gitea && r.api_url.is_none() {
                bail!("{}: provider \"gitea\" needs api_url", r.name);
            }
            match (r.provider, &r.token_file, &r.github_app) {
                (_, Some(_), None) => {}
                (ProviderKind::Github, None, Some(app)) => ensure!(
                    !app.id.is_empty() && app.id.chars().all(|c| c.is_ascii_alphanumeric() || c == '.'),
                    "{}: github_app.id {:?} is neither a client ID nor an App ID",
                    r.name,
                    app.id
                ),
                (ProviderKind::Github, ..) => bail!("{}: needs either token_file or github_app", r.name),
                (ProviderKind::Gitea, ..) => bail!("{}: provider \"gitea\" needs token_file, not github_app", r.name),
            }
            for k in r.env.keys() {
                ensure!(
                    !k.is_empty()
                        && !k.starts_with(|c: char| c.is_ascii_digit())
                        && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'),
                    "{}: {k:?} is not a valid environment variable name",
                    r.name
                );
            }
            ensure!(!r.pools.is_empty(), "{}: at least one [[repo.pool]] is required", r.name);
            let mut labels = HashSet::new();
            for p in &r.pools {
                let who = format!("{} pool {:?}", r.name, p.label);
                ensure!(
                    !p.label.is_empty() && p.label.chars().all(|c| c.is_ascii_alphanumeric() || "._-".contains(c)),
                    "{who}: label may only use letters, digits, '.', '_' and '-'"
                );
                ensure!(labels.insert(p.label.to_ascii_lowercase()), "{who}: duplicate label");
                ensure!((1..=32).contains(&p.vcpus), "{who}: vcpus must be 1..=32");
                ensure!(p.memory_mib >= 512, "{who}: memory_mib must be at least 512");
                ensure!(p.disk_gib >= 1, "{who}: disk_gib must be at least 1");
                ensure!(p.max >= 1, "{who}: max must be at least 1");
                ensure!(p.min_idle <= p.max, "{who}: min_idle is larger than max");
                ensure!(p.job_timeout_minutes >= 1, "{who}: job_timeout_minutes must be >= 1");
                ensure!(
                    p.memory_mib as u64 <= g.memory_budget_mib,
                    "{who}: one runner does not fit in global.memory_budget_mib"
                );
                warm_runners += p.min_idle;
                warm_mem += p.min_idle as u64 * p.memory_mib as u64;
            }
        }
        ensure!(
            warm_runners <= g.max_runners,
            "sum of min_idle ({warm_runners}) exceeds global.max_runners ({})",
            g.max_runners
        );
        let builder_mem = self.builder.as_ref().map_or(0, |b| b.memory_mib as u64);
        if let Some(b) = &self.builder {
            ensure!((1..=32).contains(&b.vcpus), "builder.vcpus must be 1..=32");
            ensure!(b.memory_mib >= 1024, "builder.memory_mib must be at least 1024");
            ensure!(b.cache_disk_gib >= 1, "builder.cache_disk_gib must be >= 1");
        }
        ensure!(
            warm_mem + builder_mem <= g.memory_budget_mib,
            "warm runners ({warm_mem} MiB) plus one builder ({builder_mem} MiB) exceed global.memory_budget_mib"
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: &str = r#"
        [global]
        max_runners = 4
        memory_budget_mib = 16384
        [[repo]]
        name = "alice/app"
        provider = "github"
        token_file = "/etc/mvos/token"
          [[repo.pool]]
          label = "mvos"
          vcpus = 2
          memory_mib = 4096
          disk_gib = 10
          min_idle = 1
          max = 3
    "#;

    #[test]
    fn parses_and_fills_defaults() {
        let c = Config::parse(BASE).unwrap();
        assert_eq!(c.global.restore, RestoreMode::Snapshot);
        assert_eq!(c.repos[0].pools[0].job_timeout_minutes, 60);
        assert!(!c.repos[0].pools[0].nested_virtualization);
    }

    #[test]
    fn rejects_bad_values() {
        for (from, to) in [
            ("min_idle = 1", "min_idle = 4"),
            ("alice/app", "alice/../app"),
            ("memory_mib = 4096", "memory_mib = 40960"),
            ("vcpus = 2", "vcpus = 64"),
            ("provider = \"github\"", "provider = \"gitea\""),
            ("label = \"mvos\"", "label = \"a b\""),
        ] {
            assert!(Config::parse(&BASE.replace(from, to)).is_err(), "{to} accepted");
        }
    }

    #[test]
    fn github_repos_log_in_with_a_token_or_as_an_app() {
        let token = "token_file = \"/etc/mvos/token\"";
        let with = |auth: &str| Config::parse(&BASE.replace(token, auth));
        let app = |id: &str| format!("github_app = {{ id = {id}, private_key_file = \"/k\" }}");
        for (id, want) in [("123", "123"), ("\"123\"", "123"), ("\"Iv23li.x\"", "Iv23li.x")] {
            let c = with(&app(id)).unwrap();
            assert_eq!(c.repos[0].github_app.as_ref().unwrap().id, want);
        }
        assert!(with(&app("\"a b\"")).is_err());
        assert!(with("").is_err());
        assert!(with(&format!("{token}\n{}", app("1"))).is_err());
        let gitea = BASE.replace("\"github\"", "\"gitea\"\napi_url = \"http://git.example\"");
        assert!(Config::parse(&gitea).is_ok());
        assert!(Config::parse(&gitea.replace(token, &app("1"))).is_err());
    }

    #[test]
    fn the_builder_needs_a_cache_disk_with_and_without_storage() {
        let storage = "[storage]\nendpoint = \"http://10.255.0.1:9000\"\nsts_access_key_file = \"/a\"\nsts_secret_key_file = \"/b\"\n";
        for extra in ["", storage] {
            let with =
                |gib: u32| format!("{BASE}\n{extra}[builder]\nvcpus = 2\nmemory_mib = 2048\ncache_disk_gib = {gib}\n");
            Config::parse(&with(1)).unwrap();
            assert!(Config::parse(&with(0)).is_err());
        }
    }

    #[test]
    fn updates_are_off_then_only_shown_unless_asked_for() {
        assert!(Config::parse(BASE).unwrap().update.is_none());
        assert!(!Config::parse(&format!("{BASE}\n[update]\n")).unwrap().update.unwrap().install);
        assert!(Config::parse(&format!("{BASE}\n[update]\ninstall = true\n")).unwrap().update.unwrap().install);
        assert!(Config::parse(&format!("{BASE}\n[update]\ncheck_hours = 0\n")).is_err());
    }

    #[test]
    fn warm_reserve_must_fit() {
        let text = BASE
            .replace("max_runners = 4", "max_runners = 4\n        ")
            .replace("min_idle = 1", "min_idle = 3")
            .replace("memory_mib = 4096", "memory_mib = 8192");
        assert!(Config::parse(&text).is_err());
    }

    #[test]
    fn slugs_are_distinct_and_bucket_safe() {
        let mut a = Config::parse(BASE).unwrap().repos.remove(0);
        a.name = "Alice/My_App.v2".into();
        let mut b = a.clone();
        b.name = "alice/my-app-v2".into();
        assert_ne!(a.slug(), b.slug());
        for s in [a.slug(), b.slug()] {
            assert!(s.len() <= 63 && s.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'));
        }
    }

    #[test]
    fn registry_mirror_is_off_local_or_a_url() {
        let parse = |v: &str| RegistryMirror::try_from(v.to_string());
        assert_eq!(parse("off").unwrap().url(), None);
        assert_eq!(parse("local").unwrap().url(), Some(LOCAL_MIRROR));
        let lan = parse("http://192.168.1.9:5000/").unwrap();
        assert_eq!(lan.url(), Some("http://192.168.1.9:5000"));
        assert_eq!(lan.address(), Some((Ipv4Addr::new(192, 168, 1, 9), 5000)));
        assert_eq!(parse("https://10.0.0.2").unwrap().address(), Some((Ipv4Addr::new(10, 0, 0, 2), 443)));
        assert_eq!(parse("https://mirror.example.com").unwrap().address(), None);
        for bad in ["", "on", "192.168.1.9:5000", "http://", "http://a/b", "http://a\"]", "ftp://a"] {
            assert!(parse(bad).is_err(), "{bad}");
        }
    }
}
