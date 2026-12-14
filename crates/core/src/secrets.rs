//! API keys and the Hugging Face token.
//!
//! The Hugging Face token lives in the OS keychain. The two local keys live in owner-only
//! files: OpenCode reads the harness key with `{file:…}`, and llama-server reads its key with
//! `--api-key-file`, so neither ever shows up in a process list.

use std::path::{Path, PathBuf};

use crate::paths::{Paths, write_private};

const KEYRING_SERVICE: &str = "me.aagedal.AgentSuperviser";
const HF_TOKEN_USER: &str = "huggingface";

fn try_random_bytes(buf: &mut [u8]) -> anyhow::Result<()> {
    getrandom::fill(buf).map_err(|e| anyhow::anyhow!("system randomness unavailable: {e}"))
}

pub fn generate_key(prefix: &str) -> String {
    let mut bytes = [0u8; 24];
    getrandom::fill(&mut bytes).expect("system randomness");
    format!("{prefix}{}", hex::encode(bytes))
}

fn try_generate_key(prefix: &str) -> anyhow::Result<String> {
    let mut bytes = [0u8; 24];
    try_random_bytes(&mut bytes)?;
    Ok(format!("{prefix}{}", hex::encode(bytes)))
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
    let key = try_generate_key(prefix)?;
    // Write to a unique 0o600 temp file first, then publish with `hard_link` so `path`
    // is never visible as a 0-byte file to a concurrent caller.
    let mut nonce = [0u8; 8];
    try_random_bytes(&mut nonce)?;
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
    match link_res {
        Ok(()) => {
            let _ = std::fs::remove_file(&tmp);
            Ok(key)
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            let _ = std::fs::remove_file(&tmp);
            ensure_private(path);
            let existing = std::fs::read_to_string(path)?;
            let existing = existing.trim();
            if !existing.is_empty() {
                return Ok(existing.to_string());
            }
            write_private(path, key.as_bytes())?;
            Ok(key)
        }
        Err(e) if e.kind() == std::io::ErrorKind::Unsupported || e.kind() == std::io::ErrorKind::PermissionDenied => {
            // Filesystems without hard-link support (e.g. FAT/exFAT/network mounts): fall back to atomic rename.
            if let Err(rename_err) = std::fs::rename(&tmp, path) {
                let _ = std::fs::remove_file(&tmp);
                return Err(rename_err.into());
            }
            ensure_private(path);
            Ok(key)
        }
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            Err(e.into())
        }
    }
}

pub fn local_api_key(paths: &Paths) -> anyhow::Result<String> {
    key_file(&paths.local_api_key(), "sk-local-")
}

/// Returns (creating atomically if missing) the guard API key scoped strictly to `project_id`.
pub fn project_api_key(paths: &Paths, project_id: &str) -> anyhow::Result<String> {
    key_file(&paths.project_api_key(project_id), "sk-proj-")
}

/// Removes the persisted per-project guard API key file when a project is deleted.
pub fn remove_project_api_key(paths: &Paths, project_id: &str) {
    let _ = std::fs::remove_file(paths.project_api_key(project_id));
}

pub fn regenerate_local_api_key(paths: &Paths) -> anyhow::Result<String> {
    let key = try_generate_key("sk-local-")?;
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
        try_random_bytes(&mut nonce)?;
        let path = dir.join(format!("upstream-api-key.{}.{}", std::process::id(), hex::encode(nonce)));
        let key = try_generate_key("sk-upstream-")?;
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

fn pid_is_alive(pid: u32) -> bool {
    if pid == std::process::id() {
        return true;
    }
    #[cfg(unix)]
    {
        unsafe extern "C" {
            fn kill(pid: i32, sig: i32) -> i32;
        }
        const EPERM: i32 = 1;
        let Ok(pid_i32) = i32::try_from(pid) else {
            return false;
        };
        if pid_i32 <= 0 {
            return false;
        }
        // `kill(pid, 0)` checks process existence without sending a signal; EPERM means the
        // process exists but belongs to another user.
        let ret = unsafe { kill(pid_i32, 0) };
        ret == 0 || std::io::Error::last_os_error().raw_os_error() == Some(EPERM)
    }
    #[cfg(not(unix))]
    {
        false
    }
}

/// Removes stale per-launch `upstream-api-key.<pid>.<nonce>` files left behind by crashed runs,
/// skipping files owned by the current or any other live process.
pub fn cleanup_stale_ephemeral_keys(paths: &Paths) {
    let Some(dir) = paths.upstream_api_key().parent().map(Path::to_path_buf) else { return };
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let name = entry.file_name();
        if let Some(s) = name.to_str()
            && let Some(rest) = s.strip_prefix("upstream-api-key.")
        {
            if let Some(pid) = rest.split('.').next().and_then(|p| p.parse::<u32>().ok())
                && pid_is_alive(pid)
            {
                continue;
            }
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
