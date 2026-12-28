//! Apple Silicon MoEShift (`davide-troiani/moeshift`) SSD-streaming
//! MoE runtime support: platform eligibility checks (Apple Silicon M1+ on macOS), runtime
//! resolution & on-demand build/install, pure-Rust GGUF routed-expert extraction (`layer_NNN.bin`
//! + `manifest.json`), and supervised local `moeshift --worker` server lifecycle behind the guard.

use std::collections::{BTreeMap, HashMap};
use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::catalog::{KvType, Sampling};
use crate::paths::{self, Paths};
use crate::runtime::{
    LoadProgress, kill_process_group_sync, port_owned_by_child, read_log_tail, stop_child_group,
};

/// Overrides where the `moeshift` executable is found.
pub const BINARY_ENV: &str = "SUPERVISER_MOESHIFT_SERVER";

/// Folder inside the macOS `.app` bundle (`Contents/Resources/moeshift/moeshift`).
const BUNDLED_FOLDER: &str = "moeshift";

const RELEASES_API: &str = "https://api.github.com/repos/davide-troiani/moeshift/releases?per_page=10";
const ARCHIVE_PREFIX: &str = "https://github.com/davide-troiani/moeshift/archive/refs/tags/";
const DOWNLOAD_PREFIX: &str = "https://github.com/davide-troiani/moeshift/releases/download/";
const SIDECARS_JSON: &str = include_str!("../../../app-gpui/sidecars.json");

/// Default resident memory footprint estimate (bytes) for Qwen4-35B-A3B UD-Q4_K_M on MoEShift
/// with selective weight mapping (`no-mmap: false`), 256-slot shared prefill bank, and
/// 12+3+6 decode expert slots (~4.3 GiB base + ~0.64 GiB compute overhead + ~0.83 GiB Q8 64k KV
/// ≈ ~5.75 GiB total).
pub const DEFAULT_RESIDENT_BYTES: u64 = 4_600_000_000;

/// Extra disk space kept free beyond the extracted experts so extraction never fills the SSD.
const EXTRACT_SPARE_DISK: u64 = 1 << 30;

/// Human-readable reason shown if MoEShift is queried on unsupported hardware or OS.
pub fn unsupported_reason() -> &'static str {
    "Requires an Apple Silicon Mac (M1 or newer) running macOS with Metal."
}

/// Returns true when this machine can run MoEShift (Apple Silicon macOS), or when the user
/// explicitly configured [`BINARY_ENV`].
pub fn is_supported_platform() -> bool {
    if std::env::var_os(BINARY_ENV).is_some_and(|v| !v.is_empty()) {
        return true;
    }
    cfg!(all(target_os = "macos", target_arch = "aarch64"))
}

/// Resolved `moeshift` executable along with its detected version and source.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MoeshiftRuntimeInfo {
    pub path: PathBuf,
    pub version: Option<String>,
    pub source: String,
}

/// Status of the MoEShift runtime reported to Settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum MoeshiftRuntimeStatus {
    Ready {
        version: Option<String>,
        source: String,
    },
    NotInstalled,
    UnsupportedPlatform {
        reason: String,
    },
}

use crate::managed::{self, StagingDirGuard, is_safe_asset_name, read_version_file};

/// Parses a MoEShift tag/version such as `"v0.1.0-alpha.11"`, `"0.1.0-alpha.11"`, `"v0.2.0"`, or
/// `"MoEShift 0.1.0-alpha.11"` into `(major, minor, patch, pre_rank, pre_num)` for ordering.
/// Stable releases (`pre_rank = 3`) sort above pre-releases (`alpha = 0`, `beta = 1`, `rc = 2`).
pub fn parse_moeshift_version(raw: &str) -> Option<(u64, u64, u64, u8, u64)> {
    let trimmed = raw
        .trim()
        .strip_prefix("MoEShift")
        .or_else(|| raw.trim().strip_prefix("moeshift"))
        .unwrap_or(raw.trim())
        .trim();
    let trimmed = trimmed.strip_prefix(['v', 'V']).unwrap_or(trimmed);
    let (core, pre) = match trimmed.split_once('-') {
        Some((c, p)) => (c, Some(p)),
        None => (trimmed, None),
    };
    let mut nums = core.split('.');
    let major = nums.next()?.parse::<u64>().ok()?;
    let minor = nums.next().unwrap_or("0").parse::<u64>().ok()?;
    let patch = nums.next().unwrap_or("0").parse::<u64>().ok()?;
    if nums.next().is_some() {
        return None;
    }
    let (pre_rank, pre_num) = match pre {
        None => (3u8, 0u64),
        Some(p) => {
            let lower = p.to_ascii_lowercase();
            let (rank, rest) = if let Some(r) = lower.strip_prefix("alpha") {
                (0u8, r)
            } else if let Some(r) = lower.strip_prefix("beta") {
                (1u8, r)
            } else {
                (2u8, lower.strip_prefix("rc")?)
            };
            let rest = rest.trim_start_matches(['.', '-']);
            let num = if rest.is_empty() {
                0
            } else {
                let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
                digits.parse::<u64>().ok()?
            };
            (rank, num)
        }
    };
    Some((major, minor, patch, pre_rank, pre_num))
}

pub fn is_newer_moeshift_version(candidate: &str, current: &str) -> bool {
    match (
        parse_moeshift_version(candidate),
        parse_moeshift_version(current),
    ) {
        (Some(a), Some(b)) => a > b,
        (Some(_), None) => true,
        _ => false,
    }
}

fn is_safe_moeshift_tag(tag: &str) -> bool {
    if tag != tag.trim() || tag.is_empty() {
        return false;
    }
    if tag.contains('/') || tag.contains('\\') || tag.contains("..") || tag.contains('\0') {
        return false;
    }
    parse_moeshift_version(tag).is_some()
}

/// Locates the bundled `moeshift` inside `Contents/Resources/moeshift/moeshift` (or beside
/// the executable in dev), along with its `VERSION` tag when present.
pub fn bundled_moeshift() -> Option<(PathBuf, Option<String>)> {
    let path = crate::paths::bundled_in(BUNDLED_FOLDER, "moeshift")?;
    let version = path.parent().and_then(read_version_file);
    Some((path, version))
}

/// Locates the app-managed MoEShift build in `<data>/moeshift/<tag>/moeshift` pointed to by
/// `<data>/moeshift/current`.
pub fn managed_moeshift(paths: &Paths) -> Option<(PathBuf, String)> {
    let root = paths.managed_moeshift_dir();
    let tag = std::fs::read_to_string(root.join("current"))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| is_safe_moeshift_tag(s))?;
    let dir = root.join(&tag);
    let bin = dir.join("moeshift");
    if !bin.is_file() {
        return None;
    }
    let version = read_version_file(&dir).unwrap_or(tag);
    Some((bin, version))
}

fn pick_newer_moeshift(
    managed: Option<(PathBuf, String)>,
    bundled: Option<(PathBuf, Option<String>)>,
) -> Option<MoeshiftRuntimeInfo> {
    match (managed, bundled) {
        (Some((m_path, m_ver)), Some((b_path, b_ver))) => {
            let prefer_managed = b_ver
                .as_deref()
                .is_none_or(|bv| is_newer_moeshift_version(&m_ver, bv));
            if prefer_managed {
                Some(MoeshiftRuntimeInfo {
                    path: m_path,
                    version: Some(m_ver),
                    source: "managed".into(),
                })
            } else {
                Some(MoeshiftRuntimeInfo {
                    path: b_path,
                    version: b_ver,
                    source: "bundled".into(),
                })
            }
        }
        (Some((m_path, m_ver)), None) => Some(MoeshiftRuntimeInfo {
            path: m_path,
            version: Some(m_ver),
            source: "managed".into(),
        }),
        (None, Some((b_path, b_ver))) => Some(MoeshiftRuntimeInfo {
            path: b_path,
            version: b_ver,
            source: "bundled".into(),
        }),
        (None, None) => None,
    }
}

/// Resolves the active `moeshift` executable, preferring:
/// 1. [`BINARY_ENV`] (`SUPERVISER_MOESHIFT_SERVER`)
/// 2. The newer of the app-managed build (`<data>/moeshift/current`) and bundled build
/// 3. System `PATH` (e.g. Homebrew `davide-troiani/moeshift/moeshift`)
pub fn resolve_moeshift(paths: Option<&Paths>) -> Option<MoeshiftRuntimeInfo> {
    if let Some(path) = std::env::var_os(BINARY_ENV).filter(|v| !v.is_empty()) {
        return Some(MoeshiftRuntimeInfo {
            path: PathBuf::from(path),
            version: None,
            source: BINARY_ENV.into(),
        });
    }
    let managed = paths.and_then(managed_moeshift);
    let bundled = bundled_moeshift();
    if let Some(info) = pick_newer_moeshift(managed, bundled) {
        return Some(info);
    }
    crate::paths::find_program("moeshift").map(|path| {
        let version = path.parent().and_then(read_version_file);
        MoeshiftRuntimeInfo {
            path,
            version,
            source: "system PATH".into(),
        }
    })
}

pub fn runtime_status(paths: &Paths) -> MoeshiftRuntimeStatus {
    if !is_supported_platform() {
        return MoeshiftRuntimeStatus::UnsupportedPlatform {
            reason: unsupported_reason().into(),
        };
    }
    match resolve_moeshift(Some(paths)) {
        Some(info) => MoeshiftRuntimeStatus::Ready {
            version: info.version,
            source: info.source,
        },
        None => MoeshiftRuntimeStatus::NotInstalled,
    }
}

static MOESHIFT_REMOVE_GEN: AtomicU64 = AtomicU64::new(0);

fn moeshift_activation_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

fn install_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

/// Removes the app-managed MoEShift runtime (`<data>/moeshift`). Returns `true` if removed.
pub fn remove_managed_runtime(paths: &Paths) -> anyhow::Result<bool> {
    let _guard = moeshift_activation_lock()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    MOESHIFT_REMOVE_GEN.fetch_add(1, Ordering::AcqRel);
    let dir = paths.managed_moeshift_dir();
    if dir.exists() {
        std::fs::remove_dir_all(&dir)
            .with_context(|| format!("removing {}", dir.display()))?;
        return Ok(true);
    }
    Ok(false)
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

#[derive(Debug, Clone, PartialEq, Eq)]
struct MoeshiftRelease {
    tag: String,
    tarball_url: String,
    sha256: String,
}

fn parse_sha256_hex(raw: &str) -> Option<String> {
    let hex = raw.trim().to_ascii_lowercase();
    (hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit())).then_some(hex)
}

fn parse_asset_sha256(digest: Option<&str>) -> Option<String> {
    digest
        .and_then(|d| d.strip_prefix("sha256:"))
        .and_then(parse_sha256_hex)
}

/// Returns the pinned `(tag, url, sha256)` entry for Apple Silicon MoEShift from `sidecars.json`.
fn pinned_moeshift_source() -> Option<(String, String, String)> {
    let json: serde_json::Value = serde_json::from_str(SIDECARS_JSON).ok()?;
    let entry = json.get("moeshift")?;
    let target = entry.get("aarch64-apple-darwin")?;
    let tag = target
        .get("version")
        .or_else(|| entry.get("version"))
        .and_then(|v| v.as_str())?
        .trim()
        .to_string();
    if !is_safe_moeshift_tag(&tag) {
        return None;
    }
    let url = target.get("url")?.as_str()?.trim().to_string();
    let expected_archive = format!("{ARCHIVE_PREFIX}{tag}.tar.gz");
    if url != expected_archive && !crate::app_update::is_trusted_url(&url, DOWNLOAD_PREFIX) {
        return None;
    }
    let sha256 = parse_sha256_hex(target.get("sha256")?.as_str()?)?;
    Some((tag, url, sha256))
}

fn verify_moeshift_archive_sha256(
    tag: &str,
    expected_sha: &str,
    actual_sha: &str,
) -> anyhow::Result<()> {
    let expected = parse_sha256_hex(expected_sha)
        .context("refusing to build MoEShift archive without a valid SHA-256 digest")?;
    let actual = parse_sha256_hex(actual_sha)
        .context("computed MoEShift archive SHA-256 digest was invalid")?;
    if actual != expected {
        bail!("SHA-256 mismatch for MoEShift {tag}: expected {expected}, got {actual}");
    }
    Ok(())
}

fn is_likely_prebuilt_binary_archive(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    [
        "-macos", "_macos", "-darwin", "_darwin", "-arm64", "_arm64", "-aarch64", "_aarch64",
        "-x86_64", "_x86_64", "-x64", "_x64", "-bin", "_bin", "-linux", "_linux", "-win", "_win",
    ]
    .iter()
    .any(|marker| lower.contains(marker))
}

fn select_latest_moeshift_release(releases: &[GitHubRelease]) -> Option<MoeshiftRelease> {
    let pinned = pinned_moeshift_source();
    let mut best: Option<MoeshiftRelease> = None;
    for r in releases {
        if r.draft || !is_safe_moeshift_tag(&r.tag_name) {
            continue;
        }
        let verified = r
            .assets
            .iter()
            .find_map(|a| {
                if !is_safe_asset_name(&a.name)
                    || !a.name.ends_with(".tar.gz")
                    || is_likely_prebuilt_binary_archive(&a.name)
                {
                    return None;
                }
                let expected_url = format!("{DOWNLOAD_PREFIX}{}/{}", r.tag_name, a.name);
                if a.browser_download_url != expected_url {
                    return None;
                }
                let sha256 = parse_asset_sha256(a.digest.as_deref())?;
                Some((a.browser_download_url.clone(), sha256))
            })
            .or_else(|| {
                pinned
                    .as_ref()
                    .filter(|(pinned_tag, _, _)| pinned_tag == &r.tag_name)
                    .map(|(_, url, sha256)| (url.clone(), sha256.clone()))
            });
        let Some((tarball_url, sha256)) = verified else {
            continue;
        };
        let candidate = MoeshiftRelease {
            tag: r.tag_name.clone(),
            tarball_url,
            sha256,
        };
        if best
            .as_ref()
            .is_none_or(|cur| is_newer_moeshift_version(&candidate.tag, &cur.tag))
        {
            best = Some(candidate);
        }
    }
    best
}

fn prune_old_moeshift_versions(managed_root: &Path, active_tag: &str) {
    managed::prune_old_version_dirs(managed_root, active_tag, 1, |a, b| {
        let av = parse_moeshift_version(a);
        let bv = parse_moeshift_version(b);
        match (av, bv) {
            (Some(x), Some(y)) => y.cmp(&x),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => b.cmp(a),
        }
    });
}

fn find_extracted_source_root(root: &Path) -> Option<PathBuf> {
    if root.join("CMakeLists.txt").is_file() && root.join("moeshift-version.txt").is_file() {
        return Some(root.to_path_buf());
    }
    for entry in std::fs::read_dir(root).ok()?.flatten() {
        let path = entry.path();
        if path.is_dir()
            && path.join("CMakeLists.txt").is_file()
            && path.join("moeshift-version.txt").is_file()
        {
            return Some(path);
        }
    }
    None
}

async fn download_and_build_moeshift(
    paths: &Paths,
    only_if_newer: bool,
    mut on_progress: impl FnMut(f32, &str),
) -> anyhow::Result<Option<MoeshiftRuntimeInfo>> {
    if !is_supported_platform() {
        bail!("{}", unsupported_reason());
    }
    if std::env::var_os(BINARY_ENV).is_some_and(|v| !v.is_empty()) {
        return Ok(None);
    }

    on_progress(0.03, "Checking latest MoEShift release…");

    let client = crate::app_update::build_trusted_updater_http_client(
        Duration::from_secs(600),
        false,
    )
    .context("building HTTP client for MoEShift download")?;

    let releases: Vec<GitHubRelease> = client
        .get(RELEASES_API)
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
        .context("fetching MoEShift releases from GitHub")?
        .error_for_status()
        .context("GitHub MoEShift releases API returned an error")?
        .json()
        .await
        .context("parsing GitHub MoEShift releases response")?;

    let latest = select_latest_moeshift_release(&releases)
        .or_else(|| {
            pinned_moeshift_source().map(|(tag, tarball_url, sha256)| MoeshiftRelease {
                tag,
                tarball_url,
                sha256,
            })
        })
        .context("no SHA-256 verified MoEShift release found on GitHub")?;

    if only_if_newer
        && let Some((_, local_ver)) = managed_moeshift(paths)
        && !is_newer_moeshift_version(&latest.tag, &local_ver)
    {
        tracing::debug!(
            "MoEShift is up to date (local {local_ver}, latest {})",
            latest.tag
        );
        return Ok(None);
    }

    // Prefer compiling the single static Metal binary via CMake + Apple Clang when available
    // (produces an isolated binary in `<data>/moeshift/<tag>/moeshift` with no external deps).
    let cmake = paths::find_program("cmake");
    let clangxx = paths::find_program("clang++");
    if cmake.is_none() || clangxx.is_none() {
        bail!(
            "MoEShift needs CMake and Xcode Command Line Tools to build automatically (`xcode-select --install` and `brew install cmake`), or point {BINARY_ENV} at an existing moeshift binary."
        );
    }
    let cmake = cmake.unwrap();

    on_progress(0.08, &format!("Downloading MoEShift {} source…", latest.tag));
    let managed_root = paths.managed_moeshift_dir();
    let start_remove_gen = MOESHIFT_REMOVE_GEN.load(Ordering::Acquire);
    let _ = tokio::fs::create_dir_all(&paths.cache).await;
    let nonce_hex = crate::managed::random_nonce_hex(6)?;

    let tmp_root = paths.cache.join(format!("moeshift-update-{nonce_hex}"));
    tokio::fs::create_dir_all(&tmp_root).await?;
    let _tmp_guard = StagingDirGuard::new(tmp_root.clone());

    let archive_path = tmp_root.join(format!("moeshift-{}.tar.gz", latest.tag));
    let resp = client
        .get(&latest.tarball_url)
        .send()
        .await
        .with_context(|| format!("downloading {}", latest.tarball_url))?
        .error_for_status()
        .with_context(|| format!("download failed for {}", latest.tarball_url))?;

    const MAX_SOURCE_ARCHIVE_BYTES: u64 = 256 * 1024 * 1024;
    if let Some(len) = resp.content_length()
        && len > MAX_SOURCE_ARCHIVE_BYTES
    {
        bail!(
            "MoEShift source archive declared size ({len} bytes) exceeds maximum allowed size ({} MiB)",
            MAX_SOURCE_ARCHIVE_BYTES / (1024 * 1024)
        );
    }
    let mut downloaded: u64 = 0;
    let mut hasher = Sha256::new();
    let mut file = tokio::fs::File::create(&archive_path)
        .await
        .context("creating MoEShift archive file")?;
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.context("reading MoEShift source chunk")?;
        downloaded = downloaded.saturating_add(chunk.len() as u64);
        if downloaded > MAX_SOURCE_ARCHIVE_BYTES {
            bail!("MoEShift source archive exceeded maximum allowed size");
        }
        hasher.update(&chunk);
        tokio::io::AsyncWriteExt::write_all(&mut file, &chunk).await?;
    }
    tokio::io::AsyncWriteExt::flush(&mut file).await?;
    drop(file);
    let actual_sha = hex::encode(hasher.finalize());
    on_progress(0.20, "Verifying MoEShift checksum…");
    verify_moeshift_archive_sha256(&latest.tag, &latest.sha256, &actual_sha)?;

    on_progress(0.22, "Extracting MoEShift source…");
    let extract_dir = tmp_root.join("src");
    tokio::fs::create_dir_all(&extract_dir).await?;
    let tar = tokio::process::Command::new("/usr/bin/tar")
        .args(["-xzf"])
        .arg(&archive_path)
        .arg("-C")
        .arg(&extract_dir)
        .kill_on_drop(true)
        .output()
        .await
        .context("extracting MoEShift source archive")?;
    if !tar.status.success() {
        bail!(
            "tar failed extracting MoEShift: {}",
            String::from_utf8_lossy(&tar.stderr).trim()
        );
    }

    let extract_dir_for_verify = extract_dir.clone();
    let src_root = tokio::task::spawn_blocking(move || -> anyhow::Result<PathBuf> {
        let canon_extract = std::fs::canonicalize(&extract_dir_for_verify)
            .context("canonicalizing MoEShift extraction directory")?;
        let src_root = find_extracted_source_root(&extract_dir_for_verify)
            .context("downloaded MoEShift archive did not contain CMakeLists.txt")?;
        let canon_src = std::fs::canonicalize(&src_root)
            .context("canonicalizing MoEShift source root")?;
        anyhow::ensure!(
            canon_src.starts_with(&canon_extract),
            "extracted MoEShift source root escapes extraction directory"
        );
        crate::basalt::verify_no_escaping_symlinks(&canon_src, &canon_src)?;
        Ok(canon_src)
    })
    .await
    .context("verifying MoEShift extraction task panicked")??;
    let build_dir = tmp_root.join("build");

    on_progress(0.32, "Configuring MoEShift Metal build…");
    let build_path = crate::sandbox::seatbelt::login_path();
    let cfg_out = tokio::process::Command::new(&cmake)
        .args([
            "-S",
            &src_root.display().to_string(),
            "-B",
            &build_dir.display().to_string(),
            "-DCMAKE_BUILD_TYPE=Release",
            "-DBUILD_SHARED_LIBS=OFF",
            "-DGGML_METAL=ON",
            "-DGGML_METAL_EMBED_LIBRARY=ON",
            "-DGGML_NATIVE=OFF",
            "-DLLAMA_OPENSSL=OFF",
            "-DLLAMA_BUILD_UI=OFF",
            "-DLLAMA_BUILD_APP=OFF",
            "-DLLAMA_BUILD_EXAMPLES=OFF",
            "-DLLAMA_BUILD_TESTS=OFF",
        ])
        .env("PATH", &build_path)
        .kill_on_drop(true)
        .output()
        .await
        .context("configuring MoEShift CMake build")?;
    if !cfg_out.status.success() {
        bail!(
            "CMake configure failed for MoEShift:\n{}",
            String::from_utf8_lossy(&cfg_out.stderr).trim()
        );
    }

    on_progress(0.45, &format!("Building MoEShift {} (first time only)…", latest.tag));
    let jobs = std::thread::available_parallelism()
        .map(|n| n.get().clamp(1, 16))
        .unwrap_or(4);
    let build_out = tokio::process::Command::new(&cmake)
        .args([
            "--build",
            &build_dir.display().to_string(),
            "--target",
            "moeshift",
            "--parallel",
            &jobs.to_string(),
        ])
        .env("PATH", &build_path)
        .kill_on_drop(true)
        .output()
        .await
        .context("building MoEShift binary")?;
    if !build_out.status.success() {
        bail!(
            "MoEShift build failed:\n{}",
            String::from_utf8_lossy(&build_out.stderr).trim()
        );
    }

    let built_bin = [
        build_dir.join("bin").join("moeshift"),
        build_dir.join("tools").join("server").join("moeshift"),
    ]
    .into_iter()
    .find(|p| p.is_file())
    .context("built MoEShift binary was not found in build output")?;

    on_progress(0.90, "Verifying MoEShift binary…");
    let check = tokio::time::timeout(
        Duration::from_secs(15),
        tokio::process::Command::new(&built_bin)
            .arg("--version")
            .env_clear()
            .kill_on_drop(true)
            .output(),
    )
    .await
    .context("timed out verifying built moeshift --version")?
    .context("failed executing built moeshift --version")?;
    if !check.status.success() {
        bail!(
            "built moeshift --version failed ({}): {}",
            check.status,
            String::from_utf8_lossy(&check.stderr).trim()
        );
    }

    on_progress(0.95, "Activating MoEShift runtime…");
    let tag_for_swap = latest.tag.clone();
    let managed_root_for_swap = managed_root.clone();
    let license_src = src_root.join("LICENSE");
    let final_bin = tokio::task::spawn_blocking(move || -> anyhow::Result<Option<PathBuf>> {
        let _act_guard = moeshift_activation_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if MOESHIFT_REMOVE_GEN.load(Ordering::Acquire) != start_remove_gen {
            tracing::info!(
                "skipping MoEShift {tag_for_swap} activation because runtime was removed during build"
            );
            return Ok(None);
        }
        std::fs::create_dir_all(&managed_root_for_swap)?;
        let staging_dir = managed_root_for_swap.join(format!(".staging-{nonce_hex}"));
        let mut staging_guard = StagingDirGuard::new(staging_dir.clone());
        std::fs::create_dir_all(&staging_dir)?;
        let staged_bin = staging_dir.join("moeshift");
        std::fs::copy(&built_bin, &staged_bin)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&staged_bin, std::fs::Permissions::from_mode(0o755));
        }
        if license_src.is_file() {
            let _ = std::fs::copy(&license_src, staging_dir.join("LICENSE"));
        }
        std::fs::write(staging_dir.join("VERSION"), format!("{tag_for_swap}\n"))?;

        let dest_dir = crate::updates::swap_versioned_dir_and_activate(
            &managed_root_for_swap,
            &staging_dir,
            &tag_for_swap,
            &nonce_hex,
            "activating MoEShift release",
        )?;
        staging_guard.disarm();
        prune_old_moeshift_versions(&managed_root_for_swap, &tag_for_swap);
        Ok(Some(dest_dir.join("moeshift")))
    })
    .await
    .context("activating MoEShift task panicked")??;

    let Some(final_bin) = final_bin else {
        return Ok(None);
    };
    tracing::info!("activated MoEShift {}", latest.tag);
    Ok(Some(MoeshiftRuntimeInfo {
        path: final_bin,
        version: Some(latest.tag),
        source: "managed".into(),
    }))
}

/// Ensures MoEShift is installed (resolving bundled/managed/PATH first, then building/installing on demand).
pub async fn install_managed_runtime_with_progress(
    paths: &Paths,
    on_progress: impl FnMut(f32, &str),
) -> anyhow::Result<MoeshiftRuntimeInfo> {
    if let Some(existing) = resolve_moeshift(Some(paths)) {
        return Ok(existing);
    }
    let _guard = install_lock().lock().await;
    if let Some(existing) = resolve_moeshift(Some(paths)) {
        return Ok(existing);
    }
    download_and_build_moeshift(paths, false, on_progress)
        .await?
        .context("MoEShift installation returned no runtime")
}

/// Updates the app-managed MoEShift build when a newer release exists on GitHub.
/// Never installs MoEShift if the user has not already installed the managed MoEShift runtime.
pub async fn update_moeshift_if_installed(paths: &Paths) -> anyhow::Result<Option<String>> {
    if !is_supported_platform() || managed_moeshift(paths).is_none() {
        return Ok(None);
    }
    let _guard = install_lock().lock().await;
    if managed_moeshift(paths).is_none() {
        return Ok(None);
    }
    Ok(download_and_build_moeshift(paths, true, |_, _| {})
        .await?
        .and_then(|info| info.version))
}

// ============================================================================
// Pure-Rust GGUF Routed Expert Extraction & Verification (MoEShift format v1)
// ============================================================================

const QK_K: u64 = 256;

/// Maps a GGUF `ggml_type` numeric ID to `(ggml_name, block_size, type_size_bytes)` matching
/// `gguf-py/gguf/constants.py` (`GGMLQuantizationType` & `GGML_QUANT_SIZES`).
fn ggml_type_info(type_id: u32) -> Option<(&'static str, u64, u64)> {
    Some(match type_id {
        0 => ("F32", 1, 4),
        1 => ("F16", 1, 2),
        2 => ("Q4_0", 32, 2 + 16),
        3 => ("Q4_1", 32, 2 + 2 + 16),
        6 => ("Q5_0", 32, 2 + 4 + 16),
        7 => ("Q5_1", 32, 2 + 2 + 4 + 16),
        8 => ("Q8_0", 32, 2 + 32),
        9 => ("Q8_1", 32, 2 + 2 + 32),
        10 => ("Q2_K", QK_K, 2 + 2 + QK_K / 16 + QK_K / 4),
        11 => ("Q3_K", QK_K, 2 + QK_K / 4 + QK_K / 8 + 12),
        12 => ("Q4_K", QK_K, 2 + 2 + QK_K / 2 + 12),
        13 => ("Q5_K", QK_K, 2 + 2 + QK_K / 2 + QK_K / 8 + 12),
        14 => ("Q6_K", QK_K, 2 + QK_K / 2 + QK_K / 4 + QK_K / 16),
        15 => ("Q8_K", QK_K, 4 + QK_K + QK_K / 8),
        16 => ("IQ2_XXS", QK_K, 2 + QK_K / 4),
        17 => ("IQ2_XS", QK_K, 2 + QK_K / 4 + QK_K / 32),
        18 => ("IQ3_XXS", QK_K, 2 + QK_K / 4 + QK_K / 8),
        19 => ("IQ1_S", QK_K, 2 + QK_K / 8 + QK_K / 16),
        20 => ("IQ4_NL", 32, 2 + 16),
        21 => ("IQ3_S", QK_K, 2 + QK_K / 4 + QK_K / 8 + QK_K / 32 + 4),
        22 => ("IQ2_S", QK_K, 2 + QK_K / 4 + QK_K / 16),
        23 => ("IQ4_XS", QK_K, 2 + 2 + QK_K / 2 + QK_K / 64),
        24 => ("I8", 1, 1),
        25 => ("I16", 1, 2),
        26 => ("I32", 1, 4),
        27 => ("I64", 1, 8),
        28 => ("F64", 1, 8),
        29 => ("IQ1_M", QK_K, QK_K / 8 + QK_K / 16 + QK_K / 32),
        30 => ("BF16", 1, 2),
        34 => ("TQ1_0", QK_K, 2 + 4 * 13),
        35 => ("TQ2_0", QK_K, 2 + 64),
        39 => ("MXFP4", 32, 1 + 16),
        40 => ("NVFP4", 64, 4 + 32),
        41 => ("Q1_0", 128, 2 + 16),
        42 => ("Q2_0", 64, 18),
        _ => return None,
    })
}

fn family_order(family: &str) -> Option<u8> {
    Some(match family {
        "ffn_gate_exps" => 0,
        "ffn_up_exps" => 1,
        "ffn_down_exps" => 2,
        "ffn_gate_up_exps" => 3,
        _ => return None,
    })
}

fn parse_routed_tensor_name(name: &str) -> Option<(u32, &'static str)> {
    let rest = name.strip_prefix("blk.")?;
    let (layer_str, tail) = rest.split_once('.')?;
    let layer: u32 = layer_str.parse().ok()?;
    let family = tail.strip_suffix(".weight")?;
    let family_static = match family {
        "ffn_gate_exps" => "ffn_gate_exps",
        "ffn_up_exps" => "ffn_up_exps",
        "ffn_down_exps" => "ffn_down_exps",
        "ffn_gate_up_exps" => "ffn_gate_up_exps",
        _ => return None,
    };
    Some((layer, family_static))
}

struct GgufFileReader<R: Read + Seek> {
    inner: R,
    pos: u64,
}

impl<R: Read + Seek> GgufFileReader<R> {
    fn new(inner: R) -> Self {
        Self { inner, pos: 0 }
    }

    fn read_exact_bytes(&mut self, buf: &mut [u8]) -> anyhow::Result<()> {
        self.inner.read_exact(buf)?;
        self.pos = self.pos.saturating_add(buf.len() as u64);
        Ok(())
    }

    fn skip(&mut self, n: u64) -> anyhow::Result<()> {
        if n > 0 {
            self.inner.seek(SeekFrom::Current(
                i64::try_from(n).context("GGUF skip offset overflow")?,
            ))?;
            self.pos = self.pos.saturating_add(n);
        }
        Ok(())
    }

    fn u8(&mut self) -> anyhow::Result<u8> {
        let mut b = [0u8; 1];
        self.read_exact_bytes(&mut b)?;
        Ok(b[0])
    }

    fn u16(&mut self) -> anyhow::Result<u16> {
        let mut b = [0u8; 2];
        self.read_exact_bytes(&mut b)?;
        Ok(u16::from_le_bytes(b))
    }

    fn u32(&mut self) -> anyhow::Result<u32> {
        let mut b = [0u8; 4];
        self.read_exact_bytes(&mut b)?;
        Ok(u32::from_le_bytes(b))
    }

    fn u64(&mut self) -> anyhow::Result<u64> {
        let mut b = [0u8; 8];
        self.read_exact_bytes(&mut b)?;
        Ok(u64::from_le_bytes(b))
    }

    fn string(&mut self) -> anyhow::Result<String> {
        let len = self.u64()?;
        anyhow::ensure!(len <= 64 * 1024 * 1024, "GGUF string too large ({len} bytes)");
        let mut buf = vec![0u8; len as usize];
        self.read_exact_bytes(&mut buf)?;
        String::from_utf8(buf).context("GGUF string is not valid UTF-8")
    }

    fn skip_string(&mut self) -> anyhow::Result<()> {
        let len = self.u64()?;
        self.skip(len)
    }

    fn read_scalar_int(&mut self, kind: u32) -> anyhow::Result<Option<u64>> {
        Ok(match kind {
            0 => Some(u64::from(self.u8()?)),
            1 => Some((self.u8()? as i8).max(0) as u64),
            2 => Some(u64::from(self.u16()?)),
            3 => Some((self.u16()? as i16).max(0) as u64),
            4 => Some(u64::from(self.u32()?)),
            5 => Some((self.u32()? as i32).max(0) as u64),
            10 => Some(self.u64()?),
            11 => Some((self.u64()? as i64).max(0) as u64),
            _ => None,
        })
    }

    fn skip_value(&mut self, kind: u32) -> anyhow::Result<()> {
        match kind {
            0 | 1 | 7 => self.skip(1),
            2 | 3 => self.skip(2),
            4..=6 => self.skip(4),
            10..=12 => self.skip(8),
            8 => self.skip_string(),
            9 => {
                let elem = self.u32()?;
                let n = self.u64()?;
                if elem == 8 {
                    for _ in 0..n {
                        self.skip_string()?;
                    }
                    Ok(())
                } else {
                    let elem_size: u64 = match elem {
                        0 | 1 | 7 => 1,
                        2 | 3 => 2,
                        4..=6 => 4,
                        10..=12 => 8,
                        other => bail!("unsupported GGUF array element type {other}"),
                    };
                    let bytes = n
                        .checked_mul(elem_size)
                        .context("GGUF array byte length overflow")?;
                    self.skip(bytes)
                }
            }
            other => bail!("unsupported GGUF value type {other}"),
        }
    }
}

#[derive(Debug, Clone)]
struct ParsedGgufTensor {
    name: String,
    shape: Vec<u64>,
    type_id: u32,
    data_offset: u64,
    n_bytes: u64,
}

#[derive(Debug, Clone)]
struct ParsedGgufFile {
    arch: String,
    split_count: u32,
    expert_count: u32,
    expert_used_count: u32,
    tensors: Vec<ParsedGgufTensor>,
}

fn parse_gguf_tensors(path: &Path) -> anyhow::Result<ParsedGgufFile> {
    let file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let mut r = GgufFileReader::new(BufReader::with_capacity(256 * 1024, file));
    let mut magic = [0u8; 4];
    r.read_exact_bytes(&mut magic)?;
    anyhow::ensure!(&magic == b"GGUF", "{} is not a GGUF file", path.display());
    let version = r.u32()?;
    anyhow::ensure!(
        (2..=3).contains(&version),
        "unsupported GGUF version {version} in {}",
        path.display()
    );
    let tensor_count = r.u64()?;
    let kv_count = r.u64()?;

    let mut arch = String::new();
    let mut alignment: u64 = 32;
    let mut split_count: u32 = 1;
    let mut ints: HashMap<String, u64> = HashMap::new();

    for _ in 0..kv_count {
        let key = r.string()?;
        let kind = r.u32()?;
        if key == "general.architecture" && kind == 8 {
            arch = r.string()?;
        } else if key == "general.alignment" {
            if let Some(v) = r.read_scalar_int(kind)? {
                if v > 0 {
                    alignment = v;
                }
            } else {
                r.skip_value(kind)?;
            }
        } else if key == "split.count" {
            if let Some(v) = r.read_scalar_int(kind)? {
                split_count = u32::try_from(v).unwrap_or(1).max(1);
            } else {
                r.skip_value(kind)?;
            }
        } else if key.ends_with(".expert_count") || key.ends_with(".expert_used_count") {
            if let Some(v) = r.read_scalar_int(kind)? {
                ints.insert(key, v);
            } else {
                r.skip_value(kind)?;
            }
        } else {
            r.skip_value(kind)?;
        }
    }

    let mut raw_tensors = Vec::with_capacity(usize::try_from(tensor_count).unwrap_or(0).min(16_384));
    for _ in 0..tensor_count {
        let name = r.string()?;
        let n_dims = r.u32()?;
        anyhow::ensure!(n_dims <= 8, "tensor '{name}' has unexpected n_dims={n_dims}");
        let mut shape = Vec::with_capacity(n_dims as usize);
        for _ in 0..n_dims {
            shape.push(r.u64()?);
        }
        let type_id = r.u32()?;
        let rel_offset = r.u64()?;
        raw_tensors.push((name, shape, type_id, rel_offset));
    }

    let rem = r.pos % alignment;
    let data_section_offset = if rem == 0 {
        r.pos
    } else {
        r.pos
            .checked_add(alignment - rem)
            .context("GGUF data section offset overflow")?
    };

    let mut tensors = Vec::with_capacity(raw_tensors.len());
    for (name, shape, type_id, rel_offset) in raw_tensors {
        let Some((_, block_size, type_size)) = ggml_type_info(type_id) else {
            // Only routed expert tensors need exact byte sizes; skip unknown non-expert tensors.
            if parse_routed_tensor_name(&name).is_some() {
                bail!("unsupported ggml quantization type {type_id} for routed expert tensor '{name}'");
            }
            continue;
        };
        let n_elements = shape
            .iter()
            .try_fold(1u64, |acc, &d| acc.checked_mul(d))
            .with_context(|| format!("shape overflow for tensor '{name}'"))?;
        anyhow::ensure!(
            n_elements % block_size == 0,
            "tensor '{name}' element count {n_elements} is not divisible by block size {block_size}"
        );
        let n_bytes = (n_elements / block_size)
            .checked_mul(type_size)
            .with_context(|| format!("byte length overflow for tensor '{name}'"))?;
        let data_offset = data_section_offset
            .checked_add(rel_offset)
            .with_context(|| format!("data offset overflow for tensor '{name}'"))?;
        tensors.push(ParsedGgufTensor {
            name,
            shape,
            type_id,
            data_offset,
            n_bytes,
        });
    }

    let expert_count = ints
        .get(&format!("{arch}.expert_count"))
        .and_then(|&v| u32::try_from(v).ok())
        .unwrap_or(0);
    let expert_used_count = ints
        .get(&format!("{arch}.expert_used_count"))
        .and_then(|&v| u32::try_from(v).ok())
        .unwrap_or(0);

    Ok(ParsedGgufFile {
        arch,
        split_count,
        expert_count,
        expert_used_count,
        tensors,
    })
}

fn resolve_gguf_shards(entry_path: &Path) -> anyhow::Result<(ParsedGgufFile, Vec<PathBuf>)> {
    let first = parse_gguf_tensors(entry_path)?;
    if first.split_count <= 1 {
        return Ok((first, vec![entry_path.to_path_buf()]));
    }
    let name = entry_path
        .file_name()
        .and_then(|n| n.to_str())
        .context("GGUF entry file has no valid UTF-8 filename")?;
    let stem = name
        .strip_suffix(".gguf")
        .or_else(|| name.strip_suffix(".GGUF"))
        .context("GGUF entry file must end with .gguf")?;
    let suffix = &name[stem.len()..];
    let (prefix_and_idx, count_str) = stem
        .rsplit_once("-of-")
        .with_context(|| format!("cannot derive split shard names from '{name}'"))?;
    let (prefix, idx_str) = prefix_and_idx
        .rsplit_once('-')
        .with_context(|| format!("cannot derive split shard index from '{name}'"))?;
    let idx_width = idx_str.len();
    let count_width = count_str.len();
    let mut paths = Vec::with_capacity(first.split_count as usize);
    for i in 1..=first.split_count {
        let shard_name = format!(
            "{prefix}-{i:0idx_width$}-of-{:0count_width$}{suffix}",
            first.split_count
        );
        let shard_path = entry_path.with_file_name(shard_name);
        anyhow::ensure!(
            shard_path.is_file(),
            "missing GGUF shard {}",
            shard_path.display()
        );
        paths.push(shard_path);
    }
    Ok((first, paths))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ExpertManifest {
    schema_version: u32,
    experts_kind: String,
    layout: String,
    generated_at: String,
    source: ExpertManifestSource,
    model: ExpertManifestModel,
    entries: Vec<ExpertManifestEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ExpertManifestSource {
    model_files: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ExpertManifestModel {
    arch: String,
    expert_count: u32,
    expert_used_count: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ExpertManifestEntry {
    layer: u32,
    tensor_family: String,
    tensor_name: String,
    original_gguf_tensor_name: String,
    quant_type: String,
    block_size: u64,
    shape: Vec<u64>,
    exact_byte_length: u64,
    bytes_per_expert: u64,
    source_shard: String,
    source_shard_index: usize,
    source_offset: u64,
    repacked_file: String,
    repacked_offset: u64,
    expert_stride: u64,
}

struct CollectedExperts {
    shard_paths: Vec<PathBuf>,
    model: ExpertManifestModel,
    entries: Vec<ExpertManifestEntry>,
    total_bytes: u64,
}

/// Header-only summary of a local GGUF model's routed MoE expert tensors.
#[derive(Debug, Clone)]
pub struct InspectedGgufExperts {
    pub shard_paths: Vec<PathBuf>,
    pub arch: String,
    pub expert_count: u32,
    pub expert_used_count: u32,
    pub total_expert_bytes: u64,
}

/// Inspects `entry_path` (and all split shards) from GGUF headers only, validating that it is a
/// supported MoE GGUF and returning its shard paths and total routed-expert byte length.
pub fn inspect_gguf_experts(entry_path: &Path) -> anyhow::Result<InspectedGgufExperts> {
    let collected = collect_routed_experts(entry_path)?;
    Ok(InspectedGgufExperts {
        shard_paths: collected.shard_paths,
        arch: collected.model.arch,
        expert_count: collected.model.expert_count,
        expert_used_count: collected.model.expert_used_count,
        total_expert_bytes: collected.total_bytes,
    })
}

fn collect_routed_experts(entry_path: &Path) -> anyhow::Result<CollectedExperts> {
    let (first_parsed, shard_paths) = resolve_gguf_shards(entry_path)?;
    let mut parsed = Vec::with_capacity(shard_paths.len());
    parsed.push(first_parsed);
    for p in shard_paths.iter().skip(1) {
        parsed.push(parse_gguf_tensors(p)?);
    }
    let first = &parsed[0];
    anyhow::ensure!(
        first.expert_count > 0 && first.expert_used_count > 0,
        "GGUF {} does not declare MoE expert counts (arch={})",
        entry_path.display(),
        first.arch
    );
    let expert_count = u64::from(first.expert_count);
    let mut entries: Vec<ExpertManifestEntry> = Vec::new();
    let mut total_bytes: u64 = 0;

    for (shard_index, (path, file)) in shard_paths.iter().zip(parsed.iter()).enumerate() {
        for tensor in &file.tensors {
            let Some((layer, family)) = parse_routed_tensor_name(&tensor.name) else {
                continue;
            };
            anyhow::ensure!(
                tensor.shape.len() >= 3 && tensor.shape[2] == expert_count,
                "tensor '{}' has shape {:?}, expected expert axis 2 with {} experts",
                tensor.name,
                tensor.shape,
                expert_count
            );
            anyhow::ensure!(
                tensor.n_bytes % expert_count == 0,
                "tensor '{}' byte size {} is not divisible by expert count {}",
                tensor.name,
                tensor.n_bytes,
                expert_count
            );
            let (quant_name, block_size, _) = ggml_type_info(tensor.type_id)
                .with_context(|| format!("unknown quant type {} for '{}'", tensor.type_id, tensor.name))?;
            total_bytes = total_bytes.saturating_add(tensor.n_bytes);
            entries.push(ExpertManifestEntry {
                layer,
                tensor_family: family.to_string(),
                tensor_name: tensor.name.clone(),
                original_gguf_tensor_name: tensor.name.clone(),
                quant_type: quant_name.to_string(),
                block_size,
                shape: tensor.shape.clone(),
                exact_byte_length: tensor.n_bytes,
                bytes_per_expert: tensor.n_bytes / expert_count,
                source_shard: path.display().to_string(),
                source_shard_index: shard_index,
                source_offset: tensor.data_offset,
                repacked_file: String::new(),
                repacked_offset: 0,
                expert_stride: 0,
            });
        }
    }

    anyhow::ensure!(
        !entries.is_empty(),
        "no routed MoE expert tensors found in {}",
        entry_path.display()
    );
    entries.sort_by_key(|e| (e.layer, family_order(&e.tensor_family).unwrap_or(u8::MAX)));

    Ok(CollectedExperts {
        shard_paths,
        model: ExpertManifestModel {
            arch: first.arch.clone(),
            expert_count: first.expert_count,
            expert_used_count: first.expert_used_count,
        },
        entries,
        total_bytes,
    })
}

/// Checks whether `experts_dir/manifest.json` already exists, matches `model_entry_path`'s
/// routed expert tensor metadata, and has every `layer_NNN.bin` file present with at least
/// the required byte length.
pub fn experts_ready(model_entry_path: &Path, experts_dir: &Path) -> bool {
    let manifest_path = experts_dir.join("manifest.json");
    let Ok(raw) = std::fs::read_to_string(&manifest_path) else {
        return false;
    };
    let Ok(manifest) = serde_json::from_str::<ExpertManifest>(&raw) else {
        return false;
    };
    if manifest.schema_version != 1
        || manifest.experts_kind != "omni_moe_gguf"
        || manifest.layout != "layer_major_expert"
        || manifest.entries.is_empty()
    {
        return false;
    }
    let Ok(expected) = collect_routed_experts(model_entry_path) else {
        return false;
    };
    if manifest.model.expert_count != expected.model.expert_count
        || manifest.model.expert_used_count != expected.model.expert_used_count
        || manifest.entries.len() != expected.entries.len()
    {
        return false;
    }
    let expected_map: HashMap<&str, &ExpertManifestEntry> = expected
        .entries
        .iter()
        .map(|e| (e.tensor_name.as_str(), e))
        .collect();
    let n_expert = u64::from(manifest.model.expert_count);
    for entry in &manifest.entries {
        let Some(src) = expected_map.get(entry.tensor_name.as_str()) else {
            return false;
        };
        if entry.shape != src.shape
            || entry.quant_type != src.quant_type
            || entry.exact_byte_length != src.exact_byte_length
            || entry.bytes_per_expert != src.bytes_per_expert
            || entry.repacked_file.contains('/')
            || entry.repacked_file.contains('\\')
            || entry.repacked_file.contains("..")
        {
            return false;
        }
        let Some(family_end) = entry.repacked_offset.checked_add(entry.bytes_per_expert) else {
            return false;
        };
        if entry.expert_stride < family_end {
            return false;
        }
        let Some(required) = n_expert
            .saturating_sub(1)
            .checked_mul(entry.expert_stride)
            .and_then(|v| v.checked_add(family_end))
        else {
            return false;
        };
        let file_path = experts_dir.join(&entry.repacked_file);
        if !std::fs::metadata(&file_path).is_ok_and(|m| m.is_file() && m.len() >= required) {
            return false;
        }
    }
    true
}

/// Reads `(arch, expert_count, expert_used_count)` from a prepared `experts_dir/manifest.json`.
pub fn read_manifest_model_info(experts_dir: &Path) -> Option<(String, u32, u32)> {
    let raw = std::fs::read_to_string(experts_dir.join("manifest.json")).ok()?;
    let manifest = serde_json::from_str::<ExpertManifest>(&raw).ok()?;
    Some((
        manifest.model.arch,
        manifest.model.expert_count,
        manifest.model.expert_used_count,
    ))
}

/// Architecture-specific MoEShift runtime tuning derived from `experts_dir/manifest.json`,
/// matching upstream MoEShift `v0.1.0-alpha.13` presets (`configs/moeshift.json` and
/// `configs/nemochonk.json`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MoeshiftTuning {
    /// Enables selective weight mapping (`no-mmap: false`), supported on `qwen4exp` and
    /// `nemochonk` in MoEShift `v0.1.0-alpha.13+`.
    pub selective_mmap: bool,
    /// Shared prefill expert bank (`expert_count` clamped to `[128, 512]`).
    pub prefill_bank: u32,
    /// Predictive decode prefetch reads (`LLAMA_MOE_PREFETCH_READ`): `0` (demand reads) for
    /// `nemochonk`, `2` for Qwen / Inkling presets.
    pub prefetch_read: u32,
    /// Extra protected LRFU decode slots (`LLAMA_MOE_PROTECTED_SLOTS`): `24` for 512-expert
    /// `qwen4exp` (Flash Next), `6` otherwise.
    pub protected_slots: u32,
    /// CPU thread count (`10` for 512-expert `qwen4exp`, `8` otherwise).
    pub threads: u32,
}

/// Derives architecture-specific runtime tuning from a prepared `experts_dir/manifest.json`.
pub fn manifest_runtime_tuning(experts_dir: &Path) -> MoeshiftTuning {
    match read_manifest_model_info(experts_dir) {
        Some((arch, expert_count, _)) => {
            let prefill_bank = if expert_count > 0 {
                expert_count.clamp(128, 512)
            } else {
                256
            };
            let is_nemochonk = arch == "nemochonk";
            let is_large_qwen4 = arch == "qwen4exp" && expert_count >= 512;
            MoeshiftTuning {
                selective_mmap: (arch == "qwen4exp" && !is_large_qwen4) || is_nemochonk,
                prefill_bank,
                prefetch_read: if is_nemochonk { 0 } else { 2 },
                protected_slots: if is_large_qwen4 { 24 } else { 6 },
                threads: if is_large_qwen4 { 10 } else { 8 },
            }
        }
        None => MoeshiftTuning {
            selective_mmap: true,
            prefill_bank: 256,
            prefetch_read: 2,
            protected_slots: 6,
            threads: 8,
        },
    }
}

fn copy_exact_range(
    source: &mut File,
    output: &mut BufWriter<File>,
    offset: u64,
    size: u64,
    buf: &mut [u8],
    cancel: &AtomicBool,
    label: &str,
) -> anyhow::Result<()> {
    source.seek(SeekFrom::Start(offset))?;
    let mut remaining = size;
    while remaining > 0 {
        if cancel.load(Ordering::Relaxed) {
            bail!("expert preparation cancelled");
        }
        let chunk = usize::try_from(remaining.min(buf.len() as u64)).unwrap_or(buf.len());
        source
            .read_exact(&mut buf[..chunk])
            .with_context(|| format!("reading {label}"))?;
        output
            .write_all(&buf[..chunk])
            .with_context(|| format!("writing {label}"))?;
        remaining -= chunk as u64;
    }
    Ok(())
}

/// Extracts routed MoE expert tensors from `model_entry_path` into `experts_dir` (`layer_NNN.bin`
/// + `manifest.json`), compatible with MoEShift's `llama-moe-experts.cpp` loader.
///
/// Calls `on_layer(done_layers, total_layers)` after each layer completes. Safe to retry if
/// cancelled or interrupted: each layer file and `manifest.json` are written atomically.
pub fn extract_experts(
    model_entry_path: &Path,
    experts_dir: &Path,
    cancel: &AtomicBool,
    mut on_layer: impl FnMut(usize, usize),
) -> anyhow::Result<u64> {
    let collected = collect_routed_experts(model_entry_path)?;
    std::fs::create_dir_all(experts_dir)
        .with_context(|| format!("creating {}", experts_dir.display()))?;

    if let Some(free) = crate::installed::available_space(experts_dir) {
        let needed = collected.total_bytes.saturating_add(EXTRACT_SPARE_DISK);
        if needed > free {
            let gb = |b: u64| b as f64 / 1e9;
            bail!(
                "Not enough free SSD space to prepare MoEShift experts: needs {:.1} GB, and {:.1} GB is free",
                gb(needed),
                gb(free)
            );
        }
    }

    let mut by_layer: BTreeMap<u32, Vec<usize>> = BTreeMap::new();
    for (idx, entry) in collected.entries.iter().enumerate() {
        by_layer.entry(entry.layer).or_default().push(idx);
    }

    let mut entries = collected.entries;
    let total_layers = by_layer.len();
    let mut sources: Vec<File> = collected
        .shard_paths
        .iter()
        .map(|p| File::open(p).with_context(|| format!("opening {}", p.display())))
        .collect::<anyhow::Result<Vec<_>>>()?;

    let mut copy_buf = vec![0u8; 4 << 20];
    let n_expert = u64::from(collected.model.expert_count);

    for (done_idx, (&layer, indices)) in by_layer.iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            bail!("expert preparation cancelled");
        }
        let mut stride: u64 = 0;
        for &i in indices {
            stride = stride
                .checked_add(entries[i].bytes_per_expert)
                .context("expert stride overflow")?;
        }
        let repacked_file = format!("layer_{layer:03}.bin");
        let mut family_offset: u64 = 0;
        for &i in indices {
            entries[i].repacked_file = repacked_file.clone();
            entries[i].repacked_offset = family_offset;
            entries[i].expert_stride = stride;
            family_offset = family_offset
                .checked_add(entries[i].bytes_per_expert)
                .context("expert family offset overflow")?;
        }

        let final_path = experts_dir.join(&repacked_file);
        let mut tmp_nonce = [0u8; 8];
        let _ = getrandom::fill(&mut tmp_nonce);
        let tmp_path = experts_dir.join(format!(
            ".{repacked_file}.tmp.{}-{}",
            std::process::id(),
            hex::encode(tmp_nonce)
        ));
        let write_res: anyhow::Result<()> = (|| {
            let out_file = File::create(&tmp_path)
                .with_context(|| format!("creating {}", tmp_path.display()))?;
            let mut writer = BufWriter::with_capacity(4 << 20, out_file);
            for expert in 0..n_expert {
                for &i in indices {
                    let e = &entries[i];
                    let size = e.bytes_per_expert;
                    let src_off = expert
                        .checked_mul(size)
                        .and_then(|off| e.source_offset.checked_add(off))
                        .with_context(|| format!("source offset overflow for {}", e.tensor_name))?;
                    copy_exact_range(
                        &mut sources[e.source_shard_index],
                        &mut writer,
                        src_off,
                        size,
                        &mut copy_buf,
                        cancel,
                        &e.tensor_name,
                    )?;
                }
            }
            writer.flush()?;
            Ok(())
        })();
        if let Err(err) = write_res {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(err);
        }
        std::fs::rename(&tmp_path, &final_path).with_context(|| {
            format!("activating {}", final_path.display())
        })?;
        on_layer(done_idx + 1, total_layers);
    }

    let generated_at = time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_else(|_| "1970-01-01T00:00:00Z".into());
    let manifest = ExpertManifest {
        schema_version: 1,
        experts_kind: "omni_moe_gguf".into(),
        layout: "layer_major_expert".into(),
        generated_at,
        source: ExpertManifestSource {
            model_files: collected
                .shard_paths
                .iter()
                .map(|p| p.display().to_string())
                .collect(),
        },
        model: collected.model,
        entries,
    };
    let manifest_bytes = serde_json::to_vec_pretty(&manifest)?;
    let mut with_newline = manifest_bytes;
    with_newline.push(b'\n');
    paths::write_private(&experts_dir.join("manifest.json"), &with_newline)
        .context("writing MoEShift experts manifest.json")?;
    Ok(collected.total_bytes)
}

/// Ensures `experts_dir` is prepared and valid for `model_entry_path`, extracting experts on
/// a blocking thread with live progress callbacks if not already ready.
pub async fn ensure_experts_prepared(
    model_entry_path: PathBuf,
    experts_dir: PathBuf,
    cancel: Arc<AtomicBool>,
    mut on_progress: impl FnMut(usize, usize) + Send + 'static,
) -> anyhow::Result<bool> {
    let check_entry = model_entry_path.clone();
    let check_dir = experts_dir.clone();
    let already_ready = tokio::task::spawn_blocking(move || experts_ready(&check_entry, &check_dir))
        .await
        .context("checking MoEShift experts readiness")?;
    if already_ready {
        return Ok(false);
    }

    tokio::task::spawn_blocking(move || {
        extract_experts(&model_entry_path, &experts_dir, &cancel, |done, total| {
            on_progress(done, total);
        })
    })
    .await
    .context("MoEShift expert preparation task panicked")??;
    Ok(true)
}

// ============================================================================
// Supervised `moeshift --worker` Server Lifecycle
// ============================================================================

#[derive(Debug, Clone)]
pub struct MoeshiftServerConfig {
    pub binary: PathBuf,
    /// First GGUF shard (`--model`).
    pub model_path: PathBuf,
    /// Directory containing `manifest.json` and `layer_NNN.bin` (`--moe-experts`).
    pub experts_dir: PathBuf,
    /// Optional matching GGUF vision projector (`--mmproj`).
    pub mmproj_path: Option<PathBuf>,
    /// Model alias exposed on `/v1/models` and matched by the guard (`--alias`).
    pub alias: String,
    /// Context window in tokens (`--ctx-size`).
    pub context: u64,
    pub port: u16,
    /// Ephemeral per-launch API key file passed via `LLAMA_ARG_API_KEY_FILE` (never in argv).
    pub api_key_file: PathBuf,
    pub log_file: PathBuf,
    /// Bytes of RAM for saved prompt cache (`LLAMA_ARG_CACHE_RAM`, MiB).
    pub prompt_cache: u64,
    pub sampling: Option<Sampling>,
    pub kv: KvType,
    /// Enables selective weight mapping (`no-mmap: false` on Qwen4 and NemoChonk).
    pub selective_mmap: bool,
    /// Prefill shared expert bank size (`256` for Qwen4-35B-A3B, `512` for NemoChonk).
    pub prefill_bank: u32,
    /// Predictive decode prefetch reads (`LLAMA_MOE_PREFETCH_READ`: `0` for NemoChonk, `2` for Qwen4/Inkling).
    pub prefetch_read: u32,
    /// Extra protected LRFU decode slots (`6` default, `24` for Flash Next).
    pub protected_slots: u32,
    /// CPU thread count (`8` default, `10` for Flash Next).
    pub threads: u32,
}

/// Builds the command-line arguments passed to `moeshift --worker`.
/// Only passes options validated by `server-les.cpp`'s `moeshift_model_options` whitelist;
/// the API key is delivered via `LLAMA_ARG_API_KEY_FILE` and never appears on argv.
pub fn args(config: &MoeshiftServerConfig) -> Vec<String> {
    let mut args = vec![
        "--worker".into(),
        "--model".into(),
        config.model_path.display().to_string(),
        "--moe-experts".into(),
        config.experts_dir.display().to_string(),
        "--ctx-size".into(),
        config.context.to_string(),
        "--ctx-checkpoints".into(),
        "1".into(),
        "--prefill-max-tokens".into(),
        "3072".into(),
        "--moe-prefill-bank".into(),
        config.prefill_bank.to_string(),
        "--moe-decode-bank".into(),
        "0".into(),
        "--n-gpu-layers".into(),
        "99".into(),
        "--flash-attn".into(),
        "on".into(),
        "--cache-type-k".into(),
        config.kv.llama_k_name().into(),
        "--cache-type-v".into(),
        config.kv.llama_v_name().into(),
        "--threads".into(),
        config.threads.max(1).to_string(),
        "--alias".into(),
        config.alias.clone(),
        "--spec-type".into(),
        "none".into(),
        "--host".into(),
        "127.0.0.1".into(),
        "--port".into(),
        config.port.to_string(),
        "--timeout".into(),
        "600".into(),
    ];

    if !config.selective_mmap {
        args.push("--no-mmap".into());
    }

    if let Some(mmproj) = &config.mmproj_path {
        args.extend(["--mmproj".into(), mmproj.display().to_string()]);
    }

    args
}

/// Estimates `moeshift --worker` loading progress from its log output.
pub fn parse_load_progress(log: &str) -> LoadProgress {
    let mut progress = crate::runtime::parse_load_progress(log);
    if progress.stage == "Starting llama-server…" {
        progress.stage = "Starting MoEShift…".into();
    }
    if log.contains("moeshift: OpenAI-compatible API listening") {
        progress.fraction = progress.fraction.max(0.96);
        progress.stage = "Finishing startup…".into();
    }
    progress
}

pub struct MoeshiftServer {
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

impl Drop for MoeshiftServer {
    fn drop(&mut self) {
        if !self.stopped && self.child.id().is_some() {
            kill_process_group_sync(self.pgid);
        }
    }
}

impl MoeshiftServer {
    pub async fn start(config: MoeshiftServerConfig) -> anyhow::Result<Self> {
        if let Some(parent) = config.log_file.parent() {
            crate::paths::private_dir(parent)?;
        }

        let api_key = std::fs::read_to_string(&config.api_key_file)
            .with_context(|| {
                format!(
                    "reading MoEShift upstream API key file {}",
                    config.api_key_file.display()
                )
            })?
            .trim()
            .to_string();
        anyhow::ensure!(
            !api_key.is_empty(),
            "MoEShift upstream API key file {} is empty; refusing to start unauthenticated",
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
            // Authenticate `moeshift --worker` via llama.cpp's env-backed `--api-key-file` so
            // sandboxed agents cannot bypass the guard over localhost.
            .env("LLAMA_ARG_API_KEY_FILE", &config.api_key_file)
            .env(
                "LLAMA_ARG_CACHE_RAM",
                (config.prompt_cache >> 20).to_string(),
            )
            // MoEShift LES SSD-streaming tuning matching its official Qwen4 profile.
            .env("LLAMA_MOE_QUIET", "1")
            .env("LLAMA_GPU_KEEPALIVE", "1")
            .env("LLAMA_MOE_DECODE_WINDOW", "12")
            .env("LLAMA_MOE_LOOKAHEAD_PREFETCH", "1")
            .env("LLAMA_MOE_PREFETCH_READ", config.prefetch_read.to_string())
            .env("LLAMA_MOE_LOOKAHEAD_PREFETCH_DEPTH", "3")
            .env("LLAMA_MOE_PREFILL_PIPELINE", "1")
            .env("LLAMA_MOE_PROTECTED_SLOTS", config.protected_slots.to_string())
            .stdin(Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log)
            .kill_on_drop(true);

        if let Some(sampling) = config.sampling
            && sampling.top_k > 0
        {
            cmd.env("LLAMA_ARG_TOP_K", sampling.top_k.to_string());
        }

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
            .context("building loopback HTTP client for MoEShift")?;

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

    /// Waits until `moeshift --worker` reports healthy (`GET /health` returns 200) or exits.
    pub async fn wait_ready_with_progress(
        &mut self,
        timeout: Duration,
        mut on_progress: impl FnMut(LoadProgress),
    ) -> anyhow::Result<()> {
        let health_url = format!("{}/health", self.base_url());
        let start = Instant::now();
        let mut last_frac: f32 = -1.0;
        let mut last_stage = String::new();
        loop {
            if let Some(status) = self.child.try_wait()? {
                kill_process_group_sync(self.pgid);
                self.pgid = None;
                self.stopped = true;
                if let Some(snippet) = crate::runtime::format_log_tail_snippet(&self.log_file) {
                    bail!("MoEShift exited while loading ({status}):\n{snippet}");
                }
                bail!("MoEShift exited while loading ({status})");
            }
            if port_owned_by_child(self.port, self.child.id(), self.pgid).await
                && let Ok(resp) = self
                    .client
                    .get(&health_url)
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
                        "MoEShift did not finish loading within {}s:\n{snippet}",
                        timeout.as_secs()
                    );
                }
                bail!(
                    "MoEShift did not finish loading within {}s",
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
    fn parses_and_orders_moeshift_versions() {
        assert_eq!(parse_moeshift_version("v0.1.0-alpha.13"), Some((0, 1, 0, 0, 13)));
        assert_eq!(parse_moeshift_version("MoEShift 0.1.0-alpha.9"), Some((0, 1, 0, 0, 9)));
        assert_eq!(parse_moeshift_version("v0.1.0-beta.1"), Some((0, 1, 0, 1, 1)));
        assert_eq!(parse_moeshift_version("v0.1.0"), Some((0, 1, 0, 3, 0)));
        assert!(is_newer_moeshift_version("v0.1.0-alpha.13", "v0.1.0-alpha.12"));
        assert!(is_newer_moeshift_version("v0.1.0", "v0.1.0-alpha.13"));
        assert!(!is_newer_moeshift_version("v0.1.0-alpha.13", "v0.1.0-alpha.13"));
        assert!(is_safe_moeshift_tag("v0.1.0-alpha.13"));
        assert!(!is_safe_moeshift_tag("../v0.1.0"));
        assert!(!is_safe_moeshift_tag("v0.1.0 "));
    }

    #[test]
    fn selects_latest_non_draft_release_with_verified_sha256() {
        let sha_8 = "a".repeat(64);
        let sha_11 = "b".repeat(64);
        let sha_draft = "c".repeat(64);
        let releases = vec![
            GitHubRelease {
                tag_name: "v0.2.0".into(),
                draft: true,
                assets: vec![GitHubAsset {
                    name: "moeshift-v0.2.0.tar.gz".into(),
                    browser_download_url: format!("{DOWNLOAD_PREFIX}v0.2.0/moeshift-v0.2.0.tar.gz"),
                    digest: Some(format!("sha256:{sha_draft}")),
                }],
            },
            // Unverified release (no asset digest and not pinned in sidecars.json) must be skipped.
            GitHubRelease {
                tag_name: "v0.9.0".into(),
                draft: false,
                assets: vec![GitHubAsset {
                    name: "moeshift-v0.9.0.tar.gz".into(),
                    browser_download_url: format!("{DOWNLOAD_PREFIX}v0.9.0/moeshift-v0.9.0.tar.gz"),
                    digest: None,
                }],
            },
            // Untrusted host URL must be rejected even with a digest.
            GitHubRelease {
                tag_name: "v0.8.0".into(),
                draft: false,
                assets: vec![GitHubAsset {
                    name: "moeshift-v0.8.0.tar.gz".into(),
                    browser_download_url: "https://evil.invalid/moeshift-v0.8.0.tar.gz".into(),
                    digest: Some(format!("sha256:{sha_11}")),
                }],
            },
            GitHubRelease {
                tag_name: "v0.1.0-alpha.8".into(),
                draft: false,
                assets: vec![GitHubAsset {
                    name: "moeshift-v0.1.0-alpha.8.tar.gz".into(),
                    browser_download_url: format!(
                        "{DOWNLOAD_PREFIX}v0.1.0-alpha.8/moeshift-v0.1.0-alpha.8.tar.gz"
                    ),
                    digest: Some(format!("sha256:{sha_8}")),
                }],
            },
            GitHubRelease {
                tag_name: "v0.1.0-alpha.11".into(),
                draft: false,
                assets: vec![GitHubAsset {
                    name: "moeshift-v0.1.0-alpha.11.tar.gz".into(),
                    browser_download_url: format!(
                        "{DOWNLOAD_PREFIX}v0.1.0-alpha.11/moeshift-v0.1.0-alpha.11.tar.gz"
                    ),
                    digest: Some(format!("sha256:{sha_11}")),
                }],
            },
        ];
        let picked = select_latest_moeshift_release(&releases).unwrap();
        assert_eq!(picked.tag, "v0.1.0-alpha.11");
        assert_eq!(
            picked.tarball_url,
            "https://github.com/davide-troiani/moeshift/releases/download/v0.1.0-alpha.11/moeshift-v0.1.0-alpha.11.tar.gz"
        );
        assert_eq!(picked.sha256, sha_11);

        // Falls back to pinned SHA-256 from sidecars.json when matching tag has no uploaded assets.
        let (pinned_tag, pinned_url, pinned_sha) =
            pinned_moeshift_source().expect("sidecars.json must pin moeshift");
        let pinned_only = vec![GitHubRelease {
            tag_name: pinned_tag.clone(),
            draft: false,
            assets: vec![],
        }];
        let picked_pinned = select_latest_moeshift_release(&pinned_only).unwrap();
        assert_eq!(picked_pinned.tag, pinned_tag);
        assert_eq!(picked_pinned.tarball_url, pinned_url);
        assert_eq!(picked_pinned.sha256, pinned_sha);

        // Rejects releases when no digest is available at all.
        let unverified_only = vec![GitHubRelease {
            tag_name: "v9.9.9".into(),
            draft: false,
            assets: vec![],
        }];
        assert_eq!(select_latest_moeshift_release(&unverified_only), None);

        // Skips prebuilt platform binary tarballs when searching for a source archive.
        let binary_only = vec![GitHubRelease {
            tag_name: "v9.9.9".into(),
            draft: false,
            assets: vec![GitHubAsset {
                name: "moeshift-v9.9.9-macos-arm64.tar.gz".into(),
                browser_download_url: format!(
                    "{DOWNLOAD_PREFIX}v9.9.9/moeshift-v9.9.9-macos-arm64.tar.gz"
                ),
                digest: Some(format!("sha256:{sha_11}")),
            }],
        }];
        assert_eq!(select_latest_moeshift_release(&binary_only), None);
    }

    #[test]
    fn verify_moeshift_archive_sha256_rejects_missing_and_mismatched_digests() {
        let valid = "0123456789abcdef".repeat(4);
        let other = "fedcba9876543210".repeat(4);
        assert!(verify_moeshift_archive_sha256("v0.1.0", &valid, &valid).is_ok());
        assert!(verify_moeshift_archive_sha256("v0.1.0", &valid.to_uppercase(), &valid).is_ok());
        assert!(verify_moeshift_archive_sha256("v0.1.0", "", &valid).is_err());
        assert!(verify_moeshift_archive_sha256("v0.1.0", "not-hex", &valid).is_err());
        let err = verify_moeshift_archive_sha256("v0.1.0", &valid, &other)
            .expect_err("mismatched SHA-256 must fail");
        assert!(err.to_string().contains("SHA-256 mismatch"), "{err:#}");
    }

    #[test]
    fn builds_worker_args_matching_moeshift_whitelist_without_api_key() {
        let cfg = MoeshiftServerConfig {
            binary: "/app/moeshift".into(),
            model_path: "/models/qwen4/Qwen4-35B-A3B-UD-Q4_K_M-00001-of-00002.gguf".into(),
            experts_dir: "/models/qwen4/experts".into(),
            mmproj_path: None,
            alias: "qwen4-35b-a3b-moeshift".into(),
            context: 65_536,
            port: 9124,
            api_key_file: "/keys/key".into(),
            log_file: "/logs/moeshift.log".into(),
            prompt_cache: 1536 << 20,
            sampling: Some(Sampling {
                temperature: 1.0,
                top_p: 0.95,
                top_k: 20,
                min_p: 0.0,
                presence_penalty: 0.0,
                repeat_penalty: 1.0,
            }),
            kv: KvType::Q8,
            selective_mmap: true,
            prefill_bank: 256,
            prefetch_read: 2,
            protected_slots: 6,
            threads: 8,
        };
        let argv = args(&cfg);
        assert_eq!(argv[0], "--worker");
        assert!(!argv.iter().any(|a| a == "--api-key" || a == "--api-key-file"));
        assert!(!argv.iter().any(|a| a == "--no-mmap"));
        assert!(argv.windows(2).any(|w| w == ["--moe-experts", "/models/qwen4/experts"]));
        assert!(argv.windows(2).any(|w| w == ["--moe-prefill-bank", "256"]));
        assert!(argv.windows(2).any(|w| w == ["--moe-decode-bank", "0"]));
        assert!(argv.windows(2).any(|w| w == ["--cache-type-k", "q8_0"]));
        assert!(argv.windows(2).any(|w| w == ["--cache-type-v", "q8_0"]));
        assert!(argv.windows(2).any(|w| w == ["--spec-type", "none"]));
        assert!(argv.windows(2).any(|w| w == ["--alias", "qwen4-35b-a3b-moeshift"]));

        // Verify every flag in argv is accepted by `moeshift --worker`'s whitelist.
        let allowed = [
            "model", "mmproj", "moe-experts", "ctx-size", "ctx-checkpoints",
            "prefill-max-tokens", "moe-prefill-bank", "moe-decode-bank",
            "n-gpu-layers", "flash-attn", "cache-type-k", "cache-type-v",
            "threads", "no-mmap", "alias", "spec-type", "host", "port", "timeout",
        ];
        let mut i = 1;
        while i < argv.len() {
            let opt = argv[i].strip_prefix("--").expect("option starts with --");
            assert!(allowed.contains(&opt), "unexpected option --{opt}");
            i += if opt == "no-mmap" { 1 } else { 2 };
        }

        let with_mmproj = args(&MoeshiftServerConfig {
            mmproj_path: Some("/models/qwen4/mmproj-F16.gguf".into()),
            selective_mmap: false,
            ..cfg
        });
        assert!(with_mmproj.iter().any(|a| a == "--no-mmap"));
        assert!(with_mmproj.windows(2).any(|w| w == ["--mmproj", "/models/qwen4/mmproj-F16.gguf"]));
    }

    fn write_gguf_string(out: &mut Vec<u8>, s: &str) {
        out.extend_from_slice(&(s.len() as u64).to_le_bytes());
        out.extend_from_slice(s.as_bytes());
    }

    /// Writes a synthetic single-file MoE GGUF with 2 layers, 2 experts, and distinct bytes per
    /// (layer, family, expert) so we can verify byte-for-byte expert-major repacking.
    fn write_synthetic_moe_gguf(path: &Path) {
        let mut buf = Vec::new();
        buf.extend_from_slice(b"GGUF");
        buf.extend_from_slice(&3u32.to_le_bytes()); // version 3
        let tensor_names = [
            "blk.0.ffn_gate_exps.weight",
            "blk.0.ffn_up_exps.weight",
            "blk.0.ffn_down_exps.weight",
            "blk.1.ffn_gate_exps.weight",
            "blk.1.ffn_up_exps.weight",
            "blk.1.ffn_down_exps.weight",
            "token_embd.weight", // non-expert tensor, must be ignored
        ];
        buf.extend_from_slice(&(tensor_names.len() as u64).to_le_bytes());
        buf.extend_from_slice(&3u64.to_le_bytes()); // 3 KVs

        // KV 1: general.architecture = "qwen4exp"
        write_gguf_string(&mut buf, "general.architecture");
        buf.extend_from_slice(&8u32.to_le_bytes());
        write_gguf_string(&mut buf, "qwen4exp");

        // KV 2: qwen4exp.expert_count = 2
        write_gguf_string(&mut buf, "qwen4exp.expert_count");
        buf.extend_from_slice(&4u32.to_le_bytes());
        buf.extend_from_slice(&2u32.to_le_bytes());

        // KV 3: qwen4exp.expert_used_count = 1
        write_gguf_string(&mut buf, "qwen4exp.expert_used_count");
        buf.extend_from_slice(&4u32.to_le_bytes());
        buf.extend_from_slice(&1u32.to_le_bytes());

        // Each routed tensor has shape [8, 4, 2] in F32 (256 bytes total = 128 bytes/expert).
        // `token_embd.weight` has shape [8, 4] in F32 (128 bytes).
        let mut rel_offset: u64 = 0;
        let mut payloads: Vec<Vec<u8>> = Vec::new();
        for (idx, name) in tensor_names.iter().enumerate() {
            write_gguf_string(&mut buf, name);
            if *name == "token_embd.weight" {
                buf.extend_from_slice(&2u32.to_le_bytes());
                buf.extend_from_slice(&8u64.to_le_bytes());
                buf.extend_from_slice(&4u64.to_le_bytes());
                buf.extend_from_slice(&0u32.to_le_bytes()); // F32
                buf.extend_from_slice(&rel_offset.to_le_bytes());
                payloads.push(vec![0xFFu8; 128]);
                rel_offset += 128;
            } else {
                buf.extend_from_slice(&3u32.to_le_bytes());
                buf.extend_from_slice(&8u64.to_le_bytes());
                buf.extend_from_slice(&4u64.to_le_bytes());
                buf.extend_from_slice(&2u64.to_le_bytes());
                buf.extend_from_slice(&0u32.to_le_bytes()); // F32
                buf.extend_from_slice(&rel_offset.to_le_bytes());
                // Distinct fill bytes for expert 0 vs expert 1 per tensor.
                let mut data = vec![(idx as u8) * 10 + 1; 128];
                data.extend(vec![(idx as u8) * 10 + 2; 128]);
                payloads.push(data);
                rel_offset += 256;
            }
        }
        // Align to 32 bytes.
        let rem = buf.len() % 32;
        if rem != 0 {
            buf.resize(buf.len() + (32 - rem), 0);
        }
        for p in payloads {
            buf.extend_from_slice(&p);
        }
        std::fs::write(path, buf).unwrap();
    }

    #[test]
    fn extracts_and_verifies_expert_major_layers_and_manifest() {
        let tmp = std::env::temp_dir().join(format!(
            "superviser-moeshift-extract-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&tmp).unwrap();
        let gguf_path = tmp.join("tiny-moe.gguf");
        let experts_dir = tmp.join("experts");
        write_synthetic_moe_gguf(&gguf_path);

        assert!(!experts_ready(&gguf_path, &experts_dir));

        let cancel = AtomicBool::new(false);
        let mut progress = Vec::new();
        let bytes = extract_experts(&gguf_path, &experts_dir, &cancel, |done, total| {
            progress.push((done, total));
        })
        .unwrap();

        assert_eq!(bytes, 6 * 256);
        assert_eq!(progress, vec![(1, 2), (2, 2)]);
        assert!(experts_ready(&gguf_path, &experts_dir));

        // Verify layer_000.bin layout: expert 0 [gate(1), up(11), down(21)], expert 1 [gate(2), up(12), down(22)].
        let layer0 = std::fs::read(experts_dir.join("layer_000.bin")).unwrap();
        assert_eq!(layer0.len(), 2 * 3 * 128);
        assert!(layer0[0..128].iter().all(|&b| b == 1));
        assert!(layer0[128..256].iter().all(|&b| b == 11));
        assert!(layer0[256..384].iter().all(|&b| b == 21));
        assert!(layer0[384..512].iter().all(|&b| b == 2));
        assert!(layer0[512..640].iter().all(|&b| b == 12));
        assert!(layer0[640..768].iter().all(|&b| b == 22));

        // Truncating a layer file invalidates `experts_ready`.
        std::fs::write(experts_dir.join("layer_001.bin"), [0u8; 16]).unwrap();
        assert!(!experts_ready(&gguf_path, &experts_dir));

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn extracts_and_verifies_two_tensor_mxfp4_nemochonk_experts() {
        let tmp = std::env::temp_dir().join(format!(
            "superviser-moeshift-nemochonk-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&tmp).unwrap();
        let gguf_path = tmp.join("tiny-nemochonk-mxfp4.gguf");
        let experts_dir = tmp.join("experts");

        // Synthetic NemoChonk GGUF:
        // - Layer 0 dense FFN (ignored by expert extractor)
        // - Layer 1 non-gated 2-tensor MoE (`ffn_up_exps` + `ffn_down_exps`, no `ffn_gate_exps`)
        //   quantized as MXFP4 (type_id = 39, block_size = 32, 17 bytes/block), 16 experts / top-10.
        let mut buf = Vec::new();
        buf.extend_from_slice(b"GGUF");
        buf.extend_from_slice(&3u32.to_le_bytes());
        buf.extend_from_slice(&3u64.to_le_bytes()); // 3 tensors
        buf.extend_from_slice(&3u64.to_le_bytes()); // 3 KVs

        write_gguf_string(&mut buf, "general.architecture");
        buf.extend_from_slice(&8u32.to_le_bytes());
        write_gguf_string(&mut buf, "nemochonk");

        write_gguf_string(&mut buf, "nemochonk.expert_count");
        buf.extend_from_slice(&4u32.to_le_bytes());
        buf.extend_from_slice(&16u32.to_le_bytes());

        write_gguf_string(&mut buf, "nemochonk.expert_used_count");
        buf.extend_from_slice(&4u32.to_le_bytes());
        buf.extend_from_slice(&10u32.to_le_bytes());

        let up_bpe: usize = 4 * 17; // [32, 4] -> 128 elems -> 4 MXFP4 blocks -> 68 bytes/expert
        let down_bpe: usize = 2 * 17; // [32, 2] -> 64 elems -> 2 MXFP4 blocks -> 34 bytes/expert
        let n_exp: usize = 16;

        // Tensor 0: blk.0.ffn_up.weight [8, 4] F32 (128 bytes)
        write_gguf_string(&mut buf, "blk.0.ffn_up.weight");
        buf.extend_from_slice(&2u32.to_le_bytes());
        buf.extend_from_slice(&8u64.to_le_bytes());
        buf.extend_from_slice(&4u64.to_le_bytes());
        buf.extend_from_slice(&0u32.to_le_bytes());
        buf.extend_from_slice(&0u64.to_le_bytes());

        // Tensor 1: blk.1.ffn_up_exps.weight [32, 4, 16] MXFP4 (16 * 68 = 1088 bytes)
        let off_up: u64 = 128;
        write_gguf_string(&mut buf, "blk.1.ffn_up_exps.weight");
        buf.extend_from_slice(&3u32.to_le_bytes());
        buf.extend_from_slice(&32u64.to_le_bytes());
        buf.extend_from_slice(&4u64.to_le_bytes());
        buf.extend_from_slice(&(n_exp as u64).to_le_bytes());
        buf.extend_from_slice(&39u32.to_le_bytes()); // MXFP4
        buf.extend_from_slice(&off_up.to_le_bytes());

        // Tensor 2: blk.1.ffn_down_exps.weight [32, 2, 16] MXFP4 (16 * 34 = 544 bytes)
        let off_down: u64 = off_up + (n_exp * up_bpe) as u64;
        write_gguf_string(&mut buf, "blk.1.ffn_down_exps.weight");
        buf.extend_from_slice(&3u32.to_le_bytes());
        buf.extend_from_slice(&32u64.to_le_bytes());
        buf.extend_from_slice(&2u64.to_le_bytes());
        buf.extend_from_slice(&(n_exp as u64).to_le_bytes());
        buf.extend_from_slice(&39u32.to_le_bytes()); // MXFP4
        buf.extend_from_slice(&off_down.to_le_bytes());

        let rem = buf.len() % 32;
        if rem != 0 {
            buf.resize(buf.len() + (32 - rem), 0);
        }
        buf.extend(vec![0xEEu8; 128]); // blk.0.ffn_up.weight
        for e in 0..n_exp {
            buf.extend(vec![0x10u8 + e as u8; up_bpe]);
        }
        for e in 0..n_exp {
            buf.extend(vec![0x80u8 + e as u8; down_bpe]);
        }
        std::fs::write(&gguf_path, buf).unwrap();

        let cancel = AtomicBool::new(false);
        let mut progress = Vec::new();
        let bytes = extract_experts(&gguf_path, &experts_dir, &cancel, |done, total| {
            progress.push((done, total));
        })
        .unwrap();

        assert_eq!(bytes, (n_exp * (up_bpe + down_bpe)) as u64);
        assert_eq!(progress, vec![(1, 1)]);
        assert!(experts_ready(&gguf_path, &experts_dir));
        assert!(!experts_dir.join("layer_000.bin").exists());
        assert_eq!(
            read_manifest_model_info(&experts_dir),
            Some(("nemochonk".to_string(), 16, 10))
        );
        assert_eq!(
            manifest_runtime_tuning(&experts_dir),
            MoeshiftTuning {
                selective_mmap: true,
                prefill_bank: 128,
                prefetch_read: 0,
                protected_slots: 6,
                threads: 8,
            }
        );

        let layer1 = std::fs::read(experts_dir.join("layer_001.bin")).unwrap();
        let stride = up_bpe + down_bpe;
        assert_eq!(layer1.len(), n_exp * stride);
        for e in 0..n_exp {
            let base = e * stride;
            assert!(layer1[base..base + up_bpe].iter().all(|&b| b == 0x10u8 + e as u8));
            assert!(layer1[base + up_bpe..base + stride]
                .iter()
                .all(|&b| b == 0x80u8 + e as u8));
        }

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
