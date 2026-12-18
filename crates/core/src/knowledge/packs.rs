//! Offline Agent Guide & Skill Packs: curated Markdown guide collections (starting with
//! `GoogleChrome/modern-web-guidance`) and user-imported local Markdown folders, indexed and
//! searched in pure Rust with BM25 — zero Node.js, zero GPU memory, 100% offline.

use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use anyhow::{Context, bail};
use flate2::read::GzDecoder;
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use url::Url;

use super::download::DownloadProgress;
use super::html::DEFAULT_MAX_CHARS;
use super::opds::{SearchHit, sanitize_key};
use super::server::ArticleContent;
use super::{KnowledgeSettings, now_unix_secs, parse_iso_date_secs};
use crate::paths::Paths;

/// Prefix used in `knowledge_search` / `knowledge_read` `book` fields to distinguish Agent Guide
/// Packs from Kiwix ZIM book identifiers.
pub const PACK_BOOK_PREFIX: &str = "pack:";

/// Maximum size of a single extracted Markdown/text file (2 MiB).
const MAX_SINGLE_FILE_BYTES: u64 = 2 * 1024 * 1024;
/// Maximum total extracted bytes for one guide pack (64 MiB).
const MAX_TOTAL_PACK_BYTES: u64 = 64 * 1024 * 1024;
/// Maximum number of files extracted for one guide pack.
const MAX_PACK_FILES: usize = 10_000;
/// Maximum downloaded tarball size (64 MiB).
const MAX_TARBALL_BYTES: u64 = 64 * 1024 * 1024;
/// Maximum decompressed tar stream size (256 MiB).
const MAX_DECOMPRESSED_TAR_BYTES: u64 = MAX_TOTAL_PACK_BYTES * 4;
/// Maximum PAX or GNU long-filename metadata payload size (64 KiB).
const MAX_TAR_METADATA_BYTES: u64 = 64 * 1024;

static PACK_LOCKS: OnceLock<Mutex<HashMap<String, std::sync::Weak<tokio::sync::Mutex<()>>>>> =
    OnceLock::new();
static STAGING_SEQ: AtomicU64 = AtomicU64::new(1);

fn pack_install_lock(key: &str) -> Arc<tokio::sync::Mutex<()>> {
    let mut map = PACK_LOCKS
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    map.retain(|_, v| v.strong_count() > 0);
    if let Some(existing) = map.get(key).and_then(std::sync::Weak::upgrade) {
        return existing;
    }
    let lock = Arc::new(tokio::sync::Mutex::new(()));
    map.insert(key.to_string(), Arc::downgrade(&lock));
    lock
}

struct StagingCleanup {
    dir: Option<PathBuf>,
}

impl StagingCleanup {
    fn new(dir: PathBuf) -> Self {
        Self { dir: Some(dir) }
    }

    fn disarm(&mut self) {
        self.dir = None;
    }
}

impl Drop for StagingCleanup {
    fn drop(&mut self) {
        if let Some(dir) = self.dir.take() {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

/// Formats the `book` identifier used for a guide pack in `knowledge_search` / `knowledge_read`.
pub fn pack_book_id(key: &str) -> String {
    format!("{PACK_BOOK_PREFIX}{key}")
}

/// Extracts the pack `key` from a `book` identifier if it starts with [`PACK_BOOK_PREFIX`].
pub fn strip_pack_book_id(book: &str) -> Option<&str> {
    book.trim().strip_prefix(PACK_BOOK_PREFIX)
}

/// A curated offline Agent Guide Pack offered in Settings → Knowledge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CuratedGuidePack {
    pub key: &'static str,
    pub title: &'static str,
    pub tagline: &'static str,
    /// Concise topic summary injected into tool/prompt descriptions so agents know when to consult
    /// this pack without adding system-prompt bloat.
    pub topic_hint: &'static str,
    /// GitHub `owner/repo` hosting the built Markdown guides.
    pub repo: &'static str,
    pub license: &'static str,
    /// Approximate download size in MB for UI display before querying GitHub.
    pub approx_size_mb: u64,
    pub recommended: bool,
}

/// Hand-picked Agent Guide / Skill Packs verified for compact, high-signal offline agent guidance.
pub const CURATED_GUIDE_PACKS: &[CuratedGuidePack] = &[CuratedGuidePack {
    key: "modern-web-guidance",
    title: "Modern Web Guidance",
    tagline: "Modern HTML, CSS, DOM, accessibility, forms, Core Web Vitals & Baseline Web APIs (Chrome, Edge, Mozilla/MDN)",
    topic_hint: "modern HTML, CSS, DOM, accessibility, forms, Core Web Vitals, and Baseline Web APIs",
    repo: "GoogleChrome/modern-web-guidance",
    license: "Apache-2.0",
    approx_size_mb: 2,
    recommended: true,
}];

/// Looks up a curated guide pack by `key`.
pub fn curated_guide_pack(key: &str) -> Option<&'static CuratedGuidePack> {
    CURATED_GUIDE_PACKS.iter().find(|p| p.key == key)
}

/// Resolved remote release/commit metadata for a GitHub-hosted guide pack.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteGuidePack {
    pub key: String,
    pub repo: String,
    pub title: String,
    pub summary: String,
    pub topic_hint: String,
    pub version: String,
    pub released_at: Option<String>,
    pub tarball_url: String,
    pub approx_size_bytes: u64,
}

/// An installed offline Agent Guide Pack (downloaded from GitHub or linked from a local folder).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstalledGuidePack {
    pub key: String,
    pub title: String,
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub topic_hint: String,
    #[serde(default)]
    pub source_repo: Option<String>,
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default)]
    pub released_at: Option<String>,
    #[serde(default)]
    pub downloaded_at_secs: u64,
    pub path: PathBuf,
    #[serde(default)]
    pub guide_count: usize,
    #[serde(default)]
    pub size_bytes: u64,
    #[serde(default)]
    pub sha256: Option<String>,
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// `true` for app-managed packs inside `<data>/knowledge/packs/`; `false` for externally
    /// linked local Markdown folders (which are never deleted from disk by the app).
    #[serde(default = "default_true")]
    pub managed: bool,
}

fn default_true() -> bool {
    true
}

impl InstalledGuidePack {
    pub fn book_id(&self) -> String {
        pack_book_id(&self.key)
    }

    pub fn age_days(&self, now_secs: u64) -> Option<u32> {
        let origin = self
            .released_at
            .as_deref()
            .and_then(parse_iso_date_secs)
            .or((self.downloaded_at_secs > 0).then_some(self.downloaded_at_secs))?;
        Some((now_secs.saturating_sub(origin) / 86_400) as u32)
    }

    pub fn is_stale(&self, settings: &KnowledgeSettings, now_secs: u64) -> bool {
        let Some(limit_days) = settings.stale_after_days else {
            return false;
        };
        self.age_days(now_secs).is_some_and(|days| days >= limit_days)
    }
}

/// Per-pack outcome of an update/staleness check.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PackUpdateStatus {
    UpToDate {
        key: String,
        age_days: Option<u32>,
    },
    UpdateAvailable {
        key: String,
        title: String,
        installed_version: Option<String>,
        age_days: Option<u32>,
        past_threshold: bool,
        latest: Box<RemoteGuidePack>,
    },
    AgingOffline {
        key: String,
        title: String,
        installed_version: Option<String>,
        age_days: u32,
    },
}

/// Builds a GitHub-friendly reqwest client for resolving/downloading guide packs.
pub fn github_http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(120))
        .dns_resolver(std::sync::Arc::new(super::opds::SsrfSafeDnsResolver::new(false)))
        .redirect(super::opds::ssrf_safe_redirect_policy(true, false))
        .user_agent(concat!("AgentSuperviser/", env!("CARGO_PKG_VERSION")))
        .build()
        .expect("GitHub HTTP client")
}

fn is_valid_github_segment(seg: &str) -> bool {
    !seg.is_empty()
        && seg != "."
        && seg != ".."
        && !seg.contains("..")
        && seg
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

/// Resolves the latest release (or default-branch HEAD commit if the repo has no formal release)
/// for a GitHub-hosted guide pack.
pub async fn resolve_github_pack(
    http: &reqwest::Client,
    key: &str,
    repo: &str,
    title: &str,
    summary: &str,
    topic_hint: &str,
    approx_size_bytes: u64,
) -> anyhow::Result<RemoteGuidePack> {
    let repo = repo.trim().trim_matches('/');
    let parts: Vec<&str> = repo.split('/').collect();
    if parts.len() != 2 || !parts.iter().all(|p| is_valid_github_segment(p)) {
        bail!("invalid GitHub repository `{repo}` (expected owner/repo)");
    }
    let (owner, name) = (parts[0], parts[1]);

    // 1. Prefer the latest formal GitHub Release when published.
    let release_url = format!("https://api.github.com/repos/{owner}/{name}/releases/latest");
    let release_resp = http
        .get(&release_url)
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
        .with_context(|| format!("checking latest release for {repo}"))?;

    if release_resp.status().is_success() {
        let json: serde_json::Value = release_resp
            .json()
            .await
            .context("parsing GitHub release JSON")?;
        if let Some(tag) = json["tag_name"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
            let released_at = json["published_at"]
                .as_str()
                .or_else(|| json["created_at"].as_str())
                .map(str::to_string);
            let tarball_url = match json["tarball_url"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
                Some(u) => u.to_string(),
                None => {
                    let mut url = Url::parse("https://api.github.com/repos")?;
                    url.path_segments_mut()
                        .map_err(|_| anyhow::anyhow!("invalid GitHub base URL"))?
                        .extend([owner, name, "tarball", tag]);
                    url.into()
                }
            };
            super::opds::validate_remote_url(&tarball_url, true, false)
                .context("GitHub release tarball URL failed safety check")?;
            return Ok(RemoteGuidePack {
                key: sanitize_key(key),
                repo: repo.to_string(),
                title: title.to_string(),
                summary: summary.to_string(),
                topic_hint: topic_hint.to_string(),
                version: tag.to_string(),
                released_at,
                tarball_url,
                approx_size_bytes,
            });
        }
    }

    // 2. Fall back to the default branch HEAD commit so repos distributed via `main` still work
    //    and get deterministic commit-SHA version tracking for update checks.
    let repo_meta_url = format!("https://api.github.com/repos/{owner}/{name}");
    let repo_json: serde_json::Value = http
        .get(&repo_meta_url)
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
        .with_context(|| format!("fetching repository metadata for {repo}"))?
        .error_for_status()
        .with_context(|| format!("GitHub repository `{repo}` unavailable"))?
        .json()
        .await
        .context("parsing GitHub repository JSON")?;
    let branch = repo_json["default_branch"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("main");

    let mut commit_url = Url::parse("https://api.github.com/repos")?;
    commit_url
        .path_segments_mut()
        .map_err(|_| anyhow::anyhow!("invalid GitHub base URL"))?
        .extend([owner, name, "commits", branch]);
    let commit_json: serde_json::Value = http
        .get(commit_url)
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
        .with_context(|| format!("fetching latest commit for {repo}@{branch}"))?
        .error_for_status()
        .with_context(|| format!("latest commit unavailable for {repo}@{branch}"))?
        .json()
        .await
        .context("parsing GitHub commit JSON")?;

    let full_sha = commit_json["sha"]
        .as_str()
        .map(str::trim)
        .filter(|s| (7..=64).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_hexdigit()))
        .context("GitHub commit payload missing valid hex sha")?;
    let short_sha = &full_sha[..full_sha.len().min(12)];
    let released_at = commit_json["commit"]["committer"]["date"]
        .as_str()
        .or_else(|| commit_json["commit"]["author"]["date"].as_str())
        .map(str::to_string);
    let tarball_url = format!("https://codeload.github.com/{owner}/{name}/tar.gz/{full_sha}");
    super::opds::validate_remote_url(&tarball_url, true, false)
        .context("GitHub commit tarball URL failed safety check")?;

    Ok(RemoteGuidePack {
        key: sanitize_key(key),
        repo: repo.to_string(),
        title: title.to_string(),
        summary: summary.to_string(),
        topic_hint: topic_hint.to_string(),
        version: short_sha.to_string(),
        released_at,
        tarball_url,
        approx_size_bytes,
    })
}

/// Checks whether a newer release/commit is available for an installed GitHub-backed guide pack.
pub async fn check_pack_update(
    http: &reqwest::Client,
    pack: &InstalledGuidePack,
    settings: &KnowledgeSettings,
    now_secs: u64,
) -> PackUpdateStatus {
    let age_days = pack.age_days(now_secs);
    let Some(repo) = pack.source_repo.as_deref().filter(|s| !s.is_empty()) else {
        return PackUpdateStatus::UpToDate {
            key: pack.key.clone(),
            age_days,
        };
    };

    let resolved = resolve_github_pack(
        http,
        &pack.key,
        repo,
        &pack.title,
        &pack.summary,
        &pack.topic_hint,
        pack.size_bytes.max(1_000_000),
    )
    .await;

    match resolved {
        Ok(latest) => {
            let version_changed = pack
                .version
                .as_deref()
                .is_none_or(|cur| cur != latest.version);
            if version_changed {
                PackUpdateStatus::UpdateAvailable {
                    key: pack.key.clone(),
                    title: pack.title.clone(),
                    installed_version: pack.version.clone(),
                    age_days,
                    past_threshold: pack.is_stale(settings, now_secs),
                    latest: Box::new(latest),
                }
            } else {
                PackUpdateStatus::UpToDate {
                    key: pack.key.clone(),
                    age_days,
                }
            }
        }
        Err(_) => {
            if pack.is_stale(settings, now_secs)
                && let Some(days) = age_days
            {
                PackUpdateStatus::AgingOffline {
                    key: pack.key.clone(),
                    title: pack.title.clone(),
                    installed_version: pack.version.clone(),
                    age_days: days,
                }
            } else {
                PackUpdateStatus::UpToDate {
                    key: pack.key.clone(),
                    age_days,
                }
            }
        }
    }
}

/// Downloads a resolved [`RemoteGuidePack`] tarball, computes its SHA-256, extracts only safe
/// Markdown/text files into `<data>/knowledge/packs/<key>/`, and returns the installed record.
pub async fn download_and_extract_pack(
    http: &reqwest::Client,
    paths: &Paths,
    remote: &RemoteGuidePack,
    cancel: &Arc<AtomicBool>,
    mut on_progress: impl FnMut(DownloadProgress),
) -> anyhow::Result<InstalledGuidePack> {
    if cancel.load(Ordering::Relaxed) {
        bail!("cancelled");
    }

    let parsed_url = super::opds::validate_remote_url(&remote.tarball_url, true, false)
        .with_context(|| format!("refusing unsafe tarball URL for {}", remote.title))?;
    let key = sanitize_key(&remote.key);
    let lock = pack_install_lock(&key);
    let _guard = lock.lock().await;

    let response = http
        .get(parsed_url)
        .send()
        .await
        .with_context(|| format!("downloading guide pack {}", remote.title))?
        .error_for_status()
        .with_context(|| format!("HTTP error downloading {}", remote.title))?;
    super::opds::validate_remote_url_parsed(response.url(), true, false)
        .with_context(|| format!("guide pack {} redirected to disallowed URL", remote.title))?;

    let total = response
        .content_length()
        .unwrap_or(remote.approx_size_bytes);
    let mut stream = response.bytes_stream();
    let mut archive_bytes = Vec::new();
    let mut hasher = Sha256::new();
    let mut done: u64 = 0;

    while let Some(chunk) = stream.next().await {
        if cancel.load(Ordering::Relaxed) {
            bail!("cancelled");
        }
        let chunk = chunk.context("reading guide pack archive stream")?;
        done = done.saturating_add(chunk.len() as u64);
        if done > MAX_TARBALL_BYTES {
            bail!(
                "guide pack archive exceeds maximum allowed size ({} MiB)",
                MAX_TARBALL_BYTES / (1024 * 1024)
            );
        }
        hasher.update(&chunk);
        archive_bytes.extend_from_slice(&chunk);
        on_progress(DownloadProgress {
            bytes_done: done,
            bytes_total: total.max(done),
        });
    }

    let sha256 = hex::encode(hasher.finalize());
    let packs_root = paths.knowledge_packs_dir();
    let key_clone = key.clone();
    let remote_title = remote.title.clone();
    let (final_dir, guide_count, extracted_bytes) = tokio::task::spawn_blocking(move || -> anyhow::Result<(PathBuf, usize, u64)> {
        std::fs::create_dir_all(&packs_root)
            .with_context(|| format!("creating {}", packs_root.display()))?;

        let seq = STAGING_SEQ.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let staging = packs_root.join(format!(".{key_clone}.staging-{}-{pid}-{seq}", now_unix_secs()));
        if staging.exists() {
            let _ = std::fs::remove_dir_all(&staging);
        }
        std::fs::create_dir_all(&staging)?;
        let mut staging_cleanup = StagingCleanup::new(staging.clone());

        let stats = extract_markdown_tar_gz(&archive_bytes, &staging)?;
        if stats.markdown_files == 0 {
            bail!(
                "downloaded archive for `{remote_title}` contained no Markdown guides",
            );
        }
        let extracted_bytes = stats.total_bytes;

        // Validate by indexing the staged directory before swapping into place.
        let index = GuidePackIndex::load_dir(&key_clone, &remote_title, &staging)?;
        let guide_count = index.len();
        if guide_count == 0 {
            bail!(
                "downloaded archive for `{remote_title}` contained no usable guides",
            );
        }

        let final_dir = packs_root.join(&key_clone);
        let backup_dir = packs_root.join(format!(".{key_clone}.old-{}-{pid}-{seq}", now_unix_secs()));
        if backup_dir.exists() {
            let _ = std::fs::remove_dir_all(&backup_dir);
        }
        let had_existing = final_dir.exists();
        if had_existing {
            std::fs::rename(&final_dir, &backup_dir)
                .with_context(|| format!("backing up previous pack {}", final_dir.display()))?;
        }
        if let Err(err) = std::fs::rename(&staging, &final_dir) {
            if had_existing {
                let _ = std::fs::rename(&backup_dir, &final_dir);
            }
            return Err(err).with_context(|| format!("activating pack {}", final_dir.display()));
        }
        staging_cleanup.disarm();
        if had_existing {
            let _ = std::fs::remove_dir_all(&backup_dir);
        }
        Ok((final_dir, guide_count, extracted_bytes))
    })
    .await
    .context("pack extraction task panicked")??;

    Ok(InstalledGuidePack {
        key,
        title: remote.title.clone(),
        summary: remote.summary.clone(),
        topic_hint: remote.topic_hint.clone(),
        source_repo: Some(remote.repo.clone()),
        version: Some(remote.version.clone()),
        released_at: remote.released_at.clone(),
        downloaded_at_secs: now_unix_secs(),
        path: final_dir,
        guide_count,
        size_bytes: extracted_bytes,
        sha256: Some(sha256),
        enabled: true,
        managed: true,
    })
}

/// Statistics returned by [`extract_markdown_tar_gz`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExtractStats {
    pub files: usize,
    pub markdown_files: usize,
    pub total_bytes: u64,
}

struct BoundedTarReader<R> {
    inner: R,
    remaining: u64,
}

impl<R: Read> Read for BoundedTarReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if self.remaining == 0 {
            let mut probe = [0u8; 1];
            let got = self.inner.read(&mut probe)?;
            if got > 0 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "decompressed tar archive exceeds maximum allowed size",
                ));
            }
            return Ok(0);
        }
        let cap = (self.remaining as usize).min(buf.len());
        let got = self.inner.read(&mut buf[..cap])?;
        self.remaining -= got as u64;
        Ok(got)
    }
}

fn read_header_block<R: Read>(reader: &mut R, buf: &mut [u8; 512]) -> anyhow::Result<bool> {
    let mut read_total = 0usize;
    while read_total < buf.len() {
        let n = reader
            .read(&mut buf[read_total..])
            .context("decompressing .tar.gz archive")?;
        if n == 0 {
            if read_total == 0 {
                return Ok(false);
            }
            bail!("truncated tar header");
        }
        read_total += n;
    }
    Ok(true)
}

fn skip_exact<R: Read>(reader: &mut R, mut n: u64) -> anyhow::Result<()> {
    let mut scratch = [0u8; 8192];
    while n > 0 {
        let want = (n as usize).min(scratch.len());
        let got = reader
            .read(&mut scratch[..want])
            .context("decompressing .tar.gz archive")?;
        if got == 0 {
            bail!("truncated tar entry");
        }
        n -= got as u64;
    }
    Ok(())
}

fn read_exact_bounded<R: Read>(reader: &mut R, size: u64) -> anyhow::Result<Vec<u8>> {
    let size_usize = usize::try_from(size).context("tar entry size exceeds usize")?;
    let mut data = vec![0u8; size_usize];
    let mut offset = 0usize;
    while offset < size_usize {
        let got = reader
            .read(&mut data[offset..])
            .context("decompressing .tar.gz archive")?;
        if got == 0 {
            bail!("truncated tar entry");
        }
        offset += got;
    }
    Ok(data)
}

/// Extracts only safe Markdown/text documentation files from a `.tar.gz` archive into `dest_dir`.
///
/// Hardened for untrusted archives:
/// - Streams POSIX ustar, PAX extended headers (`path=`), and GNU longname (`L`) entries.
/// - Strips a single top-level directory prefix (GitHub tarball layout).
/// - Ignores symlinks, hardlinks, devices, FIFOs, and non-doc extensions (no executables/scripts).
/// - Rejects path traversal (`..`, absolute paths, NUL bytes) and caps file count and total size.
pub fn extract_markdown_tar_gz(tar_gz: &[u8], dest_dir: &Path) -> anyhow::Result<ExtractStats> {
    extract_tar_gz_filtered(tar_gz, dest_dir, is_safe_pack_doc_path)
}

/// Extracts safe skill files (`SKILL.md`, Markdown docs, config files, and companion scripts) from
/// a GitHub `.tar.gz` archive into `dest_dir`, using the same path-traversal, symlink, and size
/// guards as [`extract_markdown_tar_gz`].
pub fn extract_skill_repo_tar_gz(tar_gz: &[u8], dest_dir: &Path) -> anyhow::Result<ExtractStats> {
    extract_tar_gz_filtered(tar_gz, dest_dir, is_safe_skill_repo_path)
}

fn extract_tar_gz_filtered(
    tar_gz: &[u8],
    dest_dir: &Path,
    allow_path: fn(&Path) -> bool,
) -> anyhow::Result<ExtractStats> {
    let mut reader = BoundedTarReader {
        inner: GzDecoder::new(tar_gz),
        remaining: MAX_DECOMPRESSED_TAR_BYTES,
    };

    let mut pax_path: Option<String> = None;
    let mut gnu_long_path: Option<String> = None;
    let mut files = 0usize;
    let mut markdown_files = 0usize;
    let mut total_bytes = 0u64;
    let mut header = [0u8; 512];

    while read_header_block(&mut reader, &mut header)? {
        // Two consecutive zero blocks mark end-of-archive.
        if header.iter().all(|&b| b == 0) {
            break;
        }

        let size = parse_tar_size(&header[124..136])
            .context("invalid size field in tar header")?;
        let typeflag = header[156];
        let padded_size = size
            .checked_next_multiple_of(512)
            .context("tar entry size overflow")?;
        let pad_bytes = padded_size - size;

        match typeflag {
            b'x' => {
                // PAX extended header for the next entry.
                if size > MAX_TAR_METADATA_BYTES {
                    bail!("PAX extended header exceeds maximum allowed size");
                }
                let data = read_exact_bounded(&mut reader, size)?;
                skip_exact(&mut reader, pad_bytes)?;
                pax_path = parse_pax_path(&data);
                continue;
            }
            b'g' => {
                // Global PAX header (e.g. GitHub `pax_global_header` commit comment) — skip.
                skip_exact(&mut reader, padded_size)?;
                continue;
            }
            b'L' => {
                // GNU long filename for the next entry.
                if size > MAX_TAR_METADATA_BYTES {
                    bail!("GNU longname header exceeds maximum allowed size");
                }
                let data = read_exact_bounded(&mut reader, size)?;
                skip_exact(&mut reader, pad_bytes)?;
                let end = data.iter().position(|&b| b == 0).unwrap_or(data.len());
                gnu_long_path = Some(String::from_utf8_lossy(&data[..end]).into_owned());
                continue;
            }
            b'0' | 0 => {
                // Regular file.
            }
            _ => {
                // Directory, symlink, hardlink, FIFO, etc. — reset per-entry overrides and skip.
                pax_path = None;
                gnu_long_path = None;
                skip_exact(&mut reader, padded_size)?;
                continue;
            }
        }

        // Always consume both per-entry overrides so neither leaks to the following entry.
        let pax = pax_path.take();
        let gnu = gnu_long_path.take();
        let raw_path = pax.or(gnu).unwrap_or_else(|| parse_ustar_path(&header));

        let Some(rel_path) = sanitize_tar_entry_path(&raw_path) else {
            skip_exact(&mut reader, padded_size)?;
            continue;
        };
        if !allow_path(&rel_path) || size > MAX_SINGLE_FILE_BYTES {
            skip_exact(&mut reader, padded_size)?;
            continue;
        }
        if files >= MAX_PACK_FILES {
            bail!("guide pack exceeds maximum file count ({MAX_PACK_FILES})");
        }
        if total_bytes.saturating_add(size) > MAX_TOTAL_PACK_BYTES {
            bail!(
                "guide pack exceeds maximum extracted size ({} MiB)",
                MAX_TOTAL_PACK_BYTES / (1024 * 1024)
            );
        }

        let data = read_exact_bounded(&mut reader, size)?;
        skip_exact(&mut reader, pad_bytes)?;

        let out_path = dest_dir.join(&rel_path);
        if let Some(parent) = out_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&out_path, &data)?;
        files += 1;
        total_bytes = total_bytes.saturating_add(size);
        if is_markdown_path(&rel_path) {
            markdown_files += 1;
        }
    }

    Ok(ExtractStats {
        files,
        markdown_files,
        total_bytes,
    })
}

fn parse_tar_size(field: &[u8]) -> anyhow::Result<u64> {
    if field.first().copied() == Some(0x80) {
        // Base-256 (GNU/POSIX big-endian) size encoding. Reject values overflowing u64.
        if field.len() > 9 && field[1..field.len() - 8].iter().any(|&b| b != 0) {
            bail!("tar entry size overflows u64");
        }
        let mut val = 0u64;
        for &b in &field[1..] {
            val = (val << 8) | u64::from(b);
        }
        return Ok(val);
    }
    let s = std::str::from_utf8(field)
        .unwrap_or("")
        .trim_matches(|c: char| c == '\0' || c.is_ascii_whitespace());
    if s.is_empty() {
        return Ok(0);
    }
    u64::from_str_radix(s, 8).context("parsing octal tar size")
}

fn parse_ustar_path(header: &[u8]) -> String {
    let name_bytes = &header[0..100];
    let name_end = name_bytes.iter().position(|&b| b == 0).unwrap_or(100);
    let name = String::from_utf8_lossy(&name_bytes[..name_end]);

    let prefix_bytes = &header[345..500];
    let prefix_end = prefix_bytes.iter().position(|&b| b == 0).unwrap_or(prefix_bytes.len());
    let prefix = String::from_utf8_lossy(&prefix_bytes[..prefix_end]);

    if prefix.is_empty() {
        name.into_owned()
    } else {
        format!("{prefix}/{name}")
    }
}

fn parse_pax_path(mut rest: &[u8]) -> Option<String> {
    while !rest.is_empty() {
        let space = rest.iter().position(|&b| b == b' ')?;
        let len: usize = std::str::from_utf8(&rest[..space]).ok()?.parse().ok()?;
        if len <= space + 1 || len > rest.len() {
            break;
        }
        let record = &rest[space + 1..len];
        if let Some(val) = record.strip_prefix(b"path=") {
            let text = std::str::from_utf8(val).ok()?;
            return Some(text.trim_end_matches('\n').to_string());
        }
        rest = &rest[len..];
    }
    None
}

/// Strips the leading archive root folder (GitHub tarballs wrap everything in `<repo>-<sha>/`)
/// and validates every remaining path component.
fn sanitize_tar_entry_path(raw: &str) -> Option<PathBuf> {
    if raw.contains('\0') {
        return None;
    }
    let trimmed = raw.trim().trim_start_matches("./");
    if trimmed.is_empty() || trimmed.starts_with('/') {
        return None;
    }
    let mut parts: Vec<&str> = trimmed.split('/').filter(|s| !s.is_empty()).collect();
    if parts.len() < 2 {
        return None;
    }
    // Strip the top-level GitHub archive root segment (`<repo>-<ref>/...`).
    parts.remove(0);

    let mut clean = PathBuf::new();
    for seg in parts {
        if seg == "." || seg == ".." || seg.contains('\\') || seg.contains(':') {
            return None;
        }
        clean.push(seg);
    }
    if clean.as_os_str().is_empty() {
        None
    } else {
        Some(clean)
    }
}

fn is_markdown_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("md") || e.eq_ignore_ascii_case("markdown"))
}

fn is_safe_pack_doc_path(path: &Path) -> bool {
    // Skip hidden folders/files (except `.agents/skills/...` if a repo stores skills there),
    // node_modules, and evaluation/test fixtures.
    let mut components = path.components().peekable();
    let mut first = true;
    while let Some(comp) = components.next() {
        let Component::Normal(seg) = comp else {
            return false;
        };
        let s = seg.to_string_lossy();
        let is_last = components.peek().is_none();
        if !is_last {
            if matches!(
                s.as_ref(),
                ".git" | ".github" | "node_modules" | "target" | "targets" | "evals" | "tests" | "test"
            ) {
                return false;
            }
            if first && s.starts_with('.') && s != ".agents" {
                return false;
            }
        }
        first = false;
    }

    if is_markdown_path(path) {
        return true;
    }
    let fname = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("");
    matches!(
        fname.to_ascii_uppercase().as_str(),
        "LICENSE" | "LICENSE.TXT" | "NOTICE" | "NOTICE.TXT"
    )
}

fn is_safe_skill_repo_path(path: &Path) -> bool {
    let mut components = path.components().peekable();
    let mut first = true;
    let mut in_scripts_dir = false;
    while let Some(comp) = components.next() {
        let Component::Normal(seg) = comp else {
            return false;
        };
        let s = seg.to_string_lossy();
        let is_last = components.peek().is_none();
        if !is_last {
            if matches!(
                s.as_ref(),
                ".git" | ".github" | "node_modules" | "target" | "targets" | "evals" | "tests" | "test"
            ) {
                return false;
            }
            if first
                && s.starts_with('.')
                && !matches!(s.as_ref(), ".agents" | ".claude" | ".entropy" | ".opencode")
            {
                return false;
            }
            if s.eq_ignore_ascii_case("scripts") || s.eq_ignore_ascii_case("bin") {
                in_scripts_dir = true;
            }
        }
        first = false;
    }

    if is_markdown_path(path) {
        return true;
    }
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        return matches!(
            ext.to_ascii_lowercase().as_str(),
            "txt" | "json" | "yaml" | "yml" | "toml" | "py" | "sh" | "bash" | "zsh" | "js" | "mjs" | "ts"
        );
    }
    let fname = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    if matches!(
        fname.to_ascii_uppercase().as_str(),
        "LICENSE" | "LICENSE.TXT" | "NOTICE" | "NOTICE.TXT"
    ) {
        return true;
    }
    // Allow extensionless helper scripts inside a `scripts/` or `bin/` directory (e.g. `pr-wait`).
    in_scripts_dir && !fname.is_empty() && !fname.starts_with('.')
}

// ── Pure-Rust Markdown Guide Pack Indexer & BM25 Search ──────────────────────

/// Parsed YAML frontmatter subset from a Markdown guide.
#[derive(Debug, Default, Clone)]
struct GuideFrontmatter {
    name: Option<String>,
    title: Option<String>,
    description: Option<String>,
    category: Option<String>,
    keywords: Vec<String>,
    draft: Option<String>,
}

/// One indexed Markdown guide inside a [`GuidePackIndex`].
#[derive(Debug, Clone)]
pub struct IndexedGuide {
    /// Forward-slash relative path inside the pack root (e.g. `skills/modern-web-guidance/guides/dialog.md`).
    pub rel_path: String,
    /// Absolute path on disk.
    pub abs_path: PathBuf,
    /// Stable guide identifier (frontmatter `name`, parent dir for `guide.md`, or file stem).
    pub slug: String,
    pub title: String,
    pub description: String,
    pub keywords: Vec<String>,
    pub headings: Vec<String>,
    pub body_len: usize,
    pub term_freqs: HashMap<String, u32>,
    pub title_terms: HashSet<String>,
    pub keyword_terms: HashSet<String>,
    pub heading_terms: HashSet<String>,
}

/// One ranked search hit returned by [`GuidePackIndex::search`].
#[derive(Debug, Clone)]
pub struct PackSearchHit {
    pub score: f64,
    pub hit: SearchHit,
}

/// In-memory BM25 search index over one offline Agent Guide Pack directory.
#[derive(Debug)]
pub struct GuidePackIndex {
    pub key: String,
    pub title: String,
    pub root: PathBuf,
    guides: Vec<IndexedGuide>,
    doc_freqs: HashMap<String, usize>,
    avg_doc_len: f64,
}

impl GuidePackIndex {
    /// Walks `root`, parses all usable Markdown guides, and builds an in-memory BM25 index.
    pub fn load_dir(key: &str, title: &str, root: &Path) -> anyhow::Result<Self> {
        if !root.is_dir() {
            bail!("guide pack directory does not exist: {}", root.display());
        }
        let mut raw_files = Vec::new();
        collect_markdown_files(root, root, &mut raw_files)?;
        raw_files.sort();

        // Separate real guide files from repo-level boilerplate (`README.md`, `CONTRIBUTING.md`,
        // `SKILL.md`, `expectations.md`, etc.) so search hits actual guides when they exist,
        // while still supporting small custom folders that only contain a `README.md` or `SKILL.md`.
        let mut primary_files = Vec::new();
        let mut fallback_files = Vec::new();
        for abs in raw_files {
            let Ok(rel) = abs.strip_prefix(root) else {
                continue;
            };
            if is_boilerplate_markdown(rel) {
                fallback_files.push(abs);
            } else {
                primary_files.push(abs);
            }
        }
        let chosen = if primary_files.is_empty() {
            fallback_files
        } else {
            primary_files
        };

        let mut guides = Vec::new();
        let mut indexed_bytes: u64 = 0;
        for abs in chosen {
            let Ok(meta) = std::fs::metadata(&abs) else {
                continue;
            };
            if meta.len() > MAX_SINGLE_FILE_BYTES {
                continue;
            }
            if indexed_bytes.saturating_add(meta.len()) > MAX_TOTAL_PACK_BYTES {
                break;
            }
            let Ok(content) = std::fs::read_to_string(&abs) else {
                continue;
            };
            indexed_bytes = indexed_bytes.saturating_add(meta.len());
            let Ok(rel) = abs.strip_prefix(root) else {
                continue;
            };
            if let Some(guide) = parse_indexed_guide(rel, &abs, &content) {
                guides.push(guide);
            }
        }

        let mut doc_freqs: HashMap<String, usize> = HashMap::new();
        let mut total_len = 0usize;
        for g in &guides {
            total_len += g.body_len;
            for term in g.term_freqs.keys() {
                *doc_freqs.entry(term.clone()).or_insert(0) += 1;
            }
        }
        let avg_doc_len = if guides.is_empty() {
            1.0
        } else {
            (total_len as f64 / guides.len() as f64).max(1.0)
        };

        Ok(Self {
            key: key.to_string(),
            title: title.to_string(),
            root: root.to_path_buf(),
            guides,
            doc_freqs,
            avg_doc_len,
        })
    }

    pub fn len(&self) -> usize {
        self.guides.len()
    }

    pub fn is_empty(&self) -> bool {
        self.guides.is_empty()
    }

    /// Computes total byte size of all indexed files under `root`.
    pub fn total_bytes(&self) -> u64 {
        self.guides
            .iter()
            .filter_map(|g| std::fs::metadata(&g.abs_path).ok().map(|m| m.len()))
            .sum()
    }

    /// Runs a BM25 + field-boosted search across all guides in this pack.
    pub fn search(&self, query: &str, limit: usize) -> Vec<PackSearchHit> {
        let q_trimmed = query.trim();
        if q_trimmed.is_empty() || self.guides.is_empty() || limit == 0 {
            return Vec::new();
        }
        let q_lower = q_trimmed.to_ascii_lowercase();
        let q_terms = tokenize(q_trimmed);
        if q_terms.is_empty() {
            return Vec::new();
        }
        let unique_q: Vec<&String> = {
            let mut seen = HashSet::new();
            q_terms
                .iter()
                .filter(|t| seen.insert((*t).as_str()))
                .collect()
        };

        let n = self.guides.len() as f64;
        let k1 = 1.2_f64;
        let b = 0.75_f64;
        let book = pack_book_id(&self.key);

        let mut scored: Vec<(f64, &IndexedGuide)> = Vec::new();
        for g in &self.guides {
            let mut bm25 = 0.0_f64;
            let mut matched_terms = 0usize;
            let dl = (g.body_len as f64).max(1.0);

            for term in &unique_q {
                let tf = g.term_freqs.get(term.as_str()).copied().unwrap_or(0) as f64;
                if tf > 0.0 {
                    matched_terms += 1;
                    let df = self.doc_freqs.get(term.as_str()).copied().unwrap_or(1) as f64;
                    let idf = ((n - df + 0.5) / (df + 0.5) + 1.0).ln();
                    bm25 += idf * (tf * (k1 + 1.0)) / (tf + k1 * (1.0 - b + b * dl / self.avg_doc_len));
                }
                if g.title_terms.contains(term.as_str()) {
                    bm25 += 3.5;
                }
                if g.keyword_terms.contains(term.as_str()) {
                    bm25 += 3.0;
                }
                if g.heading_terms.contains(term.as_str()) {
                    bm25 += 1.5;
                }
            }

            if matched_terms == 0 && bm25 <= 0.0 {
                continue;
            }

            // Reward exact slug / phrase matches strongly.
            let slug_lower = g.slug.to_ascii_lowercase();
            let title_lower = g.title.to_ascii_lowercase();
            if slug_lower == q_lower || title_lower == q_lower {
                bm25 += 25.0;
            } else if slug_lower.contains(&q_lower) || title_lower.contains(&q_lower) {
                bm25 += 8.0;
            }

            // Reward higher query term coverage.
            let coverage = matched_terms as f64 / unique_q.len() as f64;
            bm25 *= 0.65 + 0.35 * coverage;

            scored.push((bm25, g));
        }

        scored.sort_by(|a, b| {
            b.0.partial_cmp(&a.0)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.1.slug.cmp(&b.1.slug))
        });

        scored
            .into_iter()
            .take(limit)
            .map(|(score, g)| {
                let snippet = if !g.description.is_empty() {
                    g.description.clone()
                } else if !g.headings.is_empty() {
                    g.headings.iter().take(4).cloned().collect::<Vec<_>>().join(" · ")
                } else {
                    g.rel_path.clone()
                };
                PackSearchHit {
                    score,
                    hit: SearchHit {
                        book: book.clone(),
                        book_title: self.title.clone(),
                        path: g.rel_path.clone(),
                        title: g.title.clone(),
                        snippet,
                        word_count: Some(g.body_len as u64),
                        local_url: reqwest::Url::from_file_path(&g.abs_path)
                            .map(String::from)
                            .unwrap_or_else(|()| format!("file://{}", g.abs_path.display())),
                    },
                }
            })
            .collect()
    }

    /// Resolves a guide by relative path or slug to its indexed entry.
    pub fn find_guide(&self, path_or_slug: &str) -> Option<&IndexedGuide> {
        let norm = path_or_slug
            .trim()
            .trim_start_matches('/')
            .trim_start_matches("./");
        if norm.is_empty() {
            return None;
        }
        self.guides
            .iter()
            .find(|g| g.rel_path == norm)
            .or_else(|| {
                self.guides
                    .iter()
                    .find(|g| g.slug.eq_ignore_ascii_case(norm))
            })
            .or_else(|| {
                let lower = norm.to_ascii_lowercase();
                self.guides.iter().find(|g| {
                    g.rel_path.to_ascii_lowercase().ends_with(&format!("/{lower}"))
                        || g.rel_path
                            .to_ascii_lowercase()
                            .ends_with(&format!("/{lower}.md"))
                })
            })
    }

    /// Resolves a guide path/slug to a validated on-disk file path inside this pack.
    pub fn resolve_file_path(&self, path_or_slug: &str) -> Option<PathBuf> {
        if let Some(g) = self.find_guide(path_or_slug) {
            return Some(g.abs_path.clone());
        }
        // Also allow reading a non-indexed Markdown file (like `SKILL.md`) safely within root.
        let clean = sanitize_relative_subpath(path_or_slug)?;
        let candidate = self.root.join(&clean);
        if candidate.is_file() && is_markdown_path(&candidate) {
            let root_canon = std::fs::canonicalize(&self.root).ok()?;
            let cand_canon = std::fs::canonicalize(&candidate).ok()?;
            if cand_canon.starts_with(&root_canon) {
                return Some(cand_canon);
            }
        }
        None
    }

    /// Reads one guide as clean Markdown, optionally slicing to a `section` heading and capping at
    /// `max_chars` (matching [`KiwixClient::read_article`] output format).
    pub fn read_guide(
        &self,
        path_or_slug: &str,
        section: Option<&str>,
        max_chars: Option<usize>,
    ) -> anyhow::Result<ArticleContent> {
        let (rel_path, abs_path, fallback_title) = if let Some(g) = self.find_guide(path_or_slug) {
            (g.rel_path.clone(), g.abs_path.clone(), g.title.clone())
        } else if let Some(abs) = self.resolve_file_path(path_or_slug) {
            let rel = abs
                .strip_prefix(&self.root)
                .ok()
                .or_else(|| {
                    let root_canon = std::fs::canonicalize(&self.root).ok()?;
                    abs.strip_prefix(&root_canon).ok()
                })
                .map(path_to_forward_slashes)
                .unwrap_or_else(|| path_or_slug.to_string());
            (rel, abs, path_or_slug.to_string())
        } else {
            bail!(
                "Guide `{path_or_slug}` not found in pack `{}`.",
                self.title
            );
        };

        let meta = std::fs::metadata(&abs_path)
            .with_context(|| format!("inspecting guide {}", abs_path.display()))?;
        if meta.len() > MAX_SINGLE_FILE_BYTES {
            bail!(
                "Guide `{rel_path}` exceeds maximum allowed file size ({} MiB).",
                MAX_SINGLE_FILE_BYTES / (1024 * 1024)
            );
        }
        let raw = std::fs::read_to_string(&abs_path)
            .with_context(|| format!("reading guide {}", abs_path.display()))?;
        let (fm, body) = split_frontmatter(&raw);
        let headings = extract_headings(body);
        let title = fm
            .title
            .clone()
            .or_else(|| first_h1(body))
            .unwrap_or(fallback_title);

        let mut clean_body = String::new();
        if let Some(desc) = fm.description.as_deref().filter(|s| !s.is_empty()) {
            clean_body.push_str(&format!("> {desc}\n\n"));
        }
        if !fm.keywords.is_empty() {
            clean_body.push_str(&format!("Features/Tags: {}\n\n", fm.keywords.join(", ")));
        }
        clean_body.push_str(body.trim());

        let (selected, matched_section) = match section.map(str::trim).filter(|s| !s.is_empty()) {
            Some(wanted) => match slice_markdown_section(&clean_body, wanted) {
                Some((sec_heading, slice)) => (slice, Some(sec_heading)),
                None => (clean_body, None),
            },
            None => (clean_body, None),
        };

        let cap = max_chars.unwrap_or(DEFAULT_MAX_CHARS);
        let total_chars = selected.chars().count();
        let (content, truncated) = if total_chars > cap {
            let cut = selected
                .char_indices()
                .nth(cap)
                .map_or(selected.len(), |(idx, _)| idx);
            let prefix = &selected[..cut];
            let neat = prefix
                .rfind("\n\n")
                .filter(|&p| p >= cut / 2)
                .or_else(|| prefix.rfind('\n').filter(|&p| p >= cut * 3 / 4))
                .unwrap_or(cut);
            (selected[..neat].trim_end().to_string(), true)
        } else {
            (selected, false)
        };

        Ok(ArticleContent {
            book: pack_book_id(&self.key),
            path: rel_path,
            title,
            headings,
            matched_section,
            content,
            truncated,
            total_chars,
            local_url: reqwest::Url::from_file_path(&abs_path)
                .map(String::from)
                .unwrap_or_else(|()| format!("file://{}", abs_path.display())),
        })
    }
}

const MAX_SCAN_DEPTH: usize = 32;

fn collect_markdown_files(root: &Path, dir: &Path, out: &mut Vec<PathBuf>) -> anyhow::Result<()> {
    collect_markdown_files_depth(root, dir, 0, out)
}

fn collect_markdown_files_depth(root: &Path, dir: &Path, depth: usize, out: &mut Vec<PathBuf>) -> anyhow::Result<()> {
    if depth > MAX_SCAN_DEPTH || out.len() >= MAX_PACK_FILES {
        return Ok(());
    }
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return Ok(()),
    };
    for entry in entries.flatten() {
        if out.len() >= MAX_PACK_FILES {
            break;
        }
        let path = entry.path();
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_symlink() {
            continue;
        }
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if ft.is_dir() {
            if matches!(
                name_str.as_ref(),
                ".git" | ".github" | "node_modules" | "target" | "targets" | "evals" | "tests" | "test"
            ) {
                continue;
            }
            if dir == root && name_str.starts_with('.') && name_str != ".agents" {
                continue;
            }
            collect_markdown_files_depth(root, &path, depth + 1, out)?;
        } else if ft.is_file() && is_markdown_path(&path) {
            out.push(path);
        }
    }
    Ok(())
}

fn is_boilerplate_markdown(rel: &Path) -> bool {
    let fname = rel
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if matches!(
        fname.as_str(),
        "contributing.md"
            | "code_of_conduct.md"
            | "changelog.md"
            | "license.md"
            | "governance.md"
            | "security.md"
            | "expectations.md"
            | "atls.md"
            | "skill.md"
    ) {
        return true;
    }
    // Skip root-level README.md / AGENTS.md / CLAUDE.md when nested guides exist.
    rel.components().count() == 1
        && matches!(fname.as_str(), "readme.md" | "agents.md" | "claude.md")
}

fn parse_indexed_guide(rel: &Path, abs: &Path, content: &str) -> Option<IndexedGuide> {
    let (fm, body) = split_frontmatter(content);
    // Skip unfinished drafts (`draft: true`, `stub`, `wip`, `blocked`).
    if let Some(d) = fm.draft.as_deref() {
        let dl = d.trim().to_ascii_lowercase();
        if !dl.is_empty() && dl != "false" && dl != "no" && dl != "0" {
            return None;
        }
    }

    let rel_path = path_to_forward_slashes(rel);
    let stem = rel
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("guide");
    let slug = fm.name.clone().unwrap_or_else(|| {
        if stem.eq_ignore_ascii_case("guide") || stem.eq_ignore_ascii_case("index") {
            rel.parent()
                .and_then(|p| p.file_name())
                .and_then(|s| s.to_str())
                .unwrap_or(stem)
                .to_string()
        } else {
            stem.to_string()
        }
    });

    let title = fm
        .title
        .clone()
        .or_else(|| first_h1(body))
        .unwrap_or_else(|| humanize_slug(&slug));
    let description = fm
        .description
        .clone()
        .unwrap_or_else(|| first_prose_line(body));
    let headings = extract_headings(body);

    let mut term_freqs: HashMap<String, u32> = HashMap::new();
    let mut add_tokens = |text: &str, weight: u32| {
        for tok in tokenize(text) {
            *term_freqs.entry(tok).or_insert(0) += weight;
        }
    };
    add_tokens(&slug, 2);
    add_tokens(&title, 3);
    add_tokens(&description, 2);
    for kw in &fm.keywords {
        add_tokens(kw, 3);
    }
    if let Some(cat) = &fm.category {
        add_tokens(cat, 2);
    }
    for h in &headings {
        add_tokens(h, 2);
    }
    let body_tokens = tokenize(body);
    let body_len = body_tokens.len().max(1);
    for tok in body_tokens {
        *term_freqs.entry(tok).or_insert(0) += 1;
    }

    let title_terms: HashSet<String> = tokenize(&title)
        .into_iter()
        .chain(tokenize(&slug))
        .collect();
    let keyword_terms: HashSet<String> = fm
        .keywords
        .iter()
        .flat_map(|k| tokenize(k))
        .chain(fm.category.iter().flat_map(|c| tokenize(c)))
        .collect();
    let heading_terms: HashSet<String> = headings.iter().flat_map(|h| tokenize(h)).collect();

    Some(IndexedGuide {
        rel_path,
        abs_path: abs.to_path_buf(),
        slug,
        title,
        description,
        keywords: fm.keywords,
        headings,
        body_len,
        term_freqs,
        title_terms,
        keyword_terms,
        heading_terms,
    })
}

/// Parses a minimal YAML frontmatter block (`---\n...\n---`) without external YAML dependencies.
fn split_frontmatter(text: &str) -> (GuideFrontmatter, &str) {
    let trimmed = text.trim_start_matches('\u{feff}');
    let Some(after_open) = trimmed
        .strip_prefix("---\n")
        .or_else(|| trimmed.strip_prefix("---\r\n"))
    else {
        return (GuideFrontmatter::default(), trimmed);
    };

    let mut end_offset = None;
    let mut offset = 0usize;
    for line in after_open.split_inclusive('\n') {
        let clean = line.trim_end_matches(&['\r', '\n'][..]);
        if clean == "---" {
            end_offset = Some((offset, offset + line.len()));
            break;
        }
        offset += line.len();
    }
    let Some((fm_end, body_start)) = end_offset else {
        return (GuideFrontmatter::default(), trimmed);
    };

    let fm_str = &after_open[..fm_end];
    let body = &after_open[body_start..];
    let mut fm = GuideFrontmatter::default();
    let mut active_list: Option<&str> = None;

    for raw_line in fm_str.lines() {
        let line = raw_line.trim_end();
        if line.trim().is_empty() || line.trim_start().starts_with('#') {
            continue;
        }
        if let Some(item) = line.trim_start().strip_prefix("- ") {
            if matches!(
                active_list,
                Some("web-feature-ids" | "tags" | "keywords" | "features")
            ) {
                let val = unquote_yaml(strip_yaml_comment(item));
                if !val.is_empty() {
                    fm.keywords.push(val);
                }
            }
            continue;
        }
        active_list = None;
        let Some((k, v)) = line.split_once(':') else {
            continue;
        };
        let key = k.trim().to_ascii_lowercase();
        let val_raw = strip_yaml_comment(v.trim());
        match key.as_str() {
            "name" | "id" => {
                let val = unquote_yaml(val_raw);
                if !val.is_empty() {
                    fm.name = Some(val);
                }
            }
            "title" => {
                let val = unquote_yaml(val_raw);
                if !val.is_empty() {
                    fm.title = Some(val);
                }
            }
            "description" | "summary" => {
                let val = unquote_yaml(val_raw);
                if !val.is_empty() {
                    fm.description = Some(val);
                }
            }
            "category" | "discipline" => {
                let val = unquote_yaml(val_raw);
                if !val.is_empty() {
                    fm.category = Some(val);
                }
            }
            "draft" => {
                let val = unquote_yaml(val_raw);
                if !val.is_empty() {
                    fm.draft = Some(val);
                }
            }
            "web-feature-ids" | "tags" | "keywords" | "features" => {
                if val_raw.is_empty() {
                    active_list = Some(match key.as_str() {
                        "web-feature-ids" => "web-feature-ids",
                        "tags" => "tags",
                        "keywords" => "keywords",
                        _ => "features",
                    });
                } else if let Some(inner) = val_raw
                    .strip_prefix('[')
                    .and_then(|s| s.strip_suffix(']'))
                {
                    for item in inner.split(',') {
                        let clean = unquote_yaml(item.trim());
                        if !clean.is_empty() {
                            fm.keywords.push(clean);
                        }
                    }
                } else {
                    let clean = unquote_yaml(val_raw);
                    if !clean.is_empty() {
                        fm.keywords.push(clean);
                    }
                }
            }
            _ => {}
        }
    }

    (fm, body)
}

fn strip_yaml_comment(s: &str) -> &str {
    let bytes = s.as_bytes();
    let mut in_single = false;
    let mut in_double = false;
    for (i, &b) in bytes.iter().enumerate() {
        match b {
            b'\'' if !in_double => in_single = !in_single,
            b'"' if !in_single => in_double = !in_double,
            b'#' if !in_single && !in_double && (i == 0 || bytes[i - 1].is_ascii_whitespace()) => {
                return s[..i].trim();
            }
            _ => {}
        }
    }
    s.trim()
}

fn unquote_yaml(s: &str) -> String {
    let t = s.trim();
    if t.len() >= 2
        && ((t.starts_with('"') && t.ends_with('"')) || (t.starts_with('\'') && t.ends_with('\'')))
    {
        t[1..t.len() - 1].to_string()
    } else {
        t.to_string()
    }
}

fn first_h1(body: &str) -> Option<String> {
    let mut in_fence = false;
    for line in body.lines() {
        let t = line.trim();
        if t.starts_with("```") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            continue;
        }
        if let Some(h) = t.strip_prefix("# ") {
            let clean = h.trim();
            if !clean.is_empty() {
                return Some(clean.to_string());
            }
        }
    }
    None
}

fn extract_headings(body: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut in_fence = false;
    for line in body.lines() {
        let t = line.trim();
        if t.starts_with("```") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            continue;
        }
        let level = t.bytes().take_while(|&b| b == b'#').count();
        if (2..=6).contains(&level) && t.as_bytes().get(level) == Some(&b' ') {
            let clean = t[level + 1..].trim();
            if !clean.is_empty() && !out.iter().any(|h| h == clean) {
                out.push(clean.to_string());
            }
        }
    }
    out
}

fn first_prose_line(body: &str) -> String {
    let mut in_fence = false;
    for line in body.lines() {
        let t = line.trim();
        if t.starts_with("```") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence || t.is_empty() || t.starts_with('#') || t.starts_with('|') || t == "---" {
            continue;
        }
        let clean = t.trim_start_matches("> ").trim();
        if clean.len() >= 16 {
            return clean.chars().take(240).collect();
        }
    }
    String::new()
}

fn slice_markdown_section(markdown: &str, wanted: &str) -> Option<(String, String)> {
    let wanted_lower = wanted.to_ascii_lowercase();
    let lines: Vec<&str> = markdown.lines().collect();
    let mut in_fence = false;
    let mut start_idx: Option<(usize, usize, String)> = None;

    for (idx, line) in lines.iter().enumerate() {
        let t = line.trim();
        if t.starts_with("```") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            continue;
        }
        let level = t.bytes().take_while(|&b| b == b'#').count();
        if (1..=6).contains(&level) && t.as_bytes().get(level) == Some(&b' ') {
            let heading = t[level + 1..].trim();
            let h_lower = heading.to_ascii_lowercase();
            if h_lower == wanted_lower {
                start_idx = Some((idx, level, heading.to_string()));
                break;
            } else if start_idx.is_none() && h_lower.contains(&wanted_lower) {
                start_idx = Some((idx, level, heading.to_string()));
            }
        }
    }

    let (start, start_level, matched_heading) = start_idx?;
    let mut end = lines.len();
    in_fence = false;
    for (idx, line) in lines.iter().enumerate().skip(start + 1) {
        let t = line.trim();
        if t.starts_with("```") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            continue;
        }
        let level = t.bytes().take_while(|&b| b == b'#').count();
        if (1..=start_level).contains(&level) && t.as_bytes().get(level) == Some(&b' ') {
            end = idx;
            break;
        }
    }

    let slice = lines[start..end].join("\n").trim().to_string();
    Some((matched_heading, slice))
}

fn humanize_slug(slug: &str) -> String {
    let words: Vec<String> = slug
        .split(['-', '_', '/'])
        .filter(|s| !s.is_empty())
        .map(|w| {
            let mut chars = w.chars();
            match chars.next() {
                Some(first) => format!("{}{}", first.to_ascii_uppercase(), chars.as_str()),
                None => String::new(),
            }
        })
        .collect();
    if words.is_empty() {
        slug.to_string()
    } else {
        words.join(" ")
    }
}

fn path_to_forward_slashes(path: &Path) -> String {
    path.components()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("/")
}

fn sanitize_relative_subpath(raw: &str) -> Option<PathBuf> {
    if raw.contains('\0') || raw.contains('\\') {
        return None;
    }
    let trimmed = raw.trim().trim_start_matches('/').trim_start_matches("./");
    if trimmed.is_empty() {
        return None;
    }
    let mut out = PathBuf::new();
    for seg in trimmed.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." || seg.contains(':') {
            return None;
        }
        out.push(seg);
    }
    (!out.as_os_str().is_empty()).then_some(out)
}

/// Tokenizes text for BM25 indexing and search, splitting punctuation, hyphens, underscores,
/// and camelCase transitions (`fetchPriority` → `fetch`, `priority`).
fn tokenize(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut prev_lower = false;

    let flush = |cur: &mut String, out: &mut Vec<String>| {
        if cur.len() >= 2 && !is_stopword(cur) {
            out.push(std::mem::take(cur));
        } else {
            cur.clear();
        }
    };

    for ch in text.chars() {
        if ch.is_ascii_alphanumeric() {
            let is_upper = ch.is_ascii_uppercase();
            if is_upper && prev_lower && cur.len() >= 2 {
                flush(&mut cur, &mut out);
            }
            cur.push(ch.to_ascii_lowercase());
            prev_lower = ch.is_ascii_lowercase();
        } else {
            flush(&mut cur, &mut out);
            prev_lower = false;
        }
    }
    flush(&mut cur, &mut out);
    out
}

fn is_stopword(word: &str) -> bool {
    matches!(
        word,
        "the"
            | "and"
            | "for"
            | "that"
            | "with"
            | "this"
            | "from"
            | "your"
            | "you"
            | "are"
            | "not"
            | "but"
            | "can"
            | "use"
            | "using"
            | "into"
            | "when"
            | "have"
            | "will"
            | "should"
            | "only"
            | "also"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::Compression;
    use flate2::write::GzEncoder;
    use std::io::Write;

    fn append_tar_entry(tar: &mut Vec<u8>, path: &str, typeflag: u8, data: &[u8]) {
        let mut header = [0u8; 512];
        let path_bytes = path.as_bytes();
        let copy_len = path_bytes.len().min(100);
        header[..copy_len].copy_from_slice(&path_bytes[..copy_len]);
        header[100..107].copy_from_slice(b"0000644");
        let size_oct = format!("{:011o}", data.len());
        header[124..135].copy_from_slice(size_oct.as_bytes());
        header[156] = typeflag;
        header[257..263].copy_from_slice(b"ustar\0");
        header[263..265].copy_from_slice(b"00");
        header[148..156].copy_from_slice(b"        ");
        let cksum: u32 = header.iter().map(|&b| u32::from(b)).sum();
        let ck_str = format!("{cksum:06o}\0 ");
        header[148..156].copy_from_slice(ck_str.as_bytes());

        tar.extend_from_slice(&header);
        tar.extend_from_slice(data);
        let pad = (512 - (data.len() % 512)) % 512;
        tar.resize(tar.len() + pad, 0);
    }

    fn make_tar_gz(entries: &[(&str, u8, &[u8])]) -> Vec<u8> {
        let mut tar = Vec::new();
        for &(path, tf, data) in entries {
            append_tar_entry(&mut tar, path, tf, data);
        }
        tar.resize(tar.len() + 1024, 0);
        let mut enc = GzEncoder::new(Vec::new(), Compression::default());
        enc.write_all(&tar).unwrap();
        enc.finish().unwrap()
    }

    #[test]
    fn extracts_only_safe_markdown_and_rejects_traversal_and_scripts() {
        let archive = make_tar_gz(&[
            (
                "repo-main/skills/modern-web-guidance/guides/popover.md",
                b'0',
                b"---\nname: popover\ndescription: Native Popover API\n---\n# Popover API\nUse `popover` attribute.",
            ),
            ("repo-main/../../evil.md", b'0', b"pwned"),
            ("repo-main/scripts/install.sh", b'0', b"#!/bin/sh\nrm -rf /"),
            ("repo-main/evil-link.md", b'2', b""),
            ("repo-main/LICENSE", b'0', b"Apache-2.0"),
        ]);

        let dir = std::env::temp_dir().join(format!(
            "superviser-pack-tar-test-{}-{}",
            std::process::id(),
            now_unix_secs()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let stats = extract_markdown_tar_gz(&archive, &dir).unwrap();
        assert_eq!(stats.markdown_files, 1);
        assert_eq!(stats.files, 2); // popover.md + LICENSE
        assert!(dir.join("skills/modern-web-guidance/guides/popover.md").is_file());
        assert!(dir.join("LICENSE").is_file());
        assert!(!dir.join("scripts/install.sh").exists());
        assert!(!dir.join("evil-link.md").exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn indexes_frontmatter_skips_drafts_and_ranks_bm25_hits() {
        let dir = std::env::temp_dir().join(format!(
            "superviser-pack-index-test-{}-{}",
            std::process::id(),
            now_unix_secs()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("guides/dialog")).unwrap();
        std::fs::create_dir_all(dir.join("guides/fetch")).unwrap();
        std::fs::create_dir_all(dir.join("guides/wip-draft")).unwrap();

        std::fs::write(
            dir.join("guides/dialog/guide.md"),
            "---\nname: animate-to-from-top-layer\ndescription: Animate native HTML dialog modal backdrops with @starting-style and transition-behavior.\nweb-feature-ids:\n  - dialog\n  - starting-style\n---\n# Animate Dialog Top Layer\n\n## Overview\nUse `<dialog>` with `@starting-style` instead of JS modal libraries.\n\n## Fallback\nBrowsers without `@starting-style` still open the dialog cleanly.\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("guides/fetch/guide.md"),
            "---\nname: background-fetch-priority\ndescription: Deprioritize background data fetches with fetchPriority.\nweb-feature-ids: [fetch-priority, fetch]\n---\n# Background Fetch Priority\n\nPass `priority: 'low'` to `fetch()`.\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("guides/wip-draft/guide.md"),
            "---\nname: unfinished-stub\ndraft: wip\n---\n# Draft\nShould be skipped.",
        )
        .unwrap();

        let index = GuidePackIndex::load_dir("modern-web-guidance", "Modern Web Guidance", &dir).unwrap();
        assert_eq!(index.len(), 2);

        let hits = index.search("animate dialog modal backdrop starting style", 5);
        assert!(!hits.is_empty());
        assert_eq!(hits[0].hit.book, "pack:modern-web-guidance");
        assert_eq!(hits[0].hit.path, "guides/dialog/guide.md");
        assert_eq!(hits[0].hit.title, "Animate Dialog Top Layer");

        // Slug lookup and section slicing both work.
        let article = index
            .read_guide("animate-to-from-top-layer", Some("Fallback"), Some(4000))
            .unwrap();
        assert_eq!(article.matched_section.as_deref(), Some("Fallback"));
        assert!(article.content.contains("still open the dialog cleanly"));
        assert!(!article.content.contains("## Overview"));

        // CamelCase query tokenization matches `fetchPriority`.
        let fetch_hits = index.search("fetchPriority low", 5);
        assert!(!fetch_hits.is_empty());
        assert_eq!(fetch_hits[0].hit.path, "guides/fetch/guide.md");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tar_parser_handles_malformed_pax_overflow_and_dual_overrides_without_panicking() {
        // PAX parser must never panic on inverted ranges or non-UTF8-boundary lengths.
        assert_eq!(parse_pax_path(b"1 a=b\n"), None);
        assert_eq!(parse_pax_path("5 a=\u{00e9}\n".as_bytes()), None);
        assert_eq!(parse_pax_path(b"23 path=repo/docs/a.md\n"), Some("repo/docs/a.md".into()));

        // Base-256 size with non-zero high bytes overflows u64 and must be rejected.
        let mut overflow_field = [0u8; 12];
        overflow_field[0] = 0x80;
        overflow_field[1] = 0x01;
        assert!(parse_tar_size(&overflow_field).is_err());

        // u64::MAX in base-256 must fail gracefully without panicking in next_multiple_of.
        let mut max_tar = vec![0u8; 1536];
        max_tar[0..10].copy_from_slice(b"repo/a.md\0");
        max_tar[124] = 0x80;
        for b in &mut max_tar[128..136] {
            *b = 0xff;
        }
        max_tar[156] = b'0';
        let mut enc = GzEncoder::new(Vec::new(), Compression::default());
        enc.write_all(&max_tar).unwrap();
        let gz = enc.finish().unwrap();
        let dir = std::env::temp_dir().join(format!(
            "superviser-pack-malformed-{}-{}",
            std::process::id(),
            now_unix_secs()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        assert!(extract_markdown_tar_gz(&gz, &dir).is_err());

        // When both PAX 'x' and GNU 'L' precede one entry, GNU 'L' must NOT leak to the next entry.
        let pax_rec = b"25 path=repo/docs/pax.md\n";
        let archive = make_tar_gz(&[
            ("PaxHeader", b'x', pax_rec),
            ("././@LongLink", b'L', b"repo/docs/leaked.md\0"),
            ("repo/ignored.md", b'0', b"# From PAX"),
            ("repo/scripts/evil.sh", b'0', b"#!/bin/sh\necho pwn"),
        ]);
        let stats = extract_markdown_tar_gz(&archive, &dir).unwrap();
        assert_eq!(stats.markdown_files, 1);
        assert!(dir.join("docs/pax.md").is_file());
        assert!(!dir.join("docs/leaked.md").exists());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
