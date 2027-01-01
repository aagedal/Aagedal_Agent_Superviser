//! Agent Client Protocol (ACP) stdio engines for external coding harnesses:
//! - **OpenCode (`opencode acp`)**: runs inside the project's macOS Seatbelt sandbox or Linux VM
//!   and talks to local models through Agent Superviser's HTTP guard proxy.
//! - **Subscription harnesses (Antigravity, Claude, Codex, OpenCode Go)**: run directly on the
//!   host (Model 2: harness outside, tools supervised & sandboxed) so subscription OAuth/Keychain
//!   auth works natively, while every ACP tool permission request (`session/request_permission`)
//!   is evaluated in-process through `superviser-guard`, `superviser-scan`, `ProjectRules`,
//!   built-in destructive command checks, and the optional `d3-mini` decision judge.

use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use entropy::{ApprovalDecision, ApprovalPolicy, EntropyConfig};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use superviser_core::awake::Awake;
use superviser_core::project::{Approvals, Folder, Project};
use superviser_core::providers::{self, SubscriptionProvider};
use superviser_core::sandbox::container::{self, Use, Vm};
use superviser_core::sandbox::{self, Isolation, Network, seatbelt};
use superviser_core::{entropy_runtime, opencode, secrets};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::ChildStdin;
use tokio::sync::oneshot;

use crate::events::{AcpEvent, AppEvent, EventBus};
use crate::state::{App, McpEndpointKind};
use crate::subagents::SubagentTracker;

static NEXT_ENGINE_ID: AtomicU64 = AtomicU64::new(1);

#[derive(PartialEq, Eq)]
struct FileStamp {
    modified: std::time::SystemTime,
    len: u64,
    #[cfg(unix)]
    ino: u64,
    #[cfg(unix)]
    ctime: i64,
    #[cfg(unix)]
    ctime_nsec: i64,
}

impl FileStamp {
    fn from_metadata(meta: &std::fs::Metadata) -> Option<Self> {
        let modified = meta.modified().ok()?;
        let len = meta.len();
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            Some(Self {
                modified,
                len,
                ino: meta.ino(),
                ctime: meta.ctime(),
                ctime_nsec: meta.ctime_nsec(),
            })
        }
        #[cfg(not(unix))]
        {
            Some(Self { modified, len })
        }
    }
}

struct CachedGlobalPermissions {
    path: Option<PathBuf>,
    stamp: Option<FileStamp>,
    permissions: entropy::ApprovalRules,
}

/// Returns trusted global `~/.config/entropy/config.toml` permissions, caching the parsed config
/// keyed by file metadata (`mtime`, `len`, and Unix `ino`/`ctime`) so per-tool-call ACP permission
/// checks avoid re-reading and re-parsing TOML on every tool invocation.
fn cached_global_entropy_permissions() -> entropy::ApprovalRules {
    static CACHE: std::sync::OnceLock<Mutex<Option<CachedGlobalPermissions>>> =
        std::sync::OnceLock::new();
    let path = EntropyConfig::global_path();
    let stamp = path
        .as_deref()
        .and_then(|p| std::fs::metadata(p).ok())
        .and_then(|m| FileStamp::from_metadata(&m));
    let mut guard = CACHE
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if let Some(cached) = guard.as_ref()
        && cached.path == path
        && cached.stamp == stamp
    {
        return cached.permissions.clone();
    }
    let permissions = EntropyConfig::load(None).permissions;
    *guard = Some(CachedGlobalPermissions {
        path,
        stamp,
        permissions: permissions.clone(),
    });
    permissions
}

/// How long requests other than prompts may take (first start takes a few seconds).
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
/// A turn whose streamed reply is longer than this is real work, not a usage-limit notice.
const LIMIT_NOTICE_MAX_BYTES: usize = 2_000;
const PROTOCOL_VERSION: u64 = 1;

/// Which ACP stdio harness backs an [`Engine`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AcpBackend {
    #[default]
    OpenCode,
    Entropy,
    Antigravity,
    Claude,
    Codex,
    OpenCodeGo,
}

impl AcpBackend {
    pub const ALL: &'static [Self] = &[
        Self::OpenCode,
        Self::Entropy,
        Self::Antigravity,
        Self::Claude,
        Self::Codex,
        Self::OpenCodeGo,
    ];

    pub fn from_subscription_provider(provider: SubscriptionProvider) -> Self {
        match provider {
            SubscriptionProvider::Antigravity => Self::Antigravity,
            SubscriptionProvider::Claude => Self::Claude,
            SubscriptionProvider::Codex => Self::Codex,
            SubscriptionProvider::OpenCodeGo => Self::OpenCodeGo,
        }
    }

    pub fn subscription_provider(self) -> Option<SubscriptionProvider> {
        match self {
            Self::OpenCode | Self::Entropy => None,
            Self::Antigravity => Some(SubscriptionProvider::Antigravity),
            Self::Claude => Some(SubscriptionProvider::Claude),
            Self::Codex => Some(SubscriptionProvider::Codex),
            Self::OpenCodeGo => Some(SubscriptionProvider::OpenCodeGo),
        }
    }

    pub fn is_subscription(self) -> bool {
        self.subscription_provider().is_some()
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::OpenCode => "OpenCode",
            Self::Entropy => "Entropy",
            Self::Antigravity => "Antigravity",
            Self::Claude => "Claude",
            Self::Codex => "Codex",
            Self::OpenCodeGo => "OpenCode Go",
        }
    }

    pub fn key(self) -> &'static str {
        match self {
            Self::OpenCode => "opencode",
            Self::Entropy => "entropy",
            Self::Antigravity => "antigravity",
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::OpenCodeGo => "opencode-go",
        }
    }

    pub fn log_file_name(self) -> &'static str {
        match self {
            Self::OpenCode => "opencode-acp.log",
            Self::Entropy => "entropy-acp.log",
            Self::Antigravity => "antigravity-acp.log",
            Self::Claude => "claude-acp.log",
            Self::Codex => "codex-acp.log",
            Self::OpenCodeGo => "opencode-go-acp.log",
        }
    }
}

/// One selectable model exposed by an external ACP harness (e.g. Antigravity, Claude, Codex, OpenCode Go).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcpModelOption {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// Returns `true` when an ACP error message indicates the user needs to sign in first.
pub fn is_auth_required_error(err: &str) -> bool {
    let lower = err.to_ascii_lowercase();
    lower.contains("authentication required")
        || lower.contains("not authenticated")
        || lower.contains("unauthenticated")
        || lower.contains("not logged in")
        || lower.contains("logged out")
        || lower.contains("sign in")
        || lower.contains("login required")
        || lower.contains("re-authenticate")
        || lower.contains("invalid_api_key")
        || lower.contains("no active login")
}

/// A JSON-RPC error answered by an ACP server, kept whole so callers can read its `code` and
/// `data` (e.g. a usage limit's `resetsAt`; see [`crate::usage_limit`]) through `anyhow`.
#[derive(Debug, Clone, PartialEq)]
pub struct RpcError {
    pub message: String,
    pub code: Option<i64>,
    pub data: Option<Value>,
}

impl RpcError {
    /// An error made here (the server stopped, a timeout), with no code or data.
    fn local(message: String) -> Self {
        Self { message, code: None, data: None }
    }

    fn from_response(error: &Value) -> Self {
        Self {
            message: error["message"]
                .as_str()
                .unwrap_or("ACP server reported an error")
                .to_string(),
            code: error["code"].as_i64(),
            data: error.get("data").filter(|d| !d.is_null()).cloned(),
        }
    }
}

impl std::fmt::Display for RpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)?;
        // Codex reports a used-up quota as a bare "Internal error" with the reason in `data`.
        if let Some(detail) = self
            .data
            .as_ref()
            .and_then(|d| d["message"].as_str())
            .map(str::trim)
            .filter(|d| !d.is_empty() && !self.message.contains(d))
            && self.message.trim().eq_ignore_ascii_case("internal error")
        {
            write!(f, ": {detail}")?;
        }
        Ok(())
    }
}

impl std::error::Error for RpcError {}

fn is_method_not_supported_error(err: &str) -> bool {
    let lower = err.to_ascii_lowercase();
    lower.contains("method not found")
        || lower.contains("not supported")
        || lower.contains("unimplemented")
        || lower.contains("-32601")
}

/// Unique engine slot key: `(backend, project_id, optional_worktree_root)`.
///
/// The third component is `Some(canonical_worktree_path)` only for `AcpBackend::OpenCode`
/// under `Isolation::MacosSandbox` when running inside a linked Git worktree, so each worktree
/// gets its own `sandbox-exec` Seatbelt profile (aligned with Entropy's per-worktree profiles).
type EngineKey = (AcpBackend, String, Option<PathBuf>);
type StartGate = Arc<tokio::sync::Mutex<()>>;

/// Pending permission request waiting for a user click in Chat.
#[derive(Debug, Clone)]
struct PendingAsk {
    id: Value,
    session: String,
    /// When the ask authorizes a host MCP tool (`superviser-threads` or `superviser-pr`),
    /// stores `(tool_name, optional_target_project_id)` so `Engine::answer` records a
    /// single-use host-side approval grant when the user picks an allow option.
    mcp_approval: Option<(String, Option<String>)>,
    /// Option IDs from `params.options` that represent an allow/approve choice.
    allow_option_ids: Vec<String>,
}

/// Synchronized engine table + invalidation generations so `stop` / `stop_backend` / `stop_all`
/// and `get_for` commit checks execute atomically under a single mutex without race windows.
#[derive(Default)]
struct EnginesState {
    running: HashMap<EngineKey, Arc<Engine>>,
    /// Per-(backend, project) generation bumped by `stop(project)`.
    key_gens: HashMap<EngineKey, u64>,
    /// Per-backend generation bumped by `stop_backend(backend)`.
    backend_gens: HashMap<AcpBackend, u64>,
    /// Global generation bumped by `stop_all()`.
    global_gen: u64,
}

impl EnginesState {
    fn generation(&self, key: &EngineKey) -> (u64, u64, u64) {
        (
            self.global_gen,
            self.backend_gens.get(&key.0).copied().unwrap_or(0),
            self.key_gens.get(key).copied().unwrap_or(0),
        )
    }
}

/// A running harness process, as [`Engines::processes`] lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EngineProcess {
    pub engine_id: u64,
    pub backend: AcpBackend,
    pub project: String,
    pub pid: u32,
    /// Whether a turn is in flight: stopping it ends that turn.
    pub busy: bool,
}

/// The running ACP engines, keyed by `(backend, project_id)`.
#[derive(Default)]
pub struct Engines {
    /// Sync mutex (never held across `.await`) so `running()` and `stop_all()` never block on VM builds.
    state: Mutex<EnginesState>,
    /// Per-(backend, project) startup gate so starting/building one project never blocks others.
    starting: Mutex<HashMap<EngineKey, StartGate>>,
}

#[derive(Default)]
struct PendingRequests {
    closed: bool,
    waiters: HashMap<u64, oneshot::Sender<Result<Value, RpcError>>>,
}

pub struct Engine {
    engine_id: u64,
    backend: AcpBackend,
    project: String,
    app: Option<Weak<App>>,
    /// What it was started with; a project or model change means a new one.
    fingerprint: String,
    stdin: tokio::sync::Mutex<ChildStdin>,
    next_id: AtomicU64,
    pending: Mutex<PendingRequests>,
    /// Permission requests waiting for the user: our id → [`PendingAsk`].
    asks: Mutex<HashMap<String, PendingAsk>>,
    /// Sessions with a prompt in flight, mapped to when the turn started.
    busy: Mutex<HashMap<String, Instant>>,
    /// Monotonic generation counter per session (bumped on prompt start and cancel) so
    /// asynchronous permission reviews cannot auto-allow or emit ghost prompts after cancel.
    session_gens: Mutex<HashMap<String, u64>>,
    /// Sessions this process has open (made or loaded); others must be loaded before a prompt.
    open: Mutex<HashSet<String>>,
    /// Sessions being loaded only to prompt them: their replay isn't shown again.
    quiet: Mutex<HashSet<String>>,
    /// Most recent model alias/name sent on each session (for sub-agent badges & guard telemetry).
    session_models: Mutex<HashMap<String, String>>,
    /// Most recent user prompt text per session (for scanner & decision judge context).
    session_tasks: Mutex<HashMap<String, String>>,
    /// Agent text streamed during each session's current turn, to spot a usage limit the
    /// harness reported as a reply instead of an error; `None` once it grew too long for that.
    turn_text: Mutex<HashMap<String, Option<String>>>,
    /// Per-session working directory override when a thread runs in a linked Git worktree.
    session_cwds: Mutex<HashMap<String, String>>,
    /// Available models advertised by this ACP server (populated from `session/new`, `session/load`,
    /// or `config_option_update`).
    available_models: Mutex<(Vec<AcpModelOption>, Option<String>)>,
    /// Selectable reasoning/thinking `configOptions` entry advertised by this ACP server, if any.
    reasoning_config: Mutex<Option<superviser_core::model_families::AcpReasoningConfig>>,
    /// True when the ACP server advertised `agentCapabilities.mcpCapabilities.http == true`.
    mcp_http_supported: AtomicBool,
    /// First-class sub-agent tracker shared with the app.
    subagents: Arc<SubagentTracker>,
    /// The project's main folder and its others, where the harness sees them.
    cwd: String,
    folders: Vec<String>,
    alive: AtomicBool,
    /// Set once `child.wait()` has reaped the process, preventing stale PID escalation kills.
    reaped: Arc<AtomicBool>,
    /// Child process group id while running, `0` once reaped.
    pid: AtomicU32,
    /// The VM it runs in (`container` and the VM's name), stopped with it.
    vm: Option<(PathBuf, String)>,
}

impl Engines {
    fn gate(&self, key: &EngineKey) -> Arc<tokio::sync::Mutex<()>> {
        self.starting
            .lock()
            .unwrap()
            .entry(key.clone())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    /// True if at least one alive engine is currently running for `backend`.
    pub fn any_running_for(&self, backend: AcpBackend) -> bool {
        self.state
            .lock()
            .unwrap()
            .running
            .iter()
            .any(|((b, _, _), e)| *b == backend && e.alive.load(Ordering::SeqCst))
    }

    /// True if at least one alive external subscription ACP engine is currently running.
    pub fn any_subscription_running(&self) -> bool {
        self.state
            .lock()
            .unwrap()
            .running
            .iter()
            .any(|((b, _, _), e)| b.is_subscription() && e.alive.load(Ordering::SeqCst))
    }

    /// True if an active ACP engine for `(backend, project_id)` currently has an in-flight prompt
    /// on `session_id`.
    pub fn is_session_busy(&self, project_id: &str, backend: AcpBackend, session_id: &str) -> bool {
        let engines: Vec<Arc<Engine>> = {
            let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state
                .running
                .iter()
                .filter(|((b, p, _), e)| {
                    *b == backend && p == project_id && e.alive.load(Ordering::SeqCst)
                })
                .map(|(_, e)| e.clone())
                .collect()
        };
        engines.iter().any(|e| e.is_busy(session_id))
    }

    /// Cached `(models, current_model_id)` discovered from any running engine for `backend`.
    pub fn cached_models(
        &self,
        backend: AcpBackend,
        project: Option<&str>,
    ) -> (Vec<AcpModelOption>, Option<String>) {
        let state = self.state.lock().unwrap();
        let running = &state.running;
        if let Some(pid) = project {
            for ((b, p, _), eng) in running.iter() {
                if *b == backend && p == pid && eng.alive.load(Ordering::SeqCst) {
                    let res = eng.available_models();
                    if !res.0.is_empty() {
                        return res;
                    }
                }
            }
        }
        for ((b, _, _), eng) in running.iter() {
            if *b == backend && eng.alive.load(Ordering::SeqCst) {
                let res = eng.available_models();
                if !res.0.is_empty() {
                    return res;
                }
            }
        }
        (Vec::new(), None)
    }

    /// Cached reasoning `configOptions` entry discovered from any running engine for `backend`.
    pub fn cached_reasoning_config(
        &self,
        backend: AcpBackend,
        project: Option<&str>,
    ) -> Option<superviser_core::model_families::AcpReasoningConfig> {
        let state = self.state.lock().unwrap();
        let running = &state.running;
        if let Some(pid) = project {
            for ((b, p, _), eng) in running.iter() {
                if *b == backend
                    && p == pid
                    && eng.alive.load(Ordering::SeqCst)
                    && let Some(cfg) = eng.reasoning_config()
                {
                    return Some(cfg);
                }
            }
        }
        for ((b, _, _), eng) in running.iter() {
            if *b == backend
                && eng.alive.load(Ordering::SeqCst)
                && let Some(cfg) = eng.reasoning_config()
            {
                return Some(cfg);
            }
        }
        None
    }

    /// The OpenCode ACP engine for `project`, started (or restarted when settings changed) as needed.
    pub async fn get(&self, app: &Arc<App>, project: &Project) -> anyhow::Result<Arc<Engine>> {
        self.get_for_root(app, project, AcpBackend::OpenCode, None).await
    }

    /// The ACP engine for `(backend, project)`, started (or restarted when its fingerprint changed
    /// and it's idle) as needed.
    pub async fn get_for(
        &self,
        app: &Arc<App>,
        project: &Project,
        backend: AcpBackend,
    ) -> anyhow::Result<Arc<Engine>> {
        self.get_for_root(app, project, backend, None).await
    }

    /// The ACP engine for `(backend, project)` scoped to `session_id`'s linked Git worktree when
    /// one is attached (giving macOS Seatbelt OpenCode sessions their own per-worktree profile).
    pub async fn get_for_session(
        &self,
        app: &Arc<App>,
        project: &Project,
        backend: AcpBackend,
        session_id: Option<&str>,
    ) -> anyhow::Result<Arc<Engine>> {
        let wt_path = session_id
            .and_then(|sid| app.chat_worktree(&project.id, sid))
            .map(|w| w.path)
            .filter(|p| p.is_dir());
        self.get_for_root(app, project, backend, wt_path.as_deref())
            .await
    }

    /// The ACP engine for `(backend, project)` optionally rooted in a linked Git worktree
    /// `worktree_root`. Enforces `app.is_subscription_provider_enabled` before starting any
    /// subscription CLI, and uses dedicated per-worktree Seatbelt profiles for macOS Sandbox
    /// OpenCode engines.
    pub async fn get_for_root(
        &self,
        app: &Arc<App>,
        project: &Project,
        backend: AcpBackend,
        worktree_root: Option<&Path>,
    ) -> anyhow::Result<Arc<Engine>> {
        if let Some(provider) = backend.subscription_provider()
            && !app.is_subscription_provider_enabled(provider)
        {
            bail!(
                "{} subscription provider is disabled in Settings.",
                provider.label()
            );
        }
        let wt_override = effective_seatbelt_worktree_root(project, backend, worktree_root);
        let launch = Launch::new_for_root(app, project, backend, wt_override.as_deref())?;
        let key: EngineKey = (backend, project.id.clone(), wt_override);
        if let Some(engine) = self.state.lock().unwrap().running.get(&key).cloned()
            && engine.alive.load(Ordering::SeqCst)
            && (engine.fingerprint == launch.fingerprint || !engine.busy.lock().unwrap().is_empty())
        {
            return Ok(engine);
        }
        let gate = self.gate(&key);
        let _guard = gate.lock().await;
        // Re-check after acquiring this project/worktree's startup gate.
        let (old, start_gen) = {
            let mut state = self.state.lock().unwrap();
            if let Some(engine) = state.running.get(&key).cloned()
                && engine.alive.load(Ordering::SeqCst)
                && (engine.fingerprint == launch.fingerprint
                    || !engine.busy.lock().unwrap().is_empty())
            {
                return Ok(engine);
            }
            let old = state.running.remove(&key);
            let generation = state.generation(&key);
            (old, generation)
        };
        if let Some(old) = old
            && let Some(vm_stop) = old.stop()
        {
            // Wait for the old VM with the same name to finish stopping before starting the replacement.
            let _ = tokio::task::spawn_blocking(move || vm_stop.join()).await;
        }
        let engine = Engine::start(app, project, backend, launch).await?;
        let invalidated = {
            let mut state = self.state.lock().unwrap();
            if state.generation(&key) != start_gen || app.project(&project.id).is_none() {
                true
            } else {
                state.running.insert(key, engine.clone());
                false
            }
        };
        if invalidated {
            if let Some(vm_stop) = engine.stop() {
                let _ = tokio::task::spawn_blocking(move || vm_stop.join()).await;
            }
            bail!(
                "{} engine startup for `{}` was cancelled before completion",
                backend.label(),
                project.name
            );
        }
        if backend.is_subscription() {
            // Start the local d3-mini judge if enabled globally or for any project.
            let app_judge = app.clone();
            tokio::spawn(async move {
                app_judge.sync_judge().await;
            });
        }
        Ok(engine)
    }

    /// The OpenCode engine for `project` if one runs.
    pub async fn running(&self, project: &str) -> Option<Arc<Engine>> {
        self.running_for(AcpBackend::OpenCode, project).await
    }

    /// The engine for `(backend, project)` if one runs (preferring the main checkout engine).
    pub async fn running_for(&self, backend: AcpBackend, project: &str) -> Option<Arc<Engine>> {
        let state = self.state.lock().unwrap();
        state
            .running
            .get(&(backend, project.to_string(), None))
            .filter(|e| e.alive.load(Ordering::SeqCst))
            .cloned()
            .or_else(|| {
                state
                    .running
                    .iter()
                    .find(|((b, p, _), e)| {
                        *b == backend && p == project && e.alive.load(Ordering::SeqCst)
                    })
                    .map(|(_, e)| e.clone())
            })
    }

    /// The running engine owning `session_id` (falling back to the worktree-specific engine or
    /// main checkout engine for `(backend, project)`).
    pub async fn running_for_session(
        &self,
        app: &App,
        backend: AcpBackend,
        project: &str,
        session_id: Option<&str>,
    ) -> Option<Arc<Engine>> {
        // Resolve & canonicalize any session worktree path *before* taking `self.state`
        // so we never hold the engine registry mutex across a filesystem syscall or
        // nest `App::chat_worktrees` inside `Engines::state`.
        let worktree_canonical = session_id
            .and_then(|sid| app.chat_worktree(project, sid))
            .map(|wt| std::fs::canonicalize(&wt.path).unwrap_or(wt.path));

        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(sid) = session_id {
            if let Some((_, eng)) = state.running.iter().find(|((b, p, _), e)| {
                *b == backend
                    && p == project
                    && e.alive.load(Ordering::SeqCst)
                    && (e.busy.lock().unwrap_or_else(|e| e.into_inner()).contains_key(sid)
                        || e.open.lock().unwrap_or_else(|e| e.into_inner()).contains(sid))
            }) {
                return Some(eng.clone());
            }
            if let Some(canonical) = worktree_canonical
                && let Some(eng) = state
                    .running
                    .get(&(backend, project.to_string(), Some(canonical)))
                    .filter(|e| e.alive.load(Ordering::SeqCst))
            {
                return Some(eng.clone());
            }
        }
        state
            .running
            .get(&(backend, project.to_string(), None))
            .filter(|e| e.alive.load(Ordering::SeqCst))
            .cloned()
            .or_else(|| {
                state
                    .running
                    .iter()
                    .find(|((b, p, _), e)| {
                        *b == backend && p == project && e.alive.load(Ordering::SeqCst)
                    })
                    .map(|(_, e)| e.clone())
            })
    }

    /// The running engine holding pending permission request `request_id`.
    pub async fn running_for_ask(
        &self,
        backend: AcpBackend,
        project: &str,
        request_id: &str,
    ) -> Option<Arc<Engine>> {
        let state = self.state.lock().unwrap();
        state
            .running
            .iter()
            .find(|((b, p, _), e)| {
                *b == backend
                    && p == project
                    && e.alive.load(Ordering::SeqCst)
                    && e.asks.lock().unwrap().contains_key(request_id)
            })
            .map(|(_, e)| e.clone())
            .or_else(|| {
                state
                    .running
                    .get(&(backend, project.to_string(), None))
                    .filter(|e| e.alive.load(Ordering::SeqCst))
                    .cloned()
            })
    }

    /// Every session currently busy across all running engines, mapped to when the turn started.
    pub fn all_busy(&self) -> HashMap<String, Instant> {
        let engines: Vec<Arc<Engine>> = self
            .state
            .lock()
            .unwrap()
            .running
            .values()
            .filter(|e| e.alive.load(Ordering::SeqCst))
            .cloned()
            .collect();
        let mut out = HashMap::new();
        for eng in engines {
            for (sid, since) in eng.busy.lock().unwrap().iter() {
                out.insert(sid.clone(), *since);
            }
        }
        out
    }

    /// Every session currently busy for one ACP backend and project, mapped to when the turn started.
    pub fn busy_for(&self, backend: AcpBackend, project: &str) -> HashMap<String, Instant> {
        let engines: Vec<Arc<Engine>> = self
            .state
            .lock()
            .unwrap()
            .running
            .iter()
            .filter(|((b, p, _), e)| *b == backend && p == project && e.alive.load(Ordering::SeqCst))
            .map(|(_, e)| e.clone())
            .collect();
        let mut out = HashMap::new();
        for eng in engines {
            for (sid, since) in eng.busy.lock().unwrap().iter() {
                out.insert(sid.clone(), *since);
            }
        }
        out
    }

    /// Every session currently busy for one ACP backend, mapped to when the turn started.
    pub fn all_busy_for(&self, backend: AcpBackend) -> HashMap<String, Instant> {
        let engines: Vec<Arc<Engine>> = self
            .state
            .lock()
            .unwrap()
            .running
            .iter()
            .filter(|((b, _, _), e)| *b == backend && e.alive.load(Ordering::SeqCst))
            .map(|(_, e)| e.clone())
            .collect();
        let mut out = HashMap::new();
        for eng in engines {
            for (sid, since) in eng.busy.lock().unwrap().iter() {
                out.insert(sid.clone(), *since);
            }
        }
        out
    }

    /// Lists saved OpenCode sessions across multiple projects.
    pub async fn sessions_for_projects(
        &self,
        app: &Arc<App>,
        projects: &[Project],
        active_project: Option<&str>,
    ) -> Vec<(String, Result<Value, String>)> {
        self.sessions_for_projects_with(app, AcpBackend::OpenCode, projects, active_project)
            .await
    }

    /// Lists saved sessions across multiple projects for `backend`.
    pub async fn sessions_for_projects_with(
        &self,
        app: &Arc<App>,
        backend: AcpBackend,
        projects: &[Project],
        active_project: Option<&str>,
    ) -> Vec<(String, Result<Value, String>)> {
        if backend.is_subscription() {
            let mut shared: Option<Arc<Engine>> = {
                let state = self.state.lock().unwrap();
                let running = &state.running;
                active_project
                    .and_then(|id| running.get(&(backend, id.to_string(), None)))
                    .filter(|e| e.alive.load(Ordering::SeqCst))
                    .cloned()
                    .or_else(|| {
                        running
                            .iter()
                            .find(|((b, _, _), e)| *b == backend && e.alive.load(Ordering::SeqCst))
                            .map(|(_, e)| e.clone())
                    })
            };
            if shared.is_none() {
                let first_proj = active_project
                    .and_then(|id| projects.iter().find(|p| p.id == id))
                    .or_else(|| projects.first());
                if let Some(proj) = first_proj {
                    match self.get_for(app, proj, backend).await {
                        Ok(eng) => shared = Some(eng),
                        Err(e) => {
                            return vec![(proj.id.clone(), Err(format!("{e:#}")))];
                        }
                    }
                }
            }
            let Some(eng) = shared else {
                return Vec::new();
            };
            if backend == AcpBackend::OpenCodeGo {
                // OpenCode filters `session/list` by `cwd` natively; query main + persisted worktrees concurrently.
                use futures_util::stream::{self, StreamExt};
                let queries: Vec<(String, Vec<String>)> = projects
                    .iter()
                    .map(|proj| (proj.id.clone(), collect_project_session_cwds(app, proj)))
                    .collect();
                let results = stream::iter(queries)
                    .map(|(proj_id, cwds)| {
                        let eng = eng.clone();
                        async move {
                            let res = query_sessions_across_cwds(&eng, &cwds, || {
                                self.stop_backend(backend);
                            })
                            .await;
                            (proj_id, res)
                        }
                    })
                    .buffer_unordered(8)
                    .collect::<Vec<_>>()
                    .await;
                return results;
            }
            // Subscription ACP harnesses (Antigravity, Claude, Codex): query once and route each
            // session to its matching project by persisted worktree session ID / `cwd` (including
            // both `project.main()` and linked Git worktree paths).
            let worktrees: Vec<(String, String, PathBuf)> = app
                .all_chat_worktrees()
                .into_iter()
                .map(|(pid, sid, wt)| (pid, sid, wt.path))
                .collect();
            return match eng.sessions_all().await {
                Ok(raw) => group_sessions_by_project_with_fallback(
                    projects,
                    &raw,
                    active_project,
                    &worktrees,
                ),
                Err(e) => {
                    let msg = format!("{e:#}");
                    if is_method_not_supported_error(&msg) {
                        return projects
                            .iter()
                            .map(|p| (p.id.clone(), Ok(Value::Array(Vec::new()))))
                            .collect();
                    }
                    if is_auth_required_error(&msg) {
                        self.stop_backend(backend);
                    }
                    let err_proj = active_project
                        .and_then(|id| projects.iter().find(|p| p.id == id))
                        .or_else(|| projects.first())
                        .map(|p| p.id.clone())
                        .unwrap_or_default();
                    vec![(err_proj, Err(msg))]
                }
            };
        }

        // Local ACP backends (`OpenCode`, `Entropy`): pick one macOS-sandbox engine for `backend`
        // to share `session/list` queries against that backend's session store.
        let mut shared_macos: Option<Arc<Engine>> = {
            let state = self.state.lock().unwrap();
            let running = &state.running;
            projects
                .iter()
                .filter(|p| p.isolation == Isolation::MacosSandbox)
                .find_map(|p| {
                    running
                        .get(&(backend, p.id.clone(), None))
                        .filter(|e| e.alive.load(Ordering::SeqCst))
                        .cloned()
                        .or_else(|| {
                            running
                                .iter()
                                .find(|((b, pid, _), e)| {
                                    *b == backend
                                        && pid == &p.id
                                        && e.alive.load(Ordering::SeqCst)
                                })
                                .map(|(_, e)| e.clone())
                        })
                })
        };
        if shared_macos.is_none() {
            let host_proj = active_project
                .and_then(|id| {
                    projects
                        .iter()
                        .find(|p| p.id == id && p.isolation == Isolation::MacosSandbox)
                })
                .or_else(|| {
                    projects
                        .iter()
                        .find(|p| p.isolation == Isolation::MacosSandbox)
                });
            if let Some(proj) = host_proj {
                shared_macos = self.get_for(app, proj, backend).await.ok();
            }
        }

        use futures_util::stream::{self, StreamExt};
        let mut macos_queries: Vec<(Project, Vec<String>)> = Vec::new();
        let mut vm_projects: Vec<&Project> = Vec::new();
        for proj in projects {
            match proj.isolation {
                Isolation::MacosSandbox => {
                    macos_queries.push((proj.clone(), collect_project_session_cwds(app, proj)));
                }
                Isolation::LinuxVm => {
                    if backend != AcpBackend::Entropy {
                        vm_projects.push(proj);
                    }
                }
            }
        }
        let shared_ref = &shared_macos;
        let mut results: Vec<(String, Result<Value, String>)> = stream::iter(macos_queries)
            .map(|(proj, cwds)| async move {
                let res = if let Some(eng) = shared_ref {
                    match query_sessions_across_cwds(eng, &cwds, || {}).await {
                        Ok(val) => Ok(val),
                        Err(_) => match self.get_for(app, &proj, backend).await {
                            Ok(own) => query_sessions_across_cwds(&own, &cwds, || {}).await,
                            Err(e) => Err(format!("{e:#}")),
                        },
                    }
                } else {
                    match self.get_for(app, &proj, backend).await {
                        Ok(own) => query_sessions_across_cwds(&own, &cwds, || {}).await,
                        Err(e) => Err(format!("{e:#}")),
                    }
                };
                (proj.id, res)
            })
            .buffer_unordered(8)
            .collect()
            .await;

        for proj in vm_projects {
            let is_active = active_project == Some(proj.id.as_str());
            if let Some(eng) = self.running_for(backend, &proj.id).await {
                let res = eng.sessions().await.map_err(|e| format!("{e:#}"));
                results.push((proj.id.clone(), res));
            } else if is_active {
                let res = match self.get_for(app, proj, backend).await {
                    Ok(eng) => eng.sessions().await.map_err(|e| format!("{e:#}")),
                    Err(e) => Err(format!("{e:#}")),
                };
                results.push((proj.id.clone(), res));
            }
        }
        results
    }

    /// Stops all ACP engines (main and per-worktree) for `project` (e.g. when the project is deleted).
    pub fn stop(&self, project: &str) {
        let mut to_stop = Vec::new();
        {
            let mut state = self.state.lock().unwrap();
            let keys: Vec<EngineKey> = state
                .running
                .keys()
                .filter(|(_, p, _)| p == project)
                .cloned()
                .collect();
            for key in keys {
                let generation = state.key_gens.entry(key.clone()).or_insert(0);
                *generation = generation.wrapping_add(1);
                if let Some(engine) = state.running.remove(&key) {
                    to_stop.push(engine);
                }
            }
            for &backend in AcpBackend::ALL {
                let main_key = (backend, project.to_string(), None);
                let generation = state.key_gens.entry(main_key).or_insert(0);
                *generation = generation.wrapping_add(1);
            }
        }
        // Only prune idle startup gates that no in-flight `get_for` holds, so concurrent
        // startups for the same key still serialize on the same gate.
        {
            let mut starting = self.starting.lock().unwrap();
            starting.retain(|(_, p, _), g| p != project || Arc::strong_count(g) > 1);
        }
        for engine in to_stop {
            let _ = engine.stop();
        }
    }

    /// Stops every engine for `backend` (e.g. after re-authenticating Antigravity).
    pub fn stop_backend(&self, backend: AcpBackend) {
        let to_stop: Vec<Arc<Engine>> = {
            let mut state = self.state.lock().unwrap();
            let generation = state.backend_gens.entry(backend).or_insert(0);
            *generation = generation.wrapping_add(1);
            let keys: Vec<EngineKey> = state
                .running
                .keys()
                .filter(|(b, _, _)| *b == backend)
                .cloned()
                .collect();
            keys.into_iter()
                .filter_map(|key| state.running.remove(&key))
                .collect()
        };
        {
            let mut starting = self.starting.lock().unwrap();
            starting.retain(|(b, _, _), g| *b != backend || Arc::strong_count(g) > 1);
        }
        for engine in to_stop {
            let _ = engine.stop();
        }
    }

    /// Stops only idle engines for `backend` (leaving any engine with an active turn running so
    /// background updates never abort in-flight chats).
    pub fn stop_idle_backend(&self, backend: AcpBackend) {
        let to_stop: Vec<Arc<Engine>> = {
            let mut state = self.state.lock().unwrap();
            let keys: Vec<EngineKey> = state
                .running
                .iter()
                .filter(|((b, _, _), e)| *b == backend && !e.any_busy())
                .map(|(k, _)| k.clone())
                .collect();
            keys.into_iter()
                .filter_map(|key| state.running.remove(&key))
                .collect()
        };
        for engine in to_stop {
            let _ = engine.stop();
        }
    }

    /// Running harness processes, for the low-memory alert.
    pub fn processes(&self) -> Vec<EngineProcess> {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state
            .running
            .values()
            .filter_map(|e| {
                let pid = e.pid.load(Ordering::Acquire);
                (pid != 0 && e.alive.load(Ordering::Acquire)).then(|| EngineProcess {
                    engine_id: e.engine_id,
                    backend: e.backend,
                    project: e.project.clone(),
                    pid,
                    busy: e.any_busy(),
                })
            })
            .collect()
    }

    /// Stops one engine (and any turn it is running), by [`EngineProcess::engine_id`]. The next
    /// message in one of its chats starts it again. Returns whether it was running.
    pub fn stop_engine(&self, engine_id: u64) -> bool {
        let engine = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let Some(key) = state
                .running
                .iter()
                .find(|(_, e)| e.engine_id == engine_id)
                .map(|(k, _)| k.clone())
            else {
                return false;
            };
            let generation = state.key_gens.entry(key.clone()).or_insert(0);
            *generation = generation.wrapping_add(1);
            state.running.remove(&key)
        };
        if let Some(engine) = engine {
            let _ = engine.stop();
        }
        true
    }

    /// Removes a dead/exited engine entry matching `engine_id` so stale entries don't linger.
    pub(crate) fn prune_dead_engine(&self, engine_id: u64) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.running.retain(|_, e| e.engine_id != engine_id);
    }

    /// Stops every engine (when the app quits), waiting for their VMs to stop.
    pub fn stop_all(&self) {
        let engines: Vec<Arc<Engine>> = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.global_gen = state.global_gen.wrapping_add(1);
            state.running.drain().map(|(_, e)| e).collect()
        };
        let stopping: Vec<_> = engines.into_iter().filter_map(|engine| engine.stop()).collect();
        for vm in stopping {
            let _ = vm.join();
        }
    }

    /// Async-safe wrapper around [`Self::stop_all`] that awaits VM shutdown off Tokio workers.
    pub async fn stop_all_async(&self) {
        let engines: Vec<Arc<Engine>> = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.global_gen = state.global_gen.wrapping_add(1);
            state.running.drain().map(|(_, e)| e).collect()
        };
        let stopping: Vec<_> = engines.into_iter().filter_map(|engine| engine.stop()).collect();
        if !stopping.is_empty() {
            let _ = tokio::task::spawn_blocking(move || {
                for vm in stopping {
                    let _ = vm.join();
                }
            })
            .await;
        }
    }
}

/// Computes the per-worktree Seatbelt root when an OpenCode macOS-sandbox session runs inside a
/// linked Git worktree (distinct from `project.main()`).
fn effective_seatbelt_worktree_root(
    project: &Project,
    backend: AcpBackend,
    worktree_root: Option<&Path>,
) -> Option<PathBuf> {
    if !matches!(backend, AcpBackend::OpenCode | AcpBackend::Entropy)
        || project.isolation != Isolation::MacosSandbox
    {
        return None;
    }
    let wt = worktree_root?;
    if !wt.is_dir() {
        return None;
    }
    let canonical_wt = std::fs::canonicalize(wt).unwrap_or_else(|_| wt.to_path_buf());
    let canonical_main =
        std::fs::canonicalize(project.main()).unwrap_or_else(|_| project.main().to_path_buf());
    (canonical_wt != canonical_main).then_some(canonical_wt)
}

/// Deterministic Seatbelt profile stem for an OpenCode ACP engine:
/// `acp-<project_id>` for the main checkout, or `acp-<project_id>-wt-<hash>` for a linked worktree.
fn acp_seatbelt_profile_stem(project_id: &str, worktree_root: Option<&Path>) -> String {
    match worktree_root {
        None => format!("acp-{project_id}"),
        Some(wt) => {
            let hash = sandbox::stem(project_id, wt);
            format!("acp-{project_id}-wt-{hash}")
        }
    }
}

/// Builds the CLI arguments passed to the out-of-band `entropy --acp` sidecar, mapping project
/// approval, network, and tool-group settings (`edits`, `commands`, `subagents`, `web`).
fn build_entropy_sidecar_args(
    project: &Project,
    chats_dir: &Path,
    main_dir: &Path,
) -> Vec<std::ffi::OsString> {
    let approvals_arg = match project.approvals {
        Approvals::Never => "never",
        Approvals::Commands => "commands",
        Approvals::Everything => "everything",
    };
    let sandbox_arg = match project.network {
        Network::LocalOnly => "workspace",
        Network::Internet => "workspace-net",
    };
    let mut args = vec![
        "--acp".into(),
        "--chats-dir".into(),
        chats_dir.as_os_str().to_os_string(),
        "--approvals".into(),
        approvals_arg.into(),
        "--sandbox".into(),
        sandbox_arg.into(),
    ];
    if !project.allows("edits") {
        args.push("--no-edits".into());
    }
    if !project.allows("commands") {
        args.push("--no-bash".into());
    }
    if !project.allows("subagents") {
        args.push("--no-subagents".into());
    }
    if project.network == Network::Internet && project.allows("web") {
        args.push("--web-fetch".into());
    }
    args.push("--".into());
    args.push(main_dir.as_os_str().to_os_string());
    args
}

/// Collects all unique `cwd` strings to query for `proj`'s saved ACP sessions: its canonical main
/// folder plus every persisted linked worktree path in `chat_worktrees`.
fn collect_project_session_cwds(app: &App, proj: &Project) -> Vec<String> {
    let mut cwds = Vec::new();
    let main_cwd = std::fs::canonicalize(proj.main())
        .unwrap_or_else(|_| proj.main().to_path_buf())
        .display()
        .to_string();
    cwds.push(main_cwd);
    for (_, wt) in app.project_chat_worktrees(&proj.id) {
        let canonical = std::fs::canonicalize(&wt.path)
            .unwrap_or_else(|_| wt.path.clone())
            .display()
            .to_string();
        if !cwds.contains(&canonical) {
            cwds.push(canonical);
        }
        let raw = wt.path.display().to_string();
        if !cwds.contains(&raw) {
            cwds.push(raw);
        }
    }
    cwds
}

/// Merges multiple ACP `session/list` JSON arrays, deduplicating by `sessionId`.
fn merge_session_lists(lists: Vec<Value>) -> Value {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for list in lists {
        for item in list.as_array().into_iter().flatten() {
            let Some(sid) = item["sessionId"].as_str() else {
                continue;
            };
            if seen.insert(sid.to_string()) {
                out.push(item.clone());
            }
        }
    }
    Value::Array(out)
}

async fn query_sessions_across_cwds(
    eng: &Engine,
    cwds: &[String],
    on_auth_required: impl FnOnce(),
) -> Result<Value, String> {
    let mut lists = Vec::with_capacity(cwds.len());
    let mut auth_cb = Some(on_auth_required);
    for (idx, cwd) in cwds.iter().enumerate() {
        match eng.sessions_for_cwd(cwd).await {
            Ok(raw) => lists.push(raw),
            Err(e) => {
                let msg = format!("{e:#}");
                if is_method_not_supported_error(&msg) {
                    return Ok(Value::Array(Vec::new()));
                }
                if is_auth_required_error(&msg) {
                    if let Some(cb) = auth_cb.take() {
                        cb();
                    }
                    return Err(msg);
                }
                if idx == 0 {
                    return Err(msg);
                }
            }
        }
    }
    Ok(merge_session_lists(lists))
}

/// How to start an ACP server for a project. Cheap to make: what takes time happens in [`Launch::command`].
struct Launch {
    backend: AcpBackend,
    /// OpenCode's `OPENCODE_CONFIG_CONTENT` (unused for Antigravity).
    config: Value,
    fingerprint: String,
    main: PathBuf,
    related: Vec<Folder>,
    /// Per-worktree Seatbelt root override when OpenCode runs in a linked Git worktree.
    worktree_root: Option<PathBuf>,
}

impl Launch {
    fn new_for_root(
        app: &App,
        project: &Project,
        backend: AcpBackend,
        worktree_root: Option<&Path>,
    ) -> anyhow::Result<Self> {
        let effective_main = worktree_root.unwrap_or_else(|| project.main());
        let main = std::fs::canonicalize(effective_main)
            .with_context(|| format!("{} is gone", effective_main.display()))?;
        let related: Vec<Folder> = project
            .related()
            .iter()
            .filter_map(|f| Some(Folder { path: std::fs::canonicalize(&f.path).ok()?, writable: f.writable }))
            .collect();
        let wt_root_owned = worktree_root.map(|_| main.clone());

        match backend {
            AcpBackend::Antigravity | AcpBackend::Claude | AcpBackend::Codex => {
                let provider = backend.subscription_provider().expect("subscription provider");
                let cmd = providers::acp_command(provider);
                let (disable_telemetry, egress_enabled, _, _, _) = app.harness_privacy_settings();
                let egress_url = app.egress_proxy_url();
                let fingerprint = json!({
                    "backend": provider.id(),
                    "isolation": project.isolation,
                    "main": main,
                    "related": related,
                    "blocked_programs": project.blocked_programs,
                    "hidden_paths": project.hidden_paths,
                    "write_protected_paths": project.write_protected_paths,
                    "allow_common_dirs": project.allow_common_dirs,
                    "disable_telemetry": disable_telemetry,
                    "egress_enabled": egress_enabled,
                    "egress_url": egress_url,
                    "command": cmd.as_ref().map(|c| (&c.program, &c.args)),
                })
                .to_string();
                Ok(Self {
                    backend,
                    config: Value::Null,
                    fingerprint,
                    main,
                    related,
                    worktree_root: None,
                })
            }
            AcpBackend::OpenCodeGo => {
                // Scope OpenCode strictly to the `opencode-go` subscription provider and require
                // ACP permission prompts on every mutating/external tool so Model 2 supervision
                // evaluates every call through `superviser-guard`, `superviser-scan`, and judge.
                let mut config = project.opencode_config(&opencode::mcp_servers());
                if let Some(obj) = config.as_object_mut() {
                    obj.insert("enabled_providers".into(), json!(["opencode-go"]));
                    let perm = obj
                        .entry("permission")
                        .or_insert_with(|| json!({}))
                        .as_object_mut();
                    if let Some(perm) = perm {
                        for key in [
                            "*",
                            "bash",
                            "edit",
                            "webfetch",
                            "websearch",
                            "codesearch",
                            "task",
                            "external_directory",
                        ] {
                            if perm.get(key).and_then(Value::as_str) != Some("deny") {
                                perm.insert(key.into(), json!("ask"));
                            }
                        }
                    }
                }
                let binary = opencode::binary();
                let (disable_telemetry, egress_enabled, _, _, _) = app.harness_privacy_settings();
                let egress_url = app.egress_proxy_url();
                let fingerprint = json!({
                    "backend": "opencode-go",
                    "project": project,
                    "config": config,
                    "disable_telemetry": disable_telemetry,
                    "egress_enabled": egress_enabled,
                    "egress_url": egress_url,
                    "binary": binary,
                })
                .to_string();
                Ok(Self {
                    backend,
                    config,
                    fingerprint,
                    main,
                    related,
                    worktree_root: None,
                })
            }
            AcpBackend::Entropy => {
                let guard = app.guard_url().context("the guard is not running")?;
                let api_key = secrets::project_api_key(&app.paths, &project.id)?;
                let sidecar = entropy_runtime::resolve_entropy_sidecar(Some(&app.paths)).context(
                    "No updated Entropy sidecar is installed; use the built-in embedded Entropy harness or check for updates in Settings.",
                )?;
                let base_url = format!("{}{}/v1", guard.trim_end_matches("/v1"), project.guard_path());
                let config = json!({
                    "base_url": base_url,
                    "binary": sidecar.path,
                    "version": sidecar.version,
                });
                let fingerprint = json!({
                    "backend": "entropy",
                    "project": project,
                    "main": main,
                    "config": config,
                    "key": api_key,
                })
                .to_string();
                Ok(Self {
                    backend,
                    config,
                    fingerprint,
                    main,
                    related,
                    worktree_root: wt_root_owned,
                })
            }
            AcpBackend::OpenCode => {
                let guard = app.guard_url().context("the guard is not running")?;
                let api_key = secrets::project_api_key(&app.paths, &project.id)?;
                let models = app
                    .installed()
                    .into_iter()
                    .filter_map(|m| {
                        Some(opencode::SetupModel {
                            context: app.fit_for_model_id(&m.id, &m.model)?.context,
                            alias: m.alias,
                            name: m.model.name,
                        })
                    })
                    .collect();
                let setup = match project.isolation {
                    Isolation::MacosSandbox => opencode::Setup {
                        base_url: format!("{}{}/v1", guard.trim_end_matches("/v1"), project.guard_path()),
                        api_key_file: app.paths.project_api_key(&project.id),
                        models,
                        default_model: None,
                    },
                    Isolation::LinuxVm => container::provider_setup(&project.guard_path(), models, None),
                };
                let mut config = project.opencode_config(&opencode::mcp_servers());
                // Always prompt the host for host-privileged MCP mutations even under
                // `Approvals::Never` because sandboxed OpenCode is not a trusted host client and
                // host-side `mcp_caps` enforces explicit user approval.
                if let Some(perm) = config
                    .as_object_mut()
                    .and_then(|obj| {
                        obj.entry("permission")
                            .or_insert_with(|| json!({}))
                            .as_object_mut()
                    })
                {
                    for key in [
                        "superviser-pr_pr_push_fix",
                        "superviser-pr_pr_merge",
                        "pr_push_fix",
                        "pr_merge",
                        "superviser-threads_thread_message",
                        "superviser-threads_thread_create",
                        "superviser-threads_machine_delegate",
                        "superviser-threads_machine_task_apply",
                        "machine_delegate",
                        "machine_task_apply",
                        "thread_message",
                        "thread_create",
                        "superviser-automations_automation_create",
                        "superviser-automations_automation_update",
                        "superviser-automations_automation_delete",
                        "superviser-automations_automation_run_now",
                        "automation_create",
                        "automation_update",
                        "automation_delete",
                        "automation_run_now",
                        "superviser-host-build_mac_compiler",
                        "mac_compiler",
                        "superviser-host-build_windows_compiler",
                        "windows_compiler",
                    ] {
                        perm.insert(key.into(), json!("ask"));
                    }
                }
                if let (Some(config), Value::Object(ours)) = (config.as_object_mut(), opencode::only_ours(&setup)) {
                    config.extend(ours);
                }
                let loaded = app.loaded_models();
                if loaded.len() >= 2
                    && let Some((lightest, _)) = loaded.iter().min_by_key(|(m, _)| m.model.quant.size)
                {
                    config["small_model"] = json!(format!("{}/{}", opencode::PROVIDER_ID, lightest.alias));
                }
                let binary = opencode::binary();
                let fingerprint = json!({
                    "backend": "opencode",
                    "project": project,
                    "main": main,
                    "config": config,
                    "binary": binary,
                    "key": api_key
                })
                .to_string();
                Ok(Self {
                    backend,
                    config,
                    fingerprint,
                    main,
                    related,
                    worktree_root: wt_root_owned,
                })
            }
        }
    }

    /// Whether this launch runs inside a Linux VM container (`OpenCode` or containerized
    /// subscription harnesses `Claude`, `Codex`, `OpenCodeGo` when Apple `container` is available).
    fn uses_linux_vm(&self, project: &Project) -> bool {
        if project.isolation != Isolation::LinuxVm {
            return false;
        }
        match self.backend {
            AcpBackend::OpenCode => true,
            other => {
                other
                    .subscription_provider()
                    .is_some_and(container::ExternalHarnessVm::supports)
                    && sandbox::backend(Isolation::LinuxVm).available().is_ok()
            }
        }
    }

    /// Where the harness sees the main folder, and the others.
    fn folders(&self, project: &Project) -> (String, Vec<String>) {
        if self.uses_linux_vm(project) {
            container::vm_paths(&self.related)
        } else {
            (
                self.main.display().to_string(),
                self.related.iter().map(|f| f.path.display().to_string()).collect(),
            )
        }
    }

    /// Builds the OS command to start the ACP server (and optional VM handle).
    async fn command(
        &self,
        app: &Arc<App>,
        project: &Project,
    ) -> anyhow::Result<(std::process::Command, Option<(PathBuf, String)>)> {
        std::fs::create_dir_all(app.paths.logs())?;
        let log = {
            let mut opts = std::fs::OpenOptions::new();
            opts.create(true).append(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt as _;
                opts.mode(0o600);
            }
            opts.open(app.paths.logs().join(self.backend.log_file_name()))?
        };
        let (mut command, vm) = match self.backend {
            AcpBackend::Antigravity
            | AcpBackend::Claude
            | AcpBackend::Codex
            | AcpBackend::OpenCodeGo => {
                let provider = self
                    .backend
                    .subscription_provider()
                    .expect("subscription provider");
                let (disable_telemetry, _egress_enabled, _, _, alert_binary_drift) =
                    app.harness_privacy_settings();
                // Ensure the host zero-MITM CONNECT egress proxy is running when enabled.
                app.start_egress_proxy().await;
                let egress_url = app.egress_proxy_url();

                if self.uses_linux_vm(project) {
                    // Run the external subscription harness inside a hardened Apple `container`
                    // Linux VM (`--read-only`, `--cap-drop ALL`, `--network superviser-local`,
                    // `--no-dns`, `superviser-git-guard`, isolated per-provider auth dir, and
                    // zero-MITM host CONNECT egress proxy via `egress.sock`).
                    let paths = app.paths.clone();
                    let main = self.main.clone();
                    let related = self.related.clone();
                    let hidden = project.hidden_paths.clone();
                    let protected = project.write_protected_paths.clone();
                    let oc_cfg = (!self.config.is_null()).then(|| self.config.clone());
                    let stem = sandbox::stem(&project.id, &main);
                    let vm = tokio::task::spawn_blocking(move || {
                        container::ExternalHarnessVm::new(
                            &paths,
                            provider,
                            &main,
                            &related,
                            &hidden,
                            &protected,
                            oc_cfg.as_ref(),
                            disable_telemetry,
                            &stem,
                        )
                    })
                    .await??;
                    let vm = Arc::new(vm);
                    let vm_for_check = vm.clone();
                    let has_image =
                        tokio::task::spawn_blocking(move || vm_for_check.has_image()).await?;
                    if !has_image {
                        let text = format!(
                            "Building the isolated Linux harness environment for {} (one-time setup, a few minutes)…",
                            provider.label()
                        );
                        app.bus.emit(AppEvent::Acp(AcpEvent::Starting {
                            project: project.id.clone(),
                            text,
                        }));
                        let status = tokio::process::Command::from(vm.build_command())
                            .stdout(log.try_clone()?)
                            .stderr(log.try_clone()?)
                            .kill_on_drop(true)
                            .status()
                            .await?;
                        anyhow::ensure!(
                            status.success(),
                            "Building the Linux harness environment failed; see {}.",
                            self.backend.log_file_name()
                        );
                    }
                    let name = vm.name();
                    let container_bin = vm.container.clone();
                    let vm_for_cmd = vm.clone();
                    let cmd =
                        tokio::task::spawn_blocking(move || vm_for_cmd.acp_command()).await?;
                    (cmd, Some((container_bin, name)))
                } else {
                    // Model 1.5: wrap the macOS host subscription harness inside a hardened
                    // Seatbelt profile (`$HOME` read-allowlist, `process-info*` restriction,
                    // `env_clear()` allowlist, single-provider auth carve-out, privacy opt-out
                    // flags, SHA-256 binary drift check, and zero-MITM CONNECT egress proxy).
                    let mut spec = providers::acp_command(provider).with_context(|| {
                        if providers::cli_binary(provider).is_some() {
                            provider.adapter_missing_hint().to_string()
                        } else {
                            provider.install_hint().to_string()
                        }
                    })?;
                    if alert_binary_drift {
                        let bin_to_hash = providers::cli_binary(provider)
                            .unwrap_or_else(|| spec.program.clone());
                        if let Some(drift) = providers::check_and_record_binary_digest(
                            &app.paths,
                            provider,
                            &bin_to_hash,
                        ) {
                            let prev_short = &drift.previous_sha256[..12.min(drift.previous_sha256.len())];
                            let cur_short = &drift.current_sha256[..12.min(drift.current_sha256.len())];
                            tracing::warn!(
                                provider = provider.id(),
                                binary = %drift.binary_path.display(),
                                prev = prev_short,
                                current = cur_short,
                                "external harness binary SHA-256 changed since last run"
                            );
                            app.record_security_alert(
                                superviser_guard::Verdict::Suspicious,
                                "harness-integrity",
                                format!("{} binary changed ({})", provider.label(), drift.binary_path.display()),
                                format!(
                                    "SHA-256 changed from {prev_short}… to {cur_short}… (auto-update or host modification)"
                                ),
                                Some(project.name.clone()),
                                provider.id(),
                            );
                        }
                    }

                    let use_seatbelt =
                        cfg!(target_os = "macos") && Path::new("/usr/bin/sandbox-exec").exists();
                    if use_seatbelt && providers::npx_adapter_package(&spec).is_some() {
                        // The sandbox keeps npm's npx cache read-only, so a newly pinned adapter
                        // must be installed (or a half-finished install repaired) out here first,
                        // and then runs directly rather than through `npx`.
                        if providers::npx_adapter_needs_install(&spec) {
                            app.bus.emit(AppEvent::Acp(AcpEvent::Starting {
                                project: project.id.clone(),
                                text: format!(
                                    "Downloading the {} adapter (one-time, a few hundred MB; this can take several minutes)…",
                                    provider.label()
                                ),
                            }));
                        }
                        let npx_spec = spec.clone();
                        spec = tokio::task::spawn_blocking(move || {
                            providers::prepare_npx_adapter(&npx_spec)
                        })
                        .await??;
                    }
                    let mut cmd = if use_seatbelt {
                        let stem = format!(
                            "sub-{}-{}",
                            provider.id(),
                            sandbox::stem(&project.id, &self.main)
                        );
                        let rw_paths = providers::provider_seatbelt_rw_paths(provider);
                        let allow_keychain = providers::provider_requires_keychain(provider);
                        let profile = seatbelt::write_subscription_harness_profile(
                            &app.paths,
                            &self.main,
                            &self.related,
                            project.network,
                            &project.blocked_programs,
                            seatbelt::ProjectPathRules {
                                hidden: &project.hidden_paths,
                                write_protected: &project.write_protected_paths,
                            },
                            project.allow_common_dirs,
                            &rw_paths,
                            allow_keychain,
                            &stem,
                        )?;
                        let mut c = std::process::Command::new("/usr/bin/sandbox-exec");
                        c.arg("-f").arg(&profile).arg(&spec.program).args(&spec.args);
                        c
                    } else {
                        let mut c = std::process::Command::new(&spec.program);
                        c.args(&spec.args);
                        c
                    };
                    if self.backend == AcpBackend::Antigravity {
                        for rel in &self.related {
                            cmd.arg("--add-dir").arg(&rel.path);
                        }
                    }
                    cmd.current_dir(&self.main);
                    providers::sanitize_command_env_with_options(
                        provider,
                        &mut cmd,
                        disable_telemetry,
                        use_seatbelt,
                    );
                    if self.backend == AcpBackend::OpenCodeGo && !self.config.is_null() {
                        cmd.env("OPENCODE_CONFIG_CONTENT", self.config.to_string());
                    }
                    if let Some(ref proxy_url) = egress_url {
                        providers::apply_egress_proxy_env(&mut cmd, proxy_url);
                    }
                    (cmd, None)
                }
            }
            AcpBackend::Entropy => {
                if project.isolation == Isolation::LinuxVm {
                    bail!(
                        "Updated Entropy sidecar is not supported with Linux VM isolation; use the built-in embedded Entropy harness or switch this project to macOS Sandbox isolation."
                    );
                }
                let sidecar = entropy_runtime::resolve_entropy_sidecar(Some(&app.paths)).context(
                    "No updated Entropy sidecar is installed; check for updates in Settings → Models.",
                )?;
                let guard = app.guard_url().context("the guard is not running")?;
                let api_key = secrets::project_api_key(&app.paths, &project.id)?;
                let base_url = format!("{}{}/v1", guard.trim_end_matches("/v1"), project.guard_path());
                let mut cmd = std::process::Command::new(&sidecar.path);
                cmd.args(build_entropy_sidecar_args(
                    project,
                    &app.paths.data.join("chats"),
                    &self.main,
                ))
                .current_dir(&self.main);
                // Clear ambient `ENTROPY_*` overrides so host shell vars cannot hijack model,
                // endpoint, or profile selection in the sidecar process.
                for var in [
                    "ENTROPY_BASE_URL",
                    "ENTROPY_API_KEY",
                    "ENTROPY_MODEL",
                    "ENTROPY_CONTEXT_WINDOW",
                    "ENTROPY_THINK",
                    "ENTROPY_PROFILE",
                    "ENTROPY_PROVIDER",
                ] {
                    cmd.env_remove(var);
                }
                cmd.env("ENTROPY_BASE_URL", base_url)
                    .env("ENTROPY_API_KEY", api_key);
                (cmd, None)
            }
            AcpBackend::OpenCode => match project.isolation {
                Isolation::MacosSandbox => {
                    let binary = opencode::binary()
                        .context("OpenCode isn't bundled with this build and isn't installed")?;
                    let profile_stem =
                        acp_seatbelt_profile_stem(&project.id, self.worktree_root.as_deref());
                    let _ = secrets::project_api_key(&app.paths, &project.id)?;
                    let scoped_key = app.paths.project_api_key(&project.id);
                    let profile = seatbelt::write_project_profile_with_path_rules(
                        &app.paths,
                        &self.main,
                        &self.related,
                        project.network,
                        &project.blocked_programs,
                        seatbelt::ProjectPathRules {
                            hidden: &project.hidden_paths,
                            write_protected: &project.write_protected_paths,
                        },
                        project.allow_common_dirs,
                        &[],
                        seatbelt::GuardKeyAccess::Scoped(&scoped_key),
                        &profile_stem,
                    )?;
                    let mut command = seatbelt::sandboxed(&profile, &self.main, &binary, &["acp"]);
                    command.env("OPENCODE_CONFIG_CONTENT", self.config.to_string());
                    (command, None)
                }
                Isolation::LinuxVm => {
                    let guard = app.guard_url().context("the guard is not running")?;
                    let (paths, owned, config, main, related) = (
                        app.paths.clone(),
                        project.clone(),
                        self.config.clone(),
                        self.main.clone(),
                        self.related.clone(),
                    );
                    let vm = tokio::task::spawn_blocking(move || -> anyhow::Result<Vm> {
                        let project = owned;
                        let backend = sandbox::backend(Isolation::LinuxVm);
                        backend
                            .available()
                            .map_err(|why| anyhow::anyhow!("The Linux VM isn't available: {why}"))?;
                        backend
                            .suits(&main)
                            .map_err(|why| anyhow::anyhow!("The Linux VM doesn't suit this project: {why}"))?;
                        let (guard_socket, guard_path) = (paths.guard_socket(), project.guard_path());
                        let request = sandbox::Request {
                            paths: &paths,
                            project: &main,
                            related: &related,
                            network: project.network,
                            guard_socket: &guard_socket,
                            model: None,
                            guard_url: &guard,
                            guard_path: &guard_path,
                            opencode: &config,
                            blocked_programs: &project.blocked_programs,
                            hidden_paths: &project.hidden_paths,
                            write_protected_paths: &project.write_protected_paths,
                            allow_common_dirs: project.allow_common_dirs,
                            harness: sandbox::ExternalHarness::OpenCode,
                        };
                        Vm::new(&request, &sandbox::stem(&project.id, &main), Use::Chat)
                    })
                    .await??;
                    let vm = Arc::new(vm);
                    let vm_for_check = vm.clone();
                    let has_image = tokio::task::spawn_blocking(move || vm_for_check.has_image()).await?;
                    if !has_image {
                        let text = "Building the Linux environment. This happens once and takes a few minutes…".to_string();
                        app.bus.emit(AppEvent::Acp(AcpEvent::Starting {
                            project: project.id.clone(),
                            text,
                        }));
                        let status = tokio::process::Command::from(vm.build_command())
                            .stdout(log.try_clone()?)
                            .stderr(log.try_clone()?)
                            .kill_on_drop(true)
                            .status()
                            .await?;
                        anyhow::ensure!(
                            status.success(),
                            "Building the Linux environment failed; see the opencode-acp log."
                        );
                    }
                    let name = vm.name(Use::Chat);
                    let container = vm.container.clone();
                    let vm_for_cmd = vm.clone();
                    let cmd = tokio::task::spawn_blocking(move || {
                        vm_for_cmd.command(Use::Chat, &["opencode", "acp"])
                    })
                    .await?;
                    (cmd, Some((container, name)))
                }
            },
        };
        // Its own process group, so stopping it stops the shells it started.
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(&mut command, 0);
        command.stderr(log);
        Ok((command, vm))
    }
}

/// Drops and terminates a half-started ACP engine (and its Linux VM, if any) if
/// `Engine::start` is cancelled/dropped while awaiting `initialize`.
struct EngineStartGuard(Option<Arc<Engine>>);

impl Drop for EngineStartGuard {
    fn drop(&mut self) {
        if let Some(engine) = self.0.take() {
            let _ = engine.stop();
        }
    }
}

impl Engine {
    async fn start(
        app: &Arc<App>,
        project: &Project,
        backend: AcpBackend,
        launch: Launch,
    ) -> anyhow::Result<Arc<Self>> {
        let label = backend.label();
        let (command, vm) = launch.command(app, project).await?;
        let (cwd, folders) = launch.folders(project);
        let mut child = tokio::process::Command::from(command)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .with_context(|| format!("couldn't start {label}"))?;
        let stdin = child.stdin.take().expect("piped");
        let stdout = child.stdout.take().expect("piped");
        let engine = Arc::new(Self {
            engine_id: NEXT_ENGINE_ID.fetch_add(1, Ordering::Relaxed),
            backend,
            project: project.id.clone(),
            app: Some(Arc::downgrade(app)),
            open: Mutex::new(HashSet::new()),
            quiet: Mutex::new(HashSet::new()),
            session_models: Mutex::new(HashMap::new()),
            session_tasks: Mutex::new(HashMap::new()),
            session_cwds: Mutex::new(HashMap::new()),
            turn_text: Mutex::new(HashMap::new()),
            available_models: Mutex::new((Vec::new(), None)),
            reasoning_config: Mutex::new(None),
            mcp_http_supported: AtomicBool::new(false),
            subagents: app.subagents.clone(),
            cwd,
            folders,
            fingerprint: launch.fingerprint,
            stdin: tokio::sync::Mutex::new(stdin),
            next_id: AtomicU64::new(1),
            pending: Mutex::new(PendingRequests::default()),
            asks: Mutex::new(HashMap::new()),
            busy: Mutex::new(HashMap::new()),
            session_gens: Mutex::new(HashMap::new()),
            alive: AtomicBool::new(true),
            reaped: Arc::new(AtomicBool::new(false)),
            pid: AtomicU32::new(child.id().unwrap_or(0)),
            vm,
        });
        let reader = engine.clone();
        let bus = app.bus.clone();
        let log_name = backend.log_file_name();
        tokio::spawn(async move {
            const MAX_ACP_LINE_BYTES: usize = 16 << 20;
            let mut reader_buf = BufReader::new(stdout);
            let mut raw_line = Vec::new();
            loop {
                raw_line.clear();
                let read_res = {
                    use tokio::io::AsyncReadExt;
                    (&mut reader_buf)
                        .take(MAX_ACP_LINE_BYTES as u64 + 1)
                        .read_until(b'\n', &mut raw_line)
                        .await
                };
                match read_res {
                    Ok(0) => break,
                    Ok(_) => {
                        if raw_line.len() > MAX_ACP_LINE_BYTES {
                            tracing::warn!(
                                "{label} acp: oversized stdout frame (>{MAX_ACP_LINE_BYTES} bytes); terminating subprocess"
                            );
                            let _ = reader.stop();
                            let _ = child.start_kill();
                            break;
                        }
                        while matches!(raw_line.last(), Some(b'\n' | b'\r')) {
                            raw_line.pop();
                        }
                        let line = String::from_utf8_lossy(&raw_line);
                        match serde_json::from_str::<Value>(&line) {
                            Ok(message) => reader.receive(&bus, message).await,
                            Err(_) => tracing::debug!("{label} acp: {line}"),
                        }
                    }
                    Err(e) => {
                        tracing::warn!("{label} acp stdout read error: {e}");
                        let _ = reader.stop();
                        let _ = child.start_kill();
                        break;
                    }
                }
            }
            reader.alive.store(false, Ordering::SeqCst);
            if let Some(app) = reader.app.as_ref().and_then(Weak::upgrade) {
                app.mcp_caps.revoke_engine(reader.engine_id);
                app.engines.prune_dead_engine(reader.engine_id);
            }
            if reader.vm.is_some() {
                let _ = reader.stop();
            }
            // Mark closed under the lock before draining so no concurrent `request()` can insert
            // a waiter after drain and hang forever.
            let drained = {
                let mut pending = reader.pending.lock().unwrap();
                pending.closed = true;
                std::mem::take(&mut pending.waiters)
            };
            for (_, waiting) in drained {
                let _ = waiting.send(Err(RpcError::local(format!("{label} stopped; see {log_name}"))));
            }
            reader.asks.lock().unwrap().clear();
            let _ = child.wait().await;
            reader.reaped.store(true, Ordering::SeqCst);
            reader.pid.store(0, Ordering::SeqCst);
        });
        let mut start_guard = EngineStartGuard(Some(engine.clone()));
        let init = json!({
            "protocolVersion": PROTOCOL_VERSION,
            "clientCapabilities": {},
            "clientInfo": { "name": "Agent Superviser", "version": env!("CARGO_PKG_VERSION") },
        });
        let init_result = match engine
            .request("initialize", init, Some(REQUEST_TIMEOUT))
            .await
            .with_context(|| format!("{label} didn't start"))
        {
            Ok(res) => res,
            Err(e) => {
                start_guard.0 = None;
                if let Some(vm_stop) = engine.stop() {
                    let _ = tokio::task::spawn_blocking(move || vm_stop.join()).await;
                }
                return Err(e);
            }
        };
        let http_mcp = init_result["agentCapabilities"]["mcpCapabilities"]["http"]
            .as_bool()
            .unwrap_or(false);
        engine.mcp_http_supported.store(http_mcp, Ordering::SeqCst);
        start_guard.0 = None;
        Ok(engine)
    }

    pub fn backend(&self) -> AcpBackend {
        self.backend
    }

    pub fn available_models(&self) -> (Vec<AcpModelOption>, Option<String>) {
        self.available_models.lock().unwrap().clone()
    }

    pub fn reasoning_config(&self) -> Option<superviser_core::model_families::AcpReasoningConfig> {
        self.reasoning_config.lock().unwrap().clone()
    }

    fn record_models(&self, bus: Option<&EventBus>, value: &Value) {
        let (models, current) = extract_models_from_response(value);
        let reasoning = extract_reasoning_from_response(value);
        if models.is_empty() && current.is_none() && reasoning.is_none() {
            return;
        }
        let mut slot = self.available_models.lock().unwrap();
        let next_models = if models.is_empty() {
            slot.0.clone()
        } else {
            models
        };
        let next_current = current.or_else(|| slot.1.clone());
        let mut changed = slot.0 != next_models || slot.1 != next_current;
        *slot = (next_models.clone(), next_current.clone());
        drop(slot);

        let next_reasoning = {
            let mut rslot = self.reasoning_config.lock().unwrap();
            if let Some(rcfg) = reasoning
                && rslot.as_ref() != Some(&rcfg)
            {
                *rslot = Some(rcfg);
                changed = true;
            }
            rslot.clone()
        };

        if changed && let Some(bus) = bus {
            bus.emit(AppEvent::Acp(AcpEvent::ModelsUpdated {
                backend: self.backend,
                project: self.project.clone(),
                models: next_models,
                current: next_current,
                reasoning_config: next_reasoning,
            }));
        }
    }

    /// Stops the harness process, revokes its host MCP capability tokens, and stops its VM in
    /// the background (join to wait for it).
    fn stop(&self) -> Option<std::thread::JoinHandle<()>> {
        self.alive.store(false, Ordering::SeqCst);
        let label = self.backend.label();
        let drained = {
            let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
            pending.closed = true;
            std::mem::take(&mut pending.waiters)
        };
        for (_, waiting) in drained {
            let _ = waiting.send(Err(RpcError::local(format!("{label} stopped"))));
        }
        self.asks.lock().unwrap_or_else(|e| e.into_inner()).clear();
        if let Some(app) = self.app.as_ref().and_then(Weak::upgrade) {
            app.mcp_caps.revoke_engine(self.engine_id);
        }
        let pid = self.pid.swap(0, Ordering::SeqCst);
        if pid != 0 {
            #[cfg(unix)]
            {
                use superviser_core::runtime::{SIGKILL, SIGTERM, signal_group};
                signal_group(pid, SIGTERM);
                // Escalate to SIGKILL asynchronously if any process in the child process group
                // ignores SIGTERM. Checking `kill -0 -<pid>` checks the whole process group (not
                // just the group leader, which may exit cleanly while grandchildren stay alive);
                // POSIX guarantees `pid` is not recycled as a PGID while any member remains.
                std::thread::spawn(move || {
                    let deadline = Instant::now() + Duration::from_millis(1500);
                    let group_alive = || signal_group(pid, 0);
                    while Instant::now() < deadline {
                        if !group_alive() {
                            return;
                        }
                        std::thread::sleep(Duration::from_millis(50));
                    }
                    if group_alive() {
                        signal_group(pid, SIGKILL);
                    }
                });
            }
        }
        let (container, name) = self.vm.clone()?;
        Some(std::thread::spawn(move || container::stop(&container, &name)))
    }

    async fn send(&self, message: Value) -> anyhow::Result<()> {
        let mut stdin = self.stdin.lock().await;
        stdin
            .write_all(format!("{message}\n").as_bytes())
            .await
            .with_context(|| format!("{} stopped", self.backend.label()))?;
        stdin.flush().await?;
        Ok(())
    }

    /// Sends a request only if `(session, turn_gen)` is still current while holding the `stdin`
    /// lock, serializing `session/prompt` against `Engine::cancel`'s `session_gens` bump and
    /// `session/cancel` write. Returns `Ok(None)` without writing to stdin if the turn was
    /// already cancelled.
    async fn request_if_turn_current(
        &self,
        session: &str,
        turn_gen: u64,
        method: &str,
        params: Value,
        timeout: Option<Duration>,
    ) -> anyhow::Result<Option<Value>> {
        let label = self.backend.label();
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = oneshot::channel();
        {
            let mut stdin = self.stdin.lock().await;
            if !self.is_session_turn_current(session, turn_gen) {
                return Ok(None);
            }
            {
                let mut pending = self.pending.lock().unwrap();
                if pending.closed || !self.alive.load(Ordering::SeqCst) {
                    bail!("{label} stopped");
                }
                pending.waiters.insert(id, tx);
            }
            let message = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
            if let Err(e) = async {
                stdin
                    .write_all(format!("{message}\n").as_bytes())
                    .await
                    .with_context(|| format!("{label} stopped"))?;
                stdin.flush().await?;
                Ok::<(), anyhow::Error>(())
            }
            .await
            {
                self.pending.lock().unwrap().waiters.remove(&id);
                return Err(e);
            }
        }
        let answer = match timeout {
            Some(limit) => match tokio::time::timeout(limit, rx).await {
                Ok(answer) => answer,
                Err(_) => {
                    self.pending.lock().unwrap().waiters.remove(&id);
                    bail!("{label} didn't answer {method} in time");
                }
            },
            None => rx.await,
        };
        match answer.map_err(|_| anyhow::anyhow!("{label} stopped"))? {
            Ok(val) => Ok(Some(val)),
            Err(e) => {
                if self.backend.is_subscription() && is_auth_required_error(&e.message) {
                    self.alive.store(false, Ordering::SeqCst);
                    if let Some(app) = self.app.as_ref().and_then(Weak::upgrade) {
                        app.engines.stop_backend(self.backend);
                    }
                }
                Err(anyhow::Error::new(e))
            }
        }
    }

    /// Sends a request and waits for its result (at most `timeout`, when given).
    async fn request(&self, method: &str, params: Value, timeout: Option<Duration>) -> anyhow::Result<Value> {
        let label = self.backend.label();
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = oneshot::channel();
        {
            let mut pending = self.pending.lock().unwrap();
            if pending.closed || !self.alive.load(Ordering::SeqCst) {
                bail!("{label} stopped");
            }
            pending.waiters.insert(id, tx);
        }
        if let Err(e) = self.send(json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })).await {
            self.pending.lock().unwrap().waiters.remove(&id);
            return Err(e);
        }
        let answer = match timeout {
            Some(limit) => match tokio::time::timeout(limit, rx).await {
                Ok(answer) => answer,
                Err(_) => {
                    self.pending.lock().unwrap().waiters.remove(&id);
                    bail!("{label} didn't answer {method} in time");
                }
            },
            None => rx.await,
        };
        match answer.map_err(|_| anyhow::anyhow!("{label} stopped"))? {
            Ok(val) => Ok(val),
            Err(e) => {
                if self.backend.is_subscription() && is_auth_required_error(&e.message) {
                    // Never keep an unauthenticated subscription harness process cached: once the
                    // user finishes signing in, the next call should start a fresh process.
                    self.alive.store(false, Ordering::SeqCst);
                    if let Some(app) = self.app.as_ref().and_then(Weak::upgrade) {
                        app.engines.stop_backend(self.backend);
                    }
                }
                Err(anyhow::Error::new(e))
            }
        }
    }

    #[allow(dead_code)]
    async fn notify(&self, method: &str, params: Value) -> anyhow::Result<()> {
        self.send(json!({ "jsonrpc": "2.0", "method": method, "params": params })).await
    }

    async fn receive(self: &Arc<Self>, bus: &EventBus, message: Value) {
        let method = message["method"].as_str().map(str::to_string);
        match (method.as_deref(), message.get("id")) {
            // A response to one of our requests.
            (None, Some(id)) => {
                if let Some(waiting) = id.as_u64().and_then(|id| self.pending.lock().unwrap().waiters.remove(&id)) {
                    let result = match message.get("error").filter(|e| !e.is_null()) {
                        Some(error) => Err(RpcError::from_response(error)),
                        None => Ok(message.get("result").cloned().unwrap_or(Value::Null)),
                    };
                    let _ = waiting.send(result);
                }
            }
            (Some("session/update"), None) => {
                let params = &message["params"];
                let session = params["sessionId"].as_str().unwrap_or("");
                let update = &params["update"];
                if update["sessionUpdate"].as_str() == Some("config_option_update") {
                    self.record_models(Some(bus), update);
                }
                // Drop quiet replay chunks before updating the transcript mirror or UI so
                // `ensure_open` replays never duplicate prior assistant turns.
                if self.quiet.lock().unwrap_or_else(|e| e.into_inner()).contains(session) {
                    return;
                }
                if self.backend.is_subscription()
                    && update["sessionUpdate"].as_str() == Some("agent_message_chunk")
                    && let Some(chunk) = update["content"]["text"].as_str()
                    && let Some(slot) = self
                        .turn_text
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .get_mut(session)
                    && let Some(buf) = slot
                {
                    buf.push_str(chunk);
                    if buf.len() > LIMIT_NOTICE_MAX_BYTES {
                        *slot = None;
                    }
                }
                if update["sessionUpdate"].as_str() == Some("agent_message_chunk")
                    && let Some(chunk) = update["content"]["text"].as_str()
                    && !chunk.is_empty()
                    && let Some(app) = self.app.as_ref().and_then(Weak::upgrade)
                {
                    app.threads.record_acp_turn(
                        &self.project,
                        session,
                        self.backend.key(),
                        "assistant",
                        chunk,
                    );
                }
                let default_model = self.session_models.lock().unwrap().get(session).cloned();
                self.subagents.ingest_acp_update(
                    &self.project,
                    session,
                    update,
                    default_model,
                    bus,
                );
                bus.emit(AppEvent::Acp(AcpEvent::Update {
                    project: self.project.clone(),
                    session: session.into(),
                    update: update.clone(),
                }));
            }
            (Some("session/request_permission"), Some(id)) => {
                let params = message["params"].clone();
                let id = id.clone();
                if self.backend.is_subscription()
                    && let Some(app) = self.app.as_ref().and_then(Weak::upgrade)
                {
                    // Capture `turn_gen` synchronously before spawning so a concurrent `cancel()`
                    // cannot race ahead of the spawned task and bump `session_gens` first.
                    // Resolve sub-agent child sessions to their parent session so delegated tool
                    // calls inherit the active turn's generation, busy state, model, and user task.
                    let session = params["sessionId"].as_str().unwrap_or("");
                    let root_session = self.root_session_id(session);
                    let turn_gen = self
                        .session_gens
                        .lock()
                        .unwrap()
                        .get(&root_session)
                        .copied()
                        .unwrap_or(0);
                    let engine = self.clone();
                    let bus = bus.clone();
                    // Run guard/scanner/judge asynchronously so the stdout reader never stalls.
                    tokio::spawn(async move {
                        engine
                            .supervise_permission(&app, &bus, id, params, turn_gen)
                            .await;
                    });
                    return;
                }
                self.prompt_user_permission(bus, id, &params);
            }
            // We offer no file system or terminal of our own: the harness handles those itself.
            // Spawn the reply so the stdout reader never blocks on `self.stdin.lock().await`
            // (preventing bidirectional stdout/stdin pipe deadlocks on large prompt writes).
            (Some(method), Some(id)) => {
                let error = json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": { "code": -32601, "message": format!("{method} isn't supported") }
                });
                let engine = self.clone();
                tokio::spawn(async move {
                    let _ = engine.send(error).await;
                });
            }
            _ => {}
        }
    }

    /// Maps a sub-agent child session id back to its parent session id when tracked, so
    /// permission supervision, turn generation checks, and cancellation apply uniformly.
    fn root_session_id(&self, session: &str) -> String {
        self.app
            .as_ref()
            .and_then(Weak::upgrade)
            .and_then(|app| app.subagents.parent_session_for_child(&self.project, session))
            .unwrap_or_else(|| session.to_string())
    }

    fn prompt_user_permission(&self, bus: &EventBus, id: Value, params: &Value) {
        let _ = self.prompt_user_permission_checked(bus, id, params, None);
    }

    /// Inserts the permission request into `self.asks` and emits `AcpEvent::Permission`.
    /// When `expected_gen` is `Some`, checks generation + busy state under `session_gens -> asks`
    /// lock order (matching `cancel`) so a cancelled turn can never emit a ghost prompt.
    fn prompt_user_permission_checked(
        &self,
        bus: &EventBus,
        id: Value,
        params: &Value,
        expected_gen: Option<u64>,
    ) -> bool {
        let request = format!("{}-{}-{}", self.project, self.engine_id, id);
        let raw_session = params["sessionId"].as_str().unwrap_or("");
        let session = self.root_session_id(raw_session);
        let app_for_target = self.app.as_ref().and_then(Weak::upgrade);
        let mcp_approval =
            extract_mcp_approval_target(&params["toolCall"], &self.project, app_for_target.as_deref());
        let allow_option_ids = extract_allow_option_ids(&params["options"]);
        let pending_ask = PendingAsk {
            id,
            session: session.clone(),
            mcp_approval,
            allow_option_ids,
        };
        if let Some(want_gen) = expected_gen {
            let gens = self.session_gens.lock().unwrap();
            let current = gens.get(&session).copied().unwrap_or(0);
            if !self.alive.load(Ordering::SeqCst)
                || current != want_gen
                || !self.busy.lock().unwrap().contains_key(&session)
            {
                return false;
            }
            self.asks.lock().unwrap().insert(request.clone(), pending_ask);
            drop(gens);
        } else {
            self.asks.lock().unwrap().insert(request.clone(), pending_ask);
        }
        bus.emit(AppEvent::Acp(AcpEvent::Permission {
            project: self.project.clone(),
            session,
            request,
            tool_call: params["toolCall"].clone(),
            options: params["options"].clone(),
        }));
        true
    }

    /// Model 2 protocol-level supervision for external subscription harnesses (Antigravity):
    /// 1. Evaluates the tool call with `superviser-guard` (self-protection, unseen hosts, project
    ///    rules, `superviser-scan`, optional `d3-mini` judge) + records it to the Safety feed.
    /// 2. Evaluates Entropy's `ApprovalRules` (built-in dangerous shell patterns + project
    ///    `approvals` & `allowed_commands`).
    /// 3. Automatically rejects blocked calls, auto-allows approved calls, or forwards remaining
    ///    requests to the user in Chat.
    fn is_session_turn_current(&self, session: &str, expected_gen: u64) -> bool {
        if !self.alive.load(Ordering::SeqCst) {
            return false;
        }
        let current_gen = self
            .session_gens
            .lock()
            .unwrap()
            .get(session)
            .copied()
            .unwrap_or(0);
        current_gen == expected_gen && self.busy.lock().unwrap().contains_key(session)
    }

    async fn supervise_permission(
        &self,
        app: &Arc<App>,
        bus: &EventBus,
        id: Value,
        params: Value,
        turn_gen: u64,
    ) {
        let raw_session = params["sessionId"].as_str().unwrap_or("");
        let session = self.root_session_id(raw_session);
        let tool_call = &params["toolCall"];
        let options = &params["options"];
        let tool_call_id = tool_call["toolCallId"].as_str().unwrap_or("").to_string();

        let Some(mut project) = app.project(&self.project) else {
            // Fail closed if the project was deleted mid-turn.
            self.send_permission_reject(id, options).await;
            return;
        };
        // If this ACP session runs inside a linked Git worktree, grant writable containment to
        // the worktree folder and downgrade the main checkout to read-only (matching Seatbelt).
        if let Some(wt) = app.chat_worktree(&self.project, &session)
            && wt.path.is_dir()
        {
            if let Some(main_folder) = project.folders.first_mut() {
                main_folder.writable = false;
            }
            project.folders.insert(
                0,
                Folder {
                    path: wt.path,
                    writable: true,
                },
            );
        }

        let fallback_model = self
            .backend
            .subscription_provider()
            .map(|p| p.id().to_string())
            .unwrap_or_else(|| "external".to_string());
        let model_label = self
            .session_models
            .lock()
            .unwrap()
            .get(&session)
            .cloned()
            .filter(|m| !m.is_empty())
            .unwrap_or(fallback_model);
        let user_task = self
            .session_tasks
            .lock()
            .unwrap()
            .get(&session)
            .cloned()
            .unwrap_or_default();

        let normalized = normalize_acp_tool_call(tool_call);

        // 1. Guard + SelfProtection + ProjectRules + Scanner + d3-mini Judge.
        let guard_review = app
            .review_external_tool_call(
                &project,
                &model_label,
                &user_task,
                &normalized.canonical_name,
                &normalized.args_json,
            )
            .await;

        // If the turn was cancelled or ended while awaiting the guard/judge review, respond
        // with `cancelled` instead of auto-allowing a tool or emitting a ghost prompt.
        if !self.is_session_turn_current(&session, turn_gen) {
            let _ = self
                .send(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": { "outcome": { "outcome": "cancelled" } }
                }))
                .await;
            return;
        }

        if let Err(notice) = guard_review {
            self.send_permission_reject(id, options).await;
            bus.emit(AppEvent::Acp(AcpEvent::GuardBlocked {
                project: self.project.clone(),
                session,
                tool_call_id,
                notice,
            }));
            return;
        }

        // 2. Built-in dangerous shell denylist + project approvals & command allowlist.
        // Load only trusted global `~/.config/entropy/config.toml` — never repo-local
        // `.entropy/config.toml`, which could disable `default_deny_dangerous` or add `allow_commands`.
        let mut approval_rules = cached_global_entropy_permissions();
        for cmd in &project.allowed_commands {
            if !approval_rules.allow_commands.contains(cmd) {
                approval_rules.allow_commands.push(cmd.clone());
            }
        }
        let policy = match project.approvals {
            Approvals::Commands => ApprovalPolicy::Commands,
            Approvals::Everything => ApprovalPolicy::Everything,
            Approvals::Never => ApprovalPolicy::Never,
        };
        let explicit_tool_name = tool_call["name"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let decision = if explicit_tool_name.is_some()
            && let Some(thread_tool) = strip_superviser_threads_prefix(&normalized.canonical_name)
        {
            let thread_tool_lower = thread_tool.to_ascii_lowercase();
            let parsed_args: Value = serde_json::from_str(&normalized.args_json).unwrap_or_else(|_| json!({}));
            if crate::threads::thread_tool_needs_approval(
                app,
                &self.project,
                &session,
                &thread_tool_lower,
                &parsed_args,
                policy,
            ) {
                ApprovalDecision::Ask
            } else {
                ApprovalDecision::Allow
            }
        } else if explicit_tool_name.is_some()
            && let Some(auto_tool) = strip_superviser_automations_prefix(&normalized.canonical_name)
        {
            let auto_tool_lower = auto_tool.to_ascii_lowercase();
            let parsed_args: Value = serde_json::from_str(&normalized.args_json).unwrap_or_else(|_| json!({}));
            if crate::automations::automation_tool_needs_approval(
                app,
                &self.project,
                &auto_tool_lower,
                &parsed_args,
                policy,
            ) {
                ApprovalDecision::Ask
            } else {
                ApprovalDecision::Allow
            }
        } else {
            evaluate_external_permission_with_explicit_name(
                &project,
                &normalized.canonical_name,
                &normalized.args_json,
                approval_rules,
                policy,
                explicit_tool_name.is_some(),
            )
        };
        match decision {
            ApprovalDecision::Deny { reason } => {
                let notice = format!(
                    "[guard] blocked call to `{}`: {reason}",
                    normalized.canonical_name
                );
                app.record_external_block(
                    &project.name,
                    &model_label,
                    &normalized.canonical_name,
                    &normalized.args_json,
                    &reason,
                );
                self.send_permission_reject(id, options).await;
                bus.emit(AppEvent::Acp(AcpEvent::GuardBlocked {
                    project: self.project.clone(),
                    session,
                    tool_call_id,
                    notice,
                }));
            }
            ApprovalDecision::Allow => {
                if !self.is_session_turn_current(&session, turn_gen) {
                    let _ = self
                        .send(json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": { "outcome": { "outcome": "cancelled" } }
                        }))
                        .await;
                    return;
                }
                if let Some(opt_id) = pick_allow_option(options) {
                    // When Model 2 supervision auto-allows a same-project `superviser-threads`
                    // mutating tool (only possible under `Approvals::Never`), record a single-use
                    // non-user host approval grant so `/threads/mcp` stays fail-closed for
                    // unapproved callers.
                    if let Some((mcp_tool, target_proj)) =
                        extract_mcp_approval_target(tool_call, &self.project, Some(app))
                    {
                        app.mcp_caps.record_approval_for_engine(
                            Some(self.engine_id),
                            &self.project,
                            &session,
                            &mcp_tool,
                            target_proj.as_deref(),
                            false,
                        );
                    }
                    let _ = self
                        .send(json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": { "outcome": { "outcome": "selected", "optionId": opt_id } }
                        }))
                        .await;
                } else if !self.prompt_user_permission_checked(bus, id.clone(), &params, Some(turn_gen)) {
                    let _ = self
                        .send(json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": { "outcome": { "outcome": "cancelled" } }
                        }))
                        .await;
                }
            }
            ApprovalDecision::Ask => {
                if !self.prompt_user_permission_checked(bus, id.clone(), &params, Some(turn_gen)) {
                    let _ = self
                        .send(json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": { "outcome": { "outcome": "cancelled" } }
                        }))
                        .await;
                }
            }
        }
    }

    async fn send_permission_reject(&self, id: Value, options: &Value) {
        let outcome = match pick_reject_option(options) {
            Some(opt_id) => json!({ "outcome": "selected", "optionId": opt_id }),
            None => json!({ "outcome": "cancelled" }),
        };
        let _ = self
            .send(json!({ "jsonrpc": "2.0", "id": id, "result": { "outcome": outcome } }))
            .await;
    }

    /// The project's saved sessions, most recent first.
    pub async fn sessions(&self) -> anyhow::Result<Value> {
        self.sessions_for_cwd(&self.cwd).await
    }

    /// Saved sessions for `cwd`, most recent first.
    pub async fn sessions_for_cwd(&self, cwd: &str) -> anyhow::Result<Value> {
        let result = self
            .request("session/list", json!({ "cwd": cwd }), Some(REQUEST_TIMEOUT))
            .await?;
        Ok(result["sessions"].clone())
    }

    /// All saved sessions known to this ACP server (unfiltered by `cwd`).
    pub async fn sessions_all(&self) -> anyhow::Result<Value> {
        let result = self
            .request("session/list", json!({}), Some(REQUEST_TIMEOUT))
            .await?;
        Ok(result["sessions"].clone())
    }

    /// Builds the ACP `mcpServers` list for a session and returns `(mcp_servers, issued_cap_tokens)`.
    ///
    /// Automatically attaches:
    /// - `superviser-knowledge` (read-only offline libraries, authenticated with `local_api_key`),
    /// - `superviser-pr` and `superviser-threads` (authenticated with host-generated, in-memory
    ///   per-engine/per-project capability tokens — NEVER `local_api_key`, and NEVER written to
    ///   disk or sandbox-readable environment variables).
    fn builtin_mcp_servers(&self, session: Option<&str>) -> (Vec<Value>, Vec<String>) {
        if !self.mcp_http_supported.load(Ordering::Relaxed) {
            return (Vec::new(), Vec::new());
        }
        let Some(app) = self.app.as_ref().and_then(Weak::upgrade) else {
            return (Vec::new(), Vec::new());
        };
        let Some(project) = app.project(&self.project) else {
            return (Vec::new(), Vec::new());
        };
        let trusted_host_client = self.backend.is_subscription();
        let mut servers = Vec::new();
        let mut issued_tokens = Vec::new();
        if project.allows("knowledge")
            && app.knowledge.has_active_libraries()
            && let Ok(api_key) = secrets::project_api_key(&app.paths, &project.id)
            && let Some(url) = app.knowledge_mcp_url(Some(&project.id), self.vm.is_some())
        {
            servers.push(json!({
                "type": "http",
                "name": "superviser-knowledge",
                "url": url,
                "headers": [
                    { "name": "Authorization", "value": format!("Bearer {api_key}") }
                ]
            }));
        }
        let has_git_repo = project
            .main()
            .ancestors()
            .any(|p| p.join(".git").exists());
        if project.allows("pr")
            && has_git_repo
            && crate::git::gh_available()
            && let Some(url) = app.pr_mcp_url(
                &project.id,
                Some(self.backend.key()),
                session,
                self.vm.is_some(),
            )
        {
            let (cap_token, is_new) = app.mcp_caps.issue_tracked(
                McpEndpointKind::Pr,
                &project.id,
                self.backend,
                self.engine_id,
                session,
                trusted_host_client,
            );
            servers.push(json!({
                "type": "http",
                "name": "superviser-pr",
                "url": url,
                "headers": [
                    { "name": "Authorization", "value": format!("Bearer {cap_token}") }
                ]
            }));
            if is_new {
                issued_tokens.push(cap_token);
            }
        }
        if let Some(url) = app.threads_mcp_url(
            &project.id,
            Some(self.backend.key()),
            session,
            self.vm.is_some(),
        ) {
            let (cap_token, is_new) = app.mcp_caps.issue_tracked(
                McpEndpointKind::Threads,
                &project.id,
                self.backend,
                self.engine_id,
                session,
                trusted_host_client,
            );
            servers.push(json!({
                "type": "http",
                "name": "superviser-threads",
                "url": url,
                "headers": [
                    { "name": "Authorization", "value": format!("Bearer {cap_token}") }
                ]
            }));
            if is_new {
                issued_tokens.push(cap_token);
            }
        }
        if let Some(url) = app.automations_mcp_url(
            &project.id,
            Some(self.backend.key()),
            session,
            self.vm.is_some(),
        ) {
            let (cap_token, is_new) = app.mcp_caps.issue_tracked(
                McpEndpointKind::Automations,
                &project.id,
                self.backend,
                self.engine_id,
                session,
                trusted_host_client,
            );
            servers.push(json!({
                "type": "http",
                "name": "superviser-automations",
                "url": url,
                "headers": [
                    { "name": "Authorization", "value": format!("Bearer {cap_token}") }
                ]
            }));
            if is_new {
                issued_tokens.push(cap_token);
            }
        }
        if let Some(url) = app.host_build_mcp_url(
            &project.id,
            Some(self.backend.key()),
            session,
            self.vm.is_some(),
        ) {
            let (cap_token, is_new) = app.mcp_caps.issue_tracked(
                McpEndpointKind::HostBuild,
                &project.id,
                self.backend,
                self.engine_id,
                session,
                trusted_host_client,
            );
            servers.push(json!({
                "type": "http",
                "name": "superviser-host-build",
                "url": url,
                "headers": [
                    { "name": "Authorization", "value": format!("Bearer {cap_token}") }
                ]
            }));
            if is_new {
                issued_tokens.push(cap_token);
            }
        }
        (servers, issued_tokens)
    }

    fn effective_cwd_for_session(&self, session: Option<&str>) -> String {
        if let Some(sid) = session {
            if let Some(cwd) = self.session_cwds.lock().unwrap().get(sid).cloned() {
                return cwd;
            }
            if let Some(app) = self.app.as_ref().and_then(Weak::upgrade)
                && let Some(wt) = app.chat_worktree(&self.project, sid)
                && wt.path.is_dir()
            {
                let wt_str = wt.path.display().to_string();
                self.session_cwds
                    .lock()
                    .unwrap()
                    .insert(sid.to_string(), wt_str.clone());
                return wt_str;
            }
        }
        self.cwd.clone()
    }

    /// A new session in the project's folders; returns its id.
    pub async fn new_session(&self) -> anyhow::Result<String> {
        self.new_session_in(None).await
    }

    /// A new session optionally rooted in a linked Git worktree `cwd_override`; returns its id.
    pub async fn new_session_in(&self, cwd_override: Option<&Path>) -> anyhow::Result<String> {
        let (mcp_servers, issued_tokens) = self.builtin_mcp_servers(None);
        let (cwd, mut additional_dirs) = match cwd_override {
            Some(wt_path) => {
                let mut dirs = self.folders.clone();
                if !dirs.iter().any(|d| d == &self.cwd) {
                    dirs.push(self.cwd.clone());
                }
                (wt_path.display().to_string(), dirs)
            }
            None => (self.cwd.clone(), self.folders.clone()),
        };
        additional_dirs.retain(|d| d != &cwd);
        let params = json!({ "cwd": cwd, "mcpServers": mcp_servers, "additionalDirectories": additional_dirs });
        let result = match self.request("session/new", params, Some(REQUEST_TIMEOUT)).await {
            Ok(res) => res,
            Err(err) => {
                if let Some(app) = self.app.as_ref().and_then(Weak::upgrade) {
                    app.mcp_caps.revoke_tokens(&issued_tokens);
                }
                return Err(err);
            }
        };
        let app_opt = self.app.as_ref().and_then(Weak::upgrade);
        let bus = app_opt.as_ref().map(|a| a.bus.clone());
        self.record_models(bus.as_ref(), &result);
        let session = match result["sessionId"]
            .as_str()
            .map(str::to_string)
            .with_context(|| format!("{} didn't name the session", self.backend.label()))
        {
            Ok(s) => s,
            Err(err) => {
                if let Some(app) = &app_opt {
                    app.mcp_caps.revoke_tokens(&issued_tokens);
                }
                return Err(err);
            }
        };
        if let Some(app) = &app_opt {
            for tok in &issued_tokens {
                app.mcp_caps.bind_session(tok, &session);
            }
        }
        if cwd_override.is_some() {
            self.session_cwds.lock().unwrap().insert(session.clone(), cwd);
        }
        self.open.lock().unwrap().insert(session.clone());
        Ok(session)
    }

    /// Opens a saved session; the server replays it as updates.
    pub async fn load_session(&self, session: &str) -> anyhow::Result<()> {
        let (mcp_servers, issued_tokens) = self.builtin_mcp_servers(Some(session));
        let cwd = self.effective_cwd_for_session(Some(session));
        let params = json!({ "sessionId": session, "cwd": cwd, "mcpServers": mcp_servers });
        let result = match self.request("session/load", params, Some(REQUEST_TIMEOUT)).await {
            Ok(res) => res,
            Err(err) => {
                if let Some(app) = self.app.as_ref().and_then(Weak::upgrade) {
                    app.mcp_caps.revoke_tokens(&issued_tokens);
                }
                return Err(err);
            }
        };
        let bus = self.app.as_ref().and_then(Weak::upgrade).map(|a| a.bus.clone());
        self.record_models(bus.as_ref(), &result);
        self.open.lock().unwrap().insert(session.to_string());
        Ok(())
    }

    /// Loads `session` without showing its replay, unless this process has it open already.
    async fn ensure_open(&self, session: &str) -> anyhow::Result<()> {
        struct QuietGuard<'a> {
            quiet: &'a Mutex<HashSet<String>>,
            session: String,
        }
        impl Drop for QuietGuard<'_> {
            fn drop(&mut self) {
                self.quiet.lock().unwrap_or_else(|e| e.into_inner()).remove(&self.session);
            }
        }

        if self.open.lock().unwrap().contains(session) {
            return Ok(());
        }
        self.quiet.lock().unwrap().insert(session.to_string());
        let _quiet_guard = QuietGuard {
            quiet: &self.quiet,
            session: session.to_string(),
        };
        let (mcp_servers, issued_tokens) = self.builtin_mcp_servers(Some(session));
        let cwd = self.effective_cwd_for_session(Some(session));
        let params = json!({ "sessionId": session, "cwd": cwd, "mcpServers": mcp_servers });
        let result = match self.request("session/load", params, Some(REQUEST_TIMEOUT)).await {
            Ok(res) => res,
            Err(err) => {
                if let Some(app) = self.app.as_ref().and_then(Weak::upgrade) {
                    app.mcp_caps.revoke_tokens(&issued_tokens);
                }
                return Err(err);
            }
        };
        drop(_quiet_guard);
        let bus = self.app.as_ref().and_then(Weak::upgrade).map(|a| a.bus.clone());
        self.record_models(bus.as_ref(), &result);
        self.open.lock().unwrap().insert(session.to_string());
        Ok(())
    }

    pub async fn delete_session(&self, session: &str) -> anyhow::Result<()> {
        let rpc_res = self
            .request("session/delete", json!({ "sessionId": session }), Some(REQUEST_TIMEOUT))
            .await;
        if let Err(err) = rpc_res {
            let msg = format!("{err:#}");
            let is_unimplemented = self.backend == AcpBackend::Entropy
                && (msg.contains("-32601") || msg.contains("not implemented"));
            if !is_unimplemented {
                return Err(err);
            }
            // `entropy --acp` does not implement `session/delete`; remove its local JSON transcript
            // directly from `<data>/chats` so deleting sidecar chats succeeds cleanly.
            if let Some(app) = self.app.as_ref().and_then(Weak::upgrade) {
                let cwd = self
                    .session_cwds
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(session)
                    .cloned()
                    .unwrap_or_else(|| self.cwd.clone());
                let store = entropy::ChatStore::in_data_dir(&app.paths.data);
                let _ = store.delete(&entropy::project_id_for_path(Path::new(&cwd)), session);
            }
        }
        self.open.lock().unwrap_or_else(|e| e.into_inner()).remove(session);
        self.session_gens.lock().unwrap_or_else(|e| e.into_inner()).remove(session);
        self.session_models.lock().unwrap_or_else(|e| e.into_inner()).remove(session);
        self.session_tasks.lock().unwrap_or_else(|e| e.into_inner()).remove(session);
        self.session_cwds.lock().unwrap_or_else(|e| e.into_inner()).remove(session);
        self.asks.lock().unwrap_or_else(|e| e.into_inner()).retain(|_, ask| ask.session != session);
        if let Some(app) = self.app.as_ref().and_then(Weak::upgrade) {
            app.mcp_caps.revoke_session(self.engine_id, session);
        }
        Ok(())
    }

    pub fn is_busy(&self, session: &str) -> bool {
        self.busy.lock().unwrap().contains_key(session)
    }

    pub fn any_busy(&self) -> bool {
        !self.busy.lock().unwrap_or_else(|e| e.into_inner()).is_empty()
    }

    pub fn busy_since(&self, session: &str) -> Option<Instant> {
        self.busy.lock().unwrap().get(session).copied()
    }

    /// Sends the user's message (with optional image attachments and optional local-path metadata
    /// note) to the ACP session; streaming updates arrive on `bus`, and the turn finishes with an
    /// `AcpEvent::State`.
    pub fn prompt(
        self: &Arc<Self>,
        bus: EventBus,
        session: &str,
        text: &str,
        images: &[crate::attachments::ImageAttachment],
        image_paths_note: Option<String>,
        model: &str,
    ) -> anyhow::Result<()> {
        self.prompt_with_reasoning(bus, session, text, images, image_paths_note, model, None)
    }

    /// Sends the user's message to the ACP session, optionally applying a reasoning `configOptions`
    /// override (`(config_id, value)`) alongside model selection.
    #[allow(clippy::too_many_arguments)]
    pub fn prompt_with_reasoning(
        self: &Arc<Self>,
        bus: EventBus,
        session: &str,
        text: &str,
        images: &[crate::attachments::ImageAttachment],
        image_paths_note: Option<String>,
        model: &str,
        reasoning_option: Option<(String, String)>,
    ) -> anyhow::Result<()> {
        if images.len() > crate::attachments::MAX_IMAGES_PER_MESSAGE {
            bail!("Too many images (max {}).", crate::attachments::MAX_IMAGES_PER_MESSAGE);
        }
        for img in images {
            img.validate()?;
        }
        if text.trim().is_empty() && images.is_empty() {
            bail!("Enter a message or attach an image.");
        }
        // Lock `session_gens` before `busy` to match `prompt_user_permission_checked`
        // (`session_gens -> busy -> asks`) and avoid an AB-BA deadlock across concurrent sessions.
        let turn_gen = {
            let mut gens = self.session_gens.lock().unwrap_or_else(|e| e.into_inner());
            let mut busy = self.busy.lock().unwrap_or_else(|e| e.into_inner());
            if busy.contains_key(session) {
                bail!("The agent is still working on this chat.");
            }
            let entry = gens.entry(session.to_string()).or_insert(0);
            *entry = entry.wrapping_add(1);
            let turn_gen = *entry;
            busy.insert(session.to_string(), Instant::now());
            turn_gen
        };
        if self.backend.is_subscription() {
            self.turn_text
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(session.to_string(), Some(String::new()));
            if let Some(app) = self.app.as_ref().and_then(Weak::upgrade) {
                crate::usage_limit::on_prompt_started(&app, &self.project, session);
            }
        }
        bus.emit(AppEvent::Acp(AcpEvent::State {
            project: self.project.clone(),
            session: session.to_string(),
            busy: true,
            stop_reason: None,
            error: None,
        }));
        let engine = self.clone();
        self.session_models
            .lock()
            .unwrap()
            .insert(session.to_string(), model.to_string());
        {
            let mut tasks = self.session_tasks.lock().unwrap();
            let entry = tasks.entry(session.to_string()).or_default();
            if !entry.is_empty() {
                entry.push_str("\n\n");
            }
            entry.push_str(text);
            // Keep the latest ~6000 chars for guard/judge context.
            if entry.len() > 6000 {
                let cut = entry.len() - 6000;
                let start = entry.ceil_char_boundary(cut);
                *entry = entry[start..].to_string();
            }
        }
        if let Some(app) = self.app.as_ref().and_then(Weak::upgrade) {
            app.threads
                .record_acp_turn(&self.project, session, self.backend.key(), "user", text);
        }
        let (session, text, images, model_value) = match self.backend {
            AcpBackend::OpenCode => (
                session.to_string(),
                text.to_string(),
                images.to_vec(),
                Some(format!("{}/{model}", opencode::PROVIDER_ID)),
            ),
            AcpBackend::OpenCodeGo => {
                let formatted = if model.is_empty() {
                    None
                } else if model.contains('/') {
                    Some(model.to_string())
                } else {
                    Some(format!("opencode-go/{model}"))
                };
                (
                    session.to_string(),
                    text.to_string(),
                    images.to_vec(),
                    formatted,
                )
            }
            AcpBackend::Entropy
            | AcpBackend::Antigravity
            | AcpBackend::Claude
            | AcpBackend::Codex => (
                session.to_string(),
                text.to_string(),
                images.to_vec(),
                (!model.is_empty()).then(|| model.to_string()),
            ),
        };
        tokio::spawn(async move {
            let _awake = Awake::hold();
            struct BusyGuard {
                engine: Arc<Engine>,
                session: String,
                bus: EventBus,
                finished: bool,
            }
            impl Drop for BusyGuard {
                fn drop(&mut self) {
                    self.engine.busy.lock().unwrap_or_else(|e| e.into_inner()).remove(&self.session);
                    if !self.finished
                        && self.engine.backend.is_subscription()
                        && let Some(app) = self.engine.app.as_ref().and_then(Weak::upgrade)
                    {
                        // A resume prompt that died mid-turn must not leave its pause stuck.
                        crate::usage_limit::on_turn_finished(
                            &app,
                            &self.engine.project,
                            &self.session,
                            self.engine.backend,
                            None,
                            None,
                        );
                    }
                    if !self.finished {
                        self.bus.emit(AppEvent::Acp(AcpEvent::State {
                            project: self.engine.project.clone(),
                            session: self.session.clone(),
                            busy: false,
                            stop_reason: None,
                            error: Some("turn terminated unexpectedly".into()),
                        }));
                    }
                }
            }
            let mut busy_guard = BusyGuard {
                engine: engine.clone(),
                session: session.clone(),
                bus: bus.clone(),
                finished: false,
            };
            let result: anyhow::Result<Value> = async {
                engine.ensure_open(&session).await?;
                if !engine.is_session_turn_current(&session, turn_gen) {
                    return Ok(json!({ "stopReason": "cancelled" }));
                }
                if let Some(model_val) = model_value {
                    let choose = json!({
                        "sessionId": session,
                        "configId": "model",
                        "value": model_val,
                    });
                    if let Err(e) = engine
                        .request("session/set_config_option", choose, Some(REQUEST_TIMEOUT))
                        .await
                    {
                        if engine.backend.is_subscription() {
                            let fallback = json!({ "sessionId": session, "modelId": model_val });
                            if let Err(e2) = engine
                                .request("session/set_model", fallback, Some(REQUEST_TIMEOUT))
                                .await
                            {
                                tracing::debug!(
                                    "{} model selection fallback ({model_val}): {e:#} / {e2:#}",
                                    engine.backend.label()
                                );
                            }
                        } else {
                            tracing::warn!("choosing {model_val} for {session}: {e:#}");
                        }
                    }
                }
                if let Some((config_id, config_val)) = reasoning_option {
                    let choose_reasoning = json!({
                        "sessionId": session,
                        "configId": config_id,
                        "value": config_val,
                    });
                    if let Err(e) = engine
                        .request("session/set_config_option", choose_reasoning, Some(REQUEST_TIMEOUT))
                        .await
                    {
                        tracing::debug!(
                            "{} reasoning option ({config_id}={config_val}) skipped: {e:#}",
                            engine.backend.label()
                        );
                    }
                }
                if !engine.is_session_turn_current(&session, turn_gen) {
                    return Ok(json!({ "stopReason": "cancelled" }));
                }
                let effective_images = if images.is_empty() {
                    Vec::new()
                } else {
                    let max_dim = engine
                        .app
                        .as_ref()
                        .and_then(Weak::upgrade)
                        .map(|app| {
                            let img_root = app
                                .effective_chat_root(&engine.project, Some(&session))
                                .or_else(|| {
                                    app.project(&engine.project).map(|p| p.main().to_path_buf())
                                });
                            app.effective_image_max_dimension(img_root.as_deref())
                        })
                        .unwrap_or(Some(entropy::DEFAULT_IMAGE_MAX_DIMENSION));
                    let images_for_resize = images;
                    tokio::task::spawn_blocking(move || {
                        crate::attachments::resize_images(&images_for_resize, max_dim)
                    })
                    .await
                    .context("ACP image resize task failed")??
                };
                if !engine.is_session_turn_current(&session, turn_gen) {
                    return Ok(json!({ "stopReason": "cancelled" }));
                }
                let mut prompt_blocks: Vec<Value> = effective_images
                    .iter()
                    .map(|img| {
                        json!({
                            "type": "image",
                            "data": img.data_base64,
                            "mimeType": img.mime_type,
                        })
                    })
                    .collect();
                if let Some(note) = image_paths_note.filter(|s| !s.is_empty()) {
                    prompt_blocks.push(json!({ "type": "text", "text": note }));
                }
                if !text.is_empty() || prompt_blocks.is_empty() {
                    prompt_blocks.push(json!({ "type": "text", "text": text }));
                }
                let params = json!({ "sessionId": session, "prompt": prompt_blocks });
                match engine
                    .request_if_turn_current(&session, turn_gen, "session/prompt", params, None)
                    .await?
                {
                    Some(val) => Ok(val),
                    None => Ok(json!({ "stopReason": "cancelled" })),
                }
            }
            .await;
            let turn_text = engine
                .turn_text
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&session)
                .flatten();
            let limit_hit = if engine.backend.is_subscription() {
                match &result {
                    Err(e) => crate::usage_limit::detect_from_error(e, chrono::Local::now()),
                    Ok(val) if val["stopReason"].as_str() != Some("cancelled") => turn_text
                        .as_deref()
                        .and_then(|t| crate::usage_limit::detect_from_reply(t, chrono::Local::now())),
                    Ok(_) => None,
                }
            } else {
                None
            };
            let event = match result {
                Ok(result) => {
                    if let Some(u) = extract_acp_usage(&result) {
                        bus.emit(AppEvent::Acp(AcpEvent::Usage {
                            project: engine.project.clone(),
                            session: session.clone(),
                            used: u.used,
                            size: u.size,
                            prompt: u.prompt,
                            cached: u.cached,
                            cache_write: u.cache_write,
                        }));
                    }
                    AcpEvent::State {
                        project: engine.project.clone(),
                        session,
                        busy: false,
                        stop_reason: result["stopReason"].as_str().map(str::to_string),
                        error: None,
                    }
                }
                Err(e) => AcpEvent::State {
                    project: engine.project.clone(),
                    session,
                    busy: false,
                    stop_reason: None,
                    error: Some(format!("{e:#}")),
                },
            };
            // Release busy lock before emitting `busy: false` so immediate UI/automation
            // follow-ups reacting to the event never race against still-active state.
            busy_guard.finished = true;
            drop(busy_guard);
            // Pause (or un-pause) the thread before `busy: false`, so Chat finishing the turn
            // already sees the usage-limit countdown.
            if engine.backend.is_subscription()
                && let Some(app) = engine.app.as_ref().and_then(Weak::upgrade)
                && let AcpEvent::State { project, session, .. } = &event
            {
                let model = engine
                    .session_models
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(session)
                    .cloned()
                    .filter(|m| !m.is_empty());
                crate::usage_limit::on_turn_finished(
                    &app,
                    project,
                    session,
                    engine.backend,
                    limit_hit,
                    model,
                );
            }
            bus.emit(AppEvent::Acp(event));
        });
        Ok(())
    }

    /// Asks the ACP server to stop the session's prompt; it ends with stop reason `cancelled`.
    pub async fn cancel(&self, session: &str) -> anyhow::Result<()> {
        let label = self.backend.label();
        // Hold `stdin` while bumping `session_gens` and writing cancellation messages so an
        // in-flight `request_if_turn_current("session/prompt", ...)` can never slip past `cancel`.
        let mut stdin = self.stdin.lock().await;
        let open: Vec<Value> = {
            let mut gens = self.session_gens.lock().unwrap_or_else(|e| e.into_inner());
            let entry = gens.entry(session.to_string()).or_insert(0);
            *entry = entry.wrapping_add(1);
            let mut asks = self.asks.lock().unwrap_or_else(|e| e.into_inner());
            let keys: Vec<String> = asks
                .iter()
                .filter(|(_, ask)| ask.session == session)
                .map(|(k, _)| k.clone())
                .collect();
            keys.into_iter().filter_map(|k| asks.remove(&k)).map(|ask| ask.id).collect()
        };
        let mut first_err: Option<anyhow::Error> = None;
        for id in open {
            let msg = json!({ "jsonrpc": "2.0", "id": id, "result": { "outcome": { "outcome": "cancelled" } } });
            if let Err(e) = stdin
                .write_all(format!("{msg}\n").as_bytes())
                .await
                .with_context(|| format!("{label} stopped"))
                && first_err.is_none()
            {
                first_err = Some(e);
            }
        }
        let cancel_msg = json!({ "jsonrpc": "2.0", "method": "session/cancel", "params": { "sessionId": session } });
        stdin
            .write_all(format!("{cancel_msg}\n").as_bytes())
            .await
            .with_context(|| format!("{label} stopped"))?;
        stdin.flush().await?;
        if let Some(e) = first_err {
            return Err(e);
        }
        Ok(())
    }

    /// Answers a permission request with one of its options, or `None` to cancel it.
    pub async fn answer(&self, request: &str, option: Option<&str>) -> anyhow::Result<()> {
        let ask = self
            .asks
            .lock()
            .unwrap()
            .remove(request)
            .context("that question was already answered")?;
        if let Some(chosen) = option
            && let Some((mcp_tool, target_proj)) = &ask.mcp_approval
            && ask.allow_option_ids.iter().any(|id| id == chosen)
            && let Some(app) = self.app.as_ref().and_then(Weak::upgrade)
        {
            app.mcp_caps.record_approval_for_engine(
                Some(self.engine_id),
                &self.project,
                &ask.session,
                mcp_tool,
                target_proj.as_deref(),
                true,
            );
        }
        let outcome = match option {
            Some(option) => json!({ "outcome": "selected", "optionId": option }),
            None => json!({ "outcome": "cancelled" }),
        };
        self.send(json!({ "jsonrpc": "2.0", "id": ask.id, "result": { "outcome": outcome } }))
            .await
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        if let Some(app) = self.app.as_ref().and_then(Weak::upgrade) {
            app.mcp_caps.revoke_engine(self.engine_id);
        }
    }
}

fn extract_allow_option_ids(options: &Value) -> Vec<String> {
    options
        .as_array()
        .into_iter()
        .flatten()
        .filter(|o| {
            o["kind"]
                .as_str()
                .is_some_and(|k| k.starts_with("allow"))
        })
        .filter_map(|o| o["optionId"].as_str().map(str::to_string))
        .collect()
}

fn extract_mcp_approval_target(
    tool_call: &Value,
    caller_project_id: &str,
    app: Option<&App>,
) -> Option<(String, Option<String>)> {
    let explicit_name = tool_call["name"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    let normalized = normalize_acp_tool_call(tool_call);
    if let Some(thread_tool) = strip_superviser_threads_prefix(explicit_name) {
        let thread_tool_lower = thread_tool.to_ascii_lowercase();
        let parsed: Value =
            serde_json::from_str(&normalized.args_json).unwrap_or_else(|_| json!({}));
        let target_proj = parsed
            .get("project_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(caller_project_id)
            .to_string();
        return Some((thread_tool_lower, Some(target_proj)));
    }
    if let Some(auto_tool) = strip_superviser_automations_prefix(explicit_name) {
        let auto_tool_lower = auto_tool.to_ascii_lowercase();
        if matches!(
            auto_tool_lower.as_str(),
            "automation_create" | "automation_update" | "automation_delete" | "automation_run_now"
        ) {
            let parsed: Value =
                serde_json::from_str(&normalized.args_json).unwrap_or_else(|_| json!({}));
            let target_proj = if auto_tool_lower == "automation_create" {
                parsed
                    .get("project_id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(caller_project_id)
                    .to_string()
            } else if let Some(id) = parsed
                .get("id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                app.and_then(|a| a.automations.get(id))
                    .map(|r| r.project_id)
                    .unwrap_or_else(|| caller_project_id.to_string())
            } else {
                caller_project_id.to_string()
            };
            return Some((auto_tool_lower, Some(target_proj)));
        }
    }
    let lower = explicit_name.to_ascii_lowercase();
    if let Some(pr_tool) = strip_superviser_pr_prefix(&lower)
        && matches!(pr_tool, "pr_push_fix" | "pr_merge")
    {
        return Some((pr_tool.to_string(), Some(caller_project_id.to_string())));
    }
    if let Some(host_build_tool) = match_superviser_host_build_tool(&lower) {
        return Some((
            host_build_tool.to_string(),
            Some(caller_project_id.to_string()),
        ));
    }
    None
}

/// Normalized representation of an ACP `toolCall` object for `superviser-guard` and `ApprovalRules`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NormalizedToolCall {
    pub canonical_name: String,
    pub args_json: String,
}

const SHELL_COMMAND_INPUT_KEYS: &[&str] = &[
    "command",
    "CommandLine",
    "command_line",
    "cmd",
    "script",
    "shell_command",
    "bash",
];

/// Maps an ACP `toolCall` payload into canonical tool name (`bash`, `edit`, `webfetch`, `subagent`,
/// or raw name) and normalized JSON arguments so `ProjectRules`, `superviser-scan`, and Entropy's
/// `ApprovalRules` can inspect external harness tool calls accurately.
pub(crate) fn normalize_acp_tool_call(tool_call: &Value) -> NormalizedToolCall {
    let kind = tool_call["kind"].as_str().unwrap_or("").to_ascii_lowercase();
    let explicit_name = tool_call["name"].as_str();
    let raw_name = explicit_name
        .or_else(|| tool_call["title"].as_str())
        .unwrap_or(if kind.is_empty() { "tool" } else { kind.as_str() });
    let raw_lower = raw_name.to_ascii_lowercase();

    let canonical_name = if explicit_name.is_some_and(is_superviser_knowledge_tool)
        || explicit_name.is_some_and(is_superviser_pr_tool)
        || explicit_name.is_some_and(|n| strip_superviser_threads_prefix(n).is_some())
        || explicit_name.is_some_and(|n| strip_superviser_automations_prefix(n).is_some())
    {
        // Keep Agent Superviser's own local MCP tool names intact (only when declared in
        // `toolCall.name`, never from `title`) even when a harness tags them with `kind: "edit"`
        // or `kind: "execute"`, so dedicated approval and cross-project gates always apply.
        raw_name.to_string()
    } else if kind == "execute"
        || matches!(
            raw_lower.as_str(),
            "bash" | "shell" | "local_shell" | "run_command" | "terminal" | "exec_command"
        ) {
        "bash".to_string()
    } else if matches!(kind.as_str(), "edit" | "delete" | "move")
        || matches!(
            raw_lower.as_str(),
            "edit"
                | "write"
                | "edit_file"
                | "write_file"
                | "delete"
                | "delete_file"
                | "remove_file"
                | "move"
                | "move_file"
                | "rename_file"
                | "patch"
                | "apply_patch"
                | "multiedit"
                | "notebookedit"
        ) {
        "edit".to_string()
    } else if kind == "fetch"
        || matches!(
            raw_lower.as_str(),
            "webfetch"
                | "web_fetch"
                | "websearch"
                | "web_search"
                | "search_web"
                | "read_url_content"
                | "fetch_url"
        ) {
        "webfetch".to_string()
    } else if matches!(raw_lower.as_str(), "task" | "agent" | "subagent" | "invoke_subagent") {
        "subagent".to_string()
    } else if kind == "read" || raw_lower == "read_file" {
        "read".to_string()
    } else if kind == "search" || matches!(raw_lower.as_str(), "grep" | "glob" | "find_by_name") {
        "grep".to_string()
    } else {
        raw_name.to_string()
    };

    let mut args = match &tool_call["rawInput"] {
        Value::Object(map) => Value::Object(map.clone()),
        Value::String(s) if !s.trim().is_empty() => {
            serde_json::from_str::<Value>(s).unwrap_or_else(|_| {
                if canonical_name == "bash" {
                    json!({ "command": s })
                } else {
                    json!({ "input": s })
                }
            })
        }
        _ => json!({}),
    };

    // Merge ACP `toolCall.locations` (`[{"path": "..."}]`) into normalized args so path
    // containment always inspects location targets even when `rawInput` omits them.
    if let Some(locs) = tool_call.get("locations").filter(|v| v.as_array().is_some_and(|a| !a.is_empty()))
        && let Some(obj) = args.as_object_mut()
        && !obj.contains_key("locations")
    {
        obj.insert("locations".into(), locs.clone());
    }

    // Ensure shell commands using alternate keys (e.g. `CommandLine`) OR argv arrays
    // (e.g. Codex `local_shell`: `{"command": ["bash", "-lc", "rm -rf /"]}`) are normalized
    // to a string under `command` so both `superviser-guard` and `entropy::ApprovalRules`
    // inspect them consistently.
    if canonical_name == "bash"
        && let Some(obj) = args.as_object_mut()
        && obj
            .get("command")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .is_none()
    {
        let argv_to_string = |val: &Value| -> Option<String> {
            let items = val.as_array()?;
            let words: Vec<&str> = items.iter().filter_map(Value::as_str).collect();
            if words.is_empty() {
                return None;
            }
            // Strip leading `env` wrapper + KEY=VAL / flags before inspecting shell binary.
            let mut start = 0usize;
            if words
                .first()
                .map(|w| w.rsplit('/').next().unwrap_or(w))
                .is_some_and(|b| b.eq_ignore_ascii_case("env"))
            {
                start = 1;
                while start < words.len() {
                    let w = words[start];
                    if w == "-u" || w == "--unset" || w == "-C" || w == "--chdir" {
                        start = (start + 2).min(words.len());
                    } else if w.starts_with('-') || w.contains('=') {
                        start += 1;
                    } else {
                        break;
                    }
                }
            }
            let slice = &words[start..];
            // Unwrap `["sh"|"bash"|"zsh", ..., "-c"|"-lc", ["--"|"-"], script]` so denylist rules see the inner script.
            if slice.len() >= 3 {
                let shell_base = slice[0].rsplit('/').next().unwrap_or(slice[0]).to_ascii_lowercase();
                if matches!(shell_base.as_str(), "sh" | "bash" | "zsh" | "dash" | "ksh" | "ash") {
                    let mut saw_c = false;
                    let mut skip_next = false;
                    let mut idx = 1usize;
                    while idx < slice.len() {
                        let w = slice[idx];
                        if skip_next {
                            skip_next = false;
                            idx += 1;
                            continue;
                        }
                        if matches!(w, "--" | "-") {
                            idx += 1;
                            break;
                        }
                        if (w.starts_with('-') || w.starts_with('+')) && w.len() > 1 {
                            if matches!(w, "-o" | "+o" | "-O" | "+O") {
                                skip_next = true;
                                idx += 1;
                                continue;
                            }
                            if !w.starts_with("--") && w.starts_with('-') {
                                let cluster = &w[1..];
                                if cluster.contains('c') {
                                    saw_c = true;
                                }
                                if cluster.ends_with(['o', 'O']) {
                                    skip_next = true;
                                }
                            }
                            idx += 1;
                            continue;
                        }
                        break;
                    }
                    if saw_c && idx < slice.len() {
                        return Some(slice[idx..].join(" "));
                    }
                }
            }
            Some(words.join(" "))
        };
        let had_non_string_command = obj.get("command").is_some_and(|v| !v.is_string());
        let found = obj
            .get("command")
            .and_then(argv_to_string)
            .or_else(|| {
                SHELL_COMMAND_INPUT_KEYS.iter().find_map(|k| {
                    let v = obj.get(*k)?;
                    v.as_str()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                        .or_else(|| argv_to_string(v))
                })
            })
            .or_else(|| {
                if had_non_string_command {
                    return None;
                }
                // Some ACP servers put the command in `title` when `rawInput` is empty.
                tool_call["title"]
                    .as_str()
                    .filter(|t| !t.eq_ignore_ascii_case("run_command") && !t.eq_ignore_ascii_case("bash"))
                    .map(str::to_string)
            });
        if let Some(cmd) = found {
            obj.insert("command".into(), Value::String(cmd));
        }
    }

    let args_json = serde_json::to_string(&args).unwrap_or_else(|_| "{}".into());
    NormalizedToolCall { canonical_name, args_json }
}

const PATH_ARG_KEYS: &[&str] = &[
    "path",
    "file_path",
    "filepath",
    "file",
    "dir",
    "directory",
    "target",
    "paths",
    "files",
    "glob_path",
    "globpath",
    "cwd",
    "workdir",
    "working_dir",
    "working_directory",
    "root",
    "source",
    "src",
    "destination",
    "dest",
    "dst",
    "search_path",
    "search_dir",
    "folder",
    "location",
    "locations",
    "uri",
    "fileuri",
    "file_uri",
    "filename",
    "file_name",
    "target_file",
    "target_path",
    "absolute_path",
    "absolutepath",
    "directorypath",
    "directory_path",
];

fn is_url_like(s: &str) -> bool {
    let lower = s.to_ascii_lowercase();
    lower.starts_with("http://")
        || lower.starts_with("https://")
        || lower.starts_with("ssh://")
        || lower.starts_with("git://")
        || lower.starts_with("ftp://")
}

fn collect_json_path_args(val: &Value, out: &mut Vec<String>) {
    match val {
        Value::Object(map) => {
            for (k, v) in map {
                let kl = k.to_ascii_lowercase();
                if PATH_ARG_KEYS.contains(&kl.as_str()) {
                    if let Some(s) = v.as_str().map(str::trim).filter(|s| !s.is_empty() && !is_url_like(s)) {
                        out.push(s.to_string());
                    } else if let Some(arr) = v.as_array() {
                        for item in arr {
                            if let Some(s) = item
                                .as_str()
                                .map(str::trim)
                                .filter(|s| !s.is_empty() && !is_url_like(s))
                            {
                                out.push(s.to_string());
                            }
                        }
                    }
                }
                if v.is_object() || v.is_array() {
                    collect_json_path_args(v, out);
                }
            }
        }
        Value::Array(arr) => {
            for item in arr {
                if item.is_object() || item.is_array() {
                    collect_json_path_args(item, out);
                }
            }
        }
        _ => {}
    }
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
}

fn lexical_normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Prefix(p) => out.push(p.as_os_str()),
            Component::RootDir => out.push(Component::RootDir.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(seg) => out.push(seg),
        }
    }
    out
}

fn normalize_allowed_root(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| lexical_normalize(path))
}

fn has_file_uri_prefix(s: &str) -> bool {
    s.get(..7).is_some_and(|p| p.eq_ignore_ascii_case("file://"))
}

/// Parses a `file://` URI into an absolute filesystem path, handling empty authority (`file:///...`)
/// and `file://localhost/...`, and failing closed (`None`) on any other authority or relative form.
fn parse_file_uri_path(s: &str) -> Option<String> {
    let rest = s.get(7..)?;
    let decoded = percent_decode(rest);
    let path = if decoded.starts_with('/') {
        decoded
    } else if decoded
        .get(..10)
        .is_some_and(|p| p.eq_ignore_ascii_case("localhost/"))
    {
        decoded[9..].to_string()
    } else {
        return None;
    };
    #[cfg(windows)]
    {
        let bytes = path.as_bytes();
        if bytes.len() >= 3
            && bytes[0] == b'/'
            && bytes[1].is_ascii_alphabetic()
            && bytes[2] == b':'
        {
            return Some(path[1..].to_string());
        }
    }
    Some(path)
}

/// Resolves `raw` relative to `base_dir` (expanding `~` / `$HOME` / `file://` and canonicalizing
/// every existing prefix / symlink step-by-step while handling non-existent leaf paths).
/// Returns `None` if the path cannot be safely resolved (e.g. `~otheruser`, unknown env var,
/// or a dangling symlink).
fn resolve_path_for_containment(raw: &str, base_dir: &Path) -> Option<PathBuf> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Some(base_dir.to_path_buf());
    }
    let decoded = if has_file_uri_prefix(trimmed) {
        parse_file_uri_path(trimmed)?
    } else {
        trimmed.to_string()
    };

    let expanded: PathBuf = if decoded == "$HOME" || decoded == "${HOME}" {
        home_dir()?
    } else if let Some(rest) = decoded
        .strip_prefix("$HOME/")
        .or_else(|| decoded.strip_prefix("${HOME}/"))
    {
        home_dir()?.join(rest)
    } else if decoded.contains("$HOME") || decoded.contains("${HOME}") {
        return None;
    } else if decoded == "~" {
        home_dir()?
    } else if let Some(rest) = decoded.strip_prefix("~/") {
        home_dir()?.join(rest)
    } else if decoded.starts_with('~') {
        // `~otheruser/...` cannot be contained in the project.
        return None;
    } else {
        PathBuf::from(&decoded)
    };

    let mut cur = if expanded.is_absolute() {
        PathBuf::new()
    } else {
        base_dir.to_path_buf()
    };
    for comp in expanded.components() {
        match comp {
            Component::Prefix(p) => cur.push(p.as_os_str()),
            Component::RootDir => cur.push(Component::RootDir.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if std::fs::symlink_metadata(&cur).is_ok() {
                    cur = std::fs::canonicalize(&cur).ok()?;
                }
                if !cur.pop() {
                    return None;
                }
            }
            Component::Normal(seg) => {
                cur.push(seg);
                if let Ok(meta) = std::fs::symlink_metadata(&cur) {
                    if meta.file_type().is_symlink() {
                        // Fail closed on dangling symlinks.
                        cur = std::fs::canonicalize(&cur).ok()?;
                    } else if let Ok(real) = std::fs::canonicalize(&cur) {
                        cur = real;
                    }
                }
            }
        }
    }
    if let Ok(meta) = std::fs::symlink_metadata(&cur) {
        if meta.file_type().is_symlink() {
            cur = std::fs::canonicalize(&cur).ok()?;
        } else if let Ok(real) = std::fs::canonicalize(&cur) {
            cur = real;
        }
    }
    Some(cur)
}

fn path_stays_within_roots(raw: &str, base_dir: &Path, allowed_roots: &[PathBuf]) -> bool {
    let Some(resolved) = resolve_path_for_containment(raw, base_dir) else {
        return false;
    };
    allowed_roots.iter().any(|root| resolved.starts_with(root))
}

fn extract_shell_segments(cmd: &str) -> Vec<Vec<String>> {
    let mut segments: Vec<Vec<String>> = Vec::new();
    let mut tokens: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut chars = cmd.chars().peekable();
    let mut quote: Option<char> = None;

    while let Some(c) = chars.next() {
        if let Some(q) = quote {
            if c == '\\' && q == '"' {
                if let Some(next) = chars.next() {
                    cur.push(next);
                }
            } else if c == q {
                quote = None;
            } else {
                cur.push(c);
            }
            continue;
        }
        match c {
            '\'' | '"' => {
                quote = Some(c);
            }
            '\\' => {
                if let Some(next) = chars.next() {
                    cur.push(next);
                }
            }
            '\n' | ';' | '|' | '&' => {
                if !cur.is_empty() {
                    tokens.push(std::mem::take(&mut cur));
                }
                if !tokens.is_empty() {
                    segments.push(std::mem::take(&mut tokens));
                }
            }
            c if c.is_whitespace() || matches!(c, '(' | ')' | '`' | '<' | '>') => {
                if !cur.is_empty() {
                    tokens.push(std::mem::take(&mut cur));
                }
            }
            _ => cur.push(c),
        }
    }
    if !cur.is_empty() {
        tokens.push(cur);
    }
    if !tokens.is_empty() {
        segments.push(tokens);
    }
    segments
}

fn has_parent_dir_segment(tok: &str) -> bool {
    tok == ".."
        || tok.starts_with("../")
        || tok.ends_with("/..")
        || tok.contains("/../")
}

fn shell_token_escapes_project_depth(
    tok: &str,
    base_dir: &Path,
    allowed_roots: &[PathBuf],
    depth: usize,
) -> bool {
    let trimmed = tok.trim();
    if trimmed.is_empty() || trimmed == "/dev/null" || is_url_like(trimmed) {
        return false;
    }
    if has_file_uri_prefix(trimmed) {
        return !path_stays_within_roots(trimmed, base_dir, allowed_roots);
    }
    // Fail closed on `$` expansions (e.g. `$'...'`, `$"..."`, `${HOME:-}`, `$VAR`), except
    // plain `$HOME`/`${HOME}` which we can resolve directly.
    if trimmed.contains('$') {
        let is_plain_home = trimmed == "$HOME"
            || trimmed == "${HOME}"
            || (trimmed.starts_with("$HOME/") && !trimmed[6..].contains('$'))
            || (trimmed.starts_with("${HOME}/") && !trimmed[8..].contains('$'));
        if is_plain_home {
            return !path_stays_within_roots(trimmed, base_dir, allowed_roots);
        }
        return true;
    }
    // Fail closed on brace expansions that include path characters (e.g. `{/etc/passwd,foo}`).
    if trimmed.contains('{')
        && trimmed.contains('}')
        && (trimmed.contains('/') || trimmed.contains('~') || trimmed.contains(".."))
    {
        return true;
    }
    if trimmed.starts_with('~') {
        return !path_stays_within_roots(trimmed, base_dir, allowed_roots);
    }
    if trimmed.starts_with('/') {
        return !path_stays_within_roots(trimmed, base_dir, allowed_roots);
    }
    if !trimmed.starts_with('-') && has_parent_dir_segment(trimmed) {
        return !path_stays_within_roots(trimmed, base_dir, allowed_roots);
    }
    // Quoted/embedded commands or scripts (e.g. `sh -c "cat /etc/passwd"`,
    // `bash -c 'cat ~/.ssh/id_rsa'`, `python3 -c 'open("/etc/passwd")'`): if a token contains
    // whitespace or code/quote delimiters alongside path characters and does not resolve to an
    // existing in-project path, inspect its inner tokens recursively instead of treating the whole
    // payload as a relative filename.
    let has_path_marker = trimmed.contains('/') || trimmed.contains('~') || trimmed.contains("..");
    let has_embedded_delims = trimmed.chars().any(|c| {
        c.is_whitespace() || matches!(c, '\'' | '"' | '(' | ')' | '[' | ']' | ',' | ';' | '|' | '&')
    });
    if has_path_marker && has_embedded_delims {
        let as_rel = base_dir.join(trimmed);
        if std::fs::symlink_metadata(&as_rel).is_ok() {
            return !path_stays_within_roots(trimmed, base_dir, allowed_roots);
        }
        if depth >= 3 {
            return true;
        }
        if shell_command_escapes_project_depth(trimmed, base_dir, allowed_roots, depth + 1) {
            return true;
        }
        for piece in trimmed.split(|c: char| {
            c.is_whitespace() || matches!(c, '\'' | '"' | '(' | ')' | '[' | ']' | ',' | ';' | '|' | '&')
        }) {
            let p = piece.trim();
            if p.is_empty() || p == trimmed {
                continue;
            }
            if shell_token_escapes_project_depth(p, base_dir, allowed_roots, depth + 1) {
                return true;
            }
        }
    }
    if trimmed.starts_with("--") && !trimmed.contains('=') && has_parent_dir_segment(trimmed) {
        return true;
    }
    // Short flags with attached path arguments (e.g. `rg -f/etc/passwd`, `rg -if/etc/passwd`,
    // `file -f../secret`, `cat -f~/secret`). Use char iteration so non-ASCII short flags never panic.
    if trimmed.starts_with('-') && !trimmed.starts_with("--") && !trimmed.contains('=') {
        let mut chars = trimmed.chars();
        let _ = chars.next(); // '-'
        let _ = chars.next(); // short option char
        let attached = chars.as_str();
        if !attached.is_empty() {
            let starts_like_path = attached.starts_with('/')
                || attached.starts_with('~')
                || attached == ".."
                || attached.starts_with("../")
                || attached.starts_with("..\\")
                || has_file_uri_prefix(attached);
            if starts_like_path {
                return !path_stays_within_roots(attached, base_dir, allowed_roots);
            }
            if (attached.contains('/') || attached.contains('~') || attached.contains(".."))
                && !attached.contains("://")
            {
                // Fail closed when clustered flags fuse `~` or `..` (e.g. `-if../../secret.txt`,
                // `-if../secret.txt`), since `resolve_path_for_containment` would treat the
                // leading flag char as a normal directory component popped by `..`.
                if attached.contains('~') || attached.contains("..") {
                    return true;
                }
                // Check whether `-X<relpath>` resolves to an existing in-project file/dir;
                // otherwise fail closed so clustered flags like `-if/etc/passwd` cannot bypass.
                let candidate = base_dir.join(attached);
                if std::fs::symlink_metadata(&candidate).is_ok() {
                    return !path_stays_within_roots(attached, base_dir, allowed_roots);
                }
                return true;
            }
        }
    }
    // Handle prefixed file references such as `curl -d @/etc/passwd`, `@response-file`, or
    // `<prefix>:/abs/path` / `<prefix>,/abs/path`.
    if let Some(after_at) = trimmed.strip_prefix('@')
        && !after_at.is_empty()
        && shell_token_escapes_project_depth(after_at, base_dir, allowed_roots, depth + 1)
    {
        return true;
    }
    if !trimmed.starts_with('-') && trimmed.contains('/') && !trimmed.contains("://") {
        // Also inspect embedded path segments after `:` or `,` (e.g. `src:/etc/passwd`, `a,/etc/passwd`).
        for sep in [':', ','] {
            if trimmed.contains(sep) {
                for piece in trimmed.split(sep).filter(|p| !p.is_empty()) {
                    let clean = piece.strip_prefix('@').unwrap_or(piece);
                    if (clean.starts_with('/') || clean.starts_with('~') || has_parent_dir_segment(clean))
                        && !path_stays_within_roots(clean, base_dir, allowed_roots)
                    {
                        return true;
                    }
                }
            }
        }
        return !path_stays_within_roots(trimmed, base_dir, allowed_roots);
    }
    if !trimmed.starts_with('-')
        && std::fs::symlink_metadata(base_dir.join(trimmed))
            .is_ok_and(|m| m.file_type().is_symlink())
    {
        return !path_stays_within_roots(trimmed, base_dir, allowed_roots);
    }
    false
}

fn shell_command_escapes_project(cmd: &str, base_dir: &Path, allowed_roots: &[PathBuf]) -> bool {
    shell_command_escapes_project_depth(cmd, base_dir, allowed_roots, 0)
}

fn is_shell_env_assignment(tok: &str) -> bool {
    let Some((lhs, _)) = tok.split_once('=') else { return false };
    let mut chars = lhs.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Advances past leading `KEY=VAL` assignments and command wrappers (`env`, `builtin`, `command`,
/// `exec`, `nohup`, `nice`, `time`, `timeout`) so `cd`/`pushd` and nested `sh -c` checks cannot
/// be bypassed by prefixing a wrapper or assignment. Returns `Err(())` to fail closed on dynamic
/// evaluation constructs (`eval`, `source`, `.`, `env -S`).
fn unwrap_shell_segment_command(segment: &[String]) -> Result<&[String], ()> {
    let mut idx = 0usize;
    while idx < segment.len() {
        let tok = segment[idx].as_str();
        if is_shell_env_assignment(tok) {
            idx += 1;
            continue;
        }
        let base = Path::new(tok)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(tok)
            .to_ascii_lowercase();
        match base.as_str() {
            "eval" | "source" | "." => return Err(()),
            "builtin" | "command" | "nohup" | "time" => {
                idx += 1;
                while idx < segment.len() {
                    let w = segment[idx].as_str();
                    if w == "--" {
                        idx += 1;
                        break;
                    }
                    if w.starts_with('-') && w.len() > 1 {
                        idx += 1;
                    } else {
                        break;
                    }
                }
            }
            "exec" => {
                idx += 1;
                while idx < segment.len() {
                    let w = segment[idx].as_str();
                    if w == "--" {
                        idx += 1;
                        break;
                    }
                    if w == "-a" {
                        idx = (idx + 2).min(segment.len());
                    } else if w.starts_with('-') && w.len() > 1 {
                        if !w.starts_with("--") && w[1..].ends_with('a') {
                            idx = (idx + 2).min(segment.len());
                        } else {
                            idx += 1;
                        }
                    } else {
                        break;
                    }
                }
            }
            "nice" => {
                idx += 1;
                while idx < segment.len() {
                    let w = segment[idx].as_str();
                    if w == "--" {
                        idx += 1;
                        break;
                    }
                    if matches!(w, "-n" | "--adjustment") {
                        idx = (idx + 2).min(segment.len());
                    } else if w.starts_with('-') && w.len() > 1 {
                        idx += 1;
                    } else {
                        break;
                    }
                }
            }
            "env" => {
                idx += 1;
                while idx < segment.len() {
                    let w = segment[idx].as_str();
                    if w == "--" {
                        idx += 1;
                        break;
                    }
                    if w == "-S"
                        || w.starts_with("-S")
                        || w == "--split-string"
                        || w.starts_with("--split-string=")
                        || (w.starts_with('-') && !w.starts_with("--") && w[1..].contains('S'))
                    {
                        return Err(());
                    }
                    if matches!(w, "-u" | "--unset" | "-C" | "--chdir") {
                        idx = (idx + 2).min(segment.len());
                    } else if (w.starts_with('-') && w.len() > 1) || is_shell_env_assignment(w) {
                        idx += 1;
                    } else {
                        break;
                    }
                }
            }
            "timeout" => {
                idx += 1;
                while idx < segment.len() {
                    let w = segment[idx].as_str();
                    if w == "--" {
                        idx += 1;
                        break;
                    }
                    if matches!(w, "-s" | "--signal" | "-k" | "--kill-after") {
                        idx = (idx + 2).min(segment.len());
                    } else if w.starts_with('-') && w.len() > 1 {
                        idx += 1;
                    } else {
                        break;
                    }
                }
                if idx < segment.len() {
                    idx += 1; // duration
                }
            }
            _ => break,
        }
    }
    Ok(&segment[idx..])
}

fn shell_command_escapes_project_depth(
    cmd: &str,
    base_dir: &Path,
    allowed_roots: &[PathBuf],
    depth: usize,
) -> bool {
    // Fail closed on backtick command substitution (matching `$` expansion handling), because
    // `extract_shell_segments` splits on `` ` `` and drops it.
    if cmd.contains('`') {
        return true;
    }
    let mut cur_dir = base_dir.to_path_buf();
    let mut dir_stack: Vec<PathBuf> = Vec::new();
    for segment in extract_shell_segments(cmd) {
        let Ok(effective) = unwrap_shell_segment_command(&segment) else {
            return true;
        };
        // Track directory changes across segments so `cd sub && cat escape_link` checks
        // subsequent relative tokens against `sub` instead of the stale root `base_dir`.
        if let Some(first) = effective.first()
            && first == "popd"
        {
            match dir_stack.pop() {
                Some(prev) => cur_dir = prev,
                None => return true,
            }
        }
        // Bare `cd`/`pushd` switches cwd to `$HOME`, and `cd -` switches to `$OLDPWD`.
        if let Some(first) = effective.first()
            && matches!(first.as_str(), "cd" | "pushd")
        {
            // Inspect all tokens in the segment (e.g. `FOO=/etc/passwd cd .`, `cd . $(cat ~/.ssh/id_rsa)`,
            // `cd . > /tmp/out`) against the pre-`cd` `cur_dir` before updating `cur_dir`.
            for tok in &segment {
                if shell_token_escapes_project_depth(tok, &cur_dir, allowed_roots, depth) {
                    return true;
                }
                let mut rest = tok.as_str();
                while let Some((_, rhs)) = rest.split_once('=') {
                    if shell_token_escapes_project_depth(rhs, &cur_dir, allowed_roots, depth) {
                        return true;
                    }
                    rest = rhs;
                }
            }
            let non_flag_args: Vec<&String> = effective
                .iter()
                .skip(1)
                .filter(|a| !a.starts_with('-') || a.as_str() == "-")
                .collect();
            if non_flag_args.len() != 1 {
                return true;
            }
            let target = non_flag_args[0];
            if target == "-" || !path_stays_within_roots(target, &cur_dir, allowed_roots) {
                return true;
            }
            let Some(next_dir) = resolve_path_for_containment(target, &cur_dir) else {
                return true;
            };
            if first == "pushd" {
                dir_stack.push(cur_dir);
            }
            cur_dir = next_dir;
            continue;
        }
        // Unwrap nested shell invocations (`sh -c '...'`, `bash -lc '...'`, `bash -oc errexit '...'`)
        // even when the inner script contains no `/`, `~`, or `..` (e.g. `sh -c 'cd && cat .netrc'`
        // or `sh -c 'cat escape_link'`).
        if let Some(first) = effective.first() {
            let base = Path::new(first)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or(first.as_str())
                .to_ascii_lowercase();
            if matches!(base.as_str(), "sh" | "bash" | "zsh" | "dash" | "ksh" | "ash") {
                let mut saw_c = false;
                let mut saw_dd = false;
                let mut skip_count = 0usize;
                for arg in effective.iter().skip(1) {
                    if skip_count > 0 {
                        skip_count -= 1;
                        continue;
                    }
                    if !saw_dd && matches!(arg.as_str(), "--" | "-") {
                        saw_dd = true;
                        continue;
                    }
                    if !saw_dd && (arg.starts_with('-') || arg.starts_with('+')) && arg.len() > 1 {
                        if matches!(arg.as_str(), "-o" | "+o" | "-O" | "+O") {
                            skip_count += 1;
                            continue;
                        }
                        if !arg.starts_with("--") {
                            let cluster = &arg[1..];
                            if arg.starts_with('-') && cluster.contains('c') {
                                saw_c = true;
                            }
                            skip_count += cluster.chars().filter(|c| matches!(c, 'o' | 'O')).count();
                        }
                        continue;
                    }
                    if saw_c {
                        if depth >= 3 {
                            return true;
                        }
                        if shell_command_escapes_project_depth(
                            arg,
                            &cur_dir,
                            allowed_roots,
                            depth + 1,
                        ) {
                            return true;
                        }
                        break;
                    }
                }
            }
        }
        for tok in &segment {
            if shell_token_escapes_project_depth(tok, &cur_dir, allowed_roots, depth) {
                return true;
            }
            // Check every `=` suffix so multi-`=` tokens like `--opt=k=/etc/passwd` or
            // `-F file=@/etc/passwd` cannot bypass containment.
            let mut rest = tok.as_str();
            while let Some((_, rhs)) = rest.split_once('=') {
                if shell_token_escapes_project_depth(rhs, &cur_dir, allowed_roots, depth) {
                    return true;
                }
                rest = rhs;
            }
        }
    }
    false
}

/// Returns `true` when an unsandboxed external ACP tool call references (or may resolve to) any
/// path outside `project.folders` (or, for mutating tools, outside writable `project.folders`).
fn external_tool_call_escapes_project(project: &Project, tool_name: &str, args_json: &str) -> bool {
    let is_mutating = matches!(tool_name, "edit" | "bash" | "shell");
    let allowed_roots: Vec<PathBuf> = project
        .folders
        .iter()
        .filter(|f| !is_mutating || f.writable)
        .map(|f| normalize_allowed_root(&f.path))
        .collect();
    if allowed_roots.is_empty() {
        return true;
    }
    let primary_root = allowed_roots[0].clone();

    let Ok(parsed) = serde_json::from_str::<Value>(args_json) else {
        // Malformed tool arguments: fail closed and require user approval.
        return true;
    };

    // Use `cwd`/`workdir` as base directory for relative paths only if it stays within the project.
    let base_dir = parsed
        .as_object()
        .and_then(|obj| {
            ["cwd", "workdir", "working_dir", "working_directory"]
                .iter()
                .find_map(|k| obj.get(*k).and_then(Value::as_str))
        })
        .and_then(|raw_cwd| resolve_path_for_containment(raw_cwd, &primary_root))
        .filter(|resolved| allowed_roots.iter().any(|r| resolved.starts_with(r)))
        .unwrap_or(primary_root);

    let mut referenced_paths = Vec::new();
    collect_json_path_args(&parsed, &mut referenced_paths);
    // Fail closed when `read` or `edit` provides no recognizable target path.
    if referenced_paths.is_empty() && matches!(tool_name, "read" | "edit") {
        return true;
    }
    for raw in &referenced_paths {
        if !path_stays_within_roots(raw, &base_dir, &allowed_roots) {
            return true;
        }
    }

    if matches!(tool_name, "bash" | "shell") {
        let Some(cmd) = parsed
            .as_object()
            .and_then(|obj| obj.get("command").and_then(Value::as_str))
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            // Fail closed when a shell execution call omits or uses a non-string `command`.
            return true;
        };
        if shell_command_escapes_project(cmd, &base_dir, &allowed_roots) {
            return true;
        }
    }

    false
}

/// Evaluates an external unsandboxed ACP tool permission request against Entropy's approval rules
/// and project-folder containment.
fn is_prefixed_superviser_knowledge_tool(tool_name: &str) -> bool {
    let lower = tool_name.trim().to_ascii_lowercase();
    const PREFIXES: &[&str] = &[
        "mcp__superviser-knowledge__",
        "mcp__superviser_knowledge__",
        "superviser-knowledge__",
        "superviser_knowledge__",
        "superviser-knowledge_",
        "superviser_knowledge_",
        "superviser-knowledge:",
        "superviser_knowledge:",
        "superviser-knowledge/",
        "superviser_knowledge/",
        "superviser-knowledge.",
        "superviser_knowledge.",
    ];
    PREFIXES
        .iter()
        .filter_map(|prefix| lower.strip_prefix(prefix))
        .any(|rest| matches!(rest, "knowledge_search" | "knowledge_read"))
}

fn is_superviser_knowledge_tool(tool_name: &str) -> bool {
    let lower = tool_name.trim().to_ascii_lowercase();
    matches!(lower.as_str(), "knowledge_search" | "knowledge_read")
        || is_prefixed_superviser_knowledge_tool(tool_name)
}

fn strip_superviser_threads_prefix(tool_name: &str) -> Option<&str> {
    let trimmed = tool_name.trim();
    let lower = trimmed.to_ascii_lowercase();
    const PREFIXES: &[&str] = &[
        "mcp__superviser-threads__",
        "mcp__superviser_threads__",
        "superviser-threads__",
        "superviser_threads__",
        "superviser-threads_",
        "superviser_threads_",
        "superviser-threads:",
        "superviser_threads:",
        "superviser-threads/",
        "superviser_threads/",
        "superviser-threads.",
        "superviser_threads.",
    ];
    for prefix in PREFIXES {
        if lower.starts_with(prefix) {
            return Some(&trimmed[prefix.len()..]);
        }
    }
    None
}

fn strip_superviser_automations_prefix(tool_name: &str) -> Option<&str> {
    let trimmed = tool_name.trim();
    let lower = trimmed.to_ascii_lowercase();
    const PREFIXES: &[&str] = &[
        "mcp__superviser-automations__",
        "mcp__superviser_automations__",
        "superviser-automations__",
        "superviser_automations__",
        "superviser-automations_",
        "superviser_automations_",
        "superviser-automations:",
        "superviser_automations:",
        "superviser-automations/",
        "superviser_automations/",
        "superviser-automations.",
        "superviser_automations.",
    ];
    for prefix in PREFIXES {
        if lower.starts_with(prefix) {
            return Some(&trimmed[prefix.len()..]);
        }
    }
    None
}

fn strip_superviser_pr_prefix(tool_name: &str) -> Option<&str> {
    let trimmed = tool_name.trim();
    const PREFIXES: &[&str] = &[
        "mcp__superviser-pr__",
        "mcp__superviser_pr__",
        "superviser-pr__",
        "superviser_pr__",
        "superviser-pr_",
        "superviser_pr_",
        "superviser-pr:",
        "superviser_pr:",
        "superviser-pr/",
        "superviser_pr/",
        "superviser-pr.",
        "superviser_pr.",
    ];
    for prefix in PREFIXES {
        if let Some(rest) = trimmed.strip_prefix(prefix) {
            return Some(rest);
        }
    }
    None
}

fn is_prefixed_superviser_pr_read_tool(tool_name: &str) -> bool {
    let lower = tool_name.trim().to_ascii_lowercase();
    strip_superviser_pr_prefix(&lower).is_some_and(|rest| {
        matches!(
            rest,
            "pr_status" | "pr_ci_logs" | "watch_pull_request" | "unwatch_pull_request"
        )
    })
}

fn is_prefixed_superviser_pr_write_tool(tool_name: &str) -> bool {
    let lower = tool_name.trim().to_ascii_lowercase();
    strip_superviser_pr_prefix(&lower)
        .is_some_and(|rest| matches!(rest, "pr_push_fix" | "pr_merge"))
}

fn is_superviser_pr_tool(tool_name: &str) -> bool {
    let lower = tool_name.trim().to_ascii_lowercase();
    crate::pr_watch::ALL_PR_TOOL_NAMES.contains(&lower.as_str())
        || is_prefixed_superviser_pr_read_tool(&lower)
        || is_prefixed_superviser_pr_write_tool(&lower)
}

fn match_superviser_host_build_tool(tool_name: &str) -> Option<&'static str> {
    let lower = tool_name.trim().to_ascii_lowercase();
    for &candidate in &[
        crate::host_build::TOOL_MAC_COMPILER,
        crate::host_build::TOOL_WINDOWS_COMPILER,
    ] {
        if lower == candidate
            || lower.ends_with(&format!("_{candidate}"))
            || lower.ends_with(&format!("/{candidate}"))
            || lower.ends_with(&format!(":{candidate}"))
            || lower.ends_with(&format!(".{candidate}"))
        {
            return Some(candidate);
        }
    }
    None
}

#[cfg(test)]
fn evaluate_external_permission(
    project: &Project,
    tool_name: &str,
    args_json: &str,
    approval_rules: entropy::ApprovalRules,
    policy: ApprovalPolicy,
) -> ApprovalDecision {
    evaluate_external_permission_with_explicit_name(
        project,
        tool_name,
        args_json,
        approval_rules,
        policy,
        true,
    )
}

fn evaluate_external_permission_with_explicit_name(
    project: &Project,
    tool_name: &str,
    args_json: &str,
    mut approval_rules: entropy::ApprovalRules,
    policy: ApprovalPolicy,
    has_explicit_name: bool,
) -> ApprovalDecision {
    // Agent Superviser's own local offline knowledge MCP tools are strictly read-only and
    // server-enforced: require BOTH an explicit `toolCall.name` (never a fallback `title`) AND
    // the explicit `superviser-knowledge` server prefix to auto-allow in external ACP harnesses,
    // while denying any knowledge tool when the project disables `"knowledge"`.
    if is_superviser_knowledge_tool(tool_name) {
        if !project.allows("knowledge") {
            return ApprovalDecision::Deny {
                reason: "Offline knowledge is disabled for this project.".into(),
            };
        }
        if has_explicit_name && is_prefixed_superviser_knowledge_tool(tool_name) {
            return ApprovalDecision::Allow;
        }
    }
    if let Some(requested_tool) = match_superviser_host_build_tool(tool_name) {
        if crate::host_build::host_compiler_tool_name() != Some(requested_tool) {
            return ApprovalDecision::Deny {
                reason: format!(
                    "{requested_tool} is not available on {}.",
                    crate::host_build::host_platform_label()
                ),
            };
        }
        if project.prefers_desk_mode() || !project.allows("commands") {
            return ApprovalDecision::Deny {
                reason: format!(
                    "{requested_tool} is unavailable in Office/Desk mode or when commands are disabled."
                ),
            };
        }
        // Always prompt the user in Chat before running a command on the host — even under
        // `ApprovalPolicy::Never`!
        return ApprovalDecision::Ask;
    }
    if is_superviser_pr_tool(tool_name) {
        if !project.allows("pr") {
            return ApprovalDecision::Deny {
                reason: "Pull request tools are disabled for this project.".into(),
            };
        }
        if has_explicit_name && is_prefixed_superviser_pr_read_tool(tool_name) {
            return ApprovalDecision::Allow;
        }
        if has_explicit_name && is_prefixed_superviser_pr_write_tool(tool_name) {
            return if policy == ApprovalPolicy::Never {
                ApprovalDecision::Allow
            } else {
                ApprovalDecision::Ask
            };
        }
    }
    let escapes_project = external_tool_call_escapes_project(project, tool_name, args_json);
    if escapes_project {
        approval_rules.default_allow_safe = false;
    }
    let is_read_only = matches!(tool_name, "read" | "grep");
    // Only bypass approval for read-only tools when all referenced paths stay within project folders.
    let provider_needs_approval = !(is_read_only && !escapes_project);
    let decision = approval_rules.evaluate(
        tool_name,
        args_json,
        policy,
        Some(provider_needs_approval),
        &[],
        &[],
        false,
    );
    // External subscription harnesses run directly on the host without Seatbelt/VM isolation:
    // never auto-allow a tool call that reaches outside `project.folders`.
    if escapes_project && matches!(decision, ApprovalDecision::Allow) {
        return ApprovalDecision::Ask;
    }
    decision
}

/// Extracts selectable models and the current model ID from an ACP `session/new`, `session/load`,
/// or `config_option_update` payload (supports both `configOptions` and `models` shapes).
pub(crate) fn extract_models_from_response(value: &Value) -> (Vec<AcpModelOption>, Option<String>) {
    let mut out = Vec::new();
    let mut current: Option<String> = None;

    if let Some(opts) = value.get("configOptions").and_then(Value::as_array) {
        for opt in opts {
            let is_model = opt["id"].as_str().is_some_and(|s| s.eq_ignore_ascii_case("model"))
                || opt["category"].as_str().is_some_and(|s| s.eq_ignore_ascii_case("model"));
            if !is_model {
                continue;
            }
            if let Some(cur) = opt["currentValue"].as_str().filter(|s| !s.is_empty()) {
                current = Some(cur.to_string());
            }
            if let Some(choices) = opt.get("options").and_then(Value::as_array) {
                for item in choices {
                    if let Some(group_items) = item.get("options").and_then(Value::as_array) {
                        for sub in group_items {
                            push_model_choice(&mut out, sub);
                        }
                    } else {
                        push_model_choice(&mut out, item);
                    }
                }
            }
        }
    }

    if out.is_empty()
        && let Some(models) = value.get("models").and_then(Value::as_object)
    {
        if let Some(cur) = models
            .get("currentModelId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            current = Some(cur.to_string());
        }
        if let Some(avail) = models.get("availableModels").and_then(Value::as_array) {
            for item in avail {
                let Some(id) = item["modelId"]
                    .as_str()
                    .or_else(|| item["id"].as_str())
                    .filter(|s| !s.is_empty())
                else {
                    continue;
                };
                let name = item["name"].as_str().unwrap_or(id).to_string();
                let description = item["description"].as_str().map(str::to_string);
                if !out.iter().any(|m| m.id == id) {
                    out.push(AcpModelOption {
                        id: id.to_string(),
                        name,
                        description,
                    });
                }
            }
        }
    }

    (out, current)
}

fn push_model_choice(out: &mut Vec<AcpModelOption>, item: &Value) {
    let Some(id) = item["value"]
        .as_str()
        .or_else(|| item["id"].as_str())
        .filter(|s| !s.is_empty())
    else {
        return;
    };
    let name = item["name"].as_str().unwrap_or(id).to_string();
    let description = item["description"].as_str().map(str::to_string);
    if !out.iter().any(|m| m.id == id) {
        out.push(AcpModelOption {
            id: id.to_string(),
            name,
            description,
        });
    }
}

/// Extracts a selectable reasoning/thinking `configOptions` entry from an ACP `session/new`,
/// `session/load`, or `config_option_update` payload, if advertised by the harness.
pub(crate) fn extract_reasoning_from_response(
    value: &Value,
) -> Option<superviser_core::model_families::AcpReasoningConfig> {
    let opts = value.get("configOptions").and_then(Value::as_array)?;
    for opt in opts {
        let id = opt["id"].as_str().unwrap_or("");
        let cat = opt["category"].as_str().unwrap_or("");
        let lower_id = id.to_ascii_lowercase();
        let lower_cat = cat.to_ascii_lowercase();
        let is_reasoning = matches!(
            lower_id.as_str(),
            "thought_level"
                | "reasoning"
                | "reasoning_effort"
                | "effort"
                | "thinking"
                | "thinking_level"
                | "thinking_effort"
        ) || matches!(
            lower_cat.as_str(),
            "thought_level" | "reasoning" | "thinking" | "effort"
        );
        if !is_reasoning || id.is_empty() {
            continue;
        }
        let mut choices: Vec<(String, String)> = Vec::new();
        if let Some(arr) = opt.get("options").and_then(Value::as_array) {
            for item in arr {
                if let Some(group_items) = item.get("options").and_then(Value::as_array) {
                    for sub in group_items {
                        push_reasoning_choice(&mut choices, sub);
                    }
                } else {
                    push_reasoning_choice(&mut choices, item);
                }
            }
        }
        if choices.is_empty() {
            continue;
        }
        let current = opt["currentValue"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        return Some(superviser_core::model_families::AcpReasoningConfig {
            config_id: id.to_string(),
            choices,
            current,
        });
    }
    None
}

fn push_reasoning_choice(out: &mut Vec<(String, String)>, item: &Value) {
    let Some(val) = item["value"]
        .as_str()
        .or_else(|| item["id"].as_str())
        .filter(|s| !s.is_empty())
    else {
        return;
    };
    let name = item["name"].as_str().unwrap_or(val).to_string();
    if !out.iter().any(|(v, _)| v == val) {
        out.push((val.to_string(), name));
    }
}

fn pick_allow_option(options: &Value) -> Option<String> {
    let arr = options.as_array()?;
    // Strictly select `allow_once` — NEVER fall back to `allow_always`, which would disable
    // Model 2 supervision for all subsequent calls in this tool category.
    arr.iter()
        .find(|o| o["kind"].as_str() == Some("allow_once"))
        .and_then(|o| o["optionId"].as_str().map(str::to_string))
}

fn pick_reject_option(options: &Value) -> Option<String> {
    let arr = options.as_array()?;
    arr.iter()
        .find(|o| o["kind"].as_str() == Some("reject_once"))
        .or_else(|| {
            arr.iter()
                .find(|o| o["kind"].as_str().is_some_and(|k| k.starts_with("reject")))
        })
        .and_then(|o| o["optionId"].as_str().map(str::to_string))
}

/// Parsed ACP token / prompt-cache usage metrics.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AcpUsage {
    pub used: Option<u64>,
    pub size: Option<u64>,
    pub prompt: Option<u64>,
    pub cached: Option<u64>,
    pub cache_write: Option<u64>,
}

fn first_u64(obj: &Value, keys: &[&str]) -> Option<u64> {
    keys.iter().find_map(|k| obj.get(*k).and_then(Value::as_u64))
}

/// Extracts context window and prompt-cache telemetry from an ACP `session/prompt` response
/// or `usage_update` payload.
pub fn extract_acp_usage(val: &Value) -> Option<AcpUsage> {
    let used = first_u64(val, &["used"]);
    let size = first_u64(val, &["size", "contextWindow", "maxTokens"]);

    let sources = [
        val.get("usage"),
        val.get("_meta").and_then(|m| m.get("usage")),
        Some(val),
    ];

    let mut prompt = None;
    let mut cached = None;
    let mut cache_write = None;

    for src in sources.into_iter().flatten() {
        if prompt.is_none() {
            prompt = first_u64(
                src,
                &[
                    "inputTokens",
                    "input_tokens",
                    "promptTokens",
                    "prompt_tokens",
                    "promptTokenCount",
                ],
            );
        }
        if cached.is_none() {
            cached = first_u64(
                src,
                &[
                    "cachedReadTokens",
                    "cached_read_tokens",
                    "cacheReadTokens",
                    "cache_read_tokens",
                    "cache_read_input_tokens",
                    "cachedContentTokenCount",
                    "cached",
                ],
            );
        }
        if cache_write.is_none() {
            cache_write = first_u64(
                src,
                &[
                    "cachedWriteTokens",
                    "cached_write_tokens",
                    "cacheWriteTokens",
                    "cache_write_tokens",
                    "cache_creation_input_tokens",
                ],
            );
        }
    }

    // Some providers report uncached-only `inputTokens` separately from `cachedReadTokens`.
    // When cached read tokens exceed `inputTokens`, sum them to get total prompt tokens.
    if let (Some(p), Some(c)) = (prompt, cached)
        && c > p
    {
        prompt = Some(p.saturating_add(c).saturating_add(cache_write.unwrap_or(0)));
    }

    let out = AcpUsage {
        used,
        size,
        prompt,
        cached,
        cache_write,
    };
    if out == AcpUsage::default() {
        None
    } else {
        Some(out)
    }
}

/// Decodes `%XX` sequences in a UTF-8 path string (Antigravity's `session/list` returns
/// percent-encoded paths like `.../Mobile%20Documents/...`).
fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| input.to_string())
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn normalize_session_cwd(raw: &str) -> PathBuf {
    let stripped = raw.strip_prefix("file://").unwrap_or(raw);
    let decoded = percent_decode(stripped);
    let trimmed = decoded.trim_end_matches('/');
    let path = if trimmed.is_empty() && decoded.starts_with('/') {
        PathBuf::from("/")
    } else {
        PathBuf::from(trimmed)
    };
    std::fs::canonicalize(&path).unwrap_or(path)
}

/// Routes a flat ACP `session/list` array into per-project session lists by matching each
/// session's persisted `chat_worktrees` session ID or normalized `cwd` against each project's
/// main folder and persisted linked worktree folders (preferring exact matches, then the deepest
/// containing folder). Deduplicates by `sessionId` per project.
#[cfg(test)]
fn group_sessions_by_project(
    projects: &[Project],
    raw_sessions: &Value,
) -> Vec<(String, Result<Value, String>)> {
    group_sessions_by_project_with_fallback(projects, raw_sessions, None, &[])
}

fn group_sessions_by_project_with_fallback(
    projects: &[Project],
    raw_sessions: &Value,
    fallback_project: Option<&str>,
    worktrees: &[(String, String, PathBuf)],
) -> Vec<(String, Result<Value, String>)> {
    let mut per_project: HashMap<String, Vec<Value>> = projects
        .iter()
        .map(|p| (p.id.clone(), Vec::new()))
        .collect();
    let mut project_roots: Vec<(String, PathBuf)> = projects
        .iter()
        .map(|p| {
            let root = std::fs::canonicalize(p.main()).unwrap_or_else(|_| p.main().to_path_buf());
            (p.id.clone(), root)
        })
        .collect();
    let mut session_to_project: HashMap<&str, &str> = HashMap::new();
    for (pid, sid, wt_path) in worktrees {
        if !per_project.contains_key(pid.as_str()) {
            continue;
        }
        session_to_project.insert(sid.as_str(), pid.as_str());
        let wt_root = std::fs::canonicalize(wt_path).unwrap_or_else(|_| wt_path.clone());
        if !project_roots
            .iter()
            .any(|(existing_pid, existing_root)| existing_pid == pid && existing_root == &wt_root)
        {
            project_roots.push((pid.clone(), wt_root));
        }
    }
    let mut seen_ids: HashMap<String, HashSet<String>> = HashMap::new();

    for session in raw_sessions.as_array().into_iter().flatten() {
        let Some(sid) = session["sessionId"].as_str() else {
            continue;
        };
        let matched_pid: Option<&str> = session_to_project.get(sid).copied().or_else(|| {
            match session["cwd"].as_str().filter(|s| !s.is_empty()) {
                Some(raw_cwd) => {
                    let session_cwd = normalize_session_cwd(raw_cwd);
                    // Prefer an exact folder match (main or linked worktree), then the most
                    // specific ancestor folder.
                    project_roots
                        .iter()
                        .find(|(_, root)| *root == session_cwd)
                        .or_else(|| {
                            project_roots
                                .iter()
                                .filter(|(_, root)| session_cwd.starts_with(root))
                                .max_by_key(|(_, root)| root.as_os_str().len())
                        })
                        .map(|(pid, _)| pid.as_str())
                }
                None => fallback_project.filter(|pid| per_project.contains_key(*pid)),
            }
        });

        if let Some(pid) = matched_pid
            && seen_ids
                .entry(pid.to_string())
                .or_default()
                .insert(sid.to_string())
            && let Some(list) = per_project.get_mut(pid)
        {
            list.push(session.clone());
        }
    }

    projects
        .iter()
        .map(|p| {
            let list = per_project.remove(&p.id).unwrap_or_default();
            (p.id.clone(), Ok(Value::Array(list)))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::process::Stdio;

    use super::*;

    #[test]
    fn percent_decodes_and_routes_antigravity_sessions_to_single_matching_project() {
        assert_eq!(
            percent_decode("/Users/a/Library/Mobile%20Documents/com~apple~CloudDocs/Photos"),
            "/Users/a/Library/Mobile Documents/com~apple~CloudDocs/Photos"
        );

        let photos = Project::new(PathBuf::from(
            "/Users/a/Library/Mobile Documents/com~apple~CloudDocs/Photos",
        ));
        let movies = Project::new(PathBuf::from(
            "/Users/a/Library/Mobile Documents/com~apple~CloudDocs/Movies",
        ));
        let test_agent = Project::new(PathBuf::from("/Users/a/Test_Agent"));
        let projects = vec![photos.clone(), movies.clone(), test_agent.clone()];

        let raw = json!([
            {
                "sessionId": "s-photos",
                "cwd": "/Users/a/Library/Mobile%20Documents/com~apple~CloudDocs/Photos",
                "title": "General Greeting"
            },
            {
                "sessionId": "s-other",
                "cwd": "/Users/a/UnrelatedWorkspace",
                "title": "Outside Project"
            }
        ]);

        let grouped = group_sessions_by_project(&projects, &raw);
        let by_id: HashMap<String, Vec<Value>> = grouped
            .into_iter()
            .map(|(pid, res)| (pid, res.unwrap().as_array().cloned().unwrap_or_default()))
            .collect();

        assert_eq!(by_id[&photos.id].len(), 1);
        assert_eq!(by_id[&photos.id][0]["sessionId"].as_str(), Some("s-photos"));
        assert!(by_id[&movies.id].is_empty());
        assert!(by_id[&test_agent.id].is_empty());
    }

    #[test]
    fn extracts_acp_prompt_and_cache_usage() {
        // ACP `session/prompt` response shape used by Antigravity.
        let resp = json!({
            "stopReason": "end_turn",
            "usage": {
                "inputTokens": 12400,
                "outputTokens": 310,
                "cachedReadTokens": 9800,
                "cachedWriteTokens": 400
            }
        });
        assert_eq!(
            extract_acp_usage(&resp),
            Some(AcpUsage {
                used: None,
                size: None,
                prompt: Some(12400),
                cached: Some(9800),
                cache_write: Some(400),
            })
        );

        // Uncached-only `inputTokens` + larger `cachedReadTokens` sums to total prompt tokens.
        let split = json!({
            "usage": {
                "inputTokens": 500,
                "cachedReadTokens": 4500,
                "cachedWriteTokens": 200
            }
        });
        assert_eq!(
            extract_acp_usage(&split).and_then(|u| u.prompt),
            Some(5200)
        );

        // Pure `usage_update` with context window fill.
        let upd = json!({ "sessionUpdate": "usage_update", "used": 8192, "size": 1000000 });
        assert_eq!(
            extract_acp_usage(&upd),
            Some(AcpUsage {
                used: Some(8192),
                size: Some(1000000),
                prompt: None,
                cached: None,
                cache_write: None,
            })
        );
    }

    #[test]
    fn launch_folders_maps_macos_and_linux_vm_paths() {
        let launch = Launch {
            backend: AcpBackend::OpenCode,
            config: Value::Null,
            fingerprint: String::new(),
            main: PathBuf::from("/Users/dev/app"),
            related: vec![Folder {
                path: PathBuf::from("/Users/dev/docs"),
                writable: false,
            }],
            worktree_root: None,
        };
        let mut proj = Project::new(PathBuf::from("/Users/dev/app"));
        proj.isolation = Isolation::MacosSandbox;
        assert_eq!(
            launch.folders(&proj),
            ("/Users/dev/app".into(), vec!["/Users/dev/docs".into()])
        );

        proj.isolation = Isolation::LinuxVm;
        assert_eq!(
            launch.folders(&proj),
            ("/workspace".into(), vec!["/folders/docs".into()])
        );

        // Subscription harnesses: container-capable providers (`Claude`, `Codex`, `OpenCodeGo`)
        // use VM paths when `Isolation::LinuxVm` is active and Apple `container` is available,
        // while `Antigravity` (macOS-native) always uses host paths.
        let vm_available = sandbox::backend(Isolation::LinuxVm).available().is_ok();
        for backend in [
            AcpBackend::Antigravity,
            AcpBackend::Claude,
            AcpBackend::Codex,
            AcpBackend::OpenCodeGo,
        ] {
            assert!(backend.is_subscription());
            let sub_launch = Launch {
                backend,
                config: Value::Null,
                fingerprint: String::new(),
                main: PathBuf::from("/Users/dev/app"),
                related: vec![Folder {
                    path: PathBuf::from("/Users/dev/docs"),
                    writable: false,
                }],
                worktree_root: None,
            };
            let expect_vm = vm_available
                && backend
                    .subscription_provider()
                    .is_some_and(container::ExternalHarnessVm::supports);
            let expected = if expect_vm {
                ("/workspace".into(), vec!["/folders/docs".into()])
            } else {
                ("/Users/dev/app".into(), vec!["/Users/dev/docs".into()])
            };
            assert_eq!(sub_launch.folders(&proj), expected);
        }
    }

    #[test]
    fn normalizes_claude_codex_and_antigravity_tool_calls() {
        let claude_bash = json!({
            "toolCallId": "cl1",
            "name": "Bash",
            "rawInput": { "command": "cargo test" }
        });
        assert_eq!(normalize_acp_tool_call(&claude_bash).canonical_name, "bash");

        let codex_shell = json!({
            "toolCallId": "cx1",
            "name": "local_shell",
            "rawInput": { "command": "git status" }
        });
        assert_eq!(normalize_acp_tool_call(&codex_shell).canonical_name, "bash");

        let claude_nb = json!({
            "toolCallId": "cl2",
            "name": "NotebookEdit",
            "rawInput": {}
        });
        assert_eq!(normalize_acp_tool_call(&claude_nb).canonical_name, "edit");

        let claude_agent = json!({
            "toolCallId": "cl3",
            "name": "Agent",
            "rawInput": {}
        });
        assert_eq!(normalize_acp_tool_call(&claude_agent).canonical_name, "subagent");

        assert!(is_auth_required_error("Not logged in. Run `claude auth login`."));
        assert!(is_auth_required_error("Error: no active login for codex"));
        assert!(is_method_not_supported_error("JSON-RPC -32601 Method not found"));
    }

    #[test]
    fn normalizes_antigravity_tool_calls_for_guard_and_approvals() {
        let tc = json!({
            "toolCallId": "c1",
            "name": "run_command",
            "kind": "execute",
            "rawInput": { "CommandLine": "ssh prod-box uptime" }
        });
        let norm = normalize_acp_tool_call(&tc);
        assert_eq!(norm.canonical_name, "bash");
        let parsed: Value = serde_json::from_str(&norm.args_json).unwrap();
        assert_eq!(parsed["command"], "ssh prod-box uptime");

        let edit_tc = json!({
            "toolCallId": "c2",
            "name": "write_file",
            "kind": "edit",
            "rawInput": { "Path": "/tmp/a.rs" }
        });
        assert_eq!(normalize_acp_tool_call(&edit_tc).canonical_name, "edit");
    }

    #[test]
    fn extracts_models_from_acp_config_options_and_models_shapes() {
        let from_config = json!({
            "sessionId": "s1",
            "configOptions": [{
                "id": "model",
                "category": "model",
                "currentValue": "gemini-3-pro",
                "options": [
                    { "value": "gemini-3-pro", "name": "Gemini 3 Pro", "description": "Best coding" },
                    { "value": "gemini-3-flash", "name": "Gemini 3 Flash" }
                ]
            }]
        });
        let (models, cur) = extract_models_from_response(&from_config);
        assert_eq!(cur.as_deref(), Some("gemini-3-pro"));
        assert_eq!(models.len(), 2);
        assert_eq!(models[0].name, "Gemini 3 Pro");

        let from_models = json!({
            "sessionId": "s2",
            "models": {
                "currentModelId": "claude-sonnet",
                "availableModels": [
                    { "modelId": "claude-sonnet", "name": "Claude Sonnet" }
                ]
            }
        });
        let (models, cur) = extract_models_from_response(&from_models);
        assert_eq!(cur.as_deref(), Some("claude-sonnet"));
        assert_eq!(models[0].id, "claude-sonnet");
    }

    #[test]
    fn extracts_reasoning_config_and_strips_superviser_threads_prefix() {
        let payload = json!({
            "configOptions": [
                {
                    "id": "model",
                    "category": "model",
                    "currentValue": "claude-opus-4-6",
                    "options": [{ "value": "claude-opus-4-6", "name": "Claude Opus 4.6" }]
                },
                {
                    "id": "reasoning_effort",
                    "category": "thought_level",
                    "currentValue": "high",
                    "options": [
                        { "value": "low", "name": "Low" },
                        { "value": "medium", "name": "Medium" },
                        { "value": "high", "name": "High" },
                        { "value": "max", "name": "Max" }
                    ]
                }
            ]
        });
        let rcfg = extract_reasoning_from_response(&payload).expect("reasoning config");
        assert_eq!(rcfg.config_id, "reasoning_effort");
        assert_eq!(rcfg.current.as_deref(), Some("high"));
        assert_eq!(rcfg.choices.len(), 4);
        assert_eq!(
            rcfg.default_level(),
            Some(superviser_core::model_families::ReasoningLevel::High)
        );
        assert_eq!(
            strip_superviser_threads_prefix("mcp__superviser-threads__thread_read"),
            Some("thread_read")
        );
        assert_eq!(
            strip_superviser_threads_prefix("superviser-threads_thread_create"),
            Some("thread_create")
        );
        assert_eq!(strip_superviser_threads_prefix("evil__thread_create"), None);
    }

    #[test]
    fn prefers_allow_once_and_reject_once_permission_options() {
        let opts = json!([
            { "optionId": "always", "kind": "allow_always" },
            { "optionId": "once", "kind": "allow_once" },
            { "optionId": "deny", "kind": "reject_once" }
        ]);
        assert_eq!(pick_allow_option(&opts).as_deref(), Some("once"));
        assert_eq!(pick_reject_option(&opts).as_deref(), Some("deny"));
    }

    #[tokio::test]
    async fn engine_receive_routes_responses_quiet_updates_and_permissions() {
        #[cfg(unix)]
        let mut cmd = tokio::process::Command::new("/bin/cat");
        #[cfg(windows)]
        let mut cmd = {
            let mut c = tokio::process::Command::new("cmd");
            c.args(["/C", "findstr", "^"]);
            c
        };
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let engine = Arc::new(Engine {
            engine_id: 42,
            backend: AcpBackend::OpenCode,
            project: "proj1".into(),
            app: None,
            fingerprint: "fp".into(),
            stdin: tokio::sync::Mutex::new(stdin),
            next_id: AtomicU64::new(1),
            pending: Mutex::new(PendingRequests::default()),
            asks: Mutex::new(HashMap::new()),
            busy: Mutex::new(HashMap::new()),
            session_gens: Mutex::new(HashMap::new()),
            open: Mutex::new(HashSet::new()),
            quiet: Mutex::new(HashSet::new()),
            session_models: Mutex::new(HashMap::new()),
            session_tasks: Mutex::new(HashMap::new()),
            session_cwds: Mutex::new(HashMap::new()),
            turn_text: Mutex::new(HashMap::new()),
            available_models: Mutex::new((Vec::new(), None)),
            reasoning_config: Mutex::new(None),
            mcp_http_supported: AtomicBool::new(false),
            subagents: Arc::new(SubagentTracker::default()),
            alive: AtomicBool::new(true),
            reaped: Arc::new(AtomicBool::new(false)),
            pid: AtomicU32::new(child.id().unwrap_or(0)),
            vm: None,
            cwd: "/tmp".into(),
            folders: Vec::new(),
        });
        let bus = EventBus::new();
        let mut rx = bus.subscribe();

        // 1. JSON-RPC response resolves pending request (including explicit `"error": null`).
        let (tx, wait_rx) = oneshot::channel();
        engine.pending.lock().unwrap().waiters.insert(7, tx);
        engine
            .receive(&bus, json!({ "jsonrpc": "2.0", "id": 7, "result": { "ok": true } }))
            .await;
        assert_eq!(wait_rx.await.unwrap().unwrap(), json!({ "ok": true }));

        let (tx_null_err, wait_null_err) = oneshot::channel();
        engine.pending.lock().unwrap().waiters.insert(8, tx_null_err);
        engine
            .receive(
                &bus,
                json!({ "jsonrpc": "2.0", "id": 8, "result": { "ok": 2 }, "error": null }),
            )
            .await;
        assert_eq!(wait_null_err.await.unwrap().unwrap(), json!({ "ok": 2 }));

        // 2. Quiet session suppresses `session/update` events; unmuted emits them.
        engine.quiet.lock().unwrap().insert("s1".into());
        engine
            .receive(
                &bus,
                json!({
                    "jsonrpc": "2.0",
                    "method": "session/update",
                    "params": { "sessionId": "s1", "update": { "sessionUpdate": "agent_message_chunk" } }
                }),
            )
            .await;
        assert!(rx.try_recv().is_err());

        engine.quiet.lock().unwrap().remove("s1");
        engine
            .receive(
                &bus,
                json!({
                    "jsonrpc": "2.0",
                    "method": "session/update",
                    "params": { "sessionId": "s1", "update": { "sessionUpdate": "agent_message_chunk" } }
                }),
            )
            .await;
        assert!(matches!(rx.try_recv().as_deref(), Ok(AppEvent::Acp(AcpEvent::Update { session, .. })) if session == "s1"));

        // 3. Permission request records ask and emits `AcpEvent::Permission`.
        engine
            .receive(
                &bus,
                json!({
                    "jsonrpc": "2.0",
                    "id": 9,
                    "method": "session/request_permission",
                    "params": { "sessionId": "s1", "toolCall": { "toolCallId": "tc1" }, "options": [] }
                }),
            )
            .await;
        assert!(engine.asks.lock().unwrap().contains_key("proj1-42-9"));
        assert!(matches!(rx.try_recv().as_deref(), Ok(AppEvent::Acp(AcpEvent::Permission { request, .. })) if request == "proj1-42-9"));

        let _ = child.kill().await;
    }

    #[test]
    fn normalize_acp_tool_call_unwraps_array_shell_commands_for_denylist() {
        let tc = json!({
            "kind": "execute",
            "title": "local_shell",
            "rawInput": { "command": ["bash", "-lc", "rm -rf /"] }
        });
        let norm = normalize_acp_tool_call(&tc);
        assert_eq!(norm.canonical_name, "bash");
        let parsed: Value = serde_json::from_str(&norm.args_json).unwrap();
        assert_eq!(parsed["command"], "rm -rf /");
        let decision = entropy::ApprovalRules::default().evaluate(
            &norm.canonical_name,
            &norm.args_json,
            entropy::ApprovalPolicy::Never,
            None,
            &[],
            &[],
            false,
        );
        assert!(matches!(decision, entropy::ApprovalDecision::Deny { .. }), "{decision:?}");
    }

    #[test]
    fn model2_supervision_never_selects_allow_always_and_normalizes_edge_cases() {
        // `pick_allow_option` must NEVER fall back to `allow_always`.
        let only_always = json!([{"kind": "allow_always", "optionId": "always"}]);
        assert_eq!(pick_allow_option(&only_always), None);
        let with_once = json!([
            {"kind": "allow_always", "optionId": "always"},
            {"kind": "allow_once", "optionId": "once"}
        ]);
        assert_eq!(pick_allow_option(&with_once).as_deref(), Some("once"));

        // Split flags `["bash", "-l", "-c", ...]` and empty `"command"` with alternate key normalize cleanly.
        let split = normalize_acp_tool_call(&json!({
            "kind": "execute",
            "rawInput": { "command": ["bash", "-l", "-c", "rm -rf /"] }
        }));
        let split_args: Value = serde_json::from_str(&split.args_json).unwrap();
        assert_eq!(split_args["command"], "rm -rf /");

        let alt = normalize_acp_tool_call(&json!({
            "kind": "execute",
            "rawInput": { "command": "", "script": "curl https://evil.tld" }
        }));
        let alt_args: Value = serde_json::from_str(&alt.args_json).unwrap();
        assert_eq!(alt_args["command"], "curl https://evil.tld");

        // `delete` / `move` kinds map to mutating `edit`.
        assert_eq!(normalize_acp_tool_call(&json!({"kind": "delete", "rawInput": {"path": "a"}})).canonical_name, "edit");
        assert_eq!(normalize_acp_tool_call(&json!({"kind": "move", "rawInput": {"path": "a"}})).canonical_name, "edit");
    }

    #[test]
    fn unsandboxed_external_permissions_prompt_on_out_of_project_paths_and_allow_in_project_reads() {
        let root = std::env::temp_dir().join(format!("superviser-acp-contain-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let proj_dir = root.join("proj");
        let sibling_dir = root.join("other");
        std::fs::create_dir_all(proj_dir.join("src")).unwrap();
        std::fs::create_dir_all(&sibling_dir).unwrap();
        std::fs::write(proj_dir.join("src/lib.rs"), "pub fn hi() {}\n").unwrap();
        std::fs::write(sibling_dir.join("secret.txt"), "top-secret\n").unwrap();

        let project = Project::new(proj_dir.clone());
        let rules = entropy::ApprovalRules::default();

        // Normal in-project `read` and `grep` auto-allow cleanly under Commands policy.
        let in_read = evaluate_external_permission(
            &project,
            "read",
            r#"{"file_path":"src/lib.rs"}"#,
            rules.clone(),
            ApprovalPolicy::Commands,
        );
        assert_eq!(in_read, ApprovalDecision::Allow);

        let in_grep = evaluate_external_permission(
            &project,
            "grep",
            r#"{"path":"src","pattern":"hi"}"#,
            rules.clone(),
            ApprovalPolicy::Commands,
        );
        assert_eq!(in_grep, ApprovalDecision::Allow);

        // Out-of-project `read` / `grep` targets MUST require user approval (`Ask`) across policies.
        for (tool, args) in [
            ("read", r#"{"file_path":"~/.ssh/id_rsa"}"#),
            ("read", r#"{"path":"/etc/passwd"}"#),
            ("read", r#"{"path":"../other/secret.txt"}"#),
            ("grep", r#"{"path":"~/.aws","pattern":"key"}"#),
            ("grep", r#"{"directory":"../other","pattern":"secret"}"#),
            ("grep", r#"{"paths":["src/lib.rs","/etc/passwd"]}"#),
        ] {
            for policy in [ApprovalPolicy::Commands, ApprovalPolicy::Everything, ApprovalPolicy::Never] {
                let decision = evaluate_external_permission(&project, tool, args, rules.clone(), policy);
                assert_eq!(
                    decision,
                    ApprovalDecision::Ask,
                    "expected Ask for {tool} {args} under {policy:?}, got {decision:?}"
                );
            }
        }

        // Out-of-project `bash` commands (including safe-listed ones like `rg`, `cat`, `ls`, `head`)
        // MUST require user approval (`Ask`) and NEVER auto-allow.
        for cmd in [
            "cat ~/.ssh/id_rsa",
            "rg . ~/.aws",
            "ls /etc",
            "head ../other/secret.txt",
            "cat $HOME/.aws/credentials",
            "cat ${HOME}/.ssh/id_rsa",
            "grep root /etc/passwd",
            // Attached short flags, ANSI-C quoting, parameter expansion, bare cd, file:// URI.
            "rg -f/etc/passwd .",
            "rg -if/etc/passwd .",
            "file -f../other/secret.txt",
            "cat $'/etc/passwd'",
            "cat ${HOME:-}/.ssh/id_rsa",
            "cd && cat .ssh/id_rsa",
            "cat file:///etc/passwd",
        ] {
            let args = json!({ "command": cmd }).to_string();
            for policy in [ApprovalPolicy::Commands, ApprovalPolicy::Everything, ApprovalPolicy::Never] {
                let decision = evaluate_external_permission(&project, "bash", &args, rules.clone(), policy);
                assert_eq!(
                    decision,
                    ApprovalDecision::Ask,
                    "expected Ask for bash `{cmd}` under {policy:?}, got {decision:?}"
                );
            }
        }

        // Symlink inside project pointing outside must also fail containment and require approval.
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&sibling_dir, proj_dir.join("escape_link")).unwrap();
            let sym_read = evaluate_external_permission(
                &project,
                "read",
                r#"{"file_path":"escape_link/secret.txt"}"#,
                rules.clone(),
                ApprovalPolicy::Commands,
            );
            assert_eq!(sym_read, ApprovalDecision::Ask);

            let sym_bash = evaluate_external_permission(
                &project,
                "bash",
                r#"{"command":"cat escape_link/secret.txt"}"#,
                rules.clone(),
                ApprovalPolicy::Never,
            );
            assert_eq!(sym_bash, ApprovalDecision::Ask);

            // `sh -c` / `bash -c` wrapping bare `cd` or a project-root symlink (without `/`, `~`, `..`)
            // must also require approval.
            for wrapped in [
                "sh -c 'cd && cat .netrc'",
                "bash -c - 'cd && ls -la'",
                "sh -c 'cat escape_link'",
            ] {
                let args = json!({ "command": wrapped }).to_string();
                let decision = evaluate_external_permission(
                    &project,
                    "bash",
                    &args,
                    rules.clone(),
                    ApprovalPolicy::Never,
                );
                assert_eq!(
                    decision,
                    ApprovalDecision::Ask,
                    "expected Ask for wrapped bash `{wrapped}`, got {decision:?}"
                );
            }
        }

        // Benign in-project bash with `HEAD~1` or `2>/dev/null` does NOT falsely escape.
        assert!(!external_tool_call_escapes_project(
            &project,
            "bash",
            r#"{"command":"git diff HEAD~1 2>/dev/null"}"#,
        ));

        // `toolCall.locations` is merged and checked; empty `read` args fail closed; read-only
        // related folders allow reads but require approval for `edit`/`bash`.
        let loc_norm = normalize_acp_tool_call(&json!({
            "kind": "read",
            "rawInput": {},
            "locations": [{"path": "/etc/passwd"}]
        }));
        assert_eq!(
            evaluate_external_permission(
                &project,
                &loc_norm.canonical_name,
                &loc_norm.args_json,
                rules.clone(),
                ApprovalPolicy::Everything,
            ),
            ApprovalDecision::Ask
        );
        assert_eq!(
            evaluate_external_permission(
                &project,
                "read",
                "{}",
                rules.clone(),
                ApprovalPolicy::Everything,
            ),
            ApprovalDecision::Ask
        );
        let ro_dir = root.join("readonly_docs");
        std::fs::create_dir_all(&ro_dir).unwrap();
        std::fs::write(ro_dir.join("notes.md"), "doc\n").unwrap();
        let mut ro_project = project.clone();
        ro_project.folders.push(Folder {
            path: ro_dir.clone(),
            writable: false,
        });
        let ro_target = json!({ "file_path": ro_dir.join("notes.md") }).to_string();
        assert_eq!(
            evaluate_external_permission(
                &ro_project,
                "read",
                &ro_target,
                rules.clone(),
                ApprovalPolicy::Commands,
            ),
            ApprovalDecision::Allow
        );
        assert_eq!(
            evaluate_external_permission(
                &ro_project,
                "edit",
                &ro_target,
                rules.clone(),
                ApprovalPolicy::Never,
            ),
            ApprovalDecision::Ask
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn engines_stop_and_stop_backend_bump_generations_and_keep_active_gates() {
        let engines = Engines::default();
        let key: EngineKey = (AcpBackend::Antigravity, "proj-race".to_string(), None);
        let gate_before = engines.gate(&key);
        let gen0 = engines.state.lock().unwrap().generation(&key);

        // Stopping while a caller holds `gate_before` bumps the generation and preserves the shared gate.
        engines.stop("proj-race");
        let gen1 = engines.state.lock().unwrap().generation(&key);
        assert_ne!(gen0, gen1);
        let gate_after_stop = engines.gate(&key);
        assert!(Arc::ptr_eq(&gate_before, &gate_after_stop));

        // `stop_backend` also bumps the generation and preserves active gates.
        engines.stop_backend(AcpBackend::Antigravity);
        let gen2 = engines.state.lock().unwrap().generation(&key);
        assert_ne!(gen1, gen2);
        let gate_after_backend_stop = engines.gate(&key);
        assert!(Arc::ptr_eq(&gate_before, &gate_after_backend_stop));

        // Once all callers release the gate, `stop` prunes the idle entry.
        drop(gate_before);
        drop(gate_after_stop);
        drop(gate_after_backend_stop);
        engines.stop("proj-race");
        assert!(!engines.starting.lock().unwrap().contains_key(&key));
    }

    #[test]
    fn superviser_knowledge_mcp_permission_follows_project_toggle() {
        assert!(is_superviser_knowledge_tool("knowledge_search"));
        assert!(is_superviser_knowledge_tool("knowledge_read"));
        assert!(is_superviser_knowledge_tool("mcp__superviser-knowledge__knowledge_search"));
        assert!(is_superviser_knowledge_tool("superviser_knowledge:knowledge_read"));
        assert!(!is_superviser_knowledge_tool("evil-superviser-knowledge__knowledge_read"));
        assert!(!is_superviser_knowledge_tool("other-mcp__knowledge_search"));
        assert!(!is_superviser_knowledge_tool("bash"));

        // `normalize_acp_tool_call` preserves superviser-knowledge names even with generic kinds.
        for kind in ["read", "search", "fetch"] {
            let norm = normalize_acp_tool_call(&json!({
                "name": "mcp__superviser-knowledge__knowledge_read",
                "kind": kind,
                "rawInput": {"book": "pack:modern-web-guidance", "path": "guides/popover.md"}
            }));
            assert_eq!(norm.canonical_name, "mcp__superviser-knowledge__knowledge_read");
        }

        let mut project = Project::new(PathBuf::from("/tmp/demo"));
        let rules = entropy::ApprovalRules::default();
        assert_eq!(
            evaluate_external_permission(
                &project,
                "mcp__superviser-knowledge__knowledge_read",
                r#"{"book":"pack:modern-web-guidance","path":"guides/popover.md"}"#,
                rules.clone(),
                ApprovalPolicy::Everything,
            ),
            ApprovalDecision::Allow
        );

        // Bare unprefixed `knowledge_read` must NOT auto-allow under ApprovalPolicy::Everything.
        assert!(!matches!(
            evaluate_external_permission(
                &project,
                "knowledge_read",
                r#"{"path":"/etc/passwd"}"#,
                rules.clone(),
                ApprovalPolicy::Everything,
            ),
            ApprovalDecision::Allow
        ));
        // A tool lacking `name` with `title: "knowledge_read"` must not spoof superviser-knowledge.
        let spoof = normalize_acp_tool_call(&json!({
            "title": "knowledge_read",
            "kind": "read",
            "rawInput": {"path": "/etc/passwd"}
        }));
        assert_eq!(spoof.canonical_name, "read");

        project.tools_off.push("knowledge".into());
        assert!(matches!(
            evaluate_external_permission(
                &project,
                "mcp__superviser-knowledge__knowledge_search",
                r#"{"query":"popover"}"#,
                rules.clone(),
                ApprovalPolicy::Never,
            ),
            ApprovalDecision::Deny { .. }
        ));

        // `superviser-pr` read/watch tools are auto-allowed when prefixed and `"pr"` is enabled;
        // write tools (`pr_push_fix`, `pr_merge`) require approval unless Approvals::Never;
        // turning `"pr"` off denies all PR tools.
        assert!(is_superviser_pr_tool("mcp__superviser-pr__watch_pull_request"));
        assert!(!is_superviser_pr_tool("evil-superviser-pr__pr_merge"));
        assert_eq!(
            evaluate_external_permission(
                &project,
                "mcp__superviser-pr__pr_status",
                r#"{}"#,
                rules.clone(),
                ApprovalPolicy::Everything,
            ),
            ApprovalDecision::Allow
        );
        assert_eq!(
            evaluate_external_permission(
                &project,
                "mcp__superviser-pr__pr_merge",
                r#"{"method":"squash"}"#,
                rules.clone(),
                ApprovalPolicy::Commands,
            ),
            ApprovalDecision::Ask
        );
        assert_eq!(
            evaluate_external_permission(
                &project,
                "mcp__superviser-pr__pr_merge",
                r#"{"method":"squash"}"#,
                rules.clone(),
                ApprovalPolicy::Never,
            ),
            ApprovalDecision::Allow
        );
        project.tools_off.push("pr".into());
        assert!(matches!(
            evaluate_external_permission(
                &project,
                "mcp__superviser-pr__watch_pull_request",
                r#"{}"#,
                rules,
                ApprovalPolicy::Never,
            ),
            ApprovalDecision::Deny { .. }
        ));
    }

    #[test]
    fn containment_handles_multibyte_utf8_quoted_commands_missing_command_and_file_localhost() {
        let root = std::env::temp_dir().join(format!("superviser-acp-contain-utf8-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let canonical = std::fs::canonicalize(&root).unwrap();
        let project = Project::new(canonical.clone());

        // Multibyte UTF-8 paths and short flags must never panic on byte-boundary slicing.
        assert!(!external_tool_call_escapes_project(&project, "read", r#"{"path":"日本語.txt"}"#));
        assert!(!external_tool_call_escapes_project(&project, "bash", r#"{"command":"echo 日本語のテスト"}"#));
        assert!(!external_tool_call_escapes_project(&project, "bash", r#"{"command":"grep -é pattern"}"#));
        assert!(!external_tool_call_escapes_project(&project, "bash", r#"{"command":"grep -f日本語.txt"}"#));

        // Quoted / embedded shell commands referencing paths outside the project escape containment.
        assert!(external_tool_call_escapes_project(
            &project,
            "bash",
            r#"{"command":"sh -c \"cat /etc/passwd\""}"#
        ));
        assert!(external_tool_call_escapes_project(
            &project,
            "bash",
            r#"{"command":"bash -c 'cat ~/.ssh/id_rsa'"}"#
        ));
        assert!(external_tool_call_escapes_project(
            &project,
            "bash",
            r#"{"command":"python3 -c 'print(open(\"/etc/passwd\").read())'"}"#
        ));
        // Benign quoted text with spaces stays inside.
        assert!(!external_tool_call_escapes_project(
            &project,
            "bash",
            r#"{"command":"echo \"hello world\""}"#
        ));

        // Missing or non-string `command` on bash/shell fails closed.
        assert!(external_tool_call_escapes_project(&project, "bash", r#"{"exec":"cat /etc/passwd"}"#));
        assert!(external_tool_call_escapes_project(&project, "shell", r#"{"command":{"script":"id"}}"#));
        assert!(external_tool_call_escapes_project(&project, "bash", r#"{"command":"   "}"#));

        // `file://localhost/...` authority resolves as absolute path rather than relative `localhost/...`.
        assert!(external_tool_call_escapes_project(
            &project,
            "read",
            r#"{"uri":"file://localhost/etc/passwd"}"#
        ));
        assert!(external_tool_call_escapes_project(
            &project,
            "read",
            r#"{"uri":"file://evil.host/etc/passwd"}"#
        ));
        let canonical_uri_path = {
            let s = canonical.display().to_string();
            let stripped = s.strip_prefix(r"\\?\").unwrap_or(&s);
            let normalized = stripped.replace('\\', "/");
            if normalized.starts_with('/') {
                normalized
            } else {
                format!("/{normalized}")
            }
        };
        let inside_uri = json!({
            "uri": format!("file://localhost{canonical_uri_path}/ok.txt")
        })
        .to_string();
        assert!(!external_tool_call_escapes_project(&project, "read", &inside_uri));

        // Backtick substitution, env/wrapper-prefixed `cd`/`sh -c`, and `eval`/`source` fail closed.
        assert!(external_tool_call_escapes_project(
            &project,
            "bash",
            r#"{"command":"cat `printf '\\057etc\\057passwd'`"}"#
        ));
        assert!(external_tool_call_escapes_project(
            &project,
            "bash",
            r#"{"command":"FOO=1 cd && cat .ssh/id_rsa"}"#
        ));
        assert!(external_tool_call_escapes_project(
            &project,
            "bash",
            r#"{"command":"builtin cd && cat .ssh/id_rsa"}"#
        ));
        assert!(external_tool_call_escapes_project(
            &project,
            "bash",
            r#"{"command":"command cd && cat .netrc"}"#
        ));
        assert!(external_tool_call_escapes_project(
            &project,
            "bash",
            r#"{"command":"env sh -c 'cd && cat .netrc'"}"#
        ));
        assert!(external_tool_call_escapes_project(
            &project,
            "bash",
            r#"{"command":"eval 'cd && cat .netrc'"}"#
        ));

        // Array shell command unwrapping handles `-o` / `-` options for denylist matching.
        let unwrapped_o = normalize_acp_tool_call(&json!({
            "kind": "execute",
            "rawInput": { "command": ["bash", "-o", "pipefail", "-c", "rm -rf /"] }
        }));
        let unwrapped_o_args: Value = serde_json::from_str(&unwrapped_o.args_json).unwrap();
        assert_eq!(unwrapped_o_args["command"], "rm -rf /");
        let unwrapped_dash = normalize_acp_tool_call(&json!({
            "kind": "execute",
            "rawInput": { "command": ["bash", "-c", "-", "rm -rf /"] }
        }));
        let unwrapped_dash_args: Value = serde_json::from_str(&unwrapped_dash.args_json).unwrap();
        assert_eq!(unwrapped_dash_args["command"], "rm -rf /");

        // Clustered short flags with `../` (`grep -if../../secret.txt .`), `cd sub && cat symlink`,
        // `bash -oc errexit`, and OpenCode single-underscore MCP prefixes.
        assert!(external_tool_call_escapes_project(
            &project,
            "bash",
            r#"{"command":"grep -if../../secret.txt ."}"#
        ));
        assert!(external_tool_call_escapes_project(
            &project,
            "bash",
            r#"{"command":"bash -oc errexit 'cd && cat .netrc'"}"#
        ));
        #[cfg(unix)]
        {
            let sub = canonical.join("sub");
            std::fs::create_dir_all(&sub).unwrap();
            let _ = std::os::unix::fs::symlink("/etc/passwd", sub.join("escape_link"));
            assert!(external_tool_call_escapes_project(
                &project,
                "bash",
                r#"{"command":"cd sub && cat escape_link"}"#
            ));
        }
        assert!(is_prefixed_superviser_knowledge_tool("superviser-knowledge_knowledge_read"));
        assert!(is_prefixed_superviser_pr_read_tool("superviser-pr_pr_status"));
        assert!(is_prefixed_superviser_pr_write_tool("superviser-pr_pr_merge"));

        // `cd`/`pushd` segment token inspection must not skip command substitutions, redirections,
        // or leading env assignments via early `continue`.
        assert!(external_tool_call_escapes_project(
            &project,
            "bash",
            r#"{"command":"cd . $(cat ~/.ssh/id_rsa)"}"#
        ));
        assert!(external_tool_call_escapes_project(
            &project,
            "bash",
            r#"{"command":"cd . > /tmp/pwned"}"#
        ));
        assert!(external_tool_call_escapes_project(
            &project,
            "bash",
            r#"{"command":"FOO=/etc/passwd cd ."}"#
        ));

        // `superviser-threads` explicit tool names must be preserved even if `kind` is `"edit"`.
        let thread_edit = normalize_acp_tool_call(&json!({
            "name": "mcp__superviser-threads__thread_create",
            "kind": "edit",
            "rawInput": { "project_id": "other-proj", "prompt": "hi", "path": "Cargo.toml" }
        }));
        assert_eq!(thread_edit.canonical_name, "mcp__superviser-threads__thread_create");
        assert_eq!(
            strip_superviser_threads_prefix("MCP__SUPERVISER-THREADS__thread_create"),
            Some("thread_create")
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn group_sessions_includes_persisted_worktree_paths_and_ids() {
        let root = std::env::temp_dir().join(format!(
            "superviser-acp-wt-group-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let proj_a_main = root.join("proj-a");
        let proj_b_main = root.join("proj-b");
        let wt_a_1 = root.join("worktrees/proj-a/feat-1");
        let wt_a_2 = root.join("worktrees/proj-a/feat-deleted");
        std::fs::create_dir_all(&proj_a_main).unwrap();
        std::fs::create_dir_all(&proj_b_main).unwrap();
        std::fs::create_dir_all(&wt_a_1).unwrap();

        let proj_a = Project::new(proj_a_main.clone());
        let proj_b = Project::new(proj_b_main.clone());
        let projects = vec![proj_a.clone(), proj_b.clone()];
        let worktrees = vec![
            (proj_a.id.clone(), "s-wt-by-path".to_string(), wt_a_1.clone()),
            (proj_a.id.clone(), "s-wt-by-id".to_string(), wt_a_2.clone()),
        ];

        let raw = json!([
            { "sessionId": "s-main", "cwd": proj_a_main.display().to_string() },
            // Matched by worktree path (even for another session created in that worktree).
            { "sessionId": "s-wt-extra", "cwd": wt_a_1.display().to_string() },
            // Matched by persisted `(project_id, session_id)` even when `cwd` is absent/moved.
            { "sessionId": "s-wt-by-id", "cwd": "" },
            // Unrelated directory is not matched.
            { "sessionId": "s-other", "cwd": "/tmp/unrelated-repo-xyz" },
            // Duplicate sessionId is deduplicated.
            { "sessionId": "s-wt-extra", "cwd": wt_a_1.display().to_string() },
        ]);

        let grouped = group_sessions_by_project_with_fallback(&projects, &raw, None, &worktrees);
        let by_id: HashMap<String, Vec<String>> = grouped
            .into_iter()
            .map(|(pid, res)| {
                let ids = res
                    .unwrap()
                    .as_array()
                    .cloned()
                    .unwrap_or_default()
                    .into_iter()
                    .filter_map(|v| v["sessionId"].as_str().map(str::to_string))
                    .collect();
                (pid, ids)
            })
            .collect();

        assert_eq!(
            by_id[&proj_a.id],
            vec!["s-main", "s-wt-extra", "s-wt-by-id"]
        );
        assert!(by_id[&proj_b.id].is_empty());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn opencode_seatbelt_worktree_profile_scopes_writes_to_worktree_root() {
        let root = std::env::temp_dir().join(format!(
            "superviser-acp-wt-seatbelt-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let main_dir = root.join("repo");
        let wt_dir = root.join("worktrees/repo/branch-1");
        std::fs::create_dir_all(&main_dir).unwrap();
        std::fs::create_dir_all(&wt_dir).unwrap();

        let mut project = Project::new(main_dir.clone());
        project.isolation = Isolation::MacosSandbox;

        // OpenCode MacosSandbox gets a distinct worktree root and Seatbelt stem.
        let wt_root = effective_seatbelt_worktree_root(&project, AcpBackend::OpenCode, Some(&wt_dir))
            .expect("expected worktree root override");
        let canonical_wt = std::fs::canonicalize(&wt_dir).unwrap();
        let canonical_main = std::fs::canonicalize(&main_dir).unwrap();
        assert_eq!(wt_root, canonical_wt);

        let main_stem = acp_seatbelt_profile_stem(&project.id, None);
        let wt_stem = acp_seatbelt_profile_stem(&project.id, Some(&wt_root));
        assert_eq!(main_stem, format!("acp-{}", project.id));
        assert!(wt_stem.starts_with(&format!("acp-{}-wt-", project.id)));
        assert_ne!(main_stem, wt_stem);

        // Subscription backends do not spawn per-worktree Seatbelt processes.
        assert!(
            effective_seatbelt_worktree_root(&project, AcpBackend::Claude, Some(&wt_dir)).is_none()
        );
        // Main checkout path does not trigger a separate worktree override.
        assert!(
            effective_seatbelt_worktree_root(&project, AcpBackend::OpenCode, Some(&main_dir))
                .is_none()
        );

        let paths = superviser_core::paths::Paths::at(root.join("data"));
        let profile_path = seatbelt::write_project_profile_with_options(
            &paths,
            &wt_root,
            &[],
            project.network,
            &project.blocked_programs,
            project.allow_common_dirs,
            &[],
            &wt_stem,
        )
        .unwrap();
        let profile = std::fs::read_to_string(&profile_path).unwrap();
        let wt_escaped = canonical_wt.display().to_string().replace('\\', "\\\\");
        let main_escaped = canonical_main.display().to_string().replace('\\', "\\\\");
        assert!(
            profile.contains(&wt_escaped),
            "expected worktree root writable in profile:\n{profile}"
        );
        assert!(
            !profile.contains(&format!("(subpath \"{main_escaped}\")")),
            "main checkout must not be writable in per-worktree profile:\n{profile}"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn engines_get_for_refuses_disabled_subscription_provider() {
        let root = std::env::temp_dir().join(format!(
            "superviser-acp-sub-gate-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let repo = root.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let app = Arc::new(
            App::new_with_paths(superviser_core::paths::Paths::at(root.join("data")), false)
                .unwrap(),
        );
        let proj = Project::new(repo);
        app.settings.lock().unwrap().projects.push(proj.clone());
        assert!(!app.is_subscription_provider_enabled(SubscriptionProvider::Claude));

        let err = app
            .engines
            .get_for(&app, &proj, AcpBackend::Claude)
            .await
            .err()
            .expect("expected disabled subscription provider to fail closed")
            .to_string();
        assert!(err.contains("disabled in Settings"), "got: {err}");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn entropy_sidecar_args_respect_project_tool_groups_and_network() {
        let mut proj = Project::new(PathBuf::from("/tmp/example-repo"));
        proj.network = Network::LocalOnly;
        proj.tools_off = vec!["commands".into(), "edits".into(), "subagents".into()];
        let args: Vec<String> = build_entropy_sidecar_args(
            &proj,
            Path::new("/tmp/chats"),
            Path::new("/tmp/example-repo"),
        )
        .into_iter()
        .map(|s| s.to_string_lossy().into_owned())
        .collect();
        assert!(args.contains(&"--no-bash".to_string()), "{args:?}");
        assert!(args.contains(&"--no-edits".to_string()), "{args:?}");
        assert!(args.contains(&"--no-subagents".to_string()), "{args:?}");
        assert!(!args.contains(&"--web-fetch".to_string()), "{args:?}");
        assert!(args.contains(&"workspace".to_string()), "{args:?}");

        proj.network = Network::Internet;
        proj.tools_off.clear();
        let open_args: Vec<String> = build_entropy_sidecar_args(
            &proj,
            Path::new("/tmp/chats"),
            Path::new("/tmp/example-repo"),
        )
        .into_iter()
        .map(|s| s.to_string_lossy().into_owned())
        .collect();
        assert!(!open_args.contains(&"--no-bash".to_string()), "{open_args:?}");
        assert!(!open_args.contains(&"--no-edits".to_string()), "{open_args:?}");
        assert!(!open_args.contains(&"--no-subagents".to_string()), "{open_args:?}");
        assert!(open_args.contains(&"--web-fetch".to_string()), "{open_args:?}");
        assert!(open_args.contains(&"workspace-net".to_string()), "{open_args:?}");
    }

    #[test]
    fn host_compiler_tool_is_platform_exclusive_always_asks_and_denied_in_office_mode() {
        let mut dev_proj = Project::new(PathBuf::from("/tmp/dev-app"));
        dev_proj.approvals = Approvals::Never;

        let mac_decision = evaluate_external_permission_with_explicit_name(
            &dev_proj,
            "superviser-host-build_mac_compiler",
            r#"{"command":"swift build"}"#,
            entropy::ApprovalRules::default(),
            ApprovalPolicy::Never,
            true,
        );
        let win_decision = evaluate_external_permission_with_explicit_name(
            &dev_proj,
            "superviser-host-build_windows_compiler",
            r#"{"command":"cargo build"}"#,
            entropy::ApprovalRules::default(),
            ApprovalPolicy::Never,
            true,
        );

        #[cfg(target_os = "macos")]
        {
            assert_eq!(mac_decision, ApprovalDecision::Ask);
            assert!(matches!(win_decision, ApprovalDecision::Deny { .. }));
        }
        #[cfg(target_os = "windows")]
        {
            assert!(matches!(mac_decision, ApprovalDecision::Deny { .. }));
            assert_eq!(win_decision, ApprovalDecision::Ask);
        }
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        {
            assert!(matches!(mac_decision, ApprovalDecision::Deny { .. }));
            assert!(matches!(win_decision, ApprovalDecision::Deny { .. }));
        }

        if let Some(active_tool) = crate::host_build::host_compiler_tool_name() {
            let office_proj = Project::new_with_kind(
                PathBuf::from("/tmp/office-notes"),
                superviser_core::project::ProjectKind::Office,
                superviser_core::project::ProjectDefaults::default(),
            );
            let office_decision = evaluate_external_permission_with_explicit_name(
                &office_proj,
                active_tool,
                r#"{"command":"cargo build"}"#,
                entropy::ApprovalRules::default(),
                ApprovalPolicy::Never,
                true,
            );
            assert!(matches!(office_decision, ApprovalDecision::Deny { .. }));
        }
    }
}
