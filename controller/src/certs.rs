//! A private CA per repository for mutual TLS between job VMs and their builder.

use std::net::IpAddr;
use std::path::Path;

use anyhow::{Context, Result};
use rcgen::{
    BasicConstraints, CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair, KeyUsagePurpose,
    SanType,
};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Identity {
    pub cert: String,
    pub key: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Bundle {
    pub server_ip: IpAddr,
    pub ca: String,
    pub server: Identity,
    pub client: Identity,
}

fn leaf(
    issuer: &Issuer<'_, KeyPair>,
    name: &str,
    usage: ExtendedKeyUsagePurpose,
    ip: Option<IpAddr>,
) -> Result<Identity> {
    let mut params = CertificateParams::new(Vec::default())?;
    params.distinguished_name.push(DnType::CommonName, name);
    params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
    params.extended_key_usages = vec![usage];
    if let Some(ip) = ip {
        params.subject_alt_names = vec![SanType::IpAddress(ip)];
    }
    let key = KeyPair::generate()?;
    let cert = params.signed_by(&key, issuer)?;
    Ok(Identity { cert: cert.pem(), key: key.serialize_pem() })
}

pub fn generate(repo: &str, server_ip: IpAddr) -> Result<Bundle> {
    let mut params = CertificateParams::new(Vec::default())?;
    params.distinguished_name.push(DnType::CommonName, format!("mvos {repo} CA"));
    params.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
    params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::DigitalSignature];
    let key = KeyPair::generate()?;
    let ca = params.self_signed(&key)?.pem();
    let issuer = Issuer::new(params, key);
    Ok(Bundle {
        server_ip,
        ca,
        server: leaf(&issuer, "buildkitd", ExtendedKeyUsagePurpose::ServerAuth, Some(server_ip))?,
        client: leaf(&issuer, "job", ExtendedKeyUsagePurpose::ClientAuth, None)?,
    })
}

/// Reuse the stored certificates unless the builder address changed.
pub fn load_or_create(path: &Path, repo: &str, server_ip: IpAddr) -> Result<Bundle> {
    if let Ok(text) = std::fs::read_to_string(path)
        && let Ok(bundle) = serde_json::from_str::<Bundle>(&text)
        && bundle.server_ip == server_ip
    {
        return Ok(bundle);
    }
    let bundle = generate(repo, server_ip)?;
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let tmp = path.with_extension("tmp");
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)
        .with_context(|| format!("writing {}", tmp.display()))?;
    file.write_all(serde_json::to_string(&bundle)?.as_bytes())?;
    std::fs::rename(tmp, path)?;
    Ok(bundle)
}
