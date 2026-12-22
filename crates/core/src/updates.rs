//! Weekly background auto-updater for the local inference runtimes (`llama.cpp` and Apple Silicon MLX).
//!
//! Updated runtimes are installed into app-managed storage under [`Paths::data`] so sealed `.app`
//! bundles are never modified:
//! - `llama.cpp` builds live in versioned folders `<data>/llama.cpp/<tag>/` with an atomic
//!   `<data>/llama.cpp/current` pointer, so running `llama-server` instances are never disrupted
//!   and the next model load picks up the new build automatically.
//! - `mlx-lm` upgrades live in `<data>/mlx-venv/` and only run when no MLX server is actively
//!   loaded, falling back gracefully when offline.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, bail};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::basalt;
use crate::entropy_runtime;
use crate::mlx;
use crate::moeshift;
use crate::paths::{self, Paths};
use crate::runtime;
use crate::splash;

/// Automatic background update check cadence (7 days).
pub const WEEKLY_INTERVAL_SECS: u64 = 7 * 24 * 60 * 60;

const LLAMA_RELEASES_API: &str =
    "https://api.github.com/repos/ggml-org/llama.cpp/releases?per_page=25";
const PYPI_MLX_LM_API: &str = "https://pypi.org/pypi/mlx-lm/json";
const PYPI_MLX_API: &str = "https://pypi.org/pypi/mlx/json";

/// Persisted metadata for weekly runtime update checks (`<data>/runtime-updates.json`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RuntimeUpdateState {
    /// Most recent successful check timestamp (Unix seconds) across either runtime.
    pub last_checked_secs: u64,
    /// Last successful `llama.cpp` check timestamp (Unix seconds).
    pub llama_last_checked_secs: u64,
    /// Last successful MLX check timestamp (Unix seconds).
    pub mlx_last_checked_secs: u64,
    /// Last successful Splash check timestamp (Unix seconds).
    pub splash_last_checked_secs: u64,
    /// Last successful MoEShift check timestamp (Unix seconds).
    pub moeshift_last_checked_secs: u64,
    /// Last successful Basalt check timestamp (Unix seconds).
    pub basalt_last_checked_secs: u64,
    /// Last successful Entropy sidecar check timestamp (Unix seconds).
    pub entropy_last_checked_secs: u64,
    /// Most recent timestamp (Unix seconds) when a runtime was actually upgraded.
    pub last_updated_secs: Option<u64>,
    /// Last `llama.cpp` release tag installed by the auto-updater (e.g. `"b12870"`).
    pub last_llama_tag: Option<String>,
    /// Last `mlx-lm` version installed by the auto-updater (e.g. `"0.30.4"`).
    pub last_mlx_version: Option<String>,
    /// Last Splash version installed by the auto-updater (e.g. `"1.8.0"`).
    pub last_splash_version: Option<String>,
    /// Last MoEShift version installed by the auto-updater (e.g. `"v0.1.0-alpha.11"`).
    pub last_moeshift_version: Option<String>,
    /// Last Basalt version installed by the auto-updater (e.g. `"v0.9.0"`).
    pub last_basalt_version: Option<String>,
    /// Last out-of-band Entropy sidecar version installed by the auto-updater (e.g. `"0.11.0"`).
    pub last_entropy_version: Option<String>,
    /// Last non-fatal check error, cleared on a clean check.
    pub last_error: Option<String>,
}

impl RuntimeUpdateState {
    pub fn load(paths: &Paths) -> Self {
        let path = paths.runtime_updates_state();
        std::fs::read_to_string(path)
            .ok()
            .and_then(|raw| serde_json::from_str(&raw).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, paths: &Paths) -> anyhow::Result<()> {
        let json = serde_json::to_vec_pretty(self)?;
        paths::write_private(&paths.runtime_updates_state(), &json)
            .context("saving runtime-updates.json")
    }

    pub fn llama_due(&self, now_secs: u64) -> bool {
        self.llama_last_checked_secs == 0
            || now_secs.saturating_sub(self.llama_last_checked_secs) >= WEEKLY_INTERVAL_SECS
    }

    pub fn mlx_due(&self, now_secs: u64) -> bool {
        mlx::is_supported_platform()
            && (self.mlx_last_checked_secs == 0
                || now_secs.saturating_sub(self.mlx_last_checked_secs) >= WEEKLY_INTERVAL_SECS)
    }

    pub fn splash_due(&self, paths: &Paths, now_secs: u64) -> bool {
        splash::is_supported_platform()
            && splash::managed_splash(paths).is_some()
            && (self.splash_last_checked_secs == 0
                || now_secs.saturating_sub(self.splash_last_checked_secs) >= WEEKLY_INTERVAL_SECS)
    }

    pub fn moeshift_due(&self, paths: &Paths, now_secs: u64) -> bool {
        moeshift::is_supported_platform()
            && moeshift::managed_moeshift(paths).is_some()
            && (self.moeshift_last_checked_secs == 0
                || now_secs.saturating_sub(self.moeshift_last_checked_secs) >= WEEKLY_INTERVAL_SECS)
    }

    pub fn basalt_due(&self, paths: &Paths, now_secs: u64) -> bool {
        basalt::is_supported_platform()
            && basalt::managed_basalt(paths).is_some()
            && (self.basalt_last_checked_secs == 0
                || now_secs.saturating_sub(self.basalt_last_checked_secs) >= WEEKLY_INTERVAL_SECS)
    }

    pub fn entropy_due(&self, now_secs: u64) -> bool {
        entropy_runtime::is_supported_platform()
            && (self.entropy_last_checked_secs == 0
                || now_secs.saturating_sub(self.entropy_last_checked_secs) >= WEEKLY_INTERVAL_SECS)
    }

    pub fn any_due(&self, now_secs: u64) -> bool {
        self.llama_due(now_secs) || self.mlx_due(now_secs) || self.entropy_due(now_secs)
    }

    pub fn any_due_in(&self, paths: &Paths, now_secs: u64) -> bool {
        self.llama_due(now_secs)
            || self.mlx_due(now_secs)
            || self.splash_due(paths, now_secs)
            || self.moeshift_due(paths, now_secs)
            || self.basalt_due(paths, now_secs)
            || self.entropy_due(now_secs)
    }
}

/// Result of a background or manual runtime update pass.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct RuntimeUpdateOutcome {
    /// Whether any network check ran during this call.
    pub checked: bool,
    /// Newly installed `llama.cpp` build tag if upgraded (e.g. `"b12870"`).
    pub llama_updated: Option<String>,
    /// Newly installed `mlx-lm` version if upgraded (e.g. `"0.31.0"`).
    pub mlx_updated: Option<String>,
    /// Newly installed Splash version if upgraded (e.g. `"1.8.0"`). Only updated when already installed.
    pub splash_updated: Option<String>,
    /// Newly installed MoEShift version if upgraded (e.g. `"v0.1.0-alpha.11"`). Only updated when already installed.
    pub moeshift_updated: Option<String>,
    /// Newly installed Basalt version if upgraded (e.g. `"v0.9.0"`). Only updated when already installed.
    pub basalt_updated: Option<String>,
    /// Newly installed out-of-band Entropy sidecar version if upgraded (e.g. `"0.11.0"`).
    pub entropy_updated: Option<String>,
    /// True if a newer `mlx-lm` was found on PyPI, but upgrade was deferred because an MLX model is loaded.
    pub deferred_mlx_in_use: bool,
    /// Any non-fatal errors encountered while checking or upgrading.
    pub errors: Vec<String>,
}

impl RuntimeUpdateOutcome {
    pub fn updated_any(&self) -> bool {
        self.llama_updated.is_some()
            || self.mlx_updated.is_some()
            || self.splash_updated.is_some()
            || self.moeshift_updated.is_some()
            || self.basalt_updated.is_some()
            || self.entropy_updated.is_some()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct LlamaReleaseAsset {
    tag: String,
    build: u64,
    name: String,
    url: String,
    sha256: Option<String>,
}

#[derive(Debug, Deserialize)]
struct GitHubRelease {
    tag_name: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    assets: Vec<GitHubAsset>,
}

#[derive(Debug, Deserialize)]
struct GitHubAsset {
    name: String,
    browser_download_url: String,
    #[serde(default)]
    digest: Option<String>,
}

#[derive(Debug, Deserialize)]
struct PyPiPackage {
    info: PyPiInfo,
}

#[derive(Debug, Deserialize)]
struct PyPiInfo {
    version: String,
}

pub fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn target_llama_asset_suffix() -> Option<&'static str> {
    if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        Some("-bin-macos-arm64.tar.gz")
    } else if cfg!(all(target_os = "macos", target_arch = "x86_64")) {
        Some("-bin-macos-x64.tar.gz")
    } else {
        None
    }
}

const LLAMA_DOWNLOAD_PREFIX: &str = "https://github.com/ggml-org/llama.cpp/releases/download/";

fn is_safe_llama_tag(tag: &str) -> bool {
    let Some(rest) = tag.strip_prefix('b').or_else(|| tag.strip_prefix('B')) else {
        return false;
    };
    !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit())
}

fn is_safe_asset_name(name: &str) -> bool {
    !name.is_empty()
        && !name.contains('/')
        && !name.contains('\\')
        && !name.contains("..")
        && !name.contains('\0')
}

fn select_latest_llama_release(
    releases: &[GitHubRelease],
    asset_suffix: &str,
) -> Option<LlamaReleaseAsset> {
    releases
        .iter()
        .filter(|r| !r.draft && is_safe_llama_tag(&r.tag_name))
        .filter_map(|r| {
            let build = runtime::parse_llama_build(&r.tag_name)?;
            let asset = r.assets.iter().find(|a| {
                is_safe_asset_name(&a.name)
                    && a.name.starts_with("llama-")
                    && a.name.ends_with(asset_suffix)
                    && crate::app_update::is_trusted_url(
                        &a.browser_download_url,
                        LLAMA_DOWNLOAD_PREFIX,
                    )
            })?;
            let sha256 = asset
                .digest
                .as_deref()
                .and_then(|d| d.strip_prefix("sha256:"))
                .map(|h| h.trim().to_ascii_lowercase())
                .filter(|h| h.len() == 64 && h.chars().all(|c| c.is_ascii_hexdigit()))?;
            Some(LlamaReleaseAsset {
                tag: r.tag_name.clone(),
                build,
                name: asset.name.clone(),
                url: asset.browser_download_url.clone(),
                sha256: Some(sha256),
            })
        })
        .max_by_key(|a| a.build)
}

async fn probe_llama_binary_build(binary: &Path) -> Option<u64> {
    let fut = tokio::process::Command::new(binary)
        .arg("--version")
        .kill_on_drop(true)
        .output();
    let out = tokio::time::timeout(Duration::from_secs(8), fut)
        .await
        .ok()?
        .ok()?;
    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    runtime::parse_llama_build(&combined)
}

fn find_extracted_llama_server(root: &Path) -> Option<PathBuf> {
    const MAX_DEPTH: usize = 8;
    const MAX_ENTRIES: usize = 10_000;
    let mut stack = vec![(root.to_path_buf(), 0usize)];
    let mut visited = 0usize;
    while let Some((dir, depth)) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            visited += 1;
            if visited > MAX_ENTRIES {
                return None;
            }
            let Ok(ft) = entry.file_type() else { continue };
            let path = entry.path();
            if ft.is_dir() {
                if depth < MAX_DEPTH {
                    stack.push((path, depth + 1));
                }
            } else if ft.is_file()
                && path.file_name().and_then(|n| n.to_str()) == Some("llama-server")
            {
                return Some(path);
            }
        }
    }
    None
}

/// Keeps the active managed `llama.cpp` version plus at most one previous version so a currently
/// running `llama-server` process never loses its dylibs while older releases are cleaned up.
fn prune_old_llama_versions(managed_root: &Path, active_tag: &str) {
    let Ok(entries) = std::fs::read_dir(managed_root) else { return };
    let mut others: Vec<(u64, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else { continue };
        if name == active_tag || name.starts_with('.') {
            continue;
        }
        let build = runtime::parse_llama_build(name).unwrap_or(0);
        others.push((build, path));
    }
    // Sort newest first; keep 1 previous version, remove older ones.
    others.sort_by_key(|a| std::cmp::Reverse(a.0));
    for (_, old_dir) in others.into_iter().skip(1) {
        let _ = std::fs::remove_dir_all(old_dir);
    }
}

/// Atomically replaces `managed_root/<tag>` with `staging_dir` and updates `managed_root/current`
/// BEFORE removing any backup of the previous directory, restoring the backup if writing `current`
/// fails.
pub(crate) fn swap_versioned_dir_and_activate(
    managed_root: &Path,
    staging_dir: &Path,
    tag: &str,
    nonce: &str,
    context: &str,
) -> anyhow::Result<PathBuf> {
    let dest_dir = managed_root.join(tag);
    let backup_dir = managed_root.join(format!(".backup-{nonce}"));
    let had_existing = dest_dir.exists();
    if had_existing {
        std::fs::rename(&dest_dir, &backup_dir)
            .with_context(|| format!("backing up {}", dest_dir.display()))?;
    }
    if let Err(err) = std::fs::rename(staging_dir, &dest_dir) {
        if had_existing {
            let _ = std::fs::rename(&backup_dir, &dest_dir);
        }
        return Err(err).with_context(|| format!("moving staged build into {}", dest_dir.display()));
    }
    if let Err(err) = paths::write_private(
        &managed_root.join("current"),
        format!("{tag}\n").as_bytes(),
    ) {
        let _ = std::fs::remove_dir_all(&dest_dir);
        if had_existing {
            let _ = std::fs::rename(&backup_dir, &dest_dir);
        }
        return Err(err).context(context.to_string());
    }
    if had_existing {
        let _ = std::fs::remove_dir_all(&backup_dir);
    }
    Ok(dest_dir)
}

/// Checks GitHub for a newer `ggml-org/llama.cpp` macOS build and installs it into
/// `<data>/llama.cpp/<tag>/` (atomically flipping `<data>/llama.cpp/current`) when newer than
/// the currently active `llama-server`.
pub async fn update_llama_cpp(paths: &Paths) -> anyhow::Result<Option<String>> {
    if std::env::var_os(runtime::BINARY_ENV).is_some_and(|v| !v.is_empty()) {
        return Ok(None);
    }
    let Some(suffix) = target_llama_asset_suffix() else {
        return Ok(None);
    };

    let client = crate::app_update::build_trusted_updater_http_client(
        Duration::from_secs(300),
        false,
    )
    .context("building HTTP client for llama.cpp update")?;

    let releases: Vec<GitHubRelease> = client
        .get(LLAMA_RELEASES_API)
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
        .context("fetching llama.cpp releases from GitHub")?
        .error_for_status()
        .context("GitHub llama.cpp releases API returned an error")?
        .json()
        .await
        .context("parsing GitHub llama.cpp releases response")?;

    let Some(latest) = select_latest_llama_release(&releases, suffix) else {
        // Upstream llama.cpp stopped publishing macOS x64 release binaries in v1.2.0 (PR #34402);
        // treat an empty asset match on Intel Macs as up-to-date rather than a recurring error.
        if cfg!(all(target_os = "macos", target_arch = "x86_64")) {
            tracing::debug!("no newer macOS x64 llama.cpp release asset found on GitHub");
            return Ok(None);
        }
        bail!("no compatible macOS llama.cpp release asset found on GitHub");
    };

    let current_build = match runtime::resolve_llama_server(Some(paths)) {
        Some(info) => match info.version.as_deref().and_then(runtime::parse_llama_build) {
            Some(b) => Some(b),
            None => probe_llama_binary_build(&info.path).await,
        },
        None => None,
    };

    if let Some(local) = current_build
        && local >= latest.build
    {
        tracing::debug!(
            "llama.cpp is up to date (local b{local}, latest {})",
            latest.tag
        );
        return Ok(None);
    }

    tracing::info!(
        "updating llama.cpp from {} to {}",
        current_build.map_or_else(|| "none".into(), |b| format!("b{b}")),
        latest.tag
    );

    let staged_root = paths.managed_llama_dir();
    let _ = tokio::fs::create_dir_all(&paths.cache).await;
    let mut nonce = [0u8; 6];
    let _ = getrandom::fill(&mut nonce);
    let nonce_hex = hex::encode(nonce);
    struct StagingDirGuard(Option<PathBuf>);
    impl Drop for StagingDirGuard {
        fn drop(&mut self) {
            if let Some(dir) = self.0.take() {
                let _ = std::fs::remove_dir_all(&dir);
            }
        }
    }

    let tmp_root = paths.cache.join(format!("llama-update-{nonce_hex}"));
    tokio::fs::create_dir_all(&tmp_root).await?;
    let _tmp_guard = StagingDirGuard(Some(tmp_root.clone()));

    let install_result: anyhow::Result<String> = async {
        let archive_path = tmp_root.join(&latest.name);
        let resp = client
            .get(&latest.url)
            .send()
            .await
            .with_context(|| format!("downloading {}", latest.url))?
            .error_for_status()
            .with_context(|| format!("download failed for {}", latest.url))?;

        const MAX_LLAMA_ARCHIVE_BYTES: u64 = 512 * 1024 * 1024;
        if let Some(len) = resp.content_length()
            && len > MAX_LLAMA_ARCHIVE_BYTES
        {
            bail!("llama.cpp release archive is unexpectedly large ({len} bytes)");
        }
        let mut hasher = Sha256::new();
        let mut downloaded: u64 = 0;
        let mut file = tokio::fs::File::create(&archive_path)
            .await
            .context("creating llama.cpp download file")?;
        let mut stream = resp.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.context("reading llama.cpp archive chunk")?;
            downloaded = downloaded.saturating_add(chunk.len() as u64);
            if downloaded > MAX_LLAMA_ARCHIVE_BYTES {
                bail!("llama.cpp release archive exceeded 512 MiB safety cap");
            }
            hasher.update(&chunk);
            tokio::io::AsyncWriteExt::write_all(&mut file, &chunk)
                .await
                .context("writing llama.cpp archive")?;
        }
        tokio::io::AsyncWriteExt::flush(&mut file).await?;
        drop(file);

        let actual_sha = hex::encode(hasher.finalize());
        let expected_sha = latest
            .sha256
            .as_deref()
            .context("refusing to install llama.cpp archive without a SHA-256 digest")?;
        if actual_sha != expected_sha {
            bail!(
                "SHA-256 mismatch for {}: expected {expected_sha}, got {actual_sha}",
                latest.name
            );
        }

        let extract_dir = tmp_root.join("extracted");
        tokio::fs::create_dir_all(&extract_dir).await?;
        let tar = tokio::process::Command::new("/usr/bin/tar")
            .args(["-xzf"])
            .arg(&archive_path)
            .arg("-C")
            .arg(&extract_dir)
            .kill_on_drop(true)
            .output()
            .await
            .context("extracting llama.cpp archive")?;
        if !tar.status.success() {
            bail!(
                "tar failed extracting llama.cpp: {}",
                String::from_utf8_lossy(&tar.stderr).trim()
            );
        }

        // Stage directly inside `managed_root` so final activation is always a same-filesystem atomic rename.
        let staging_dir = staged_root.join(format!(".staging-{nonce_hex}"));
        let mut staging_guard = StagingDirGuard(Some(staging_dir.clone()));
        let extract_dir_for_copy = extract_dir.clone();
        let staging_dir_for_copy = staging_dir.clone();
        let tag_for_copy = latest.tag.clone();
        let staged_bin = tokio::task::spawn_blocking(move || -> anyhow::Result<PathBuf> {
            let canon_extract = std::fs::canonicalize(&extract_dir_for_copy)?;
            let extracted_bin = find_extracted_llama_server(&extract_dir_for_copy)
                .context("downloaded llama.cpp archive did not contain llama-server")?;
            let canon_bin = std::fs::canonicalize(&extracted_bin)?;
            anyhow::ensure!(
                canon_bin.starts_with(&canon_extract),
                "extracted llama-server points outside extraction directory"
            );
            let src_dir = extracted_bin
                .parent()
                .context("extracted llama-server has no parent directory")?;

            if let Some(parent) = staging_dir_for_copy.parent() {
                std::fs::create_dir_all(parent)?;
            }
            if staging_dir_for_copy.exists() {
                let _ = std::fs::remove_dir_all(&staging_dir_for_copy);
            }
            std::fs::create_dir_all(&staging_dir_for_copy)?;
            let staged_bin = staging_dir_for_copy.join("llama-server");
            std::fs::copy(&canon_bin, &staged_bin).context("copying llama-server")?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&staged_bin, std::fs::Permissions::from_mode(0o755))?;
            }

            // Copy all sibling shared libraries (resolving symlinks only if they stay inside extract_dir).
            for entry in std::fs::read_dir(src_dir)?.flatten() {
                let path = entry.path();
                let Some(name) = path.file_name().and_then(|n| n.to_str()) else { continue };
                if (name.ends_with(".dylib") || name == "LICENSE")
                    && path.is_file()
                    && let Ok(canon) = std::fs::canonicalize(&path)
                    && canon.starts_with(&canon_extract)
                {
                    std::fs::copy(&canon, staging_dir_for_copy.join(name))
                        .with_context(|| format!("copying {name}"))?;
                }
            }
            std::fs::write(staging_dir_for_copy.join("VERSION"), format!("{tag_for_copy}\n"))?;
            Ok(staged_bin)
        })
        .await
        .context("staging llama.cpp task panicked")??;

        // Smoke-test the extracted binary before activating it with a minimal environment so
        // pre-promotion verification never leaks host secrets or dynamic loader overrides.
        let mut check_cmd = tokio::process::Command::new(&staged_bin);
        check_cmd
            .arg("--version")
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .kill_on_drop(true);
        if let Ok(home) = std::env::var("HOME") {
            check_cmd.env("HOME", home);
        }
        if let Ok(tmpdir) = std::env::var("TMPDIR") {
            check_cmd.env("TMPDIR", tmpdir);
        }
        let check = check_cmd.output();
        let verify_res = tokio::time::timeout(Duration::from_secs(10), check).await;
        let out = match verify_res {
            Ok(Ok(out)) => out,
            Ok(Err(e)) => {
                return Err(e).context("failed executing downloaded llama-server --version");
            }
            Err(_) => {
                bail!("timed out verifying downloaded llama-server --version");
            }
        };
        if !out.status.success() {
            bail!(
                "downloaded llama-server --version failed ({}): {}",
                out.status,
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }

        let managed_root = staged_root.clone();
        let tag_for_swap = latest.tag.clone();
        let staging_dir_for_swap = staging_dir.clone();
        tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
            swap_versioned_dir_and_activate(
                &managed_root,
                &staging_dir_for_swap,
                &tag_for_swap,
                &nonce_hex,
                "activating updated llama.cpp release",
            )?;
            prune_old_llama_versions(&managed_root, &tag_for_swap);
            Ok(())
        })
        .await
        .context("activating llama.cpp task panicked")??;
        staging_guard.0 = None;

        tracing::info!("activated auto-updated llama.cpp {}", latest.tag);
        Ok(latest.tag.clone())
    }
    .await;

    let _ = std::fs::remove_dir_all(&tmp_root);
    install_result.map(Some)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MlxUpdateStatus {
    Skipped,
    UpToDate,
    DeferredInUse(String),
    Updated(String),
}

/// Checks PyPI for a newer `mlx-lm` release and upgrades `paths.mlx_venv()` when a newer version
/// is published and no MLX server is currently loaded.
pub async fn update_mlx_runtime(
    paths: &Paths,
    mlx_in_use: bool,
) -> anyhow::Result<MlxUpdateStatus> {
    update_mlx_runtime_with(paths, || mlx_in_use).await
}

/// Like [`update_mlx_runtime`], evaluating `is_mlx_in_use` freshly right before mutating
/// `paths.mlx_venv()` so an MLX model loaded during the network check is never disrupted.
pub async fn update_mlx_runtime_with(
    paths: &Paths,
    is_mlx_in_use: impl Fn() -> bool,
) -> anyhow::Result<MlxUpdateStatus> {
    if !mlx::is_supported_platform() {
        return Ok(MlxUpdateStatus::Skipped);
    }
    if std::env::var_os(mlx::BINARY_ENV).is_some_and(|v| !v.is_empty()) {
        return Ok(MlxUpdateStatus::Skipped);
    }

    let Some(active) = mlx::find_mlx_runtime(paths) else {
        // MLX isn't bundled or installed yet; leave initial install to first MLX model load.
        return Ok(MlxUpdateStatus::Skipped);
    };
    if active.kind != mlx::MlxBackendKind::MlxLm {
        // Respect custom sidecars or user-installed vllm-mlx.
        return Ok(MlxUpdateStatus::Skipped);
    }
    if active.source == "system PATH" {
        // Don't override a user-managed system PATH installation unless bundled/managed exists.
        return Ok(MlxUpdateStatus::Skipped);
    }

    let client = crate::app_update::build_trusted_updater_http_client(
        Duration::from_secs(30),
        true,
    )
    .context("building HTTP client for PyPI MLX check")?;

    let (lm_res, core_res) = tokio::join!(
        fetch_pypi_version(&client, PYPI_MLX_LM_API, "mlx-lm"),
        fetch_pypi_version(&client, PYPI_MLX_API, "mlx"),
    );
    let latest_version = lm_res?;
    let latest_mlx_core = match core_res {
        Ok(ver) if !ver.is_empty() => Some(ver),
        Ok(_) => None,
        Err(err) => {
            tracing::debug!("PyPI core mlx metadata check skipped: {err:#}");
            None
        }
    };
    if latest_version.is_empty() && latest_mlx_core.is_none() {
        return Ok(MlxUpdateStatus::UpToDate);
    }

    // Until PyPI publishes an `mlx-lm` release with `qwen4_exp` (`>= QWEN4_MIN_PYPI_VERSION`),
    // treat our pinned upstream commit (`QWEN4_DEV_VERSION_FLOOR`) as the target when `git` is
    // available so existing users on `0.32.2` upgrade cleanly, and once PyPI publishes `0.32.3+`,
    // `latest_version` supersedes the dev build automatically.
    let target_lm_version = if !latest_version.is_empty()
        && mlx::is_newer_version(mlx::QWEN4_MIN_PYPI_VERSION, &latest_version)
        && crate::paths::find_program("git").is_some()
    {
        mlx::QWEN4_DEV_VERSION_FLOOR.to_string()
    } else {
        latest_version
    };

    let (lm_needs_update, core_needs_update) = mlx_update_needed(
        active.version.as_deref(),
        (!target_lm_version.is_empty()).then_some(target_lm_version.as_str()),
        active.mlx_version.as_deref(),
        latest_mlx_core.as_deref(),
    );

    if !lm_needs_update && !core_needs_update {
        tracing::debug!(
            "MLX runtime is up to date (mlx-lm local {:?} / target {:?}, mlx local {:?} / latest {:?})",
            active.version,
            target_lm_version,
            active.mlx_version,
            latest_mlx_core,
        );
        return Ok(MlxUpdateStatus::UpToDate);
    }

    let target_label = format_mlx_update_label(
        (!target_lm_version.is_empty()).then_some(target_lm_version.as_str()),
        latest_mlx_core.as_deref(),
        core_needs_update,
    );

    if is_mlx_in_use() {
        tracing::info!(
            "newer MLX runtime ({target_label}) available; deferring upgrade while an MLX model is loaded"
        );
        return Ok(MlxUpdateStatus::DeferredInUse(target_label));
    }

    tracing::info!(
        "upgrading Apple Silicon MLX runtime (mlx-lm {} -> {}, mlx {} -> {})",
        active.version.as_deref().unwrap_or("unknown"),
        if target_lm_version.is_empty() { "unchanged" } else { target_lm_version.as_str() },
        active.mlx_version.as_deref().unwrap_or("unknown"),
        latest_mlx_core.as_deref().unwrap_or("unknown"),
    );
    let Some(upgraded) = mlx::upgrade_managed_runtime_if_unused(paths, &is_mlx_in_use).await? else {
        tracing::info!(
            "deferring MLX runtime ({target_label}) activation because an MLX model became active during upgrade"
        );
        return Ok(MlxUpdateStatus::DeferredInUse(target_label));
    };
    // Verify the upgraded runtime actually improved over `active` and did not downgrade `mlx-lm`
    // (for example, if a git install fell back to an older PyPI release).
    let lm_downgraded = match (active.version.as_deref(), upgraded.version.as_deref()) {
        (Some(old), Some(new)) => mlx::is_newer_version(old, new),
        _ => false,
    };
    let lm_improved = match (upgraded.version.as_deref(), active.version.as_deref()) {
        (Some(new), Some(old)) => mlx::is_newer_version(new, old),
        (Some(_), None) => true,
        _ => false,
    };
    let core_improved = match (upgraded.mlx_version.as_deref(), active.mlx_version.as_deref()) {
        (Some(new), Some(old)) => mlx::is_newer_version(new, old),
        _ => false,
    };
    if lm_downgraded || (!lm_improved && !core_improved) {
        tracing::info!(
            "MLX upgrade did not supersede active runtime (active mlx-lm {:?} / mlx {:?}, upgraded mlx-lm {:?} / mlx {:?}); keeping current runtime",
            active.version,
            active.mlx_version,
            upgraded.version,
            upgraded.mlx_version,
        );
        return Ok(MlxUpdateStatus::UpToDate);
    }
    let installed = format_mlx_update_label(
        upgraded.version.as_deref().or((!target_lm_version.is_empty()).then_some(target_lm_version.as_str())),
        upgraded.mlx_version.as_deref().or(latest_mlx_core.as_deref()),
        core_needs_update,
    );
    tracing::info!("activated auto-updated MLX runtime ({installed})");
    Ok(MlxUpdateStatus::Updated(installed))
}

async fn fetch_pypi_version(
    client: &reqwest::Client,
    url: &str,
    pkg_name: &str,
) -> anyhow::Result<String> {
    let pkg: PyPiPackage = client
        .get(url)
        .send()
        .await
        .with_context(|| format!("fetching {pkg_name} metadata from PyPI"))?
        .error_for_status()
        .with_context(|| format!("PyPI {pkg_name} metadata returned an error"))?
        .json()
        .await
        .with_context(|| format!("parsing PyPI {pkg_name} metadata"))?;
    Ok(pkg.info.version.trim().to_string())
}

fn mlx_update_needed(
    local_lm: Option<&str>,
    target_lm: Option<&str>,
    local_mlx: Option<&str>,
    latest_mlx: Option<&str>,
) -> (bool, bool) {
    let lm_needs = match (target_lm, local_lm) {
        (Some(target), Some(local)) if !target.is_empty() => mlx::is_newer_version(target, local),
        (Some(target), None) if !target.is_empty() => true,
        _ => false,
    };
    // Do not trigger a core-`mlx`-only upgrade if installing `target_lm` would downgrade
    // `mlx-lm` (e.g. active dev build `0.32.3.dev0` when `git` is unavailable and PyPI is `0.32.2`).
    let lm_would_downgrade = match (target_lm, local_lm) {
        (Some(target), Some(local)) if !target.is_empty() => mlx::is_newer_version(local, target),
        _ => false,
    };
    let core_needs = if lm_would_downgrade {
        false
    } else {
        match (latest_mlx, local_mlx) {
            (Some(latest), Some(local)) if !latest.is_empty() => mlx::is_newer_version(latest, local),
            _ => false,
        }
    };
    (lm_needs, core_needs)
}

fn format_mlx_update_label(
    lm_version: Option<&str>,
    mlx_version: Option<&str>,
    include_core_mlx: bool,
) -> String {
    match (lm_version, mlx_version, include_core_mlx) {
        (Some(lm), Some(core), true) => format!("{lm} / mlx {core}"),
        (Some(lm), _, _) => lm.to_string(),
        (None, Some(core), _) => format!("mlx {core}"),
        (None, None, _) => "latest".into(),
    }
}

fn update_lock() -> &'static tokio::sync::Mutex<()> {
    static UPDATE_LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();
    UPDATE_LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

/// Runs a serialized check-and-update pass for both `llama.cpp` and Apple Silicon MLX.
///
/// When `force` is `false`, each runtime is only checked if at least [`WEEKLY_INTERVAL_SECS`]
/// (7 days) have elapsed since its last successful check.
pub async fn check_and_update_runtimes(
    paths: &Paths,
    force: bool,
    mlx_in_use: bool,
) -> RuntimeUpdateOutcome {
    check_and_update_runtimes_with(paths, force, || mlx_in_use).await
}

/// Like [`check_and_update_runtimes`], re-checking `is_mlx_in_use` immediately before mutating
/// the managed MLX virtual environment (avoiding a TOCTOU race across the `llama.cpp` download
/// and PyPI metadata fetch).
pub async fn check_and_update_runtimes_with(
    paths: &Paths,
    force: bool,
    is_mlx_in_use: impl Fn() -> bool,
) -> RuntimeUpdateOutcome {
    let _guard = update_lock().lock().await;

    let now = now_unix_secs();
    let mut state = RuntimeUpdateState::load(paths);
    let check_llama = target_llama_asset_suffix().is_some() && (force || state.llama_due(now));
    let check_mlx = mlx::is_supported_platform() && (force || state.mlx_due(now));
    let check_splash = splash::is_supported_platform()
        && splash::managed_splash(paths).is_some()
        && (force || state.splash_due(paths, now));
    let check_moeshift = moeshift::is_supported_platform()
        && moeshift::managed_moeshift(paths).is_some()
        && (force || state.moeshift_due(paths, now));
    let check_basalt = basalt::is_supported_platform()
        && basalt::managed_basalt(paths).is_some()
        && (force || state.basalt_due(paths, now));
    let check_entropy = entropy_runtime::is_supported_platform() && (force || state.entropy_due(now));

    let mut outcome = RuntimeUpdateOutcome::default();
    if !check_llama && !check_mlx && !check_splash && !check_moeshift && !check_basalt && !check_entropy {
        return outcome;
    }
    outcome.checked = true;

    let mut any_error: Option<String> = None;

    if check_llama {
        match update_llama_cpp(paths).await {
            Ok(updated) => {
                state.llama_last_checked_secs = now;
                state.last_checked_secs = now;
                if let Some(tag) = updated {
                    state.last_llama_tag = Some(tag.clone());
                    state.last_updated_secs = Some(now);
                    outcome.llama_updated = Some(tag);
                }
            }
            Err(err) => {
                let msg = format!("llama.cpp update check failed: {err:#}");
                tracing::warn!("{msg}");
                any_error = Some(msg.clone());
                outcome.errors.push(msg);
            }
        }
    }

    if check_mlx {
        match update_mlx_runtime_with(paths, &is_mlx_in_use).await {
            Ok(MlxUpdateStatus::Updated(ver)) => {
                state.mlx_last_checked_secs = now;
                state.last_checked_secs = now;
                state.last_mlx_version = Some(ver.clone());
                state.last_updated_secs = Some(now);
                outcome.mlx_updated = Some(ver);
            }
            Ok(MlxUpdateStatus::UpToDate | MlxUpdateStatus::Skipped) => {
                state.mlx_last_checked_secs = now;
                state.last_checked_secs = now;
            }
            Ok(MlxUpdateStatus::DeferredInUse(_)) => {
                // Leave mlx_last_checked_secs untouched so we upgrade once the MLX model unloads.
                outcome.deferred_mlx_in_use = true;
            }
            Err(err) => {
                let msg = format!("MLX update check failed: {err:#}");
                tracing::warn!("{msg}");
                any_error = Some(msg.clone());
                outcome.errors.push(msg);
            }
        }
    }

    if check_splash {
        match splash::update_splash_if_installed(paths).await {
            Ok(updated) => {
                state.splash_last_checked_secs = now;
                state.last_checked_secs = now;
                if let Some(ver) = updated {
                    state.last_splash_version = Some(ver.clone());
                    state.last_updated_secs = Some(now);
                    outcome.splash_updated = Some(ver);
                }
            }
            Err(err) => {
                let msg = format!("Splash update check failed: {err:#}");
                tracing::warn!("{msg}");
                any_error = Some(msg.clone());
                outcome.errors.push(msg);
            }
        }
    }

    if check_moeshift {
        match moeshift::update_moeshift_if_installed(paths).await {
            Ok(updated) => {
                state.moeshift_last_checked_secs = now;
                state.last_checked_secs = now;
                if let Some(ver) = updated {
                    state.last_moeshift_version = Some(ver.clone());
                    state.last_updated_secs = Some(now);
                    outcome.moeshift_updated = Some(ver);
                }
            }
            Err(err) => {
                let msg = format!("MoEShift update check failed: {err:#}");
                tracing::warn!("{msg}");
                any_error = Some(msg.clone());
                outcome.errors.push(msg);
            }
        }
    }

    if check_basalt {
        match basalt::update_basalt_if_installed(paths).await {
            Ok(updated) => {
                state.basalt_last_checked_secs = now;
                state.last_checked_secs = now;
                if let Some(ver) = updated {
                    state.last_basalt_version = Some(ver.clone());
                    state.last_updated_secs = Some(now);
                    outcome.basalt_updated = Some(ver);
                }
            }
            Err(err) => {
                let msg = format!("Basalt update check failed: {err:#}");
                tracing::warn!("{msg}");
                any_error = Some(msg.clone());
                outcome.errors.push(msg);
            }
        }
    }

    if check_entropy {
        match entropy_runtime::update_entropy_sidecar(paths).await {
            Ok(updated) => {
                state.entropy_last_checked_secs = now;
                state.last_checked_secs = now;
                if let Some(ver) = updated {
                    state.last_entropy_version = Some(ver.clone());
                    state.last_updated_secs = Some(now);
                    outcome.entropy_updated = Some(ver);
                }
            }
            Err(err) => {
                let msg = format!("Entropy update check failed: {err:#}");
                tracing::warn!("{msg}");
                any_error = Some(msg.clone());
                outcome.errors.push(msg);
            }
        }
    }

    state.last_error = any_error;
    if let Err(err) = state.save(paths) {
        tracing::warn!("could not save runtime update state: {err:#}");
    }

    outcome
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn weekly_interval_gating_tracks_each_runtime() {
        let mut state = RuntimeUpdateState::default();
        let t0 = 1_700_000_000u64;
        assert!(state.llama_due(t0));
        state.llama_last_checked_secs = t0;
        assert!(!state.llama_due(t0 + WEEKLY_INTERVAL_SECS - 1));
        assert!(state.llama_due(t0 + WEEKLY_INTERVAL_SECS));

        let root = std::env::temp_dir().join(format!("superviser-upd-state-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let paths = Paths::at(&root);
        state.last_checked_secs = t0;
        state.last_llama_tag = Some("b12870".into());
        state.last_mlx_version = Some("0.30.4".into());
        state.save(&paths).unwrap();
        let loaded = RuntimeUpdateState::load(&paths);
        assert_eq!(loaded, state);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn selects_highest_build_non_draft_macos_llama_release() {
        let json = r#"[
          {
            "tag_name": "v1.1.0",
            "draft": false,
            "assets": [
              {"name": "nightly-tag.txt", "browser_download_url": "https://example.invalid/nightly-tag.txt"}
            ]
          },
          {
            "tag_name": "b12900",
            "draft": true,
            "assets": [
              {"name": "llama-b12900-bin-macos-arm64.tar.gz", "browser_download_url": "https://example.invalid/draft.tar.gz"}
            ]
          },
          {
            "tag_name": "b12868",
            "draft": false,
            "assets": [
              {"name": "llama-b12868-bin-macos-arm64.tar.gz", "browser_download_url": "https://github.com/ggml-org/llama.cpp/releases/download/b12868/llama-b12868-bin-macos-arm64.tar.gz", "digest": "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}
            ]
          },
          {
            "tag_name": "b12870",
            "draft": false,
            "assets": [
              {"name": "llama-b12870-bin-macos-arm64.tar.gz", "browser_download_url": "https://github.com/ggml-org/llama.cpp/releases/download/b12870/llama-b12870-bin-macos-arm64.tar.gz", "digest": "sha256:1851d7467a18c632bf720b7c99b2d32f181c51be6210e33e03ed6db8e8063660"},
              {"name": "llama-b12870-bin-macos-x64.tar.gz", "browser_download_url": "https://github.com/ggml-org/llama.cpp/releases/download/b12870/llama-b12870-bin-macos-x64.tar.gz"}
            ]
          },
          {
            "tag_name": "b99999/../../keys",
            "draft": false,
            "assets": [
              {"name": "llama-b99999-bin-macos-arm64.tar.gz", "browser_download_url": "https://github.com/ggml-org/llama.cpp/releases/download/b99999/llama-b99999-bin-macos-arm64.tar.gz", "digest": "sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"}
            ]
          },
          {
            "tag_name": "b99998",
            "draft": false,
            "assets": [
              {"name": "llama-b99998-bin-macos-arm64.tar.gz", "browser_download_url": "https://evil.invalid/b99998.tar.gz", "digest": "sha256:cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc"}
            ]
          },
          {
            "tag_name": "b99997",
            "draft": false,
            "assets": [
              {"name": "llama-b99997-bin-macos-arm64.tar.gz", "browser_download_url": "https://github.com/ggml-org/llama.cpp/releases/download/b99997/llama-b99997-bin-macos-arm64.tar.gz"}
            ]
          }
        ]"#;
        let releases: Vec<GitHubRelease> = serde_json::from_str(json).unwrap();
        let picked = select_latest_llama_release(&releases, "-bin-macos-arm64.tar.gz").unwrap();
        assert_eq!(picked.tag, "b12870");
        assert_eq!(picked.build, 12870);
        assert_eq!(
            picked.sha256.as_deref(),
            Some("1851d7467a18c632bf720b7c99b2d32f181c51be6210e33e03ed6db8e8063660")
        );
    }

    #[test]
    fn prunes_old_llama_versions_keeping_active_and_one_previous() {
        let root = std::env::temp_dir().join(format!("superviser-llama-prune-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for tag in ["b12500", "b12631", "b12868", "b12870"] {
            std::fs::create_dir_all(root.join(tag)).unwrap();
        }
        prune_old_llama_versions(&root, "b12870");
        assert!(root.join("b12870").is_dir());
        assert!(root.join("b12868").is_dir());
        assert!(!root.join("b12631").exists());
        assert!(!root.join("b12500").exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn swap_versioned_dir_restores_backup_when_current_write_fails() {
        let root = std::env::temp_dir().join(format!(
            "superviser-swap-rollback-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let dest = root.join("v1");
        let staging = root.join(".staging-1");
        std::fs::create_dir_all(&dest).unwrap();
        std::fs::create_dir_all(&staging).unwrap();
        std::fs::write(dest.join("marker"), "old").unwrap();
        std::fs::write(staging.join("marker"), "new").unwrap();
        // Force `write_private(root/current)` to fail by placing a non-empty directory there.
        std::fs::create_dir_all(root.join("current/blocker")).unwrap();

        let err = swap_versioned_dir_and_activate(&root, &staging, "v1", "abc", "activating test")
            .expect_err("writing current over a directory must fail");
        assert!(err.to_string().contains("activating test"), "{err:#}");
        assert_eq!(
            std::fs::read_to_string(dest.join("marker")).unwrap(),
            "old",
            "existing install_dir must be restored from backup on failure"
        );
        assert!(!root.join(".backup-abc").exists());

        // Once `current` is writable, activation succeeds and removes the backup.
        std::fs::remove_dir_all(root.join("current")).unwrap();
        std::fs::create_dir_all(&staging).unwrap();
        std::fs::write(staging.join("marker"), "new").unwrap();
        let activated =
            swap_versioned_dir_and_activate(&root, &staging, "v1", "def", "activating test")
                .unwrap();
        assert_eq!(activated, dest);
        assert_eq!(std::fs::read_to_string(dest.join("marker")).unwrap(), "new");
        assert_eq!(std::fs::read_to_string(root.join("current")).unwrap(), "v1\n");
        assert!(!root.join(".backup-def").exists());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn mlx_update_check_detects_both_mlx_lm_and_core_mlx_releases() {
        // Both up to date.
        assert_eq!(
            mlx_update_needed(Some("0.32.3.dev0"), Some("0.32.3.dev0"), Some("0.33.0"), Some("0.33.0")),
            (false, false)
        );
        // Core mlx bumped (0.32.5 -> 0.33.0) while mlx-lm stays on same version.
        assert_eq!(
            mlx_update_needed(Some("0.32.3.dev0"), Some("0.32.3.dev0"), Some("0.32.5"), Some("0.33.0")),
            (false, true)
        );
        assert_eq!(
            format_mlx_update_label(Some("0.32.3.dev0"), Some("0.33.0"), true),
            "0.32.3.dev0 / mlx 0.33.0"
        );
        // Only mlx-lm bumped.
        assert_eq!(
            mlx_update_needed(Some("0.32.2"), Some("0.32.3"), Some("0.33.0"), Some("0.33.0")),
            (true, false)
        );
        assert_eq!(
            format_mlx_update_label(Some("0.32.3"), Some("0.33.0"), false),
            "0.32.3"
        );
        // Unknown local core mlx does not spuriously loop upgrades when mlx-lm is current.
        assert_eq!(
            mlx_update_needed(Some("0.32.3"), Some("0.32.3"), None, Some("0.33.0")),
            (false, false)
        );
        // Do not trigger a core-mlx upgrade if installing target_lm would downgrade mlx-lm
        // (e.g. dev build 0.32.3.dev0 when git is missing and PyPI is 0.32.2).
        assert_eq!(
            mlx_update_needed(Some("0.32.3.dev0"), Some("0.32.2"), Some("0.32.5"), Some("0.33.0")),
            (false, false)
        );
    }
}
