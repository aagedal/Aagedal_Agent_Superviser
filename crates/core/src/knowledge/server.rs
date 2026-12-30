//! Supervised `kiwix-serve` sidecar process and typed HTTP client for searching and reading
//! offline ZIM libraries.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;
use url::Url;

use super::html::{self, DEFAULT_MAX_CHARS, ExtractedArticle};
use super::opds::{self, RemoteLibrary, SearchResponse};
use crate::managed::{self, read_version_file};
use crate::paths::Paths;
use crate::runtime;

/// Environment variable overriding where `kiwix-serve` is resolved.
pub const KIWIX_BINARY_ENV: &str = "SUPERVISER_KIWIX_SERVE";

/// Bundled resource subfolder inside `Contents/Resources/` (and dev `app-gpui/binaries/`).
pub const KIWIX_BUNDLED_FOLDER: &str = "kiwix";

const SIDECARS_JSON: &str = include_str!("../../../../app-gpui/sidecars.json");
const KIWIX_DOWNLOAD_PREFIX: &str = "https://download.kiwix.org/release/kiwix-tools/";
const MAX_KIWIX_ARCHIVE_BYTES: u64 = 128 * 1024 * 1024;

/// Metadata about the resolved `kiwix-serve` executable.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KiwixRuntimeInfo {
    pub path: PathBuf,
    pub version: Option<String>,
    pub source: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PinnedKiwixSource {
    version: String,
    url: String,
    sha256: String,
    member: String,
}

fn kiwix_binary_name() -> &'static str {
    if cfg!(windows) {
        "kiwix-serve.exe"
    } else {
        "kiwix-serve"
    }
}

fn host_kiwix_target() -> Option<&'static str> {
    if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        Some("aarch64-apple-darwin")
    } else if cfg!(all(target_os = "macos", target_arch = "x86_64")) {
        Some("x86_64-apple-darwin")
    } else {
        None
    }
}

fn is_safe_kiwix_version(version: &str) -> bool {
    !version.is_empty()
        && version == version.trim()
        && !version.contains('/')
        && !version.contains('\\')
        && !version.contains("..")
        && version
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
}

fn is_safe_archive_member(member: &str) -> bool {
    !member.is_empty()
        && !member.starts_with('/')
        && !member.starts_with('\\')
        && !member.contains('\0')
        && member
            .split(['/', '\\'])
            .all(|seg| !seg.is_empty() && seg != "." && seg != "..")
}

fn pinned_kiwix_source_for_target(target: &str) -> Option<PinnedKiwixSource> {
    let json: serde_json::Value = serde_json::from_str(SIDECARS_JSON).ok()?;
    let entry = json.get("kiwix-serve")?;
    let build = entry.get(target)?;
    let version = build
        .get("version")
        .or_else(|| entry.get("version"))
        .and_then(|v| v.as_str())?
        .trim()
        .to_string();
    if !is_safe_kiwix_version(&version) {
        return None;
    }
    let url = build.get("url")?.as_str()?.trim().to_string();
    if !crate::app_update::is_trusted_url(&url, KIWIX_DOWNLOAD_PREFIX) {
        return None;
    }
    let sha256 = build
        .get("sha256")?
        .as_str()?
        .trim()
        .to_ascii_lowercase();
    if sha256.len() != 64 || !sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let member = build.get("member")?.as_str()?.trim().to_string();
    if !is_safe_archive_member(&member) {
        return None;
    }
    Some(PinnedKiwixSource {
        version,
        url,
        sha256,
        member,
    })
}

/// Returns `true` when this host platform has a SHA-256-pinned `kiwix-serve` archive in
/// `sidecars.json` that can be downloaded and installed automatically on demand.
pub fn kiwix_auto_install_supported() -> bool {
    host_kiwix_target()
        .and_then(pinned_kiwix_source_for_target)
        .is_some()
}

/// Locates the bundled `kiwix-serve` inside the `.app` bundle (or beside the executable in dev).
pub fn bundled_kiwix_serve() -> Option<(PathBuf, Option<String>)> {
    let name = kiwix_binary_name();
    let path = crate::paths::bundled_in(KIWIX_BUNDLED_FOLDER, name)
        .or_else(|| crate::paths::bundled(name))?;
    let version = path.parent().and_then(read_version_file);
    Some((path, version))
}

/// Locates the app-managed `kiwix-serve` in `<data>/kiwix/<version>/kiwix-serve` pointed to by
/// `<data>/kiwix/current`.
pub fn managed_kiwix_serve(paths: &Paths) -> Option<(PathBuf, String)> {
    let root = paths.managed_kiwix_dir();
    let version = std::fs::read_to_string(root.join("current"))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| is_safe_kiwix_version(s))?;
    let dir = root.join(&version);
    let bin = dir.join(kiwix_binary_name());
    if !bin.is_file() {
        return None;
    }
    let label = read_version_file(&dir).unwrap_or(version);
    Some((bin, label))
}

/// Resolves the active `kiwix-serve` executable, preferring:
/// 1. [`KIWIX_BINARY_ENV`] (`SUPERVISER_KIWIX_SERVE`)
/// 2. The bundled binary in `Contents/Resources/kiwix/kiwix-serve`
/// 3. The app-managed binary in `<data>/kiwix/<version>/kiwix-serve`
/// 4. `PATH` (including login shell `PATH`)
pub fn resolve_kiwix_serve_with_paths(paths: Option<&Paths>) -> Option<KiwixRuntimeInfo> {
    if let Some(path) = std::env::var_os(KIWIX_BINARY_ENV).filter(|v| !v.is_empty()) {
        return Some(KiwixRuntimeInfo {
            path: PathBuf::from(path),
            version: None,
            source: KIWIX_BINARY_ENV.into(),
        });
    }
    if let Some((path, version)) = bundled_kiwix_serve() {
        return Some(KiwixRuntimeInfo {
            path,
            version,
            source: "bundled".into(),
        });
    }
    if let Some((path, version)) = paths.and_then(managed_kiwix_serve) {
        return Some(KiwixRuntimeInfo {
            path,
            version: Some(version),
            source: "managed".into(),
        });
    }
    crate::paths::find_program("kiwix-serve").map(|path| KiwixRuntimeInfo {
        path,
        version: None,
        source: "system PATH".into(),
    })
}

/// Resolves the active `kiwix-serve` executable using default app [`Paths`].
pub fn resolve_kiwix_serve() -> Option<KiwixRuntimeInfo> {
    let default_paths = Paths::new().ok();
    resolve_kiwix_serve_with_paths(default_paths.as_ref())
}

/// Returns the resolved path to `kiwix-serve`, if available.
pub fn find_kiwix_serve() -> Option<PathBuf> {
    resolve_kiwix_serve().map(|info| info.path)
}

/// Ensures `kiwix-serve` is available, downloading and SHA-256-verifying the pinned release from
/// `app-gpui/sidecars.json` into `<data>/kiwix/<version>/` when not already bundled or installed.
pub async fn ensure_kiwix_serve(paths: &Paths) -> anyhow::Result<KiwixRuntimeInfo> {
    if let Some(info) = resolve_kiwix_serve_with_paths(Some(paths)) {
        return Ok(info);
    }

    static INSTALL_LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
    let _guard = INSTALL_LOCK
        .get_or_init(|| tokio::sync::Mutex::new(()))
        .lock()
        .await;

    if let Some(info) = resolve_kiwix_serve_with_paths(Some(paths)) {
        return Ok(info);
    }

    let target = host_kiwix_target().ok_or_else(|| {
        anyhow::anyhow!(
            "Automatic kiwix-serve download is not configured for this platform — install kiwix-serve or set {KIWIX_BINARY_ENV}."
        )
    })?;
    let pinned = pinned_kiwix_source_for_target(target).ok_or_else(|| {
        anyhow::anyhow!(
            "No pinned kiwix-serve package found for {target} in sidecars.json — set {KIWIX_BINARY_ENV}."
        )
    })?;

    let root = paths.managed_kiwix_dir();
    crate::paths::private_dir(&root)
        .with_context(|| format!("creating managed kiwix dir {}", root.display()))?;

    let nonce = managed::random_nonce_hex(8)?;
    let stage = root.join(format!(".stage-{nonce}"));
    crate::paths::private_dir(&stage)
        .with_context(|| format!("creating kiwix staging dir {}", stage.display()))?;

    let result = download_and_install_kiwix(&root, &stage, &pinned).await;
    let _ = std::fs::remove_dir_all(&stage);
    result
}

async fn download_and_install_kiwix(
    root: &Path,
    stage: &Path,
    pinned: &PinnedKiwixSource,
) -> anyhow::Result<KiwixRuntimeInfo> {
    let redirect_policy = reqwest::redirect::Policy::custom(|attempt| {
        if attempt.previous().len() >= 5 {
            return attempt.error("too many redirects");
        }
        if attempt.url().scheme() != "https" {
            return attempt.error("refusing non-HTTPS redirect");
        }
        attempt.follow()
    });
    let client = reqwest::Client::builder()
        .user_agent(format!("AgentSuperviser/{}", env!("CARGO_PKG_VERSION")))
        .https_only(true)
        .timeout(Duration::from_secs(180))
        .redirect(redirect_policy)
        .build()
        .context("building HTTPS client for kiwix-serve download")?;

    let resp = client
        .get(&pinned.url)
        .send()
        .await
        .with_context(|| format!("downloading {}", pinned.url))?
        .error_for_status()
        .with_context(|| format!("downloading {}", pinned.url))?;

    if let Some(len) = resp.content_length()
        && len > MAX_KIWIX_ARCHIVE_BYTES
    {
        bail!(
            "kiwix-serve archive from {} exceeds safety size limit ({} bytes)",
            pinned.url,
            len
        );
    }

    let archive_path = stage.join("kiwix-tools.tar.gz");
    let mut file = tokio::fs::File::create(&archive_path)
        .await
        .with_context(|| format!("creating {}", archive_path.display()))?;
    let mut hasher = Sha256::new();
    let mut downloaded: u64 = 0;
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.with_context(|| format!("reading {}", pinned.url))?;
        downloaded = downloaded.saturating_add(chunk.len() as u64);
        if downloaded > MAX_KIWIX_ARCHIVE_BYTES {
            bail!(
                "kiwix-serve archive from {} exceeded safety size limit ({MAX_KIWIX_ARCHIVE_BYTES} bytes)",
                pinned.url
            );
        }
        hasher.update(&chunk);
        file.write_all(&chunk)
            .await
            .with_context(|| format!("writing {}", archive_path.display()))?;
    }
    file.flush().await?;
    drop(file);

    let actual_sha = hex::encode(hasher.finalize());
    if actual_sha != pinned.sha256 {
        bail!(
            "SHA-256 mismatch for kiwix-serve {}: expected {}, got {}",
            pinned.version,
            pinned.sha256,
            actual_sha
        );
    }

    let root_owned = root.to_path_buf();
    let stage_owned = stage.to_path_buf();
    let archive_owned = archive_path.clone();
    let pinned_owned = pinned.clone();
    tokio::task::spawn_blocking(move || {
        extract_and_promote_kiwix(&root_owned, &stage_owned, &archive_owned, &pinned_owned)
    })
    .await
    .context("joining kiwix-serve install task")?
}

fn extract_and_promote_kiwix(
    root: &Path,
    stage: &Path,
    archive_path: &Path,
    pinned: &PinnedKiwixSource,
) -> anyhow::Result<KiwixRuntimeInfo> {
    let unpacked = stage.join("unpacked");
    std::fs::create_dir_all(&unpacked)?;
    // Prefer the system tar over a PATH lookup, like the other installers, so a `tar` earlier
    // on PATH can't run in its place.
    let tar_bin = if Path::new("/usr/bin/tar").is_file() { "/usr/bin/tar" } else { "tar" };
    let out = std::process::Command::new(tar_bin)
        .arg("-xzf")
        .arg(archive_path)
        .arg("-C")
        .arg(&unpacked)
        .output()
        .context("running tar to extract kiwix-tools archive")?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        bail!("failed to extract kiwix-tools archive: {}", stderr.trim());
    }

    let canon_unpacked = std::fs::canonicalize(&unpacked)?;
    managed::verify_no_escaping_symlinks(&canon_unpacked, &unpacked, "kiwix-tools")?;

    let member_path = unpacked.join(&pinned.member);
    if !member_path.is_file() {
        bail!(
            "expected kiwix-serve binary not found in archive: {}",
            pinned.member
        );
    }
    let source_dir = member_path
        .parent()
        .ok_or_else(|| anyhow::anyhow!("invalid kiwix-serve archive member {}", pinned.member))?;

    let payload = stage.join("payload");
    std::fs::create_dir_all(&payload)?;
    let dest_bin = payload.join(kiwix_binary_name());
    std::fs::copy(&member_path, &dest_bin)
        .with_context(|| format!("copying {}", member_path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&dest_bin, std::fs::Permissions::from_mode(0o755))?;
    }

    for entry in std::fs::read_dir(source_dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        let upper = name_str.to_ascii_uppercase();
        if name_str.ends_with(".dylib")
            || upper.starts_with("LICENSE")
            || upper.starts_with("COPYING")
        {
            let src = entry.path();
            if src.is_file() {
                std::fs::copy(&src, payload.join(&name))?;
            }
        }
    }

    std::fs::write(payload.join("VERSION"), format!("{}\n", pinned.version))?;

    let final_dir = root.join(&pinned.version);
    if final_dir.exists() {
        std::fs::remove_dir_all(&final_dir)
            .with_context(|| format!("replacing existing {}", final_dir.display()))?;
    }
    std::fs::rename(&payload, &final_dir).with_context(|| {
        format!(
            "promoting staged kiwix-serve to {}",
            final_dir.display()
        )
    })?;
    crate::paths::write_private(
        &root.join("current"),
        format!("{}\n", pinned.version).as_bytes(),
    )?;

    Ok(KiwixRuntimeInfo {
        path: final_dir.join(kiwix_binary_name()),
        version: Some(pinned.version.clone()),
        source: "managed".into(),
    })
}

/// Configuration for launching a supervised [`KiwixServer`].
#[derive(Debug, Clone)]
pub struct KiwixServerConfig {
    pub binary: PathBuf,
    pub zim_files: Vec<PathBuf>,
    pub port: u16,
    pub log_file: PathBuf,
    /// Optional `<data>/run/kiwix.pid` file written on spawn and removed on stop/drop.
    pub pid_file: Option<PathBuf>,
    /// Number of worker threads (`--threads`). Defaults to 4.
    pub threads: u32,
}

/// Builds the CLI arguments passed to `kiwix-serve`.
pub fn args(config: &KiwixServerConfig) -> Vec<String> {
    let mut out = vec![
        "--address".into(),
        "127.0.0.1".into(),
        "--port".into(),
        config.port.to_string(),
        "--threads".into(),
        config.threads.max(1).to_string(),
        "--attachToProcess".into(),
        std::process::id().to_string(),
        "--skipInvalid".into(),
        "--nodatealiases".into(),
        "--blockexternal".into(),
    ];
    for zim in &config.zim_files {
        out.push(zim.display().to_string());
    }
    out
}

/// A running local `kiwix-serve` process bound strictly to `127.0.0.1:<port>`.
pub struct KiwixServer {
    child: tokio::process::Child,
    pgid: Option<u32>,
    port: u16,
    client: KiwixClient,
    zim_files: Vec<PathBuf>,
    log_file: PathBuf,
    pid_file: Option<PathBuf>,
    stopped: bool,
}

impl KiwixServer {
    /// Spawns `kiwix-serve` serving `config.zim_files` on `127.0.0.1:<port>`.
    pub fn spawn(config: KiwixServerConfig) -> anyhow::Result<Self> {
        if config.zim_files.is_empty() {
            bail!("cannot start kiwix-serve without at least one .zim file");
        }
        if let Some(parent) = config.log_file.parent() {
            crate::paths::private_dir(parent)?;
        }
        let mut log_opts = std::fs::OpenOptions::new();
        log_opts.create(true).write(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            log_opts.mode(0o600);
        }
        let log = log_opts
            .open(&config.log_file)
            .with_context(|| format!("opening {}", config.log_file.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = log.set_permissions(std::fs::Permissions::from_mode(0o600));
        }
        let log_err = log.try_clone()?;

        let argv = args(&config);
        let mut cmd = tokio::process::Command::new(&config.binary);
        cmd.args(&argv)
            .stdin(Stdio::null())
            .stdout(Stdio::from(log))
            .stderr(Stdio::from(log_err))
            .kill_on_drop(true);
        #[cfg(unix)]
        cmd.process_group(0);

        let child = cmd
            .spawn()
            .with_context(|| format!("starting kiwix-serve ({})", config.binary.display()))?;
        let pgid = child.id();

        if let Some(pid_path) = &config.pid_file
            && let Some(pid) = pgid
        {
            let _ = crate::paths::write_private(pid_path, format!("{pid}\n{}\n", config.port).as_bytes());
        }

        let client = KiwixClient::new(format!("http://127.0.0.1:{}", config.port));

        Ok(Self {
            child,
            pgid,
            port: config.port,
            client,
            zim_files: config.zim_files,
            log_file: config.log_file,
            pid_file: config.pid_file,
            stopped: false,
        })
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn base_url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    pub fn zim_files(&self) -> &[PathBuf] {
        &self.zim_files
    }

    pub fn client(&self) -> KiwixClient {
        self.client.clone()
    }

    pub fn is_running(&mut self) -> bool {
        match self.child.try_wait() {
            Ok(None) => true,
            Ok(Some(_)) => {
                self.cleanup_pid_file();
                self.stopped = true;
                self.pgid = None;
                false
            }
            Err(_) => false,
        }
    }

    /// Polls `/catalog/v2/entries` until `kiwix-serve` answers cleanly, returning the loaded books.
    pub async fn wait_ready(&mut self, timeout: Duration) -> anyhow::Result<Vec<RemoteLibrary>> {
        let client = self.client();
        let start = Instant::now();
        loop {
            if let Some(status) = self.child.try_wait()? {
                self.cleanup_pid_file();
                self.stopped = true;
                self.pgid = None;
                let tail = runtime::read_log_tail(&self.log_file, 4096).unwrap_or_default();
                bail!("kiwix-serve exited early ({status}): {}", tail.trim());
            }
            if runtime::port_owned_by_child(self.port, self.child.id(), self.pgid).await
                && let Ok(books) = client.books().await
            {
                return Ok(books);
            }
            if start.elapsed() > timeout {
                let tail = runtime::read_log_tail(&self.log_file, 4096).unwrap_or_default();
                bail!(
                    "kiwix-serve did not become ready within {}s: {}",
                    timeout.as_secs(),
                    tail.trim()
                );
            }
            tokio::time::sleep(Duration::from_millis(120)).await;
        }
    }

    fn cleanup_pid_file(&mut self) {
        if let Some(pid_path) = self.pid_file.take() {
            Self::remove_owned_pid_file(&pid_path, self.pgid);
        }
    }

    fn remove_owned_pid_file(pid_path: &Path, expected_pid: Option<u32>) {
        let Some(expected) = expected_pid else {
            return;
        };
        let owned = std::fs::read_to_string(pid_path)
            .ok()
            .and_then(|s| s.lines().next().and_then(|l| l.trim().parse::<u32>().ok()))
            .is_some_and(|pid| pid == expected);
        if owned {
            let _ = std::fs::remove_file(pid_path);
        }
    }

    pub async fn stop(&mut self) {
        runtime::stop_child_group(&mut self.child, self.pgid).await;
        self.cleanup_pid_file();
        self.stopped = true;
        self.pgid = None;
    }
}

impl Drop for KiwixServer {
    fn drop(&mut self) {
        if !self.stopped && self.child.id().is_some() {
            runtime::kill_process_group_sync(self.pgid);
        }
        self.cleanup_pid_file();
    }
}

/// Clean article payload returned by [`KiwixClient::read_article`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArticleContent {
    pub book: String,
    pub path: String,
    pub title: String,
    pub headings: Vec<String>,
    pub matched_section: Option<String>,
    pub content: String,
    pub truncated: bool,
    pub total_chars: usize,
    /// Clickable localhost URL served by `kiwix-serve`.
    pub local_url: String,
}

/// Typed client for talking to a local `kiwix-serve` instance.
#[derive(Clone)]
pub struct KiwixClient {
    client: reqwest::Client,
    base_url: String,
}

/// Redirect policy for [`KiwixClient`]: allows intra-ZIM article redirects that stay on the exact
/// same local `kiwix-serve` origin (`scheme`, `host`, `port`) and refuses cross-origin/cross-port
/// redirects so a hijacked local port cannot induce host-process SSRF.
fn same_origin_redirect_policy(base_url: &str) -> reqwest::redirect::Policy {
    let expected = Url::parse(base_url).ok().map(|u| {
        (
            u.scheme().to_string(),
            u.host_str().map(str::to_ascii_lowercase),
            u.port_or_known_default(),
        )
    });
    reqwest::redirect::Policy::custom(move |attempt| {
        if attempt.previous().len() >= 10 {
            return attempt.error("too many redirects");
        }
        let Some((ref exp_scheme, ref exp_host, exp_port)) = expected else {
            return attempt.error("refusing redirect for invalid kiwix-serve base URL");
        };
        let target = attempt.url();
        let same_origin = target.scheme() == exp_scheme.as_str()
            && target.host_str().map(str::to_ascii_lowercase) == *exp_host
            && target.port_or_known_default() == exp_port;
        if same_origin {
            attempt.follow()
        } else {
            attempt.error("refusing redirect outside local kiwix-serve origin")
        }
    })
}

impl KiwixClient {
    pub fn new(base_url: impl Into<String>) -> Self {
        let base_url = base_url.into().trim_end_matches('/').to_string();
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(same_origin_redirect_policy(&base_url))
            .connect_timeout(Duration::from_secs(3))
            .timeout(Duration::from_secs(20))
            .build()
            .expect("HTTP client");
        Self { client, base_url }
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// Builds a validated localhost viewer URL (`/content/<book>/<path>[#<section>]`) for
    /// opening an offline article directly in the user's web browser.
    pub fn article_url(
        &self,
        book: &str,
        path: &str,
        section: Option<&str>,
    ) -> anyhow::Result<String> {
        let book = book.trim();
        validate_segment(book, "book")?;
        let clean_path = sanitize_article_path(path)?;
        let mut url = Url::parse(&self.base_url).context("parsing kiwix-serve base URL")?;
        {
            let mut segs = url
                .path_segments_mut()
                .map_err(|_| anyhow::anyhow!("invalid kiwix-serve base URL"))?;
            segs.push("content");
            segs.push(book);
            for seg in clean_path.split('/') {
                segs.push(seg);
            }
        }
        if let Some(sec) = section.map(str::trim).filter(|s| !s.is_empty()) {
            url.set_fragment(Some(&sec.replace(' ', "_")));
        }
        Ok(url.into())
    }

    /// Lists all books currently served by `kiwix-serve` via `/catalog/v2/entries`.
    pub async fn books(&self) -> anyhow::Result<Vec<RemoteLibrary>> {
        const MAX_CATALOG_BYTES: usize = 8 * 1024 * 1024;
        // libkiwix returns only 10 entries when `count` is omitted. A large positive count works on
        // every version (negative means "all" only in newer ones); the byte cap still applies.
        let url = format!("{}/catalog/v2/entries?count=100000", self.base_url);
        let resp = self
            .client
            .get(&url)
            .send()
            .await?
            .error_for_status()
            .context("querying local kiwix-serve catalog")?;
        let xml = super::opds::read_response_text_bounded(resp, MAX_CATALOG_BYTES, "kiwix catalog").await?;
        opds::parse_opds_feed(&xml)
    }

    /// Runs a full-text search across all loaded ZIMs (or a single `book` when provided).
    pub async fn search(
        &self,
        query: &str,
        book: Option<&str>,
        limit: usize,
    ) -> anyhow::Result<SearchResponse> {
        let query = query.trim();
        if query.is_empty() {
            return Ok(SearchResponse {
                total_results: 0,
                hits: Vec::new(),
            });
        }
        let mut url = Url::parse(&format!("{}/search", self.base_url))
            .context("building kiwix-serve search URL")?;
        {
            let mut pairs = url.query_pairs_mut();
            pairs.append_pair("pattern", query);
            pairs.append_pair("format", "xml");
            pairs.append_pair("pageLength", &limit.clamp(1, 25).to_string());
            if let Some(book_id) = book.map(str::trim).filter(|s| !s.is_empty()) {
                validate_segment(book_id, "book")?;
                pairs.append_pair("content", book_id);
            }
        }
        const MAX_SEARCH_BYTES: usize = 4 * 1024 * 1024;
        let resp = self
            .client
            .get(url)
            .send()
            .await?
            .error_for_status()
            .context("searching local kiwix-serve")?;
        let xml = super::opds::read_response_text_bounded(resp, MAX_SEARCH_BYTES, "kiwix search").await?;
        opds::parse_search_rss(&xml, &self.base_url)
    }

    /// Fetches an article from `kiwix-serve` via `/raw/<book>/content/<path>` and converts it
    /// into clean, token-frugal Markdown.
    pub async fn read_article(
        &self,
        book: &str,
        path: &str,
        section: Option<&str>,
        max_chars: Option<usize>,
    ) -> anyhow::Result<ArticleContent> {
        let book = book.trim();
        validate_segment(book, "book")?;
        let clean_path = sanitize_article_path(path)?;

        let mut raw_url = Url::parse(&self.base_url).context("parsing kiwix-serve base URL")?;
        {
            let mut segs = raw_url
                .path_segments_mut()
                .map_err(|_| anyhow::anyhow!("invalid kiwix-serve base URL"))?;
            segs.push("raw");
            segs.push(book);
            segs.push("content");
            for seg in clean_path.split('/') {
                segs.push(seg);
            }
        }

        let response = self
            .client
            .get(raw_url)
            .send()
            .await?
            .error_for_status()
            .with_context(|| format!("fetching article {book}/{clean_path}"))?;
        if let Some(ct) = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
        {
            let mime = ct.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
            let is_text = mime.starts_with("text/")
                || mime == "application/xhtml+xml"
                || mime == "application/xml";
            if !mime.is_empty() && !is_text {
                bail!("refusing to read non-text ZIM entry `{clean_path}` (Content-Type: {mime})");
            }
        }
        const MAX_ARTICLE_BYTES: usize = 16 * 1024 * 1024;
        let body = super::opds::read_response_text_bounded(
            response,
            MAX_ARTICLE_BYTES,
            &format!("article {book}/{clean_path}"),
        )
        .await?;

        let cap = max_chars.unwrap_or(DEFAULT_MAX_CHARS);
        let extracted: ExtractedArticle = html::html_to_markdown(&body, section, cap);
        let local_url = self.article_url(book, &clean_path, section)?;

        Ok(ArticleContent {
            book: book.to_string(),
            path: clean_path,
            title: extracted.title,
            headings: extracted.headings,
            matched_section: extracted.matched_section,
            content: extracted.content,
            truncated: extracted.truncated,
            total_chars: extracted.total_chars,
            local_url,
        })
    }
}

fn validate_segment(seg: &str, label: &str) -> anyhow::Result<()> {
    if seg.is_empty()
        || seg == "."
        || seg == ".."
        || seg.contains('/')
        || seg.contains('\\')
        || seg.contains('?')
        || seg.contains('#')
    {
        bail!("invalid {label} identifier: {seg:?}");
    }
    Ok(())
}

fn sanitize_article_path(path: &str) -> anyhow::Result<String> {
    let trimmed = path.trim().trim_start_matches('/');
    if trimmed.is_empty()
        || trimmed.contains('\\')
        || trimmed.chars().any(char::is_control)
    {
        bail!("invalid article path: {path:?}");
    }
    let parts: Vec<&str> = trimmed.split('/').collect();
    for p in &parts {
        if p.is_empty() || *p == "." || *p == ".." {
            bail!("invalid article path traversal: {path:?}");
        }
        // Reject percent-encoded traversal segments like `%2e%2e` or `%2f` as well.
        if p.contains('%')
            && let Some(decoded) = super::opds::percent_decode_utf8(p)
            && (decoded.is_empty()
                || decoded == "."
                || decoded == ".."
                || decoded.contains('/')
                || decoded.contains('\\'))
        {
            bail!("invalid article path traversal: {path:?}");
        }
    }
    Ok(parts.join("/"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_loopback_and_self_attaching_args() {
        let cfg = KiwixServerConfig {
            binary: PathBuf::from("/usr/local/bin/kiwix-serve"),
            zim_files: vec![PathBuf::from("/data/wiki.zim"), PathBuf::from("/data/mdn.zim")],
            port: 19234,
            log_file: PathBuf::from("/tmp/kiwix.log"),
            pid_file: None,
            threads: 4,
        };
        let argv = args(&cfg);
        assert!(argv.windows(2).any(|w| w == ["--address", "127.0.0.1"]));
        assert!(argv.windows(2).any(|w| w == ["--port", "19234"]));
        assert!(argv.iter().any(|a| a == "--attachToProcess"));
        assert!(argv.iter().any(|a| a == "--skipInvalid"));
        assert!(argv.iter().any(|a| a == "--nodatealiases"));
        assert!(argv.iter().any(|a| a == "--blockexternal"));
        assert_eq!(&argv[argv.len() - 2..], ["/data/wiki.zim", "/data/mdn.zim"]);
    }

    #[test]
    fn rejects_path_traversal_in_article_paths() {
        assert_eq!(sanitize_article_path("/A/Rust").unwrap(), "A/Rust");
        assert_eq!(sanitize_article_path("index").unwrap(), "index");
        assert_eq!(sanitize_article_path("A/What_If?").unwrap(), "A/What_If?");
        assert!(sanitize_article_path("../etc/passwd").is_err());
        assert!(sanitize_article_path("A/../B").is_err());
        assert!(sanitize_article_path("A/B\nC").is_err());
        assert!(sanitize_article_path("").is_err());
    }

    #[test]
    fn article_url_percent_encodes_spaces_and_adds_section_fragment() {
        let client = KiwixClient::new("http://127.0.0.1:18765/");
        let url = client
            .article_url("wiki_en", "A/C++ programming", Some("Standard library"))
            .unwrap();
        assert_eq!(
            url,
            "http://127.0.0.1:18765/content/wiki_en/A/C++%20programming#Standard_library"
        );
        // Round-trip a percent-encoded search link (including `?` and `#`) without double-encoding `%`.
        let (book, path) = super::opds::split_content_link("/content/wiki_en/A/Caf%C3%A9%20C%23").unwrap();
        assert_eq!(book, "wiki_en");
        assert_eq!(path, "A/Café C#");
        let roundtrip = client.article_url(&book, &path, None).unwrap();
        assert_eq!(roundtrip, "http://127.0.0.1:18765/content/wiki_en/A/Caf%C3%A9%20C%23");
        let (qbook, qpath) = super::opds::split_content_link("/content/wiki_en/A/What_If%3F").unwrap();
        assert_eq!(qpath, "A/What_If?");
        assert_eq!(
            client.article_url(&qbook, &qpath, None).unwrap(),
            "http://127.0.0.1:18765/content/wiki_en/A/What_If%3F"
        );
        // Percent-encoded traversal is rejected by both split_content_link and sanitize_article_path.
        assert!(super::opds::split_content_link("/content/wiki_en/A/%2e%2e/secret").is_none());
        assert!(sanitize_article_path("A/%2e%2e/secret").is_err());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn early_exit_cleans_up_owned_pid_file() {
        let dir = std::env::temp_dir().join(format!("superviser-kiwix-pid-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let fake = dir.join("fake-kiwix");
        std::fs::write(&fake, "#!/bin/sh\nexit 1\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o700)).unwrap();

        let pid_file = dir.join("kiwix.pid");
        let cfg = KiwixServerConfig {
            binary: fake,
            zim_files: vec![dir.join("dummy.zim")],
            port: 19235,
            log_file: dir.join("kiwix.log"),
            pid_file: Some(pid_file.clone()),
            threads: 1,
        };
        let mut srv = KiwixServer::spawn(cfg).unwrap();
        assert!(pid_file.is_file(), "spawn should create pid file");
        let err = srv.wait_ready(Duration::from_secs(2)).await;
        assert!(err.is_err());
        assert!(!pid_file.exists(), "early exit must clean up owned kiwix.pid");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sidecars_json_pins_kiwix_serve_for_macos_targets_and_managed_resolution_works() {
        let arm64 = pinned_kiwix_source_for_target("aarch64-apple-darwin")
            .expect("aarch64-apple-darwin kiwix-serve pin in sidecars.json");
        assert!(is_safe_kiwix_version(&arm64.version));
        assert!(arm64.url.starts_with(KIWIX_DOWNLOAD_PREFIX));
        assert_eq!(arm64.sha256.len(), 64);
        assert!(arm64.member.ends_with("/kiwix-serve"));

        let x64 = pinned_kiwix_source_for_target("x86_64-apple-darwin")
            .expect("x86_64-apple-darwin kiwix-serve pin in sidecars.json");
        assert_eq!(x64.version, arm64.version);
        assert!(!is_safe_kiwix_version("../4.0.0"));
        assert!(!is_safe_archive_member("../kiwix-serve"));

        let dir = std::env::temp_dir().join(format!(
            "superviser-managed-kiwix-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let paths = Paths::at(&dir);
        assert!(managed_kiwix_serve(&paths).is_none());

        let ver_dir = paths.managed_kiwix_dir().join("4.0.0");
        std::fs::create_dir_all(&ver_dir).unwrap();
        let bin = ver_dir.join(kiwix_binary_name());
        std::fs::write(&bin, b"fake").unwrap();
        std::fs::write(ver_dir.join("VERSION"), "4.0.0\n").unwrap();
        std::fs::write(paths.managed_kiwix_dir().join("current"), "4.0.0\n").unwrap();

        let (found_path, found_ver) = managed_kiwix_serve(&paths).expect("managed kiwix-serve");
        assert_eq!(found_path, bin);
        assert_eq!(found_ver, "4.0.0");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
