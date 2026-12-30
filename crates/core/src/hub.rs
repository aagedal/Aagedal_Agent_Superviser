//! The parts of the Hugging Face Hub API we use: search, file listings, GGUF headers and
//! verified, resumable downloads.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, bail};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use tokio::io::AsyncWriteExt;

use crate::basalt::{self, BASALT_HEADER_BYTES, BasaltFileInfo, BasaltHeader};
use crate::catalog::ModelFormat;
use crate::gguf::{self, GgufError, GgufInfo};
use crate::hub_segments;
use crate::mlx;
use crate::quant;

pub const ENDPOINT: &str = "https://huggingface.co";

/// First header read; quadrupled until the architecture keys fit, up to `HEADER_MAX`.
const HEADER_FIRST: usize = 1 << 20;
const HEADER_MAX: usize = 64 << 20;

#[derive(Clone)]
pub struct Hub {
    client: reqwest::Client,
    endpoint: String,
    token: Option<String>,
    /// Range requests a large file downloads over at once; 1 means a single stream.
    connections: usize,
    /// Files at least this large use `connections` (a field so tests can lower it).
    parallel_min_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RemoteFile {
    pub path: String,
    pub size: u64,
    /// SHA-256 of the content (the LFS object id); downloads are checked against it.
    pub sha256: Option<String>,
}

/// The files of one quantization, possibly split into shards.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct QuantGroup {
    pub label: String,
    pub files: Vec<RemoteFile>,
    pub size: u64,
}

impl QuantGroup {
    /// The file to load: the only one, or the first shard / Part 1 `.basalt` file.
    pub fn entry_file(&self) -> Option<&RemoteFile> {
        self.files.iter().find(|f| {
            if basalt::is_basalt_file(&f.path) {
                basalt::is_basalt_entry_file(&f.path)
            } else {
                quant::is_entry_file(&f.path)
            }
        })
    }
}

/// Filter passed to [`Hub::search_models`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SearchFormat {
    #[default]
    All,
    Gguf,
    Mlx,
    Basalt,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchHit {
    pub id: String,
    #[serde(default)]
    pub downloads: u64,
    #[serde(default)]
    pub likes: u64,
    #[serde(default, rename = "createdAt")]
    pub created_at: Option<String>,
    /// Weight format detected for this result (`gguf` or `mlx`).
    #[serde(default)]
    pub format: ModelFormat,
}

#[derive(Debug, Clone, Deserialize)]
struct TreeEntry {
    #[serde(rename = "type")]
    kind: String,
    path: String,
    #[serde(default)]
    size: u64,
    lfs: Option<Lfs>,
}

#[derive(Debug, Clone, Deserialize)]
struct Lfs {
    oid: String,
    size: u64,
}

#[derive(Debug, Deserialize)]
pub struct ModelInfo {
    pub id: String,
    pub sha: String,
    #[serde(default)]
    pub gated: serde_json::Value,
}

fn download_lock(dest: &Path) -> Arc<tokio::sync::Mutex<()>> {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock, Weak};
    static LOCKS: OnceLock<Mutex<HashMap<std::path::PathBuf, Weak<tokio::sync::Mutex<()>>>>> = OnceLock::new();
    let map = LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
    guard.retain(|_, v| v.strong_count() > 0);
    if let Some(existing) = guard.get(dest).and_then(Weak::upgrade) {
        return existing;
    }
    let lock = Arc::new(tokio::sync::Mutex::new(()));
    guard.insert(dest.to_path_buf(), Arc::downgrade(&lock));
    lock
}

impl Hub {
    pub fn new(token: Option<String>) -> Self {
        let client = reqwest::Client::builder()
            .user_agent(concat!("agent-superviser/", env!("CARGO_PKG_VERSION")))
            .https_only(true)
            .connect_timeout(std::time::Duration::from_secs(15))
            .read_timeout(std::time::Duration::from_secs(60))
            .build()
            .expect("HTTP client");
        Self {
            client,
            endpoint: ENDPOINT.to_string(),
            token: token.filter(|t| !t.is_empty()),
            connections: hub_segments::DEFAULT_CONNECTIONS,
            parallel_min_bytes: hub_segments::PARALLEL_MIN_BYTES,
        }
    }

    /// Downloads files of at least [`hub_segments::PARALLEL_MIN_BYTES`] over `n` connections
    /// (clamped to 1..=[`hub_segments::MAX_CONNECTIONS`]); 1 keeps a single stream.
    pub fn with_connections(mut self, n: usize) -> Self {
        self.connections = n.clamp(1, hub_segments::MAX_CONNECTIONS);
        self
    }

    fn get(&self, url: &str) -> reqwest::RequestBuilder {
        let request = self.client.get(url);
        match &self.token {
            Some(token) => request.bearer_auth(token),
            None => request,
        }
    }

    pub async fn model_info(&self, repo: &str) -> anyhow::Result<ModelInfo> {
        Self::validate_repo(repo)?;
        let url = format!("{}/api/models/{repo}", self.endpoint);
        let response = self.get(&url).send().await?.error_for_status().with_context(|| format!("model {repo}"))?;
        Ok(response.json().await?)
    }

    /// GGUF repos matching `query`, most downloaded first.
    pub async fn search(&self, query: &str, limit: usize) -> anyhow::Result<Vec<SearchHit>> {
        self.search_filtered(query, "gguf", ModelFormat::Gguf, limit).await
    }

    /// MLX repos matching `query`, most downloaded first.
    pub async fn search_mlx(&self, query: &str, limit: usize) -> anyhow::Result<Vec<SearchHit>> {
        self.search_filtered(query, "mlx", ModelFormat::Mlx, limit).await
    }

    /// Basalt `.basalt` pack repos matching `query`, most downloaded first.
    pub async fn search_basalt(&self, query: &str, limit: usize) -> anyhow::Result<Vec<SearchHit>> {
        self.search_filtered(query, "basalt", ModelFormat::Basalt, limit).await
    }

    /// Searches Hugging Face for GGUF, MLX, Basalt, or all eligible formats (merged and sorted by downloads).
    pub async fn search_models(&self, query: &str, format: SearchFormat, limit: usize) -> anyhow::Result<Vec<SearchHit>> {
        match format {
            SearchFormat::Gguf => self.search(query, limit).await,
            SearchFormat::Mlx => self.search_mlx(query, limit).await,
            SearchFormat::Basalt => self.search_basalt(query, limit).await,
            SearchFormat::All => {
                let want_mlx = mlx::is_supported_platform();
                let want_basalt = basalt::is_supported_platform();
                if !want_mlx && !want_basalt {
                    return self.search(query, limit).await;
                }
                let per = limit.max(10);
                let gguf_fut = self.search(query, per);
                let mlx_fut = async {
                    if want_mlx {
                        Some(self.search_mlx(query, per).await)
                    } else {
                        None
                    }
                };
                let basalt_fut = async {
                    if want_basalt {
                        Some(self.search_basalt(query, per).await)
                    } else {
                        None
                    }
                };
                let (gguf_res, mlx_res, basalt_res) = tokio::join!(gguf_fut, mlx_fut, basalt_fut);
                let mut combined = Vec::new();
                let mut seen = std::collections::HashSet::new();
                let mut first_err: Option<anyhow::Error> = None;
                let mut any_ok = false;

                for (label, res) in [
                    ("GGUF", Some(gguf_res)),
                    ("MLX", mlx_res),
                    ("Basalt", basalt_res),
                ] {
                    match res {
                        Some(Ok(hits)) => {
                            any_ok = true;
                            for hit in hits {
                                if seen.insert(hit.id.clone()) {
                                    combined.push(hit);
                                }
                            }
                        }
                        Some(Err(e)) => {
                            tracing::warn!("{label} search failed: {e:#}");
                            if first_err.is_none() {
                                first_err = Some(e);
                            }
                        }
                        None => {}
                    }
                }
                if !any_ok
                    && let Some(err) = first_err
                {
                    return Err(err);
                }
                combined.sort_by_key(|h| std::cmp::Reverse(h.downloads));
                combined.truncate(limit);
                Ok(combined)
            }
        }
    }

    async fn search_filtered(&self, query: &str, filter: &str, format: ModelFormat, limit: usize) -> anyhow::Result<Vec<SearchHit>> {
        let url = format!("{}/api/models", self.endpoint);
        let limit = limit.to_string();
        let params = [("search", query), ("filter", filter), ("sort", "downloads"), ("limit", &limit)];
        let response = self.get(&url).query(&params).send().await?.error_for_status()?;
        let mut hits: Vec<SearchHit> = response.json().await?;
        for hit in &mut hits {
            hit.format = format;
        }
        Ok(hits)
    }

    fn validate_repo(repo: &str) -> anyhow::Result<()> {
        let segments: Vec<&str> = repo.split('/').collect();
        anyhow::ensure!(
            !repo.is_empty()
                && (1..=2).contains(&segments.len())
                && !repo.contains(['?', '#', '\\'])
                && !repo.chars().any(|c| c.is_whitespace() || c.is_control())
                && segments.iter().all(|s| !s.is_empty() && *s != "." && *s != ".."),
            "invalid Hugging Face repository id: {repo}"
        );
        Ok(())
    }

    fn validate_revision(revision: &str) -> anyhow::Result<()> {
        let segments: Vec<&str> = revision.split('/').collect();
        anyhow::ensure!(
            !revision.is_empty()
                && !revision.contains("..")
                && !revision.contains(['?', '#', '\\'])
                && !revision.chars().any(|c| c.is_whitespace() || c.is_control())
                && segments.iter().all(|s| !s.is_empty() && *s != "." && *s != ".."),
            "invalid Hugging Face revision: {revision}"
        );
        Ok(())
    }

    fn tree_url(&self, repo: &str, revision: &str) -> anyhow::Result<String> {
        Self::validate_repo(repo)?;
        Self::validate_revision(revision)?;
        let mut url = url::Url::parse(&self.endpoint).context("parsing Hub endpoint URL")?;
        {
            let mut segs = url
                .path_segments_mut()
                .map_err(|_| anyhow::anyhow!("invalid Hub endpoint URL"))?;
            segs.pop_if_empty();
            segs.push("api");
            segs.push("models");
            for seg in repo.split('/') {
                segs.push(seg);
            }
            segs.push("tree");
            for seg in revision.split('/') {
                segs.push(seg);
            }
        }
        url.query_pairs_mut().append_pair("recursive", "true");
        Ok(url.into())
    }

    /// The quantizations a repo offers at `revision`, without those under 4 bits.
    pub async fn quant_groups(&self, repo: &str, revision: &str) -> anyhow::Result<Vec<QuantGroup>> {
        let url = self.tree_url(repo, revision)?;
        let entries: Vec<TreeEntry> = self.get(&url).send().await?.error_for_status()?.json().await?;
        Ok(group_quants(entries))
    }

    /// Standalone Engram / PLE lookup tables published alongside a repo's main quants
    /// (e.g. `engram/Qwen4-35B-A3B-engram-Q8_0.gguf_file`), sorted smallest to largest.
    pub async fn engram_tables(&self, repo: &str, revision: &str) -> anyhow::Result<Vec<RemoteFile>> {
        let url = self.tree_url(repo, revision)?;
        let entries: Vec<TreeEntry> = self.get(&url).send().await?.error_for_status()?.json().await?;
        Ok(collect_engram_tables(entries))
    }

    /// Multimodal vision projector files (`mmproj*.gguf`) published alongside a GGUF repo,
    /// ordered highest precision first (`BF16` → `F16` → `Q8_0` → other).
    pub async fn mmproj_files(&self, repo: &str, revision: &str) -> anyhow::Result<Vec<RemoteFile>> {
        let url = self.tree_url(repo, revision)?;
        let entries: Vec<TreeEntry> = self.get(&url).send().await?.error_for_status()?.json().await?;
        Ok(collect_mmproj_files(entries))
    }

    /// One file of `repo` at `revision`, with its size and SHA-256, for pinning in the catalog.
    pub async fn repo_file(&self, repo: &str, revision: &str, path: &str) -> anyhow::Result<RemoteFile> {
        let url = self.tree_url(repo, revision)?;
        let entries: Vec<TreeEntry> = self.get(&url).send().await?.error_for_status()?.json().await?;
        let entry = entries
            .into_iter()
            .find(|e| e.kind == "file" && e.path == path)
            .with_context(|| format!("{repo}@{revision} has no file {path}"))?;
        let (size, sha256) = match entry.lfs {
            Some(lfs) => (lfs.size, Some(lfs.oid)),
            None => (entry.size, None),
        };
        Ok(RemoteFile { path: entry.path, size, sha256 })
    }

    /// Both optional companion add-on lists (`(mmproj_files, engram_tables)`) in a single HF tree request.
    pub async fn companion_addons(
        &self,
        repo: &str,
        revision: &str,
    ) -> anyhow::Result<(Vec<RemoteFile>, Vec<RemoteFile>)> {
        let url = self.tree_url(repo, revision)?;
        let entries: Vec<TreeEntry> = self.get(&url).send().await?.error_for_status()?.json().await?;
        Ok((collect_mmproj_files(entries.clone()), collect_engram_tables(entries)))
    }

    /// All weight, config, and tokenizer files for an MLX safetensors repository at `revision`.
    /// Returns an empty list if the repo does not contain both `config.json` and `.safetensors` weights.
    pub async fn mlx_repo_files(&self, repo: &str, revision: &str) -> anyhow::Result<Vec<RemoteFile>> {
        let url = self.tree_url(repo, revision)?;
        let entries: Vec<TreeEntry> = self.get(&url).send().await?.error_for_status()?.json().await?;
        Ok(collect_mlx_files(entries))
    }

    /// `.basalt` model packs in `repo` at `revision` (single-file and multi-part packs grouped,
    /// sub-4-bit STQ/IQ1-3 packs excluded), sorted by preferred quant order.
    pub async fn basalt_packs(&self, repo: &str, revision: &str) -> anyhow::Result<Vec<QuantGroup>> {
        let url = self.tree_url(repo, revision)?;
        let entries: Vec<TreeEntry> = self.get(&url).send().await?.error_for_status()?.json().await?;
        Ok(collect_basalt_packs(entries))
    }

    /// Reads a remote `.basalt` Part 1 file's 64 KiB `BASALTMF` header and its `meta` JSON section
    /// using two bounded HTTP range requests.
    pub async fn basalt_file_info(&self, repo: &str, revision: &str, path: &str) -> anyhow::Result<BasaltFileInfo> {
        Self::validate_repo(repo)?;
        Self::validate_revision(revision)?;
        let url = self.file_url(repo, revision, path);
        let hdr_bytes = self
            .fetch_range(&url, 0, BASALT_HEADER_BYTES as u64)
            .await
            .with_context(|| format!("reading BASALTMF header of {repo}/{path}"))?;
        let header = BasaltHeader::parse(&hdr_bytes)
            .with_context(|| format!("parsing BASALTMF header of {repo}/{path}"))?;
        let meta_sec = header
            .section("meta")
            .with_context(|| format!("{repo}/{path}: .basalt header missing `meta` section"))?;
        anyhow::ensure!(
            meta_sec.part == 0,
            "{repo}/{path}: `meta` section is not in part 1"
        );
        anyhow::ensure!(
            meta_sec.bytes > 0 && meta_sec.bytes <= (64 << 20),
            "{repo}/{path}: `meta` section size {} out of bounds",
            meta_sec.bytes
        );
        let meta_bytes = self
            .fetch_range(&url, meta_sec.offset, meta_sec.bytes)
            .await
            .with_context(|| format!("reading .basalt `meta` section of {repo}/{path}"))?;
        basalt::parse_file_info(header, &meta_bytes)
    }

    async fn fetch_range(&self, url: &str, offset: u64, len: u64) -> anyhow::Result<Vec<u8>> {
        anyhow::ensure!(len > 0, "empty range request");
        let end = offset
            .checked_add(len - 1)
            .context("range offset overflow")?;
        let response = self
            .get(url)
            .header(reqwest::header::RANGE, format!("bytes={offset}-{end}"))
            .send()
            .await?
            .error_for_status()?;
        if offset > 0 && response.status() != reqwest::StatusCode::PARTIAL_CONTENT {
            anyhow::bail!(
                "expected 206 Partial Content for range bytes={offset}-{end}, got {}",
                response.status()
            );
        }
        let cap = usize::try_from(len).context("range length overflow")?;
        let mut bytes = Vec::with_capacity(cap.min(1 << 20));
        let mut stream = response.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk?;
            let remaining = cap.saturating_sub(bytes.len());
            if remaining == 0 {
                break;
            }
            bytes.extend_from_slice(&chunk[..chunk.len().min(remaining)]);
            if bytes.len() >= cap {
                break;
            }
        }
        if offset > 0 && bytes.len() < cap {
            anyhow::bail!(
                "truncated range response for bytes={offset}-{end}: got {} of {cap} bytes",
                bytes.len()
            );
        }
        Ok(bytes)
    }

    /// Fetches and parses a JSON file from a Hub repository (for example `config.json`).
    pub async fn fetch_json(&self, repo: &str, revision: &str, path: &str) -> anyhow::Result<serde_json::Value> {
        Self::validate_repo(repo)?;
        Self::validate_revision(revision)?;
        let url = self.file_url(repo, revision, path);
        let response = self.get(&url).send().await?.error_for_status().with_context(|| format!("fetching {repo}/{path}"))?;
        Ok(response.json().await?)
    }

    pub fn file_url(&self, repo: &str, revision: &str, path: &str) -> String {
        if let Ok(mut url) = url::Url::parse(&self.endpoint) {
            if let Ok(mut segs) = url.path_segments_mut() {
                segs.pop_if_empty();
                for seg in repo.split('/').filter(|s| !s.is_empty()) {
                    segs.push(seg);
                }
                segs.push("resolve");
                for seg in revision.split('/').filter(|s| !s.is_empty()) {
                    segs.push(seg);
                }
                for seg in path.split('/').filter(|s| !s.is_empty()) {
                    segs.push(seg);
                }
            }
            return url.into();
        }
        format!("{}/{repo}/resolve/{revision}/{path}", self.endpoint)
    }

    /// Checks whether a remote GGUF shard holds only `per_layer_token_embd.weight` (e.g. an
    /// Engram/PLE split shard in Qwen4 GGUFs) using a single small range request.
    pub async fn is_ple_only_shard(&self, repo: &str, revision: &str, path: &str) -> bool {
        if Self::validate_repo(repo).is_err() || Self::validate_revision(revision).is_err() {
            return false;
        }
        let url = self.file_url(repo, revision, path);
        let Ok(response) = self
            .get(&url)
            .header(reqwest::header::RANGE, "bytes=0-4095")
            .send()
            .await
        else {
            return false;
        };
        if !response.status().is_success() {
            return false;
        }
        let mut bytes = Vec::with_capacity(4096);
        let mut stream = response.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let Ok(chunk) = chunk else { return false };
            let remaining = 4096usize.saturating_sub(bytes.len());
            if remaining == 0 {
                break;
            }
            bytes.extend_from_slice(&chunk[..chunk.len().min(remaining)]);
            if bytes.len() >= 4096 {
                break;
            }
        }
        gguf::is_ple_only_shard(&bytes).unwrap_or(false)
    }

    /// The metadata at the start of a GGUF file, read with range requests.
    pub async fn gguf_header(&self, repo: &str, revision: &str, path: &str) -> anyhow::Result<GgufInfo> {
        Self::validate_repo(repo)?;
        Self::validate_revision(revision)?;
        let url = self.file_url(repo, revision, path);
        let mut want = HEADER_FIRST;
        loop {
            let response = self
                .get(&url)
                .header(reqwest::header::RANGE, format!("bytes=0-{}", want - 1))
                .send()
                .await?
                .error_for_status()?;
            // Stream with a hard cap of `want` bytes so a server ignoring `Range` (200 OK)
            // cannot stream an entire multi-GB GGUF into RAM.
            let mut bytes = Vec::with_capacity(want.min(1 << 20));
            let mut stream = response.bytes_stream();
            while let Some(chunk) = stream.next().await {
                let chunk = chunk?;
                let remaining = want.saturating_sub(bytes.len());
                if remaining == 0 {
                    break;
                }
                bytes.extend_from_slice(&chunk[..chunk.len().min(remaining)]);
                if bytes.len() >= want {
                    break;
                }
            }
            match gguf::parse(&bytes) {
                Err(GgufError::NeedMore) if bytes.len() >= want && want < HEADER_MAX => want *= 4,
                result => return result.with_context(|| format!("reading the header of {repo}/{path}")),
            }
        }
    }

    /// Downloads `file` to `dest`, resuming a `.part` file left by an earlier attempt and
    /// checking the SHA-256. `progress` gets the bytes of this file written so far.
    pub async fn download(
        &self,
        repo: &str,
        revision: &str,
        file: &RemoteFile,
        dest: &Path,
        cancel: &Arc<AtomicBool>,
        mut progress: impl FnMut(u64),
    ) -> anyhow::Result<()> {
        Self::validate_repo(repo)?;
        Self::validate_revision(revision)?;
        let lock = download_lock(dest);
        let _guard = lock.lock().await;
        if let Some(parent) = dest.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        let part = part_path(dest);
        let sidecar = hub_segments::segments_path(&part);
        let parallel = self.connections > 1 && file.size >= self.parallel_min_bytes;
        let segmented = tokio::fs::try_exists(&sidecar).await.unwrap_or(false);
        if segmented && !parallel {
            // Left by a parallel download: keep its written prefix and go on over one stream.
            hub_segments::convert_to_single_stream(&part, file.size).await?;
        }
        let mut have = tokio::fs::metadata(&part).await.map(|m| m.len()).unwrap_or(0);
        if have > file.size {
            tokio::fs::remove_file(&part).await?;
            let _ = tokio::fs::remove_file(&sidecar).await;
            have = 0;
        }
        if !(segmented && parallel) {
            // A segmented `.part` is pre-sized; the segmented download reports its own progress.
            progress(have);
        }

        const EMPTY_SHA256: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
        let confirmed_empty = file.size == 0
            && file
                .sha256
                .as_deref()
                .is_some_and(|s| s.eq_ignore_ascii_case(EMPTY_SHA256));

        let mut sequential = !confirmed_empty && (file.size == 0 || have < file.size);
        if parallel && (sequential || segmented) {
            let url = self.file_url(repo, revision, &file.path);
            let get = |u: &str| self.get(u);
            match hub_segments::download(get, &url, &part, file.size, self.connections, cancel, &mut progress).await? {
                hub_segments::Outcome::Complete => sequential = false,
                hub_segments::Outcome::RangesUnsupported => {
                    tracing::info!("{} is served without byte ranges; downloading over one stream", file.path);
                    have = hub_segments::convert_to_single_stream(&part, file.size).await?;
                    progress(have);
                    sequential = have < file.size;
                }
            }
        }

        if confirmed_empty {
            if cancel.load(Ordering::Relaxed) {
                bail!("download cancelled");
            }
            if !part.exists() {
                tokio::fs::OpenOptions::new()
                    .create(true)
                    .write(true)
                    .truncate(true)
                    .open(&part)
                    .await?;
            }
        } else if sequential {
            const MAX_DOWNLOAD_ATTEMPTS: usize = 4;
            let url = self.file_url(repo, revision, &file.path);
            let mut attempt = 0usize;
            loop {
                attempt += 1;
                if cancel.load(Ordering::Relaxed) {
                    bail!("download cancelled");
                }
                let mut request = self.get(&url);
                if have > 0 {
                    request = request.header(reqwest::header::RANGE, format!("bytes={have}-"));
                }
                let response = match request.send().await {
                    Ok(r) => r,
                    Err(e) if attempt < MAX_DOWNLOAD_ATTEMPTS && (e.is_timeout() || e.is_connect() || e.is_body()) => {
                        let backoff = std::time::Duration::from_secs(1u64 << (attempt - 1));
                        tracing::warn!("download {} transient error (attempt {attempt}/{MAX_DOWNLOAD_ATTEMPTS}): {e}; retrying in {}s", file.path, backoff.as_secs());
                        tokio::time::sleep(backoff).await;
                        continue;
                    }
                    Err(e) => return Err(e.into()),
                };
                // Recover from HTTP 416 Range Not Satisfiable by discarding the stale `.part` and restarting from byte 0
                // inside the retry loop so transient errors on the retry are handled cleanly.
                if response.status() == reqwest::StatusCode::RANGE_NOT_SATISFIABLE && have > 0 {
                    let _ = tokio::fs::remove_file(&part).await;
                    have = 0;
                    progress(0);
                    attempt = attempt.saturating_sub(1);
                    continue;
                }
                if response.status().is_server_error() && attempt < MAX_DOWNLOAD_ATTEMPTS {
                    let backoff = std::time::Duration::from_secs(1u64 << (attempt - 1));
                    tracing::warn!("download {} HTTP {} (attempt {attempt}/{MAX_DOWNLOAD_ATTEMPTS}); retrying in {}s", file.path, response.status(), backoff.as_secs());
                    tokio::time::sleep(backoff).await;
                    continue;
                }
                let response = response.error_for_status()?;
                let content_range = response
                    .headers()
                    .get(reqwest::header::CONTENT_RANGE)
                    .and_then(|v| v.to_str().ok());
                let prev_have = have;
                have = validate_download_response(have, response.status(), content_range)?;
                if have == 0 && prev_have > 0 {
                    progress(0);
                }
                let mut out = tokio::fs::OpenOptions::new()
                    .create(true)
                    .write(true)
                    .append(have > 0)
                    .truncate(have == 0)
                    .open(&part)
                    .await?;
                let mut stream = response.bytes_stream();
                let mut last_chunk = tokio::time::Instant::now();
                let mut retry_reason: Option<String> = None;
                loop {
                    if cancel.load(Ordering::Relaxed) {
                        out.flush().await?;
                        bail!("download cancelled");
                    }
                    let next = match tokio::time::timeout(std::time::Duration::from_millis(500), stream.next()).await {
                        Ok(item) => item,
                        Err(_) => {
                            if last_chunk.elapsed() >= std::time::Duration::from_secs(60) {
                                out.flush().await?;
                                if attempt < MAX_DOWNLOAD_ATTEMPTS {
                                    retry_reason = Some(format!("{} stalled for 60s", file.path));
                                    break;
                                }
                                bail!("{} stalled for 60s", file.path);
                            }
                            continue;
                        }
                    };
                    let Some(chunk) = next else { break };
                    last_chunk = tokio::time::Instant::now();
                    let chunk = match chunk {
                        Ok(c) => c,
                        Err(e) if attempt < MAX_DOWNLOAD_ATTEMPTS => {
                            out.flush().await?;
                            retry_reason = Some(format!("stream reset: {e}"));
                            break;
                        }
                        Err(e) => return Err(e.into()),
                    };
                    let next_have = have.saturating_add(chunk.len() as u64);
                    // Cap unknown-size (`file.size == 0`) downloads at 256 GiB as a safety guard,
                    // while enforcing exact upper bounds whenever `file.size > 0`.
                    const MAX_UNKNOWN_SIZE_DOWNLOAD_BYTES: u64 = 256 * 1024 * 1024 * 1024;
                    let limit = if file.size > 0 {
                        file.size
                    } else {
                        MAX_UNKNOWN_SIZE_DOWNLOAD_BYTES
                    };
                    if next_have > limit {
                        out.flush().await?;
                        tokio::fs::remove_file(&part).await.ok();
                        bail!("{} exceeded expected size ({limit} bytes)", file.path);
                    }
                    out.write_all(&chunk).await?;
                    have = next_have;
                    progress(have);
                }
                out.flush().await?;
                if let Some(reason) = retry_reason {
                    let backoff = std::time::Duration::from_secs(1u64 << (attempt - 1));
                    tracing::warn!("download {} {reason} (attempt {attempt}/{MAX_DOWNLOAD_ATTEMPTS}); resuming from byte {have} in {}s", file.path, backoff.as_secs());
                    tokio::time::sleep(backoff).await;
                    continue;
                }
                break;
            }
        }

        // Verify final on-disk size and SHA-256 directly from `.part` before renaming to eliminate
        // TOCTOU between resume read, append, and rename.
        let on_disk = tokio::fs::metadata(&part).await?.len();
        if (file.size > 0 || confirmed_empty) && on_disk != file.size {
            bail!("{} ended after {on_disk} of {} bytes", file.path, file.size);
        }
        if let Some(expected) = &file.sha256 {
            let actual = crate::managed::sha256_file_cancellable(&part, cancel).await?;
            if !actual.eq_ignore_ascii_case(expected) {
                tokio::fs::remove_file(&part).await.ok();
                bail!("{} failed its checksum (got {actual}, expected {expected})", file.path);
            }
        }
        tokio::fs::rename(&part, dest).await?;
        Ok(())
    }
}

/// Where [`Hub::download`] keeps a download to `dest` until it is complete.
pub fn part_path(dest: &Path) -> std::path::PathBuf {
    let mut name = dest.as_os_str().to_os_string();
    name.push(".part");
    std::path::PathBuf::from(name)
}

/// Bytes of a `size`-byte download to `dest` already written to its `.part` file.
pub fn partial_bytes(dest: &Path, size: u64) -> u64 {
    hub_segments::written_bytes(&part_path(dest), size)
}

fn collect_mmproj_files(entries: Vec<TreeEntry>) -> Vec<RemoteFile> {
    let mut files: Vec<(u8, RemoteFile)> = entries
        .into_iter()
        .filter(|e| {
            if e.kind != "file" {
                return false;
            }
            let lower = e.path.replace('\\', "/").to_ascii_lowercase();
            let file = lower.rsplit('/').next().unwrap_or(&lower);
            file.starts_with("mmproj") && file.ends_with(".gguf")
        })
        .map(|entry| {
            let lower = entry.path.to_ascii_lowercase();
            let rank = if lower.contains("bf16") {
                0u8
            } else if lower.contains("f16") {
                1
            } else if lower.contains("q8") {
                2
            } else {
                3
            };
            let (size, sha256) = match entry.lfs {
                Some(lfs) => (lfs.size, Some(lfs.oid)),
                None => (entry.size, None),
            };
            (rank, RemoteFile { path: entry.path, size, sha256 })
        })
        .collect();
    files.sort_by_key(|(rank, f)| (*rank, f.size, f.path.clone()));
    files.into_iter().map(|(_, f)| f).collect()
}

fn collect_engram_tables(entries: Vec<TreeEntry>) -> Vec<RemoteFile> {
    let mut files: Vec<RemoteFile> = entries
        .into_iter()
        .filter(|e| {
            if e.kind != "file" {
                return false;
            }
            let lower = e.path.replace('\\', "/").to_ascii_lowercase();
            let ext_ok = lower.ends_with(".gguf") || lower.ends_with(".gguf_file");
            let is_engram = lower.split('/').any(|seg| seg == "engram")
                || lower.contains("-engram-")
                || lower.contains("_engram_");
            ext_ok && is_engram && quant::label(&e.path).is_none_or(|l| quant::allowed(&l))
        })
        .map(|entry| {
            let (size, sha256) = match entry.lfs {
                Some(lfs) => (lfs.size, Some(lfs.oid)),
                None => (entry.size, None),
            };
            RemoteFile { path: entry.path, size, sha256 }
        })
        .collect();
    files.sort_by_key(|f| (f.size, f.path.clone()));
    files
}

fn collect_mlx_files(entries: Vec<TreeEntry>) -> Vec<RemoteFile> {
    let has_config = entries.iter().any(|e| e.kind == "file" && e.path == "config.json");
    let has_weights = entries
        .iter()
        .any(|e| e.kind == "file" && !e.path.contains('/') && e.path.to_ascii_lowercase().ends_with(".safetensors"));
    if !has_config || !has_weights {
        return Vec::new();
    }
    let mut files: Vec<RemoteFile> = entries
        .into_iter()
        .filter(|e| e.kind == "file" && !e.path.contains('/') && mlx::is_mlx_repo_file(&e.path))
        .map(|entry| {
            let (size, sha256) = match entry.lfs {
                Some(lfs) => (lfs.size, Some(lfs.oid)),
                None => (entry.size, None),
            };
            RemoteFile { path: entry.path, size, sha256 }
        })
        .collect();
    files.sort_by(|a, b| a.path.cmp(&b.path));
    files
}

fn collect_basalt_packs(entries: Vec<TreeEntry>) -> Vec<QuantGroup> {
    use std::collections::BTreeMap;
    let mut by_stem: BTreeMap<String, Vec<RemoteFile>> = BTreeMap::new();
    for entry in entries {
        if entry.kind != "file"
            || !basalt::is_basalt_file(&entry.path)
            || !basalt::is_basalt_quant_allowed(&entry.path)
        {
            continue;
        }
        let Some(stem) = basalt::basalt_pack_stem(&entry.path) else {
            continue;
        };
        let (size, sha256) = match entry.lfs {
            Some(lfs) => (lfs.size, Some(lfs.oid)),
            None => (entry.size, None),
        };
        by_stem
            .entry(stem)
            .or_default()
            .push(RemoteFile { path: entry.path, size, sha256 });
    }
    let mut groups: Vec<(u8, String, QuantGroup)> = Vec::new();
    for (stem, mut files) in by_stem {
        files.sort_by(|a, b| a.path.cmp(&b.path));
        if !files.iter().any(|f| basalt::is_basalt_entry_file(&f.path)) {
            continue;
        }
        let size = files.iter().fold(0u64, |acc, f| acc.saturating_add(f.size));
        let label = basalt::basalt_quant_label(&files[0].path);
        let rank = basalt::basalt_quant_rank(&label);
        groups.push((rank, stem, QuantGroup { label, files, size }));
    }
    groups.sort_by_key(|(rank, stem, g)| (*rank, g.size, stem.clone()));
    groups.into_iter().map(|(_, _, g)| g).collect()
}

fn group_quants(entries: Vec<TreeEntry>) -> Vec<QuantGroup> {
    // A repo with files in mainline llama.cpp's layout publishes its plain GGUFs for another build.
    let mainline = entries.iter().any(|e| e.kind == "file" && quant::is_mainline(&e.path));
    let mut groups: Vec<QuantGroup> = Vec::new();
    for entry in entries {
        let gguf = if mainline { quant::is_mainline(&entry.path) } else { entry.path.to_ascii_lowercase().ends_with(".gguf") };
        if entry.kind != "file"
            || !gguf
            || quant::is_auxiliary(&entry.path)
            || quant::is_draft_file(&entry.path)
            || quant::is_legacy_support(&entry.path)
        {
            continue;
        }
        let Some(label) = quant::label(&entry.path) else { continue };
        if !quant::allowed(&label) {
            continue;
        }
        let (size, sha256) = match entry.lfs {
            Some(lfs) => (lfs.size, Some(lfs.oid)),
            None => (entry.size, None),
        };
        let file = RemoteFile { path: entry.path, size, sha256 };
        match groups.iter_mut().find(|g| g.label == label) {
            Some(group) => {
                group.size = group.size.saturating_add(file.size);
                group.files.push(file);
            }
            None => groups.push(QuantGroup { label, size: file.size, files: vec![file] }),
        }
    }
    for group in &mut groups {
        group.files.sort_by(|a, b| a.path.cmp(&b.path));
    }
    groups.sort_by_key(|g| g.size);
    groups
}

/// Validates the HTTP status and `Content-Range` for a fresh or resumed download, returning the
/// starting byte offset to write at. Never truncates or writes a mismatched `206 Partial Content`
/// body at byte 0.
fn validate_download_response(
    have: u64,
    status: reqwest::StatusCode,
    content_range: Option<&str>,
) -> anyhow::Result<u64> {
    if have == 0 {
        if status == reqwest::StatusCode::OK {
            return Ok(0);
        }
        bail!("unexpected HTTP status {status} for full download");
    }
    if status == reqwest::StatusCode::PARTIAL_CONTENT {
        let expected_prefix = format!("bytes {have}-");
        let range_matches = content_range
            .is_some_and(|v| v.trim().starts_with(&expected_prefix));
        if range_matches {
            return Ok(have);
        }
        bail!(
            "server returned 206 Partial Content with unexpected Content-Range {:?} (expected prefix {expected_prefix:?})",
            content_range
        );
    }
    if status == reqwest::StatusCode::OK {
        // Server ignored `Range` and returned the full body starting at byte 0: restart cleanly.
        return Ok(0);
    }
    bail!("unexpected HTTP status {status} while resuming download");
}

use crate::managed::shell_quote;

/// Resolved interactive command for signing into the Hugging Face CLI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HfCliLoginCommand {
    /// Human-readable command shown in UI notices (e.g. `"hf auth login"`).
    pub display: String,
    /// Exact shell command executed in Terminal.
    pub shell_cmd: String,
}

/// Resolves the best available command to sign into the Hugging Face CLI on this machine.
pub fn resolve_hf_cli_login_command(paths: &crate::paths::Paths) -> Option<HfCliLoginCommand> {
    if let Some(bin) = crate::paths::find_program("hf") {
        return Some(HfCliLoginCommand {
            display: "hf auth login".into(),
            shell_cmd: format!("{} auth login", shell_quote(&bin.display().to_string())),
        });
    }
    if let Some(bin) = crate::paths::find_program("huggingface-cli") {
        return Some(HfCliLoginCommand {
            display: "huggingface-cli login".into(),
            shell_cmd: format!("{} login", shell_quote(&bin.display().to_string())),
        });
    }
    let venv_bin = paths.mlx_venv().join("bin");
    let venv_hf = venv_bin.join("hf");
    if venv_hf.is_file() {
        return Some(HfCliLoginCommand {
            display: "hf auth login".into(),
            shell_cmd: format!("{} auth login", shell_quote(&venv_hf.display().to_string())),
        });
    }
    let venv_legacy = venv_bin.join("huggingface-cli");
    if venv_legacy.is_file() {
        return Some(HfCliLoginCommand {
            display: "huggingface-cli login".into(),
            shell_cmd: format!("{} login", shell_quote(&venv_legacy.display().to_string())),
        });
    }
    if let Some(uv) = crate::mlx::find_uv(paths) {
        return Some(HfCliLoginCommand {
            display: "uv tool run --from huggingface_hub hf auth login".into(),
            shell_cmd: format!(
                "{} tool run --from huggingface_hub hf auth login",
                shell_quote(&uv.display().to_string())
            ),
        });
    }
    if let Some(brew) = crate::paths::find_program("brew") {
        let path_prefix = brew
            .parent()
            .map(|dir| format!("PATH={}:\"$PATH\" ", shell_quote(&dir.display().to_string())))
            .unwrap_or_default();
        return Some(HfCliLoginCommand {
            display: "brew install huggingface-cli && hf auth login".into(),
            shell_cmd: format!(
                "{} install huggingface-cli && {path_prefix}sh -c 'if command -v hf >/dev/null 2>&1; then exec hf auth login; else exec huggingface-cli login; fi'",
                shell_quote(&brew.display().to_string())
            ),
        });
    }
    None
}

/// Builds the interactive Terminal `.command` script for signing in to Hugging Face CLI.
pub fn hf_cli_login_script(cmd: &HfCliLoginCommand) -> String {
    format!(
        "#!/bin/zsh -l\n\
         # Generated by Agent Superviser: Hugging Face CLI sign-in.\n\
         printf '\\033]0;Hugging Face Login\\007'\n\
         clear\n\
         echo '=== Sign in to Hugging Face CLI ==='\n\
         echo\n\
         echo 'Signing in speeds up model downloads with higher rate limits and unlocks gated models.'\n\
         echo 'Agent Superviser will automatically use your Hugging Face CLI token.'\n\
         echo\n\
         {}\n\
         rc=$?\n\
         echo\n\
         if [ \"$rc\" -eq 0 ]; then\n\
           echo 'Signed in! Return to Agent Superviser and click Check again.'\n\
         else\n\
           echo \"Sign-in exited with code $rc.\"\n\
         fi\n\
         read -r '?Press Return to close this window...' _\n",
        cmd.shell_cmd
    )
}

/// Opens macOS Terminal running the interactive Hugging Face CLI login flow.
/// Returns the human-readable command launched (e.g. `"hf auth login"`).
pub fn launch_hf_cli_login(paths: &crate::paths::Paths) -> anyhow::Result<String> {
    let cmd = resolve_hf_cli_login_command(paths).ok_or_else(|| {
        anyhow::anyhow!(
            "Hugging Face CLI (`hf`) was not found. Install it with `brew install huggingface-cli` \
             or `uv tool install huggingface_hub`, or paste a token in Settings → Models → Engine & Roles."
        )
    })?;
    #[cfg(target_os = "macos")]
    {
        let script = paths.data.join("sandbox").join("hf-login.command");
        crate::paths::write_private(&script, hf_cli_login_script(&cmd).as_bytes())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700))?;
        }
        let status = std::process::Command::new("/usr/bin/open")
            .args(["-a", "Terminal"])
            .arg(&script)
            .status()?;
        anyhow::ensure!(status.success(), "Terminal didn't open");
        Ok(cmd.display)
    }
    #[cfg(not(target_os = "macos"))]
    {
        bail!("Run `{}` in your terminal, then click Check again.", cmd.display);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};

    fn entry(path: &str, size: u64) -> TreeEntry {
        TreeEntry { kind: "file".into(), path: path.into(), size: 100, lfs: Some(Lfs { oid: format!("sha-{path}"), size }) }
    }

    #[test]
    fn groups_shards_and_drops_low_bit_and_aux_files() {
        let groups = group_quants(vec![
            entry("Q4_K_M/m-Q4_K_M-00002-of-00002.gguf", 5),
            entry("Q4_K_M/m-Q4_K_M-00001-of-00002.gguf", 10),
            entry("m-Q2_K.gguf", 3),
            entry("m-UD-IQ1_S.gguf", 2),
            entry("m-Q8_0.gguf", 30),
            entry("mmproj-F16.gguf", 1),
            TreeEntry { kind: "file".into(), path: "README.md".into(), size: 1, lfs: None },
        ]);
        let labels: Vec<&str> = groups.iter().map(|g| g.label.as_str()).collect();
        assert_eq!(labels, ["Q4_K_M", "Q8_0"]);
        assert_eq!(groups[0].size, 15);
        assert_eq!(groups[0].entry_file().unwrap().path, "Q4_K_M/m-Q4_K_M-00001-of-00002.gguf");
    }

    #[test]
    fn prefers_files_for_mainline_llama_cpp() {
        let groups = group_quants(vec![
            entry("m-UD-Q4_K_M.gguf", 10),
            entry("m-UD-Q8_K_XL.gguf", 20),
            entry("Mainline_Support/m-UD-Q4_K_M.gguf_file", 11),
            entry("Old_Support/m-UD-Q4_K_M.gguf_file", 11),
            entry("mmproj-F16.gguf", 1),
        ]);
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].label, "UD-Q4_K_M");
        assert_eq!(groups[0].size, 11);
        assert_eq!(groups[0].files.len(), 1);
        assert_eq!(groups[0].entry_file().unwrap().path, "Mainline_Support/m-UD-Q4_K_M.gguf_file");
    }

    #[test]
    fn skips_engram_gguf_files_and_mtp_drafts_in_qwen4_layout() {
        let tree = vec![
            entry("UD-Q4_K_M/Qwen4-35B-A3B-UD-Q4_K_M-00001-of-00002.gguf", 23_000),
            entry("UD-Q4_K_M/Qwen4-35B-A3B-UD-Q4_K_M-00002-of-00002.gguf", 11_500),
            entry("engram/Qwen4-35B-A3B-engram-Q8_0.gguf_file", 16_000),
            entry("engram/Qwen4-35B-A3B-engram-Q2_K.gguf_file", 6_000),
            entry("MTP/mtp-Qwen4-35B-A3B-Q8_0.gguf", 1_500),
            entry("mmproj-BF16.gguf", 900),
        ];
        let groups = group_quants(tree.clone());
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].label, "UD-Q4_K_M");
        assert_eq!(groups[0].size, 34_500);
        assert_eq!(groups[0].files.len(), 2);

        let engrams = collect_engram_tables(tree.clone());
        assert_eq!(engrams.len(), 1);
        assert_eq!(engrams[0].path, "engram/Qwen4-35B-A3B-engram-Q8_0.gguf_file");

        let mmprojs = collect_mmproj_files(tree);
        assert_eq!(mmprojs.len(), 1);
        assert_eq!(mmprojs[0].path, "mmproj-BF16.gguf");
    }

    #[test]
    fn collects_mlx_repo_files_and_part_paths() {
        let files = collect_mlx_files(vec![
            entry("model-00001-of-00002.safetensors", 100),
            entry("model-00002-of-00002.safetensors", 100),
            TreeEntry { kind: "file".into(), path: "config.json".into(), size: 12, lfs: None },
            TreeEntry { kind: "file".into(), path: "tokenizer.json".into(), size: 34, lfs: None },
            TreeEntry { kind: "file".into(), path: "README.md".into(), size: 50, lfs: None },
        ]);
        let paths: Vec<&str> = files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(
            paths,
            ["config.json", "model-00001-of-00002.safetensors", "model-00002-of-00002.safetensors", "tokenizer.json"]
        );
        // Without config.json, returns empty.
        assert!(collect_mlx_files(vec![entry("model.safetensors", 100)]).is_empty());
        // Part paths append `.part` without clobbering extensions.
        assert_eq!(part_path(Path::new("/m/a.gguf")), Path::new("/m/a.gguf.part"));
        assert_eq!(part_path(Path::new("/m/config.json")), Path::new("/m/config.json.part"));
        assert_eq!(part_path(Path::new("/m/model.safetensors")), Path::new("/m/model.safetensors.part"));
    }

    #[test]
    fn validates_revision_and_percent_encodes_file_url() {
        assert!(Hub::validate_revision("main").is_ok());
        assert!(Hub::validate_revision("refs/pr/42").is_ok());
        assert!(Hub::validate_revision("a1b2c3d4").is_ok());
        assert!(Hub::validate_revision("").is_err());
        assert!(Hub::validate_revision("..").is_err());
        assert!(Hub::validate_revision("main/../evil").is_err());
        assert!(Hub::validate_revision("main?x=1").is_err());
        assert!(Hub::validate_revision("main#frag").is_err());
        assert!(Hub::validate_revision("main\\x").is_err());
        assert!(Hub::validate_revision("main rev").is_err());
        assert!(Hub::validate_revision("main\n").is_err());

        let hub = Hub::new(None);
        let url = hub.file_url("org/model", "main", "dir/my file #1?v=100%.gguf");
        assert_eq!(
            url,
            "https://huggingface.co/org/model/resolve/main/dir/my%20file%20%231%3Fv=100%25.gguf"
        );
    }

    #[tokio::test]
    async fn download_handles_zero_byte_file_and_rejects_bad_repo_or_revision() {
        let hub = Hub::new(None);
        let cancel = Arc::new(AtomicBool::new(false));
        let dir = std::env::temp_dir().join(format!("superviser-hub-zero-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let dest = dir.join("empty.txt");
        let empty_sha = hex::encode(Sha256::digest(b""));
        let file = RemoteFile {
            path: "empty.txt".into(),
            size: 0,
            sha256: Some(empty_sha),
        };

        assert!(hub.download("../evil", "main", &file, &dest, &cancel, |_| {}).await.is_err());
        assert!(hub.download("org/model", "main?foo=1", &file, &dest, &cancel, |_| {}).await.is_err());
        assert!(hub.model_info("../evil").await.is_err());

        hub.download("org/model", "main", &file, &dest, &cancel, |_| {})
            .await
            .unwrap();
        assert!(dest.is_file());
        assert_eq!(std::fs::metadata(&dest).unwrap().len(), 0);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn validate_download_response_rejects_mismatched_partial_content() {
        use reqwest::StatusCode;

        // Fresh download requires 200 OK.
        assert_eq!(validate_download_response(0, StatusCode::OK, None).unwrap(), 0);
        assert!(validate_download_response(0, StatusCode::PARTIAL_CONTENT, Some("bytes 0-9/10")).is_err());

        // Resume with matching 206 continues from `have`.
        assert_eq!(
            validate_download_response(200, StatusCode::PARTIAL_CONTENT, Some("bytes 200-999/1000")).unwrap(),
            200
        );
        // Resume when server ignores Range and sends 200 OK restarts cleanly from 0.
        assert_eq!(validate_download_response(200, StatusCode::OK, None).unwrap(), 0);
        // Resume with mismatched or missing Content-Range on 206 MUST fail instead of truncating to 0.
        assert!(
            validate_download_response(200, StatusCode::PARTIAL_CONTENT, Some("bytes 500-999/1000")).is_err()
        );
        assert!(validate_download_response(200, StatusCode::PARTIAL_CONTENT, None).is_err());
        assert!(validate_download_response(200, StatusCode::NO_CONTENT, None).is_err());
    }

    #[test]
    fn hf_cli_login_script_embeds_command_and_guidance() {
        let cmd = HfCliLoginCommand {
            display: "hf auth login".into(),
            shell_cmd: "'/opt/homebrew/bin/hf' auth login".into(),
        };
        let script = hf_cli_login_script(&cmd);
        assert!(script.starts_with("#!/bin/zsh -l\n"));
        assert!(script.contains("'/opt/homebrew/bin/hf' auth login"));
        assert!(script.contains("higher rate limits"));
    }

    #[test]
    fn quant_group_entry_file_returns_none_without_first_shard_or_gguf() {
        let shard2_gguf = QuantGroup {
            label: "Q4_K_M".into(),
            files: vec![RemoteFile {
                path: "Model-Q4_K_M-00002-of-00002.gguf".into(),
                size: 100,
                sha256: None,
            }],
            size: 100,
        };
        assert!(shard2_gguf.entry_file().is_none());

        let part2_basalt = QuantGroup {
            label: "NVFP4".into(),
            files: vec![RemoteFile {
                path: "Model-NVFP4-02.basalt".into(),
                size: 100,
                sha256: None,
            }],
            size: 100,
        };
        assert!(part2_basalt.entry_file().is_none());

        let empty = QuantGroup {
            label: "Q4_K_M".into(),
            files: vec![],
            size: 0,
        };
        assert!(empty.entry_file().is_none());

        let part1_basalt = QuantGroup {
            label: "NVFP4".into(),
            files: vec![
                RemoteFile { path: "Model-NVFP4-02.basalt".into(), size: 100, sha256: None },
                RemoteFile { path: "Model-NVFP4-01.basalt".into(), size: 100, sha256: None },
            ],
            size: 200,
        };
        assert_eq!(
            part1_basalt.entry_file().map(|f| f.path.as_str()),
            Some("Model-NVFP4-01.basalt")
        );
    }

    fn local_hub(url: &str, connections: usize) -> Hub {
        Hub {
            client: reqwest::Client::new(),
            endpoint: url.trim_end_matches("/file.bin").to_string(),
            token: None,
            connections,
            parallel_min_bytes: 1,
        }
    }

    fn remote(body: &[u8]) -> RemoteFile {
        use sha2::Digest;
        RemoteFile {
            path: "model.gguf".into(),
            size: body.len() as u64,
            sha256: Some(hex::encode(sha2::Sha256::digest(body))),
        }
    }

    fn temp_dest(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("sv-hub-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("model.gguf")
    }

    /// A pre-sized segmented `.part` holding only `body[..written]`.
    fn seed_segmented_part(dest: &Path, body: &[u8], written: usize) {
        let part = part_path(dest);
        let mut bytes = vec![0u8; body.len()];
        bytes[..written].copy_from_slice(&body[..written]);
        std::fs::write(&part, bytes).unwrap();
        let mut map = hub_segments::SegmentMap::new(body.len() as u64);
        map.insert(0, written as u64);
        std::fs::write(hub_segments::segments_path(&part), serde_json::to_vec(&map).unwrap()).unwrap();
        assert_eq!(partial_bytes(dest, body.len() as u64), written as u64);
    }

    #[tokio::test]
    async fn parallel_download_finishes_a_pre_sized_segmented_part() {
        let body = hub_segments::test_support::payload(20_000);
        let (url, _) = hub_segments::test_support::serve(body.clone(), true).await;
        let dest = temp_dest("parallel");
        seed_segmented_part(&dest, &body, 3000);
        let cancel = Arc::new(AtomicBool::new(false));
        let mut seen = Vec::new();
        local_hub(&url, 4)
            .download("org/repo", "main", &remote(&body), &dest, &cancel, |n| seen.push(n))
            .await
            .unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), *body);
        assert!(!hub_segments::segments_path(&part_path(&dest)).exists());
        // Progress starts from the written ranges, not the pre-sized file length.
        assert_eq!(seen.first(), Some(&3000));
        assert_eq!(seen.last(), Some(&20_000));
    }

    #[tokio::test]
    async fn single_stream_continues_a_segmented_part_from_its_prefix() {
        let body = hub_segments::test_support::payload(20_000);
        let (url, _) = hub_segments::test_support::serve(body.clone(), true).await;
        let dest = temp_dest("single");
        seed_segmented_part(&dest, &body, 3000);
        let cancel = Arc::new(AtomicBool::new(false));
        local_hub(&url, 1)
            .download("org/repo", "main", &remote(&body), &dest, &cancel, |_| {})
            .await
            .unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), *body);
    }

    #[tokio::test]
    async fn parallel_download_falls_back_when_ranges_are_ignored() {
        let body = hub_segments::test_support::payload(20_000);
        let (url, _) = hub_segments::test_support::serve(body.clone(), false).await;
        let dest = temp_dest("fallback");
        let cancel = Arc::new(AtomicBool::new(false));
        local_hub(&url, 4)
            .download("org/repo", "main", &remote(&body), &dest, &cancel, |_| {})
            .await
            .unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), *body);
    }
}
