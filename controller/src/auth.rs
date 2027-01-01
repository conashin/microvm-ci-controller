//! Logging in as a GitHub App: a key on this host signs a short statement, for
//! which GitHub hands out a token that is good for an hour.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use base64::prelude::BASE64_URL_SAFE_NO_PAD;
use ring::signature::{RSA_PKCS1_SHA256, RsaKeyPair};
use rustls_pki_types::PrivateKeyDer;
use rustls_pki_types::pem::PemObject;
use serde_json::json;

use crate::config::GithubApp;

/// How long GitHub's tokens last. Counted from the request, so that it does not
/// matter whether this host's clock agrees with theirs.
const LIFETIME: Duration = Duration::from_secs(3600);
/// Get a new one when less than this is left.
const RENEW: Duration = Duration::from_secs(5 * 60);

pub struct App {
    id: String,
    key_file: PathBuf,
    /// Held while a new one is fetched, so that only one is.
    pub token: tokio::sync::Mutex<Option<Token>>,
}

pub struct Token {
    pub text: String,
    expires: Instant,
}

impl Token {
    pub fn new(text: String, asked: Instant) -> Self {
        Self { text, expires: asked + LIFETIME }
    }

    pub fn is_fresh(&self) -> bool {
        self.left() > RENEW
    }

    pub fn is_valid(&self) -> bool {
        !self.left().is_zero()
    }

    fn left(&self) -> Duration {
        self.expires.saturating_duration_since(Instant::now())
    }
}

impl App {
    pub fn new(cfg: &GithubApp) -> Result<Self> {
        // Only to find out now if it is unusable. It is read again for every
        // token, so it can be replaced while the controller runs.
        read_key(&cfg.private_key_file)?;
        Ok(Self { id: cfg.id.clone(), key_file: cfg.private_key_file.clone(), token: Default::default() })
    }

    /// The statement, a JSON Web Token, that we are this App.
    pub fn statement(&self, now: u64) -> Result<String> {
        let key = read_key(&self.key_file)?;
        let encode = |v: serde_json::Value| BASE64_URL_SAFE_NO_PAD.encode(v.to_string());
        // Clocks differ. GitHub accepts at most 10 minutes.
        let claims = json!({"iat": now.saturating_sub(60), "exp": now + 9 * 60, "iss": self.id});
        let text = format!("{}.{}", encode(json!({"alg": "RS256", "typ": "JWT"})), encode(claims));
        let mut signature = vec![0; key.public().modulus_len()];
        key.sign(&RSA_PKCS1_SHA256, &ring::rand::SystemRandom::new(), text.as_bytes(), &mut signature)
            .map_err(|_| anyhow!("signing with {} failed", self.key_file.display()))?;
        Ok(format!("{text}.{}", BASE64_URL_SAFE_NO_PAD.encode(signature)))
    }
}

/// GitHub's downloads are PKCS#1; PKCS#8 works too.
fn read_key(file: &Path) -> Result<RsaKeyPair> {
    let name = file.display();
    let pem = std::fs::read(file).with_context(|| format!("reading {name}"))?;
    // The errors say nothing about the content.
    let key = match PrivateKeyDer::from_pem_slice(&pem) {
        Ok(PrivateKeyDer::Pkcs1(der)) => RsaKeyPair::from_der(der.secret_pkcs1_der()),
        Ok(PrivateKeyDer::Pkcs8(der)) => RsaKeyPair::from_pkcs8(der.secret_pkcs8_der()),
        _ => bail!("{name} is not the private key of a GitHub App (an RSA key in PEM format)"),
    };
    key.map_err(|e| anyhow!("{name} cannot be used: {e}"))
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// A new key made by OpenSSL, as GitHub's are PKCS#1.
    pub fn make_key(file: &Path, args: &[&str]) {
        let made = std::process::Command::new("openssl").args(args).arg("-out").arg(file).output().unwrap();
        assert!(made.status.success(), "{}", String::from_utf8_lossy(&made.stderr));
    }

    #[test]
    fn signs_what_openssl_accepts() {
        let dir = std::env::temp_dir().join(format!("mvos-app-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = |name: &str| dir.join(name);
        let str = |name: &str| dir.join(name).to_str().unwrap().to_string();
        make_key(&path("1.pem"), &["genrsa", "-traditional"]);
        make_key(&path("8.pem"), &["pkcs8", "-topk8", "-nocrypt", "-in", &str("1.pem")]);
        make_key(&path("pub.pem"), &["rsa", "-pubout", "-in", &str("1.pem")]);
        assert!(std::fs::read_to_string(path("1.pem")).unwrap().starts_with("-----BEGIN RSA PRIVATE KEY"));
        assert!(std::fs::read_to_string(path("8.pem")).unwrap().starts_with("-----BEGIN PRIVATE KEY"));
        for key in ["1.pem", "8.pem"] {
            let app = App::new(&GithubApp { id: "Iv1.x".into(), private_key_file: path(key) }).unwrap();
            let statement = app.statement(1_000_000).unwrap();
            let (text, signature) = statement.rsplit_once('.').unwrap();
            let decode = |s: &str| BASE64_URL_SAFE_NO_PAD.decode(s).unwrap();
            let claims: serde_json::Value = serde_json::from_slice(&decode(text.split_once('.').unwrap().1)).unwrap();
            assert_eq!(claims, json!({"iat": 999_940, "exp": 1_000_540, "iss": "Iv1.x"}));
            std::fs::write(path("text"), text).unwrap();
            std::fs::write(path("sig"), decode(signature)).unwrap();
            let args = ["dgst", "-sha256", "-verify", &str("pub.pem"), "-signature", &str("sig"), &str("text")];
            assert!(std::process::Command::new("openssl").args(args).output().unwrap().status.success());
        }
        // Neither a public key nor an encrypted one will do, and nothing of a file is shown.
        std::fs::write(path("odd.pem"), "s3cret").unwrap();
        for bad in ["pub.pem", "odd.pem", "missing.pem"] {
            let error = App::new(&GithubApp { id: "1".into(), private_key_file: path(bad) }).err().unwrap();
            let error = format!("{error:#}");
            assert!(error.contains(bad) && !error.contains("s3cret"), "{error}");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn tokens_are_renewed_before_they_expire() {
        let aged = |minutes: u64| Token::new("t".into(), Instant::now() - Duration::from_secs(minutes * 60));
        assert!(aged(0).is_fresh() && aged(54).is_fresh());
        assert!(!aged(56).is_fresh() && aged(56).is_valid());
        assert!(!aged(61).is_valid());
    }
}
