//! GitHub Actions and Gitea Actions, reduced to what the controller needs.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use reqwest::header::{self, HeaderMap};
use reqwest::{Method, Response, StatusCode};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::auth::{App, Token};
use crate::config::{ProviderKind, Repo};
use crate::sys::unix_now;

/// The most pages to read of one list, so that a platform cannot keep us busy.
const MAX_PAGES: u32 = 20;

#[derive(Debug, Clone, PartialEq)]
pub struct Runner {
    pub id: u64,
    pub name: String,
    pub busy: bool,
    pub online: bool,
}

/// What a guest needs to become a single-use runner.
#[derive(Debug, Clone)]
pub enum Credential {
    GithubJit(String),
    Gitea { runner_file: String },
}

/// A queued job, identified by the labels it asks for.
#[derive(Debug, Clone, PartialEq)]
pub struct QueuedJob {
    /// Unix time, if the platform says so.
    pub created: Option<u64>,
    pub labels: Vec<String>,
}

/// Does a runner of the pool labelled `pool` satisfy a job asking for `labels`?
pub fn pool_matches(pool: &str, labels: &[String]) -> bool {
    // `runs-on: [self-hosted]` alone is deliberately not claimed by any pool.
    let extra = ["self-hosted", "linux", "x64"];
    labels.iter().any(|l| l.eq_ignore_ascii_case(pool))
        && labels.iter().all(|l| l.eq_ignore_ascii_case(pool) || extra.iter().any(|e| l.eq_ignore_ascii_case(e)))
}

#[derive(Deserialize)]
struct RunnerList {
    total_count: u64,
    runners: Vec<RawRunner>,
}
#[derive(Deserialize)]
struct RawRunner {
    id: u64,
    name: String,
    #[serde(default)]
    busy: bool,
    #[serde(default)]
    status: String,
}
#[derive(Deserialize)]
struct JobList {
    #[serde(default)]
    jobs: Option<Vec<RawJob>>,
}
#[derive(Deserialize)]
struct RawJob {
    #[serde(default)]
    status: String,
    #[serde(default)]
    created_at: Option<String>,
    #[serde(default)]
    conclusion: Option<String>,
    #[serde(default)]
    labels: Option<Vec<String>>,
    #[serde(default)]
    runner_name: Option<String>,
    #[serde(default)]
    runner_id: Option<u64>,
}
fn unix_time(rfc3339: &str) -> Option<u64> {
    let time = time::OffsetDateTime::parse(rfc3339, &time::format_description::well_known::Rfc3339).ok()?;
    u64::try_from(time.unix_timestamp()).ok()
}

#[derive(Deserialize)]
struct RunList {
    workflow_runs: Vec<Run>,
}
#[derive(Deserialize)]
struct Run {
    id: u64,
}

pub struct Client {
    pub kind: ProviderKind,
    pub repo: String,
    base: String,
    auth: Auth,
    http: reqwest::Client,
    cache: Mutex<Cache>,
    /// The rate limit is used up until then.
    paused: Mutex<Option<Instant>>,
}

enum Auth {
    File { path: PathBuf, token: RwLock<String> },
    App(App),
}

/// Unchanged GitHub responses do not count against the rate limit.
#[derive(Default)]
struct Cache {
    clock: u64,
    entries: HashMap<String, Cached>,
}

struct Cached {
    etag: String,
    body: Arc<Value>,
    used: u64,
}

impl Cache {
    const SIZE: usize = 512;

    fn get(&mut self, path: &str) -> Option<(String, Arc<Value>)> {
        self.clock += 1;
        let entry = self.entries.get_mut(path)?;
        entry.used = self.clock;
        Some((entry.etag.clone(), entry.body.clone()))
    }

    fn put(&mut self, path: &str, etag: String, body: Arc<Value>) {
        self.clock += 1;
        self.entries.insert(path.to_string(), Cached { etag, body, used: self.clock });
        if self.entries.len() > Self::SIZE
            && let Some(oldest) = self.entries.iter().min_by_key(|(_, e)| e.used).map(|(path, _)| path.clone())
        {
            self.entries.remove(&oldest);
        }
    }
}

pub fn read_token(file: &Path) -> Result<String> {
    let text = std::fs::read_to_string(file).with_context(|| format!("reading {}", file.display()))?;
    let token = text.trim();
    ensure!(!token.is_empty(), "{} is empty", file.display());
    // Pasted with something else, such as a second line or a terminal's own codes.
    ensure!(
        token.chars().all(|c| c.is_ascii_graphic()),
        "{} has spaces, line breaks or control characters inside; it must hold nothing but the token",
        file.display()
    );
    Ok(token.to_string())
}

/// How long a refusal asks us to wait. `None` if it is about something else than
/// too many requests, for instance a missing permission.
fn rate_limit(status: StatusCode, headers: &HeaderMap, body: &str, now: u64) -> Option<Duration> {
    if status != StatusCode::FORBIDDEN && status != StatusCode::TOO_MANY_REQUESTS {
        return None;
    }
    let number = |name: &str| headers.get(name)?.to_str().ok()?.trim().parse::<u64>().ok();
    let seconds = if let Some(wait) = number("retry-after") {
        wait
    } else if number("x-ratelimit-remaining") == Some(0) {
        number("x-ratelimit-reset").map_or(60, |reset| reset.saturating_sub(now) + 1)
    } else if status == StatusCode::TOO_MANY_REQUESTS || body.to_lowercase().contains("rate limit") {
        60
    } else {
        return None;
    };
    Some(Duration::from_secs(seconds.clamp(1, 3700)))
}

impl Client {
    pub fn new(repo: &Repo) -> Result<Self> {
        let auth = match (&repo.token_file, &repo.github_app) {
            (Some(path), _) => Auth::File { path: path.clone(), token: RwLock::new(read_token(path)?) },
            (None, Some(app)) => Auth::App(App::new(app)?),
            (None, None) => bail!("{}: no credentials", repo.name),
        };
        let base = match (repo.provider, &repo.api_url) {
            (ProviderKind::Github, url) => url.clone().unwrap_or_else(|| "https://api.github.com".into()),
            (ProviderKind::Gitea, Some(url)) => format!("{}/api/v1", url.trim_end_matches('/')),
            (ProviderKind::Gitea, None) => bail!("{}: gitea needs api_url", repo.name),
        };
        Ok(Self {
            kind: repo.provider,
            repo: repo.name.clone(),
            base: base.trim_end_matches('/').to_string(),
            auth,
            http: reqwest::Client::builder()
                .user_agent(concat!("mvos-controller/", env!("CARGO_PKG_VERSION")))
                .timeout(Duration::from_secs(30))
                .build()?,
            cache: Mutex::default(),
            paused: Mutex::default(),
        })
    }

    /// `path` is below the API root.
    fn request(&self, method: Method, path: &str, token: &str) -> reqwest::RequestBuilder {
        let req = self.http.request(method, format!("{}/{path}", self.base));
        match self.kind {
            ProviderKind::Github => req
                .bearer_auth(token)
                .header(header::ACCEPT, "application/vnd.github+json")
                .header("X-GitHub-Api-Version", "2022-11-28"),
            ProviderKind::Gitea => req.header(header::AUTHORIZATION, format!("token {token}")),
        }
    }

    async fn token(&self) -> Result<String> {
        match &self.auth {
            Auth::File { token, .. } => Ok(token.read().unwrap().clone()),
            Auth::App(app) => self.app_token(app, None).await,
        }
    }

    /// Another token than `refused`, if there is one.
    async fn new_token(&self, refused: &str) -> Result<Option<String>> {
        match &self.auth {
            Auth::File { path, token } => {
                let Some(new) = read_token(path).ok().filter(|t| t != refused) else { return Ok(None) };
                tracing::info!(repo = self.repo, "the token was refused; using the new one in its file");
                *token.write().unwrap() = new.clone();
                Ok(Some(new))
            }
            Auth::App(app) => self.app_token(app, Some(refused)).await.map(Some),
        }
    }

    /// The App's current token, or a new one if that is `refused` or runs out.
    async fn app_token(&self, app: &App, refused: Option<&str>) -> Result<String> {
        let mut held = app.token.lock().await;
        let usable = held.as_ref().filter(|t| t.is_valid() && refused != Some(&t.text));
        if let Some(t) = usable
            && t.is_fresh()
        {
            return Ok(t.text.clone());
        }
        match self.fetch_app_token(app).await {
            Ok(token) => Ok(held.insert(token).text.clone()),
            Err(e) => {
                let Some(t) = usable else { return Err(e.context("logging in as a GitHub App")) };
                tracing::warn!(repo = self.repo, "renewing the token of the GitHub App: {e:#}");
                Ok(t.text.clone())
            }
        }
    }

    async fn fetch_app_token(&self, app: &App) -> Result<Token> {
        #[derive(Deserialize)]
        struct Installation {
            id: u64,
        }
        #[derive(Deserialize)]
        struct Answer {
            token: String,
        }
        let statement = app.statement(unix_now())?;
        // Looked up every time: it changes when the App is installed again.
        let path = format!("repos/{}/installation", self.repo);
        let response = self.request(Method::GET, &path, &statement).send().await?;
        ensure!(response.status() != StatusCode::NOT_FOUND, "the App is not installed on {}", self.repo);
        let installation: Installation = self.check(response).await?.json().await?;
        // Good for this repository and what we do there, whatever else the App may do.
        let body = json!({
            "repositories": [self.repo.rsplit('/').next()],
            "permissions": {"administration": "write", "actions": "read"},
        });
        let asked = Instant::now();
        let path = format!("app/installations/{}/access_tokens", installation.id);
        let response = self.request(Method::POST, &path, &statement).json(&body).send().await?;
        let answer: Answer = self.check(response).await?.json().await?;
        Ok(Token::new(answer.token, asked))
    }

    async fn call(&self, method: Method, path: &str, etag: Option<&str>, body: Option<&Value>) -> Result<Response> {
        let paused = *self.paused.lock().unwrap();
        if let Some(left) = paused.and_then(|t| t.checked_duration_since(Instant::now())) {
            bail!("rate limit reached; asking again in {}s", left.as_secs() + 1);
        }
        let path = format!("repos/{}/{path}", self.repo);
        let send = |token: &str| {
            let mut req = self.request(method.clone(), &path, token);
            if let Some(etag) = etag {
                req = req.header(header::IF_NONE_MATCH, etag);
            }
            if let Some(body) = body {
                req = req.json(body);
            }
            req.send()
        };
        let token = self.token().await?;
        let response = match send(&token).await {
            // Typically a kept connection that the other side had closed.
            Err(e) if method == Method::GET && !e.is_timeout() => send(&token).await?,
            first => first?,
        };
        if response.status() == StatusCode::UNAUTHORIZED
            && let Some(token) = self.new_token(&token).await?
        {
            return Ok(send(&token).await?);
        }
        Ok(response)
    }

    async fn check(&self, response: Response) -> Result<Response> {
        let status = response.status();
        if status.is_success() {
            return Ok(response);
        }
        let url = response.url().path().to_string();
        let headers = response.headers().clone();
        let body: String = response.text().await.unwrap_or_default().chars().take(300).collect();
        if let Some(wait) = rate_limit(status, &headers, &body, unix_now()) {
            *self.paused.lock().unwrap() = Some(Instant::now() + wait);
            bail!("{url}: rate limit reached; asking again in {}s", wait.as_secs());
        }
        bail!("{url}: {status} {body}")
    }

    async fn get<T: serde::de::DeserializeOwned>(&self, path: &str) -> Result<T> {
        let cached = self.cache.lock().unwrap().get(path);
        let etag = cached.as_ref().map(|(etag, _)| etag.as_str());
        let response = self.call(Method::GET, path, etag, None).await?;
        if response.status() == StatusCode::NOT_MODIFIED {
            let (_, body) = cached.context("304 without a cached body")?;
            return Ok(serde_json::from_value((*body).clone())?);
        }
        let response = self.check(response).await?;
        let etag = response.headers().get(header::ETAG).and_then(|v| v.to_str().ok()).map(String::from);
        let body: Value = response.json().await?;
        if let Some(etag) = etag {
            self.cache.lock().unwrap().put(path, etag, Arc::new(body.clone()));
        }
        serde_json::from_value(body).with_context(|| format!("unexpected response from {path}"))
    }

    pub async fn runners(&self) -> Result<Vec<Runner>> {
        let mut all = Vec::new();
        for page in 1..=MAX_PAGES {
            let list: RunnerList = self.get(&format!("actions/runners?per_page=100&page={page}")).await?;
            let got = list.runners.len();
            all.extend(list.runners.into_iter().map(|r| Runner {
                id: r.id,
                name: r.name,
                busy: r.busy,
                online: !r.status.eq_ignore_ascii_case("offline"),
            }));
            // Gitea ignores paging here and returns everything at once.
            if got < 100 || all.len() as u64 >= list.total_count {
                break;
            }
        }
        if self.kind == ProviderKind::Gitea && all.iter().any(|r| r.online && !r.busy) {
            // Gitea's flag only means "reported in the last 10 seconds", about as
            // often as a runner with a silent job reports and as we poll. Its job
            // list says which runners really have one.
            let working = self.gitea_working_runners().await?;
            for r in all.iter_mut().filter(|r| r.online) {
                r.busy |= working.contains(&r.id);
            }
        }
        Ok(all)
    }

    async fn gitea_working_runners(&self) -> Result<HashSet<u64>> {
        let jobs = self.jobs("actions/jobs?status=in_progress&limit=50", 50).await?;
        Ok(jobs.iter().filter_map(|j| j.runner_id).collect())
    }

    /// All pages of a list of jobs. `path` asks for `size` of them per page.
    async fn jobs(&self, path: &str, size: usize) -> Result<Vec<RawJob>> {
        let mut all = Vec::new();
        for page in 1..=MAX_PAGES {
            let jobs = self.get::<JobList>(&format!("{path}&page={page}")).await?.jobs.unwrap_or_default();
            let got = jobs.len();
            all.extend(jobs);
            if got < size {
                break;
            }
        }
        Ok(all)
    }

    async fn github_run_jobs(&self, run: &str) -> Result<Vec<RawJob>> {
        self.jobs(&format!("actions/runs/{run}/jobs?filter=latest&per_page=100"), 100).await
    }

    /// The runs that can have jobs waiting. One in progress can, too.
    async fn github_open_runs(&self) -> Result<Vec<u64>> {
        let mut ids = Vec::new();
        for state in ["queued", "in_progress"] {
            for page in 1..=MAX_PAGES {
                let path = format!("actions/runs?status={state}&per_page=50&page={page}");
                let runs = self.get::<RunList>(&path).await?.workflow_runs;
                ids.extend(runs.iter().map(|r| r.id));
                if runs.len() < 50 {
                    break;
                }
            }
        }
        // A run can change its state or page while we read.
        let mut seen = HashSet::new();
        ids.retain(|id| seen.insert(*id));
        Ok(ids)
    }

    pub async fn queued_jobs(&self) -> Result<Vec<QueuedJob>> {
        let jobs = match self.kind {
            ProviderKind::Gitea => self.jobs("actions/jobs?status=queued&limit=50", 50).await?,
            ProviderKind::Github => {
                let mut jobs = Vec::new();
                for run in self.github_open_runs().await? {
                    jobs.extend(self.github_run_jobs(&run.to_string()).await?);
                }
                jobs
            }
        };
        Ok(jobs
            .into_iter()
            // Others wait for an approval or for another job, not for a runner.
            .filter(|j| j.status == "queued")
            .map(|j| QueuedJob {
                created: j.created_at.as_deref().and_then(unix_time),
                labels: j.labels.unwrap_or_default(),
            })
            .collect())
    }

    /// Create a single-use runner for `pool`. Returns what the guest needs, and
    /// the id by which the platform knows the runner.
    pub async fn register(
        &self,
        name: &str,
        pool: &str,
        gitea_runner: &std::path::Path,
        work: &std::path::Path,
    ) -> Result<(Credential, u64)> {
        match self.kind {
            ProviderKind::Github => {
                #[derive(Deserialize)]
                struct Jit {
                    encoded_jit_config: String,
                    runner: JitRunner,
                }
                #[derive(Deserialize)]
                struct JitRunner {
                    id: u64,
                }
                let body = json!({
                    "name": name,
                    "runner_group_id": 1,
                    "labels": ["self-hosted", "linux", "x64", pool],
                    "work_folder": "_work",
                });
                let response = self.call(Method::POST, "actions/runners/generate-jitconfig", None, Some(&body)).await?;
                let jit: Jit = self.check(response).await?.json().await?;
                Ok((Credential::GithubJit(jit.encoded_jit_config), jit.runner.id))
            }
            ProviderKind::Gitea => {
                #[derive(Deserialize)]
                struct Token {
                    token: String,
                }
                let response = self.call(Method::POST, "actions/runners/registration-token", None, None).await?;
                let token: Token = self.check(response).await?.json().await?;
                // Registration happens on the host: the registration token is
                // reusable and must never reach a guest.
                tokio::fs::create_dir_all(work).await?;
                let instance = self.base.trim_end_matches("/api/v1");
                let out = tokio::process::Command::new(gitea_runner)
                    .args(["register", "--no-interactive", "--ephemeral"])
                    .args(["--instance", instance, "--name", name])
                    .args(["--labels", &format!("{pool}:host")])
                    .env("GITEA_RUNNER_REGISTRATION_TOKEN", &token.token)
                    .current_dir(work)
                    .kill_on_drop(true)
                    .output()
                    .await
                    .context("running gitea-runner register")?;
                let file = tokio::fs::read_to_string(work.join(".runner")).await;
                let _ = tokio::fs::remove_dir_all(work).await;
                ensure!(
                    out.status.success(),
                    "gitea-runner register failed: {}",
                    String::from_utf8_lossy(&out.stderr).trim()
                );
                let runner_file = file.context("gitea-runner wrote no .runner file")?;
                let id = gitea_id(&runner_file)?;
                Ok((Credential::Gitea { runner_file }, id))
            }
        }
    }

    /// Remove a runner registration. Fails if the platform says it is busy.
    pub async fn delete_runner(&self, id: u64) -> Result<()> {
        let response = self.call(Method::DELETE, &format!("actions/runners/{id}"), None, None).await?;
        if response.status() == StatusCode::NOT_FOUND {
            return Ok(());
        }
        self.check(response).await?;
        Ok(())
    }

    /// The platform's verdict on the job `runner` ran, once there is one.
    pub async fn job_conclusion(
        &self,
        runner: &str,
        credential: &Credential,
        run_id: Option<&str>,
    ) -> Result<Option<String>> {
        let found = |j: &RawJob| j.conclusion.clone().filter(|c| !c.is_empty());
        match credential {
            Credential::Gitea { runner_file } => {
                // Gitea deletes an ephemeral runner after its job, so the job no
                // longer names it. The numeric id stays.
                let id = gitea_id(runner_file)?;
                for page in 1..=4 {
                    let path = format!("actions/jobs?limit=50&sort=id&order=desc&page={page}");
                    let jobs = self.get::<JobList>(&path).await?.jobs.unwrap_or_default();
                    if jobs.is_empty() {
                        break;
                    }
                    if let Some(job) = jobs.iter().find(|j| j.runner_id == Some(id)) {
                        return Ok(found(job));
                    }
                }
                Ok(None)
            }
            Credential::GithubJit(_) => {
                // The run id comes from the guest: only digits may reach a URL, and
                // the answer only counts if the platform names this runner.
                let Some(id) = run_id.filter(|i| !i.is_empty() && i.chars().all(|c| c.is_ascii_digit())) else {
                    return Ok(None);
                };
                let jobs = self.github_run_jobs(id).await?;
                Ok(jobs.iter().find(|j| j.runner_name.as_deref() == Some(runner)).and_then(found))
            }
        }
    }
}

fn gitea_id(runner_file: &str) -> Result<u64> {
    serde_json::from_str::<Value>(runner_file)?["id"].as_u64().context(".runner has no id")
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::extract::Path;
    use axum::http::{HeaderMap, StatusCode};
    use axum::routing::{get, post};
    use axum::{Json, Router};

    #[test]
    fn a_token_file_holds_only_the_token() {
        let file = std::env::temp_dir().join(format!("mvos-token-test-{}", std::process::id()));
        let read = |text: &str| {
            std::fs::write(&file, text).unwrap();
            read_token(&file).map_err(|e| e.to_string())
        };
        assert_eq!(read("github_pat_1a\r\n").unwrap(), "github_pat_1a");
        for bad in ["one\ntwo\n", "\x1b[200~one\x1b[201~\n", "one two", "\u{feff}one"] {
            let error = read(bad).unwrap_err();
            assert!(error.contains("nothing but the token") && !error.contains("one"), "{error}");
        }
        assert!(read("\n").unwrap_err().contains("is empty"));
        std::fs::remove_file(&file).unwrap();
        assert!(read_token(&file).is_err());
    }

    fn labels(l: &[&str]) -> Vec<String> {
        l.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn label_matching() {
        assert!(pool_matches("mvos", &labels(&["mvos"])));
        assert!(pool_matches("mvos", &labels(&["self-hosted", "Linux", "MVOS"])));
        assert!(!pool_matches("mvos", &labels(&["self-hosted"])));
        assert!(!pool_matches("mvos", &labels(&["mvos", "gpu"])));
        assert!(!pool_matches("mvos", &labels(&["mvos-large"])));
    }

    /// A stand-in for the parts of the GitHub API the controller calls.
    async fn fake_github() -> String {
        let app = Router::new()
            .route(
                "/repos/alice/app/actions/runners",
                get(|| async {
                    Json(json!({"total_count": 1, "runners": [{"id": 7, "name": "r1", "busy": true, "status": "online"}]}))
                }),
            )
            .route(
                "/repos/alice/app/actions/runs",
                get(|headers: HeaderMap| async move {
                    if headers.contains_key("if-none-match") {
                        return (StatusCode::NOT_MODIFIED, [("etag", "\"a\"")], String::new());
                    }
                    (StatusCode::OK, [("etag", "\"a\"")], json!({"workflow_runs": [{"id": 5}]}).to_string())
                }),
            )
            .route(
                "/repos/alice/app/actions/runs/{id}/jobs",
                get(|Path(_): Path<u64>| async {
                    Json(json!({"jobs": [
                        {"status": "queued", "labels": ["mvos"], "created_at": "2027-01-01T00:00:00Z"},
                        {"status": "completed", "conclusion": "success", "labels": ["mvos"], "runner_name": "r1"},
                    ]}))
                }),
            )
            .route(
                "/repos/alice/app/actions/runners/generate-jitconfig",
                post(|Json(b): Json<Value>| async move {
                    assert_eq!(b["labels"][3], "mvos");
                    (StatusCode::CREATED, Json(json!({"encoded_jit_config": "abc", "runner": {"id": 23}})))
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn talks_to_github() {
        let token = std::env::temp_dir().join(format!("mvos-test-token-{}", std::process::id()));
        std::fs::write(&token, "t\n").unwrap();
        let repo = Repo {
            name: "alice/app".into(),
            provider: ProviderKind::Github,
            api_url: Some(fake_github().await),
            token_file: Some(token.clone()),
            github_app: None,
            env: Default::default(),
            pools: vec![],
        };
        let client = Client::new(&repo).unwrap();
        assert_eq!(
            client.runners().await.unwrap(),
            vec![Runner { id: 7, name: "r1".into(), busy: true, online: true }]
        );
        // Twice: the second round is answered from the ETag cache.
        for _ in 0..2 {
            assert_eq!(client.queued_jobs().await.unwrap().len(), 1);
        }
        let jit = Credential::GithubJit(String::new());
        assert_eq!(client.job_conclusion("r1", &jit, Some("5")).await.unwrap().as_deref(), Some("success"));
        assert_eq!(client.job_conclusion("other", &jit, Some("5")).await.unwrap(), None);
        assert_eq!(client.job_conclusion("r1", &jit, Some("5/../../x")).await.unwrap(), None);
        let cred = client.register("n", "mvos", "x".as_ref(), "y".as_ref()).await.unwrap();
        assert!(matches!(cred, (Credential::GithubJit(s), 23) if s == "abc"));
        std::fs::remove_file(token).unwrap();
    }

    /// A GitHub client for `app`, and the file with its token, `old`.
    async fn github_client(name: &str, app: Router) -> (Client, PathBuf) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await });
        let token_file = std::env::temp_dir().join(format!("mvos-{name}-{}", std::process::id()));
        std::fs::write(&token_file, "old").unwrap();
        let repo = Repo {
            name: "alice/app".into(),
            provider: ProviderKind::Github,
            api_url: Some(url),
            token_file: Some(token_file.clone()),
            github_app: None,
            env: Default::default(),
            pools: vec![],
        };
        (Client::new(&repo).unwrap(), token_file)
    }

    #[tokio::test]
    async fn takes_a_new_token_from_the_file_once_the_old_one_is_refused() {
        let app = Router::new().route(
            "/repos/alice/app/actions/runners",
            get(|headers: HeaderMap| async move {
                if headers["authorization"] != "Bearer new" {
                    return Err((StatusCode::UNAUTHORIZED, "Bad credentials"));
                }
                Ok(Json(json!({"total_count": 0, "runners": []})))
            }),
        );
        let (client, file) = github_client("rotate", app).await;
        let error = client.runners().await.unwrap_err().to_string();
        assert!(error.contains("401"), "{error}");
        // Half written files are not taken for a token.
        std::fs::write(&file, "").unwrap();
        assert!(client.runners().await.is_err());
        std::fs::write(&file, "new\n").unwrap();
        assert!(client.runners().await.unwrap().is_empty());
        // And stays with it.
        std::fs::remove_file(file).unwrap();
        assert!(client.runners().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn logs_in_as_a_github_app() {
        use std::sync::atomic::{AtomicU32, Ordering::SeqCst};
        // How many tokens it gave out; only the last one is accepted. 0: not installed.
        let given = Arc::new(AtomicU32::new(0));
        let installed = Arc::new(AtomicU32::new(0));
        let (g1, g2, i1) = (given.clone(), given.clone(), installed.clone());
        let is_statement = |h: &HeaderMap| h["authorization"].to_str().unwrap().matches('.').count() == 2;
        let app = Router::new()
            .route(
                "/repos/alice/app/installation",
                get(move |headers: HeaderMap| async move {
                    assert!(is_statement(&headers));
                    match i1.load(SeqCst) {
                        0 => Err(StatusCode::NOT_FOUND),
                        id => Ok(Json(json!({"id": id}))),
                    }
                }),
            )
            .route(
                "/app/installations/{id}/access_tokens",
                post(move |Path(id): Path<u32>, headers: HeaderMap, Json(body): Json<Value>| async move {
                    assert!(is_statement(&headers));
                    assert_eq!(id, 42);
                    assert_eq!(body["repositories"], json!(["app"]));
                    assert_eq!(body["permissions"], json!({"administration": "write", "actions": "read"}));
                    let n = g1.fetch_add(1, SeqCst) + 1;
                    (
                        StatusCode::CREATED,
                        Json(json!({"token": format!("ghs_{n}"), "expires_at": "2030-01-01T00:00:00Z"})),
                    )
                }),
            )
            .route(
                "/repos/alice/app/actions/runners",
                get(move |headers: HeaderMap| async move {
                    if headers["authorization"] != format!("Bearer ghs_{}", g2.load(SeqCst)) {
                        return Err(StatusCode::UNAUTHORIZED);
                    }
                    Ok(Json(json!({"total_count": 0, "runners": []})))
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await });
        let key = std::env::temp_dir().join(format!("mvos-login-{}.pem", std::process::id()));
        crate::auth::tests::make_key(&key, &["genrsa", "-traditional"]);
        let repo: Repo = toml::from_str(&format!(
            "name = \"alice/app\"\nprovider = \"github\"\napi_url = \"{url}\"\npool = []\n\
             github_app = {{ id = 7, private_key_file = \"{}\" }}",
            key.display()
        ))
        .unwrap();
        let client = Client::new(&repo).unwrap();
        let error = format!("{:#}", client.runners().await.unwrap_err());
        assert!(error.contains("the App is not installed on alice/app"), "{error}");
        installed.store(42, SeqCst);
        // One token serves all, also those who ask at the same time.
        let (a, b) = tokio::join!(client.runners(), client.runners());
        assert!(a.is_ok() && b.is_ok() && client.runners().await.is_ok());
        assert_eq!(given.load(SeqCst), 1);
        // Revoked: get another one, once.
        given.fetch_add(1, SeqCst);
        assert!(client.runners().await.is_ok());
        assert_eq!(given.load(SeqCst), 3);
        // About to run out: get another one before that.
        let Auth::App(app) = &client.auth else { panic!() };
        let age = |minutes: u64| Token::new("ghs_3".into(), Instant::now() - Duration::from_secs(minutes * 60));
        *app.token.lock().await = Some(age(57));
        assert!(client.runners().await.is_ok());
        assert_eq!(given.load(SeqCst), 4);
        // If that fails, the old one is used as long as it lasts.
        installed.store(0, SeqCst);
        *app.token.lock().await = Some(Token::new("ghs_4".into(), Instant::now() - Duration::from_secs(57 * 60)));
        assert!(client.runners().await.is_ok());
        *app.token.lock().await = Some(age(61));
        assert!(client.runners().await.is_err());
        std::fs::remove_file(key).unwrap();
    }

    #[tokio::test]
    async fn asks_nothing_more_while_the_rate_limit_is_used_up() {
        use std::sync::atomic::{AtomicU32, Ordering};
        let asked = Arc::new(AtomicU32::new(0));
        let count = asked.clone();
        let app = Router::new().fallback(move || {
            count.fetch_add(1, Ordering::SeqCst);
            async { (StatusCode::FORBIDDEN, [("retry-after", "90")], "slow down") }
        });
        let (client, file) = github_client("limit", app).await;
        for _ in 0..3 {
            let error = client.runners().await.unwrap_err().to_string();
            assert!(error.contains("rate limit reached; asking again in 90s"), "{error}");
            assert!(client.delete_runner(1).await.is_err());
        }
        assert_eq!(asked.load(Ordering::SeqCst), 1);
        // Once the time is over, it does.
        *client.paused.lock().unwrap() = Some(Instant::now());
        assert!(client.runners().await.is_err());
        assert_eq!(asked.load(Ordering::SeqCst), 2);
        std::fs::remove_file(file).unwrap();
    }

    #[test]
    fn tells_a_rate_limit_from_a_missing_permission() {
        let wait = |status, headers: &[(&'static str, &str)], body| {
            let headers =
                headers.iter().map(|(k, v)| (header::HeaderName::from_static(k), v.parse().unwrap())).collect();
            rate_limit(status, &headers, body, 1000).map(|d| d.as_secs())
        };
        let (no, many) = (StatusCode::FORBIDDEN, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(wait(no, &[("x-ratelimit-remaining", "4000")], "Resource not accessible"), None);
        assert_eq!(wait(StatusCode::NOT_FOUND, &[("retry-after", "5")], ""), None);
        assert_eq!(wait(no, &[("retry-after", "5"), ("x-ratelimit-remaining", "0")], ""), Some(5));
        assert_eq!(wait(no, &[("x-ratelimit-remaining", "0"), ("x-ratelimit-reset", "1300")], ""), Some(301));
        // Our clock may be ahead, or the answer nonsense.
        assert_eq!(wait(no, &[("x-ratelimit-remaining", "0"), ("x-ratelimit-reset", "900")], ""), Some(1));
        assert_eq!(wait(many, &[("retry-after", "999999")], ""), Some(3700));
        assert_eq!(wait(no, &[], "You have exceeded a secondary rate limit"), Some(60));
        assert_eq!(wait(many, &[], ""), Some(60));
    }

    #[tokio::test]
    async fn finds_every_job_that_waits_for_a_runner() {
        use axum::extract::Query;
        type Args = Query<HashMap<String, String>>;
        fn page<T: Clone>(all: &[T], args: &HashMap<String, String>) -> Vec<T> {
            let n = |k: &str| args[k].parse::<usize>().unwrap();
            all.iter().skip((n("page") - 1) * n("per_page")).take(n("per_page")).cloned().collect()
        }
        let app = Router::new()
            .route(
                "/repos/alice/app/actions/runs",
                get(|Query(args): Args| async move {
                    // Run 60 is listed with both states, as if it had just changed.
                    let ids = if args["status"] == "queued" { 1..=60 } else { 60..=61 };
                    let runs: Vec<Value> = ids.map(|id| json!({"id": id})).collect();
                    Json(json!({"workflow_runs": page(&runs, &args)}))
                }),
            )
            .route(
                "/repos/alice/app/actions/runs/{id}/jobs",
                get(|Path(id): Path<u64>, Query(args): Args| async move {
                    let job =
                        |status: &str, name: &str| json!({"status": status, "labels": ["mvos"], "runner_name": name});
                    let jobs = match id {
                        // The first page of a large matrix is done.
                        61 => {
                            let mut jobs = vec![job("completed", "r"); 100];
                            jobs.push(job("queued", ""));
                            jobs.push(json!({"status": "completed", "conclusion": "failure", "runner_name": "last"}));
                            jobs
                        }
                        // For an approval, and for a concurrency group.
                        1 => vec![job("waiting", ""), job("pending", "")],
                        _ => vec![job("queued", "")],
                    };
                    Json(json!({"jobs": page(&jobs, &args)}))
                }),
            );
        let (client, file) = github_client("pages", app).await;
        assert_eq!(client.queued_jobs().await.unwrap().len(), 60);
        let jit = Credential::GithubJit(String::new());
        assert_eq!(client.job_conclusion("last", &jit, Some("61")).await.unwrap().as_deref(), Some("failure"));
        std::fs::remove_file(file).unwrap();
    }

    #[test]
    fn job_times_are_read_in_every_zone() {
        // Gitea uses its own zone.
        for text in ["2027-01-01T00:00:00Z", "2027-01-01T08:00:00+08:00"] {
            assert_eq!(unix_time(text), Some(1_798_761_600), "{text}");
        }
        assert_eq!(unix_time("0001-01-01T00:00:00Z"), None);
        assert_eq!(unix_time("yesterday"), None);
    }

    #[test]
    fn the_cache_forgets_what_was_not_used_for_longest() {
        let mut cache = Cache::default();
        for i in 0..Cache::SIZE {
            cache.put(&i.to_string(), "e".into(), Arc::new(Value::Null));
        }
        assert!(cache.get("0").is_some());
        cache.put("new", "e".into(), Arc::new(Value::Null));
        assert!(cache.get("0").is_some() && cache.get("new").is_some());
        assert!(cache.get("1").is_none());
        assert_eq!(cache.entries.len(), Cache::SIZE);
    }

    /// A Gitea client for `app`, and the directory holding its token.
    async fn gitea_client(name: &str, app: Router) -> (Client, std::path::PathBuf) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let dir = std::env::temp_dir().join(format!("mvos-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("token"), "t").unwrap();
        let repo: Repo = toml::from_str(&format!(
            "name = \"alice/app\"\nprovider = \"gitea\"\napi_url = \"{url}\"\ntoken_file = \"{}\"\n[[pool]]\nlabel = \"l\"\nvcpus = 1\nmemory_mib = 1024\ndisk_gib = 4\nmax = 1\n",
            dir.join("token").display()
        ))
        .unwrap();
        (Client::new(&repo).unwrap(), dir)
    }

    #[tokio::test]
    async fn reads_compressed_answers_and_survives_a_dropped_connection() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        // {"total_count": 1, "runners": [{"id": 7, "name": "r1", "busy": false, "status": "online"}]}
        const BODY: &[u8] = &[
            31, 139, 8, 0, 0, 0, 0, 0, 2, 255, 21, 203, 193, 10, 128, 48, 12, 3, 208, 95, 25, 57, 123, 217, 73, 240,
            87, 68, 100, 106, 133, 193, 236, 96, 109, 15, 50, 246, 239, 214, 83, 242, 2, 233, 208, 170, 169, 236, 103,
            53, 86, 44, 33, 78, 1, 205, 152, 169, 137, 107, 237, 200, 151, 231, 236, 43, 167, 135, 188, 162, 69, 184,
            14, 147, 215, 117, 167, 34, 228, 20, 77, 106, 255, 3, 149, 75, 102, 194, 216, 198, 7, 73, 251, 168, 141,
            91, 0, 0, 0,
        ];
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let mut request = vec![0; 4096];
            for answer in [false, true] {
                let (mut stream, _) = listener.accept().await.unwrap();
                let n = stream.read(&mut request).await.unwrap();
                if answer {
                    let head = String::from_utf8_lossy(&request[..n]).to_lowercase();
                    assert!(head.contains("accept-encoding: gzip"), "{head}");
                    let head = format!(
                        "HTTP/1.1 200 OK\r\ncontent-encoding: gzip\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                        BODY.len()
                    );
                    stream.write_all(head.as_bytes()).await.unwrap();
                    stream.write_all(BODY).await.unwrap();
                }
            }
        });
        let token = std::env::temp_dir().join(format!("mvos-gzip-token-{}", std::process::id()));
        std::fs::write(&token, "t").unwrap();
        let repo = Repo {
            name: "alice/app".into(),
            provider: ProviderKind::Github,
            api_url: Some(url),
            token_file: Some(token.clone()),
            github_app: None,
            env: Default::default(),
            pools: vec![],
        };
        assert_eq!(Client::new(&repo).unwrap().runners().await.unwrap()[0].name, "r1");
        server.await.unwrap();
        std::fs::remove_file(token).unwrap();
    }

    #[tokio::test]
    async fn gitea_runner_with_a_silent_job_is_busy() {
        let app = Router::new()
            .route(
                "/api/v1/repos/alice/app/actions/runners",
                get(|| async {
                    Json(json!({"total_count": 3, "runners": [
                        {"id": 7, "name": "silent", "busy": false, "status": "online"},
                        {"id": 8, "name": "idle", "busy": false, "status": "online"},
                        {"id": 9, "name": "dead", "busy": false, "status": "offline"}
                    ]}))
                }),
            )
            .route(
                "/api/v1/repos/alice/app/actions/jobs",
                get(|axum::extract::RawQuery(q): axum::extract::RawQuery| async move {
                    assert!(q.unwrap_or_default().contains("status=in_progress"));
                    Json(json!({"total_count": 2, "jobs": [
                        {"status": "in_progress", "runner_id": 7, "runner_name": "silent"},
                        {"status": "in_progress", "runner_id": 9, "runner_name": "dead"}
                    ]}))
                }),
            );
        let (client, dir) = gitea_client("gitea-busy-test", app).await;
        let busy: Vec<bool> = client.runners().await.unwrap().iter().map(|r| r.busy).collect();
        assert_eq!(busy, [true, false, false]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn gitea_verdict_survives_the_runner_being_deleted() {
        let app = Router::new().route(
            "/api/v1/repos/alice/app/actions/jobs",
            get(|| async {
                Json(json!({"total_count": 2, "jobs": [
                    {"status": "completed", "conclusion": "failure", "runner_id": 8, "runner_name": null},
                    {"status": "completed", "conclusion": "success", "runner_id": 7, "runner_name": null}
                ]}))
            }),
        );
        let (client, dir) = gitea_client("gitea-test", app).await;
        let runner = Credential::Gitea { runner_file: r#"{"id": 7}"#.into() };
        assert_eq!(client.job_conclusion("gone", &runner, None).await.unwrap().as_deref(), Some("success"));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
