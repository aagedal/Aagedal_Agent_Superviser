//! Out-of-band updatable Entropy harness sidecar (`aagedal/entropy`) alongside the embedded
//! `entropy` crate.
//!
//! Agent Superviser always embeds a known-good version of the `entropy` Rust crate
//! ([`EMBEDDED_VERSION`]) so built-in Chat and Desk mode work offline with zero downloads.
//! When a strictly newer `aagedal/entropy` release is published on GitHub, the background or
//! manual runtime updater can download, SHA-256-verify, and install the standalone `entropy`
//! binary into `<data>/entropy/<tag>/entropy` (flipping `<data>/entropy/current` atomically),
//! letting users run the newer Entropy harness via ACP without waiting for a full app update.
//!
//! Once a future Agent Superviser release embeds an Entropy version `>=` the managed sidecar,
//! [`resolve_entropy_sidecar`] automatically switches back to the embedded harness.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use anyhow::{Context, bail};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::paths::{self, Paths};

/// Version of the `entropy` crate compiled directly into Agent Superviser.
///
/// Kept in sync with `[workspace.dependencies].entropy` in root `Cargo.toml`.
pub const EMBEDDED_VERSION: &str = "0.15.1";

/// Optional environment override pointing directly at an `entropy` binary (for local dev/testing).
pub const BINARY_ENV: &str = "SUPERVISER_ENTROPY_BIN";

const RELEASES_API: &str = "https://api.github.com/repos/aagedal/entropy/releases?per_page=10";
const DOWNLOAD_PREFIX: &str = "https://github.com/aagedal/entropy/releases/download/";
const MAX_ENTROPY_ARCHIVE_BYTES: u64 = 256 * 1024 * 1024;

static ENTROPY_REMOVE_GEN: AtomicU64 = AtomicU64::new(0);

fn entropy_update_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

fn entropy_activation_lock() -> &'static std::sync::Mutex<()> {
    static LOCK: OnceLock<std::sync::Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| std::sync::Mutex::new(()))
}

/// Resolved out-of-band `entropy` sidecar executable along with its version and source.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct EntropySidecarInfo {
    pub path: PathBuf,
    pub version: String,
    pub source: String,
}

/// Effective Entropy harness status reported to Settings & Status views.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum EntropyRuntimeStatus {
    /// Using the `entropy` crate compiled directly into the app.
    Embedded { version: String },
    /// A newer out-of-band `entropy` release (or explicit `SUPERVISER_ENTROPY_BIN`) is installed
    /// alongside the embedded baseline.
    UpdatedSidecar {
        version: String,
        embedded_version: String,
        path: PathBuf,
        source: String,
    },
}

impl EntropyRuntimeStatus {
    pub fn active_version(&self) -> &str {
        match self {
            Self::Embedded { version } => version,
            Self::UpdatedSidecar { version, .. } => version,
        }
    }

    pub fn is_managed_sidecar(&self) -> bool {
        matches!(
            self,
            Self::UpdatedSidecar { source, .. } if source == "managed"
        )
    }
}

/// Parses a stable `MAJOR.MINOR.PATCH` semver tuple from strings like `"v0.10.0"`, `"0.10.0"`,
/// or `"entropy 0.10.0"`. Rejects prerelease suffixes (`-alpha`, `-beta`, `-rc`) so stable
/// auto-updates never jump onto prereleases.
pub fn parse_stable_semver(raw: &str) -> Option<(u64, u64, u64)> {
    for token in raw.split_whitespace() {
        let candidate = token.trim().trim_start_matches(['v', 'V']);
        if candidate.is_empty() || candidate.contains('-') || candidate.contains('+') {
            continue;
        }
        let mut parts = candidate.split('.');
        let major = parts.next()?.parse::<u64>().ok();
        let minor = parts.next().and_then(|s| s.parse::<u64>().ok());
        let patch = parts.next().and_then(|s| s.parse::<u64>().ok());
        if let (Some(maj), Some(min), Some(pat)) = (major, minor, patch)
            && parts.next().is_none()
        {
            return Some((maj, min, pat));
        }
    }
    None
}

/// Returns `true` when `candidate` is a strictly newer stable semver than `baseline`.
pub fn is_newer_stable_version(candidate: &str, baseline: &str) -> bool {
    match (parse_stable_semver(candidate), parse_stable_semver(baseline)) {
        (Some(c), Some(b)) => c > b,
        _ => false,
    }
}

fn parse_exact_semver(raw: &str) -> Option<(u64, u64, u64)> {
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit() || b == b'.') {
        return None;
    }
    let mut parts = raw.split('.');
    let maj = parts.next()?.parse::<u64>().ok()?;
    let min = parts.next()?.parse::<u64>().ok()?;
    let pat = parts.next()?.parse::<u64>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((maj, min, pat))
}

fn is_safe_entropy_tag(tag: &str) -> bool {
    let Some(rest) = tag.strip_prefix('v') else {
        return false;
    };
    let Some((maj, min, pat)) = parse_exact_semver(rest) else {
        return false;
    };
    tag == format!("v{maj}.{min}.{pat}")
}

fn is_safe_asset_name(name: &str) -> bool {
    !name.is_empty()
        && !name.contains('/')
        && !name.contains('\\')
        && !name.contains("..")
        && !name.contains('\0')
}

fn binary_filename() -> &'static str {
    if cfg!(target_os = "windows") {
        "entropy.exe"
    } else {
        "entropy"
    }
}

fn target_entropy_asset_suffix() -> Option<&'static str> {
    if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        Some("-aarch64-apple-darwin.tar.gz")
    } else if cfg!(all(target_os = "macos", target_arch = "x86_64")) {
        Some("-x86_64-apple-darwin.tar.gz")
    } else if cfg!(all(target_os = "linux", target_arch = "aarch64")) {
        Some("-aarch64-unknown-linux-gnu.tar.gz")
    } else if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        Some("-x86_64-unknown-linux-gnu.tar.gz")
    } else {
        None
    }
}

/// Returns `true` when this platform has prebuilt `aagedal/entropy` tar.gz release binaries.
pub fn is_supported_platform() -> bool {
    target_entropy_asset_suffix().is_some()
}

fn read_version_file(dir: &Path) -> Option<String> {
    std::fs::read_to_string(dir.join("VERSION"))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Locates the app-managed Entropy sidecar in `<data>/entropy/<tag>/entropy` pointed to by
/// `<data>/entropy/current`, regardless of whether it is newer than [`EMBEDDED_VERSION`].
pub fn managed_entropy(paths: &Paths) -> Option<(PathBuf, String)> {
    let root = paths.managed_entropy_dir();
    let tag = std::fs::read_to_string(root.join("current"))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| is_safe_entropy_tag(s))?;
    let dir = root.join(&tag);
    let bin = dir.join(binary_filename());
    if !bin.is_file() {
        return None;
    }
    let version = read_version_file(&dir).unwrap_or(tag);
    Some((bin, version))
}

/// Resolves an active out-of-band `entropy` sidecar binary, if one should take precedence over
/// the embedded [`EMBEDDED_VERSION`] crate:
/// 1. [`BINARY_ENV`] (`SUPERVISER_ENTROPY_BIN`) when explicitly set and pointing to an existing file.
/// 2. Managed sidecar in `<data>/entropy/current` **only when strictly newer** than [`EMBEDDED_VERSION`].
pub fn resolve_entropy_sidecar(paths: Option<&Paths>) -> Option<EntropySidecarInfo> {
    if let Some(raw) = std::env::var_os(BINARY_ENV).filter(|v| !v.is_empty()) {
        let path = PathBuf::from(raw);
        if path.is_file() {
            return Some(EntropySidecarInfo {
                path,
                version: "custom".into(),
                source: BINARY_ENV.into(),
            });
        }
    }
    if let Some((path, version)) = paths.and_then(managed_entropy)
        && is_newer_stable_version(&version, EMBEDDED_VERSION)
    {
        return Some(EntropySidecarInfo {
            path,
            version: version.trim_start_matches('v').to_string(),
            source: "managed".into(),
        });
    }
    None
}

/// Reports the effective Entropy harness version & source (embedded vs updated sidecar).
pub fn runtime_status(paths: &Paths) -> EntropyRuntimeStatus {
    match resolve_entropy_sidecar(Some(paths)) {
        Some(info) => EntropyRuntimeStatus::UpdatedSidecar {
            version: info.version,
            embedded_version: EMBEDDED_VERSION.to_string(),
            path: info.path,
            source: info.source,
        },
        None => EntropyRuntimeStatus::Embedded {
            version: EMBEDDED_VERSION.to_string(),
        },
    }
}

/// Removes any app-managed out-of-band Entropy sidecar builds (`<data>/entropy`), reverting
/// immediately to the embedded [`EMBEDDED_VERSION`] harness. Returns `true` if anything was removed.
pub fn remove_managed_sidecar(paths: &Paths) -> anyhow::Result<bool> {
    let _guard = entropy_activation_lock()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    ENTROPY_REMOVE_GEN.fetch_add(1, Ordering::AcqRel);
    let dir = paths.managed_entropy_dir();
    if !dir.exists() {
        return Ok(false);
    }
    std::fs::remove_dir_all(&dir).with_context(|| format!("removing {}", dir.display()))?;
    Ok(true)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct EntropyReleaseAsset {
    tag: String,
    semver: (u64, u64, u64),
    name: String,
    url: String,
    sha256: String,
}

#[derive(Debug, Deserialize)]
struct GitHubRelease {
    tag_name: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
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

fn select_latest_entropy_release(
    releases: &[GitHubRelease],
    asset_suffix: &str,
) -> Option<EntropyReleaseAsset> {
    releases
        .iter()
        .filter(|r| !r.draft && !r.prerelease && is_safe_entropy_tag(&r.tag_name))
        .filter_map(|r| {
            let semver = parse_stable_semver(&r.tag_name)?;
            let asset = r.assets.iter().find(|a| {
                is_safe_asset_name(&a.name)
                    && a.name.starts_with("entropy-")
                    && a.name.ends_with(asset_suffix)
                    && a.browser_download_url == format!("{DOWNLOAD_PREFIX}{}/{}", r.tag_name, a.name)
            })?;
            let sha256 = asset
                .digest
                .as_deref()
                .and_then(|d| d.strip_prefix("sha256:"))
                .map(|h| h.trim().to_ascii_lowercase())
                .filter(|h| h.len() == 64 && h.chars().all(|c| c.is_ascii_hexdigit()))?;
            Some(EntropyReleaseAsset {
                tag: r.tag_name.clone(),
                semver,
                name: asset.name.clone(),
                url: asset.browser_download_url.clone(),
                sha256,
            })
        })
        .max_by_key(|a| a.semver)
}

fn find_extracted_entropy_binary(root: &Path) -> Option<PathBuf> {
    const MAX_DEPTH: usize = 6;
    const MAX_ENTRIES: usize = 2_000;
    let want = binary_filename();
    let mut stack = vec![(root.to_path_buf(), 0usize)];
    let mut visited = 0usize;
    while let Some((dir, depth)) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            visited += 1;
            if visited > MAX_ENTRIES {
                return None;
            }
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_symlink() {
                continue;
            }
            let path = entry.path();
            if ft.is_dir() {
                if depth < MAX_DEPTH {
                    stack.push((path, depth + 1));
                }
            } else if ft.is_file() && path.file_name().and_then(|n| n.to_str()) == Some(want) {
                return Some(path);
            }
        }
    }
    None
}

/// Keeps the active managed Entropy version plus at most one previous version so a currently
/// running sidecar process is never disrupted while older versions are cleaned up.
fn prune_old_entropy_versions(managed_root: &Path, active_tag: &str) {
    let Ok(entries) = std::fs::read_dir(managed_root) else {
        return;
    };
    let mut others: Vec<((u64, u64, u64), PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if name == active_tag || name.starts_with('.') {
            continue;
        }
        let ver = parse_stable_semver(name).unwrap_or((0, 0, 0));
        others.push((ver, path));
    }
    others.sort_by_key(|a| std::cmp::Reverse(a.0));
    for (_, old_dir) in others.into_iter().skip(1) {
        let _ = std::fs::remove_dir_all(old_dir);
    }
}

/// Checks GitHub for a stable `aagedal/entropy` release strictly newer than both the embedded
/// [`EMBEDDED_VERSION`] and any currently installed managed sidecar, verifies its SHA-256 digest,
/// smoke-tests `entropy --version`, and installs it atomically into `<data>/entropy/<tag>/`.
///
/// Returns `Ok(Some(version))` when a newer sidecar was installed, or `Ok(None)` if up to date.
pub async fn update_entropy_sidecar(paths: &Paths) -> anyhow::Result<Option<String>> {
    if std::env::var_os(BINARY_ENV).is_some_and(|v| !v.is_empty()) {
        return Ok(None);
    }
    let Some(suffix) = target_entropy_asset_suffix() else {
        return Ok(None);
    };
    let _update_guard = entropy_update_lock().lock().await;
    let start_remove_gen = ENTROPY_REMOVE_GEN.load(Ordering::Acquire);

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(180))
        .user_agent("AgentSuperviser")
        .build()
        .context("building HTTP client for Entropy update")?;

    let releases: Vec<GitHubRelease> = client
        .get(RELEASES_API)
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
        .context("fetching Entropy releases from GitHub")?
        .error_for_status()
        .context("GitHub Entropy releases API returned an error")?
        .json()
        .await
        .context("parsing GitHub Entropy releases response")?;

    let Some(latest) = select_latest_entropy_release(&releases, suffix) else {
        return Ok(None);
    };

    let embedded_ver = parse_stable_semver(EMBEDDED_VERSION).unwrap_or((0, 0, 0));
    let managed_ver = managed_entropy(paths)
        .and_then(|(_, v)| parse_stable_semver(&v))
        .unwrap_or((0, 0, 0));
    let current_effective = embedded_ver.max(managed_ver);

    if latest.semver <= current_effective {
        tracing::debug!(
            "Entropy is up to date (effective {:?}, latest {})",
            current_effective,
            latest.tag
        );
        return Ok(None);
    }

    tracing::info!(
        "updating Entropy sidecar from {:?} to {}",
        current_effective,
        latest.tag
    );

    let staged_root = paths.managed_entropy_dir();
    let _ = tokio::fs::create_dir_all(&paths.cache).await;
    let mut nonce = [0u8; 6];
    getrandom::fill(&mut nonce)
        .map_err(|e| anyhow::anyhow!("generating Entropy staging nonce: {e}"))?;
    let nonce_hex = hex::encode(nonce);

    struct StagingDirGuard(Option<PathBuf>);
    impl Drop for StagingDirGuard {
        fn drop(&mut self) {
            if let Some(dir) = self.0.take() {
                let _ = std::fs::remove_dir_all(&dir);
            }
        }
    }

    let tmp_root = paths.cache.join(format!("entropy-update-{nonce_hex}"));
    tokio::fs::create_dir_all(&tmp_root).await?;
    let _tmp_guard = StagingDirGuard(Some(tmp_root.clone()));

    let archive_path = tmp_root.join(&latest.name);
    let resp = client
        .get(&latest.url)
        .send()
        .await
        .with_context(|| format!("downloading {}", latest.url))?
        .error_for_status()
        .with_context(|| format!("download failed for {}", latest.url))?;

    let mut hasher = Sha256::new();
    let mut downloaded_bytes: u64 = 0;
    let mut file = tokio::fs::File::create(&archive_path)
        .await
        .context("creating Entropy archive file")?;
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.context("reading Entropy archive chunk")?;
        downloaded_bytes = downloaded_bytes.saturating_add(chunk.len() as u64);
        if downloaded_bytes > MAX_ENTROPY_ARCHIVE_BYTES {
            bail!(
                "Entropy archive {} exceeded maximum allowed size ({} MiB)",
                latest.name,
                MAX_ENTROPY_ARCHIVE_BYTES / (1024 * 1024)
            );
        }
        hasher.update(&chunk);
        tokio::io::AsyncWriteExt::write_all(&mut file, &chunk)
            .await
            .context("writing Entropy archive")?;
    }
    tokio::io::AsyncWriteExt::flush(&mut file).await?;
    drop(file);

    let actual_sha = hex::encode(hasher.finalize());
    if actual_sha != latest.sha256 {
        bail!(
            "SHA-256 mismatch for {}: expected {}, got {actual_sha}",
            latest.name,
            latest.sha256
        );
    }

    let extract_dir = tmp_root.join("extracted");
    tokio::fs::create_dir_all(&extract_dir).await?;
    let tar_bin = if cfg!(target_os = "macos") {
        PathBuf::from("/usr/bin/tar")
    } else {
        paths::find_program("tar").unwrap_or_else(|| PathBuf::from("/usr/bin/tar"))
    };
    let tar = tokio::process::Command::new(&tar_bin)
        .args(["-xzf"])
        .arg(&archive_path)
        .arg("-C")
        .arg(&extract_dir)
        .kill_on_drop(true)
        .output()
        .await
        .context("extracting Entropy archive")?;
    if !tar.status.success() {
        bail!(
            "tar failed extracting Entropy: {}",
            String::from_utf8_lossy(&tar.stderr).trim()
        );
    }

    if ENTROPY_REMOVE_GEN.load(Ordering::Acquire) != start_remove_gen {
        return Ok(None);
    }

    let verify_dir = tmp_root.join("staged");
    let extract_for_copy = extract_dir.clone();
    let verify_for_copy = verify_dir.clone();
    let tag_for_copy = latest.tag.clone();
    let staged_bin = tokio::task::spawn_blocking(move || -> anyhow::Result<Option<PathBuf>> {
        if ENTROPY_REMOVE_GEN.load(Ordering::Acquire) != start_remove_gen {
            return Ok(None);
        }
        let canon_extract = std::fs::canonicalize(&extract_for_copy)?;
        let extracted_bin = find_extracted_entropy_binary(&extract_for_copy)
            .context("downloaded Entropy archive did not contain entropy binary")?;
        let canon_bin = std::fs::canonicalize(&extracted_bin)?;
        anyhow::ensure!(
            canon_bin.starts_with(&canon_extract),
            "extracted entropy binary points outside extraction directory"
        );
        if verify_for_copy.exists() {
            let _ = std::fs::remove_dir_all(&verify_for_copy);
        }
        std::fs::create_dir_all(&verify_for_copy)?;
        let staged_bin = verify_for_copy.join(binary_filename());
        std::fs::copy(&canon_bin, &staged_bin).context("copying entropy binary")?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&staged_bin, std::fs::Permissions::from_mode(0o755))?;
        }
        std::fs::write(
            verify_for_copy.join("VERSION"),
            format!("{}\n", tag_for_copy.trim_start_matches('v')),
        )?;
        Ok(Some(staged_bin))
    })
    .await
    .context("staging Entropy task panicked")??;
    let Some(staged_bin) = staged_bin else {
        return Ok(None);
    };

    // Smoke-test the downloaded binary before flipping `current`.
    let mut check_cmd = tokio::process::Command::new(&staged_bin);
    check_cmd.arg("--version").env_clear().kill_on_drop(true);
    for key in ["PATH", "HOME", "TMPDIR", "LANG", "LC_ALL", "SYSTEMROOT"] {
        if let Some(v) = std::env::var_os(key) {
            check_cmd.env(key, v);
        }
    }
    let check = check_cmd.output();
    let out = match tokio::time::timeout(Duration::from_secs(10), check).await {
        Ok(Ok(out)) => out,
        Ok(Err(e)) => return Err(e).context("failed executing downloaded entropy --version"),
        Err(_) => bail!("timed out verifying downloaded entropy --version"),
    };
    if !out.status.success() {
        bail!(
            "downloaded entropy --version exited with {}: {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    let combined_ver = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let reported_ver = parse_stable_semver(&combined_ver);
    if reported_ver != Some(latest.semver) {
        bail!(
            "downloaded entropy --version reported {:?}, expected {}",
            reported_ver,
            latest.tag
        );
    }

    let managed_root = staged_root.clone();
    let tag_for_swap = latest.tag.clone();
    let verify_dir_for_swap = verify_dir.clone();
    let nonce_for_swap = nonce_hex.clone();
    let activated = tokio::task::spawn_blocking(move || -> anyhow::Result<bool> {
        let _act_guard = entropy_activation_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if ENTROPY_REMOVE_GEN.load(Ordering::Acquire) != start_remove_gen {
            return Ok(false);
        }
        std::fs::create_dir_all(&managed_root)?;
        let staging_dir_for_swap = managed_root.join(format!(".staging-{nonce_for_swap}"));
        let mut staging_guard = StagingDirGuard(Some(staging_dir_for_swap.clone()));
        if staging_dir_for_swap.exists() {
            let _ = std::fs::remove_dir_all(&staging_dir_for_swap);
        }
        std::fs::create_dir_all(&staging_dir_for_swap)?;
        let bin_name = binary_filename();
        std::fs::copy(
            verify_dir_for_swap.join(bin_name),
            staging_dir_for_swap.join(bin_name),
        )
        .context("copying verified entropy binary into managed staging")?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(
                staging_dir_for_swap.join(bin_name),
                std::fs::Permissions::from_mode(0o755),
            )?;
        }
        std::fs::copy(
            verify_dir_for_swap.join("VERSION"),
            staging_dir_for_swap.join("VERSION"),
        )
        .context("copying VERSION into managed staging")?;

        let dest_dir = managed_root.join(&tag_for_swap);
        let backup_dir = managed_root.join(format!(".backup-{nonce_for_swap}"));
        let had_existing = dest_dir.exists();
        if had_existing {
            std::fs::rename(&dest_dir, &backup_dir)
                .with_context(|| format!("backing up {}", dest_dir.display()))?;
        }
        if let Err(err) = std::fs::rename(&staging_dir_for_swap, &dest_dir) {
            if had_existing {
                let _ = std::fs::rename(&backup_dir, &dest_dir);
            }
            return Err(err)
                .with_context(|| format!("moving Entropy build into {}", dest_dir.display()));
        }
        staging_guard.0 = None;
        if let Err(err) = paths::write_private(
            &managed_root.join("current"),
            format!("{tag_for_swap}\n").as_bytes(),
        ) {
            let _ = std::fs::remove_dir_all(&dest_dir);
            if had_existing {
                let _ = std::fs::rename(&backup_dir, &dest_dir);
            }
            return Err(err).context("updating managed Entropy current pointer");
        }
        if had_existing {
            let _ = std::fs::remove_dir_all(&backup_dir);
        }
        prune_old_entropy_versions(&managed_root, &tag_for_swap);
        Ok(true)
    })
    .await
    .context("activating Entropy task panicked")??;
    if !activated {
        return Ok(None);
    }
    Ok(Some(latest.tag.trim_start_matches('v').to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_paths(tag: &str) -> Paths {
        let base = std::env::temp_dir().join(format!(
            "superviser-entropy-runtime-{tag}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        Paths {
            data: base.join("data"),
            cache: base.join("cache"),
        }
    }

    #[test]
    fn parses_stable_semver_and_rejects_prereleases() {
        assert_eq!(parse_stable_semver("v0.10.0"), Some((0, 10, 0)));
        assert_eq!(parse_stable_semver("0.11.2"), Some((0, 11, 2)));
        assert_eq!(parse_stable_semver("entropy 0.10.0"), Some((0, 10, 0)));
        assert_eq!(parse_stable_semver("v0.11.0-beta.1"), None);
        assert_eq!(parse_stable_semver("v0.11.0-rc.1"), None);
        assert_eq!(parse_stable_semver("not-a-version"), None);
        assert!(is_newer_stable_version("v0.10.1", "0.10.0"));
        assert!(is_newer_stable_version("0.11.0", "0.10.0"));
        assert!(!is_newer_stable_version("0.10.0", "0.10.0"));
        assert!(!is_newer_stable_version("0.9.9", "0.10.0"));
        assert!(is_safe_entropy_tag("v0.10.0"));
        assert!(is_safe_entropy_tag("v1.2.3"));
        assert!(!is_safe_entropy_tag("v0.11.0-rc.1 0.11.0"));
        assert!(!is_safe_entropy_tag("v0.11.0 "));
        assert!(!is_safe_entropy_tag("vv0.11.0"));
        assert!(!is_safe_entropy_tag("v0.11.0\nv0.12.0"));
        assert!(!is_safe_entropy_tag("v01.0.0"));
        assert!(!is_safe_entropy_tag("0.10.0"));
    }

    #[test]
    fn selects_highest_verified_stable_release() {
        let sha_old = "a".repeat(64);
        let sha_new = "b".repeat(64);
        let releases = vec![
            GitHubRelease {
                tag_name: "v0.10.0".into(),
                draft: false,
                prerelease: false,
                assets: vec![GitHubAsset {
                    name: "entropy-v0.10.0-aarch64-apple-darwin.tar.gz".into(),
                    browser_download_url:
                        "https://github.com/aagedal/entropy/releases/download/v0.10.0/entropy-v0.10.0-aarch64-apple-darwin.tar.gz"
                            .into(),
                    digest: Some(format!("sha256:{sha_old}")),
                }],
            },
            GitHubRelease {
                tag_name: "v0.11.0-beta.1".into(),
                draft: false,
                prerelease: true,
                assets: vec![GitHubAsset {
                    name: "entropy-v0.11.0-beta.1-aarch64-apple-darwin.tar.gz".into(),
                    browser_download_url:
                        "https://github.com/aagedal/entropy/releases/download/v0.11.0-beta.1/entropy-v0.11.0-beta.1-aarch64-apple-darwin.tar.gz"
                            .into(),
                    digest: Some(format!("sha256:{sha_new}")),
                }],
            },
            GitHubRelease {
                tag_name: "v0.10.2".into(),
                draft: false,
                prerelease: false,
                assets: vec![GitHubAsset {
                    name: "entropy-v0.10.2-aarch64-apple-darwin.tar.gz".into(),
                    browser_download_url:
                        "https://github.com/aagedal/entropy/releases/download/v0.10.2/entropy-v0.10.2-aarch64-apple-darwin.tar.gz"
                            .into(),
                    digest: Some(format!("sha256:{sha_new}")),
                }],
            },
            // Missing digest must be skipped.
            GitHubRelease {
                tag_name: "v0.12.0".into(),
                draft: false,
                prerelease: false,
                assets: vec![GitHubAsset {
                    name: "entropy-v0.12.0-aarch64-apple-darwin.tar.gz".into(),
                    browser_download_url:
                        "https://github.com/aagedal/entropy/releases/download/v0.12.0/entropy-v0.12.0-aarch64-apple-darwin.tar.gz"
                            .into(),
                    digest: None,
                }],
            },
        ];

        let picked = select_latest_entropy_release(&releases, "-aarch64-apple-darwin.tar.gz")
            .expect("expected release");
        assert_eq!(picked.tag, "v0.10.2");
        assert_eq!(picked.sha256, sha_new);
    }

    #[test]
    fn sidecar_activates_only_when_newer_than_embedded_and_reverts_cleanly() {
        let paths = temp_paths("resolve");
        assert_eq!(
            runtime_status(&paths),
            EntropyRuntimeStatus::Embedded {
                version: EMBEDDED_VERSION.to_string(),
            }
        );

        let root = paths.managed_entropy_dir();
        // Same version as embedded -> still uses embedded.
        let same_tag = format!("v{EMBEDDED_VERSION}");
        let same_dir = root.join(&same_tag);
        std::fs::create_dir_all(&same_dir).unwrap();
        std::fs::write(same_dir.join(binary_filename()), b"stub").unwrap();
        std::fs::write(same_dir.join("VERSION"), format!("{EMBEDDED_VERSION}\n")).unwrap();
        std::fs::write(root.join("current"), format!("{same_tag}\n")).unwrap();
        assert_eq!(
            runtime_status(&paths),
            EntropyRuntimeStatus::Embedded {
                version: EMBEDDED_VERSION.to_string(),
            }
        );

        // Strictly newer version -> activates sidecar.
        let newer_dir = root.join("v9.0.0");
        std::fs::create_dir_all(&newer_dir).unwrap();
        std::fs::write(newer_dir.join(binary_filename()), b"stub").unwrap();
        std::fs::write(newer_dir.join("VERSION"), "9.0.0\n").unwrap();
        std::fs::write(root.join("current"), "v9.0.0\n").unwrap();
        match runtime_status(&paths) {
            EntropyRuntimeStatus::UpdatedSidecar {
                version,
                embedded_version,
                source,
                ..
            } => {
                assert_eq!(version, "9.0.0");
                assert_eq!(embedded_version, EMBEDDED_VERSION);
                assert_eq!(source, "managed");
            }
            other => panic!("expected UpdatedSidecar, got {other:?}"),
        }

        // Removing sidecar reverts to embedded.
        assert!(remove_managed_sidecar(&paths).unwrap());
        assert_eq!(
            runtime_status(&paths),
            EntropyRuntimeStatus::Embedded {
                version: EMBEDDED_VERSION.to_string(),
            }
        );

        let _ = std::fs::remove_dir_all(paths.data.parent().unwrap());
    }

    #[test]
    fn prunes_older_managed_versions_keeping_active_and_one_previous() {
        let paths = temp_paths("prune");
        let root = paths.managed_entropy_dir();
        for tag in ["v0.10.1", "v0.10.2", "v0.10.3", "v0.11.0"] {
            std::fs::create_dir_all(root.join(tag)).unwrap();
        }
        prune_old_entropy_versions(&root, "v0.11.0");
        assert!(root.join("v0.11.0").exists());
        assert!(root.join("v0.10.3").exists());
        assert!(!root.join("v0.10.2").exists());
        assert!(!root.join("v0.10.1").exists());
        let _ = std::fs::remove_dir_all(paths.data.parent().unwrap());
    }
}
