//! Self-updater for the Agent Superviser application itself.
//!
//! Checks GitHub Releases (`aagedal/Aagedal_Agent_Superviser`) on a daily cadence or on demand,
//! verifies SHA-256 checksums (`asset.digest` or `SHA256SUMS.txt`) before staging, and on macOS
//! validates the Apple Developer ID code signature (`codesign --verify --deep --strict` plus
//! bundle-ID and TeamIdentifier parity with the running `.app` bundle) before performing an
//! atomic sibling-directory swap and relaunch.

use std::cmp::Ordering;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
use std::time::Duration;

use anyhow::{Context, bail};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;

use crate::paths::{self, Paths};
use crate::updates::now_unix_secs;

/// Currently running application version (matches workspace `Cargo.toml` and `Info.plist`).
pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Automatic background app-update check cadence (24 hours).
pub const DAILY_INTERVAL_SECS: u64 = 24 * 60 * 60;

/// Expected macOS bundle identifier for Agent Superviser.
pub const BUNDLE_IDENTIFIER: &str = "me.aagedal.AgentSuperviser";

const APP_RELEASES_API: &str =
    "https://api.github.com/repos/aagedal/Aagedal_Agent_Superviser/releases?per_page=15";
const APP_DOWNLOAD_PREFIX: &str =
    "https://github.com/aagedal/Aagedal_Agent_Superviser/releases/download/";
const APP_RELEASE_PAGE_PREFIX: &str =
    "https://github.com/aagedal/Aagedal_Agent_Superviser/releases/tag/";

const MAX_DMG_DOWNLOAD_BYTES: u64 = 2 * 1024 * 1024 * 1024; // 2 GiB
const MAX_CHECKSUMS_BYTES: usize = 64 * 1024; // 64 KiB

/// Parsed SemVer 2.0 version supporting pre-release identifiers (`alpha.1`, `beta.2`, `rc.1`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SemVer {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
    pub pre: Vec<PreId>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreId {
    Numeric(u64),
    AlphaNum(String),
}

impl Ord for PreId {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self, other) {
            (Self::Numeric(a), Self::Numeric(b)) => a.cmp(b),
            (Self::Numeric(_), Self::AlphaNum(_)) => Ordering::Less,
            (Self::AlphaNum(_), Self::Numeric(_)) => Ordering::Greater,
            (Self::AlphaNum(a), Self::AlphaNum(b)) => a.cmp(b),
        }
    }
}

impl PartialOrd for PreId {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for SemVer {
    fn cmp(&self, other: &Self) -> Ordering {
        self.major
            .cmp(&other.major)
            .then_with(|| self.minor.cmp(&other.minor))
            .then_with(|| self.patch.cmp(&other.patch))
            .then_with(|| match (self.pre.is_empty(), other.pre.is_empty()) {
                (true, true) => Ordering::Equal,
                (true, false) => Ordering::Greater, // stable > prerelease
                (false, true) => Ordering::Less,
                (false, false) => self.pre.cmp(&other.pre),
            })
    }
}

impl PartialOrd for SemVer {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl SemVer {
    pub fn parse(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        let trimmed = trimmed
            .strip_prefix('v')
            .or_else(|| trimmed.strip_prefix('V'))
            .unwrap_or(trimmed);
        // Validate and strip optional `+build` metadata per SemVer 2.0 ([0-9A-Za-z-]+ segments).
        let (without_build, build_meta) = match trimmed.split_once('+') {
            Some((v, b)) => (v, Some(b)),
            None => (trimmed, None),
        };
        if let Some(build) = build_meta
            && (build.is_empty()
                || build.split('.').any(|seg| {
                    seg.is_empty()
                        || !seg
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
                }))
        {
            return None;
        }
        let (core, pre_str) = match without_build.split_once('-') {
            Some((c, p)) => (c, Some(p)),
            None => (without_build, None),
        };
        let mut parts = core.split('.');
        let major = parts.next()?.parse::<u64>().ok()?;
        let minor = parts.next()?.parse::<u64>().ok()?;
        let patch = parts.next()?.parse::<u64>().ok()?;
        if parts.next().is_some() {
            return None;
        }
        let mut pre = Vec::new();
        if let Some(p) = pre_str {
            if p.is_empty() {
                return None;
            }
            for seg in p.split('.') {
                if seg.is_empty()
                    || !seg
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-')
                {
                    return None;
                }
                if seg.bytes().all(|b| b.is_ascii_digit()) {
                    pre.push(PreId::Numeric(seg.parse::<u64>().ok()?));
                } else {
                    pre.push(PreId::AlphaNum(seg.to_string()));
                }
            }
        }
        Some(Self { major, minor, patch, pre })
    }

    pub fn is_prerelease(&self) -> bool {
        !self.pre.is_empty()
    }
}

/// Returns `true` if `version` is strictly newer than `current` per SemVer 2.0 ordering.
pub fn is_newer_version(candidate: &str, current: &str) -> bool {
    match (SemVer::parse(candidate), SemVer::parse(current)) {
        (Some(cand), Some(cur)) => cand > cur,
        _ => false,
    }
}

/// Returns `true` if the running build version has a pre-release suffix (e.g. `-alpha`, `-beta`).
pub fn is_prerelease_version(version: &str) -> bool {
    SemVer::parse(version).is_some_and(|v| v.is_prerelease())
}

/// Metadata for a newer Agent Superviser GitHub Release.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppReleaseInfo {
    /// Normalized SemVer string without leading `v` (e.g. `"0.9.0"`).
    pub version: String,
    /// Git tag (e.g. `"v0.9.0"`).
    pub tag: String,
    /// Release title.
    pub name: String,
    /// Markdown release notes body (truncated for storage if huge).
    pub notes: String,
    /// ISO-8601 publish date/timestamp if available.
    pub published_at: Option<String>,
    /// GitHub release HTML URL.
    pub html_url: String,
    /// Whether this release is marked as a pre-release.
    pub prerelease: bool,
    /// Matching installer asset filename (e.g. `Agent-Superviser_0.9.0_aarch64.dmg`), if available for this arch.
    pub asset_name: Option<String>,
    /// Verified GitHub download URL for `asset_name`.
    pub asset_url: Option<String>,
    /// Expected lowercase hex SHA-256 checksum for `asset_name`.
    pub asset_sha256: Option<String>,
    /// Expected byte size of `asset_name`.
    pub asset_size: Option<u64>,
}

impl AppReleaseInfo {
    /// True when this release has both a matching platform installer asset and a verified SHA-256.
    pub fn has_verified_installer(&self) -> bool {
        self.asset_name
            .as_deref()
            .is_some_and(is_safe_asset_name)
            && self
                .asset_url
                .as_deref()
                .is_some_and(|u| is_trusted_url(u, APP_DOWNLOAD_PREFIX))
            && self
                .asset_sha256
                .as_deref()
                .is_some_and(is_valid_sha256_hex)
    }
}

/// Persisted app update check state (`<data>/app-update.json`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppUpdateState {
    /// Most recent successful check timestamp (Unix seconds).
    pub last_checked_secs: u64,
    /// Most recently discovered newer release (if any).
    pub available: Option<AppReleaseInfo>,
    /// Last non-fatal check error (cleared on a clean check).
    pub last_error: Option<String>,
}

impl AppUpdateState {
    pub fn load(paths: &Paths) -> Self {
        let mut state: Self = std::fs::read_to_string(paths.app_update_state())
            .ok()
            .and_then(|raw| serde_json::from_str(&raw).ok())
            .unwrap_or_default();
        // Drop stale cached update entries once the user is already running that version or newer.
        if state
            .available
            .as_ref()
            .is_some_and(|r| !is_newer_version(&r.version, CURRENT_VERSION))
        {
            state.available = None;
        }
        state
    }

    pub fn save(&self, paths: &Paths) -> anyhow::Result<()> {
        let json = serde_json::to_vec_pretty(self)?;
        paths::write_private(&paths.app_update_state(), &json)
            .context("saving app-update.json")
    }

    pub fn is_due(&self, now_secs: u64) -> bool {
        self.last_checked_secs == 0
            || now_secs.saturating_sub(self.last_checked_secs) >= DAILY_INTERVAL_SECS
    }

    pub fn available_for_current(&self) -> Option<&AppReleaseInfo> {
        self.available
            .as_ref()
            .filter(|r| is_newer_version(&r.version, CURRENT_VERSION))
    }
}

/// Result of downloading and verifying an app update.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StagedAppUpdate {
    /// Verified `.app` bundle staged next to the running macOS `.app`, ready for atomic swap & relaunch.
    MacosAppBundle {
        version: String,
        current_app: PathBuf,
        staged_app: PathBuf,
        dmg_path: PathBuf,
    },
    /// Verified installer file downloaded to cache (used when running from `cargo run`, read-only
    /// location, or non-macOS).
    InstallerFile {
        version: String,
        path: PathBuf,
    },
}

impl StagedAppUpdate {
    pub fn version(&self) -> &str {
        match self {
            Self::MacosAppBundle { version, .. } | Self::InstallerFile { version, .. } => version,
        }
    }

    pub fn can_relaunch_in_place(&self) -> bool {
        matches!(self, Self::MacosAppBundle { .. })
    }
}

/// Live in-memory progress / status of an app update operation.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum AppUpdateStatus {
    #[default]
    Idle,
    Checking,
    Downloading {
        version: String,
        done: u64,
        total: u64,
    },
    Verifying {
        version: String,
    },
    ReadyToInstall(StagedAppUpdate),
    Error(String),
}

#[derive(Debug, Deserialize)]
struct GitHubRelease {
    tag_name: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    published_at: Option<String>,
    #[serde(default)]
    html_url: Option<String>,
    #[serde(default)]
    assets: Vec<GitHubAsset>,
}

#[derive(Debug, Deserialize)]
struct GitHubAsset {
    name: String,
    browser_download_url: String,
    #[serde(default)]
    size: u64,
    #[serde(default)]
    digest: Option<String>,
}

fn is_valid_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

use crate::managed::is_safe_asset_name;

pub(crate) fn is_trusted_url(raw: &str, prefix: &str) -> bool {
    let Ok(parsed) = reqwest::Url::parse(raw) else {
        return false;
    };
    parsed.scheme() == "https"
        && parsed.username().is_empty()
        && parsed.password().is_none()
        && parsed.as_str().starts_with(prefix)
}

fn is_trusted_redirect_host(host: &str) -> bool {
    let lower = host.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "github.com"
            | "api.github.com"
            | "codeload.github.com"
            | "objects.githubusercontent.com"
            | "release-assets.githubusercontent.com"
    ) || (lower.ends_with(".githubusercontent.com")
        && lower.len() > ".githubusercontent.com".len())
}

fn is_trusted_updater_redirect_host(host: &str, allow_pypi: bool) -> bool {
    if is_trusted_redirect_host(host) {
        return true;
    }
    if allow_pypi {
        let lower = host.to_ascii_lowercase();
        return matches!(lower.as_str(), "pypi.org" | "files.pythonhosted.org");
    }
    false
}

/// Builds a hardened HTTPS-only `reqwest::Client` for runtime and app auto-updaters that
/// rejects non-HTTPS redirects and redirects to untrusted hosts.
pub(crate) fn build_trusted_updater_http_client(
    timeout: Duration,
    allow_pypi: bool,
) -> anyhow::Result<reqwest::Client> {
    let redirect_policy = reqwest::redirect::Policy::custom(move |attempt| {
        if attempt.previous().len() >= 5 {
            return attempt.error("too many redirects");
        }
        if attempt.url().scheme() != "https" {
            return attempt.error("refusing non-HTTPS redirect");
        }
        if !attempt
            .url()
            .host_str()
            .is_some_and(|h| is_trusted_updater_redirect_host(h, allow_pypi))
        {
            return attempt.error("refusing redirect to untrusted host");
        }
        attempt.follow()
    });
    reqwest::Client::builder()
        .user_agent(format!("AgentSuperviser/{CURRENT_VERSION}"))
        .https_only(true)
        .timeout(timeout)
        .redirect(redirect_policy)
        .build()
        .context("building hardened HTTP client for updates")
}

fn parse_digest_sha256(digest: Option<&str>) -> Option<String> {
    let hex = digest?.trim().strip_prefix("sha256:")?.trim();
    is_valid_sha256_hex(hex).then(|| hex.to_ascii_lowercase())
}

/// Parses a `SHA256SUMS.txt` file (standard `shasum -a 256` format: `<hex>  <filename>`) for `asset_name`.
pub fn parse_sha256sums_for(contents: &str, asset_name: &str) -> Option<String> {
    for line in contents.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        let (Some(hash), Some(raw_file)) = (parts.next(), parts.next()) else {
            continue;
        };
        let file = raw_file.trim_start_matches('*');
        if file == asset_name && is_valid_sha256_hex(hash) {
            return Some(hash.to_ascii_lowercase());
        }
    }
    None
}

fn expected_macos_dmg_name(version: &str, arch: &str) -> String {
    format!("Agent-Superviser_{version}_{arch}.dmg")
}

fn current_platform_dmg_arch() -> Option<&'static str> {
    if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        Some("aarch64")
    } else if cfg!(all(target_os = "macos", target_arch = "x86_64")) {
        Some("x86_64")
    } else {
        None
    }
}

fn truncate_release_notes(body: &str) -> String {
    const MAX_CHARS: usize = 4000;
    let trimmed = body.trim();
    let mut chars = trimmed.chars();
    let out: String = chars.by_ref().take(MAX_CHARS).collect();
    if chars.next().is_some() {
        format!("{out}\n…")
    } else {
        out
    }
}

fn select_newest_release<'a>(
    releases: &'a [GitHubRelease],
    current_version: &str,
    include_prereleases: bool,
    platform_arch: Option<&str>,
) -> Option<(AppReleaseInfo, Option<String>)> {
    let current = SemVer::parse(current_version)?;
    let allow_pre = include_prereleases || current.is_prerelease();

    let mut best: Option<(SemVer, &'a GitHubRelease)> = None;
    for rel in releases {
        if rel.draft {
            continue;
        }
        let Some(ver) = SemVer::parse(&rel.tag_name) else {
            continue;
        };
        let is_pre = rel.prerelease || ver.is_prerelease();
        if is_pre && !allow_pre {
            continue;
        }
        if ver <= current {
            continue;
        }
        if best.as_ref().is_none_or(|(b, _)| ver > *b) {
            best = Some((ver, rel));
        }
    }

    let (_, rel) = best?;
    let version = rel
        .tag_name
        .trim()
        .strip_prefix('v')
        .or_else(|| rel.tag_name.trim().strip_prefix('V'))
        .unwrap_or(rel.tag_name.trim())
        .to_string();

    let wanted_dmg = platform_arch.map(|arch| expected_macos_dmg_name(&version, arch));
    let matched_asset = wanted_dmg.as_deref().and_then(|wanted| {
        rel.assets.iter().find(|a| {
            a.name == wanted
                && is_safe_asset_name(&a.name)
                && is_trusted_url(&a.browser_download_url, APP_DOWNLOAD_PREFIX)
        })
    });

    let sha_from_digest = matched_asset.and_then(|a| parse_digest_sha256(a.digest.as_deref()));
    let checksums_url = if matched_asset.is_some() && sha_from_digest.is_none() {
        rel.assets
            .iter()
            .find(|a| {
                a.name == "SHA256SUMS.txt"
                    && is_trusted_url(&a.browser_download_url, APP_DOWNLOAD_PREFIX)
            })
            .map(|a| a.browser_download_url.clone())
    } else {
        None
    };

    let html_url = rel
        .html_url
        .as_deref()
        .filter(|u| is_trusted_url(u, APP_RELEASE_PAGE_PREFIX))
        .map(str::to_string)
        .unwrap_or_else(|| format!("{APP_RELEASE_PAGE_PREFIX}{}", rel.tag_name.trim()));

    let info = AppReleaseInfo {
        version: version.clone(),
        tag: rel.tag_name.trim().to_string(),
        name: rel
            .name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| format!("Agent Superviser {version}")),
        notes: rel
            .body
            .as_deref()
            .map(truncate_release_notes)
            .unwrap_or_default(),
        published_at: rel.published_at.clone(),
        html_url,
        prerelease: rel.prerelease || is_prerelease_version(&version),
        asset_name: matched_asset.map(|a| a.name.clone()),
        asset_url: matched_asset.map(|a| a.browser_download_url.clone()),
        asset_sha256: sha_from_digest,
        asset_size: matched_asset.and_then(|a| (a.size > 0).then_some(a.size)),
    };
    Some((info, checksums_url))
}

fn build_http_client(timeout: Duration) -> anyhow::Result<reqwest::Client> {
    build_trusted_updater_http_client(timeout, false)
}

async fn read_bounded_utf8(resp: reqwest::Response, max_bytes: usize) -> Option<String> {
    if resp.content_length().is_some_and(|len| len > max_bytes as u64) {
        return None;
    }
    let mut buf = Vec::new();
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.ok()?;
        if buf.len().saturating_add(chunk.len()) > max_bytes {
            return None;
        }
        buf.extend_from_slice(&chunk);
    }
    String::from_utf8(buf).ok()
}

/// Checks GitHub Releases for a newer version of Agent Superviser and persists `app-update.json`.
pub async fn check_for_app_update(
    paths: &Paths,
    include_prereleases: bool,
) -> anyhow::Result<AppUpdateState> {
    let client = build_http_client(Duration::from_secs(20))?;
    let resp = client
        .get(APP_RELEASES_API)
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
        .context("checking GitHub Releases for Agent Superviser updates")?;
    let status = resp.status();
    if !status.is_success() {
        let msg = format!("GitHub Releases returned HTTP {}", status.as_u16());
        let mut prev = AppUpdateState::load(paths);
        prev.last_error = Some(msg.clone());
        let _ = prev.save(paths);
        bail!("{msg}");
    }

    let releases: Vec<GitHubRelease> = resp
        .json()
        .await
        .context("parsing GitHub Releases response")?;

    let mut available = None;
    if let Some((mut info, checksums_url)) = select_newest_release(
        &releases,
        CURRENT_VERSION,
        include_prereleases,
        current_platform_dmg_arch(),
    ) {
        if info.asset_sha256.is_none()
            && let (Some(url), Some(asset_name)) = (checksums_url, info.asset_name.as_deref())
            && let Ok(sum_resp) = client.get(&url).send().await
            && sum_resp.status().is_success()
            && let Some(text) = read_bounded_utf8(sum_resp, MAX_CHECKSUMS_BYTES).await
        {
            info.asset_sha256 = parse_sha256sums_for(&text, asset_name);
        }
        available = Some(info);
    }

    let state = AppUpdateState {
        last_checked_secs: now_unix_secs(),
        available,
        last_error: None,
    };
    state.save(paths)?;
    Ok(state)
}

/// Locates the currently running macOS `.app` bundle (if launched from an `.app` bundle rather
/// than `cargo run` or a standalone binary) and checks whether in-place replacement is permitted.
pub fn current_macos_app_bundle() -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        let exe = std::env::current_exe().ok()?;
        let exe = std::fs::canonicalize(&exe).unwrap_or(exe);
        // Expected: <bundle>.app/Contents/MacOS/<binary>
        let macos_dir = exe.parent()?;
        if macos_dir.file_name().and_then(|s| s.to_str()) != Some("MacOS") {
            return None;
        }
        let contents_dir = macos_dir.parent()?;
        if contents_dir.file_name().and_then(|s| s.to_str()) != Some("Contents") {
            return None;
        }
        let app_bundle = contents_dir.parent()?;
        if app_bundle.extension().and_then(|s| s.to_str()) != Some("app") {
            return None;
        }
        let path_str = app_bundle.to_string_lossy();
        // Refuse in-place swap when running directly from a mounted DMG or macOS App Translocation.
        if path_str.starts_with("/Volumes/") || path_str.contains("/AppTranslocation/") {
            return None;
        }
        Some(app_bundle.to_path_buf())
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}

/// Returns `true` if the current process is running from a writable macOS `.app` bundle that
/// supports in-place atomic update & relaunch.
pub fn can_self_replace_bundle() -> bool {
    let Some(app_bundle) = current_macos_app_bundle() else {
        return false;
    };
    is_parent_dir_writable(&app_bundle)
}

fn is_parent_dir_writable(app_bundle: &Path) -> bool {
    let Some(parent) = app_bundle.parent() else {
        return false;
    };
    let Ok(nonce) = random_nonce_hex() else {
        return false;
    };
    let probe = parent.join(format!(
        ".agent-superviser-write-probe-{}-{nonce}",
        std::process::id()
    ));
    match std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&probe)
    {
        Ok(_) => {
            let _ = std::fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

/// Downloads the verified installer asset for `release`, checks its SHA-256, and (on macOS when
/// running from a writable `.app` bundle) mounts, signature-verifies, and stages the new `.app`
/// beside the current bundle for atomic replacement.
pub async fn download_and_stage_update<F, V>(
    paths: &Paths,
    release: &AppReleaseInfo,
    cancel: &AtomicBool,
    mut on_progress: F,
    mut on_verifying: V,
) -> anyhow::Result<StagedAppUpdate>
where
    F: FnMut(u64, u64),
    V: FnMut(),
{
    let asset_name = release
        .asset_name
        .as_deref()
        .filter(|n| is_safe_asset_name(n))
        .context("this release does not include an installer for this platform")?;
    let asset_url = release
        .asset_url
        .as_deref()
        .filter(|u| is_trusted_url(u, APP_DOWNLOAD_PREFIX))
        .context("release installer URL is missing or untrusted")?;
    let expected_sha = release
        .asset_sha256
        .as_deref()
        .filter(|s| is_valid_sha256_hex(s))
        .context("refusing to install update without a verified SHA-256 checksum")?
        .to_ascii_lowercase();

    let safe_ver: String = release
        .version
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
        .collect();
    if safe_ver.is_empty()
        || safe_ver == "."
        || safe_ver == ".."
        || safe_ver.contains("..")
    {
        bail!("invalid release version");
    }

    let cache_root = paths.app_update_cache_dir();
    let stage_dir = cache_root.join(&safe_ver);
    paths::private_dir(&stage_dir).context("creating app update cache directory")?;
    prune_old_update_cache_dirs(&cache_root, &safe_ver);
    let dmg_path = stage_dir.join(asset_name);

    // Reuse an already-downloaded file if its SHA-256 already matches (offloaded off async worker).
    let already_verified = if dmg_path.is_file() {
        let p = dmg_path.clone();
        let expected = expected_sha.clone();
        tokio::task::spawn_blocking(move || {
            sha256_file(&p).map(|h| h == expected).unwrap_or(false)
        })
        .await
        .unwrap_or(false)
    } else {
        false
    };

    if !already_verified {
        if cancel.load(AtomicOrdering::Acquire) {
            bail!("Update download cancelled.");
        }

        struct PartFileGuard {
            path: PathBuf,
            armed: bool,
        }
        impl Drop for PartFileGuard {
            fn drop(&mut self) {
                if self.armed {
                    let _ = std::fs::remove_file(&self.path);
                }
            }
        }

        let part_path = stage_dir.join(format!("{asset_name}.part"));
        let _ = tokio::fs::remove_file(&part_path).await;
        let mut part_guard = PartFileGuard {
            path: part_path.clone(),
            armed: true,
        };

        let client = build_http_client(Duration::from_secs(600))?;
        let resp = client
            .get(asset_url)
            .send()
            .await
            .with_context(|| format!("downloading {asset_name}"))?;
        if !resp.status().is_success() {
            bail!("download failed with HTTP {}", resp.status().as_u16());
        }
        let total = resp
            .content_length()
            .or(release.asset_size)
            .unwrap_or(0);
        if total > MAX_DMG_DOWNLOAD_BYTES {
            bail!("installer size ({total} bytes) exceeds maximum allowed size");
        }

        let mut file = {
            let mut opts = tokio::fs::OpenOptions::new();
            opts.create(true).write(true).truncate(true);
            #[cfg(unix)]
            opts.mode(0o600);
            opts.open(&part_path)
                .await
                .with_context(|| format!("creating {}", part_path.display()))?
        };
        let mut hasher = Sha256::new();
        let mut done: u64 = 0;
        let mut stream = resp.bytes_stream();
        while let Some(chunk) = stream.next().await {
            if cancel.load(AtomicOrdering::Acquire) {
                drop(file);
                bail!("Update download cancelled.");
            }
            let chunk = chunk.context("reading update download stream")?;
            done = done.saturating_add(chunk.len() as u64);
            if done > MAX_DMG_DOWNLOAD_BYTES {
                drop(file);
                bail!("installer exceeded maximum allowed download size");
            }
            hasher.update(&chunk);
            file.write_all(&chunk)
                .await
                .context("writing update installer to disk")?;
            on_progress(done, total);
        }
        file.flush().await?;
        drop(file);

        let actual_sha = hex::encode(hasher.finalize());
        if actual_sha != expected_sha {
            bail!(
                "SHA-256 mismatch for {asset_name} (expected {expected_sha}, got {actual_sha})"
            );
        }
        tokio::fs::rename(&part_path, &dmg_path)
            .await
            .with_context(|| format!("finalizing {}", dmg_path.display()))?;
        part_guard.armed = false;
    }

    if cancel.load(AtomicOrdering::Acquire) {
        bail!("Update cancelled.");
    }

    on_verifying();

    #[cfg(target_os = "macos")]
    {
        let current_app = current_macos_app_bundle();
        if let Some(current_app) = current_app.as_ref().filter(|p| is_parent_dir_writable(p)) {
            let dmg_clone = dmg_path.clone();
            let current_clone = current_app.clone();
            let version = release.version.clone();
            let staged_app = tokio::task::spawn_blocking(move || {
                stage_macos_bundle_from_dmg(&dmg_clone, &current_clone, &version)
            })
            .await
            .context("macOS update staging task failed")??;
            if cancel.load(AtomicOrdering::Acquire) {
                let _ = std::fs::remove_dir_all(&staged_app);
                bail!("Update cancelled.");
            }
            return Ok(StagedAppUpdate::MacosAppBundle {
                version: release.version.clone(),
                current_app: current_app.clone(),
                staged_app,
                dmg_path,
            });
        }
        // Even when we cannot swap in place (non-admin /Applications or App Translocation),
        // mount and verify the incoming `.app` bundle's Apple code signature, Team ID, and
        // Info.plist version before offering the DMG to the user as verified.
        let dmg_clone = dmg_path.clone();
        let current_clone = current_app.clone();
        let version = release.version.clone();
        tokio::task::spawn_blocking(move || {
            verify_macos_dmg_bundle(&dmg_clone, current_clone.as_deref(), &version)
        })
        .await
        .context("macOS update verification task failed")??;
    }

    Ok(StagedAppUpdate::InstallerFile {
        version: release.version.clone(),
        path: dmg_path,
    })
}

fn prune_old_update_cache_dirs(cache_root: &Path, keep_ver: &str) {
    let Ok(entries) = std::fs::read_dir(cache_root) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if name.to_str() == Some(keep_ver) {
            continue;
        }
        let path = entry.path();
        if path.is_dir() {
            let _ = std::fs::remove_dir_all(&path);
        } else {
            let _ = std::fs::remove_file(&path);
        }
    }
}

/// Parses `CFBundleShortVersionString` and `CFBundleVersion` from an XML `Info.plist`.
pub fn parse_info_plist_versions(xml: &str) -> (Option<String>, Option<String>) {
    // Apple's `plutil -convert xml1` always emits a `<!DOCTYPE plist ...>` header, which
    // `roxmltree::Document::parse` rejects unless `allow_dtd` is enabled.
    let opts = roxmltree::ParsingOptions {
        allow_dtd: true,
        ..roxmltree::ParsingOptions::default()
    };
    let Ok(doc) = roxmltree::Document::parse_with_options(xml, opts) else {
        return (None, None);
    };
    let Some(dict) = doc
        .descendants()
        .find(|n| n.is_element() && n.tag_name().name() == "dict")
    else {
        return (None, None);
    };
    let mut short_ver = None;
    let mut bundle_ver = None;
    let mut pending_key: Option<&str> = None;
    for child in dict.children().filter(|n| n.is_element()) {
        match child.tag_name().name() {
            "key" => pending_key = child.text().map(str::trim),
            "string" => {
                if let Some(key) = pending_key.take() {
                    let val = child.text().map(str::trim).unwrap_or("").to_string();
                    if !val.is_empty() {
                        if key == "CFBundleShortVersionString" {
                            short_ver = Some(val);
                        } else if key == "CFBundleVersion" {
                            bundle_ver = Some(val);
                        }
                    }
                }
            }
            _ => {
                pending_key = None;
            }
        }
    }
    (short_ver, bundle_ver)
}

fn sha256_file(path: &Path) -> anyhow::Result<String> {
    use std::io::Read;
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

/// Extracts `TeamIdentifier=...` from `codesign -dvv` stderr output.
pub fn parse_codesign_team_id(output: &str) -> Option<String> {
    for line in output.lines() {
        if let Some(val) = line.trim().strip_prefix("TeamIdentifier=") {
            let val = val.trim();
            if !val.is_empty() && !val.eq_ignore_ascii_case("not set") {
                return Some(val.to_string());
            }
        }
    }
    None
}

/// Extracts `Identifier=...` from `codesign -dvv` stderr output.
pub fn parse_codesign_bundle_id(output: &str) -> Option<String> {
    for line in output.lines() {
        if let Some(val) = line.trim().strip_prefix("Identifier=") {
            let val = val.trim();
            if !val.is_empty() {
                return Some(val.to_string());
            }
        }
    }
    None
}

/// Builds the literal `codesign --verify -R <req>` argument for Apple Developer ID trust
/// verification. The leading `=` instructs `codesign` to compile the string as requirement
/// source text instead of treating it as a path to a requirements file.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn developer_id_codesign_requirement(expected_team: Option<&str>) -> String {
    match expected_team {
        Some(team) => format!(
            "=anchor apple generic and certificate 1[field.1.2.840.113635.100.6.2.6] and certificate leaf[field.1.2.840.113635.100.6.1.13] and certificate leaf[subject.OU] = \"{team}\""
        ),
        None => "=anchor apple generic and certificate 1[field.1.2.840.113635.100.6.2.6] and certificate leaf[field.1.2.840.113635.100.6.1.13]".to_string(),
    }
}

#[cfg(target_os = "macos")]
fn verify_macos_app_bundle_signature_and_version(
    new_app: &Path,
    current_app: Option<&Path>,
    expected_version: &str,
) -> anyhow::Result<()> {
    use std::process::Command;

    // Verify full code signature of the incoming bundle (also cryptographically seals Info.plist).
    let verify = Command::new("/usr/bin/codesign")
        .args(["--verify", "--deep", "--strict"])
        .arg(new_app)
        .output()
        .context("running codesign --verify on update bundle")?;
    if !verify.status.success() {
        let stderr = String::from_utf8_lossy(&verify.stderr);
        bail!("update code signature verification failed: {}", stderr.trim());
    }

    // Verify Bundle Identifier & TeamIdentifier parity.
    let new_info_out = Command::new("/usr/bin/codesign")
        .args(["-dvv"])
        .arg(new_app)
        .output()
        .context("inspecting update bundle signature")?;
    if !new_info_out.status.success() {
        let stderr = String::from_utf8_lossy(&new_info_out.stderr);
        bail!("inspecting update bundle signature failed: {}", stderr.trim());
    }
    let new_info = String::from_utf8_lossy(&new_info_out.stderr);
    let new_bundle_id = parse_codesign_bundle_id(&new_info)
        .context("update bundle is missing a signed bundle identifier")?;
    if new_bundle_id != BUNDLE_IDENTIFIER {
        bail!(
            "update bundle identifier mismatch (expected {BUNDLE_IDENTIFIER}, got {new_bundle_id})"
        );
    }

    let expected_team = if let Some(current_app) = current_app {
        let cur_info_out = Command::new("/usr/bin/codesign")
            .args(["-dvv"])
            .arg(current_app)
            .output()
            .context("inspecting current bundle signature")?;
        if !cur_info_out.status.success() {
            let stderr = String::from_utf8_lossy(&cur_info_out.stderr);
            bail!(
                "inspecting current bundle signature failed: {}",
                stderr.trim()
            );
        }
        let cur_info = String::from_utf8_lossy(&cur_info_out.stderr);
        parse_codesign_team_id(&cur_info)
    } else {
        None
    };

    if let Some(expected_team) = expected_team {
        if !expected_team.bytes().all(|b| b.is_ascii_alphanumeric()) {
            bail!("current bundle has an invalid TeamIdentifier");
        }
        let new_team = parse_codesign_team_id(&new_info)
            .context("update bundle is missing a Developer ID TeamIdentifier")?;
        if new_team != expected_team {
            bail!(
                "update signing TeamIdentifier mismatch (expected {expected_team}, got {new_team})"
            );
        }
        // Enforce Apple Developer ID Application trust chain anchored to Apple and the same team.
        let designated_req = developer_id_codesign_requirement(Some(&expected_team));
        let req_verify = Command::new("/usr/bin/codesign")
            .args(["--verify", "--deep", "--strict", "-R"])
            .arg(&designated_req)
            .arg(new_app)
            .output()
            .context("verifying Developer ID trust chain on update bundle")?;
        if !req_verify.status.success() {
            let stderr = String::from_utf8_lossy(&req_verify.stderr);
            bail!(
                "update bundle failed Apple Developer ID trust verification: {}",
                stderr.trim()
            );
        }
    } else {
        // Without a running TeamIdentifier (e.g. App Translocation or ad-hoc dev bundle), still
        // require a valid Apple Developer ID Application certificate chain on the downloaded update.
        let designated_req = developer_id_codesign_requirement(None);
        let req_verify = Command::new("/usr/bin/codesign")
            .args(["--verify", "--deep", "--strict", "-R"])
            .arg(&designated_req)
            .arg(new_app)
            .output()
            .context("verifying Developer ID trust chain on update bundle")?;
        if !req_verify.status.success() {
            let stderr = String::from_utf8_lossy(&req_verify.stderr);
            bail!(
                "update bundle failed Apple Developer ID trust verification: {}",
                stderr.trim()
            );
        }
    }

    // Verify sealed Info.plist version matches the expected release and is strictly newer
    // than the running version to prevent downgrade/rollback attacks and update loops.
    let info_plist = new_app.join("Contents/Info.plist");
    let plist_xml = Command::new("/usr/bin/plutil")
        .args(["-convert", "xml1", "-o", "-"])
        .arg(&info_plist)
        .output()
        .context("reading update bundle Info.plist")?;
    if !plist_xml.status.success() {
        let stderr = String::from_utf8_lossy(&plist_xml.stderr);
        bail!("reading update Info.plist failed: {}", stderr.trim());
    }
    let xml_str = String::from_utf8_lossy(&plist_xml.stdout);
    let (short_ver, bundle_ver) = parse_info_plist_versions(&xml_str);
    let short_ver = short_ver.context("update bundle Info.plist missing CFBundleShortVersionString")?;
    let bundle_ver = bundle_ver.context("update bundle Info.plist missing CFBundleVersion")?;
    if short_ver != expected_version || bundle_ver != expected_version {
        bail!(
            "update bundle Info.plist version mismatch (expected {expected_version}, got CFBundleShortVersionString={short_ver}, CFBundleVersion={bundle_ver})"
        );
    }
    if !is_newer_version(&short_ver, CURRENT_VERSION) {
        bail!(
            "refusing to install update bundle {short_ver} which is not newer than current {CURRENT_VERSION}"
        );
    }

    Ok(())
}

#[cfg(target_os = "macos")]
fn verify_macos_dmg_bundle(
    dmg_path: &Path,
    current_app: Option<&Path>,
    version: &str,
) -> anyhow::Result<()> {
    use std::process::Command;

    struct MountGuard {
        mount_point: PathBuf,
        attached: bool,
    }
    impl Drop for MountGuard {
        fn drop(&mut self) {
            let detached = if self.attached {
                Command::new("/usr/bin/hdiutil")
                    .args(["detach", "-force", "-quiet"])
                    .arg(&self.mount_point)
                    .status()
                    .is_ok_and(|s| s.success())
            } else {
                true
            };
            if detached {
                let _ = std::fs::remove_dir(&self.mount_point);
            }
        }
    }

    let nonce = random_nonce_hex()?;
    let mount_point = dmg_path
        .parent()
        .unwrap_or_else(|| Path::new("/tmp"))
        .join(format!("mnt-{nonce}"));
    paths::private_dir(&mount_point)?;

    let mut guard = MountGuard {
        mount_point: mount_point.clone(),
        attached: false,
    };

    let attach = Command::new("/usr/bin/hdiutil")
        .args([
            "attach",
            "-nobrowse",
            "-noautoopen",
            "-readonly",
            "-quiet",
            "-mountpoint",
        ])
        .arg(&mount_point)
        .arg(dmg_path)
        .output()
        .context("running hdiutil attach")?;
    if !attach.status.success() {
        let stderr = String::from_utf8_lossy(&attach.stderr);
        bail!("mounting update DMG failed: {}", stderr.trim());
    }
    guard.attached = true;

    let new_app = mount_point.join("Agent Superviser.app");
    let meta = std::fs::symlink_metadata(&new_app)
        .context("mounted DMG does not contain Agent Superviser.app")?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        bail!("Agent Superviser.app inside DMG is not a regular application bundle");
    }

    verify_macos_app_bundle_signature_and_version(&new_app, current_app, version)?;
    drop(guard);
    Ok(())
}

#[cfg(target_os = "macos")]
fn prune_stale_staged_bundles(parent: &Path) {
    let Ok(entries) = std::fs::read_dir(parent) else {
        return;
    };
    for entry in entries.flatten() {
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        if name.starts_with(".Agent Superviser.app.update-")
            || name.starts_with(".Agent Superviser.app.backup-")
        {
            let path = entry.path();
            if std::fs::symlink_metadata(&path)
                .is_ok_and(|m| !m.file_type().is_symlink() && m.is_dir())
            {
                let _ = std::fs::remove_dir_all(&path);
            }
        }
    }
}

#[cfg(target_os = "macos")]
fn stage_macos_bundle_from_dmg(
    dmg_path: &Path,
    current_app: &Path,
    version: &str,
) -> anyhow::Result<PathBuf> {
    use std::process::Command;

    struct MountGuard {
        mount_point: PathBuf,
        attached: bool,
    }
    impl Drop for MountGuard {
        fn drop(&mut self) {
            let detached = if self.attached {
                Command::new("/usr/bin/hdiutil")
                    .args(["detach", "-force", "-quiet"])
                    .arg(&self.mount_point)
                    .status()
                    .is_ok_and(|s| s.success())
            } else {
                true
            };
            if detached {
                let _ = std::fs::remove_dir(&self.mount_point);
            }
        }
    }

    let nonce = random_nonce_hex()?;
    let mount_point = dmg_path
        .parent()
        .unwrap_or_else(|| Path::new("/tmp"))
        .join(format!("mnt-{nonce}"));
    paths::private_dir(&mount_point)?;

    let mut guard = MountGuard {
        mount_point: mount_point.clone(),
        attached: false,
    };

    let attach = Command::new("/usr/bin/hdiutil")
        .args([
            "attach",
            "-nobrowse",
            "-noautoopen",
            "-readonly",
            "-quiet",
            "-mountpoint",
        ])
        .arg(&mount_point)
        .arg(dmg_path)
        .output()
        .context("running hdiutil attach")?;
    if !attach.status.success() {
        let stderr = String::from_utf8_lossy(&attach.stderr);
        bail!("mounting update DMG failed: {}", stderr.trim());
    }
    guard.attached = true;

    let new_app = mount_point.join("Agent Superviser.app");
    let meta = std::fs::symlink_metadata(&new_app)
        .context("mounted DMG does not contain Agent Superviser.app")?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        bail!("Agent Superviser.app inside DMG is not a regular application bundle");
    }

    verify_macos_app_bundle_signature_and_version(&new_app, Some(current_app), version)?;

    let parent = current_app
        .parent()
        .context("current app bundle has no parent directory")?;
    prune_stale_staged_bundles(parent);
    let safe_ver: String = version
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
        .collect();
    let staged_app = parent.join(format!(".Agent Superviser.app.update-{safe_ver}-{nonce}"));
    if staged_app.exists() {
        let _ = std::fs::remove_dir_all(&staged_app);
    }

    let copy = Command::new("/usr/bin/ditto")
        .arg(&new_app)
        .arg(&staged_app)
        .output()
        .context("staging update bundle with ditto")?;
    if !copy.status.success() {
        let _ = std::fs::remove_dir_all(&staged_app);
        let stderr = String::from_utf8_lossy(&copy.stderr);
        bail!("copying update bundle failed: {}", stderr.trim());
    }

    drop(guard);
    Ok(staged_app)
}

fn random_nonce_hex() -> anyhow::Result<String> {
    let mut bytes = [0u8; 8];
    getrandom::fill(&mut bytes)
        .map_err(|e| anyhow::anyhow!("generating random update nonce failed: {e}"))?;
    Ok(hex::encode(bytes))
}

/// Spawns a detached helper process to swap the staged `.app` bundle into place once the current
/// process exits cleanly, and relaunch the updated application.
///
/// The caller should immediately initiate a clean application quit after this returns `Ok(())`.
pub fn launch_staged_update_and_relaunch(staged: &StagedAppUpdate) -> anyhow::Result<()> {
    match staged {
        StagedAppUpdate::MacosAppBundle {
            version,
            current_app,
            staged_app,
            ..
        } => {
            #[cfg(target_os = "macos")]
            {
                use std::os::unix::process::CommandExt;
                use std::process::{Command, Stdio};

                let meta = std::fs::symlink_metadata(staged_app).with_context(|| {
                    format!("staged update bundle is missing at {}", staged_app.display())
                })?;
                if meta.file_type().is_symlink() || !meta.is_dir() {
                    bail!(
                        "staged update bundle is not a regular directory at {}",
                        staged_app.display()
                    );
                }
                // Re-verify the staged bundle's signature, Team ID, and Info.plist version right
                // before spawning the swap helper to close the staging-to-swap TOCTOU window.
                verify_macos_app_bundle_signature_and_version(
                    staged_app,
                    Some(current_app),
                    version,
                )
                .context("re-verifying staged update bundle before relaunch")?;
                let cur_team = Command::new("/usr/bin/codesign")
                    .args(["-dvv"])
                    .arg(current_app)
                    .output()
                    .ok()
                    .filter(|o| o.status.success())
                    .and_then(|o| parse_codesign_team_id(&String::from_utf8_lossy(&o.stderr)));
                let designated_req = developer_id_codesign_requirement(cur_team.as_deref());
                let parent = current_app
                    .parent()
                    .context("current app bundle has no parent directory")?;
                let backup_app = parent.join(format!(
                    ".Agent Superviser.app.backup-{}",
                    random_nonce_hex()?
                ));
                let pid = std::process::id().to_string();

                // Positional arguments ($1..$5) avoid all shell interpolation/injection.
                let script = r#"
pid="$1"
current="$2"
staged="$3"
backup="$4"
req="$5"
i=0
while kill -0 "$pid" 2>/dev/null; do
  i=$((i + 1))
  if [ "$i" -ge 900 ]; then
    exit 1
  fi
  /bin/sleep 0.1
done
/usr/bin/codesign --verify --deep --strict -R "$req" "$staged" || exit 1
/bin/mv "$current" "$backup" || exit 1
if ! /bin/mv "$staged" "$current"; then
  /bin/mv "$backup" "$current" 2>/dev/null || true
  exit 1
fi
/bin/rm -rf "$backup" 2>/dev/null || true
/usr/bin/xattr -dr com.apple.quarantine "$current" 2>/dev/null || true
/usr/bin/open -n "$current"
"#;
                let mut cmd = Command::new("/bin/sh");
                cmd.arg("-c")
                    .arg(script)
                    .arg("superviser-updater")
                    .arg(&pid)
                    .arg(current_app)
                    .arg(staged_app)
                    .arg(&backup_app)
                    .arg(&designated_req)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null());
                // Detach into its own process group so exiting the parent never signals the helper.
                cmd.process_group(0);
                cmd.spawn().context("spawning macOS update relaunch helper")?;
                Ok(())
            }
            #[cfg(not(target_os = "macos"))]
            {
                let _ = (version, current_app, staged_app);
                bail!("in-place .app bundle updates are only supported on macOS");
            }
        }
        StagedAppUpdate::InstallerFile { .. } => {
            bail!("installer file cannot be relaunched in place; open the downloaded installer instead");
        }
    }
}

/// Least free disk space a background update download leaves room for.
const BACKGROUND_DOWNLOAD_MIN_FREE: u64 = 2 * 1024 * 1024 * 1024;
/// Assumed download size when a release doesn't say.
const BACKGROUND_DOWNLOAD_ASSUMED_SIZE: u64 = 512 * 1024 * 1024;

/// Whether `free` bytes leave room for a background download of `asset_size` bytes: the
/// download, its unpacked copy and some slack (at least 2 GB). Unknown free space doesn't block.
pub fn has_room_for_background_download(free: Option<u64>, asset_size: Option<u64>) -> bool {
    let Some(free) = free else {
        return true;
    };
    let need = asset_size
        .unwrap_or(BACKGROUND_DOWNLOAD_ASSUMED_SIZE)
        .saturating_mul(3)
        .max(BACKGROUND_DOWNLOAD_MIN_FREE);
    free >= need
}

/// Why an available update shouldn't download in the background, if it shouldn't: this copy
/// can't replace itself (a `cargo run` build or a read-only location, where the user installs by
/// hand anyway), the release has no verified installer, or the disk is nearly full.
pub fn background_download_blocker(paths: &Paths, release: &AppReleaseInfo) -> Option<String> {
    if !can_self_replace_bundle() {
        return Some("this copy can't update itself in place".into());
    }
    if !release.has_verified_installer() {
        return Some("the release has no verified installer".into());
    }
    let free = crate::installed::available_space(&paths.app_update_cache_dir());
    if !has_room_for_background_download(free, release.asset_size) {
        return Some(format!(
            "only {} of disk space is free",
            crate::memory_pressure::format_memory(free.unwrap_or(0))
        ));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn background_download_needs_room_for_the_download_and_slack() {
        const GB: u64 = 1024 * 1024 * 1024;
        assert!(has_room_for_background_download(None, Some(GB)), "unknown free space");
        assert!(!has_room_for_background_download(Some(GB), Some(100 * 1024 * 1024)));
        assert!(has_room_for_background_download(Some(2 * GB), Some(100 * 1024 * 1024)));
        assert!(!has_room_for_background_download(Some(2 * GB), Some(GB)), "needs 3x");
        assert!(has_room_for_background_download(Some(3 * GB), Some(GB)));
        assert!(has_room_for_background_download(Some(2 * GB), None));
    }

    #[test]
    fn semver_ordering_handles_stable_and_prerelease() {
        assert!(is_newer_version("0.9.0", "0.8.0"));
        assert!(is_newer_version("v0.8.1", "0.8.0"));
        assert!(is_newer_version("1.0.0", "0.99.99"));
        assert!(!is_newer_version("0.8.0", "0.8.0"));
        assert!(!is_newer_version("0.7.9", "0.8.0"));
        assert!(is_newer_version("0.8.0", "0.8.0-rc.1"));
        assert!(!is_newer_version("0.8.0-rc.1", "0.8.0"));
        assert!(is_newer_version("0.8.0-alpha.10", "0.8.0-alpha.2"));
        assert!(is_newer_version("0.8.0-beta.1", "0.8.0-alpha.9"));
        assert!(is_prerelease_version("0.9.0-beta.1"));
        assert!(!is_prerelease_version("0.9.0"));
    }

    #[test]
    fn parses_sha256sums_correctly() {
        let sum = "933d0ac3a2725b55c5a672f616f2169a35ef071d559323f1de818e7eaeb99b3e";
        let body = format!(
            "# comment\n{sum}  Agent-Superviser_0.9.0_aarch64.dmg\n0000000000000000000000000000000000000000000000000000000000000000  other.dmg\n"
        );
        assert_eq!(
            parse_sha256sums_for(&body, "Agent-Superviser_0.9.0_aarch64.dmg").as_deref(),
            Some(sum)
        );
        assert!(parse_sha256sums_for(&body, "missing.dmg").is_none());
    }

    #[test]
    fn selects_newest_matching_release_respecting_prerelease_and_url_prefix() {
        let valid_sha = "a".repeat(64);
        let releases = vec![
            GitHubRelease {
                tag_name: "v0.9.0-beta.1".into(),
                name: Some("Beta".into()),
                body: Some("Beta notes".into()),
                draft: false,
                prerelease: true,
                published_at: Some("2026-12-20T00:00:00Z".into()),
                html_url: Some(format!("{APP_RELEASE_PAGE_PREFIX}v0.9.0-beta.1")),
                assets: vec![GitHubAsset {
                    name: "Agent-Superviser_0.9.0-beta.1_aarch64.dmg".into(),
                    browser_download_url: format!(
                        "{APP_DOWNLOAD_PREFIX}v0.9.0-beta.1/Agent-Superviser_0.9.0-beta.1_aarch64.dmg"
                    ),
                    size: 50_000_000,
                    digest: Some(format!("sha256:{valid_sha}")),
                }],
            },
            GitHubRelease {
                tag_name: "v0.8.5".into(),
                name: Some("Agent Superviser 0.8.5".into()),
                body: Some("- Bug fixes".into()),
                draft: false,
                prerelease: false,
                published_at: Some("2026-12-19T12:00:00Z".into()),
                html_url: Some(format!("{APP_RELEASE_PAGE_PREFIX}v0.8.5")),
                assets: vec![
                    GitHubAsset {
                        name: "Agent-Superviser_0.8.5_aarch64.dmg".into(),
                        browser_download_url: format!(
                            "{APP_DOWNLOAD_PREFIX}v0.8.5/Agent-Superviser_0.8.5_aarch64.dmg"
                        ),
                        size: 48_000_000,
                        digest: None,
                    },
                    GitHubAsset {
                        name: "SHA256SUMS.txt".into(),
                        browser_download_url: format!(
                            "{APP_DOWNLOAD_PREFIX}v0.8.5/SHA256SUMS.txt"
                        ),
                        size: 128,
                        digest: None,
                    },
                ],
            },
            GitHubRelease {
                tag_name: "v0.9.9".into(),
                name: Some("Draft".into()),
                body: None,
                draft: true,
                prerelease: false,
                published_at: None,
                html_url: None,
                assets: vec![],
            },
        ];

        // Stable channel ignores prereleases and drafts, picks 0.8.5 + SHA256SUMS fallback URL.
        let (stable, sum_url) =
            select_newest_release(&releases, "0.8.0", false, Some("aarch64")).unwrap();
        assert_eq!(stable.version, "0.8.5");
        assert!(!stable.prerelease);
        assert_eq!(
            stable.asset_name.as_deref(),
            Some("Agent-Superviser_0.8.5_aarch64.dmg")
        );
        assert!(sum_url.is_some());

        // Pre-release opt-in picks 0.9.0-beta.1 with inline digest.
        let (pre, pre_sum) =
            select_newest_release(&releases, "0.8.0", true, Some("aarch64")).unwrap();
        assert_eq!(pre.version, "0.9.0-beta.1");
        assert!(pre.has_verified_installer());
        assert!(pre_sum.is_none());

        // Already up to date returns None.
        assert!(select_newest_release(&releases, "0.9.0", true, Some("aarch64")).is_none());
    }

    #[test]
    fn parses_codesign_identifiers() {
        let sample = "\
Executable=/Applications/Agent Superviser.app/Contents/MacOS/agent-superviser-gpui
Identifier=me.aagedal.AgentSuperviser
Format=app bundle with Mach-O thin (arm64)
TeamIdentifier=ABC1234567
";
        assert_eq!(
            parse_codesign_bundle_id(sample).as_deref(),
            Some("me.aagedal.AgentSuperviser")
        );
        assert_eq!(parse_codesign_team_id(sample).as_deref(), Some("ABC1234567"));

        let adhoc = "Identifier=me.aagedal.AgentSuperviser\nTeamIdentifier=not set\n";
        assert!(parse_codesign_team_id(adhoc).is_none());
    }

    #[test]
    fn builds_literal_codesign_requirement_with_equals_prefix() {
        let with_team = developer_id_codesign_requirement(Some("3R5QGG9DW6"));
        assert!(with_team.starts_with("=anchor apple generic "));
        assert!(with_team.contains("certificate leaf[subject.OU] = \"3R5QGG9DW6\""));

        let without_team = developer_id_codesign_requirement(None);
        assert!(without_team.starts_with("=anchor apple generic "));
        assert!(!without_team.contains("subject.OU"));
    }

    #[test]
    fn app_update_state_persists_and_prunes_already_installed_versions() {
        let dir = std::env::temp_dir().join(format!(
            "superviser-app-update-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let paths = Paths::at(&dir);

        let st = AppUpdateState {
            last_checked_secs: 1_700_000_000,
            available: Some(AppReleaseInfo {
                version: "99.0.0".into(),
                tag: "v99.0.0".into(),
                name: "Agent Superviser 99.0.0".into(),
                notes: "Huge release".into(),
                published_at: None,
                html_url: format!("{APP_RELEASE_PAGE_PREFIX}v99.0.0"),
                prerelease: false,
                asset_name: None,
                asset_url: None,
                asset_sha256: None,
                asset_size: None,
            }),
            last_error: None,
        };
        st.save(&paths).unwrap();
        let loaded = AppUpdateState::load(&paths);
        assert_eq!(loaded.available.as_ref().unwrap().version, "99.0.0");
        assert!(!loaded.is_due(1_700_000_100));
        assert!(loaded.is_due(1_700_000_000 + DAILY_INTERVAL_SECS));

        // Saving an older/equal version gets pruned automatically on load.
        let stale = AppUpdateState {
            last_checked_secs: 1_700_000_000,
            available: Some(AppReleaseInfo {
                version: CURRENT_VERSION.into(),
                tag: format!("v{CURRENT_VERSION}"),
                name: "Current".into(),
                notes: String::new(),
                published_at: None,
                html_url: format!("{APP_RELEASE_PAGE_PREFIX}v{CURRENT_VERSION}"),
                prerelease: false,
                asset_name: None,
                asset_url: None,
                asset_sha256: None,
                asset_size: None,
            }),
            last_error: None,
        };
        stale.save(&paths).unwrap();
        assert!(AppUpdateState::load(&paths).available.is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn semver_rejects_invalid_and_traversal_inputs() {
        assert!(SemVer::parse("1.2").is_none());
        assert!(SemVer::parse("..").is_none());
        assert!(SemVer::parse(".").is_none());
        assert!(SemVer::parse("1.2.3-").is_none());
        assert!(SemVer::parse("1.2.3-a/../../evil").is_none());
        assert!(SemVer::parse("1.2.3+../../evil").is_none());
        assert!(SemVer::parse("1.2.3+").is_none());
        assert!(SemVer::parse("1.2.3+build..1").is_none());
        // Valid build metadata parses and compares equal to bare version.
        let with_meta = SemVer::parse("1.2.3+build.123").unwrap();
        let bare = SemVer::parse("1.2.3").unwrap();
        assert_eq!(with_meta, bare);
    }

    #[test]
    fn sha256sums_handles_malformed_lines_and_binary_star_prefix() {
        let sum = "933d0ac3a2725b55c5a672f616f2169a35ef071d559323f1de818e7eaeb99b3e";
        let body = format!(
            "single_token_divider\n\n# comment\nnot_a_hash  Agent-Superviser_0.9.0_aarch64.dmg\n{sum} *Agent-Superviser_0.9.0_aarch64.dmg\n"
        );
        assert_eq!(
            parse_sha256sums_for(&body, "Agent-Superviser_0.9.0_aarch64.dmg").as_deref(),
            Some(sum)
        );
        assert_eq!(
            parse_digest_sha256(Some(&format!("sha256:{}", sum.to_uppercase()))).as_deref(),
            Some(sum)
        );
        assert!(parse_digest_sha256(Some("md5:abc")).is_none());
        assert!(parse_digest_sha256(Some("sha256:short")).is_none());
    }

    #[test]
    fn trusted_url_and_asset_name_reject_traversal_and_untrusted_hosts() {
        assert!(!is_safe_asset_name(""));
        assert!(!is_safe_asset_name("."));
        assert!(!is_safe_asset_name(".."));
        assert!(!is_safe_asset_name("a/b.dmg"));
        assert!(!is_safe_asset_name("a\\b.dmg"));
        assert!(is_safe_asset_name("Agent-Superviser_0.9.0_aarch64.dmg"));

        assert!(is_trusted_url(
            &format!("{APP_DOWNLOAD_PREFIX}v0.9.0/Agent-Superviser_0.9.0_aarch64.dmg"),
            APP_DOWNLOAD_PREFIX
        ));
        // Dot-segment and backslash path traversal must be rejected after URL normalization.
        assert!(!is_trusted_url(
            &format!("{APP_DOWNLOAD_PREFIX}../../../../attacker/repo/releases/download/v1/x.dmg"),
            APP_DOWNLOAD_PREFIX
        ));
        assert!(!is_trusted_url(
            &format!("{APP_DOWNLOAD_PREFIX}..\\..\\..\\..\\attacker\\repo\\x.dmg"),
            APP_DOWNLOAD_PREFIX
        ));
        assert!(!is_trusted_url(
            "http://github.com/aagedal/Aagedal_Agent_Superviser/releases/download/v1/x.dmg",
            APP_DOWNLOAD_PREFIX
        ));
        assert!(is_trusted_redirect_host("objects.githubusercontent.com"));
        assert!(is_trusted_redirect_host("github.com"));
        assert!(is_trusted_redirect_host("codeload.github.com"));
        assert!(!is_trusted_redirect_host("evil.example.com"));
        assert!(!is_trusted_redirect_host("notgithubusercontent.com"));
        assert!(!is_trusted_redirect_host("evilgithub.com"));
    }

    #[tokio::test]
    async fn download_and_stage_rejects_traversal_version_and_untrusted_urls() {
        let dir = std::env::temp_dir().join(format!(
            "superviser-app-update-reject-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let paths = Paths::at(&dir);
        let cancel = AtomicBool::new(false);
        let valid_sha = "a".repeat(64);

        let traversal_release = AppReleaseInfo {
            version: "..".into(),
            tag: "v..".into(),
            name: "Bad".into(),
            notes: String::new(),
            published_at: None,
            html_url: format!("{APP_RELEASE_PAGE_PREFIX}v1.0.0"),
            prerelease: false,
            asset_name: Some("Agent-Superviser_0.9.0_aarch64.dmg".into()),
            asset_url: Some(format!(
                "{APP_DOWNLOAD_PREFIX}v0.9.0/Agent-Superviser_0.9.0_aarch64.dmg"
            )),
            asset_sha256: Some(valid_sha.clone()),
            asset_size: None,
        };
        let err = download_and_stage_update(&paths, &traversal_release, &cancel, |_, _| {}, || {})
            .await
            .unwrap_err();
        assert!(err.to_string().contains("invalid release version"));

        let dot_seg_url_release = AppReleaseInfo {
            version: "0.9.0".into(),
            asset_url: Some(format!(
                "{APP_DOWNLOAD_PREFIX}../../../../attacker/repo/releases/download/v1/x.dmg"
            )),
            ..traversal_release.clone()
        };
        assert!(!dot_seg_url_release.has_verified_installer());
        let err = download_and_stage_update(&paths, &dot_seg_url_release, &cancel, |_, _| {}, || {})
            .await
            .unwrap_err();
        assert!(err.to_string().contains("untrusted"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parses_info_plist_bundle_versions_and_blocks_url_traversal() {
        let plist = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>CFBundleShortVersionString</key>
	<string>1.0.2</string>
	<key>CFBundleVersion</key>
	<string>1.0.2</string>
</dict>
</plist>"#;
        assert_eq!(
            parse_info_plist_versions(plist),
            (Some("1.0.2".into()), Some("1.0.2".into()))
        );
        // Also verify against the real workspace Info.plist file.
        let repo_plist = include_str!("../../../app-gpui/Info.plist");
        let (short_ver, bundle_ver) = parse_info_plist_versions(repo_plist);
        assert_eq!(short_ver.as_deref(), Some(CURRENT_VERSION));
        assert_eq!(bundle_ver.as_deref(), Some(CURRENT_VERSION));
        assert!(is_trusted_url(
            "https://github.com/aagedal/Aagedal_Agent_Superviser/releases/download/v1.0.0/Agent-Superviser_1.0.0_aarch64.dmg",
            APP_DOWNLOAD_PREFIX
        ));
        assert!(!is_trusted_url(
            "https://github.com/aagedal/Aagedal_Agent_Superviser/releases/download/../../../../evil/repo/x.dmg",
            APP_DOWNLOAD_PREFIX
        ));
        assert!(build_trusted_updater_http_client(Duration::from_secs(10), true).is_ok());
    }
}
