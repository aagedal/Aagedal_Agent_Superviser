//! Supervised `kiwix-serve` sidecar process and typed HTTP client for searching and reading
//! offline ZIM libraries.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use serde::{Deserialize, Serialize};
use url::Url;

use super::html::{self, DEFAULT_MAX_CHARS, ExtractedArticle};
use super::opds::{self, RemoteLibrary, SearchResponse};
use crate::runtime;

/// Environment variable overriding where `kiwix-serve` is resolved.
pub const KIWIX_BINARY_ENV: &str = "SUPERVISER_KIWIX_SERVE";

/// Bundled resource subfolder inside `Contents/Resources/` (and dev `app-gpui/binaries/`).
pub const KIWIX_BUNDLED_FOLDER: &str = "kiwix";

/// Metadata about the resolved `kiwix-serve` executable.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KiwixRuntimeInfo {
    pub path: PathBuf,
    pub version: Option<String>,
    pub source: String,
}

fn kiwix_binary_name() -> &'static str {
    if cfg!(windows) {
        "kiwix-serve.exe"
    } else {
        "kiwix-serve"
    }
}

fn read_version_file(dir: &Path) -> Option<String> {
    std::fs::read_to_string(dir.join("VERSION"))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Locates the bundled `kiwix-serve` inside the `.app` bundle (or beside the executable in dev).
pub fn bundled_kiwix_serve() -> Option<(PathBuf, Option<String>)> {
    let name = kiwix_binary_name();
    let path = crate::paths::bundled_in(KIWIX_BUNDLED_FOLDER, name)
        .or_else(|| crate::paths::bundled(name))?;
    let version = path.parent().and_then(read_version_file);
    Some((path, version))
}

/// Resolves the active `kiwix-serve` executable, preferring:
/// 1. [`KIWIX_BINARY_ENV`] (`SUPERVISER_KIWIX_SERVE`)
/// 2. The bundled binary in `Contents/Resources/kiwix/kiwix-serve`
/// 3. `PATH` (including login shell `PATH`)
pub fn resolve_kiwix_serve() -> Option<KiwixRuntimeInfo> {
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
    crate::paths::find_program("kiwix-serve").map(|path| KiwixRuntimeInfo {
        path,
        version: None,
        source: "system PATH".into(),
    })
}

/// Returns the resolved path to `kiwix-serve`, if available.
pub fn find_kiwix_serve() -> Option<PathBuf> {
    resolve_kiwix_serve().map(|info| info.path)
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

        Ok(Self {
            child,
            pgid,
            port: config.port,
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
        KiwixClient::new(self.base_url())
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
        let url = format!("{}/catalog/v2/entries", self.base_url);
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
}
