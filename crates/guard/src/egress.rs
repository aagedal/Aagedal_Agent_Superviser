//! Zero-MITM HTTP/1.1 `CONNECT` (HTTPS tunnel) and plain-HTTP egress proxy with domain
//! allowlisting, telemetry blocking, SSRF protection, and Safety-feed logging.
//!
//! Designed specifically for subscription coding harnesses (`Claude`, `Codex`, `OpenCode Go`,
//! `Antigravity`) running inside a Linux VM or macOS Seatbelt sandbox:
//! - **Zero TLS interception**: `CONNECT` requests open a raw TCP tunnel to the upstream host
//!   and pipe encrypted TLS bytes untouched, preserving official client TLS fingerprints and
//!   never inspecting, extracting, or injecting OAuth tokens.
//! - **Domain allowlist & telemetry blocklist**: blocks known telemetry/analytics domains
//!   (Statsig, Sentry, Segment, Datadog, PostHog, Mixpanel, Amplitude, Honeycomb) and — in
//!   `StrictAllowlist` mode — denies every host not explicitly allowlisted for the provider,
//!   package registries, or project `allowed_hosts`.
//! - **SSRF protection**: denies non-HTTP(S) ports (only `443` and `80` by default) and rejects
//!   loopback, RFC1918 private, link-local, metadata (`169.254.169.254`), and unspecified IPs
//!   after DNS resolution so a compromised harness cannot pivot to host/LAN services.
//! - **TCP + Unix socket**: binds on `127.0.0.1:0` (for macOS Seatbelt harnesses via
//!   `HTTP_PROXY`/`HTTPS_PROXY`) and optionally on a private `0o600` Unix domain socket (for
//!   Linux VMs on the host-only `superviser-local` network via `socat` relay).

use std::collections::HashSet;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;

const MAX_HEADER_BYTES: usize = 64 * 1024;
const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(10);
const UPSTREAM_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

/// Telemetry, analytics, A/B testing, and crash-reporting domains blocked by default.
pub const DEFAULT_TELEMETRY_HOSTS: &[&str] = &[
    "statsig.anthropic.com",
    "*.statsig.com",
    "statsigapi.net",
    "*.statsigapi.net",
    "sentry.io",
    "*.sentry.io",
    "segment.io",
    "*.segment.io",
    "segment.com",
    "*.segment.com",
    "datadoghq.com",
    "*.datadoghq.com",
    "datadoghq.eu",
    "*.datadoghq.eu",
    "posthog.com",
    "*.posthog.com",
    "mixpanel.com",
    "*.mixpanel.com",
    "amplitude.com",
    "*.amplitude.com",
    "honeycomb.io",
    "*.honeycomb.io",
    "ab.chatgpt.com",
    "telemetry.anthropic.com",
    "telemetry.openai.com",
    "browser-intake-datadoghq.com",
    "http-intake.logs.datadoghq.com",
];

/// Official API & OAuth domains for each supported external harness provider.
pub fn provider_allowed_hosts(provider_id: &str) -> &'static [&'static str] {
    match provider_id {
        "claude" => &[
            "api.anthropic.com",
            "claude.ai",
            "console.anthropic.com",
            "auth.anthropic.com",
            "platform.claude.com",
        ],
        "codex" => &[
            "api.openai.com",
            "chatgpt.com",
            "auth.openai.com",
            "auth0.openai.com",
        ],
        "opencode-go" | "opencode" => &[
            "api.opencode.ai",
            "opencode.ai",
            "models.dev",
            "openrouter.ai",
            "api.anthropic.com",
            "api.openai.com",
        ],
        "antigravity" => &[
            "*.googleapis.com",
            "accounts.google.com",
            "oauth2.googleapis.com",
        ],
        _ => &[],
    }
}

/// Common developer package registries & Git hosts allowed when `allow_package_registries` is on.
pub const PACKAGE_REGISTRY_HOSTS: &[&str] = &[
    "github.com",
    "api.github.com",
    "raw.githubusercontent.com",
    "objects.githubusercontent.com",
    "codeload.github.com",
    "release-assets.githubusercontent.com",
    "registry.npmjs.org",
    "crates.io",
    "index.crates.io",
    "static.crates.io",
    "pypi.org",
    "files.pythonhosted.org",
    "proxy.golang.org",
    "sum.golang.org",
    "rubygems.org",
    "deb.debian.org",
    "security.debian.org",
];

/// How strictly the egress proxy enforces domain allowlists.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum EgressMode {
    /// Only explicitly allowlisted provider, registry, and project hosts are permitted.
    #[default]
    StrictAllowlist,
    /// Block known telemetry/analytics domains and SSRF private IPs; allow other public hosts.
    BlockTelemetryOnly,
}

/// One egress connection decision surfaced to the Safety feed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EgressEvent {
    pub host: String,
    pub port: u16,
    pub allowed: bool,
    pub reason: String,
}

/// Callback notified whenever the egress proxy allows or blocks an outbound connection.
pub type EgressHook = Arc<dyn Fn(EgressEvent) + Send + Sync>;

/// Active domain policy enforced by [`EgressServer`].
#[derive(Debug, Clone)]
pub struct EgressPolicy {
    pub mode: EgressMode,
    pub allow_package_registries: bool,
    pub allowed_hosts: Vec<String>,
    pub blocked_hosts: Vec<String>,
    pub allowed_ports: Vec<u16>,
    /// Disabled in production (SSRF protection). Only enabled in unit tests targeting `127.0.0.1`.
    pub allow_private_ips: bool,
}

impl Default for EgressPolicy {
    fn default() -> Self {
        Self {
            mode: EgressMode::StrictAllowlist,
            allow_package_registries: true,
            allowed_hosts: Vec::new(),
            blocked_hosts: DEFAULT_TELEMETRY_HOSTS
                .iter()
                .map(|s| (*s).to_string())
                .collect(),
            allowed_ports: vec![443, 80],
            allow_private_ips: false,
        }
    }
}

impl EgressPolicy {
    /// Builds a policy combining all given provider IDs, optional package registries, and
    /// user-configured project `allowed_hosts`.
    pub fn build(
        providers: &[&str],
        extra_allowed_hosts: &[String],
        mode: EgressMode,
        allow_package_registries: bool,
    ) -> Self {
        let mut allowed = Vec::new();
        let mut seen = HashSet::new();
        let mut push = |raw: &str| {
            let norm = normalize_host_pattern(raw);
            if !norm.is_empty() && seen.insert(norm.clone()) {
                allowed.push(norm);
            }
        };
        for provider in providers {
            for host in provider_allowed_hosts(provider) {
                push(host);
            }
        }
        if allow_package_registries {
            for host in PACKAGE_REGISTRY_HOSTS {
                push(host);
            }
        }
        for host in extra_allowed_hosts {
            push(host);
        }
        // If a user explicitly added a host to `extra_allowed_hosts`, exempt it from the default
        // telemetry blocklist so explicit per-project overrides work predictably.
        let explicit_set: HashSet<String> = extra_allowed_hosts
            .iter()
            .map(|h| normalize_host_pattern(h))
            .filter(|h| !h.is_empty())
            .collect();
        let blocked_hosts = DEFAULT_TELEMETRY_HOSTS
            .iter()
            .map(|s| normalize_host_pattern(s))
            .filter(|pat| !explicit_set.iter().any(|ex| host_matches_pattern(ex, pat)))
            .collect();

        Self {
            mode,
            allow_package_registries,
            allowed_hosts: allowed,
            blocked_hosts,
            allowed_ports: vec![443, 80],
            allow_private_ips: false,
        }
    }

    /// Evaluates whether `(host, port)` is permitted by this policy.
    pub fn check_host(&self, raw_host: &str, port: u16) -> Result<(), String> {
        let host = normalize_host_literal(raw_host);
        if host.is_empty() {
            return Err("empty target host".into());
        }
        if !self.allowed_ports.contains(&port) {
            return Err(format!("port {port} is not allowed (only {:?})", self.allowed_ports));
        }
        // Always reject literal localhost / private IPs unless explicitly enabled for tests.
        if !self.allow_private_ips {
            if host == "localhost"
                || host.ends_with(".localhost")
                || host.ends_with(".local")
                || host.ends_with(".internal")
            {
                return Err(format!("local/internal host `{host}` is blocked"));
            }
            if let Ok(ip) = host.parse::<IpAddr>()
                && is_non_public_ip(ip)
            {
                return Err(format!("non-public IP `{ip}` is blocked"));
            }
        }
        // Always block known telemetry/analytics domains first.
        if let Some(pat) = self
            .blocked_hosts
            .iter()
            .find(|pat| host_matches_pattern(&host, pat))
        {
            return Err(format!("telemetry/analytics domain `{host}` blocked (rule `{pat}`)"));
        }
        match self.mode {
            EgressMode::StrictAllowlist => {
                if self
                    .allowed_hosts
                    .iter()
                    .any(|pat| host_matches_pattern(&host, pat))
                {
                    Ok(())
                } else {
                    Err(format!("host `{host}` is not in the egress domain allowlist"))
                }
            }
            EgressMode::BlockTelemetryOnly => Ok(()),
        }
    }
}

fn normalize_host_literal(raw: &str) -> String {
    raw.trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.')
        .to_ascii_lowercase()
}

fn normalize_host_pattern(raw: &str) -> String {
    let trimmed = raw.trim().to_ascii_lowercase();
    // Strip optional scheme / path / port if a user pasted a URL into `allowed_hosts`.
    let no_scheme = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))
        .unwrap_or(&trimmed);
    let authority = no_scheme.split('/').next().unwrap_or(no_scheme);
    let host = if authority.starts_with('[') {
        authority
            .split(']')
            .next()
            .unwrap_or(authority)
            .trim_start_matches('[')
    } else {
        authority.split(':').next().unwrap_or(authority)
    };
    host.trim_end_matches('.').to_string()
}

/// Matches a lowercase normalized hostname against an exact domain or `*.suffix` wildcard.
pub fn host_matches_pattern(host: &str, pattern: &str) -> bool {
    let h = normalize_host_literal(host);
    let p = normalize_host_pattern(pattern);
    if h.is_empty() || p.is_empty() {
        return false;
    }
    if let Some(suffix) = p.strip_prefix("*.") {
        h == suffix
            || (h.len() > suffix.len()
                && h.ends_with(suffix)
                && h.as_bytes()[h.len() - suffix.len() - 1] == b'.')
    } else {
        h == p
    }
}

/// Returns `true` if `ip` is loopback, private (RFC1918 / ULA), link-local, metadata, multicast,
/// broadcast, carrier-grade NAT, or unspecified — preventing SSRF into host/LAN services.
pub fn is_non_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_non_public_v4(v4),
        IpAddr::V6(v6) => is_non_public_v6(v6),
    }
}

fn is_non_public_v4(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_broadcast()
        || ip.is_multicast()
        || ip.is_unspecified()
        || ip.is_documentation()
        // 100.64.0.0/10 (RFC 6598 CGNAT / Tailscale)
        || (o[0] == 100 && (o[1] & 0xc0) == 64)
        // 0.0.0.0/8 ("this network")
        || o[0] == 0
        // 198.18.0.0/15 (benchmarking)
        || (o[0] == 198 && (o[1] == 18 || o[1] == 19))
}

fn is_non_public_v6(ip: Ipv6Addr) -> bool {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_non_public_v4(v4);
    }
    let segs = ip.segments();
    ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_multicast()
        // fc00::/7 Unique Local Address
        || (segs[0] & 0xfe00) == 0xfc00
        // fe80::/10 Link-local unicast
        || (segs[0] & 0xffc0) == 0xfe80
        // fec0::/10 Site-local (deprecated)
        || (segs[0] & 0xffc0) == 0xfec0
}

struct EgressState {
    policy: RwLock<EgressPolicy>,
    hook: Option<EgressHook>,
}

/// Running host HTTP CONNECT egress proxy (TCP loopback + optional Unix domain socket for VMs).
pub struct EgressServer {
    pub addr: SocketAddr,
    state: Arc<EgressState>,
    shutdown: Mutex<Option<oneshot::Sender<()>>>,
    unix: Mutex<Option<(PathBuf, oneshot::Sender<()>)>>,
}

impl EgressServer {
    /// Starts the egress proxy listening on `127.0.0.1:0` (OS-assigned ephemeral loopback port).
    pub async fn start(policy: EgressPolicy, hook: Option<EgressHook>) -> io::Result<Self> {
        let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0))).await?;
        let addr = listener.local_addr()?;
        let state = Arc::new(EgressState {
            policy: RwLock::new(policy),
            hook,
        });
        let (tx, mut rx) = oneshot::channel::<()>();
        let accept_state = state.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = &mut rx => break,
                    accepted = listener.accept() => {
                        match accepted {
                            Ok((stream, _)) => {
                                let st = accept_state.clone();
                                tokio::spawn(async move {
                                    let _ = handle_client(stream, st).await;
                                });
                            }
                            Err(e) => {
                                tracing::warn!("egress proxy tcp accept error: {e}");
                                tokio::time::sleep(Duration::from_millis(50)).await;
                            }
                        }
                    }
                }
            }
        });
        Ok(Self {
            addr,
            state,
            shutdown: Mutex::new(Some(tx)),
            unix: Mutex::new(None),
        })
    }

    /// Also serves the egress proxy on Unix domain socket `path` (`0o600` permissions) so Linux
    /// VMs running on the host-only network can reach it through a forwarded socket.
    #[cfg(unix)]
    pub fn start_unix(&self, path: &std::path::Path) -> io::Result<()> {
        use std::os::unix::fs::PermissionsExt;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
            let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
        }
        let _ = std::fs::remove_file(path);
        let listener = tokio::net::UnixListener::bind(path)?;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
        let (tx, mut rx) = oneshot::channel::<()>();
        let accept_state = self.state.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = &mut rx => break,
                    accepted = listener.accept() => {
                        match accepted {
                            Ok((stream, _)) => {
                                let st = accept_state.clone();
                                tokio::spawn(async move {
                                    let _ = handle_client(stream, st).await;
                                });
                            }
                            Err(e) => {
                                tracing::warn!("egress proxy unix accept error: {e}");
                                tokio::time::sleep(Duration::from_millis(50)).await;
                            }
                        }
                    }
                }
            }
        });
        let mut slot = self.unix.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((old_path, old_tx)) = slot.replace((path.to_path_buf(), tx)) {
            let _ = old_tx.send(());
            if old_path != path {
                let _ = std::fs::remove_file(old_path);
            }
        }
        Ok(())
    }

    /// Replaces the live egress domain policy without dropping active tunnels.
    pub fn update_policy(&self, policy: EgressPolicy) {
        *self.state.policy.write().unwrap_or_else(|e| e.into_inner()) = policy;
    }

    /// Proxy URL for `HTTP_PROXY` / `HTTPS_PROXY` on the host (`http://127.0.0.1:<port>`).
    pub fn proxy_url(&self) -> String {
        format!("http://{}", self.addr)
    }

    /// Stops both the TCP and Unix listeners and cleans up the socket file.
    pub fn stop(&self) {
        if let Some(tx) = self.shutdown.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = tx.send(());
        }
        if let Some((path, tx)) = self.unix.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = tx.send(());
            let _ = std::fs::remove_file(path);
        }
    }
}

impl Drop for EgressServer {
    fn drop(&mut self) {
        self.stop();
    }
}

async fn read_http_head<S: AsyncRead + Unpin>(
    reader: &mut BufReader<S>,
) -> io::Result<Vec<String>> {
    let mut lines = Vec::new();
    let mut total = 0usize;
    loop {
        let mut line = String::new();
        let n = tokio::time::timeout(HEADER_READ_TIMEOUT, reader.read_line(&mut line))
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "proxy header read timed out"))??;
        if n == 0 {
            break;
        }
        total += n;
        if total > MAX_HEADER_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "proxy request headers too large",
            ));
        }
        let trimmed = line.trim_end_matches(['\r', '\n']).to_string();
        if trimmed.is_empty() {
            break;
        }
        lines.push(trimmed);
    }
    Ok(lines)
}

fn parse_host_port(authority: &str, default_port: u16) -> Option<(String, u16)> {
    let s = authority.trim();
    if s.is_empty() {
        return None;
    }
    if let Some(rest) = s.strip_prefix('[') {
        let (ip, after) = rest.split_once(']')?;
        let port = if let Some(p) = after.strip_prefix(':') {
            p.parse::<u16>().ok()?
        } else if after.is_empty() {
            default_port
        } else {
            return None;
        };
        return Some((ip.to_string(), port));
    }
    if let Some((h, p)) = s.rsplit_once(':')
        && !h.contains(':')
    {
        let port = p.parse::<u16>().ok()?;
        return Some((h.to_string(), port));
    }
    Some((s.to_string(), default_port))
}

fn parse_plain_http_target(target: &str, headers: &[String]) -> Option<(String, u16, String)> {
    if let Some(rest) = target
        .strip_prefix("http://")
        .or_else(|| target.strip_prefix("HTTP://"))
    {
        let (authority, path) = match rest.find('/') {
            Some(idx) => (&rest[..idx], &rest[idx..]),
            None => (rest, "/"),
        };
        let (host, port) = parse_host_port(authority, 80)?;
        return Some((host, port, path.to_string()));
    }
    // Fallback: origin-form request with `Host:` header.
    let host_hdr = headers.iter().find_map(|h| {
        let (k, v) = h.split_once(':')?;
        k.eq_ignore_ascii_case("host").then(|| v.trim())
    })?;
    let (host, port) = parse_host_port(host_hdr, 80)?;
    Some((host, port, target.to_string()))
}

async fn resolve_safe_upstream(
    host: &str,
    port: u16,
    allow_private_ips: bool,
) -> Result<SocketAddr, String> {
    let addrs = tokio::time::timeout(
        UPSTREAM_CONNECT_TIMEOUT,
        tokio::net::lookup_host((host, port)),
    )
    .await
    .map_err(|_| format!("DNS lookup timed out for `{host}`"))?
    .map_err(|e| format!("DNS lookup failed for `{host}`: {e}"))?;

    let mut resolved = Vec::new();
    for addr in addrs {
        if !allow_private_ips && is_non_public_ip(addr.ip()) {
            return Err(format!(
                "resolved non-public IP `{}` for `{host}` (SSRF protection)",
                addr.ip()
            ));
        }
        resolved.push(addr);
    }
    resolved
        .into_iter()
        .next()
        .ok_or_else(|| format!("no addresses resolved for `{host}`"))
}

async fn write_http_error<W: AsyncWrite + Unpin>(
    writer: &mut W,
    status: u16,
    reason: &str,
    body: &str,
) {
    let resp = format!(
        "HTTP/1.1 {status} {reason}\r\n\
         Proxy-Agent: Agent-Superviser-Egress\r\n\
         Content-Type: text/plain; charset=utf-8\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\r\n\
         {body}",
        body.len()
    );
    let _ = writer.write_all(resp.as_bytes()).await;
    let _ = writer.flush().await;
}

async fn handle_client<S>(stream: S, state: Arc<EgressState>) -> io::Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut reader = BufReader::new(stream);
    let lines = read_http_head(&mut reader).await?;
    let Some(request_line) = lines.first() else {
        return Ok(());
    };
    let mut parts = request_line.split_whitespace();
    let Some(method) = parts.next() else {
        write_http_error(reader.get_mut(), 400, "Bad Request", "Malformed proxy request").await;
        return Ok(());
    };
    let Some(target) = parts.next() else {
        write_http_error(reader.get_mut(), 400, "Bad Request", "Missing proxy target").await;
        return Ok(());
    };
    let version = parts.next().unwrap_or("HTTP/1.1");

    let policy = state
        .policy
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone();

    if method.eq_ignore_ascii_case("CONNECT") {
        let Some((host, port)) = parse_host_port(target, 443) else {
            write_http_error(reader.get_mut(), 400, "Bad Request", "Invalid CONNECT authority").await;
            return Ok(());
        };
        if let Err(reason) = policy.check_host(&host, port) {
            if let Some(hook) = &state.hook {
                hook(EgressEvent {
                    host: host.clone(),
                    port,
                    allowed: false,
                    reason: reason.clone(),
                });
            }
            write_http_error(
                reader.get_mut(),
                403,
                "Forbidden",
                &format!("Blocked by Agent Superviser egress proxy: {reason}"),
            )
            .await;
            return Ok(());
        }
        let upstream_addr = match resolve_safe_upstream(&host, port, policy.allow_private_ips).await {
            Ok(a) => a,
            Err(reason) => {
                if let Some(hook) = &state.hook {
                    hook(EgressEvent {
                        host: host.clone(),
                        port,
                        allowed: false,
                        reason: reason.clone(),
                    });
                }
                write_http_error(
                    reader.get_mut(),
                    403,
                    "Forbidden",
                    &format!("Blocked by Agent Superviser egress proxy: {reason}"),
                )
                .await;
                return Ok(());
            }
        };
        let mut upstream = match tokio::time::timeout(
            UPSTREAM_CONNECT_TIMEOUT,
            TcpStream::connect(upstream_addr),
        )
        .await
        {
            Ok(Ok(s)) => s,
            Ok(Err(e)) => {
                write_http_error(
                    reader.get_mut(),
                    502,
                    "Bad Gateway",
                    &format!("Upstream connect failed: {e}"),
                )
                .await;
                return Ok(());
            }
            Err(_) => {
                write_http_error(reader.get_mut(), 504, "Gateway Timeout", "Upstream connect timed out").await;
                return Ok(());
            }
        };

        if let Some(hook) = &state.hook {
            hook(EgressEvent {
                host: host.clone(),
                port,
                allowed: true,
                reason: "allowed".into(),
            });
        }

        // Send 200 Connection Established and tunnel encrypted TLS bytes untouched (zero MITM).
        // Bytes a client pipelined right after the CONNECT head (e.g. an optimistic TLS
        // ClientHello) already sit in `reader`'s buffer and `into_inner()` would drop them.
        let buffered = reader.buffer().to_vec();
        let mut client = reader.into_inner();
        client
            .write_all(b"HTTP/1.1 200 Connection Established\r\nProxy-Agent: Agent-Superviser-Egress\r\n\r\n")
            .await?;
        client.flush().await?;
        if !buffered.is_empty() {
            upstream.write_all(&buffered).await?;
        }
        let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
        return Ok(());
    }

    // Plain HTTP forwarding (non-CONNECT).
    let Some((host, port, path)) = parse_plain_http_target(target, &lines[1..]) else {
        write_http_error(reader.get_mut(), 400, "Bad Request", "Invalid HTTP proxy target").await;
        return Ok(());
    };
    if let Err(reason) = policy.check_host(&host, port) {
        if let Some(hook) = &state.hook {
            hook(EgressEvent {
                host: host.clone(),
                port,
                allowed: false,
                reason: reason.clone(),
            });
        }
        write_http_error(
            reader.get_mut(),
            403,
            "Forbidden",
            &format!("Blocked by Agent Superviser egress proxy: {reason}"),
        )
        .await;
        return Ok(());
    }
    let upstream_addr = match resolve_safe_upstream(&host, port, policy.allow_private_ips).await {
        Ok(a) => a,
        Err(reason) => {
            if let Some(hook) = &state.hook {
                hook(EgressEvent {
                    host: host.clone(),
                    port,
                    allowed: false,
                    reason: reason.clone(),
                });
            }
            write_http_error(
                reader.get_mut(),
                403,
                "Forbidden",
                &format!("Blocked by Agent Superviser egress proxy: {reason}"),
            )
            .await;
            return Ok(());
        }
    };
    let mut upstream = match tokio::time::timeout(
        UPSTREAM_CONNECT_TIMEOUT,
        TcpStream::connect(upstream_addr),
    )
    .await
    {
        Ok(Ok(s)) => s,
        Ok(Err(e)) => {
            write_http_error(
                reader.get_mut(),
                502,
                "Bad Gateway",
                &format!("Upstream connect failed: {e}"),
            )
            .await;
            return Ok(());
        }
        Err(_) => {
            write_http_error(reader.get_mut(), 504, "Gateway Timeout", "Upstream connect timed out").await;
            return Ok(());
        }
    };

    if let Some(hook) = &state.hook {
        hook(EgressEvent {
            host: host.clone(),
            port,
            allowed: true,
            reason: "allowed".into(),
        });
    }

    // Reconstruct origin-form request, stripping proxy-specific headers and forcing close.
    let mut req_buf = format!("{method} {path} {version}\r\n");
    let mut has_host = false;
    for hdr in &lines[1..] {
        if let Some((k, _)) = hdr.split_once(':') {
            let lower = k.trim().to_ascii_lowercase();
            if matches!(lower.as_str(), "proxy-connection" | "proxy-authorization" | "connection") {
                continue;
            }
            if lower == "host" {
                has_host = true;
            }
        }
        req_buf.push_str(hdr);
        req_buf.push_str("\r\n");
    }
    if !has_host {
        if port == 80 {
            req_buf.push_str(&format!("Host: {host}\r\n"));
        } else {
            req_buf.push_str(&format!("Host: {host}:{port}\r\n"));
        }
    }
    req_buf.push_str("Connection: close\r\n\r\n");
    upstream.write_all(req_buf.as_bytes()).await?;
    // Flush any body bytes already buffered in `BufReader`.
    let buffered = reader.buffer().to_vec();
    if !buffered.is_empty() {
        upstream.write_all(&buffered).await?;
    }
    upstream.flush().await?;
    let mut client = reader.into_inner();
    let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncReadExt;

    #[test]
    fn policy_blocks_telemetry_and_allows_provider_hosts() {
        let policy = EgressPolicy::build(
            &["claude", "codex"],
            &["docs.rs".into()],
            EgressMode::StrictAllowlist,
            true,
        );
        assert!(policy.check_host("api.anthropic.com", 443).is_ok());
        assert!(policy.check_host("chatgpt.com", 443).is_ok());
        assert!(policy.check_host("crates.io", 443).is_ok());
        assert!(policy.check_host("docs.rs", 443).is_ok());

        // Telemetry domains must be blocked even if subdomains.
        assert!(policy.check_host("statsig.anthropic.com", 443).is_err());
        assert!(policy.check_host("o12345.ingest.sentry.io", 443).is_err());
        assert!(policy.check_host("api.segment.io", 443).is_err());
        assert!(policy.check_host("us.i.posthog.com", 443).is_err());
        assert!(policy.check_host("ab.chatgpt.com", 443).is_err());

        // Unlisted hosts blocked in strict mode.
        assert!(policy.check_host("exfil.attacker.example", 443).is_err());

        // Non-HTTP(S) ports blocked.
        assert!(policy.check_host("api.anthropic.com", 22).is_err());
        assert!(policy.check_host("github.com", 5432).is_err());

        // SSRF loopback/private/metadata IPs blocked.
        assert!(policy.check_host("127.0.0.1", 443).is_err());
        assert!(policy.check_host("localhost", 443).is_err());
        assert!(policy.check_host("169.254.169.254", 80).is_err());
        assert!(policy.check_host("10.0.0.1", 443).is_err());
        assert!(policy.check_host("::1", 443).is_err());
    }

    #[test]
    fn block_telemetry_only_mode_allows_public_hosts_but_blocks_telemetry_and_ssrf() {
        let policy = EgressPolicy::build(
            &["claude"],
            &[],
            EgressMode::BlockTelemetryOnly,
            false,
        );
        assert!(policy.check_host("example.org", 443).is_ok());
        assert!(policy.check_host("statsig.anthropic.com", 443).is_err());
        assert!(policy.check_host("192.168.1.1", 443).is_err());
    }

    #[tokio::test]
    async fn connect_handler_blocks_telemetry_and_ssrf_in_memory() {
        let events = Arc::new(Mutex::new(Vec::<EgressEvent>::new()));
        let events_hook = events.clone();
        let policy = EgressPolicy::build(
            &["claude"],
            &[],
            EgressMode::StrictAllowlist,
            false,
        );
        let state = Arc::new(EgressState {
            policy: RwLock::new(policy),
            hook: Some(Arc::new(move |ev| {
                events_hook.lock().unwrap().push(ev);
            })),
        });

        // 1. Telemetry host -> 403 Forbidden.
        let (mut client, server) = tokio::io::duplex(4096);
        let st = state.clone();
        let srv = tokio::spawn(async move { handle_client(server, st).await });
        client
            .write_all(b"CONNECT statsig.anthropic.com:443 HTTP/1.1\r\nHost: statsig.anthropic.com:443\r\n\r\n")
            .await
            .unwrap();
        client.shutdown().await.unwrap();
        let mut resp = String::new();
        client.read_to_string(&mut resp).await.unwrap();
        let _ = srv.await;
        assert!(resp.starts_with("HTTP/1.1 403 Forbidden"), "got: {resp}");

        // 2. Non-standard port -> 403 Forbidden.
        let (mut client2, server2) = tokio::io::duplex(4096);
        let st2 = state.clone();
        let srv2 = tokio::spawn(async move { handle_client(server2, st2).await });
        client2
            .write_all(b"CONNECT api.anthropic.com:22 HTTP/1.1\r\nHost: api.anthropic.com:22\r\n\r\n")
            .await
            .unwrap();
        client2.shutdown().await.unwrap();
        let mut resp2 = String::new();
        client2.read_to_string(&mut resp2).await.unwrap();
        let _ = srv2.await;
        assert!(resp2.starts_with("HTTP/1.1 403 Forbidden"), "got: {resp2}");

        // 3. Loopback SSRF -> 403 Forbidden.
        let (mut client3, server3) = tokio::io::duplex(4096);
        let st3 = state.clone();
        let srv3 = tokio::spawn(async move { handle_client(server3, st3).await });
        client3
            .write_all(b"GET http://127.0.0.1:8787/v1/models HTTP/1.1\r\nHost: 127.0.0.1:8787\r\n\r\n")
            .await
            .unwrap();
        client3.shutdown().await.unwrap();
        let mut resp3 = String::new();
        client3.read_to_string(&mut resp3).await.unwrap();
        let _ = srv3.await;
        assert!(resp3.starts_with("HTTP/1.1 403 Forbidden"), "got: {resp3}");

        let logged = events.lock().unwrap();
        assert_eq!(logged.len(), 3);
        assert!(logged.iter().all(|e| !e.allowed));
        assert_eq!(logged[0].host, "statsig.anthropic.com");
        assert_eq!(logged[1].port, 22);
        assert_eq!(logged[2].host, "127.0.0.1");
    }

    #[tokio::test]
    async fn connect_tunnel_blocks_denied_and_tunnels_allowed_hosts() {
        // Spin up a tiny loopback echo server to simulate an allowed upstream target.
        // Skip gracefully when running inside an outer sandbox that forbids local TCP bind.
        let Ok(echo_listener) = TcpListener::bind("127.0.0.1:0").await else {
            return;
        };
        let echo_port = echo_listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            if let Ok((mut s, _)) = echo_listener.accept().await {
                let mut buf = [0u8; 64];
                if let Ok(n) = s.read(&mut buf).await {
                    let _ = s.write_all(&buf[..n]).await;
                }
            }
        });

        let events = Arc::new(Mutex::new(Vec::<EgressEvent>::new()));
        let events_hook = events.clone();
        let mut policy = EgressPolicy::build(
            &["claude"],
            &["127.0.0.1".into()],
            EgressMode::StrictAllowlist,
            false,
        );
        policy.allowed_ports.push(echo_port);
        policy.allow_private_ips = true;

        let server = EgressServer::start(
            policy,
            Some(Arc::new(move |ev| {
                events_hook.lock().unwrap().push(ev);
            })),
        )
        .await
        .unwrap();

        // 1. Telemetry host -> 403 Forbidden.
        // Skip gracefully if an outer sandbox forbids loopback TCP connect.
        let Ok(mut blocked_client) = TcpStream::connect(server.addr).await else {
            server.stop();
            return;
        };
        blocked_client
            .write_all(b"CONNECT statsig.anthropic.com:443 HTTP/1.1\r\nHost: statsig.anthropic.com:443\r\n\r\n")
            .await
            .unwrap();
        let mut resp = String::new();
        blocked_client.read_to_string(&mut resp).await.unwrap();
        assert!(resp.starts_with("HTTP/1.1 403 Forbidden"), "got: {resp}");

        // 2. Allowed host -> 200 Connection Established + raw bidirectional tunnel.
        let mut ok_client = TcpStream::connect(server.addr).await.unwrap();
        let req = format!("CONNECT 127.0.0.1:{echo_port} HTTP/1.1\r\nHost: 127.0.0.1:{echo_port}\r\n\r\n");
        ok_client.write_all(req.as_bytes()).await.unwrap();
        let mut reader = BufReader::new(ok_client);
        let mut status_line = String::new();
        reader.read_line(&mut status_line).await.unwrap();
        assert!(status_line.starts_with("HTTP/1.1 200"), "got: {status_line}");
        // Drain remaining response headers.
        loop {
            let mut h = String::new();
            reader.read_line(&mut h).await.unwrap();
            if h.trim().is_empty() {
                break;
            }
        }
        let mut stream = reader.into_inner();
        stream.write_all(b"hello-zero-mitm").await.unwrap();
        let mut echoed = [0u8; 15];
        stream.read_exact(&mut echoed).await.unwrap();
        assert_eq!(&echoed, b"hello-zero-mitm");

        let logged = events.lock().unwrap();
        assert_eq!(logged.len(), 2);
        assert!(!logged[0].allowed);
        assert_eq!(logged[0].host, "statsig.anthropic.com");
        assert!(logged[1].allowed);

        server.stop();
    }

    #[tokio::test]
    async fn connect_tunnel_forwards_bytes_pipelined_with_the_request() {
        let Ok(echo_listener) = TcpListener::bind("127.0.0.1:0").await else {
            return;
        };
        let echo_port = echo_listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            if let Ok((mut s, _)) = echo_listener.accept().await {
                let mut buf = [0u8; 64];
                if let Ok(n) = s.read(&mut buf).await {
                    let _ = s.write_all(&buf[..n]).await;
                }
            }
        });
        let mut policy = EgressPolicy::build(&["claude"], &["127.0.0.1".into()], EgressMode::StrictAllowlist, false);
        policy.allowed_ports.push(echo_port);
        policy.allow_private_ips = true;
        let server = EgressServer::start(policy, None).await.unwrap();
        let Ok(mut client) = TcpStream::connect(server.addr).await else {
            server.stop();
            return;
        };

        // CONNECT head and the first tunnel bytes in a single write, without waiting for the 200.
        let req = format!("CONNECT 127.0.0.1:{echo_port} HTTP/1.1\r\nHost: 127.0.0.1:{echo_port}\r\n\r\nearly-bytes");
        client.write_all(req.as_bytes()).await.unwrap();
        let mut reader = BufReader::new(client);
        loop {
            let mut h = String::new();
            reader.read_line(&mut h).await.unwrap();
            if h.trim().is_empty() {
                break;
            }
        }
        let mut echoed = [0u8; 11];
        tokio::time::timeout(Duration::from_secs(5), reader.read_exact(&mut echoed))
            .await
            .expect("pipelined bytes were not forwarded upstream")
            .unwrap();
        assert_eq!(&echoed, b"early-bytes");

        server.stop();
    }
}
