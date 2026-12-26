//! Shared internal helpers for managed sidecars, runtime downloads, and safe path/shell utilities.

use std::cmp::Ordering;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};

use anyhow::{Context, bail};
use sha2::{Digest, Sha256};

/// Validates a single release asset filename before joining it onto a staging directory.
/// Rejects empty names, dot segments (`.`, `..`), embedded path separators, `..`, and NUL bytes.
pub(crate) fn is_safe_asset_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name.contains('/')
        && !name.contains('\\')
        && !name.contains("..")
        && !name.contains('\0')
}

/// Reads and trims `<dir>/VERSION`, returning `None` if missing, unreadable, or blank.
pub(crate) fn read_version_file(dir: &Path) -> Option<String> {
    std::fs::read_to_string(dir.join("VERSION"))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// POSIX single-quote escaping for shell commands.
pub(crate) fn shell_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}

/// RAII cleanup guard that deletes a temporary staging directory on drop unless [`Self::disarm`]
/// is called after an atomic swap succeeds.
pub(crate) struct StagingDirGuard(Option<PathBuf>);

impl StagingDirGuard {
    pub(crate) fn new(dir: PathBuf) -> Self {
        Self(Some(dir))
    }

    pub(crate) fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for StagingDirGuard {
    fn drop(&mut self) {
        if let Some(dir) = self.0.take() {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

/// Keeps `active_tag` plus up to `keep_previous` newest previous version directories under
/// `managed_root`, deleting older non-dot directories so running sidecars never lose their dylibs.
pub(crate) fn prune_old_version_dirs(
    managed_root: &Path,
    active_tag: &str,
    keep_previous: usize,
    mut cmp_newest_first: impl FnMut(&str, &str) -> Ordering,
) {
    let Ok(entries) = std::fs::read_dir(managed_root) else {
        return;
    };
    let mut others: Vec<(String, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if name == active_tag || name == "current" || name.starts_with('.') {
            continue;
        }
        others.push((name.to_string(), path));
    }
    others.sort_by(|a, b| cmp_newest_first(&a.0, &b.0));
    for (_, old_dir) in others.into_iter().skip(keep_previous) {
        let _ = std::fs::remove_dir_all(old_dir);
    }
}

/// Computes lowercase hex SHA-256 of `path` on a blocking thread pool thread (avoiding per-chunk
/// async overhead and CPU starvation on Tokio worker threads), aborting early if `cancel` flips.
pub(crate) async fn sha256_file_cancellable(
    path: &Path,
    cancel: &Arc<AtomicBool>,
) -> anyhow::Result<String> {
    let path = path.to_path_buf();
    let cancel = Arc::clone(cancel);
    tokio::task::spawn_blocking(move || {
        use std::io::Read;
        let mut file = std::fs::File::open(&path)
            .with_context(|| format!("opening {} for SHA-256 check", path.display()))?;
        let mut hasher = Sha256::new();
        let mut buf = vec![0u8; 1 << 20];
        loop {
            if cancel.load(AtomicOrdering::Relaxed) {
                bail!("download cancelled");
            }
            let n = file.read(&mut buf)?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
        }
        Ok(hex::encode(hasher.finalize()))
    })
    .await
    .context("SHA-256 worker panicked")?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn safe_asset_name_rejects_traversal_and_dot_segments() {
        assert!(!is_safe_asset_name(""));
        assert!(!is_safe_asset_name("."));
        assert!(!is_safe_asset_name(".."));
        assert!(!is_safe_asset_name("a/b.tar.gz"));
        assert!(!is_safe_asset_name("a\\b.tar.gz"));
        assert!(!is_safe_asset_name("foo..bar.tar.gz"));
        assert!(!is_safe_asset_name("foo\0bar"));
        assert!(is_safe_asset_name("llama-b13721-bin-macos-arm64.tar.gz"));
    }
}
