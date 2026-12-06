//! Kiwix OPDS v2 catalog, Metalink4 (`.meta4`), and `kiwix-serve` OpenSearch RSS XML parsers.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use anyhow::{Context, bail};
use serde::{Deserialize, Serialize};
use url::{Host, Url};

/// Default public Kiwix library OPDS base URL.
pub const DEFAULT_OPDS_ENDPOINT: &str = "https://library.kiwix.org";

/// A book/archive entry from a Kiwix OPDS v2 Atom feed (either `library.kiwix.org` or a local
/// `kiwix-serve` instance's `/catalog/v2/entries`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteLibrary {
    /// Entry UUID/URN from `<id>`.
    pub id: String,
    /// Stable Kiwix book slug from `<name>` (e.g. `"wikipedia_en_top"`).
    pub name: String,
    /// Optional variant flavour from `<flavour>` (e.g. `"mini"`, `"nopic"`, `"maxi"`, `""`).
    pub flavour: String,
    /// Human-readable title from `<title>`.
    pub title: String,
    /// Short description from `<summary>`.
    pub summary: String,
    /// ISO 639-3 language code from `<language>` (e.g. `"eng"`).
    pub language: String,
    /// Category slug from `<category>` (e.g. `"wikipedia"`).
    pub category: String,
    /// Release/revision timestamp from `<updated>` (ISO 8601 UTC, e.g. `"2026-09-14T00:00:00Z"`).
    pub updated: String,
    /// Optional `<dc:issued>` timestamp.
    pub issued: Option<String>,
    /// Number of articles inside the ZIM, when reported.
    pub article_count: Option<u64>,
    /// Number of media entries inside the ZIM, when reported.
    pub media_count: Option<u64>,
    /// Reported byte size from the acquisition link's `length` attribute.
    pub size_bytes: u64,
    /// Direct download or `.meta4` Metalink URL from the OPDS open-access acquisition `<link>`.
    pub acquisition_url: Option<String>,
    /// Content root path/URL from `<link type="text/html" href="...">` (on local `kiwix-serve`,
    /// e.g. `"/content/wikipedia_en_top_nopic_2026-09"`).
    pub content_href: Option<String>,
    /// Whether the ZIM advertises an embedded Xapian full-text index (`_ftindex:yes`).
    pub has_fulltext_index: bool,
}

impl RemoteLibrary {
    /// Canonical filesystem-safe library key combining `name` and `flavour`
    /// (e.g. `"wikipedia_en_top_nopic"` or `"devdocs_en_rust"`).
    pub fn key(&self) -> String {
        library_key(&self.name, &self.flavour)
    }

    /// Best available release timestamp (`issued` if non-empty, otherwise `updated`).
    pub fn release_date(&self) -> &str {
        self.issued
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(&self.updated)
    }

    /// Short `YYYY-MM` (or `YYYY-MM-DD`) release tag derived from [`Self::release_date`].
    pub fn release_tag(&self) -> String {
        release_tag_from_iso(self.release_date())
    }

    /// Book identifier used by local `kiwix-serve` URLs (`/content/<book_id>/...`), extracted
    /// from [`Self::content_href`].
    pub fn local_book_id(&self) -> Option<&str> {
        let href = self.content_href.as_deref()?;
        href.strip_prefix("/content/")
            .map(|rest| rest.trim_matches('/'))
            .filter(|s| !s.is_empty() && !s.contains('/'))
    }
}

/// Canonical filesystem-safe key combining a Kiwix `<name>` and `<flavour>`.
pub fn library_key(name: &str, flavour: &str) -> String {
    let raw = if flavour.trim().is_empty() {
        name.trim().to_string()
    } else {
        format!("{}_{}", name.trim(), flavour.trim())
    };
    sanitize_key(&raw)
}

/// Sanitizes an arbitrary library slug into a safe single path segment.
pub fn sanitize_key(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.') {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    let trimmed = out.trim_matches('.');
    if trimmed.is_empty() {
        "library".to_string()
    } else {
        trimmed.replace("..", "_")
    }
}

/// Extracts a `YYYY-MM-DD` (or `YYYY-MM`) directory-safe release tag from an ISO 8601 timestamp.
pub fn release_tag_from_iso(iso: &str) -> String {
    let date_part = iso.trim().split('T').next().unwrap_or("").trim();
    let b = date_part.as_bytes();
    if b.len() >= 10
        && b[4] == b'-'
        && b[7] == b'-'
        && b[..4].iter().all(u8::is_ascii_digit)
        && b[5..7].iter().all(u8::is_ascii_digit)
        && b[8..10].iter().all(u8::is_ascii_digit)
    {
        return date_part[..10].to_string();
    }
    if b.len() >= 7
        && b[4] == b'-'
        && b[..4].iter().all(u8::is_ascii_digit)
        && b[5..7].iter().all(u8::is_ascii_digit)
    {
        return date_part[..7].to_string();
    }
    "unknown".to_string()
}

fn is_disallowed_ipv4(ip: Ipv4Addr, allow_loopback: bool) -> bool {
    if allow_loopback && ip.is_loopback() {
        return false;
    }
    let octets = ip.octets();
    let is_cgnat = octets[0] == 100 && (octets[1] & 0b1100_0000) == 64;
    let is_current_net = octets[0] == 0;
    ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_unspecified()
        || ip.is_broadcast()
        || ip.is_multicast()
        || ip.is_documentation()
        || is_cgnat
        || is_current_net
}

fn is_disallowed_ipv6(ip: Ipv6Addr, allow_loopback: bool) -> bool {
    if allow_loopback && ip.is_loopback() {
        return false;
    }
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_disallowed_ipv4(v4, allow_loopback);
    }
    if !ip.is_unspecified()
        && !ip.is_loopback()
        && let Some(v4) = ip.to_ipv4()
    {
        return is_disallowed_ipv4(v4, allow_loopback);
    }
    let seg0 = ip.segments()[0];
    let is_unique_local = (seg0 & 0xfe00) == 0xfc00;
    let is_link_local = (seg0 & 0xffc0) == 0xfe80;
    let is_site_local = (seg0 & 0xffc0) == 0xfec0;
    ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_multicast()
        || is_unique_local
        || is_link_local
        || is_site_local
}

fn is_disallowed_ip(ip: IpAddr, allow_loopback: bool) -> bool {
    match ip {
        IpAddr::V4(v4) => is_disallowed_ipv4(v4, allow_loopback),
        IpAddr::V6(v6) => is_disallowed_ipv6(v6, allow_loopback),
    }
}

pub(crate) fn validate_remote_url_parsed(
    url: &Url,
    require_https: bool,
    allow_loopback: bool,
) -> anyhow::Result<()> {
    let scheme = url.scheme();
    if require_https {
        if !scheme.eq_ignore_ascii_case("https") {
            bail!("remote URL must use https://: {url}");
        }
    } else if !scheme.eq_ignore_ascii_case("https") && !scheme.eq_ignore_ascii_case("http") {
        bail!("remote URL must use http:// or https://: {url}");
    }
    match url.host() {
        Some(Host::Ipv4(ip)) => {
            if is_disallowed_ipv4(ip, allow_loopback) {
                bail!("remote URL targets disallowed IP address {ip}: {url}");
            }
        }
        Some(Host::Ipv6(ip)) => {
            if is_disallowed_ipv6(ip, allow_loopback) {
                bail!("remote URL targets disallowed IPv6 address {ip}: {url}");
            }
        }
        Some(Host::Domain(domain)) => {
            let host = domain.trim_end_matches('.').to_ascii_lowercase();
            if host.is_empty() {
                bail!("remote URL has empty host: {url}");
            }
            if let Ok(ip) = host.parse::<IpAddr>() {
                if is_disallowed_ip(ip, allow_loopback) {
                    bail!("remote URL targets disallowed IP address {ip}: {url}");
                }
            } else {
                let is_loopback_name = host == "localhost" || host.ends_with(".localhost");
                if is_loopback_name && !allow_loopback {
                    bail!("remote URL targets disallowed localhost host: {url}");
                }
                if host == "local"
                    || host.ends_with(".local")
                    || host.ends_with(".internal")
                    || host.ends_with(".home.arpa")
                {
                    bail!("remote URL targets disallowed local/internal host {host}: {url}");
                }
            }
        }
        None => bail!("remote URL is missing a host: {url}"),
    }
    Ok(())
}

pub(crate) fn validate_remote_url(
    raw: &str,
    require_https: bool,
    allow_loopback: bool,
) -> anyhow::Result<Url> {
    let url = Url::parse(raw.trim()).with_context(|| format!("invalid remote URL: {raw:?}"))?;
    validate_remote_url_parsed(&url, require_https, allow_loopback)?;
    Ok(url)
}

pub(crate) struct SsrfSafeDnsResolver {
    allow_loopback: bool,
}

impl SsrfSafeDnsResolver {
    pub(crate) fn new(allow_loopback: bool) -> Self {
        Self { allow_loopback }
    }
}

impl reqwest::dns::Resolve for SsrfSafeDnsResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let allow_loopback = self.allow_loopback;
        let host = name.as_str().to_string();
        Box::pin(async move {
            let addrs: Vec<std::net::SocketAddr> = tokio::net::lookup_host((host.as_str(), 0))
                .await
                .map_err(|e| -> Box<dyn std::error::Error + Send + Sync> { Box::new(e) })?
                .collect();
            if addrs.is_empty() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    format!("DNS lookup returned no addresses for {host}"),
                )
                .into());
            }
            for addr in &addrs {
                if is_disallowed_ip(addr.ip(), allow_loopback) {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        format!(
                            "DNS resolution for {host} returned disallowed IP address {}",
                            addr.ip()
                        ),
                    )
                    .into());
                }
            }
            let iter: reqwest::dns::Addrs = Box::new(addrs.into_iter());
            Ok(iter)
        })
    }
}

pub(crate) fn ssrf_safe_redirect_policy(
    allow_http: bool,
    allow_loopback: bool,
) -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(move |attempt| {
        if attempt.previous().len() >= 10 {
            return attempt.error("too many redirects");
        }
        let prev_was_https = attempt
            .previous()
            .iter()
            .any(|u| u.scheme().eq_ignore_ascii_case("https"));
        let require_https = !allow_http || prev_was_https;
        if let Err(err) = validate_remote_url_parsed(attempt.url(), require_https, allow_loopback) {
            return attempt.error(err);
        }
        attempt.follow()
    })
}

/// Parsed Metalink4 (`.meta4`) download descriptor returned by Kiwix mirrors.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Metalink {
    pub filename: String,
    pub size_bytes: u64,
    pub sha256: Option<String>,
    /// Candidate download URLs ordered from highest preference (lowest priority number) to lowest.
    pub urls: Vec<String>,
}

/// Parsed search result set returned by `kiwix-serve`'s `/search?...&format=xml` endpoint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchResponse {
    pub total_results: u64,
    pub hits: Vec<SearchHit>,
}

/// A single full-text search hit from `kiwix-serve`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchHit {
    /// Local `kiwix-serve` book id (first segment after `/content/`).
    pub book: String,
    /// Human-readable book title (e.g. `"Wikipedia"` or `"MDN Web Docs"`).
    pub book_title: String,
    /// Article title.
    pub title: String,
    /// Article path within the book (e.g. `"A/Rust_(programming_language)"` or `"index"`).
    pub path: String,
    /// Cleaned plain-text excerpt around the match.
    pub snippet: String,
    /// Approximate article word count when reported by `kiwix-serve`.
    pub word_count: Option<u64>,
    /// Clickable localhost URL served by `kiwix-serve` (populated by [`super::server::KiwixClient`]).
    pub local_url: String,
}

const MAX_CATALOG_XML_BYTES: usize = 8 * 1024 * 1024;

/// Reads an HTTP response body into a UTF-8 string up to `max_bytes`, failing explicitly if larger.
pub(crate) async fn read_response_text_bounded(
    response: reqwest::Response,
    max_bytes: usize,
    label: &str,
) -> anyhow::Result<String> {
    use futures_util::StreamExt;
    if let Some(len) = response.content_length()
        && len > max_bytes as u64
    {
        bail!("{label} exceeds maximum allowed size ({max_bytes} bytes)");
    }
    let mut stream = response.bytes_stream();
    let mut buf = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.with_context(|| format!("reading {label}"))?;
        if buf.len().saturating_add(chunk.len()) > max_bytes {
            bail!("{label} exceeds maximum allowed size ({max_bytes} bytes)");
        }
        buf.extend_from_slice(&chunk);
    }
    String::from_utf8(buf).with_context(|| format!("{label} is not valid UTF-8"))
}

/// HTTP client for Kiwix's OPDS v2 catalog API (`https://library.kiwix.org` by default).
#[derive(Clone)]
pub struct KiwixCatalogClient {
    client: reqwest::Client,
    endpoint: String,
}

impl Default for KiwixCatalogClient {
    fn default() -> Self {
        Self::new()
    }
}

impl KiwixCatalogClient {
    pub fn new() -> Self {
        Self::with_endpoint(DEFAULT_OPDS_ENDPOINT)
    }

    pub fn with_endpoint(endpoint: impl Into<String>) -> Self {
        let client = reqwest::Client::builder()
            .user_agent(concat!("agent-superviser/", env!("CARGO_PKG_VERSION")))
            .connect_timeout(std::time::Duration::from_secs(15))
            .read_timeout(std::time::Duration::from_secs(60))
            .dns_resolver(std::sync::Arc::new(SsrfSafeDnsResolver::new(false)))
            .redirect(ssrf_safe_redirect_policy(true, false))
            .build()
            .expect("HTTP client");
        Self {
            client,
            endpoint: endpoint.into().trim_end_matches('/').to_string(),
        }
    }

    pub(crate) fn http(&self) -> &reqwest::Client {
        &self.client
    }

    /// Looks up the latest release for a specific Kiwix `(name, flavour)` pair.
    pub async fn lookup_by_name(
        &self,
        name: &str,
        flavour: &str,
    ) -> anyhow::Result<Option<RemoteLibrary>> {
        let mut url = Url::parse(&format!("{}/catalog/v2/entries", self.endpoint))
            .context("building OPDS lookup URL")?;
        validate_remote_url_parsed(&url, true, false)?;
        url.query_pairs_mut()
            .append_pair("name", name)
            .append_pair("count", "20");
        let resp = self
            .client
            .get(url)
            .send()
            .await?
            .error_for_status()
            .with_context(|| format!("fetching Kiwix OPDS entry for {name}"))?;
        let xml = read_response_text_bounded(resp, MAX_CATALOG_XML_BYTES, "Kiwix OPDS feed").await?;
        let mut entries = parse_opds_feed(&xml)?;
        entries.retain(|e| e.name == name && e.flavour == flavour);
        entries.sort_by(|a, b| b.release_date().cmp(a.release_date()));
        Ok(entries.into_iter().next())
    }

    /// Searches the Kiwix OPDS catalog with optional query, ISO 639-3 language, and category.
    pub async fn search(
        &self,
        query: Option<&str>,
        lang: Option<&str>,
        category: Option<&str>,
        count: usize,
    ) -> anyhow::Result<Vec<RemoteLibrary>> {
        let mut url = Url::parse(&format!("{}/catalog/v2/entries", self.endpoint))
            .context("building OPDS search URL")?;
        validate_remote_url_parsed(&url, true, false)?;
        {
            let mut pairs = url.query_pairs_mut();
            if let Some(q) = query.map(str::trim).filter(|s| !s.is_empty()) {
                pairs.append_pair("q", q);
            }
            if let Some(l) = lang.map(str::trim).filter(|s| !s.is_empty()) {
                pairs.append_pair("lang", l);
            }
            if let Some(c) = category.map(str::trim).filter(|s| !s.is_empty()) {
                pairs.append_pair("category", c);
            }
            pairs.append_pair("count", &count.clamp(1, 100).to_string());
        }
        let resp = self
            .client
            .get(url)
            .send()
            .await?
            .error_for_status()
            .context("searching Kiwix OPDS catalog")?;
        let xml = read_response_text_bounded(resp, MAX_CATALOG_XML_BYTES, "Kiwix OPDS search feed").await?;
        parse_opds_feed(&xml)
    }

    /// Resolves a `.zim.meta4` URL into exact byte size, SHA-256 checksum, and priority-ordered
    /// mirror URLs. If `acquisition_url` already points directly to a `.zim` file (not `.meta4`),
    /// returns a single-URL [`Metalink`] using `fallback_size`.
    pub async fn resolve_metalink(
        &self,
        acquisition_url: &str,
        fallback_size: u64,
    ) -> anyhow::Result<Metalink> {
        let parsed = validate_remote_url(acquisition_url, true, false)?;
        if !parsed.path().ends_with(".meta4") {
            let filename = filename_from_url(parsed.as_str()).unwrap_or_else(|| "library.zim".into());
            return Ok(Metalink {
                filename,
                size_bytes: fallback_size,
                sha256: None,
                urls: vec![parsed.into()],
            });
        }
        let resp = self
            .client
            .get(parsed.clone())
            .send()
            .await?
            .error_for_status()
            .with_context(|| format!("fetching metalink {acquisition_url}"))?;
        let xml = read_response_text_bounded(resp, MAX_CATALOG_XML_BYTES, "Kiwix metalink").await?;
        let mut meta = parse_metalink4(&xml)?;
        if meta.urls.is_empty() {
            // Fall back to stripping `.meta4` from the URL path if a mirror server omitted `<url>` tags.
            let mut fallback = parsed;
            let stripped = fallback.path().trim_end_matches(".meta4").to_string();
            fallback.set_path(&stripped);
            validate_remote_url_parsed(&fallback, true, false)?;
            meta.urls.push(fallback.into());
        }
        if meta.size_bytes == 0 {
            meta.size_bytes = fallback_size;
        }
        Ok(meta)
    }
}

/// Parses a Kiwix OPDS v2 Atom XML feed into [`RemoteLibrary`] entries.
pub fn parse_opds_feed(xml: &str) -> anyhow::Result<Vec<RemoteLibrary>> {
    let doc = roxmltree::Document::parse(xml).context("parsing Kiwix OPDS Atom XML")?;
    let mut out = Vec::new();
    for entry in doc
        .root_element()
        .children()
        .filter(|n| n.is_element() && n.tag_name().name() == "entry")
    {
        let child_text = |tag: &str| -> String {
            entry
                .children()
                .find(|n| n.is_element() && n.tag_name().name() == tag)
                .and_then(|n| n.text())
                .map(str::trim)
                .unwrap_or("")
                .to_string()
        };

        let name = child_text("name");
        if name.is_empty() {
            continue;
        }
        let id = child_text("id");
        let title = child_text("title");
        let summary = child_text("summary");
        let language = child_text("language");
        let flavour = child_text("flavour");
        let category = child_text("category");
        let updated = child_text("updated");
        let issued = {
            let s = child_text("issued");
            if s.is_empty() { None } else { Some(s) }
        };
        let article_count = child_text("articleCount").parse::<u64>().ok();
        let media_count = child_text("mediaCount").parse::<u64>().ok();
        let tags = child_text("tags");
        let has_fulltext_index = !tags.split(';').any(|t| t.trim() == "_ftindex:no");

        let mut acquisition_url = None;
        let mut size_bytes = 0u64;
        let mut content_href = None;

        for link in entry
            .children()
            .filter(|n| n.is_element() && n.tag_name().name() == "link")
        {
            let link_type = link.attribute("type").unwrap_or("");
            let rel = link.attribute("rel").unwrap_or("");
            let href = link.attribute("href").unwrap_or("");
            if href.is_empty() {
                continue;
            }
            if link_type == "application/x-zim"
                || rel == "http://opds-spec.org/acquisition/open-access"
            {
                acquisition_url = Some(href.to_string());
                if let Some(len) = link.attribute("length").and_then(|s| s.parse::<u64>().ok()) {
                    size_bytes = len;
                }
            } else if link_type == "text/html" && content_href.is_none() {
                content_href = Some(href.to_string());
            }
        }

        out.push(RemoteLibrary {
            id,
            name,
            flavour,
            title,
            summary,
            language,
            category,
            updated,
            issued,
            article_count,
            media_count,
            size_bytes,
            acquisition_url,
            content_href,
            has_fulltext_index,
        });
    }
    Ok(out)
}

/// Parses an RFC 5854 Metalink4 (`.meta4`) XML document.
pub fn parse_metalink4(xml: &str) -> anyhow::Result<Metalink> {
    let doc = roxmltree::Document::parse(xml).context("parsing Metalink4 XML")?;
    let file = doc
        .root_element()
        .children()
        .find(|n| n.is_element() && n.tag_name().name() == "file")
        .context("metalink missing <file> element")?;

    let filename = file
        .attribute("name")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("library.zim")
        .to_string();

    let size_bytes = file
        .children()
        .find(|n| n.is_element() && n.tag_name().name() == "size")
        .and_then(|n| n.text())
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(0);

    let sha256 = file
        .children()
        .find(|n| {
            n.is_element()
                && n.tag_name().name() == "hash"
                && n.attribute("type")
                    .is_some_and(|t| t.eq_ignore_ascii_case("sha-256") || t.eq_ignore_ascii_case("sha256"))
        })
        .and_then(|n| n.text())
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()));

    let mut weighted: Vec<(u32, usize, String)> = Vec::new();
    let require_https = sha256.is_none();
    for (idx, node) in file
        .children()
        .filter(|n| n.is_element() && n.tag_name().name() == "url")
        .enumerate()
    {
        let Some(raw_url) = node.text().map(str::trim).filter(|s| !s.is_empty()) else {
            continue;
        };
        let Ok(parsed) = validate_remote_url(raw_url, require_https, false) else {
            continue;
        };
        let priority = node
            .attribute("priority")
            .and_then(|p| p.parse::<u32>().ok())
            .unwrap_or(u32::MAX);
        weighted.push((priority, idx, parsed.into()));
    }
    weighted.sort_by_key(|(prio, idx, _)| (*prio, *idx));
    let urls = weighted.into_iter().map(|(_, _, u)| u).collect();

    Ok(Metalink {
        filename,
        size_bytes,
        sha256,
        urls,
    })
}

/// Parses `kiwix-serve`'s `/search?...&format=xml` OpenSearch RSS 2.0 response.
pub fn parse_search_rss(xml: &str, base_url: &str) -> anyhow::Result<SearchResponse> {
    let doc = roxmltree::Document::parse(xml).context("parsing kiwix-serve search RSS XML")?;
    let channel = doc
        .root_element()
        .children()
        .find(|n| n.is_element() && n.tag_name().name() == "channel")
        .context("search RSS missing <channel>")?;

    let total_results = channel
        .children()
        .find(|n| n.is_element() && n.tag_name().name() == "totalResults")
        .and_then(|n| n.text())
        .and_then(|s| s.trim().replace(',', "").parse::<u64>().ok())
        .unwrap_or(0);

    let base = base_url.trim_end_matches('/');
    let mut hits = Vec::new();
    for item in channel
        .children()
        .filter(|n| n.is_element() && n.tag_name().name() == "item")
    {
        let title = item
            .children()
            .find(|n| n.is_element() && n.tag_name().name() == "title")
            .and_then(|n| n.text())
            .map(str::trim)
            .unwrap_or("")
            .to_string();

        let link = item
            .children()
            .find(|n| n.is_element() && n.tag_name().name() == "link")
            .and_then(|n| n.text())
            .map(str::trim)
            .unwrap_or("");

        let Some((book, path)) = split_content_link(link) else {
            continue;
        };

        let raw_snippet = item
            .children()
            .find(|n| n.is_element() && n.tag_name().name() == "description")
            .map(collect_xml_text)
            .unwrap_or_default();
        let snippet = clean_snippet(&raw_snippet);

        let book_title = item
            .children()
            .find(|n| n.is_element() && n.tag_name().name() == "book")
            .and_then(|b| {
                b.children()
                    .find(|n| n.is_element() && n.tag_name().name() == "title")
                    .and_then(|n| n.text())
            })
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&book)
            .to_string();

        let word_count = item
            .children()
            .find(|n| n.is_element() && n.tag_name().name() == "wordCount")
            .and_then(|n| n.text())
            .and_then(|s| s.trim().replace(',', "").parse::<u64>().ok());

        let local_url = if link.starts_with('/') {
            format!("{base}{link}")
        } else {
            format!("{base}/{link}")
        };

        hits.push(SearchHit {
            book,
            book_title,
            title,
            path,
            snippet,
            word_count,
            local_url,
        });
    }

    Ok(SearchResponse { total_results, hits })
}

/// Decodes RFC 3986 `%XX` percent-escapes into a UTF-8 string.
pub(crate) fn percent_decode_utf8(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return None;
            }
            let hi = hex_nibble(bytes[i + 1])?;
            let lo = hex_nibble(bytes[i + 2])?;
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Splits a `kiwix-serve` content link like `"/content/wikipedia_en_top/A/Caf%C3%A9"` into
/// percent-decoded `("wikipedia_en_top", "A/Café")` so downstream URL construction does not
/// double-encode `%` signs, while rejecting traversal segments after decoding.
pub fn split_content_link(link: &str) -> Option<(String, String)> {
    let trimmed = link.trim();
    let without_frag = trimmed.split('#').next().unwrap_or(trimmed);
    let without_query = without_frag.split('?').next().unwrap_or(without_frag);
    let rest = without_query
        .strip_prefix("/content/")
        .or_else(|| without_query.strip_prefix("content/"))?;
    let (raw_book, raw_path) = rest.split_once('/')?;
    let book = percent_decode_utf8(raw_book)?;
    if book.is_empty()
        || book == "."
        || book == ".."
        || book.contains('/')
        || book.contains('\\')
    {
        return None;
    }
    let mut decoded_segments = Vec::new();
    for seg in raw_path.split('/') {
        let dec = percent_decode_utf8(seg)?;
        if dec.is_empty()
            || dec == "."
            || dec == ".."
            || dec.contains('/')
            || dec.contains('\\')
        {
            return None;
        }
        decoded_segments.push(dec);
    }
    if decoded_segments.is_empty() {
        return None;
    }
    Some((book, decoded_segments.join("/")))
}

fn collect_xml_text(node: roxmltree::Node<'_, '_>) -> String {
    let mut buf = String::new();
    for desc in node.descendants() {
        if desc.is_text()
            && let Some(t) = desc.text()
        {
            buf.push_str(t);
        }
    }
    buf
}

fn clean_snippet(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut prev_space = false;
    for ch in raw.chars() {
        if ch.is_whitespace() {
            if !prev_space && !out.is_empty() {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(ch);
            prev_space = false;
        }
    }
    out.trim().to_string()
}

fn filename_from_url(raw: &str) -> Option<String> {
    let url = Url::parse(raw).ok()?;
    let seg = url.path_segments()?.next_back()?;
    let cleaned = seg.trim_end_matches(".meta4");
    if cleaned.is_empty() {
        None
    } else {
        Some(cleaned.to_string())
    }
}

/// Validates a ZIM filename segment so a malicious remote feed or metalink cannot escape its
/// target directory.
pub fn validate_zim_filename(name: &str) -> anyhow::Result<String> {
    let trimmed = name.trim();
    if trimmed.is_empty()
        || trimmed == "."
        || trimmed == ".."
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains("..")
        || trimmed.chars().any(char::is_control)
        || !trimmed.to_ascii_lowercase().ends_with(".zim")
    {
        bail!("invalid ZIM filename: {name:?}");
    }
    Ok(trimmed.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_OPDS: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<feed xmlns="http://www.w3.org/2005/Atom"
      xmlns:dc="http://purl.org/dc/terms/">
  <entry>
    <id>urn:uuid:c22094d0-6ad1-6360-36b7-dab953595143</id>
    <title>Wikipedia</title>
    <updated>2026-06-17T00:00:00Z</updated>
    <summary>The free encyclopedia</summary>
    <language>eng</language>
    <name>wikipedia_en_all</name>
    <flavour>nopic</flavour>
    <category>wikipedia</category>
    <tags>wikipedia;_category:wikipedia;_pictures:no;_videos:no;_details:yes;_ftindex:yes</tags>
    <articleCount>19191219</articleCount>
    <mediaCount>515775</mediaCount>
    <link type="text/html" href="/content/wikipedia_en_all_nopic_2026-06" />
    <dc:issued>2026-06-17T00:00:00Z</dc:issued>
    <link rel="http://opds-spec.org/acquisition/open-access" type="application/x-zim" href="https://lb.download.kiwix.org/zim/wikipedia/wikipedia_en_all_nopic_2026-06.zim.meta4" length="52690700000" />
  </entry>
  <entry>
    <id>urn:uuid:ed623b50-8e6f-761c-0df2-4a786d6a740c</id>
    <title>Async Docs</title>
    <updated>2026-05-20T00:00:00Z</updated>
    <summary>Async documentation, by DevDocs</summary>
    <language>eng</language>
    <name>devdocs_en_async</name>
    <flavour></flavour>
    <category></category>
    <tags>devdocs;async;_ftindex:no</tags>
    <articleCount>1</articleCount>
    <mediaCount>0</mediaCount>
    <link type="text/html" href="/content/devdocs_async" />
  </entry>
</feed>"#;

    const SAMPLE_META4: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<metalink xmlns="urn:ietf:params:xml:ns:metalink">
  <file name="wikipedia_en_100_full_2026-11.zim">
    <size>364603062</size>
    <hash type="md5">0519711853017566c3e2b88778eb093d</hash>
    <hash type="sha-256">33b2b1da5a5d6c1b082a2ef91d303361f9951c3b31183f99a4d55afe33edee07</hash>
    <url location="us" priority="8">https://dumps.wikimedia.org/kiwix/zim/wikipedia/wikipedia_en_100_full_2026-11.zim</url>
    <url location="se" priority="1">https://mirror.accum.se/mirror/kiwix.org/zim/wikipedia/wikipedia_en_100_full_2026-11.zim</url>
    <url location="dk" priority="2">https://mirrors.dotsrc.org/kiwix/zim/wikipedia/wikipedia_en_100_full_2026-11.zim</url>
  </file>
</metalink>"#;

    const SAMPLE_SEARCH_RSS: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0" xmlns:opensearch="http://a9.com/-/spec/opensearch/1.1/">
  <channel>
    <title>Search: parallel</title>
    <opensearch:totalResults>42</opensearch:totalResults>
    <item>
      <title>Async Documentation</title>
      <link>/content/devdocs_async/index</link>
      <description>...<b>parallel</b>, and   the results are concatenated...</description>
      <book><title>Async Docs</title></book>
      <wordCount>14,626</wordCount>
    </item>
  </channel>
</rss>"#;

    #[test]
    fn parses_opds_feed_entries() {
        let entries = parse_opds_feed(SAMPLE_OPDS).unwrap();
        assert_eq!(entries.len(), 2);

        let wiki = &entries[0];
        assert_eq!(wiki.name, "wikipedia_en_all");
        assert_eq!(wiki.flavour, "nopic");
        assert_eq!(wiki.key(), "wikipedia_en_all_nopic");
        assert_eq!(wiki.release_tag(), "2026-06-17");
        assert_eq!(wiki.size_bytes, 52_690_700_000);
        assert_eq!(wiki.article_count, Some(19_191_219));
        assert!(wiki.has_fulltext_index);
        assert_eq!(wiki.local_book_id(), Some("wikipedia_en_all_nopic_2026-06"));

        let async_docs = &entries[1];
        assert_eq!(async_docs.key(), "devdocs_en_async");
        assert!(!async_docs.has_fulltext_index);
        assert_eq!(async_docs.local_book_id(), Some("devdocs_async"));
    }

    #[test]
    fn parses_metalink4_and_sorts_mirrors_by_priority() {
        let meta = parse_metalink4(SAMPLE_META4).unwrap();
        assert_eq!(meta.filename, "wikipedia_en_100_full_2026-11.zim");
        assert_eq!(meta.size_bytes, 364_603_062);
        assert_eq!(
            meta.sha256.as_deref(),
            Some("33b2b1da5a5d6c1b082a2ef91d303361f9951c3b31183f99a4d55afe33edee07")
        );
        assert_eq!(meta.urls.len(), 3);
        assert!(meta.urls[0].contains("mirror.accum.se"));
        assert!(meta.urls[1].contains("mirrors.dotsrc.org"));
        assert!(meta.urls[2].contains("dumps.wikimedia.org"));
    }

    #[test]
    fn parses_kiwix_search_rss() {
        let res = parse_search_rss(SAMPLE_SEARCH_RSS, "http://127.0.0.1:18765").unwrap();
        assert_eq!(res.total_results, 42);
        assert_eq!(res.hits.len(), 1);
        let hit = &res.hits[0];
        assert_eq!(hit.book, "devdocs_async");
        assert_eq!(hit.book_title, "Async Docs");
        assert_eq!(hit.title, "Async Documentation");
        assert_eq!(hit.path, "index");
        assert_eq!(hit.snippet, "...parallel, and the results are concatenated...");
        assert_eq!(hit.word_count, Some(14_626));
        assert_eq!(hit.local_url, "http://127.0.0.1:18765/content/devdocs_async/index");
    }

    #[test]
    fn validates_zim_filenames() {
        assert_eq!(validate_zim_filename("wiki_2026-09.zim").unwrap(), "wiki_2026-09.zim");
        assert!(validate_zim_filename("../evil.zim").is_err());
        assert!(validate_zim_filename("dir/evil.zim").is_err());
        assert!(validate_zim_filename("not-a-zim.txt").is_err());
        assert!(validate_zim_filename("").is_err());
    }

    #[test]
    fn release_tag_from_iso_handles_non_ascii_without_panicking() {
        assert_eq!(release_tag_from_iso("2026-06-17T00:00:00Z"), "2026-06-17");
        assert_eq!(release_tag_from_iso("2026-06"), "2026-06");
        // Multi-byte UTF-8 characters positioned across byte offsets 4, 7, 10 must never panic.
        assert_eq!(release_tag_from_iso("éé-é-ééééé"), "unknown");
        assert_eq!(release_tag_from_iso("2026-06-éé"), "2026-06");
        assert_eq!(release_tag_from_iso("2026-éé-17"), "unknown");
        assert_eq!(release_tag_from_iso(""), "unknown");
    }

    #[test]
    fn validates_remote_urls_and_filters_ssrf_mirrors_in_metalink4() {
        assert!(validate_remote_url("https://library.kiwix.org/catalog/v2/entries", true, false).is_ok());
        assert!(validate_remote_url("http://library.kiwix.org/catalog/v2/entries", true, false).is_err());
        assert!(validate_remote_url("https://127.0.0.1/evil.zim", true, false).is_err());
        assert!(validate_remote_url("https://[::1]/evil.zim", true, false).is_err());
        assert!(validate_remote_url("https://[::ffff:127.0.0.1]/evil.zim", true, false).is_err());
        assert!(validate_remote_url("https://169.254.169.254/latest/meta-data", true, false).is_err());
        assert!(validate_remote_url("https://10.0.0.1/internal.zim", true, false).is_err());
        assert!(validate_remote_url("https://192.168.1.5/internal.zim", true, false).is_err());
        assert!(validate_remote_url("https://0.0.0.0/evil.zim", true, false).is_err());
        assert!(validate_remote_url("https://localhost/evil.zim", true, false).is_err());
        assert!(validate_remote_url("https://printer.local/evil.zim", true, false).is_err());
        assert!(validate_remote_url("file:///etc/passwd", false, false).is_err());

        let hostile_meta4 = r#"<?xml version="1.0" encoding="UTF-8"?>
<metalink xmlns="urn:ietf:params:xml:ns:metalink">
  <file name="test.zim">
    <size>100</size>
    <hash type="sha-256">33b2b1da5a5d6c1b082a2ef91d303361f9951c3b31183f99a4d55afe33edee07</hash>
    <url priority="1">http://127.0.0.1:8787/secret</url>
    <url priority="2">https://[::ffff:127.0.0.1]/secret</url>
    <url priority="3">https://169.254.169.254/meta</url>
    <url priority="4">https://localhost/meta</url>
    <url priority="5">https://my-mac.local/meta</url>
    <url priority="6">https://mirror.example.org/test.zim</url>
    <url priority="7">http://mirror2.example.org/test.zim</url>
  </file>
</metalink>"#;
        let meta = parse_metalink4(hostile_meta4).unwrap();
        assert_eq!(
            meta.urls,
            vec![
                "https://mirror.example.org/test.zim".to_string(),
                "http://mirror2.example.org/test.zim".to_string(),
            ]
        );

        // Without SHA-256, plain http:// mirrors are rejected too.
        let no_sha_meta4 = r#"<?xml version="1.0" encoding="UTF-8"?>
<metalink xmlns="urn:ietf:params:xml:ns:metalink">
  <file name="test.zim">
    <size>100</size>
    <url priority="1">http://mirror.example.org/test.zim</url>
    <url priority="2">https://mirror.example.org/test.zim</url>
  </file>
</metalink>"#;
        let meta2 = parse_metalink4(no_sha_meta4).unwrap();
        assert_eq!(meta2.urls, vec!["https://mirror.example.org/test.zim".to_string()]);
    }

    #[tokio::test]
    async fn resolve_metalink_rejects_http_and_ssrf_urls() {
        let client = KiwixCatalogClient::new();
        assert!(client.resolve_metalink("http://library.kiwix.org/a.zim.meta4", 10).await.is_err());
        assert!(client.resolve_metalink("https://127.0.0.1/a.zim.meta4", 10).await.is_err());
        assert!(client.resolve_metalink("https://localhost/a.zim", 10).await.is_err());
        // Query string ending in `.meta4` must not be treated as a `.meta4` path.
        let non_meta4 = client
            .resolve_metalink("https://mirror.example.org/wiki.zim?x=.meta4", 42)
            .await
            .unwrap();
        assert_eq!(non_meta4.filename, "wiki.zim");
        assert_eq!(non_meta4.size_bytes, 42);
        assert!(non_meta4.sha256.is_none());
    }
}
