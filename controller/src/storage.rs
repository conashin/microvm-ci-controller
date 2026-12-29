//! RustFS: one bucket per repository, short-lived credentials limited to it,
//! and promotion of artifacts once a job has passed.

use anyhow::{Context, Result};
use hmac::{Hmac, Mac};
use serde_json::json;
use sha2::{Digest, Sha256};
use time::OffsetDateTime;

use crate::config::Storage;
use crate::sys::run;

/// The longest session RustFS grants.
const STS_SECONDS: u32 = 43200;

#[derive(Debug, Clone)]
pub struct Credentials {
    pub access_key: String,
    pub secret_key: String,
    pub session_token: String,
}

fn hmac(key: &[u8], data: &str) -> Vec<u8> {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC accepts any key length");
    mac.update(data.as_bytes());
    mac.finalize().into_bytes().to_vec()
}

fn signing_key(secret: &str, date: &str, region: &str, service: &str) -> Vec<u8> {
    let k = hmac(format!("AWS4{secret}").as_bytes(), date);
    let k = hmac(&k, region);
    let k = hmac(&k, service);
    hmac(&k, "aws4_request")
}

/// SigV4 headers for a form POST to `/`, the only request shape STS needs.
fn sign_post(
    host: &str,
    region: &str,
    access: &str,
    secret: &str,
    body: &str,
    now: OffsetDateTime,
) -> [(&'static str, String); 3] {
    let date = format!("{:04}{:02}{:02}", now.year(), u8::from(now.month()), now.day());
    let stamp = format!("{date}T{:02}{:02}{:02}Z", now.hour(), now.minute(), now.second());
    let payload = hex::encode(Sha256::digest(body));
    let signed = "host;x-amz-content-sha256;x-amz-date";
    let canonical =
        format!("POST\n/\n\nhost:{host}\nx-amz-content-sha256:{payload}\nx-amz-date:{stamp}\n\n{signed}\n{payload}");
    let scope = format!("{date}/{region}/sts/aws4_request");
    let to_sign = format!("AWS4-HMAC-SHA256\n{stamp}\n{scope}\n{}", hex::encode(Sha256::digest(canonical)));
    let signature = hex::encode(hmac(&signing_key(secret, &date, region, "sts"), &to_sign));
    [
        (
            "authorization",
            format!("AWS4-HMAC-SHA256 Credential={access}/{scope}, SignedHeaders={signed}, Signature={signature}"),
        ),
        ("x-amz-content-sha256", payload),
        ("x-amz-date", stamp),
    ]
}

/// What the job on `runner` may do: read its repository's bucket, write the caches
/// and its own staged files. Verified artifacts, verdicts and what other jobs have
/// staged are not on the list, so a job cannot slip files into another's result.
fn session_policy(bucket: &str, runner: &str) -> String {
    let arn = |path: &str| format!("arn:aws:s3:::{bucket}/{path}");
    json!({
        "Version": "2012-10-17",
        "Statement": [
            {"Effect": "Allow",
             "Action": ["s3:ListBucket", "s3:GetBucketLocation"],
             "Resource": [format!("arn:aws:s3:::{bucket}")]},
            {"Effect": "Allow",
             "Action": ["s3:GetObject"],
             "Resource": [arn("*")]},
            {"Effect": "Allow",
             "Action": ["s3:PutObject", "s3:DeleteObject",
                        "s3:AbortMultipartUpload", "s3:ListMultipartUploadParts"],
             "Resource": [arn("buildkit/*"), arn("deps/*"), arn(&format!("staging/{runner}/*"))]},
        ]
    })
    .to_string()
}

fn xml_value<'a>(xml: &'a str, tag: &str) -> Option<&'a str> {
    let open = format!("<{tag}>");
    let start = xml.find(&open)? + open.len();
    let end = xml[start..].find(&format!("</{tag}>"))?;
    Some(&xml[start..start + end])
}

pub struct Store {
    pub cfg: Storage,
    access: String,
    secret: String,
    http: reqwest::Client,
}

impl Store {
    pub fn new(cfg: &Storage) -> Result<Self> {
        let read = |p: &std::path::Path| -> Result<String> {
            Ok(std::fs::read_to_string(p).with_context(|| format!("reading {}", p.display()))?.trim().to_string())
        };
        Ok(Self {
            access: read(&cfg.sts_access_key_file)?,
            secret: read(&cfg.sts_secret_key_file)?,
            cfg: cfg.clone(),
            http: reqwest::Client::builder().timeout(std::time::Duration::from_secs(20)).build()?,
        })
    }

    pub async fn ensure_bucket(&self, bucket: &str) -> Result<()> {
        let target = format!("{}/{bucket}", self.cfg.rc_alias);
        run("rc", &["bucket", "create", "--ignore-existing", &target]).await?;
        Ok(())
    }

    /// Temporary credentials for the job on `runner`, limited to `bucket`.
    pub async fn credentials(&self, bucket: &str, runner: &str) -> Result<Credentials> {
        let endpoint = self.cfg.endpoint.trim_end_matches('/');
        let host = endpoint.split("://").nth(1).context("storage.endpoint needs a scheme")?;
        let body = format!(
            "Action=AssumeRole&Version=2011-06-15&DurationSeconds={STS_SECONDS}&Policy={}",
            form_encode(&session_policy(bucket, runner))
        );
        let mut request =
            self.http.post(format!("{endpoint}/")).header("content-type", "application/x-www-form-urlencoded");
        for (name, value) in
            sign_post(host, &self.cfg.region, &self.access, &self.secret, &body, OffsetDateTime::now_utc())
        {
            request = request.header(name, value);
        }
        let response = request.body(body).send().await?;
        let status = response.status();
        let xml = response.text().await?;
        anyhow::ensure!(status.is_success(), "AssumeRole: {status} {}", xml.chars().take(300).collect::<String>());
        let field =
            |tag| xml_value(&xml, tag).map(String::from).with_context(|| format!("AssumeRole reply lacks {tag}"));
        Ok(Credentials {
            access_key: field("AccessKeyId")?,
            secret_key: field("SecretAccessKey")?,
            session_token: field("SessionToken")?,
        })
    }

    /// Move a runner's staged files to `artifacts/` (job passed) or delete them.
    pub async fn settle_artifacts(&self, bucket: &str, runner: &str, passed: bool) -> Result<bool> {
        let base = format!("{}/{bucket}", self.cfg.rc_alias);
        let staging = format!("{base}/staging/{runner}/");
        if !has_objects(&run("rc", &["object", "list", "--json", "--recursive", &staging]).await?)? {
            return Ok(false);
        }
        let mut promoted = false;
        if passed {
            run("rc", &["object", "copy", "--recursive", &staging, &format!("{base}/artifacts/{runner}/")]).await?;
            promoted = true;
        }
        run("rc", &["object", "remove", "--recursive", "--force", &staging]).await?;
        Ok(promoted)
    }

    /// Append the gate verdict for one job to `gate/<runner>.json`.
    pub async fn record(&self, bucket: &str, runner: &str, verdict: &serde_json::Value) -> Result<()> {
        let target = format!("{}/{bucket}/gate/{runner}.json", self.cfg.rc_alias);
        crate::sys::run_stdin("rc", &["pipe", &target], &verdict.to_string()).await?;
        Ok(())
    }
}

fn has_objects(listing: &str) -> Result<bool> {
    let listing: serde_json::Value = serde_json::from_str(listing).context("reading the list of staged files")?;
    let items = listing["items"].as_array().context("the list of staged files has no items")?;
    Ok(!items.is_empty())
}

fn form_encode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn derives_the_documented_signing_key() {
        // Example from the AWS Signature Version 4 documentation.
        let key = signing_key("wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY", "20120215", "us-east-1", "iam");
        assert_eq!(hex::encode(key), "f4780e2d9f65fa895f9c67b32ce1baf0b0d8a43505a000a1a9e090d414db404d");
    }

    #[test]
    fn a_job_writes_only_caches_and_its_own_staged_files() {
        let policy: serde_json::Value = serde_json::from_str(&session_policy("repo-a", "r1")).unwrap();
        let mut writable = Vec::new();
        for s in policy["Statement"].as_array().unwrap() {
            let resources = s["Resource"].as_array().unwrap();
            assert!(resources.iter().all(|r| {
                let r = r.as_str().unwrap();
                r == "arn:aws:s3:::repo-a" || r.starts_with("arn:aws:s3:::repo-a/")
            }));
            if s["Action"].as_array().unwrap().iter().any(|a| a == "s3:PutObject" || a == "s3:DeleteObject") {
                writable.extend(resources.iter().map(|r| r.as_str().unwrap().split_once('/').unwrap().1));
            }
        }
        assert_eq!(writable, ["buildkit/*", "deps/*", "staging/r1/*"]);
    }

    #[test]
    fn an_unreadable_listing_is_not_an_empty_one() {
        assert!(!has_objects(r#"{"items": [], "truncated": false}"#).unwrap());
        assert!(has_objects(r#"{"items": [{"key": "staging/r1/out.txt"}]}"#).unwrap());
        assert!(has_objects("").is_err() && has_objects("{}").is_err());
    }

    #[test]
    fn reads_sts_xml() {
        assert_eq!(xml_value("<a><SessionToken>x.y</SessionToken></a>", "SessionToken"), Some("x.y"));
        assert_eq!(xml_value("<a/>", "SessionToken"), None);
    }
}
