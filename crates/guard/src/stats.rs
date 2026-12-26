//! Live HTTP proxy connection telemetry and statistics for [`crate::proxy::GuardServer`].
//!
//! Tracks in-flight requests, connected clients/harnesses, per-model token & throughput
//! metrics, latency / TTFT, and a bounded ring buffer of recent API calls.

use std::collections::{HashMap, VecDeque};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::http::{HeaderMap, header};
use serde::Serialize;
use serde_json::Value;

/// Maximum number of completed API requests kept in memory for the Connect activity feed.
pub const MAX_RECENT_REQUESTS: usize = 50;

/// Callback invoked whenever proxy connection stats change (request started, finished, or reset).
pub type StatsHook = Arc<dyn Fn() + Send + Sync>;

/// Usage telemetry emitted once when an authenticated proxy request finishes.
#[derive(Debug, Clone)]
pub struct CompletedRequestUsage {
    pub model: Option<String>,
    pub is_model_request: bool,
    pub succeeded: bool,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub cached_tokens: u64,
    pub tok_per_sec: Option<f64>,
}

/// Callback invoked once per completed authenticated proxy request (used for persistent history).
pub type RequestCompletedHook = Arc<dyn Fn(CompletedRequestUsage) + Send + Sync>;

/// High-level API protocol inferred from the request path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ApiProtocol {
    OpenAiChat,
    AnthropicMessages,
    OpenAiResponses,
    Models,
    Other,
}

impl ApiProtocol {
    pub fn from_path(path: &str) -> Self {
        let clean = path.split('?').next().unwrap_or(path).trim_end_matches('/').to_ascii_lowercase();
        if clean.ends_with("/chat/completions") {
            Self::OpenAiChat
        } else if clean.ends_with("/messages") {
            Self::AnthropicMessages
        } else if clean.ends_with("/responses") {
            Self::OpenAiResponses
        } else if clean.ends_with("/models") {
            Self::Models
        } else {
            Self::Other
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::OpenAiChat => "OpenAI Chat",
            Self::AnthropicMessages => "Anthropic",
            Self::OpenAiResponses => "Responses",
            Self::Models => "Models",
            Self::Other => "HTTP",
        }
    }
}

/// Token & decode speed sample extracted passively from JSON responses or SSE chunks.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct UsageSample {
    pub prompt_tokens: Option<u64>,
    pub completion_tokens: Option<u64>,
    pub cached_tokens: Option<u64>,
    pub predicted_per_second: Option<f64>,
}

impl UsageSample {
    /// Extracts usage/timings fields from OpenAI Chat, OpenAI Responses, Anthropic Messages,
    /// or `llama-server` JSON payloads.
    pub fn absorb_json(&mut self, value: &Value) {
        if let Some(usage) = value.get("usage").and_then(Value::as_object) {
            self.absorb_usage_obj(usage);
        }
        // Anthropic SSE `message_start` nests initial input/cache usage under `message.usage`.
        if let Some(usage) = value
            .get("message")
            .and_then(|m| m.get("usage"))
            .and_then(Value::as_object)
        {
            self.absorb_usage_obj(usage);
        }
        // OpenAI Responses SSE `response.completed` nests usage under `response.usage`.
        if let Some(usage) = value
            .get("response")
            .and_then(|r| r.get("usage"))
            .and_then(Value::as_object)
        {
            self.absorb_usage_obj(usage);
        }
        // llama.cpp native `timings` object (present on both streaming final chunks & non-stream).
        if let Some(timings) = value.get("timings").and_then(Value::as_object) {
            if let Some(tps) = timings
                .get("predicted_per_second")
                .and_then(Value::as_f64)
                .filter(|v| v.is_finite() && *v > 0.0)
            {
                self.predicted_per_second = Some(tps);
            }
            if self.completion_tokens.is_none()
                && let Some(pred) = timings.get("predicted_n").and_then(Value::as_u64)
            {
                self.completion_tokens = Some(pred);
            }
            let cache_n = timings.get("cache_n").and_then(Value::as_u64);
            if self.cached_tokens.is_none()
                && let Some(c) = cache_n
                && c > 0
            {
                self.cached_tokens = Some(c);
            }
            if self.prompt_tokens.is_none()
                && let Some(prompt_n) = timings.get("prompt_n").and_then(Value::as_u64)
            {
                self.prompt_tokens = Some(prompt_n.saturating_add(cache_n.unwrap_or(0)));
            }
        }
    }

    fn absorb_usage_obj(&mut self, usage: &serde_json::Map<String, Value>) {
        if let Some(p) = usage
            .get("prompt_tokens")
            .or_else(|| usage.get("input_tokens"))
            .and_then(Value::as_u64)
        {
            self.prompt_tokens = Some(self.prompt_tokens.map_or(p, |cur| cur.max(p)));
        }
        if let Some(c) = usage
            .get("completion_tokens")
            .or_else(|| usage.get("output_tokens"))
            .and_then(Value::as_u64)
        {
            self.completion_tokens = Some(self.completion_tokens.map_or(c, |cur| cur.max(c)));
        }
        let cached = usage
            .get("prompt_tokens_details")
            .and_then(|d| d.get("cached_tokens"))
            .and_then(Value::as_u64)
            .or_else(|| {
                usage
                    .get("input_tokens_details")
                    .and_then(|d| d.get("cached_tokens"))
                    .and_then(Value::as_u64)
            })
            .or_else(|| usage.get("cache_read_input_tokens").and_then(Value::as_u64));
        if let Some(c) = cached {
            self.cached_tokens = Some(self.cached_tokens.map_or(c, |cur| cur.max(c)));
        }
    }

    pub fn merge(&mut self, other: &UsageSample) {
        if let Some(p) = other.prompt_tokens {
            self.prompt_tokens = Some(self.prompt_tokens.map_or(p, |cur| cur.max(p)));
        }
        if let Some(c) = other.completion_tokens {
            self.completion_tokens = Some(self.completion_tokens.map_or(c, |cur| cur.max(c)));
        }
        if let Some(c) = other.cached_tokens {
            self.cached_tokens = Some(self.cached_tokens.map_or(c, |cur| cur.max(c)));
        }
        if let Some(tps) = other.predicted_per_second {
            self.predicted_per_second = Some(tps);
        }
    }
}

/// Returns true if an SSE JSON payload carries the first generated content, reasoning, or tool-call
/// token, used to measure Time-To-First-Token (TTFT).
pub fn has_delta_token(event: &Value) -> bool {
    if let Some(choices) = event.get("choices").and_then(Value::as_array) {
        for choice in choices {
            if let Some(delta) = choice.get("delta").and_then(Value::as_object) {
                for key in ["content", "reasoning_content", "reasoning"] {
                    if delta
                        .get(key)
                        .and_then(Value::as_str)
                        .is_some_and(|s| !s.is_empty())
                    {
                        return true;
                    }
                }
                if delta
                    .get("tool_calls")
                    .and_then(Value::as_array)
                    .is_some_and(|a| !a.is_empty())
                {
                    return true;
                }
            }
        }
    }
    matches!(
        event.get("type").and_then(Value::as_str),
        Some(
            "content_block_delta"
                | "response.output_text.delta"
                | "response.function_call_arguments.delta"
                | "response.reasoning_text.delta"
                | "response.reasoning_summary_text.delta"
        )
    )
}

fn truncate_label(s: &str, max_chars: usize) -> String {
    match s.char_indices().nth(max_chars) {
        Some((idx, _)) => s[..idx].to_string(),
        None => s.to_string(),
    }
}

/// Identifies a human-friendly client/harness label from incoming HTTP headers.
pub fn identify_client(headers: &HeaderMap) -> (String, Option<String>) {
    let ua = headers
        .get(header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let x_title = headers
        .get("x-title")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty());

    if let Some(title) = x_title {
        let lower = title.to_ascii_lowercase();
        if lower.contains("opencode") {
            return ("OpenCode".into(), ua);
        }
        if lower.contains("cline") {
            return ("Cline".into(), ua);
        }
        if lower.contains("roo") {
            return ("Roo Code".into(), ua);
        }
        if lower.contains("cursor") {
            return ("Cursor".into(), ua);
        }
        let clean: String = title.chars().take(28).collect();
        return (clean, ua);
    }

    if let Some(ua_str) = ua.as_deref() {
        let lower = ua_str.to_ascii_lowercase();
        for (needle, label) in [
            ("agentsuperviser/probe", "Connection test"),
            ("agent-superviser", "Agent Superviser"),
            ("agentsuperviser", "Agent Superviser"),
            ("claude-cli", "Claude Code"),
            ("claude-code", "Claude Code"),
            ("opencode", "OpenCode"),
            ("codex", "Codex CLI"),
            ("pi-coding-agent", "Pi"),
            ("cursor", "Cursor"),
            ("aider", "Aider"),
            ("roo-code", "Roo Code"),
            ("roocode", "Roo Code"),
            ("cline", "Cline"),
            ("continue/", "Continue"),
            ("continuedev", "Continue"),
            ("zed/", "Zed"),
            ("curl/", "curl"),
            ("anthropic-python", "Anthropic Python"),
            ("anthropic-typescript", "Anthropic JS"),
            ("anthropic-sdk", "Anthropic SDK"),
            ("openai-python", "OpenAI Python"),
            ("openai/python", "OpenAI Python"),
            ("openai-node", "OpenAI JS"),
            ("openai/js", "OpenAI JS"),
            ("ai-sdk", "Vercel AI SDK"),
            ("python-httpx", "Python"),
            ("python-requests", "Python"),
            ("aiohttp", "Python"),
            ("undici", "Node / JS"),
            ("node", "Node / JS"),
            ("bun/", "Bun"),
            ("deno/", "Deno"),
        ] {
            if lower.contains(needle) {
                return (label.into(), ua);
            }
        }
        if lower.starts_with("pi/") {
            return ("Pi".into(), ua);
        }
    }

    if let Some(origin) = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()) {
        let lower = origin.to_ascii_lowercase();
        if lower.starts_with("tauri://") {
            return ("Agent Superviser".into(), ua);
        }
    }

    if headers.contains_key("anthropic-version") {
        return ("Anthropic client".into(), ua);
    }

    if let Some(ua_str) = ua.as_deref() {
        let token = ua_str
            .split_whitespace()
            .next()
            .unwrap_or(ua_str)
            .split('/')
            .next()
            .unwrap_or(ua_str)
            .trim();
        if !token.is_empty() {
            let clean: String = token.chars().take(28).collect();
            return (clean, ua);
        }
    }

    ("Local client".into(), ua)
}

/// An in-flight HTTP request currently being served by the guard proxy.
#[derive(Debug, Clone, Serialize)]
pub struct ActiveRequestInfo {
    pub id: u64,
    pub client: String,
    pub method: String,
    pub endpoint: String,
    pub protocol: ApiProtocol,
    pub model: Option<String>,
    pub project: Option<String>,
    pub streaming: bool,
    pub elapsed_ms: u64,
}

/// Aggregated statistics for one connected client / external harness.
#[derive(Debug, Clone, Serialize)]
pub struct ClientStats {
    pub name: String,
    pub user_agent: Option<String>,
    pub requests: u64,
    pub model_requests: u64,
    pub errors: u64,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub cached_tokens: u64,
    pub last_seen_unix_secs: f64,
    pub last_model: Option<String>,
    pub last_endpoint: String,
}

/// Aggregated statistics for one model alias served through the proxy.
#[derive(Debug, Clone, Serialize)]
pub struct ModelStats {
    pub model: String,
    pub requests: u64,
    pub errors: u64,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub cached_tokens: u64,
    pub last_tok_per_sec: Option<f64>,
    pub avg_tok_per_sec: Option<f64>,
    pub last_seen_unix_secs: f64,
}

/// One completed (or aborted) HTTP request recorded by the guard proxy.
#[derive(Debug, Clone, Serialize)]
pub struct RequestLogEntry {
    pub id: u64,
    pub time_unix_secs: f64,
    pub client: String,
    pub method: String,
    pub endpoint: String,
    pub protocol: ApiProtocol,
    pub model: Option<String>,
    pub project: Option<String>,
    pub status: u16,
    pub streaming: bool,
    pub ttft_ms: Option<u64>,
    pub duration_ms: u64,
    pub prompt_tokens: Option<u64>,
    pub completion_tokens: Option<u64>,
    pub cached_tokens: Option<u64>,
    pub tok_per_sec: Option<f64>,
    pub bytes_in: u64,
    pub bytes_out: u64,
    pub error: Option<String>,
}

/// Point-in-time snapshot of live server connection data and statistics.
#[derive(Debug, Clone, Serialize)]
pub struct ProxyStatsSnapshot {
    pub listen_addr: SocketAddr,
    pub unix_socket: Option<PathBuf>,
    pub uptime_secs: u64,
    pub total_requests: u64,
    pub model_requests: u64,
    pub succeeded_requests: u64,
    pub failed_requests: u64,
    pub unauthorized_requests: u64,
    pub stream_requests: u64,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub cached_tokens: u64,
    pub bytes_in: u64,
    pub bytes_out: u64,
    pub live_tok_per_sec: Option<f64>,
    pub last_tok_per_sec: Option<f64>,
    pub avg_tok_per_sec: Option<f64>,
    pub max_tok_per_sec: Option<f64>,
    pub avg_ttft_ms: Option<u64>,
    pub avg_latency_ms: Option<u64>,
    pub last_request_unix_secs: Option<f64>,
    pub active_requests: Vec<ActiveRequestInfo>,
    pub clients: Vec<ClientStats>,
    pub models: Vec<ModelStats>,
    pub recent_requests: Vec<RequestLogEntry>,
}

struct ActiveEntry {
    id: u64,
    client: String,
    method: String,
    endpoint: String,
    protocol: ApiProtocol,
    model: Option<String>,
    project: Option<String>,
    streaming: bool,
    started_at: Instant,
    live_tok_per_sec: Option<f64>,
    last_token_at: Option<Instant>,
}

#[derive(Default)]
struct ModelAccum {
    requests: u64,
    errors: u64,
    prompt_tokens: u64,
    completion_tokens: u64,
    cached_tokens: u64,
    last_tok_per_sec: Option<f64>,
    tps_sum: f64,
    tps_count: u64,
    last_seen_unix_secs: f64,
}

struct StatsInner {
    listen_addr: SocketAddr,
    unix_socket: Option<PathBuf>,
    started_at: Instant,
    total_requests: u64,
    model_requests: u64,
    succeeded_requests: u64,
    failed_requests: u64,
    unauthorized_requests: u64,
    stream_requests: u64,
    prompt_tokens: u64,
    completion_tokens: u64,
    cached_tokens: u64,
    bytes_in: u64,
    bytes_out: u64,
    last_tok_per_sec: Option<f64>,
    max_tok_per_sec: Option<f64>,
    tps_sum: f64,
    tps_count: u64,
    ttft_sum_ms: u64,
    ttft_count: u64,
    latency_sum_ms: u64,
    latency_count: u64,
    last_request_unix_secs: Option<f64>,
    active: Vec<ActiveEntry>,
    clients: HashMap<String, ClientStats>,
    models: HashMap<String, ModelAccum>,
    recent: VecDeque<RequestLogEntry>,
}

pub struct ProxyStats {
    next_id: AtomicU64,
    inner: Mutex<StatsInner>,
    on_change: Option<StatsHook>,
    on_request_completed: Option<RequestCompletedHook>,
}

impl ProxyStats {
    pub fn new(listen_addr: SocketAddr, on_change: Option<StatsHook>) -> Self {
        Self::with_hooks(listen_addr, on_change, None)
    }

    pub fn with_hooks(
        listen_addr: SocketAddr,
        on_change: Option<StatsHook>,
        on_request_completed: Option<RequestCompletedHook>,
    ) -> Self {
        Self {
            next_id: AtomicU64::new(1),
            inner: Mutex::new(StatsInner {
                listen_addr,
                unix_socket: None,
                started_at: Instant::now(),
                total_requests: 0,
                model_requests: 0,
                succeeded_requests: 0,
                failed_requests: 0,
                unauthorized_requests: 0,
                stream_requests: 0,
                prompt_tokens: 0,
                completion_tokens: 0,
                cached_tokens: 0,
                bytes_in: 0,
                bytes_out: 0,
                last_tok_per_sec: None,
                max_tok_per_sec: None,
                tps_sum: 0.0,
                tps_count: 0,
                ttft_sum_ms: 0,
                ttft_count: 0,
                latency_sum_ms: 0,
                latency_count: 0,
                last_request_unix_secs: None,
                active: Vec::new(),
                clients: HashMap::new(),
                models: HashMap::new(),
                recent: VecDeque::new(),
            }),
            on_change,
            on_request_completed,
        }
    }

    pub fn set_unix_socket(&self, path: Option<PathBuf>) {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).unix_socket = path;
        self.notify();
    }

    pub fn begin_request(
        self: &Arc<Self>,
        headers: &HeaderMap,
        method: &str,
        endpoint: String,
    ) -> RequestTracker {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (client, user_agent) = identify_client(headers);
        let endpoint = truncate_label(&endpoint, 256);
        let protocol = ApiProtocol::from_path(&endpoint);
        let started_at = Instant::now();
        {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.active.push(ActiveEntry {
                id,
                client: client.clone(),
                method: method.to_string(),
                endpoint: endpoint.clone(),
                protocol,
                model: None,
                project: None,
                streaming: false,
                started_at,
                live_tok_per_sec: None,
                last_token_at: None,
            });
        }
        self.notify();
        RequestTracker {
            stats: Arc::clone(self),
            id,
            started_at,
            client,
            user_agent,
            method: method.to_string(),
            endpoint,
            protocol,
            model: None,
            project: None,
            status: 0,
            streaming: false,
            is_model_request: false,
            is_unauthorized: false,
            first_token_at: None,
            bytes_in: 0,
            bytes_out: 0,
            usage: UsageSample::default(),
            recent_token_samples: VecDeque::new(),
            last_live_notify: None,
            error: None,
            finished: false,
        }
    }

    pub fn snapshot(&self) -> ProxyStatsSnapshot {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();

        let active_requests = inner
            .active
            .iter()
            .map(|a| ActiveRequestInfo {
                id: a.id,
                client: a.client.clone(),
                method: a.method.clone(),
                endpoint: a.endpoint.clone(),
                protocol: a.protocol,
                model: a.model.clone(),
                project: a.project.clone(),
                streaming: a.streaming,
                elapsed_ms: now.saturating_duration_since(a.started_at).as_millis() as u64,
            })
            .collect();

        let mut clients: Vec<ClientStats> = inner.clients.values().cloned().collect();
        clients.sort_by(|a, b| {
            b.last_seen_unix_secs
                .partial_cmp(&a.last_seen_unix_secs)
                .unwrap_or(std::cmp::Ordering::Equal)
        });

        let mut models: Vec<ModelStats> = inner
            .models
            .iter()
            .map(|(name, acc)| ModelStats {
                model: name.clone(),
                requests: acc.requests,
                errors: acc.errors,
                prompt_tokens: acc.prompt_tokens,
                completion_tokens: acc.completion_tokens,
                cached_tokens: acc.cached_tokens,
                last_tok_per_sec: acc.last_tok_per_sec,
                avg_tok_per_sec: (acc.tps_count > 0).then_some(acc.tps_sum / acc.tps_count as f64),
                last_seen_unix_secs: acc.last_seen_unix_secs,
            })
            .collect();
        models.sort_by(|a, b| {
            b.last_seen_unix_secs
                .partial_cmp(&a.last_seen_unix_secs)
                .unwrap_or(std::cmp::Ordering::Equal)
        });

        let live_sum: f64 = inner
            .active
            .iter()
            .filter_map(|a| {
                let tps = a.live_tok_per_sec?;
                let last = a.last_token_at?;
                (now.saturating_duration_since(last) <= Duration::from_millis(2500)
                    && tps.is_finite()
                    && tps > 0.0)
                    .then_some(tps)
            })
            .sum();
        let live_tok_per_sec = (live_sum > 0.0).then_some(live_sum);

        ProxyStatsSnapshot {
            listen_addr: inner.listen_addr,
            unix_socket: inner.unix_socket.clone(),
            uptime_secs: now.saturating_duration_since(inner.started_at).as_secs(),
            total_requests: inner.total_requests,
            model_requests: inner.model_requests,
            succeeded_requests: inner.succeeded_requests,
            failed_requests: inner.failed_requests,
            unauthorized_requests: inner.unauthorized_requests,
            stream_requests: inner.stream_requests,
            prompt_tokens: inner.prompt_tokens,
            completion_tokens: inner.completion_tokens,
            cached_tokens: inner.cached_tokens,
            bytes_in: inner.bytes_in,
            bytes_out: inner.bytes_out,
            live_tok_per_sec,
            last_tok_per_sec: inner.last_tok_per_sec,
            avg_tok_per_sec: (inner.tps_count > 0).then_some(inner.tps_sum / inner.tps_count as f64),
            max_tok_per_sec: inner.max_tok_per_sec,
            avg_ttft_ms: (inner.ttft_count > 0).then(|| inner.ttft_sum_ms / inner.ttft_count),
            avg_latency_ms: (inner.latency_count > 0)
                .then(|| inner.latency_sum_ms / inner.latency_count),
            last_request_unix_secs: inner.last_request_unix_secs,
            active_requests,
            clients,
            models,
            recent_requests: inner.recent.iter().cloned().collect(),
        }
    }

    pub fn reset(&self) {
        {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.total_requests = 0;
            inner.model_requests = 0;
            inner.succeeded_requests = 0;
            inner.failed_requests = 0;
            inner.unauthorized_requests = 0;
            inner.stream_requests = 0;
            inner.prompt_tokens = 0;
            inner.completion_tokens = 0;
            inner.cached_tokens = 0;
            inner.bytes_in = 0;
            inner.bytes_out = 0;
            inner.last_tok_per_sec = None;
            inner.max_tok_per_sec = None;
            inner.tps_sum = 0.0;
            inner.tps_count = 0;
            inner.ttft_sum_ms = 0;
            inner.ttft_count = 0;
            inner.latency_sum_ms = 0;
            inner.latency_count = 0;
            inner.last_request_unix_secs = None;
            inner.clients.clear();
            inner.models.clear();
            inner.recent.clear();
        }
        self.notify();
    }

    fn notify(&self) {
        if let Some(hook) = &self.on_change {
            hook();
        }
    }
}

/// RAII handle tracking one in-flight request until completion or client disconnect.
pub struct RequestTracker {
    stats: Arc<ProxyStats>,
    id: u64,
    started_at: Instant,
    client: String,
    user_agent: Option<String>,
    method: String,
    endpoint: String,
    protocol: ApiProtocol,
    model: Option<String>,
    project: Option<String>,
    status: u16,
    streaming: bool,
    is_model_request: bool,
    is_unauthorized: bool,
    first_token_at: Option<Instant>,
    bytes_in: u64,
    bytes_out: u64,
    usage: UsageSample,
    recent_token_samples: VecDeque<(Instant, u64)>,
    last_live_notify: Option<Instant>,
    error: Option<String>,
    finished: bool,
}

impl RequestTracker {
    pub fn set_endpoint(&mut self, endpoint: String) {
        let endpoint = truncate_label(&endpoint, 256);
        self.protocol = ApiProtocol::from_path(&endpoint);
        self.endpoint = endpoint.clone();
        let mut inner = self.stats.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = inner.active.iter_mut().find(|e| e.id == self.id) {
            entry.endpoint = endpoint;
            entry.protocol = self.protocol;
        }
    }

    pub fn set_model(&mut self, model: Option<String>) {
        let model = model.map(|m| truncate_label(&m, 256));
        self.model = model.clone();
        let mut inner = self.stats.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = inner.active.iter_mut().find(|e| e.id == self.id) {
            entry.model = model;
        }
    }

    pub fn set_project(&mut self, project: Option<String>) {
        let project = project.map(|p| truncate_label(&p, 256));
        self.project = project.clone();
        let mut inner = self.stats.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = inner.active.iter_mut().find(|e| e.id == self.id) {
            entry.project = project;
        }
    }

    pub fn set_streaming(&mut self, streaming: bool) {
        self.streaming = streaming;
        let mut inner = self.stats.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = inner.active.iter_mut().find(|e| e.id == self.id) {
            entry.streaming = streaming;
        }
    }

    pub fn set_model_request(&mut self, is_model: bool) {
        self.is_model_request = is_model;
    }

    pub fn set_bytes_in(&mut self, bytes: u64) {
        self.bytes_in = bytes;
    }

    pub fn add_bytes_out(&mut self, bytes: u64) {
        self.bytes_out = self.bytes_out.saturating_add(bytes);
    }

    pub fn set_status(&mut self, status: u16) {
        self.status = status;
    }

    pub fn mark_unauthorized(&mut self) {
        self.is_unauthorized = true;
        self.status = 401;
    }

    pub fn set_first_token_at(&mut self, at: Option<Instant>) {
        if self.first_token_at.is_none() {
            self.first_token_at = at;
        }
    }

    pub fn absorb_usage(&mut self, sample: &UsageSample) {
        self.usage.merge(sample);
    }

    /// Updates the rolling live tokens-per-second telemetry for an active streaming response.
    /// Uses a 1.5s sliding window of emitted token counts and throttles UI notifications so
    /// the Server Status speedometer updates smoothly without overwhelming the event bus.
    pub fn update_stream_tokens(&mut self, streamed_tokens: u64) {
        // Keep the sliding window on a single consistent counter: once SSE delta tokens are being
        // counted, avoid jumping to `usage.completion_tokens` on the final chunk (which often
        // reports a larger total all at once and would spike live/max tok/s).
        let total = if streamed_tokens > 0 {
            streamed_tokens
        } else {
            self.usage.completion_tokens.unwrap_or(0)
        };
        if total == 0 {
            return;
        }
        let now = Instant::now();
        if self
            .recent_token_samples
            .back()
            .is_some_and(|&(_, prev)| prev == total)
        {
            return;
        }
        if self.recent_token_samples.is_empty()
            && let Some(ft) = self.first_token_at
            && ft < now
        {
            self.recent_token_samples.push_back((ft, 0));
        }
        self.recent_token_samples.push_back((now, total));
        let window = Duration::from_millis(1500);
        while self.recent_token_samples.len() > 2
            && self
                .recent_token_samples
                .front()
                .is_some_and(|&(t, _)| now.saturating_duration_since(t) > window)
        {
            self.recent_token_samples.pop_front();
        }

        let Some(live_tps) = self
            .recent_token_samples
            .front()
            .and_then(|&(oldest_t, oldest_n)| {
                let dt = now.saturating_duration_since(oldest_t).as_secs_f64();
                let dn = total.saturating_sub(oldest_n);
                (dt >= 0.05 && dn >= 2).then_some(dn as f64 / dt)
            })
            .filter(|v| v.is_finite() && *v > 0.0)
        else {
            return;
        };

        let should_publish = self
            .last_live_notify
            .is_none_or(|t| now.saturating_duration_since(t) >= Duration::from_millis(120));
        if !should_publish {
            return;
        }
        self.last_live_notify = Some(now);
        {
            let mut inner = self.stats.inner.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = inner.active.iter_mut().find(|e| e.id == self.id) {
                entry.last_token_at = Some(now);
                entry.live_tok_per_sec = Some(live_tps);
            }
            if total >= 6 {
                inner.max_tok_per_sec = Some(inner.max_tok_per_sec.map_or(live_tps, |m| m.max(live_tps)));
            }
        }
        self.stats.notify();
    }

    pub fn set_error(&mut self, err: impl Into<String>) {
        self.error = Some(err.into());
    }

    pub fn finish(mut self) {
        self.record_completion(false);
    }

    fn record_completion(&mut self, dropped_early: bool) {
        if self.finished {
            return;
        }
        self.finished = true;

        let finished_at = Instant::now();
        let duration = finished_at.saturating_duration_since(self.started_at);
        let duration_ms = duration.as_millis() as u64;
        let ttft_ms = self
            .first_token_at
            .map(|t| t.saturating_duration_since(self.started_at).as_millis() as u64);

        if dropped_early && self.error.is_none() {
            if self.status == 0 {
                self.status = 499;
            }
            self.error = Some("client disconnected".into());
        }

        let tok_per_sec = self
            .usage
            .predicted_per_second
            .filter(|v| v.is_finite() && *v > 0.0)
            .or_else(|| {
                let comp = self.usage.completion_tokens?;
                if comp < 2 {
                    return None;
                }
                let gen_dur = match self.first_token_at {
                    Some(t) if finished_at > t => finished_at.saturating_duration_since(t),
                    _ => duration,
                };
                let secs = gen_dur.as_secs_f64();
                (secs >= 0.02).then_some(comp as f64 / secs)
            })
            .filter(|v| v.is_finite() && *v > 0.0);

        let now_unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0.0, |d| d.as_secs_f64());

        let is_success = (200..300).contains(&self.status) && !dropped_early;
        let is_error = !is_success && !self.is_unauthorized;

        {
            let mut inner = self.stats.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.active.retain(|e| e.id != self.id);
            inner.total_requests = inner.total_requests.saturating_add(1);
            if self.is_model_request {
                inner.model_requests = inner.model_requests.saturating_add(1);
            }
            if self.is_unauthorized {
                inner.unauthorized_requests = inner.unauthorized_requests.saturating_add(1);
            } else if is_success {
                inner.succeeded_requests = inner.succeeded_requests.saturating_add(1);
            } else {
                inner.failed_requests = inner.failed_requests.saturating_add(1);
            }
            if self.streaming {
                inner.stream_requests = inner.stream_requests.saturating_add(1);
            }
            inner.bytes_in = inner.bytes_in.saturating_add(self.bytes_in);
            inner.bytes_out = inner.bytes_out.saturating_add(self.bytes_out);
            inner.last_request_unix_secs = Some(now_unix);

            let p_tok = self.usage.prompt_tokens.unwrap_or(0);
            let c_tok = self.usage.completion_tokens.unwrap_or(0);
            let cache_tok = self.usage.cached_tokens.unwrap_or(0);
            inner.prompt_tokens = inner.prompt_tokens.saturating_add(p_tok);
            inner.completion_tokens = inner.completion_tokens.saturating_add(c_tok);
            inner.cached_tokens = inner.cached_tokens.saturating_add(cache_tok);

            if let Some(tps) = tok_per_sec {
                inner.last_tok_per_sec = Some(tps);
                inner.max_tok_per_sec = Some(inner.max_tok_per_sec.map_or(tps, |m| m.max(tps)));
                inner.tps_sum += tps;
                inner.tps_count = inner.tps_count.saturating_add(1);
            }
            if self.is_model_request && is_success {
                if let Some(ttft) = ttft_ms {
                    inner.ttft_sum_ms = inner.ttft_sum_ms.saturating_add(ttft);
                    inner.ttft_count = inner.ttft_count.saturating_add(1);
                }
                inner.latency_sum_ms = inner.latency_sum_ms.saturating_add(duration_ms);
                inner.latency_count = inner.latency_count.saturating_add(1);
            }

            // Per-client accumulation (bounded; skip creating brand-new client rows for
            // unauthenticated 401 floods so untrusted callers cannot OOM the map).
            const MAX_TRACKED_CLIENTS: usize = 128;
            const MAX_TRACKED_MODELS: usize = 128;
            const MAX_FIELD_CHARS: usize = 256;
            let trunc = |s: &str| truncate_label(s, MAX_FIELD_CHARS);
            let client_key = trunc(&self.client);
            // Allow bounded client tracking (including showing misconfigured 401 clients in the UI),
            // while never letting unauthenticated 401 floods grow the map or evict authenticated clients.
            let can_insert_client = if inner.clients.contains_key(&client_key)
                || inner.clients.len() < MAX_TRACKED_CLIENTS
            {
                true
            } else if !self.is_unauthorized {
                if let Some(oldest_key) = inner
                    .clients
                    .iter()
                    .min_by(|a, b| a.1.last_seen_unix_secs.total_cmp(&b.1.last_seen_unix_secs))
                    .map(|(k, _)| k.clone())
                {
                    inner.clients.remove(&oldest_key);
                }
                true
            } else {
                false
            };
            if can_insert_client {
                let client_entry = inner
                    .clients
                    .entry(client_key.clone())
                    .or_insert_with(|| ClientStats {
                        name: client_key,
                        user_agent: self.user_agent.as_deref().map(trunc),
                        requests: 0,
                        model_requests: 0,
                        errors: 0,
                        prompt_tokens: 0,
                        completion_tokens: 0,
                        cached_tokens: 0,
                        last_seen_unix_secs: now_unix,
                        last_model: None,
                        last_endpoint: trunc(&self.endpoint),
                    });
                client_entry.requests = client_entry.requests.saturating_add(1);
                if self.is_model_request {
                    client_entry.model_requests = client_entry.model_requests.saturating_add(1);
                }
                if is_error || self.is_unauthorized {
                    client_entry.errors = client_entry.errors.saturating_add(1);
                }
                client_entry.prompt_tokens = client_entry.prompt_tokens.saturating_add(p_tok);
                client_entry.completion_tokens = client_entry.completion_tokens.saturating_add(c_tok);
                client_entry.cached_tokens = client_entry.cached_tokens.saturating_add(cache_tok);
                client_entry.last_seen_unix_secs = now_unix;
                client_entry.last_endpoint = trunc(&self.endpoint);
                if let Some(m) = &self.model {
                    client_entry.last_model = Some(trunc(m));
                }
            }

            // Per-model accumulation (for model requests that named a model, bounded).
            if self.is_model_request
                && !self.is_unauthorized
                && let Some(model_name) = &self.model
                && !model_name.is_empty()
            {
                let model_key = trunc(model_name);
                if !inner.models.contains_key(&model_key)
                    && inner.models.len() >= MAX_TRACKED_MODELS
                    && let Some(oldest_key) = inner
                        .models
                        .iter()
                        .min_by(|a, b| a.1.last_seen_unix_secs.total_cmp(&b.1.last_seen_unix_secs))
                        .map(|(k, _)| k.clone())
                {
                    inner.models.remove(&oldest_key);
                }
                let m = inner.models.entry(model_key).or_default();
                m.requests = m.requests.saturating_add(1);
                if is_error {
                    m.errors = m.errors.saturating_add(1);
                }
                m.prompt_tokens = m.prompt_tokens.saturating_add(p_tok);
                m.completion_tokens = m.completion_tokens.saturating_add(c_tok);
                m.cached_tokens = m.cached_tokens.saturating_add(cache_tok);
                if let Some(tps) = tok_per_sec {
                    m.last_tok_per_sec = Some(tps);
                    m.tps_sum += tps;
                    m.tps_count = m.tps_count.saturating_add(1);
                }
                m.last_seen_unix_secs = now_unix;
            }

            inner.recent.push_front(RequestLogEntry {
                id: self.id,
                time_unix_secs: now_unix,
                client: self.client.clone(),
                method: self.method.clone(),
                endpoint: self.endpoint.clone(),
                protocol: self.protocol,
                model: self.model.clone(),
                project: self.project.clone(),
                status: self.status,
                streaming: self.streaming,
                ttft_ms,
                duration_ms,
                prompt_tokens: self.usage.prompt_tokens,
                completion_tokens: self.usage.completion_tokens,
                cached_tokens: self.usage.cached_tokens,
                tok_per_sec,
                bytes_in: self.bytes_in,
                bytes_out: self.bytes_out,
                error: self.error.as_deref().map(|e| truncate_label(e, 512)),
            });
            inner.recent.truncate(MAX_RECENT_REQUESTS);
        }

        if !self.is_unauthorized
            && let Some(hook) = &self.stats.on_request_completed
        {
            hook(CompletedRequestUsage {
                model: self.model.clone(),
                is_model_request: self.is_model_request,
                succeeded: is_success,
                prompt_tokens: self.usage.prompt_tokens.unwrap_or(0),
                completion_tokens: self.usage.completion_tokens.unwrap_or(0),
                cached_tokens: self.usage.cached_tokens.unwrap_or(0),
                tok_per_sec,
            });
        }

        self.stats.notify();
    }
}

impl Drop for RequestTracker {
    fn drop(&mut self) {
        if !self.finished {
            self.record_completion(true);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;
    use serde_json::json;

    #[test]
    fn identifies_common_harnesses_and_clients() {
        let mut h = HeaderMap::new();
        h.insert(header::USER_AGENT, HeaderValue::from_static("claude-cli/1.0.23 (external, cli)"));
        assert_eq!(identify_client(&h).0, "Claude Code");

        h.insert(header::USER_AGENT, HeaderValue::from_static("opencode/0.9.1"));
        assert_eq!(identify_client(&h).0, "OpenCode");

        h.insert(header::USER_AGENT, HeaderValue::from_static("codex_cli_rs/0.2.0"));
        assert_eq!(identify_client(&h).0, "Codex CLI");

        h.insert(header::USER_AGENT, HeaderValue::from_static("pi-coding-agent/0.4.0"));
        assert_eq!(identify_client(&h).0, "Pi");

        h.insert(header::USER_AGENT, HeaderValue::from_static("curl/8.7.1"));
        assert_eq!(identify_client(&h).0, "curl");

        let mut anth = HeaderMap::new();
        anth.insert("anthropic-version", HeaderValue::from_static("2023-06-01"));
        assert_eq!(identify_client(&anth).0, "Anthropic client");
    }

    #[test]
    fn extracts_openai_anthropic_responses_and_llama_timings_usage() {
        let mut u = UsageSample::default();
        u.absorb_json(&json!({
            "usage": {
                "prompt_tokens": 1200,
                "completion_tokens": 250,
                "prompt_tokens_details": { "cached_tokens": 900 }
            },
            "timings": { "predicted_per_second": 48.5 }
        }));
        assert_eq!(u.prompt_tokens, Some(1200));
        assert_eq!(u.completion_tokens, Some(250));
        assert_eq!(u.cached_tokens, Some(900));
        assert_eq!(u.predicted_per_second, Some(48.5));

        let mut anth = UsageSample::default();
        anth.absorb_json(&json!({
            "type": "message_start",
            "message": { "usage": { "input_tokens": 500, "cache_read_input_tokens": 300 } }
        }));
        anth.absorb_json(&json!({
            "type": "message_delta",
            "usage": { "output_tokens": 80 }
        }));
        assert_eq!(anth.prompt_tokens, Some(500));
        assert_eq!(anth.cached_tokens, Some(300));
        assert_eq!(anth.completion_tokens, Some(80));
    }

    #[test]
    fn detects_delta_tokens_for_ttft() {
        assert!(!has_delta_token(&json!({"choices":[{"delta":{"role":"assistant"}}]})));
        assert!(has_delta_token(&json!({"choices":[{"delta":{"content":"Hi"}}]})));
        assert!(has_delta_token(&json!({"choices":[{"delta":{"reasoning_content":"hmm"}}]})));
        assert!(has_delta_token(&json!({"type":"content_block_delta","delta":{"type":"text_delta","text":"hi"}})));
        assert!(has_delta_token(&json!({"type":"response.output_text.delta","delta":"hi"})));
    }

    #[test]
    fn tracks_live_average_and_max_tok_per_sec() {
        let addr: SocketAddr = "127.0.0.1:8787".parse().unwrap();
        let stats = Arc::new(ProxyStats::new(addr, None));
        let headers = HeaderMap::new();

        // First completed request at 40 t/s.
        let mut t1 = stats.begin_request(&headers, "POST", "/v1/chat/completions".into());
        t1.set_status(200);
        t1.set_model_request(true);
        t1.absorb_usage(&UsageSample {
            prompt_tokens: Some(100),
            completion_tokens: Some(40),
            cached_tokens: None,
            predicted_per_second: Some(40.0),
        });
        t1.finish();

        // Second completed request at 80 t/s.
        let mut t2 = stats.begin_request(&headers, "POST", "/v1/chat/completions".into());
        t2.set_status(200);
        t2.set_model_request(true);
        t2.absorb_usage(&UsageSample {
            prompt_tokens: Some(100),
            completion_tokens: Some(80),
            cached_tokens: None,
            predicted_per_second: Some(80.0),
        });
        t2.finish();

        let snap = stats.snapshot();
        assert_eq!(snap.live_tok_per_sec, None);
        assert_eq!(snap.last_tok_per_sec, Some(80.0));
        assert_eq!(snap.avg_tok_per_sec, Some(60.0));
        assert_eq!(snap.max_tok_per_sec, Some(80.0));

        // Active streaming request publishes live tok/s.
        let mut t3 = stats.begin_request(&headers, "POST", "/v1/chat/completions".into());
        t3.set_streaming(true);
        t3.set_first_token_at(Some(Instant::now() - Duration::from_millis(500)));
        t3.update_stream_tokens(25);
        let live_snap = stats.snapshot();
        let live = live_snap.live_tok_per_sec.expect("live tok/s should be present");
        assert!(live > 20.0 && live < 100.0, "unexpected live tps: {live}");
        t3.set_status(200);
        t3.finish();

        // Reset clears session averages and max.
        stats.reset();
        let after = stats.snapshot();
        assert_eq!(after.live_tok_per_sec, None);
        assert_eq!(after.avg_tok_per_sec, None);
        assert_eq!(after.max_tok_per_sec, None);
    }

    #[test]
    fn ignores_non_finite_predicted_tps_and_final_usage_jump_in_live_window() {
        let addr: SocketAddr = "127.0.0.1:8787".parse().unwrap();
        let stats = Arc::new(ProxyStats::new(addr, None));
        let headers = HeaderMap::new();

        // Non-finite predicted_per_second must not poison session average or max.
        let mut bad = stats.begin_request(&headers, "POST", "/v1/chat/completions".into());
        bad.set_status(200);
        bad.set_model_request(true);
        bad.absorb_usage(&UsageSample {
            prompt_tokens: Some(10),
            completion_tokens: Some(1),
            cached_tokens: None,
            predicted_per_second: Some(f64::INFINITY),
        });
        bad.finish();
        let snap = stats.snapshot();
        assert_eq!(snap.avg_tok_per_sec, None);
        assert_eq!(snap.max_tok_per_sec, None);

        // Final-chunk completion_tokens larger than streamed delta count must not spike max_tok_per_sec.
        let mut s = stats.begin_request(&headers, "POST", "/v1/chat/completions".into());
        s.set_streaming(true);
        s.set_first_token_at(Some(Instant::now() - Duration::from_millis(500)));
        s.update_stream_tokens(20);
        let baseline_max = stats.snapshot().max_tok_per_sec.expect("baseline live max");
        s.absorb_usage(&UsageSample {
            prompt_tokens: Some(50),
            completion_tokens: Some(500),
            cached_tokens: None,
            predicted_per_second: None,
        });
        s.update_stream_tokens(20);
        let after_usage_max = stats.snapshot().max_tok_per_sec.expect("max after usage");
        assert!(
            (after_usage_max - baseline_max).abs() < 1e-6,
            "final usage jump should not spike live max: before={baseline_max}, after={after_usage_max}"
        );
        s.finish();
    }
}
