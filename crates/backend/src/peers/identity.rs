//! This machine's peer identity: a self-signed TLS certificate whose SHA-256 fingerprint is what
//! paired machines pin. The key lives in the app's private `keys/` folder, which sandboxed agents
//! can't read.

use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use sha2::{Digest, Sha256};

pub struct Identity {
    pub cert_der: CertificateDer<'static>,
    key_der: Vec<u8>,
    /// Lowercase hex SHA-256 of the certificate.
    pub fingerprint: String,
}

impl Identity {
    /// Loads the identity from `keys_dir`, creating it on first use.
    pub fn load_or_create(keys_dir: &Path) -> anyhow::Result<Self> {
        let (cert_path, key_path) = paths(keys_dir);
        if let (Ok(cert), Ok(key)) = (std::fs::read(&cert_path), std::fs::read(&key_path))
            && !cert.is_empty()
            && !key.is_empty()
        {
            return Ok(Self::from_parts(cert, key));
        }
        let generated = rcgen::generate_simple_self_signed(vec!["agent-superviser-peer".to_string()])
            .context("creating this machine's peer certificate")?;
        let cert = generated.cert.der().to_vec();
        let key = generated.signing_key.serialize_der();
        // Key first: a certificate without its key is useless, and the pair is only read when both exist.
        superviser_core::paths::write_private(&key_path, &key)
            .with_context(|| format!("writing {}", key_path.display()))?;
        superviser_core::paths::write_private(&cert_path, &cert)
            .with_context(|| format!("writing {}", cert_path.display()))?;
        Ok(Self::from_parts(cert, key))
    }

    fn from_parts(cert: Vec<u8>, key: Vec<u8>) -> Self {
        let fingerprint = fingerprint(&cert);
        Self { cert_der: CertificateDer::from(cert), key_der: key, fingerprint }
    }

    /// Short stable id shown in discovery (first 16 hex characters of the fingerprint).
    pub fn id(&self) -> String {
        id_from_fingerprint(&self.fingerprint)
    }

    pub fn key(&self) -> PrivateKeyDer<'static> {
        PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(self.key_der.clone()))
    }

    #[cfg(test)]
    pub fn ephemeral() -> Self {
        let generated = rcgen::generate_simple_self_signed(vec!["agent-superviser-peer".to_string()]).unwrap();
        Self::from_parts(generated.cert.der().to_vec(), generated.signing_key.serialize_der())
    }
}

fn paths(keys_dir: &Path) -> (PathBuf, PathBuf) {
    (keys_dir.join("peer-identity.crt"), keys_dir.join("peer-identity.key"))
}

pub fn fingerprint(der: &[u8]) -> String {
    hex(&Sha256::digest(der))
}

pub fn id_from_fingerprint(fp: &str) -> String {
    fp.chars().take(16).collect()
}

/// `a1b2c3d4…` → `A1B2 C3D4 E5F6` for showing next to a machine so people can compare.
pub fn display_fingerprint(fp: &str) -> String {
    let upper: Vec<char> = fp.chars().take(12).map(|c| c.to_ascii_uppercase()).collect();
    upper.chunks(4).map(|c| c.iter().collect::<String>()).collect::<Vec<_>>().join(" ")
}

pub fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(out, "{b:02x}");
    }
    out
}

pub fn unhex(s: &str) -> anyhow::Result<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        bail!("odd-length hex");
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).context("invalid hex"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn creates_once_and_reloads_the_same_identity() {
        let dir = std::env::temp_dir().join(format!("peer-id-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let a = Identity::load_or_create(&dir).unwrap();
        let b = Identity::load_or_create(&dir).unwrap();
        assert_eq!(a.fingerprint, b.fingerprint);
        assert_eq!(a.fingerprint.len(), 64);
        assert_eq!(a.id().len(), 16);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn hex_round_trips_and_display_groups() {
        assert_eq!(unhex(&hex(&[0, 1, 0xab, 0xff])).unwrap(), vec![0, 1, 0xab, 0xff]);
        assert!(unhex("abc").is_err());
        assert_eq!(display_fingerprint("a1b2c3d4e5f6a7b8"), "A1B2 C3D4 E5F6");
    }
}
