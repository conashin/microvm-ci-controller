//! Webhooks only make the reconcile loop run sooner. Nothing in the payload is
//! acted upon; the platform API stays the source of truth.

use std::sync::Arc;

use anyhow::{Context, Result};
use axum::Router;
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use hmac::{Hmac, Mac};
use sha2::Sha256;
use tokio::sync::Notify;

use crate::config::Webhook;

#[derive(Clone)]
struct Ctx {
    secret: Arc<Vec<u8>>,
    nudge: Arc<Notify>,
}

pub fn verify(secret: &[u8], body: &[u8], signature_hex: &str) -> bool {
    let Ok(signature) = hex::decode(signature_hex) else { return false };
    let Ok(mut mac) = Hmac::<Sha256>::new_from_slice(secret) else { return false };
    mac.update(body);
    // Constant-time comparison.
    mac.verify_slice(&signature).is_ok()
}

async fn receive(State(ctx): State<Ctx>, headers: HeaderMap, body: Bytes) -> StatusCode {
    let header = |name: &str| headers.get(name).and_then(|v| v.to_str().ok());
    let signature =
        header("x-hub-signature-256").and_then(|s| s.strip_prefix("sha256=")).or_else(|| header("x-gitea-signature"));
    match signature {
        Some(s) if verify(&ctx.secret, &body, s) => {
            ctx.nudge.notify_one();
            StatusCode::NO_CONTENT
        }
        _ => StatusCode::UNAUTHORIZED,
    }
}

pub async fn serve(cfg: &Webhook, nudge: Arc<Notify>) -> Result<()> {
    let secret = std::fs::read_to_string(&cfg.secret_file)
        .with_context(|| format!("reading {}", cfg.secret_file.display()))?
        .trim()
        .as_bytes()
        .to_vec();
    anyhow::ensure!(secret.len() >= 16, "webhook secret must be at least 16 characters");
    let app = Router::new()
        .route("/webhook", post(receive))
        .route("/healthz", get(|| async { "ok" }))
        .layer(DefaultBodyLimit::max(1024 * 1024))
        .with_state(Ctx { secret: Arc::new(secret), nudge });
    let listener =
        tokio::net::TcpListener::bind(&cfg.listen).await.with_context(|| format!("listening on {}", cfg.listen))?;
    tokio::spawn(async move {
        if let Err(e) = axum::serve(listener, app).await {
            tracing::error!("webhook server: {e}");
        }
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checks_signatures() {
        let mut mac = Hmac::<Sha256>::new_from_slice(b"secret").unwrap();
        mac.update(b"body");
        let good = hex::encode(mac.finalize().into_bytes());
        assert!(verify(b"secret", b"body", &good));
        assert!(!verify(b"secret", b"other", &good));
        assert!(!verify(b"wrong", b"body", &good));
        assert!(!verify(b"secret", b"body", "zz"));
    }
}
