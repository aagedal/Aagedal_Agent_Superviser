//! Apple Silicon Splash (`incoai/splash`) runtime support: hardware/OS eligibility checks
//! (M3+ and macOS 26.4+), on-demand GitHub release download & SHA-256 verification, and
//! supervised local server lifecycle behind the guard.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::catalog::{KvType, Sampling};
use crate::mlx;
use crate::paths::Paths;
use crate::runtime::{
    LoadProgress, kill_process_group_sync, port_owned_by_child, read_log_tail, stop_child_group,
};

/// Overrides where the `splash` executable is found.
pub const BINARY_ENV: &str = "SUPERVISER_SPLASH_SERVER";

const RELEASES_API: &str = "https://api.github.com/repos/incoai/splash/releases?per_page=10";
const DOWNLOAD_PREFIX: &str = "https://github.com/incoai/splash/releases/download/";
const ASSET_SUFFIX: &str = "-arm64-macos26.tar.gz";

const MIN_APPLE_CHIP_GEN: u32 = 3;
const MIN_MACOS_MAJOR: u32 = 26;
const MIN_MACOS_MINOR: u32 = 4;

/// Human-readable reason shown if Splash is queried on unsupported hardware or OS.
pub fn unsupported_reason() -> String {
    format!(
        "Requires an Apple M{MIN_APPLE_CHIP_GEN} or newer Mac running macOS {MIN_MACOS_MAJOR}.{MIN_MACOS_MINOR} or later."
    )
}

/// Parses an Apple Silicon generation number from `machdep.cpu.brand_string`
/// (e.g. `"Apple M3"` → `Some(3)`, `"Apple M5 Pro"` → `Some(5)`, Intel → `None`).
pub fn parse_apple_silicon_gen(brand: &str) -> Option<u32> {
    for token in brand.split_whitespace() {
        let Some(rest) = token.strip_prefix('M').or_else(|| token.strip_prefix('m')) else {
            continue;
        };
        if !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()) {
            return rest.parse::<u32>().ok();
        }
    }
    None
}

/// Parses `(major, minor)` from macOS `kern.osproductversion` (e.g. `"26.4.1"` → `Some((26, 4))`).
pub fn parse_macos_version(ver: &str) -> Option<(u32, u32)> {
    let mut parts = ver.trim().split('.');
    let major = parts.next()?.parse::<u32>().ok()?;
    let minor = parts
        .next()
        .and_then(|s| s.parse::<u32>().ok())
        .unwrap_or(0);
    Some((major, minor))
}

/// Returns true when the detected CPU brand string and macOS version satisfy Splash's baseline
/// (`Apple M3+` and `macOS 26.4+`).
pub fn is_supported_hardware(brand: &str, os_ver: &str) -> bool {
    let chip_ok = parse_apple_silicon_gen(brand).is_some_and(|g| g >= MIN_APPLE_CHIP_GEN);
    let os_ok = parse_macos_version(os_ver)
        .is_some_and(|(maj, min)| (maj, min) >= (MIN_MACOS_MAJOR, MIN_MACOS_MINOR));
    chip_ok && os_ok
}

fn probe_platform_support() -> bool {
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        let brand = std::process::Command::new("/usr/sbin/sysctl")
            .args(["-n", "machdep.cpu.brand_string"])
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .unwrap_or_default();
        let os_ver = std::process::Command::new("/usr/sbin/sysctl")
            .args(["-n", "kern.osproductversion"])
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .unwrap_or_default();
        is_supported_hardware(&brand, &os_ver)
    }
    #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
    {
        false
    }
}

/// Returns true when this Mac can run Splash (Apple M3+ on macOS 26.4+), or when the user
/// explicitly configured [`BINARY_ENV`].
pub fn is_supported_platform() -> bool {
    if std::env::var_os(BINARY_ENV).is_some_and(|v| !v.is_empty()) {
        return true;
    }
    static SUPPORTED: OnceLock<bool> = OnceLock::new();
    *SUPPORTED.get_or_init(probe_platform_support)
}

/// Resolved `splash` executable along with its detected version and source.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SplashRuntimeInfo {
    pub path: PathBuf,
    pub version: Option<String>,
    pub source: String,
}

/// Status of the Splash runtime reported to Settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum SplashRuntimeStatus {
    Ready {
        version: Option<String>,
        source: String,
    },
    NotInstalled,
    UnsupportedPlatform {
        reason: String,
    },
}

fn read_version_file(dir: &Path) -> Option<String> {
    std::fs::read_to_string(dir.join("VERSION"))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn read_release_json_version(dir: &Path) -> Option<String> {
    let raw = std::fs::read_to_string(dir.join("release.json")).ok()?;
    let json: serde_json::Value = serde_json::from_str(&raw).ok()?;
    json.get("version")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Locates the app-managed Splash build in `<data>/splash/<tag>/splash` pointed to by
/// `<data>/splash/current`.
pub fn managed_splash(paths: &Paths) -> Option<(PathBuf, String)> {
    let root = paths.managed_splash_dir();
    let tag = std::fs::read_to_string(root.join("current"))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| is_safe_splash_tag(s))?;
    let dir = root.join(&tag);
    let bin = dir.join("splash");
    if !bin.is_file() {
        return None;
    }
    let version = read_version_file(&dir)
        .or_else(|| read_release_json_version(&dir))
        .unwrap_or(tag);
    Some((bin, version))
}

/// Resolves the active `splash` executable, preferring:
/// 1. [`BINARY_ENV`] (`SUPERVISER_SPLASH_SERVER`)
/// 2. App-managed on-demand build (`<data>/splash/current`)
/// 3. System `PATH` (e.g. Homebrew `incoai/tap/splash`)
pub fn resolve_splash(paths: Option<&Paths>) -> Option<SplashRuntimeInfo> {
    if let Some(path) = std::env::var_os(BINARY_ENV).filter(|v| !v.is_empty()) {
        return Some(SplashRuntimeInfo {
            path: PathBuf::from(path),
            version: None,
            source: BINARY_ENV.into(),
        });
    }
    if let Some((path, version)) = paths.and_then(managed_splash) {
        return Some(SplashRuntimeInfo {
            path,
            version: Some(version),
            source: "managed".into(),
        });
    }
    crate::paths::find_program("splash").map(|path| {
        let version = path
            .parent()
            .and_then(|p| read_release_json_version(p).or_else(|| read_version_file(p)));
        SplashRuntimeInfo {
            path,
            version,
            source: "system PATH".into(),
        }
    })
}

pub fn runtime_status(paths: &Paths) -> SplashRuntimeStatus {
    if !is_supported_platform() {
        return SplashRuntimeStatus::UnsupportedPlatform {
            reason: unsupported_reason(),
        };
    }
    match resolve_splash(Some(paths)) {
        Some(info) => SplashRuntimeStatus::Ready {
            version: info.version,
            source: info.source,
        },
        None => SplashRuntimeStatus::NotInstalled,
    }
}

static SPLASH_REMOVE_GEN: AtomicU64 = AtomicU64::new(0);

fn splash_activation_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

/// Removes the app-managed Splash runtime and prepared-model data directory (`<data>/splash`
/// and `<data>/splash-data`) along with Splash's prefix cache under `<cache>/splash-prefix-cache`.
/// Returns `true` if anything was removed.
pub fn remove_managed_runtime(paths: &Paths) -> anyhow::Result<bool> {
    let _guard = splash_activation_lock()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    SPLASH_REMOVE_GEN.fetch_add(1, Ordering::AcqRel);
    let mut removed = false;
    for dir in [
        paths.managed_splash_dir(),
        paths.splash_data_dir(),
        paths.splash_prefix_cache(),
    ] {
        if dir.exists() {
            std::fs::remove_dir_all(&dir)
                .with_context(|| format!("removing {}", dir.display()))?;
            removed = true;
        }
    }
    Ok(removed)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SplashReleaseAsset {
    tag: String,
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

fn is_safe_splash_tag(tag: &str) -> bool {
    if tag != tag.trim() {
        return false;
    }
    let trimmed = tag.trim_start_matches(['v', 'V']);
    !trimmed.is_empty()
        && !tag.contains('/')
        && !tag.contains('\\')
        && !tag.contains("..")
        && !tag.contains('\0')
        && trimmed
            .chars()
            .all(|c| c.is_ascii_digit() || c == '.')
        && trimmed.chars().any(|c| c.is_ascii_digit())
}

fn is_safe_asset_name(name: &str) -> bool {
    !name.is_empty()
        && !name.contains('/')
        && !name.contains('\\')
        && !name.contains("..")
        && !name.contains('\0')
}

fn select_latest_splash_release(releases: &[GitHubRelease]) -> Option<SplashReleaseAsset> {
    let mut best: Option<SplashReleaseAsset> = None;
    for r in releases {
        if r.draft || r.prerelease || !is_safe_splash_tag(&r.tag_name) {
            continue;
        }
        let Some(asset) = r.assets.iter().find(|a| {
            is_safe_asset_name(&a.name)
                && a.name.starts_with("splash-")
                && a.name.ends_with(ASSET_SUFFIX)
                && crate::app_update::is_trusted_url(&a.browser_download_url, DOWNLOAD_PREFIX)
        }) else {
            continue;
        };
        let Some(sha256) = asset
            .digest
            .as_deref()
            .and_then(|d| d.strip_prefix("sha256:"))
            .map(|h| h.trim().to_ascii_lowercase())
            .filter(|h| h.len() == 64 && h.chars().all(|c| c.is_ascii_hexdigit()))
        else {
            continue;
        };
        let candidate = SplashReleaseAsset {
            tag: r.tag_name.clone(),
            name: asset.name.clone(),
            url: asset.browser_download_url.clone(),
            sha256,
        };
        if best
            .as_ref()
            .is_none_or(|cur| mlx::is_newer_version(&candidate.tag, &cur.tag))
        {
            best = Some(candidate);
        }
    }
    best
}

fn find_extracted_splash_root(root: &Path) -> Option<PathBuf> {
    const MAX_DEPTH: usize = 8;
    const MAX_ENTRIES: usize = 10_000;
    let mut stack = vec![(root.to_path_buf(), 0usize)];
    let mut visited = 0usize;
    while let Some((dir, depth)) = stack.pop() {
        let launcher = dir.join("splash");
        let engine = dir.join("engine").join("splash");
        if std::fs::symlink_metadata(&launcher).is_ok_and(|m| m.file_type().is_file())
            && std::fs::symlink_metadata(&engine).is_ok_and(|m| m.file_type().is_file())
        {
            return Some(dir);
        }
        if depth >= MAX_DEPTH {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            visited += 1;
            if visited > MAX_ENTRIES {
                return None;
            }
            if entry.file_type().is_ok_and(|ft| ft.is_dir()) {
                stack.push((entry.path(), depth + 1));
            }
        }
    }
    None
}

/// Ensures no symlink anywhere inside `dir` is absolute or escapes `canon_root`.
fn verify_no_escaping_symlinks(dir: &Path, canon_root: &Path) -> anyhow::Result<()> {
    let mut stack = vec![dir.to_path_buf()];
    while let Some(cur) = stack.pop() {
        let entries = std::fs::read_dir(&cur)
            .with_context(|| format!("reading extracted Splash directory {}", cur.display()))?;
        for entry in entries.flatten() {
            let path = entry.path();
            let meta = std::fs::symlink_metadata(&path)?;
            if meta.file_type().is_symlink() {
                let raw_target = std::fs::read_link(&path).with_context(|| {
                    format!("reading symlink {} in Splash archive", path.display())
                })?;
                anyhow::ensure!(
                    !raw_target.is_absolute(),
                    "extracted Splash symlink {} uses an absolute target",
                    path.display()
                );
                let target = std::fs::canonicalize(&path).with_context(|| {
                    format!("resolving symlink {} in Splash archive", path.display())
                })?;
                anyhow::ensure!(
                    target.starts_with(canon_root),
                    "extracted Splash symlink {} escapes archive root",
                    path.display()
                );
            } else if meta.is_dir() {
                stack.push(path);
            }
        }
    }
    Ok(())
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> anyhow::Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let path = entry.path();
        let dest_path = dst.join(entry.file_name());
        let meta = std::fs::symlink_metadata(&path)?;
        if meta.file_type().is_symlink() {
            #[cfg(unix)]
            {
                let link_target = std::fs::read_link(&path)?;
                std::os::unix::fs::symlink(link_target, &dest_path)?;
            }
            #[cfg(not(unix))]
            {
                std::fs::copy(&path, &dest_path)?;
            }
        } else if meta.is_dir() {
            copy_dir_recursive(&path, &dest_path)?;
        } else if meta.is_file() {
            std::fs::copy(&path, &dest_path)?;
            #[cfg(unix)]
            {
                let perms = meta.permissions();
                let _ = std::fs::set_permissions(&dest_path, perms);
            }
        }
    }
    Ok(())
}

fn install_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

fn prune_old_splash_versions(managed_root: &Path, active_tag: &str) {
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
        if name == active_tag || name.starts_with('.') {
            continue;
        }
        others.push((name.to_string(), path));
    }
    others.sort_by(|a, b| {
        let a_ver = mlx::parse_version_parts(&a.0).is_some();
        let b_ver = mlx::parse_version_parts(&b.0).is_some();
        match (a_ver, b_ver) {
            (true, false) => std::cmp::Ordering::Less,
            (false, true) => std::cmp::Ordering::Greater,
            (true, true) => {
                if mlx::is_newer_version(&a.0, &b.0) {
                    std::cmp::Ordering::Less
                } else if mlx::is_newer_version(&b.0, &a.0) {
                    std::cmp::Ordering::Greater
                } else {
                    b.0.cmp(&a.0)
                }
            }
            (false, false) => b.0.cmp(&a.0),
        }
    });
    for (_, old_dir) in others.into_iter().skip(1) {
        let _ = std::fs::remove_dir_all(old_dir);
    }
}

/// Downloads and installs the latest verified `incoai/splash` macOS release into
/// `<data>/splash/<tag>/` (atomically flipping `<data>/splash/current`).
///
/// When `only_if_newer` is `true`, returns `Ok(None)` if the active Splash runtime is already
/// at or above the latest release tag.
async fn download_and_activate_splash(
    paths: &Paths,
    only_if_newer: bool,
    mut on_progress: impl FnMut(f32, &str),
) -> anyhow::Result<Option<SplashRuntimeInfo>> {
    if !is_supported_platform() {
        bail!("{}", unsupported_reason());
    }
    if std::env::var_os(BINARY_ENV).is_some_and(|v| !v.is_empty()) {
        return Ok(None);
    }

    on_progress(0.03, "Checking latest Splash release…");

    let client = crate::app_update::build_trusted_updater_http_client(
        Duration::from_secs(600),
        false,
    )
    .context("building HTTP client for Splash download")?;

    let releases: Vec<GitHubRelease> = client
        .get(RELEASES_API)
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
        .context("fetching Splash releases from GitHub")?
        .error_for_status()
        .context("GitHub Splash releases API returned an error")?
        .json()
        .await
        .context("parsing GitHub Splash releases response")?;

    let latest = select_latest_splash_release(&releases)
        .context("no compatible macOS Splash release archive found on GitHub")?;

    if only_if_newer
        && let Some((_, local_ver)) = managed_splash(paths)
        && !mlx::is_newer_version(&latest.tag, &local_ver)
    {
        tracing::debug!(
            "Splash is up to date (local {local_ver}, latest {})",
            latest.tag
        );
        return Ok(None);
    }

    tracing::info!("downloading Splash {} from {}", latest.tag, latest.url);
    on_progress(0.06, &format!("Downloading Splash {}…", latest.tag));

    let managed_root = paths.managed_splash_dir();
    let start_remove_gen = SPLASH_REMOVE_GEN.load(Ordering::Acquire);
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

    let tmp_root = paths.cache.join(format!("splash-update-{nonce_hex}"));
    tokio::fs::create_dir_all(&tmp_root).await?;
    let _tmp_guard = StagingDirGuard(Some(tmp_root.clone()));

    let install_result: anyhow::Result<Option<SplashRuntimeInfo>> = async {
        let archive_path = tmp_root.join(&latest.name);
        let resp = client
            .get(&latest.url)
            .send()
            .await
            .with_context(|| format!("downloading {}", latest.url))?
            .error_for_status()
            .with_context(|| format!("download failed for {}", latest.url))?;

        const MAX_ARCHIVE_BYTES: u64 = 1024 * 1024 * 1024;
        let total_len = resp.content_length();
        if let Some(len) = total_len
            && len > MAX_ARCHIVE_BYTES
        {
            bail!(
                "Splash archive {} is too large ({len} bytes > {MAX_ARCHIVE_BYTES} bytes)",
                latest.name
            );
        }
        let mut downloaded: u64 = 0;
        let mut hasher = Sha256::new();
        let mut file = tokio::fs::File::create(&archive_path)
            .await
            .context("creating Splash download file")?;
        let mut stream = resp.bytes_stream();
        let mut last_reported = Instant::now();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.context("reading Splash archive chunk")?;
            downloaded = downloaded.saturating_add(chunk.len() as u64);
            if downloaded > MAX_ARCHIVE_BYTES {
                bail!(
                    "Splash archive {} exceeded maximum allowed size ({MAX_ARCHIVE_BYTES} bytes)",
                    latest.name
                );
            }
            hasher.update(&chunk);
            tokio::io::AsyncWriteExt::write_all(&mut file, &chunk)
                .await
                .context("writing Splash archive")?;
            if last_reported.elapsed() >= Duration::from_millis(120) {
                last_reported = Instant::now();
                let frac = match total_len {
                    Some(total) if total > 0 => {
                        0.06 + (downloaded as f32 / total as f32).clamp(0.0, 1.0) * 0.66
                    }
                    _ => 0.35,
                };
                let mb = downloaded as f64 / (1024.0 * 1024.0);
                let msg = match total_len {
                    Some(total) if total > 0 => format!(
                        "Downloading Splash {} ({mb:.0} / {:.0} MB)…",
                        latest.tag,
                        total as f64 / (1024.0 * 1024.0)
                    ),
                    _ => format!("Downloading Splash {} ({mb:.0} MB)…", latest.tag),
                };
                on_progress(frac, &msg);
            }
        }
        tokio::io::AsyncWriteExt::flush(&mut file).await?;
        drop(file);

        on_progress(0.74, "Verifying Splash checksum…");
        let actual_sha = hex::encode(hasher.finalize());
        if actual_sha != latest.sha256 {
            bail!(
                "SHA-256 mismatch for {}: expected {}, got {actual_sha}",
                latest.name,
                latest.sha256
            );
        }

        on_progress(0.78, "Extracting Splash runtime…");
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
            .context("extracting Splash archive")?;
        if !tar.status.success() {
            bail!(
                "tar failed extracting Splash: {}",
                String::from_utf8_lossy(&tar.stderr).trim()
            );
        }

        // Stage & verify inside `tmp_root` (in `paths.cache`) first so a concurrent
        // `remove_managed_runtime()` never deletes files out from under verification.
        let verify_dir = tmp_root.join("staged");
        let extract_dir_for_copy = extract_dir.clone();
        let staging_dir_for_copy = verify_dir.clone();
        let tag_for_copy = latest.tag.clone();

        let staged_bin = tokio::task::spawn_blocking(move || -> anyhow::Result<PathBuf> {
            let canon_extract = std::fs::canonicalize(&extract_dir_for_copy)?;
            let src_root = find_extracted_splash_root(&extract_dir_for_copy)
                .context("downloaded Splash archive did not contain splash and engine/splash")?;
            let canon_src = std::fs::canonicalize(&src_root)?;
            anyhow::ensure!(
                canon_src.starts_with(&canon_extract),
                "extracted Splash root escapes extraction directory"
            );
            verify_no_escaping_symlinks(&canon_src, &canon_src)?;

            if let Some(parent) = staging_dir_for_copy.parent() {
                std::fs::create_dir_all(parent)?;
            }
            if staging_dir_for_copy.exists() {
                let _ = std::fs::remove_dir_all(&staging_dir_for_copy);
            }
            copy_dir_recursive(&canon_src, &staging_dir_for_copy)?;

            let staged_bin = staging_dir_for_copy.join("splash");
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                for rel in ["splash", "engine/splash", "python/bin/python3"] {
                    let p = staging_dir_for_copy.join(rel);
                    if p.is_file() {
                        let _ = std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755));
                    }
                }
            }
            std::fs::write(
                staging_dir_for_copy.join("VERSION"),
                format!("{tag_for_copy}\n"),
            )?;
            Ok(staged_bin)
        })
        .await
        .context("staging Splash task panicked")??;

        on_progress(0.90, "Verifying Splash binary…");
        let mut check_cmd = tokio::process::Command::new(&staged_bin);
        check_cmd
            .args(["serve", "--help"])
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("PYTHONDONTWRITEBYTECODE", "1")
            .kill_on_drop(true);
        if let Ok(home) = std::env::var("HOME") {
            check_cmd.env("HOME", home);
        }
        if let Ok(tmpdir) = std::env::var("TMPDIR") {
            check_cmd.env("TMPDIR", tmpdir);
        }
        let check = check_cmd.output();
        let out = match tokio::time::timeout(Duration::from_secs(15), check).await {
            Ok(Ok(out)) => out,
            Ok(Err(e)) => return Err(e).context("failed executing downloaded splash serve --help"),
            Err(_) => bail!("timed out verifying downloaded splash serve --help"),
        };
        if !out.status.success() {
            bail!(
                "downloaded splash serve --help failed ({}): {}",
                out.status,
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }

        on_progress(0.96, "Activating Splash runtime…");
        let managed_root_for_swap = managed_root.clone();
        let tag_for_swap = latest.tag.clone();
        let verify_dir_for_swap = verify_dir.clone();
        let final_bin = tokio::task::spawn_blocking(move || -> anyhow::Result<Option<PathBuf>> {
            let _act_guard = splash_activation_lock()
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if SPLASH_REMOVE_GEN.load(Ordering::Acquire) != start_remove_gen {
                tracing::info!("skipping Splash {} activation because runtime was removed during download", tag_for_swap);
                return Ok(None);
            }
            std::fs::create_dir_all(&managed_root_for_swap)?;
            let staging_dir = managed_root_for_swap.join(format!(".staging-{nonce_hex}"));
            let mut staging_guard = StagingDirGuard(Some(staging_dir.clone()));
            copy_dir_recursive(&verify_dir_for_swap, &staging_dir)?;

            let dest_dir = crate::updates::swap_versioned_dir_and_activate(
                &managed_root_for_swap,
                &staging_dir,
                &tag_for_swap,
                &nonce_hex,
                "activating Splash release",
            )?;
            staging_guard.0 = None;
            prune_old_splash_versions(&managed_root_for_swap, &tag_for_swap);
            Ok(Some(dest_dir.join("splash")))
        })
        .await
        .context("activating Splash task panicked")??;

        let Some(final_bin) = final_bin else {
            return Ok(None);
        };
        tracing::info!("activated Splash {}", latest.tag);
        Ok(Some(SplashRuntimeInfo {
            path: final_bin,
            version: Some(latest.tag.clone()),
            source: "managed".into(),
        }))
    }
    .await;

    let _ = std::fs::remove_dir_all(&tmp_root);
    install_result
}

/// Ensures Splash is installed on demand (downloading from GitHub Releases if not present).
pub async fn install_managed_runtime_with_progress(
    paths: &Paths,
    on_progress: impl FnMut(f32, &str),
) -> anyhow::Result<SplashRuntimeInfo> {
    if let Some(existing) = resolve_splash(Some(paths)) {
        return Ok(existing);
    }
    let _guard = install_lock().lock().await;
    // Re-check inside the lock in case a concurrent warmup/install already finished.
    if let Some(existing) = resolve_splash(Some(paths)) {
        return Ok(existing);
    }
    download_and_activate_splash(paths, false, on_progress)
        .await?
        .context("Splash installation returned no runtime")
}

/// Updates the app-managed Splash build when a newer release exists on GitHub.
/// Never downloads Splash if the user has not already installed the managed Splash runtime.
pub async fn update_splash_if_installed(paths: &Paths) -> anyhow::Result<Option<String>> {
    if !is_supported_platform() || managed_splash(paths).is_none() {
        return Ok(None);
    }
    let _guard = install_lock().lock().await;
    if managed_splash(paths).is_none() {
        return Ok(None);
    }
    Ok(download_and_activate_splash(paths, true, |_, _| {})
        .await?
        .and_then(|info| info.version))
}

/// Returns `true` when Splash supports a model-specific 4-bit KV cache format for `arch`
/// (`--kv-format nvfp4` on Qwen4-35B-A3B since Splash 1.8.0, `--kv-format q4_gs32_zpf16` on
/// Muse Glimmer 1.5 since Splash 1.9.1).
pub fn supports_4bit_kv(arch: &str) -> bool {
    let lower = arch.to_ascii_lowercase();
    lower.contains("qwen4") || lower.contains("muse-glimmer") || lower.contains("muse_glimmer") || lower.contains("museglimmer")
}

/// Returns `true` when Splash's 4-bit KV format keeps sliding-window (`kv_fixed_bytes`) layers
/// in BF16 while quantizing only the full-attention layers (`q4_gs32_zpf16` on Muse Glimmer 1.5).
pub fn q4_kv_keeps_fixed_bf16(arch: &str) -> bool {
    let lower = arch.to_ascii_lowercase();
    lower.contains("muse-glimmer") || lower.contains("muse_glimmer") || lower.contains("museglimmer")
}

/// Maps Agent Superviser's `(arch, KvType)` to Splash's `--kv-format` value.
pub fn kv_format_for_arch(arch: &str, kv: KvType) -> &'static str {
    let lower = arch.to_ascii_lowercase();
    match kv {
        KvType::F16 => "bf16",
        KvType::Q8 | KvType::Q8K4V => "int8",
        KvType::Q4 => {
            if lower.contains("qwen4") {
                "nvfp4"
            } else if lower.contains("muse-glimmer")
                || lower.contains("muse_glimmer")
                || lower.contains("museglimmer")
            {
                "q4_gs32_zpf16"
            } else {
                "int8"
            }
        }
    }
}

/// Returns `true` when Splash's startup error looks like an unrecognized CLI option
/// (e.g. an older Splash binary on `PATH` that does not yet accept `--strict-thinking` or `--gpu-share`).
pub fn looks_like_unknown_flag(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains("unrecognized arguments")
        || lower.contains("unknown option")
        || lower.contains("unknown flag")
        || lower.contains("unexpected argument")
        || lower.contains("no such option")
}

/// Extracts a suggested maximum token context from a Splash 1.9.2+ memory-plan refusal log
/// (e.g. `"largest context that fits: 196608"` or `"fits up to 128K"`), if present.
pub fn parse_max_context_hint(text: &str) -> Option<u64> {
    let lower = text.to_ascii_lowercase();
    for marker in [
        "largest that fits",
        "most it holds",
        "fits up to",
        "max context",
        "maximum context",
        "--max-context ",
    ] {
        let Some(pos) = lower.rfind(marker) else {
            continue;
        };
        let tail = &lower[pos + marker.len()..];
        let window = &tail[..tail.len().min(64)];
        for raw_tok in window.split(|c: char| !c.is_ascii_alphanumeric() && c != ',' && c != '_') {
            let tok = raw_tok.replace([',', '_'], "");
            if tok.is_empty() {
                continue;
            }
            let parsed = if let Some(num) = tok.strip_suffix('k') {
                num.parse::<u64>().ok().map(|n| n.saturating_mul(1024))
            } else if let Some(num) = tok.strip_suffix('m') {
                num.parse::<u64>().ok().map(|n| n.saturating_mul(1_048_576))
            } else {
                tok.parse::<u64>().ok()
            };
            if let Some(tokens) = parsed
                && (crate::catalog::MIN_CONTEXT..=1_048_576).contains(&tokens)
            {
                return Some(tokens);
            }
        }
    }
    None
}

#[derive(Debug, Clone)]
pub struct SplashServerConfig {
    pub binary: PathBuf,
    /// `OWNER/REPO` string passed to `--model` (required by Splash CLI in `OWNER/REPO` format).
    pub model_repo: String,
    /// Model architecture (e.g. `"qwen4exp"`, `"muse-glimmer"`), used to pick 4-bit `--kv-format`.
    pub arch: String,
    /// Local path to the GGUF entry file or MLX model directory (`--model-dir`).
    pub model_dir: PathBuf,
    /// Local path to the DFlash 2 draft directory (`--draft-model`).
    pub draft_dir: PathBuf,
    /// Optional local GGUF vision projector (`--mmproj`).
    pub mmproj_path: Option<PathBuf>,
    /// Model alias accepted and announced by the API (`--served-model-name`, `--announce-served-name`).
    pub alias: String,
    /// Context limit in tokens (`--max-context`).
    pub context: u64,
    /// Metal memory ceiling in bytes (`--max-memory`).
    pub max_memory: u64,
    pub port: u16,
    /// File holding the ephemeral per-launch API key (read and passed via `SPLASH_API_KEY` env var).
    pub api_key_file: PathBuf,
    pub log_file: PathBuf,
    /// Writable directory for `SPLASH_DATA_DIR` (prepared model links & metadata).
    pub data_dir: PathBuf,
    /// Optional persistent SSD prefix-cache folder (`--persistent-cache --cache-dir`).
    /// When `None`, passes `--max-cache-disk 0`.
    pub cache_dir: Option<PathBuf>,
    pub sampling: Option<Sampling>,
    pub reasoning_budget: Option<u32>,
    pub kv: KvType,
    /// Pass `--strict-thinking auto` (Splash 1.8.1+) to prevent tool-enabled agent turns from
    /// ending prematurely on an EOS token inside an open thinking block.
    pub strict_thinking: bool,
    /// Optional GPU duty-cycle percentage (`50..=100`, Splash 1.8.1+ `--gpu-share`) for Thermal Mode.
    /// `None` or `Some(100)` uses Splash's default full GPU share.
    pub gpu_share: Option<u8>,
}

fn format_model_id_arg(repo: &str) -> String {
    let trimmed = repo.trim();
    if trimmed.contains('/') && !trimmed.starts_with('/') && !trimmed.ends_with('/') {
        trimmed.to_string()
    } else {
        let slug = trimmed.trim_matches('/');
        if slug.is_empty() {
            "local/model".to_string()
        } else {
            format!("local/{slug}")
        }
    }
}

fn format_memory_arg(bytes: u64) -> String {
    let mib = (bytes >> 20).max(1024);
    format!("{mib}M")
}

/// Builds the command-line arguments passed to `splash serve`.
/// Never places the API key on argv (it is delivered via `SPLASH_API_KEY`).
pub fn args(config: &SplashServerConfig) -> Vec<String> {
    let mut args = vec![
        "serve".into(),
        "--model".into(),
        format_model_id_arg(&config.model_repo),
        "--model-dir".into(),
        config.model_dir.display().to_string(),
        "--draft-model".into(),
        config.draft_dir.display().to_string(),
        "--served-model-name".into(),
        config.alias.clone(),
        "--announce-served-name".into(),
        "--host".into(),
        "127.0.0.1".into(),
        "--port".into(),
        config.port.to_string(),
        "--max-context".into(),
        config.context.to_string(),
        "--max-memory".into(),
        format_memory_arg(config.max_memory),
        "--no-webui".into(),
        "--idle-release".into(),
        "off".into(),
        "--offline".into(),
    ];

    if let Some(mmproj) = &config.mmproj_path {
        args.extend(["--mmproj".into(), mmproj.display().to_string()]);
    } else if config
        .model_dir
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("gguf"))
    {
        args.push("--language-only".into());
    }

    args.extend([
        "--kv-format".into(),
        kv_format_for_arch(&config.arch, config.kv).into(),
    ]);

    if config.strict_thinking {
        args.extend(["--strict-thinking".into(), "auto".into()]);
    }

    if let Some(share) = config.gpu_share.filter(|&p| p < 100) {
        args.extend(["--gpu-share".into(), share.clamp(50, 100).to_string()]);
    }

    if let Some(cache_dir) = &config.cache_dir {
        args.extend([
            "--persistent-cache".into(),
            "--cache-dir".into(),
            cache_dir.display().to_string(),
        ]);
    } else {
        args.extend(["--max-cache-disk".into(), "0".into()]);
    }

    if let Some(budget) = config.reasoning_budget {
        args.extend(["--thinking-token-budget".into(), budget.to_string()]);
    }

    if let Some(s) = config.sampling {
        args.extend([
            "--sampling-default".into(),
            format!("temperature={}", s.temperature),
            "--sampling-default".into(),
            format!("top_p={}", s.top_p),
            "--sampling-default".into(),
            format!("top_k={}", s.top_k),
        ]);
        if s.presence_penalty != 0.0 {
            args.extend([
                "--sampling-default".into(),
                format!("presence_penalty={}", s.presence_penalty),
            ]);
        }
    }

    args
}

/// Estimates `splash serve` startup progress from its log output.
pub fn parse_load_progress(log: &str) -> LoadProgress {
    let mut fraction: f32 = 0.05;
    let mut stage = "Starting Splash…".to_string();

    let lower = log.to_ascii_lowercase();
    if lower.contains("preparing") || lower.contains("model-check") {
        fraction = fraction.max(0.14);
        stage = "Preparing Splash model…".into();
    }
    if lower.contains("loading") || lower.contains("tokenizer") || lower.contains("weights") {
        fraction = fraction.max(0.35);
        stage = "Loading weights into Metal…".into();
    }
    if lower.contains("calibrat") && (lower.contains("neural engine") || lower.contains("ane")) {
        fraction = fraction.max(0.42);
        stage = "Calibrating Neural Engine prefill…".into();
    }
    if lower.contains("compil") && (lower.contains("shader") || lower.contains("kernel") || lower.contains("pipeline")) {
        fraction = fraction.max(0.46);
        stage = "Compiling Metal kernels (first launch after update)…".into();
    }

    // Parse Splash's `Warming up · 3 of 11 steps` progress lines.
    for line in log.lines().rev() {
        if let Some(idx) = line.to_ascii_lowercase().find("warming up") {
            let tail = &line[idx..];
            let nums: Vec<u32> = tail
                .split(|c: char| !c.is_ascii_digit())
                .filter(|s| !s.is_empty())
                .filter_map(|s| s.parse::<u32>().ok())
                .collect();
            if nums.len() >= 2 && nums[1] > 0 {
                let done = nums[0].min(nums[1]);
                let total = nums[1];
                let warm_frac = 0.50 + (done as f32 / total as f32) * 0.42;
                fraction = fraction.max(warm_frac);
                stage = format!("Warming up GPU pipelines ({done}/{total})…");
            } else {
                fraction = fraction.max(0.55);
                stage = "Warming up GPU pipelines…".into();
            }
            break;
        }
    }

    if lower.contains("\nready") || lower.starts_with("ready") || lower.contains("listening on") {
        fraction = fraction.max(0.95);
        stage = "Finishing startup…".into();
    }

    LoadProgress {
        fraction: fraction.clamp(0.0, 0.99),
        stage,
    }
}

pub struct SplashServer {
    child: tokio::process::Child,
    pgid: Option<u32>,
    stopped: bool,
    pub port: u16,
    pub alias: String,
    pub context: u64,
    api_key: Option<String>,
    _ephemeral_key_file: Option<crate::secrets::EphemeralKeyFile>,
    client: reqwest::Client,
    log_file: PathBuf,
}

impl Drop for SplashServer {
    fn drop(&mut self) {
        if !self.stopped && self.child.id().is_some() {
            kill_process_group_sync(self.pgid);
        }
    }
}

impl SplashServer {
    pub async fn start(config: SplashServerConfig) -> anyhow::Result<Self> {
        if let Some(parent) = config.log_file.parent() {
            crate::paths::private_dir(parent)?;
        }
        crate::paths::private_dir(&config.data_dir)?;
        if let Some(cache_dir) = &config.cache_dir {
            crate::paths::private_dir(cache_dir)?;
        }

        let api_key = std::fs::read_to_string(&config.api_key_file)
            .with_context(|| {
                format!(
                    "reading Splash upstream API key file {}",
                    config.api_key_file.display()
                )
            })?
            .trim()
            .to_string();
        anyhow::ensure!(
            !api_key.is_empty(),
            "Splash upstream API key file {} is empty; refusing to start unauthenticated",
            config.api_key_file.display()
        );

        let log = {
            let mut opts = std::fs::OpenOptions::new();
            opts.create(true).write(true).truncate(true);
            #[cfg(unix)]
            std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
            opts.open(&config.log_file)?
        };

        let mut cmd = tokio::process::Command::new(&config.binary);
        cmd.args(args(&config))
            .env("SPLASH_API_KEY", &api_key)
            .env("SPLASH_DATA_DIR", &config.data_dir)
            .env("HF_HUB_OFFLINE", "1")
            .env("PYTHONDONTWRITEBYTECODE", "1")
            .stdin(Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log)
            .kill_on_drop(true);
        #[cfg(unix)]
        cmd.process_group(0);

        let child = cmd
            .spawn()
            .with_context(|| format!("starting {}", config.binary.display()))?;
        let pgid = child.id();

        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .context("building loopback HTTP client for Splash")?;

        Ok(Self {
            child,
            pgid,
            stopped: false,
            port: config.port,
            alias: config.alias,
            context: config.context,
            api_key: Some(api_key),
            _ephemeral_key_file: None,
            client,
            log_file: config.log_file,
        })
    }

    pub fn with_ephemeral_key_file(mut self, key_file: crate::secrets::EphemeralKeyFile) -> Self {
        self.api_key = Some(key_file.key().to_string());
        self._ephemeral_key_file = Some(key_file);
        self
    }

    pub fn api_key(&self) -> Option<&str> {
        self.api_key.as_deref()
    }

    pub fn base_url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    pub fn pid(&self) -> Option<u32> {
        self.child.id()
    }

    pub fn is_running(&mut self) -> bool {
        match self.child.try_wait() {
            Ok(None) => true,
            Ok(Some(_)) => {
                kill_process_group_sync(self.pgid);
                self.pgid = None;
                self.stopped = true;
                false
            }
            Err(_) => false,
        }
    }

    pub async fn stop(&mut self) {
        stop_child_group(&mut self.child, self.pgid).await;
        self.stopped = true;
        self.pgid = None;
    }

    /// Updates Splash's live GPU duty-cycle share (`50..=100%`) via `POST /v1/gpu-share`
    /// (Splash 1.8.1+), allowing Thermal Mode changes to take effect immediately without restarting.
    pub async fn set_gpu_share(&self, percent: u8) -> anyhow::Result<()> {
        let clamped = percent.clamp(50, 100);
        let url = format!("{}/v1/gpu-share", self.base_url());
        let mut req = self
            .client
            .post(&url)
            .timeout(Duration::from_secs(6))
            .json(&serde_json::json!({ "percent": clamped }));
        if let Some(key) = &self.api_key {
            req = req.bearer_auth(key);
        }
        let resp = req.send().await.context("calling Splash POST /v1/gpu-share")?;
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            bail!("Splash POST /v1/gpu-share returned {status}: {}", body.trim());
        }
        Ok(())
    }

    /// Waits until Splash reports ready (`GET /ready` returns 200) or exits.
    pub async fn wait_ready_with_progress(
        &mut self,
        timeout: Duration,
        mut on_progress: impl FnMut(LoadProgress),
    ) -> anyhow::Result<()> {
        let ready_url = format!("{}/ready", self.base_url());
        let start = Instant::now();
        let mut last_frac: f32 = -1.0;
        let mut last_stage = String::new();
        loop {
            if let Some(status) = self.child.try_wait()? {
                kill_process_group_sync(self.pgid);
                self.pgid = None;
                self.stopped = true;
                if let Some(snippet) = crate::runtime::format_log_tail_snippet(&self.log_file) {
                    bail!("Splash exited while loading ({status}):\n{snippet}");
                }
                bail!("Splash exited while loading ({status})");
            }
            if port_owned_by_child(self.port, self.child.id(), self.pgid).await
                && let Ok(resp) = self
                    .client
                    .get(&ready_url)
                    .timeout(Duration::from_secs(2))
                    .send()
                    .await
                && resp.status().is_success()
            {
                return Ok(());
            }
            if let Ok(log) = read_log_tail(&self.log_file, 128 * 1024) {
                let mut progress = parse_load_progress(&log);
                if progress.fraction < last_frac {
                    progress.fraction = last_frac;
                }
                if (progress.fraction - last_frac) >= 0.01 || progress.stage != last_stage {
                    last_frac = progress.fraction;
                    last_stage = progress.stage.clone();
                    on_progress(progress);
                }
            }
            if start.elapsed() > timeout {
                if let Some(snippet) = crate::runtime::format_log_tail_snippet(&self.log_file) {
                    bail!(
                        "Splash did not finish loading within {}s:\n{snippet}",
                        timeout.as_secs()
                    );
                }
                bail!(
                    "Splash did not finish loading within {}s",
                    timeout.as_secs()
                );
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_m3_plus_and_macos_26_4_plus() {
        assert_eq!(parse_apple_silicon_gen("Apple M1 Max"), Some(1));
        assert_eq!(parse_apple_silicon_gen("Apple M2 Pro"), Some(2));
        assert_eq!(parse_apple_silicon_gen("Apple M3"), Some(3));
        assert_eq!(parse_apple_silicon_gen("Apple M4 Max"), Some(4));
        assert_eq!(parse_apple_silicon_gen("Apple M5 Pro"), Some(5));
        assert_eq!(parse_apple_silicon_gen("Intel(R) Core(TM) i9-9980HK"), None);

        assert_eq!(parse_macos_version("26.4"), Some((26, 4)));
        assert_eq!(parse_macos_version("26.4.1"), Some((26, 4)));
        assert_eq!(parse_macos_version("27.0"), Some((27, 0)));
        assert_eq!(parse_macos_version("15.3.2"), Some((15, 3)));

        assert!(!is_supported_hardware("Apple M2 Max", "26.4"));
        assert!(!is_supported_hardware("Apple M3 Pro", "26.3.1"));
        assert!(!is_supported_hardware("Apple M4", "15.5"));
        assert!(is_supported_hardware("Apple M3", "26.4"));
        assert!(is_supported_hardware("Apple M5 Pro", "26.4.1"));
        assert!(is_supported_hardware("Apple M4 Max", "27.0"));
    }

    #[test]
    fn selects_highest_verified_macos_splash_release() {
        let json = r#"[
          {
            "tag_name": "1.9.0",
            "draft": true,
            "prerelease": false,
            "assets": [
              {"name": "splash-1.9.0-arm64-macos26.tar.gz", "browser_download_url": "https://github.com/incoai/splash/releases/download/1.9.0/splash-1.9.0-arm64-macos26.tar.gz", "digest": "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}
            ]
          },
          {
            "tag_name": "1.7.8",
            "draft": false,
            "prerelease": false,
            "assets": [
              {"name": "splash-1.7.8-arm64-macos26.tar.gz", "browser_download_url": "https://github.com/incoai/splash/releases/download/1.7.8/splash-1.7.8-arm64-macos26.tar.gz", "digest": "sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"}
            ]
          },
          {
            "tag_name": "1.8.0",
            "draft": false,
            "prerelease": false,
            "assets": [
              {"name": "Splash-1.8.0.dmg", "browser_download_url": "https://github.com/incoai/splash/releases/download/1.8.0/Splash-1.8.0.dmg", "digest": "sha256:cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc"},
              {"name": "splash-1.8.0-arm64-macos26.tar.gz", "browser_download_url": "https://github.com/incoai/splash/releases/download/1.8.0/splash-1.8.0-arm64-macos26.tar.gz", "digest": "sha256:b7c16546f663a8ba40270951248db0ee7c72ec482f644fa574cac30e80a9255a"}
            ]
          },
          {
            "tag_name": "9.9.9",
            "draft": false,
            "prerelease": false,
            "assets": [
              {"name": "splash-9.9.9-arm64-macos26.tar.gz", "browser_download_url": "https://evil.invalid/splash.tar.gz", "digest": "sha256:dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd"}
            ]
          },
          {
            "tag_name": "9.9.8",
            "draft": false,
            "prerelease": false,
            "assets": [
              {"name": "splash-9.9.8-arm64-macos26.tar.gz", "browser_download_url": "https://github.com/incoai/splash/releases/download/9.9.8/splash-9.9.8-arm64-macos26.tar.gz"}
            ]
          }
        ]"#;
        let releases: Vec<GitHubRelease> = serde_json::from_str(json).unwrap();
        let picked = select_latest_splash_release(&releases).unwrap();
        assert_eq!(picked.tag, "1.8.0");
        assert_eq!(picked.name, "splash-1.8.0-arm64-macos26.tar.gz");
        assert_eq!(
            picked.sha256,
            "b7c16546f663a8ba40270951248db0ee7c72ec482f644fa574cac30e80a9255a"
        );
    }

    #[test]
    fn builds_offline_authenticated_serve_args_without_api_key_in_argv() {
        let cfg = SplashServerConfig {
            binary: "/app/splash".into(),
            model_repo: "unsloth/Qwen4-35B-A3B-GGUF".into(),
            arch: "qwen4exp".into(),
            model_dir: "/models/qwen4/Qwen4-35B-A3B-UD-Q4_K_M-00001-of-00002.gguf".into(),
            draft_dir: "/models/qwen4/draft".into(),
            mmproj_path: None,
            alias: "qwen4-35b-a3b-splash".into(),
            context: 65_536,
            max_memory: 24 * (1u64 << 30),
            port: 9123,
            api_key_file: "/keys/key".into(),
            log_file: "/logs/splash.log".into(),
            data_dir: "/data/splash-data".into(),
            cache_dir: Some("/cache/splash/qwen4".into()),
            sampling: Some(Sampling {
                temperature: 1.0,
                top_p: 0.95,
                top_k: 20,
                min_p: 0.0,
                presence_penalty: 0.0,
                repeat_penalty: 1.0,
            }),
            reasoning_budget: Some(16384),
            kv: KvType::Q8,
            strict_thinking: true,
            gpu_share: None,
        };
        let argv = args(&cfg);
        assert_eq!(argv[0], "serve");
        assert!(!argv.iter().any(|a| a == "--api-key"));
        assert!(argv.windows(2).any(|w| w == ["--model", "unsloth/Qwen4-35B-A3B-GGUF"]));
        assert!(argv.windows(2).any(|w| w == ["--served-model-name", "qwen4-35b-a3b-splash"]));
        assert!(argv.iter().any(|a| a == "--announce-served-name"));
        assert!(argv.iter().any(|a| a == "--no-webui"));
        assert!(argv.iter().any(|a| a == "--offline"));
        assert!(argv.iter().any(|a| a == "--language-only"));
        assert!(argv.windows(2).any(|w| w == ["--idle-release", "off"]));
        assert!(argv.windows(2).any(|w| w == ["--kv-format", "int8"]));
        assert!(argv.windows(2).any(|w| w == ["--strict-thinking", "auto"]));
        assert!(!argv.iter().any(|a| a == "--gpu-share"));
        assert!(argv.windows(2).any(|w| w == ["--persistent-cache", "--cache-dir"]));
        assert!(argv.windows(2).any(|w| w == ["--thinking-token-budget", "16384"]));
        assert!(argv.windows(2).any(|w| w == ["--sampling-default", "temperature=1"]));

        let qwen4_q4 = args(&SplashServerConfig {
            kv: KvType::Q4,
            gpu_share: Some(75),
            ..cfg.clone()
        });
        assert!(qwen4_q4.windows(2).any(|w| w == ["--kv-format", "nvfp4"]));
        assert!(qwen4_q4.windows(2).any(|w| w == ["--gpu-share", "75"]));

        let muse_q4 = args(&SplashServerConfig {
            arch: "muse-glimmer".into(),
            kv: KvType::Q4,
            gpu_share: Some(30),
            strict_thinking: false,
            ..cfg.clone()
        });
        assert!(muse_q4.windows(2).any(|w| w == ["--kv-format", "q4_gs32_zpf16"]));
        assert!(muse_q4.windows(2).any(|w| w == ["--gpu-share", "50"]));
        assert!(!muse_q4.iter().any(|a| a == "--strict-thinking"));

        let with_mmproj = args(&SplashServerConfig {
            mmproj_path: Some("/models/qwen4/mmproj-BF16.gguf".into()),
            cache_dir: None,
            kv: KvType::F16,
            ..cfg
        });
        assert!(!with_mmproj.iter().any(|a| a == "--language-only"));
        assert!(with_mmproj.windows(2).any(|w| w == ["--mmproj", "/models/qwen4/mmproj-BF16.gguf"]));
        assert!(with_mmproj.windows(2).any(|w| w == ["--kv-format", "bf16"]));
        assert!(with_mmproj.windows(2).any(|w| w == ["--max-cache-disk", "0"]));
    }

    #[test]
    fn maps_splash_4bit_kv_formats_and_parses_context_hints() {
        assert!(supports_4bit_kv("qwen4exp"));
        assert!(supports_4bit_kv("muse-glimmer"));
        assert!(supports_4bit_kv("muse_glimmer_text"));
        assert!(!supports_4bit_kv("qwen35"));
        assert!(q4_kv_keeps_fixed_bf16("muse-glimmer"));
        assert!(!q4_kv_keeps_fixed_bf16("qwen4exp"));

        assert_eq!(kv_format_for_arch("qwen4exp", KvType::Q4), "nvfp4");
        assert_eq!(kv_format_for_arch("muse-glimmer", KvType::Q4), "q4_gs32_zpf16");
        assert_eq!(kv_format_for_arch("qwen35", KvType::Q4), "int8");

        assert!(looks_like_unknown_flag("splash serve: error: unrecognized arguments: --gpu-share 75"));
        assert!(!looks_like_unknown_flag("not enough free memory to start"));

        assert_eq!(
            parse_max_context_hint("memory plan failed: largest that fits is 196,608 tokens"),
            Some(196_608)
        );
        assert_eq!(
            parse_max_context_hint("pass --max-context 128K or smaller"),
            Some(131_072)
        );
        assert_eq!(parse_max_context_hint("generic crash"), None);
    }

    #[test]
    fn parses_splash_warmup_progress() {
        let p0 = parse_load_progress("");
        assert!(p0.fraction < 0.1);
        let p1 = parse_load_progress("Preparing model...\nLoading weights...\n");
        assert!(p1.fraction >= 0.35);
        let p2 = parse_load_progress("Warming up · 6 of 12 steps\n");
        assert!(p2.fraction >= 0.70);
        assert!(p2.stage.contains("6/12"));
        let p3 = parse_load_progress("Warming up · 12 of 12 steps\nReady\n");
        assert!(p3.fraction >= 0.95);
    }

    #[test]
    fn safe_splash_tag_rejects_whitespace_and_symlink_check_enforces_src_root() {
        assert!(is_safe_splash_tag("v1.8.0"));
        assert!(!is_safe_splash_tag("v1.8.0 "));
        assert!(!is_safe_splash_tag(" v1.8.0"));

        #[cfg(unix)]
        {
            let tmp = std::env::temp_dir().join(format!(
                "superviser-splash-symlink-test-{}",
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            let nested = tmp.join("a").join("b").join("splash");
            std::fs::create_dir_all(&nested).unwrap();
            std::fs::write(tmp.join("outside.txt"), "secret").unwrap();
            std::os::unix::fs::symlink("../../../outside.txt", nested.join("escape")).unwrap();
            let canon_src = std::fs::canonicalize(&nested).unwrap();
            assert!(
                verify_no_escaping_symlinks(&canon_src, &canon_src).is_err(),
                "symlink escaping canon_src must be rejected even when inside outer extract dir"
            );
            let _ = std::fs::remove_dir_all(&tmp);
        }
    }

    #[test]
    fn prune_old_splash_versions_handles_mixed_version_and_non_version_dirs_without_panic() {
        let tmp = std::env::temp_dir().join(format!(
            "superviser-splash-prune-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        for name in ["v3.0.0", "2.0", "v1.0", "backup", "notes", "zzz"] {
            std::fs::create_dir_all(tmp.join(name)).unwrap();
        }
        prune_old_splash_versions(&tmp, "v3.0.0");
        assert!(tmp.join("v3.0.0").exists(), "active version must stay");
        assert!(tmp.join("2.0").exists(), "newest previous version must be kept");
        assert!(!tmp.join("v1.0").exists(), "older version should be pruned");
        assert!(!tmp.join("backup").exists(), "non-version dir should be pruned");
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
