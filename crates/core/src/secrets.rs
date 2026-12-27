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
        #[cfg(not(unix))]
        let _ = p;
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

/// Where an active Hugging Face access token was loaded from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HfTokenSource {
    /// Saved directly in the OS Keychain via Agent Superviser Settings.
    Keychain,
    /// Provided by the `HF_TOKEN` environment variable.
    Env,
    /// Saved by the Hugging Face CLI (`hf auth login` / `huggingface-cli login`) at `$HF_HOME/token`.
    Cli,
}

impl HfTokenSource {
    pub fn label(self) -> &'static str {
        match self {
            Self::Keychain => "Saved in Keychain",
            Self::Env => "Using HF_TOKEN",
            Self::Cli => "Signed in via HF CLI",
        }
    }
}

fn hf_entry() -> keyring::Result<keyring::Entry> {
    keyring::Entry::new(KEYRING_SERVICE, HF_TOKEN_USER)
}

fn non_empty_env_path(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

/// Resolves the Hugging Face CLI token file path (`$HF_TOKEN_PATH`, `$HF_HOME/token`, or
/// `~/.cache/huggingface/token`), matching `huggingface_hub`'s default storage layout.
pub fn hf_cli_token_path() -> Option<PathBuf> {
    if let Some(path) = non_empty_env_path("HF_TOKEN_PATH") {
        return Some(path);
    }
    if let Some(hf_home) = non_empty_env_path("HF_HOME") {
        return Some(hf_home.join("token"));
    }
    let base = directories::BaseDirs::new()?;
    let xdg_cache = non_empty_env_path("XDG_CACHE_HOME")
        .unwrap_or_else(|| base.home_dir().join(".cache"));
    Some(xdg_cache.join("huggingface").join("token"))
}

const MAX_HF_TOKEN_FILE_BYTES: u64 = 8 * 1024;

fn is_valid_hf_token(token: &str) -> bool {
    !token.is_empty()
        && token.len() <= 4096
        && token
            .chars()
            .all(|c| c.is_ascii() && !c.is_control() && !c.is_whitespace())
}

fn read_hf_token_file(path: &Path) -> Option<String> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > MAX_HF_TOKEN_FILE_BYTES {
        return None;
    }
    let file = std::fs::File::open(path).ok()?;
    let mut raw = String::new();
    std::io::Read::read_to_string(&mut std::io::Read::take(file, MAX_HF_TOKEN_FILE_BYTES), &mut raw).ok()?;
    let trimmed = raw.trim();
    is_valid_hf_token(trimmed).then(|| trimmed.to_string())
}

/// Returns whether a Hugging Face token is explicitly saved in Agent Superviser's Keychain entry.
pub fn hf_keychain_token_set() -> bool {
    hf_entry()
        .ok()
        .and_then(|e| e.get_password().ok())
        .is_some_and(|t| is_valid_hf_token(t.trim()))
}

/// Returns the active Hugging Face access token and where it came from, checking:
/// 1. Agent Superviser's OS Keychain entry
/// 2. The `HF_TOKEN` environment variable
/// 3. The Hugging Face CLI token file (`hf auth login` / `huggingface-cli login`)
pub fn hf_token_with_source() -> Option<(String, HfTokenSource)> {
    if let Some(tok) = hf_entry()
        .ok()
        .and_then(|e| e.get_password().ok())
        .map(|t| t.trim().to_string())
        .filter(|t| is_valid_hf_token(t))
    {
        return Some((tok, HfTokenSource::Keychain));
    }
    if let Ok(tok) = std::env::var("HF_TOKEN") {
        let trimmed = tok.trim();
        if is_valid_hf_token(trimmed) {
            return Some((trimmed.to_string(), HfTokenSource::Env));
        }
    }
    if let Some(path) = hf_cli_token_path()
        && let Some(tok) = read_hf_token_file(&path)
    {
        return Some((tok, HfTokenSource::Cli));
    }
    None
}

pub fn hf_token() -> Option<String> {
    hf_token_with_source().map(|(tok, _)| tok)
}

pub fn hf_token_source() -> Option<HfTokenSource> {
    hf_token_with_source().map(|(_, src)| src)
}

pub fn set_hf_token(token: Option<&str>) -> anyhow::Result<()> {
    let entry = hf_entry()?;
    match token.map(str::trim).filter(|t| !t.is_empty()) {
        Some(token) => {
            anyhow::ensure!(
                is_valid_hf_token(token),
                "Hugging Face token contains invalid whitespace, control, or non-ASCII characters"
            );
            entry.set_password(token)?;
        }
        None => match entry.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => {}
            Err(e) => return Err(e.into()),
        },
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_and_trims_hf_cli_token_file() {
        let tmp = std::env::temp_dir().join(format!("superviser-hf-token-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let token_path = tmp.join("token");
        std::fs::write(&token_path, "  hf_test_token_123 \n").unwrap();
        assert_eq!(read_hf_token_file(&token_path).as_deref(), Some("hf_test_token_123"));
        std::fs::write(&token_path, "   \n").unwrap();
        assert_eq!(read_hf_token_file(&token_path), None);
        // Reject tokens with embedded newlines/control chars or oversized files.
        std::fs::write(&token_path, "hf_part1\nhf_part2\n").unwrap();
        assert_eq!(read_hf_token_file(&token_path), None);
        std::fs::write(&token_path, "hf_bad\x00token").unwrap();
        assert_eq!(read_hf_token_file(&token_path), None);
        std::fs::write(&token_path, "a".repeat(16 * 1024)).unwrap();
        assert_eq!(read_hf_token_file(&token_path), None);
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
