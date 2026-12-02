//! API keys and the Hugging Face token.
//!
//! The Hugging Face token lives in the OS keychain. The two local keys live in owner-only
//! files: OpenCode reads the harness key with `{file:…}`, and llama-server reads its key with
//! `--api-key-file`, so neither ever shows up in a process list.

use std::path::{Path, PathBuf};

use crate::paths::{Paths, write_private};

const KEYRING_SERVICE: &str = "me.aagedal.AgentSuperviser";
const HF_TOKEN_USER: &str = "huggingface";

pub fn generate_key(prefix: &str) -> String {
    let mut bytes = [0u8; 24];
    getrandom::fill(&mut bytes).expect("system randomness");
    format!("{prefix}{}", hex::encode(bytes))
}

/// The key in `path`, created atomically on first use so concurrent callers always get the same key.
pub fn key_file(path: &Path, prefix: &str) -> anyhow::Result<String> {
    let ensure_private = |p: &Path| {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o600));
        }
    };
    if let Ok(existing) = std::fs::read_to_string(path) {
        let existing = existing.trim();
        if !existing.is_empty() {
            ensure_private(path);
            return Ok(existing.to_string());
        }
    }
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        crate::paths::private_dir(parent)?;
    }
    let key = generate_key(prefix);
    // Write to a unique 0o600 temp file first, then publish with `hard_link` so `path`
    // is never visible as a 0-byte file to a concurrent caller.
    let mut nonce = [0u8; 8];
    getrandom::fill(&mut nonce).expect("system randomness");
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("key");
    let tmp = path.with_file_name(format!(".{name}.{}.{}.tmp", std::process::id(), hex::encode(nonce)));
    let write_res = (|| -> std::io::Result<()> {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut file = options.open(&tmp)?;
        std::io::Write::write_all(&mut file, key.as_bytes())?;
        std::io::Write::flush(&mut file)?;
        Ok(())
    })();
    if let Err(e) = write_res {
        let _ = std::fs::remove_file(&tmp);
        return Err(e.into());
    }
    let link_res = std::fs::hard_link(&tmp, path);
    let _ = std::fs::remove_file(&tmp);
    match link_res {
        Ok(()) => Ok(key),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            ensure_private(path);
            let existing = std::fs::read_to_string(path)?;
            let existing = existing.trim();
            if !existing.is_empty() {
                return Ok(existing.to_string());
            }
            write_private(path, key.as_bytes())?;
            Ok(key)
        }
        Err(e) => Err(e.into()),
    }
}

pub fn local_api_key(paths: &Paths) -> anyhow::Result<String> {
    key_file(&paths.local_api_key(), "sk-local-")
}

pub fn regenerate_local_api_key(paths: &Paths) -> anyhow::Result<String> {
    let key = generate_key("sk-local-");
    write_private(&paths.local_api_key(), key.as_bytes())?;
    Ok(key)
}

pub fn upstream_api_key(paths: &Paths) -> anyhow::Result<String> {
    key_file(&paths.upstream_api_key(), "sk-upstream-")
}

/// An owner-only (`0o600`) per-launch upstream API key file removed automatically on drop.
/// Named `upstream-api-key.<pid>.<nonce>` inside `keys/` so Seatbelt hides it and
/// `runtime::stop_leftovers` still recognizes leftover inference processes after a crash.
pub struct EphemeralKeyFile {
    path: PathBuf,
    key: String,
}

impl EphemeralKeyFile {
    pub fn create(paths: &Paths) -> anyhow::Result<Self> {
        let base = paths.upstream_api_key();
        let dir = base.parent().ok_or_else(|| anyhow::anyhow!("invalid upstream key path"))?;
        crate::paths::private_dir(dir)?;
        let mut nonce = [0u8; 8];
        getrandom::fill(&mut nonce).expect("system randomness");
        let path = dir.join(format!("upstream-api-key.{}.{}", std::process::id(), hex::encode(nonce)));
        let key = generate_key("sk-upstream-");
        write_private(&path, key.as_bytes())?;
        Ok(Self { path, key })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn key(&self) -> &str {
        &self.key
    }
}

impl Drop for EphemeralKeyFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Removes stale per-launch `upstream-api-key.<pid>.<nonce>` files left behind by crashed runs.
pub fn cleanup_stale_ephemeral_keys(paths: &Paths) {
    let Some(dir) = paths.upstream_api_key().parent().map(Path::to_path_buf) else { return };
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let name = entry.file_name();
        if let Some(s) = name.to_str()
            && s.starts_with("upstream-api-key.")
        {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

fn hf_entry() -> keyring::Result<keyring::Entry> {
    keyring::Entry::new(KEYRING_SERVICE, HF_TOKEN_USER)
}

pub fn hf_token() -> Option<String> {
    hf_entry().ok()?.get_password().ok().filter(|t| !t.is_empty())
}

pub fn set_hf_token(token: Option<&str>) -> anyhow::Result<()> {
    let entry = hf_entry()?;
    match token.map(str::trim).filter(|t| !t.is_empty()) {
        Some(token) => entry.set_password(token)?,
        None => match entry.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => {}
            Err(e) => return Err(e.into()),
        },
    }
    Ok(())
}
