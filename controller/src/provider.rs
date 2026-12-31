//! GitHub Actions and Gitea Actions, reduced to what the controller needs.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use anyhow::{Context, Result, bail, ensure};
use reqwest::{Method, StatusCode, header};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::Mutex;

use crate::config::{ProviderKind, Repo};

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
    conclusion: Option<String>,
    #[serde(default)]
    labels: Option<Vec<String>>,
    #[serde(default)]
    runner_name: Option<String>,
    #[serde(default)]
    runner_id: Option<u64>,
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
    token: String,
    http: reqwest::Client,
    /// ETag cache: unchanged GitHub responses do not count against the rate limit.
    cache: Mutex<HashMap<String, (String, Arc<Value>)>>,
}

impl Client {
    pub fn new(repo: &Repo) -> Result<Self> {
        let token = std::fs::read_to_string(&repo.token_file)
            .with_context(|| format!("reading {}", repo.token_file.display()))?
            .trim()
            .to_string();
        ensure!(!token.is_empty(), "{} is empty", repo.token_file.display());
        let base = match (repo.provider, &repo.api_url) {
            (ProviderKind::Github, url) => url.clone().unwrap_or_else(|| "https://api.github.com".into()),
            (ProviderKind::Gitea, Some(url)) => format!("{}/api/v1", url.trim_end_matches('/')),
            (ProviderKind::Gitea, None) => bail!("{}: gitea needs api_url", repo.name),
        };
        Ok(Self {
            kind: repo.provider,
            repo: repo.name.clone(),
            base: base.trim_end_matches('/').to_string(),
            token,
            http: reqwest::Client::builder()
                .user_agent(concat!("mvos-controller/", env!("CARGO_PKG_VERSION")))
                .timeout(std::time::Duration::from_secs(30))
                .build()?,
            cache: Mutex::new(HashMap::new()),
        })
    }

    fn request(&self, method: Method, path: &str) -> reqwest::RequestBuilder {
        let url = format!("{}/repos/{}/{path}", self.base, self.repo);
        let req = self.http.request(method, url);
        match self.kind {
            ProviderKind::Github => req
                .bearer_auth(&self.token)
                .header(header::ACCEPT, "application/vnd.github+json")
                .header("X-GitHub-Api-Version", "2022-11-28"),
            ProviderKind::Gitea => req.header(header::AUTHORIZATION, format!("token {}", self.token)),
        }
    }

    async fn check(response: reqwest::Response) -> Result<reqwest::Response> {
        let status = response.status();
        if status.is_success() {
            return Ok(response);
        }
        let url = response.url().path().to_string();
        let body: String = response.text().await.unwrap_or_default().chars().take(300).collect();
        bail!("{url}: {status} {body}")
    }

    async fn get<T: serde::de::DeserializeOwned>(&self, path: &str) -> Result<T> {
        let cached = self.cache.lock().await.get(path).cloned();
        let send = || {
            let mut req = self.request(Method::GET, path);
            if let Some((etag, _)) = &cached {
                req = req.header(header::IF_NONE_MATCH, etag);
            }
            req.send()
        };
        let response = match send().await {
            // Typically a kept connection that the other side had closed.
            Err(e) if !e.is_timeout() => send().await?,
            first => first?,
        };
        if response.status() == StatusCode::NOT_MODIFIED {
            let (_, body) = cached.context("304 without a cached body")?;
            return Ok(serde_json::from_value((*body).clone())?);
        }
        let response = Self::check(response).await?;
        let etag = response.headers().get(header::ETAG).and_then(|v| v.to_str().ok()).map(String::from);
        let body: Value = response.json().await?;
        if let Some(etag) = etag {
            let mut cache = self.cache.lock().await;
            if cache.len() > 512 {
                cache.clear();
            }
            cache.insert(path.to_string(), (etag, Arc::new(body.clone())));
        }
        serde_json::from_value(body).with_context(|| format!("unexpected response from {path}"))
    }

    pub async fn runners(&self) -> Result<Vec<Runner>> {
        let mut all = Vec::new();
        for page in 1..=20 {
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
        let mut ids = HashSet::new();
        for page in 1..=20 {
            let path = format!("actions/jobs?status=in_progress&limit=50&page={page}");
            let jobs = self.get::<JobList>(&path).await?.jobs.unwrap_or_default();
            ids.extend(jobs.iter().filter_map(|j| j.runner_id));
            if jobs.len() < 50 {
                break;
            }
        }
        Ok(ids)
    }

    pub async fn queued_jobs(&self) -> Result<Vec<QueuedJob>> {
        let mut jobs = Vec::new();
        match self.kind {
            ProviderKind::Gitea => {
                let list: JobList = self.get("actions/jobs?status=queued&limit=50").await?;
                jobs.extend(list.jobs.unwrap_or_default());
            }
            ProviderKind::Github => {
                // A run already in progress can still have jobs waiting for a runner.
                for state in ["queued", "in_progress"] {
                    let runs: RunList = self.get(&format!("actions/runs?status={state}&per_page=50")).await?;
                    for run in runs.workflow_runs {
                        let list: JobList =
                            self.get(&format!("actions/runs/{}/jobs?filter=latest&per_page=100", run.id)).await?;
                        jobs.extend(list.jobs.unwrap_or_default());
                    }
                }
            }
        }
        Ok(jobs
            .into_iter()
            .filter(|j| matches!(j.status.as_str(), "queued" | "waiting" | "pending"))
            .map(|j| QueuedJob { labels: j.labels.unwrap_or_default() })
            .collect())
    }

    /// Create a single-use runner for `pool` and return what the guest needs.
    pub async fn register(
        &self,
        name: &str,
        pool: &str,
        gitea_runner: &std::path::Path,
        work: &std::path::Path,
    ) -> Result<Credential> {
        match self.kind {
            ProviderKind::Github => {
                #[derive(Deserialize)]
                struct Jit {
                    encoded_jit_config: String,
                }
                let body = json!({
                    "name": name,
                    "runner_group_id": 1,
                    "labels": ["self-hosted", "linux", "x64", pool],
                    "work_folder": "_work",
                });
                let response =
                    self.request(Method::POST, "actions/runners/generate-jitconfig").json(&body).send().await?;
                let jit: Jit = Self::check(response).await?.json().await?;
                Ok(Credential::GithubJit(jit.encoded_jit_config))
            }
            ProviderKind::Gitea => {
                #[derive(Deserialize)]
                struct Token {
                    token: String,
                }
                let response = self.request(Method::POST, "actions/runners/registration-token").send().await?;
                let token: Token = Self::check(response).await?.json().await?;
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
                Ok(Credential::Gitea { runner_file: file.context("gitea-runner wrote no .runner file")? })
            }
        }
    }

    /// Remove a runner registration. Fails if the platform says it is busy.
    pub async fn delete_runner(&self, id: u64) -> Result<()> {
        let response = self.request(Method::DELETE, &format!("actions/runners/{id}")).send().await?;
        if response.status() == StatusCode::NOT_FOUND {
            return Ok(());
        }
        Self::check(response).await?;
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
                let id = serde_json::from_str::<Value>(runner_file)?["id"].as_u64().context(".runner has no id")?;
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
                let list: JobList = self.get(&format!("actions/runs/{id}/jobs?filter=latest&per_page=100")).await?;
                let job = list.jobs.unwrap_or_default().into_iter().find(|j| j.runner_name.as_deref() == Some(runner));
                Ok(job.as_ref().and_then(found))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::extract::Path;
    use axum::http::{HeaderMap, StatusCode};
    use axum::routing::{get, post};
    use axum::{Json, Router};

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
                        {"status": "queued", "labels": ["mvos"]},
                        {"status": "completed", "conclusion": "success", "labels": ["mvos"], "runner_name": "r1"},
                    ]}))
                }),
            )
            .route(
                "/repos/alice/app/actions/runners/generate-jitconfig",
                post(|Json(b): Json<Value>| async move {
                    assert_eq!(b["labels"][3], "mvos");
                    (StatusCode::CREATED, Json(json!({"encoded_jit_config": "abc"})))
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
            token_file: token.clone(),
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
            assert_eq!(client.queued_jobs().await.unwrap().len(), 2);
        }
        let jit = Credential::GithubJit(String::new());
        assert_eq!(client.job_conclusion("r1", &jit, Some("5")).await.unwrap().as_deref(), Some("success"));
        assert_eq!(client.job_conclusion("other", &jit, Some("5")).await.unwrap(), None);
        assert_eq!(client.job_conclusion("r1", &jit, Some("5/../../x")).await.unwrap(), None);
        let cred = client.register("n", "mvos", "x".as_ref(), "y".as_ref()).await.unwrap();
        assert!(matches!(cred, Credential::GithubJit(s) if s == "abc"));
        std::fs::remove_file(token).unwrap();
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
            token_file: token.clone(),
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
