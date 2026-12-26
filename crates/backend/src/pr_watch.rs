//! Host-side GitHub Pull Request Watcher, auto-fix / auto-merge engine, Entropy [`ToolProvider`],
//! and stateless Streamable HTTP MCP endpoint for ACP harnesses.
//!
//! All `gh` / `git push` / `gh pr merge` commands execute on the host (never inside the agent's
//! Seatbelt or Linux VM sandbox) so SSH keys and GitHub credentials never cross the sandbox
//! boundary. Agents can inspect PR status & failed CI logs, start/stop watches, and invoke
//! gated host-side push/merge tools subject to per-watch opt-in policies and user approvals.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, bail};
use entropy::{ApprovalPolicy, OutputCallback, ToolProvider};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use superviser_core::hardware::SystemMemorySnapshot;
use superviser_core::installed::InstalledModel;
use superviser_core::project::{Approvals, Project};
use tokio::sync::{Notify, watch};

use crate::acp::AcpBackend;
use crate::agent::{self, TurnOptions};
use crate::events::{AppEvent, EventBus};
use crate::git::{self, CiSummary, PrMergeMethod, PrSnapshot};
use crate::state::{App, McpEndpointKind};

pub const TOOL_PR_STATUS: &str = "pr_status";
pub const TOOL_PR_CI_LOGS: &str = "pr_ci_logs";
pub const TOOL_WATCH_PR: &str = "watch_pull_request";
pub const TOOL_UNWATCH_PR: &str = "unwatch_pull_request";
pub const TOOL_PR_PUSH_FIX: &str = "pr_push_fix";
pub const TOOL_PR_MERGE: &str = "pr_merge";

pub const ALL_PR_TOOL_NAMES: &[&str] = &[
    TOOL_PR_STATUS,
    TOOL_PR_CI_LOGS,
    TOOL_WATCH_PR,
    TOOL_UNWATCH_PR,
    TOOL_PR_PUSH_FIX,
    TOOL_PR_MERGE,
];

const POLL_INTERVAL: Duration = Duration::from_secs(25);
/// Grace window after launching a fix turn before checking whether the fix thread is still busy.
const FIXING_STALE_GRACE_SECS: u64 = 15;
const DEFAULT_MAX_FIX_ATTEMPTS: u32 = 3;
const MAX_FIX_ATTEMPTS_LIMIT: u32 = 10;
const AUTO_FIX_LOG_CHARS: usize = 8_000;
const WATCH_STORE_FILENAME: &str = "pr-watches.json";

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn default_true() -> bool {
    true
}

fn default_max_fix_attempts() -> u32 {
    DEFAULT_MAX_FIX_ATTEMPTS
}

/// Where automated CI / conflict / review fixes should run.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrFixTarget {
    /// Wake or steer the watched chat thread directly.
    #[default]
    CurrentThread,
    /// Spawn a fresh chat thread (inheriting the project & worktree) dedicated to the fix.
    NewThread,
}

impl PrFixTarget {
    pub fn label(self) -> &'static str {
        match self {
            Self::CurrentThread => "Current thread",
            Self::NewThread => "New thread",
        }
    }

    pub fn parse_str(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "current" | "current_thread" | "same" | "this" => Some(Self::CurrentThread),
            "new" | "new_thread" | "separate" => Some(Self::NewThread),
            _ => None,
        }
    }
}

/// What the PR watcher does when CI fails, changes are requested, or merge conflicts appear.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrFailureAction {
    #[default]
    NotifyOnly,
    AutoFix,
}

impl PrFailureAction {
    pub fn label(self) -> &'static str {
        match self {
            Self::NotifyOnly => "Notify only",
            Self::AutoFix => "Auto-fix",
        }
    }

    pub fn parse_str(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "notify" | "notify_only" | "off" => Some(Self::NotifyOnly),
            "auto_fix" | "autofix" | "fix" => Some(Self::AutoFix),
            _ => None,
        }
    }
}

/// What the PR watcher does when CI passes and the PR is ready to merge.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrSuccessAction {
    #[default]
    NotifyOnly,
    /// Wakes the watched agent thread with the green status so it can review/merge.
    NotifyAgent,
    /// Automatically merges the PR on the host via `gh pr merge`.
    AutoMerge,
}

impl PrSuccessAction {
    pub fn label(self) -> &'static str {
        match self {
            Self::NotifyOnly => "Notify only",
            Self::NotifyAgent => "Notify agent",
            Self::AutoMerge => "Auto-merge",
        }
    }

    pub fn parse_str(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "notify" | "notify_only" => Some(Self::NotifyOnly),
            "notify_agent" | "agent" => Some(Self::NotifyAgent),
            "auto_merge" | "automerge" | "merge" => Some(Self::AutoMerge),
            _ => None,
        }
    }
}

/// Which agent harness owns the watched thread.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PrWatchHarness {
    #[default]
    Builtin,
    Acp { backend: AcpBackend },
}

impl PrWatchHarness {
    pub fn from_acp_key(key: &str) -> Self {
        match key.trim().to_ascii_lowercase().as_str() {
            "opencode" | "open-code" => Self::Acp { backend: AcpBackend::OpenCode },
            "entropy" => Self::Acp { backend: AcpBackend::Entropy },
            "antigravity" => Self::Acp { backend: AcpBackend::Antigravity },
            "claude" => Self::Acp { backend: AcpBackend::Claude },
            "codex" => Self::Acp { backend: AcpBackend::Codex },
            "opencode-go" | "opencode_go" => Self::Acp { backend: AcpBackend::OpenCodeGo },
            _ => Self::Builtin,
        }
    }

    pub fn acp_backend(self) -> Option<AcpBackend> {
        match self {
            Self::Builtin => None,
            Self::Acp { backend } => Some(backend),
        }
    }
}

/// Per-PR automation rules.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PrWatchPolicy {
    pub on_ci_failure: PrFailureAction,
    pub fix_target: PrFixTarget,
    pub on_ci_pass: PrSuccessAction,
    pub merge_method: PrMergeMethod,
    #[serde(default = "default_true")]
    pub delete_branch_on_merge: bool,
    pub require_approval_for_merge: bool,
    #[serde(default = "default_true")]
    pub watch_reviews: bool,
    #[serde(default = "default_true")]
    pub watch_conflicts: bool,
    /// When `true`, allows `pr_push_fix` to commit & push PR fixes without an extra approval card.
    pub auto_push_fixes: bool,
    #[serde(default = "default_max_fix_attempts")]
    pub max_fix_attempts: u32,
}

impl Default for PrWatchPolicy {
    fn default() -> Self {
        Self {
            on_ci_failure: PrFailureAction::NotifyOnly,
            fix_target: PrFixTarget::CurrentThread,
            on_ci_pass: PrSuccessAction::NotifyOnly,
            merge_method: PrMergeMethod::Squash,
            delete_branch_on_merge: true,
            require_approval_for_merge: false,
            watch_reviews: true,
            watch_conflicts: true,
            auto_push_fixes: false,
            max_fix_attempts: DEFAULT_MAX_FIX_ATTEMPTS,
        }
    }
}

impl PrWatchPolicy {
    pub fn clamped(mut self) -> Self {
        self.max_fix_attempts = self.max_fix_attempts.clamp(1, MAX_FIX_ATTEMPTS_LIMIT);
        self
    }
}

/// Lifecycle state of a watched PR.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrWatchStatus {
    #[default]
    Watching,
    Fixing,
    Merged,
    Closed,
    Stopped,
    Error,
}

impl PrWatchStatus {
    pub fn is_active(self) -> bool {
        matches!(self, Self::Watching | Self::Fixing | Self::Error)
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Watching => "Watching",
            Self::Fixing => "Fixing",
            Self::Merged => "Merged",
            Self::Closed => "Closed",
            Self::Stopped => "Stopped",
            Self::Error => "Error",
        }
    }
}

/// Persisted record for one watched GitHub pull request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrWatchRecord {
    pub id: String,
    pub project_id: String,
    pub session_id: String,
    #[serde(default)]
    pub harness: PrWatchHarness,
    #[serde(default)]
    pub model_id: Option<String>,
    #[serde(default)]
    pub worktree_path: Option<PathBuf>,
    pub pr_number: u64,
    pub pr_url: String,
    pub pr_title: String,
    pub head_ref: String,
    pub base_ref: String,
    #[serde(default)]
    pub policy: PrWatchPolicy,
    #[serde(default)]
    pub status: PrWatchStatus,
    #[serde(default)]
    pub last_snapshot: Option<PrSnapshot>,
    #[serde(default)]
    pub last_checked_at: u64,
    #[serde(default)]
    pub last_event_summary: Option<String>,
    #[serde(default)]
    pub last_error: Option<String>,
    #[serde(default)]
    pub fix_attempts: u32,
    #[serde(default)]
    pub last_head_sha: Option<String>,
    #[serde(default)]
    pub last_acted_fingerprint: Option<String>,
    #[serde(default)]
    pub last_fix_thread_id: Option<String>,
    /// Unix timestamp when `status` last entered `Fixing`, used to detect finished/failed fix turns.
    #[serde(default)]
    pub fixing_started_at: u64,
    #[serde(default)]
    pub created_at: u64,
    #[serde(default)]
    pub updated_at: u64,
}

impl PrWatchRecord {
    pub fn watch_id(project_id: &str, pr_number: u64) -> String {
        format!("{project_id}:pr:{pr_number}")
    }

    /// Short status label suitable for toolbar badges and sidebar pills.
    pub fn badge_label(&self) -> String {
        match self.status {
            PrWatchStatus::Merged => format!("PR #{} merged", self.pr_number),
            PrWatchStatus::Closed => format!("PR #{} closed", self.pr_number),
            PrWatchStatus::Stopped => format!("PR #{}", self.pr_number),
            PrWatchStatus::Fixing => format!(
                "Fixing {}/{}",
                self.fix_attempts.max(1),
                self.policy.max_fix_attempts
            ),
            PrWatchStatus::Error => "Watch error".into(),
            PrWatchStatus::Watching => {
                if let Some(snap) = &self.last_snapshot {
                    if snap.has_conflicts() && self.policy.watch_conflicts {
                        return "Conflicts".into();
                    }
                    if snap.is_changes_requested() && self.policy.watch_reviews {
                        return "Changes req.".into();
                    }
                    match snap.ci_summary {
                        CiSummary::Failing => {
                            let n = snap.failing_checks().len();
                            format!("CI failed ({n})")
                        }
                        CiSummary::Pending => "CI running…".into(),
                        CiSummary::Passing => "CI passing".into(),
                        CiSummary::None => "Watching".into(),
                    }
                } else {
                    "Watching…".into()
                }
            }
        }
    }
}

/// Parameters for starting or updating a PR watch.
#[derive(Debug, Clone)]
pub struct StartWatchRequest {
    pub project_id: String,
    pub session_id: String,
    pub harness: PrWatchHarness,
    pub model_id: Option<String>,
    pub worktree_path: Option<PathBuf>,
    pub snapshot: PrSnapshot,
    pub policy: PrWatchPolicy,
}

/// Events emitted on [`EventBus`] whenever PR watch state changes or an actionable event fires.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PrWatchEvent {
    Updated(Box<PrWatchRecord>),
    Removed {
        watch_id: String,
        project_id: String,
        pr_number: u64,
    },
    Notification {
        watch_id: String,
        project_id: String,
        session_id: String,
        target_session_id: Option<String>,
        pr_number: u64,
        pr_url: String,
        title: String,
        body: String,
        is_error: bool,
    },
}

/// Pure transition outcome from comparing a new [`PrSnapshot`] against the current [`PrWatchRecord`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WatchTransition {
    Merged,
    Closed,
    NeedsAttention {
        fingerprint: String,
        reasons: Vec<String>,
        failing_checks: Vec<String>,
        has_conflicts: bool,
        changes_requested: bool,
    },
    ReadyToAct {
        fingerprint: String,
    },
    NoAction,
}

/// Evaluates whether a newly fetched [`PrSnapshot`] requires a state transition or automated action.
pub fn evaluate_transition(watch: &PrWatchRecord, snap: &PrSnapshot) -> WatchTransition {
    if snap.is_merged() {
        return WatchTransition::Merged;
    }
    if snap.is_closed() {
        return WatchTransition::Closed;
    }
    if !snap.is_open() {
        return WatchTransition::NoAction;
    }

    let failing_checks: Vec<String> = snap
        .failing_checks()
        .into_iter()
        .map(|c| c.name.clone())
        .collect();
    let has_conflicts = watch.policy.watch_conflicts && snap.has_conflicts();
    let changes_requested = watch.policy.watch_reviews && snap.is_changes_requested();

    // Only fire failure/attention triggers once either checks fail (even if others are still
    // running, fail fast!) or conflicts / requested changes appear.
    if !failing_checks.is_empty() || has_conflicts || changes_requested {
        let mut reasons = Vec::new();
        if !failing_checks.is_empty() {
            reasons.push(format!(
                "CI failed ({}): {}",
                failing_checks.len(),
                failing_checks.join(", ")
            ));
        }
        if has_conflicts {
            reasons.push(format!(
                "Merge conflicts against `{}`",
                if snap.base_ref.is_empty() {
                    "base"
                } else {
                    &snap.base_ref
                }
            ));
        }
        if changes_requested {
            reasons.push("Reviewer requested changes".into());
        }
        let fingerprint = format!(
            "{}|attn|ci:{}|conf:{}|rev:{}",
            snap.head_sha,
            failing_checks.join(","),
            has_conflicts,
            changes_requested
        );
        if watch.last_acted_fingerprint.as_deref() == Some(fingerprint.as_str()) {
            return WatchTransition::NoAction;
        }
        return WatchTransition::NeedsAttention {
            fingerprint,
            reasons,
            failing_checks,
            has_conflicts,
            changes_requested,
        };
    }

    if snap.is_ready_to_merge(watch.policy.require_approval_for_merge) {
        let fingerprint = format!(
            "{}|ready|app:{}|ms:{}",
            snap.head_sha,
            watch.policy.require_approval_for_merge,
            snap.merge_state_status.to_ascii_uppercase()
        );
        if watch.last_acted_fingerprint.as_deref() == Some(fingerprint.as_str()) {
            return WatchTransition::NoAction;
        }
        return WatchTransition::ReadyToAct { fingerprint };
    }

    WatchTransition::NoAction
}

/// Persistent PR watch registry + background poller controller.
pub struct PrWatcher {
    store_path: PathBuf,
    bus: EventBus,
    watches: Mutex<HashMap<String, PrWatchRecord>>,
    /// Serializes disk persistence so concurrent poll updates never reorder stale snapshots.
    persist_lock: Mutex<()>,
    in_flight: Mutex<HashSet<String>>,
    /// Tracks the last `(fingerprint, error)` already notified per watch so repeated 25s poll
    /// retries never flood the user with duplicate notifications.
    last_error_notified: Mutex<HashMap<String, (String, String)>>,
    wake: Arc<Notify>,
    stopped: std::sync::atomic::AtomicBool,
}

impl PrWatcher {
    pub fn new(data_dir: &Path, bus: EventBus) -> Self {
        let store_path = data_dir.join(WATCH_STORE_FILENAME);
        let loaded = load_watches(&store_path);
        let mut map = HashMap::new();
        for mut w in loaded {
            // Re-arm any `Fixing` watches left over from a prior app exit back to `Watching`.
            if w.status == PrWatchStatus::Fixing {
                w.status = PrWatchStatus::Watching;
            }
            map.insert(w.id.clone(), w);
        }
        Self {
            store_path,
            bus,
            watches: Mutex::new(map),
            persist_lock: Mutex::new(()),
            in_flight: Mutex::new(HashSet::new()),
            last_error_notified: Mutex::new(HashMap::new()),
            wake: Arc::new(Notify::new()),
            stopped: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// Returns `true` if `(fingerprint, error)` has not already been notified for `watch_id`,
    /// recording it atomically so subsequent poll retries don't spam notifications.
    fn should_notify_error(&self, watch_id: &str, fingerprint: &str, error: &str) -> bool {
        let mut map = self
            .last_error_notified
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let key = (fingerprint.to_string(), error.to_string());
        if map.get(watch_id) == Some(&key) {
            return false;
        }
        map.insert(watch_id.to_string(), key);
        true
    }

    fn clear_error_notified(&self, watch_id: &str) {
        self.last_error_notified
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(watch_id);
    }

    /// Signals the poller and any in-flight poll tasks to stop dispatching new actions (called on shutdown).
    pub fn stop(&self) {
        self.stopped.store(true, std::sync::atomic::Ordering::SeqCst);
        self.wake.notify_one();
        self.wake.notify_waiters();
    }

    pub fn is_stopped(&self) -> bool {
        self.stopped.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn snapshot_for_persist(map: &HashMap<String, PrWatchRecord>) -> Option<Vec<u8>> {
        let mut items: Vec<&PrWatchRecord> = map.values().collect();
        items.sort_by_key(|w| std::cmp::Reverse(w.updated_at));
        match serde_json::to_vec_pretty(&items) {
            Ok(bytes) => Some(bytes),
            Err(e) => {
                tracing::warn!("failed to serialize PR watches: {e}");
                None
            }
        }
    }

    fn persist_latest(&self) {
        let _io = self.persist_lock.lock().unwrap_or_else(|e| e.into_inner());
        let latest = {
            let map = self.watches.lock().unwrap_or_else(|e| e.into_inner());
            Self::snapshot_for_persist(&map)
        };
        let Some(bytes) = latest else { return };
        if let Err(e) = superviser_core::paths::write_private(&self.store_path, &bytes) {
            tracing::warn!(
                path = %self.store_path.display(),
                "failed to persist PR watches: {e}"
            );
        }
    }

    pub fn list(&self) -> Vec<PrWatchRecord> {
        let mut out: Vec<PrWatchRecord> = self
            .watches
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .cloned()
            .collect();
        out.sort_by_key(|w| std::cmp::Reverse(w.updated_at));
        out
    }

    pub fn list_for_project(&self, project_id: &str) -> Vec<PrWatchRecord> {
        let mut out: Vec<PrWatchRecord> = self
            .watches
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .filter(|w| w.project_id == project_id)
            .cloned()
            .collect();
        out.sort_by_key(|w| std::cmp::Reverse(w.updated_at));
        out
    }

    pub fn active_count(&self) -> usize {
        self.watches
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .filter(|w| w.status.is_active())
            .count()
    }

    pub fn get(&self, watch_id: &str) -> Option<PrWatchRecord> {
        self.watches
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(watch_id)
            .cloned()
    }

    pub fn for_pr(&self, project_id: &str, pr_number: u64) -> Option<PrWatchRecord> {
        let id = PrWatchRecord::watch_id(project_id, pr_number);
        self.get(&id)
    }

    pub fn for_branch(&self, project_id: &str, branch: &str) -> Option<PrWatchRecord> {
        self.watches
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .filter(|w| w.project_id == project_id && w.head_ref == branch && w.status.is_active())
            .max_by_key(|w| w.updated_at)
            .cloned()
    }

    pub fn active_for_session(&self, project_id: &str, session_id: &str) -> Option<PrWatchRecord> {
        self.watches
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .filter(|w| {
                w.project_id == project_id
                    && (w.session_id == session_id
                        || w.last_fix_thread_id.as_deref() == Some(session_id))
                    && w.status.is_active()
            })
            .max_by_key(|w| w.updated_at)
            .cloned()
    }

    pub fn active_watches_by_session(&self) -> HashMap<String, PrWatchRecord> {
        let mut out = HashMap::new();
        for w in self
            .watches
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .filter(|w| w.status.is_active())
        {
            out.insert(w.session_id.clone(), w.clone());
            if let Some(fix_sid) = &w.last_fix_thread_id {
                out.entry(fix_sid.clone()).or_insert_with(|| w.clone());
            }
        }
        out
    }

    /// Creates or updates a PR watch and wakes the background poller.
    pub fn upsert_watch(&self, req: StartWatchRequest) -> PrWatchRecord {
        let now = now_unix_secs();
        let id = PrWatchRecord::watch_id(&req.project_id, req.snapshot.number);
        let policy = req.policy.clamped();
        let mut map = self.watches.lock().unwrap_or_else(|e| e.into_inner());
        let record = match map.get_mut(&id) {
            Some(existing) => {
                let policy_changed = existing.policy != policy;
                existing.session_id = req.session_id;
                existing.harness = req.harness;
                if req.model_id.is_some() {
                    existing.model_id = req.model_id;
                }
                if req.worktree_path.is_some() {
                    existing.worktree_path = req.worktree_path;
                }
                existing.pr_url = req.snapshot.url.clone();
                existing.pr_title = req.snapshot.title.clone();
                existing.head_ref = req.snapshot.head_ref.clone();
                existing.base_ref = req.snapshot.base_ref.clone();
                existing.policy = policy;
                existing.last_head_sha = Some(req.snapshot.head_sha.clone());
                existing.last_snapshot = Some(req.snapshot);
                existing.last_checked_at = now;
                existing.last_error = None;
                if !existing.status.is_active()
                    || (policy_changed && existing.status != PrWatchStatus::Fixing)
                {
                    existing.status = PrWatchStatus::Watching;
                    existing.last_acted_fingerprint = None;
                }
                existing.updated_at = now;
                existing.clone()
            }
            None => {
                let rec = PrWatchRecord {
                    id: id.clone(),
                    project_id: req.project_id,
                    session_id: req.session_id,
                    harness: req.harness,
                    model_id: req.model_id,
                    worktree_path: req.worktree_path,
                    pr_number: req.snapshot.number,
                    pr_url: req.snapshot.url.clone(),
                    pr_title: req.snapshot.title.clone(),
                    head_ref: req.snapshot.head_ref.clone(),
                    base_ref: req.snapshot.base_ref.clone(),
                    policy,
                    status: PrWatchStatus::Watching,
                    last_head_sha: Some(req.snapshot.head_sha.clone()),
                    last_snapshot: Some(req.snapshot),
                    last_checked_at: now,
                    last_event_summary: Some("Started watching PR".into()),
                    last_error: None,
                    fix_attempts: 0,
                    last_acted_fingerprint: None,
                    last_fix_thread_id: None,
                    fixing_started_at: 0,
                    created_at: now,
                    updated_at: now,
                };
                map.insert(id, rec.clone());
                rec
            }
        };
        drop(map);
        self.persist_latest();
        self.bus.emit(AppEvent::PrWatch(PrWatchEvent::Updated(Box::new(
            record.clone(),
        ))));
        self.wake.notify_one();
        record
    }

    /// Updates a watch's automation policy and re-arms evaluation if automation modes changed.
    pub fn update_policy(&self, watch_id: &str, policy: PrWatchPolicy) -> Option<PrWatchRecord> {
        let policy = policy.clamped();
        let now = now_unix_secs();
        let mut map = self.watches.lock().unwrap_or_else(|e| e.into_inner());
        let rec = map.get_mut(watch_id)?;
        let rearm = rec.policy.on_ci_failure != policy.on_ci_failure
            || rec.policy.on_ci_pass != policy.on_ci_pass
            || rec.policy.require_approval_for_merge != policy.require_approval_for_merge
            || rec.policy.watch_conflicts != policy.watch_conflicts
            || rec.policy.watch_reviews != policy.watch_reviews;
        rec.policy = policy;
        if rearm && rec.status.is_active() {
            rec.last_acted_fingerprint = None;
        }
        rec.updated_at = now;
        let out = rec.clone();
        drop(map);
        self.persist_latest();
        self.bus
            .emit(AppEvent::PrWatch(PrWatchEvent::Updated(Box::new(out.clone()))));
        if rearm {
            self.clear_error_notified(watch_id);
            self.wake.notify_one();
        }
        Some(out)
    }

    /// Resets the auto-fix attempt counter and re-arms the watch.
    pub fn reset_attempts(&self, watch_id: &str) -> Option<PrWatchRecord> {
        let now = now_unix_secs();
        let mut map = self.watches.lock().unwrap_or_else(|e| e.into_inner());
        let rec = map.get_mut(watch_id)?;
        rec.fix_attempts = 0;
        rec.last_acted_fingerprint = None;
        rec.last_error = None;
        if rec.status != PrWatchStatus::Merged && rec.status != PrWatchStatus::Closed {
            rec.status = PrWatchStatus::Watching;
        }
        rec.updated_at = now;
        let out = rec.clone();
        drop(map);
        self.persist_latest();
        self.clear_error_notified(watch_id);
        self.bus
            .emit(AppEvent::PrWatch(PrWatchEvent::Updated(Box::new(out.clone()))));
        self.wake.notify_one();
        Some(out)
    }

    /// Stops watching and removes the watch record.
    pub fn unwatch(&self, watch_id: &str) -> Option<PrWatchRecord> {
        let mut map = self.watches.lock().unwrap_or_else(|e| e.into_inner());
        let removed = map.remove(watch_id)?;
        drop(map);
        self.persist_latest();
        self.clear_error_notified(watch_id);
        self.bus.emit(AppEvent::PrWatch(PrWatchEvent::Removed {
            watch_id: removed.id.clone(),
            project_id: removed.project_id.clone(),
            pr_number: removed.pr_number,
        }));
        Some(removed)
    }

    pub fn unwatch_pr(&self, project_id: &str, pr_number: u64) -> Option<PrWatchRecord> {
        self.unwatch(&PrWatchRecord::watch_id(project_id, pr_number))
    }

    /// Removes all watches associated with a deleted project.
    pub fn remove_project(&self, project_id: &str) {
        let mut map = self.watches.lock().unwrap_or_else(|e| e.into_inner());
        let removed: Vec<PrWatchRecord> = map
            .values()
            .filter(|w| w.project_id == project_id)
            .cloned()
            .collect();
        if removed.is_empty() {
            return;
        }
        map.retain(|_, w| w.project_id != project_id);
        drop(map);
        self.persist_latest();
        for rec in removed {
            self.clear_error_notified(&rec.id);
            self.bus.emit(AppEvent::PrWatch(PrWatchEvent::Removed {
                watch_id: rec.id,
                project_id: rec.project_id,
                pr_number: rec.pr_number,
            }));
        }
    }

    fn mutate<F>(&self, watch_id: &str, f: F) -> Option<PrWatchRecord>
    where
        F: FnOnce(&mut PrWatchRecord),
    {
        let mut map = self.watches.lock().unwrap_or_else(|e| e.into_inner());
        let rec = map.get_mut(watch_id)?;
        f(rec);
        rec.updated_at = now_unix_secs();
        let out = rec.clone();
        drop(map);
        self.persist_latest();
        self.bus
            .emit(AppEvent::PrWatch(PrWatchEvent::Updated(Box::new(out.clone()))));
        Some(out)
    }

    /// Starts the background PR polling loop on Tokio (holding a `Weak<App>` so dropping `App` ends it).
    pub fn start_poller(app: Arc<App>) -> tokio::task::JoinHandle<()> {
        let wake = app.pr_watcher.wake.clone();
        let weak_app = Arc::downgrade(&app);
        tokio::spawn(async move {
            loop {
                let Some(app) = weak_app.upgrade() else {
                    break;
                };
                if app.pr_watcher.is_stopped() {
                    break;
                }
                drop(app);
                tokio::select! {
                    _ = tokio::time::sleep(POLL_INTERVAL) => {}
                    _ = wake.notified() => {
                        let Some(app) = weak_app.upgrade() else {
                            break;
                        };
                        if app.pr_watcher.is_stopped() {
                            break;
                        }
                        drop(app);
                        // Brief coalesce delay so burst updates only trigger one poll wave.
                        tokio::time::sleep(Duration::from_millis(250)).await;
                    }
                }
                let Some(app) = weak_app.upgrade() else {
                    break;
                };
                if app.pr_watcher.is_stopped() {
                    break;
                }
                let active_ids: Vec<String> = app
                    .pr_watcher
                    .watches
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .values()
                    .filter(|w| w.status.is_active())
                    .map(|w| w.id.clone())
                    .collect();

                for watch_id in active_ids {
                    let app_clone = app.clone();
                    tokio::spawn(async move {
                        let _ = poll_watch_once(&app_clone, &watch_id).await;
                    });
                }
            }
        })
    }

    /// Triggers an immediate poll of one watch.
    pub async fn poll_now(app: &Arc<App>, watch_id: &str) -> anyhow::Result<PrWatchRecord> {
        poll_watch_once(app, watch_id).await
    }

    /// Manually launches a fix turn for a watched PR (even when policy is `NotifyOnly`),
    /// optionally overriding whether the fix runs in the current thread or a new thread.
    pub async fn trigger_manual_fix(
        app: &Arc<App>,
        watch_id: &str,
        target_override: Option<PrFixTarget>,
    ) -> anyhow::Result<String> {
        if app.pr_watcher.is_stopped() {
            bail!("PR watcher is shutting down");
        }
        {
            let mut inflight = app
                .pr_watcher
                .in_flight
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if !inflight.insert(watch_id.to_string()) {
                bail!("This PR watch is already running a poll or fix — try again in a moment.");
            }
        }
        let _guard = InFlightGuard {
            watcher: app.pr_watcher.clone(),
            watch_id: watch_id.to_string(),
        };
        let initial_watch = app
            .pr_watcher
            .get(watch_id)
            .context("PR watch no longer exists")?;
        let root = resolve_watch_root(app, &initial_watch)?;
        let gh_acct = project_gh_account(app, &initial_watch.project_id);
        let pr_ref = initial_watch.pr_number.to_string();
        let snap = git::pr_snapshot_with_account(&root, Some(&pr_ref), gh_acct.as_deref()).await?;
        let logs = if !snap.failing_checks().is_empty() {
            match git::pr_ci_logs_with_account(
                &root,
                Some(&pr_ref),
                None,
                AUTO_FIX_LOG_CHARS,
                gh_acct.as_deref(),
            )
            .await
            {
                Ok(text) => Some(text),
                Err(e) => {
                    tracing::warn!("PR #{} manual fix CI log fetch failed: {e:#}", initial_watch.pr_number);
                    None
                }
            }
        } else {
            None
        };
        if app.pr_watcher.is_stopped() {
            bail!("PR watcher is shutting down");
        }
        let watch = app
            .pr_watcher
            .get(watch_id)
            .context("PR watch was removed while preparing fix")?;
        let mut reasons = Vec::new();
        if !snap.failing_checks().is_empty() {
            let names: Vec<&str> = snap.failing_checks().iter().map(|c| c.name.as_str()).collect();
            reasons.push(format!("CI failed: {}", names.join(", ")));
        }
        if snap.has_conflicts() {
            reasons.push(format!("Merge conflicts against `{}`", snap.base_ref));
        }
        if snap.is_changes_requested() {
            reasons.push("Reviewer requested changes".into());
        }
        if reasons.is_empty() {
            reasons.push("Manual PR check & fix requested by user".into());
        }

        let manual_fp = match evaluate_transition(&watch, &snap) {
            WatchTransition::NeedsAttention { fingerprint, .. } => Some(fingerprint),
            _ => None,
        };
        let target = target_override.unwrap_or(watch.policy.fix_target);
        let attempt = watch.fix_attempts + 1;
        let prompt = build_fix_prompt(&watch, &snap, &reasons, logs.as_deref(), attempt);
        let target_sid = dispatch_prompt_to_thread(
            app,
            &watch,
            target,
            &prompt,
            manual_fp.as_deref().unwrap_or("manual"),
        )
        .await?;

        let now = now_unix_secs();
        app.pr_watcher.clear_error_notified(watch_id);
        app.pr_watcher.mutate(watch_id, |rec| {
            rec.last_snapshot = Some(snap.clone());
            rec.last_head_sha = Some(snap.head_sha.clone());
            rec.last_checked_at = now;
            rec.status = PrWatchStatus::Fixing;
            rec.fixing_started_at = now;
            rec.fix_attempts = attempt;
            rec.last_error = None;
            if let Some(fp) = manual_fp.clone() {
                rec.last_acted_fingerprint = Some(fp);
            }
            rec.last_event_summary = Some(format!(
                "Started fix in {} ({})",
                target.label().to_lowercase(),
                reasons.join("; ")
            ));
            if target == PrFixTarget::NewThread {
                rec.last_fix_thread_id = Some(target_sid.clone());
            }
        });

        app.bus.emit(AppEvent::PrWatch(PrWatchEvent::Notification {
            watch_id: watch.id.clone(),
            project_id: watch.project_id.clone(),
            session_id: watch.session_id.clone(),
            target_session_id: Some(target_sid.clone()),
            pr_number: watch.pr_number,
            pr_url: watch.pr_url.clone(),
            title: format!("Fixing PR #{}", watch.pr_number),
            body: format!(
                "Dispatched fix turn to {}.",
                target.label().to_lowercase()
            ),
            is_error: false,
        }));

        Ok(target_sid)
    }

    /// Manually merges a watched PR via host `gh pr merge`.
    pub async fn trigger_manual_merge(app: &Arc<App>, watch_id: &str) -> anyhow::Result<String> {
        {
            let mut inflight = app
                .pr_watcher
                .in_flight
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if !inflight.insert(watch_id.to_string()) {
                bail!("A PR watch action is already running for this pull request.");
            }
        }
        let _guard = InFlightGuard {
            watcher: app.pr_watcher.clone(),
            watch_id: watch_id.to_string(),
        };

        let watch = app
            .pr_watcher
            .get(watch_id)
            .context("PR watch no longer exists")?;
        let root = resolve_watch_root(app, &watch)?;
        let gh_acct = project_gh_account(app, &watch.project_id);
        let pr_ref = watch.pr_number.to_string();
        let msg = git::merge_pr_with_account(
            &root,
            Some(&pr_ref),
            watch.policy.merge_method,
            watch.policy.delete_branch_on_merge,
            gh_acct.as_deref(),
        )
        .await?;

        app.pr_watcher.clear_error_notified(watch_id);
        app.pr_watcher.mutate(watch_id, |rec| {
            rec.status = PrWatchStatus::Merged;
            rec.last_error = None;
            rec.last_checked_at = now_unix_secs();
            rec.last_event_summary = Some(format!("Merged PR #{} ({})", rec.pr_number, rec.policy.merge_method.label()));
            if let Some(snap) = &mut rec.last_snapshot {
                snap.state = "MERGED".into();
            }
        });

        app.bus.emit(AppEvent::PrWatch(PrWatchEvent::Notification {
            watch_id: watch.id.clone(),
            project_id: watch.project_id.clone(),
            session_id: watch.session_id.clone(),
            target_session_id: None,
            pr_number: watch.pr_number,
            pr_url: watch.pr_url.clone(),
            title: format!("Merged PR #{}", watch.pr_number),
            body: msg.clone(),
            is_error: false,
        }));

        Ok(msg)
    }
}

fn load_watches(path: &Path) -> Vec<PrWatchRecord> {
    crate::state::load_json_or_backup(path, WATCH_STORE_FILENAME)
}

fn project_gh_account(app: &App, project_id: &str) -> Option<String> {
    app.project(project_id)
        .map(|p| p.gh_account.trim().to_string())
        .filter(|a| !a.is_empty())
}

fn resolve_watch_root(app: &App, watch: &PrWatchRecord) -> anyhow::Result<PathBuf> {
    if let Some(wt) = &watch.worktree_path
        && wt.is_dir()
    {
        return Ok(wt.clone());
    }
    if let Some(root) = app.effective_chat_root(&watch.project_id, Some(&watch.session_id)) {
        return Ok(root);
    }
    let project = app
        .project(&watch.project_id)
        .context("Project for this PR watch no longer exists.")?;
    Ok(project.main().to_path_buf())
}

struct InFlightGuard {
    watcher: Arc<PrWatcher>,
    watch_id: String,
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        self.watcher
            .in_flight
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.watch_id);
    }
}

async fn poll_watch_once(app: &Arc<App>, watch_id: &str) -> anyhow::Result<PrWatchRecord> {
    if app.pr_watcher.is_stopped() {
        bail!("PR watcher is shutting down");
    }
    {
        let mut inflight = app
            .pr_watcher
            .in_flight
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if !inflight.insert(watch_id.to_string()) {
            return app
                .pr_watcher
                .get(watch_id)
                .context("PR watch no longer exists");
        }
    }
    let _guard = InFlightGuard {
        watcher: app.pr_watcher.clone(),
        watch_id: watch_id.to_string(),
    };

    let Some(initial_watch) = app.pr_watcher.get(watch_id) else {
        bail!("PR watch no longer exists");
    };
    if !initial_watch.status.is_active() {
        return Ok(initial_watch);
    }

    let root = match resolve_watch_root(app, &initial_watch) {
        Ok(r) => r,
        Err(e) => {
            let msg = format!("{e:#}");
            if let Some(updated) = app.pr_watcher.mutate(watch_id, |rec| {
                rec.status = PrWatchStatus::Error;
                rec.last_error = Some(msg.clone());
                rec.last_checked_at = now_unix_secs();
            }) {
                return Ok(updated);
            }
            return Err(e);
        }
    };

    let pr_ref = initial_watch.pr_number.to_string();
    let gh_acct = project_gh_account(app, &initial_watch.project_id);
    let snap = match git::pr_snapshot_with_account(&root, Some(&pr_ref), gh_acct.as_deref()).await {
        Ok(s) => s,
        Err(e) => {
            let msg = format!("{e:#}");
            tracing::debug!("PR watch poll failed for {}: {msg}", initial_watch.id);
            if let Some(updated) = app.pr_watcher.mutate(watch_id, |rec| {
                rec.last_error = Some(msg.clone());
                rec.last_checked_at = now_unix_secs();
            }) {
                return Ok(updated);
            }
            return Err(e);
        }
    };

    if app.pr_watcher.is_stopped() {
        bail!("PR watcher is shutting down");
    }
    // Re-read the live watch record after the async `gh` call so an unwatch or policy change
    // while polling cannot trigger stale auto-merges or auto-fix turns.
    let Some(mut watch) = app.pr_watcher.get(watch_id) else {
        bail!("PR watch removed during poll");
    };
    if !watch.status.is_active() {
        return Ok(watch);
    }

    let now = now_unix_secs();

    // Detect a new commit pushed to the PR branch: re-arm checks & move `Fixing` back to `Watching`.
    let head_changed = watch.last_head_sha.as_deref() != Some(snap.head_sha.as_str());
    let mut fixing_abandoned = false;
    if head_changed {
        app.pr_watcher.clear_error_notified(watch_id);
        watch.last_acted_fingerprint = None;
        if watch.status == PrWatchStatus::Fixing {
            watch.status = PrWatchStatus::Watching;
        }
    } else if watch.status == PrWatchStatus::Fixing
        && now.saturating_sub(watch.fixing_started_at) >= FIXING_STALE_GRACE_SECS
        && !is_watch_fix_turn_busy(app, &watch)
    {
        // The fix turn finished, errored, or was cancelled without pushing a new commit.
        // Return to `Watching` while keeping `last_acted_fingerprint` intact so the exact same
        // failure doesn't re-trigger, but new conflicts or review requests are no longer hidden.
        watch.status = PrWatchStatus::Watching;
        fixing_abandoned = true;
    }

    let mut transition = evaluate_transition(&watch, &snap);
    // While an auto-fix or manual fix is already in progress on the same `head_sha`, never
    // launch competing duplicate fix turns when additional CI checks finish failing.
    if watch.status == PrWatchStatus::Fixing
        && matches!(transition, WatchTransition::NeedsAttention { .. })
    {
        transition = WatchTransition::NoAction;
    }

    // Update basic snapshot fields first; abort if the watch was removed concurrently.
    let Some(live_after_snap) = app.pr_watcher.mutate(watch_id, |rec| {
        rec.pr_url = snap.url.clone();
        rec.pr_title = snap.title.clone();
        rec.head_ref = snap.head_ref.clone();
        rec.base_ref = snap.base_ref.clone();
        rec.last_head_sha = Some(snap.head_sha.clone());
        rec.last_snapshot = Some(snap.clone());
        rec.last_checked_at = now;
        rec.last_error = None;
        if head_changed {
            rec.last_acted_fingerprint = None;
            if rec.status == PrWatchStatus::Fixing {
                rec.status = PrWatchStatus::Watching;
                rec.last_event_summary = Some(format!("New commit {} pushed — watching CI", snap.short_sha()));
            }
        } else if fixing_abandoned && rec.status == PrWatchStatus::Fixing {
            rec.status = PrWatchStatus::Watching;
            rec.last_event_summary = Some(format!(
                "Fix turn ended without pushing a new commit on {}",
                snap.short_sha()
            ));
        }
        if rec.status == PrWatchStatus::Error {
            rec.status = PrWatchStatus::Watching;
        }
    }) else {
        bail!("PR watch removed during poll");
    };
    watch = live_after_snap;

    match transition {
        WatchTransition::Merged => {
            app.pr_watcher.mutate(watch_id, |rec| {
                rec.status = PrWatchStatus::Merged;
                rec.last_event_summary = Some(format!("PR #{} was merged", rec.pr_number));
            });
            app.bus.emit(AppEvent::PrWatch(PrWatchEvent::Notification {
                watch_id: watch.id.clone(),
                project_id: watch.project_id.clone(),
                session_id: watch.session_id.clone(),
                target_session_id: None,
                pr_number: watch.pr_number,
                pr_url: snap.url.clone(),
                title: format!("PR #{} merged", watch.pr_number),
                body: format!("{} is now merged. Stopped watching.", snap.title),
                is_error: false,
            }));
        }
        WatchTransition::Closed => {
            app.pr_watcher.mutate(watch_id, |rec| {
                rec.status = PrWatchStatus::Closed;
                rec.last_event_summary = Some(format!("PR #{} was closed", rec.pr_number));
            });
            app.bus.emit(AppEvent::PrWatch(PrWatchEvent::Notification {
                watch_id: watch.id.clone(),
                project_id: watch.project_id.clone(),
                session_id: watch.session_id.clone(),
                target_session_id: None,
                pr_number: watch.pr_number,
                pr_url: snap.url.clone(),
                title: format!("PR #{} closed", watch.pr_number),
                body: format!("{} was closed. Stopped watching.", snap.title),
                is_error: false,
            }));
        }
        WatchTransition::NeedsAttention {
            fingerprint,
            reasons,
            failing_checks,
            ..
        } => {
            // `InFlightGuard` already serializes ticks for `watch_id`; persist
            // `last_acted_fingerprint` only once an action succeeds or reaches a terminal
            // notification so transient dispatch failures or shutdowns retry on the next poll.
            let summary = reasons.join(" · ");

            if watch.policy.on_ci_failure == PrFailureAction::AutoFix {
                if watch.fix_attempts >= watch.policy.max_fix_attempts {
                    let msg = format!(
                        "{summary}. Auto-fix paused after {}/{} attempts — review or click Fix now.",
                        watch.fix_attempts, watch.policy.max_fix_attempts
                    );
                    app.pr_watcher.mutate(watch_id, |rec| {
                        rec.status = PrWatchStatus::Watching;
                        rec.last_acted_fingerprint = Some(fingerprint.clone());
                        rec.last_event_summary = Some(msg.clone());
                    });
                    app.bus.emit(AppEvent::PrWatch(PrWatchEvent::Notification {
                        watch_id: watch.id.clone(),
                        project_id: watch.project_id.clone(),
                        session_id: watch.session_id.clone(),
                        target_session_id: None,
                        pr_number: watch.pr_number,
                        pr_url: snap.url.clone(),
                        title: format!("PR #{} needs attention (retry limit reached)", watch.pr_number),
                        body: msg,
                        is_error: true,
                    }));
                } else {
                    let logs = if !failing_checks.is_empty() {
                        match git::pr_ci_logs_with_account(
                            &root,
                            Some(&pr_ref),
                            None,
                            AUTO_FIX_LOG_CHARS,
                            gh_acct.as_deref(),
                        )
                        .await
                        {
                            Ok(text) => Some(text),
                            Err(e) => {
                                tracing::warn!("PR #{} auto-fix CI log fetch failed: {e:#}", watch.pr_number);
                                None
                            }
                        }
                    } else {
                        None
                    };
                    // Re-verify live watch state and policy after awaiting CI logs.
                    if app.pr_watcher.is_stopped() {
                        bail!("PR watcher is shutting down");
                    }
                    let Some(live_watch) = app.pr_watcher.get(watch_id) else {
                        bail!("PR watch removed during poll");
                    };
                    if !live_watch.status.is_active()
                        || live_watch.status == PrWatchStatus::Fixing
                        || live_watch.policy.on_ci_failure != PrFailureAction::AutoFix
                        || live_watch.fix_attempts >= live_watch.policy.max_fix_attempts
                    {
                        return Ok(live_watch);
                    }
                    watch = live_watch;
                    let attempt = watch.fix_attempts + 1;
                    let prompt = build_fix_prompt(&watch, &snap, &reasons, logs.as_deref(), attempt);
                    let dispatched_target = watch.policy.fix_target;
                    match dispatch_prompt_to_thread(
                        app,
                        &watch,
                        dispatched_target,
                        &prompt,
                        &fingerprint,
                    )
                    .await
                    {
                        Ok(target_sid) => {
                            let target_label = dispatched_target.label().to_lowercase();
                            let started_at = now_unix_secs();
                            app.pr_watcher.clear_error_notified(watch_id);
                            app.pr_watcher.mutate(watch_id, |rec| {
                                rec.status = PrWatchStatus::Fixing;
                                rec.fixing_started_at = started_at;
                                rec.fix_attempts = attempt;
                                rec.last_error = None;
                                rec.last_acted_fingerprint = Some(fingerprint.clone());
                                rec.last_event_summary = Some(format!(
                                    "Auto-fix {attempt}/{} started in {target_label}: {summary}",
                                    rec.policy.max_fix_attempts
                                ));
                                if dispatched_target == PrFixTarget::NewThread {
                                    rec.last_fix_thread_id = Some(target_sid.clone());
                                }
                            });
                            app.bus.emit(AppEvent::PrWatch(PrWatchEvent::Notification {
                                watch_id: watch.id.clone(),
                                project_id: watch.project_id.clone(),
                                session_id: watch.session_id.clone(),
                                target_session_id: Some(target_sid),
                                pr_number: watch.pr_number,
                                pr_url: snap.url.clone(),
                                title: format!(
                                    "Auto-fixing PR #{} ({attempt}/{})",
                                    watch.pr_number, watch.policy.max_fix_attempts
                                ),
                                body: format!("{summary} → dispatched to {target_label}."),
                                is_error: false,
                            }));
                        }
                        Err(e) => {
                            let already_notified =
                                e.downcast_ref::<AutoLoadNotifiedError>().is_some();
                            let err_str = format!("{e:#}");
                            app.pr_watcher.mutate(watch_id, |rec| {
                                rec.status = PrWatchStatus::Watching;
                                rec.last_error = Some(format!("Auto-fix dispatch failed: {err_str}"));
                                rec.last_event_summary = Some(summary.clone());
                            });
                            if !already_notified
                                && app
                                    .pr_watcher
                                    .should_notify_error(watch_id, &fingerprint, &err_str)
                            {
                                app.bus.emit(AppEvent::PrWatch(PrWatchEvent::Notification {
                                    watch_id: watch.id.clone(),
                                    project_id: watch.project_id.clone(),
                                    session_id: watch.session_id.clone(),
                                    target_session_id: None,
                                    pr_number: watch.pr_number,
                                    pr_url: snap.url.clone(),
                                    title: format!("PR #{} auto-fix failed to start", watch.pr_number),
                                    body: format!("{summary} ({err_str})"),
                                    is_error: true,
                                }));
                            }
                        }
                    }
                }
            } else {
                app.pr_watcher.mutate(watch_id, |rec| {
                    rec.status = PrWatchStatus::Watching;
                    rec.last_acted_fingerprint = Some(fingerprint.clone());
                    rec.last_event_summary = Some(summary.clone());
                });
                app.bus.emit(AppEvent::PrWatch(PrWatchEvent::Notification {
                    watch_id: watch.id.clone(),
                    project_id: watch.project_id.clone(),
                    session_id: watch.session_id.clone(),
                    target_session_id: None,
                    pr_number: watch.pr_number,
                    pr_url: snap.url.clone(),
                    title: format!("PR #{} needs attention", watch.pr_number),
                    body: summary,
                    is_error: true,
                }));
            }
        }
        WatchTransition::ReadyToAct { fingerprint } => {
            match watch.policy.on_ci_pass {
                PrSuccessAction::AutoMerge => {
                    if app.pr_watcher.is_stopped() {
                        bail!("PR watcher is shutting down");
                    }
                    let Some(live_watch) = app.pr_watcher.get(watch_id) else {
                        bail!("PR watch removed during poll");
                    };
                    if !live_watch.status.is_active()
                        || live_watch.policy.on_ci_pass != PrSuccessAction::AutoMerge
                    {
                        return Ok(live_watch);
                    }
                    watch = live_watch;
                    match git::merge_pr_with_account(
                        &root,
                        Some(&pr_ref),
                        watch.policy.merge_method,
                        watch.policy.delete_branch_on_merge,
                        gh_acct.as_deref(),
                    )
                    .await
                    {
                        Ok(msg) => {
                            app.pr_watcher.mutate(watch_id, |rec| {
                                rec.status = PrWatchStatus::Merged;
                                rec.last_error = None;
                                rec.last_acted_fingerprint = Some(fingerprint.clone());
                                rec.last_event_summary = Some(format!(
                                    "Auto-merged PR #{} ({})",
                                    rec.pr_number,
                                    rec.policy.merge_method.label()
                                ));
                                if let Some(s) = &mut rec.last_snapshot {
                                    s.state = "MERGED".into();
                                }
                            });
                            app.bus.emit(AppEvent::PrWatch(PrWatchEvent::Notification {
                                watch_id: watch.id.clone(),
                                project_id: watch.project_id.clone(),
                                session_id: watch.session_id.clone(),
                                target_session_id: None,
                                pr_number: watch.pr_number,
                                pr_url: snap.url.clone(),
                                title: format!("Auto-merged PR #{}", watch.pr_number),
                                body: msg,
                                is_error: false,
                            }));
                        }
                        Err(e) => {
                            let err_str = format!("{e:#}");
                            app.pr_watcher.mutate(watch_id, |rec| {
                                rec.last_acted_fingerprint = Some(fingerprint.clone());
                                rec.last_error = Some(format!("Auto-merge failed: {err_str}"));
                                rec.last_event_summary =
                                    Some("CI passed, but auto-merge failed".into());
                            });
                            app.bus.emit(AppEvent::PrWatch(PrWatchEvent::Notification {
                                watch_id: watch.id.clone(),
                                project_id: watch.project_id.clone(),
                                session_id: watch.session_id.clone(),
                                target_session_id: None,
                                pr_number: watch.pr_number,
                                pr_url: snap.url.clone(),
                                title: format!("PR #{} auto-merge failed", watch.pr_number),
                                body: err_str,
                                is_error: true,
                            }));
                        }
                    }
                }
                PrSuccessAction::NotifyAgent => {
                    if app.pr_watcher.is_stopped() {
                        bail!("PR watcher is shutting down");
                    }
                    let Some(live_watch) = app.pr_watcher.get(watch_id) else {
                        bail!("PR watch removed during poll");
                    };
                    if !live_watch.status.is_active()
                        || live_watch.policy.on_ci_pass != PrSuccessAction::NotifyAgent
                    {
                        return Ok(live_watch);
                    }
                    watch = live_watch;
                    let prompt = build_ready_prompt(&watch, &snap);
                    match dispatch_prompt_to_thread(
                        app,
                        &watch,
                        PrFixTarget::CurrentThread,
                        &prompt,
                        &fingerprint,
                    )
                    .await
                    {
                        Ok(target_sid) => {
                            app.pr_watcher.clear_error_notified(watch_id);
                            app.pr_watcher.mutate(watch_id, |rec| {
                                rec.status = PrWatchStatus::Watching;
                                rec.last_acted_fingerprint = Some(fingerprint.clone());
                                rec.last_event_summary =
                                    Some("CI passed — notified agent".into());
                            });
                            app.bus.emit(AppEvent::PrWatch(PrWatchEvent::Notification {
                                watch_id: watch.id.clone(),
                                project_id: watch.project_id.clone(),
                                session_id: watch.session_id.clone(),
                                target_session_id: Some(target_sid),
                                pr_number: watch.pr_number,
                                pr_url: snap.url.clone(),
                                title: format!("CI passed on PR #{}", watch.pr_number),
                                body: "Notified the agent thread so it can review or merge.".into(),
                                is_error: false,
                            }));
                        }
                        Err(e) => {
                            let already_notified =
                                e.downcast_ref::<AutoLoadNotifiedError>().is_some();
                            let err_str = format!("{e:#}");
                            app.pr_watcher.mutate(watch_id, |rec| {
                                rec.last_error =
                                    Some(format!("Could not wake agent on CI pass: {err_str}"));
                                rec.last_event_summary = Some("CI passed — ready to merge".into());
                            });
                            if !already_notified
                                && app
                                    .pr_watcher
                                    .should_notify_error(watch_id, &fingerprint, &err_str)
                            {
                                app.bus.emit(AppEvent::PrWatch(PrWatchEvent::Notification {
                                    watch_id: watch.id.clone(),
                                    project_id: watch.project_id.clone(),
                                    session_id: watch.session_id.clone(),
                                    target_session_id: None,
                                    pr_number: watch.pr_number,
                                    pr_url: snap.url.clone(),
                                    title: format!("CI passed on PR #{}", watch.pr_number),
                                    body: format!(
                                        "All checks passed, ready to merge ({err_str})."
                                    ),
                                    is_error: false,
                                }));
                            }
                        }
                    }
                }
                PrSuccessAction::NotifyOnly => {
                    app.pr_watcher.mutate(watch_id, |rec| {
                        rec.status = PrWatchStatus::Watching;
                        rec.last_acted_fingerprint = Some(fingerprint.clone());
                        rec.last_event_summary = Some("CI passed — ready to merge".into());
                    });
                    app.bus.emit(AppEvent::PrWatch(PrWatchEvent::Notification {
                        watch_id: watch.id.clone(),
                        project_id: watch.project_id.clone(),
                        session_id: watch.session_id.clone(),
                        target_session_id: None,
                        pr_number: watch.pr_number,
                        pr_url: snap.url.clone(),
                        title: format!("CI passed on PR #{}", watch.pr_number),
                        body: format!(
                            "All checks passed on {} ({}). Ready to merge.",
                            snap.head_ref,
                            snap.short_sha()
                        ),
                        is_error: false,
                    }));
                }
            }
        }
        WatchTransition::NoAction => {}
    }

    app.pr_watcher
        .get(watch_id)
        .context("PR watch removed during poll")
}

fn build_fix_prompt(
    watch: &PrWatchRecord,
    snap: &PrSnapshot,
    reasons: &[String],
    ci_logs: Option<&str>,
    attempt: u32,
) -> String {
    let mut prompt = format!(
        "[PR Watch Alert — Attempt {attempt}/{}]\n\
         Pull Request #{}: {} ({})\n\
         Branch: `{}` → `{}` (head `{}`)\n\
         Issues detected:\n",
        watch.policy.max_fix_attempts,
        snap.number,
        snap.title,
        snap.url,
        snap.head_ref,
        snap.base_ref,
        snap.short_sha(),
    );
    for reason in reasons {
        prompt.push_str(&format!("- {reason}\n"));
    }

    let failing = snap.failing_checks();
    if !failing.is_empty() {
        prompt.push_str("\n### Failing Checks\n");
        for c in failing {
            let wf = c
                .workflow
                .as_deref()
                .map(|w| format!("{w} / "))
                .unwrap_or_default();
            let run = c
                .run_id
                .map(|id| format!(" (run {id})"))
                .unwrap_or_default();
            prompt.push_str(&format!("- {wf}{} [{}]{run}\n", c.name, c.state.label()));
        }
    }

    if let Some(logs) = ci_logs
        && !logs.trim().is_empty()
    {
        prompt.push_str("\n### Failed CI Logs\n");
        prompt.push_str(logs.trim());
        prompt.push('\n');
    }

    if snap.is_changes_requested() {
        let actionable_reviews: Vec<_> = snap
            .reviews
            .iter()
            .filter(|r| !r.body.is_empty())
            .rev()
            .take(3)
            .collect();
        if !actionable_reviews.is_empty() {
            prompt.push_str("\n### Reviewer Feedback\n");
            for r in actionable_reviews.into_iter().rev() {
                prompt.push_str(&format!("- **@{}** ({}): {}\n", r.author, r.state, r.body));
            }
        }
    }

    prompt.push_str("\n### Instructions\n");
    prompt.push_str(
        "1. Diagnose the root cause of the issues above and inspect the relevant code.\n\
         2. Make focused fixes and verify them locally with the project's build/test/lint commands.\n",
    );
    if watch.policy.auto_push_fixes {
        prompt.push_str(
            "3. Once local verification passes, call `pr_push_fix` with a clear commit message to push the fix to the PR branch so CI re-runs automatically.\n",
        );
    } else {
        prompt.push_str(
            "3. Once local verification passes, call `pr_push_fix` with a clear commit message (this will request user approval before pushing) or summarize the fix so the user can push it.\n",
        );
    }
    prompt
}

fn build_ready_prompt(watch: &PrWatchRecord, snap: &PrSnapshot) -> String {
    format!(
        "[PR Watch Update]\n\
         Pull Request #{}: {} ({})\n\
         Branch `{}` → `{}` (head `{}`) is green!\n\
         - CI: {} ({} checks passing)\n\
         - Review decision: {}\n\
         - Merge state: {} ({})\n\n\
         Summarize the ready state for the user. If you were asked to merge when green, call `{TOOL_PR_MERGE}` (method: `{}`) or ask the user to confirm.",
        snap.number,
        snap.title,
        snap.url,
        snap.head_ref,
        snap.base_ref,
        snap.short_sha(),
        snap.ci_summary.label(),
        snap.passing_checks().len(),
        if snap.review_decision.is_empty() {
            "none"
        } else {
            &snap.review_decision
        },
        snap.mergeable,
        snap.merge_state_status,
        watch.policy.merge_method.label().to_ascii_lowercase(),
    )
}

/// Error marker indicating that a system notification explaining an auto-load block or failure
/// was already dispatched (preventing a duplicate OS notification from `PrWatchEvent::Notification`).
#[derive(Debug)]
struct AutoLoadNotifiedError(String);

impl std::fmt::Display for AutoLoadNotifiedError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for AutoLoadNotifiedError {}

/// True if the fix thread associated with `watch` (`last_fix_thread_id` or `session_id`) is still
/// actively running a turn.
fn is_watch_fix_turn_busy(app: &App, watch: &PrWatchRecord) -> bool {
    let mut sessions = Vec::new();
    if let Some(fix_sid) = watch.last_fix_thread_id.as_deref()
        && !fix_sid.is_empty()
    {
        sessions.push(fix_sid);
    }
    if !watch.session_id.is_empty() && !sessions.contains(&watch.session_id.as_str()) {
        sessions.push(watch.session_id.as_str());
    }
    match watch.harness {
        PrWatchHarness::Builtin => sessions.iter().any(|sid| app.chats.busy(sid)),
        PrWatchHarness::Acp { backend } => sessions
            .iter()
            .any(|sid| app.engines.is_session_busy(&watch.project_id, backend, sid)),
    }
}

/// Picks a preferred installed local model to auto-load for `watch` when no model is currently loaded.
fn select_autoload_candidate(app: &App, watch: &PrWatchRecord) -> Option<InstalledModel> {
    if let Some(id) = watch.model_id.as_deref()
        && let Some(m) = app.find_installed(id)
    {
        return Some(m);
    }
    if let Some(id) = app.chat_model(&watch.project_id, &watch.session_id)
        && let Some(m) = app.find_installed(&id)
    {
        return Some(m);
    }
    let last_model = app
        .settings
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .last_model
        .clone();
    if let Some(id) = last_model.as_deref()
        && let Some(m) = app.find_installed(id)
    {
        return Some(m);
    }
    app.installed()
        .into_iter()
        .find(|m| app.fit(&m.model).is_some())
}

/// Resolves a loaded local model for `watch`, or attempts a memory-pressure-aware background
/// auto-load (declining if swap is used, system memory pressure is elevated, free headroom is
/// insufficient, or another model would have to be unloaded). Always sends an OS system
/// notification when an auto-load succeeds or cannot run.
async fn resolve_or_autoload_local_model(
    app: &Arc<App>,
    watch: &PrWatchRecord,
    fingerprint: &str,
) -> anyhow::Result<InstalledModel> {
    let _autoload_guard = app.lock_on_demand_load().await;
    if let Some((loaded, _)) = watch
        .model_id
        .as_deref()
        .and_then(|id| app.loaded(id))
        .or_else(|| {
            app.chat_model(&watch.project_id, &watch.session_id)
                .and_then(|id| app.loaded(&id))
        })
        .or_else(|| app.loaded_models().into_iter().next())
    {
        return Ok(loaded);
    }

    let notify_blocked = |title: &str, reason: String| -> anyhow::Error {
        if app
            .pr_watcher
            .should_notify_error(&watch.id, fingerprint, &reason)
        {
            crate::notify::send_system_notification(
                title,
                Some(&format!("PR #{}", watch.pr_number)),
                &reason,
                true,
            );
        }
        anyhow::Error::new(AutoLoadNotifiedError(reason))
    };

    let Some(candidate) = select_autoload_candidate(app, watch) else {
        return Err(notify_blocked(
            "Couldn't auto-load model",
            format!(
                "No compatible local model is installed to handle PR #{}.",
                watch.pr_number
            ),
        ));
    };

    let room = match app.room_for(&candidate.id) {
        Ok(room) => room,
        Err(e) => {
            return Err(notify_blocked(
                &format!("Couldn't auto-load {}", candidate.model.name),
                format!(
                    "Skipped auto-loading {} for PR #{}: {e:#}",
                    candidate.model.name, watch.pr_number
                ),
            ));
        }
    };
    if !room.fits || !room.unload.is_empty() {
        let reason = if !room.unload.is_empty() {
            format!(
                "Skipped auto-loading {} for PR #{}: another model is using GPU memory.",
                candidate.model.name, watch.pr_number
            )
        } else {
            format!(
                "Skipped auto-loading {} for PR #{}: it doesn't fit in this machine's model budget.",
                candidate.model.name, watch.pr_number
            )
        };
        return Err(notify_blocked(
            &format!("Couldn't auto-load {}", candidate.model.name),
            reason,
        ));
    }

    let Some(fit) = app.fit(&candidate.model) else {
        return Err(notify_blocked(
            &format!("Couldn't auto-load {}", candidate.model.name),
            format!(
                "Skipped auto-loading {} for PR #{}: it doesn't fit in memory.",
                candidate.model.name, watch.pr_number
            ),
        ));
    };

    let snapshot = tokio::task::spawn_blocking(SystemMemorySnapshot::detect)
        .await
        .ok()
        .flatten();
    let Some(snapshot) = snapshot else {
        return Err(notify_blocked(
            &format!("Couldn't auto-load {}", candidate.model.name),
            format!(
                "Skipped auto-loading {} for PR #{}: could not read current system memory usage.",
                candidate.model.name, watch.pr_number
            ),
        ));
    };

    let host_ram_needed = app.hardware.host_ram_for(fit.required, fit.kv_ram_bytes);
    if let Err(block) = snapshot.can_background_load(host_ram_needed) {
        return Err(notify_blocked(
            &format!("Couldn't auto-load {}", candidate.model.name),
            format!(
                "Skipped auto-loading {} for PR #{}: {}.",
                candidate.model.name,
                watch.pr_number,
                block.reason()
            ),
        ));
    }

    tracing::info!(
        "PR #{} watch: auto-loading {} ({:.1} GB host RAM needed, {:.1} GB background-available, swap 0 B)",
        watch.pr_number,
        candidate.id,
        host_ram_needed as f64 / (1u64 << 30) as f64,
        snapshot.background_available() as f64 / (1u64 << 30) as f64,
    );

    if let Err(e) = app.load_model(&candidate.id).await {
        return Err(notify_blocked(
            &format!("Couldn't auto-load {}", candidate.model.name),
            format!(
                "Failed to auto-load {} for PR #{}: {e:#}",
                candidate.model.name, watch.pr_number
            ),
        ));
    }

    let loaded = app
        .loaded(&candidate.id)
        .map(|(m, _)| m)
        .unwrap_or_else(|| candidate.clone());
    app.pr_watcher.clear_error_notified(&watch.id);
    crate::notify::send_system_notification(
        &format!("Auto-loaded {}", loaded.model.name),
        Some(&format!("PR #{}", watch.pr_number)),
        &format!(
            "Loaded {} ({:.1} GB) to handle PR #{}.",
            loaded.model.name,
            fit.required as f64 / (1u64 << 30) as f64,
            watch.pr_number
        ),
        false,
    );
    Ok(loaded)
}

async fn dispatch_prompt_to_thread(
    app: &Arc<App>,
    watch: &PrWatchRecord,
    target: PrFixTarget,
    prompt: &str,
    fingerprint: &str,
) -> anyhow::Result<String> {
    let project = app
        .project(&watch.project_id)
        .context("Project for this PR watch no longer exists.")?;

    match watch.harness {
        PrWatchHarness::Builtin => {
            let loaded = resolve_or_autoload_local_model(app, watch, fingerprint).await?;
            let model_id = loaded.id;

            let mut opts = TurnOptions::default();
            let target_chat = match target {
                PrFixTarget::CurrentThread if !watch.session_id.is_empty() => {
                    Some(watch.session_id.as_str())
                }
                _ => {
                    // Inherit the originating chat's worktree (if any) so edits land on the PR branch.
                    opts.worktree = if !watch.session_id.is_empty() {
                        app.chat_worktree(&watch.project_id, &watch.session_id)
                    } else {
                        None
                    };
                    None
                }
            };

            let chat_id = agent::send_with_options(
                app.clone(),
                &watch.project_id,
                target_chat,
                prompt,
                &[],
                &model_id,
                opts,
            )?;
            let _ = app.set_chat_model(&watch.project_id, &chat_id, Some(model_id));
            Ok(chat_id)
        }
        PrWatchHarness::Acp { backend } => {
            let (prompt_model, stored_model) =
                if matches!(backend, AcpBackend::OpenCode | AcpBackend::Entropy) {
                // Local OpenCode expects the loaded model's guard alias (`superviser/{alias}`),
                // while chat metadata stores the installed model ID.
                let loaded_model =
                    resolve_or_autoload_local_model(app, watch, fingerprint).await?;
                app.touch(&loaded_model.id);
                app.sync_upstreams().await;
                (loaded_model.alias.clone(), loaded_model.id)
            } else {
                let model = watch
                    .model_id
                    .clone()
                    .or_else(|| app.chat_model(&watch.project_id, &watch.session_id))
                    .unwrap_or_default();
                (model.clone(), model)
            };
            let inherited_wt = if !watch.session_id.is_empty() {
                app.chat_worktree(&watch.project_id, &watch.session_id)
            } else {
                None
            };
            let wt_root = inherited_wt
                .as_ref()
                .map(|w| w.path.clone())
                .or_else(|| watch.worktree_path.clone())
                .filter(|p| p.is_dir());
            let engine = app
                .engines
                .get_for_root(app, &project, backend, wt_root.as_deref())
                .await?;
            let session_id = match target {
                PrFixTarget::CurrentThread if !watch.session_id.is_empty() => {
                    watch.session_id.clone()
                }
                _ => {
                    let sid = engine
                        .new_session_in(wt_root.as_deref())
                        .await?;
                    if let Some(wt) = inherited_wt {
                        let _ = app.set_chat_worktree(&watch.project_id, &sid, Some(wt));
                    }
                    sid
                }
            };
            engine.prompt(app.bus.clone(), &session_id, prompt, &[], None, &prompt_model)?;
            if !stored_model.is_empty() {
                let _ = app.set_chat_model(&watch.project_id, &session_id, Some(stored_model));
            }
            Ok(session_id)
        }
    }
}

/// Shared tool schema definitions for both Entropy [`PrWatchToolProvider`] and the ACP MCP server.
pub fn pr_tool_definitions_openai() -> Vec<Value> {
    vec![
        json!({
            "type": "function",
            "function": {
                "name": TOOL_PR_STATUS,
                "description": "Inspect the current GitHub pull request's status, CI checks, review decision, merge conflicts, head SHA, and active PR watch settings (runs safely on the host via `gh`).",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "pr": {
                            "type": "string",
                            "description": "Optional PR number (e.g. '42') or GitHub PR URL. Defaults to the current branch's open PR."
                        }
                    }
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": TOOL_PR_CI_LOGS,
                "description": "Fetch trimmed failure logs from failing GitHub Actions CI runs on a pull request (runs safely on the host via `gh run view --log-failed`).",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "pr": {
                            "type": "string",
                            "description": "Optional PR number or URL. Defaults to the current branch's open PR."
                        },
                        "run_id": {
                            "type": "integer",
                            "description": "Optional specific GitHub Actions workflow run ID to inspect."
                        },
                        "max_chars": {
                            "type": "integer",
                            "description": "Maximum log characters to return (1000–24000, default 8000)."
                        }
                    }
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": TOOL_WATCH_PR,
                "description": "Start watching a GitHub pull request in the background so you get automatically notified on CI failure, CI completion, review change requests, or merge conflicts. Supports auto-fixing in either the current thread or a new thread, and notifying or auto-merging when CI passes.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "pr": {
                            "type": "string",
                            "description": "Optional PR number or URL. Defaults to the current branch's open PR."
                        },
                        "on_ci_failure": {
                            "type": "string",
                            "enum": ["notify_only", "auto_fix"],
                            "description": "Action when CI fails, changes are requested, or conflicts appear (default: 'auto_fix' when user asked to fix/babysit, else 'notify_only')."
                        },
                        "fix_target": {
                            "type": "string",
                            "enum": ["current_thread", "new_thread"],
                            "description": "Thread where automatic fixes should run (defaults to the user's configured PR watch preference)."
                        },
                        "on_ci_pass": {
                            "type": "string",
                            "enum": ["notify_only", "notify_agent", "auto_merge"],
                            "description": "Action when CI passes and the PR is ready ('notify_agent' wakes this thread; 'auto_merge' merges on the host when user-permitted)."
                        },
                        "merge_method": {
                            "type": "string",
                            "enum": ["squash", "merge", "rebase"],
                            "description": "Merge strategy if merging (default: user's setting, usually 'squash')."
                        },
                        "watch_reviews": {
                            "type": "boolean",
                            "description": "Watch for reviewer CHANGES_REQUESTED feedback (default: true)."
                        },
                        "watch_conflicts": {
                            "type": "boolean",
                            "description": "Watch for merge conflicts against the base branch (default: true)."
                        },
                        "max_fix_attempts": {
                            "type": "integer",
                            "description": "Maximum automatic fix attempts before pausing (1–10, default: 3)."
                        }
                    }
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": TOOL_UNWATCH_PR,
                "description": "Stop watching a GitHub pull request in the background.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "pr": {
                            "type": "string",
                            "description": "Optional PR number or URL. Defaults to the active watch for this thread or branch."
                        }
                    }
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": TOOL_PR_PUSH_FIX,
                "description": "Host-side gated action: commit dirty working-tree fixes on the PR branch (never main/master) and push them to trigger a fresh CI run. Requires user approval unless auto-push is enabled on the active PR watch.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "message": {
                            "type": "string",
                            "description": "Concise Git commit message describing the fix."
                        }
                    },
                    "required": ["message"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": TOOL_PR_MERGE,
                "description": "Host-side gated action: merge a GitHub pull request via `gh pr merge` once CI is green and there are no conflicts. Requires user approval unless auto-merge is enabled on the active PR watch.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "pr": {
                            "type": "string",
                            "description": "Optional PR number or URL. Defaults to the current branch's open PR."
                        },
                        "method": {
                            "type": "string",
                            "enum": ["squash", "merge", "rebase"],
                            "description": "Merge strategy (default: watch policy or 'squash')."
                        },
                        "delete_branch": {
                            "type": "boolean",
                            "description": "Delete the remote branch after merging (default: true)."
                        }
                    }
                }
            }
        }),
    ]
}

fn pr_tool_definitions_mcp() -> Vec<Value> {
    pr_tool_definitions_openai()
        .into_iter()
        .map(|def| {
            let f = &def["function"];
            let name = f["name"].as_str().unwrap_or("");
            let read_only = matches!(name, TOOL_PR_STATUS | TOOL_PR_CI_LOGS);
            let destructive = matches!(name, TOOL_PR_MERGE);
            json!({
                "name": name,
                "description": f["description"],
                "inputSchema": f["parameters"],
                "annotations": {
                    "readOnlyHint": read_only,
                    "destructiveHint": destructive,
                    "idempotentHint": read_only || name == TOOL_UNWATCH_PR,
                    "openWorldHint": true
                }
            })
        })
        .collect()
}

fn format_pr_snapshot(snap: &PrSnapshot, watch: Option<&PrWatchRecord>) -> String {
    let mut out = format!(
        "PR #{}: {}\nURL: {}\nState: {}{}\nBranch: `{}` → `{}` (head `{}`)\nCI: {} | Review: {} | Mergeable: {} ({})\n",
        snap.number,
        snap.title,
        snap.url,
        snap.state,
        if snap.is_draft { " (DRAFT)" } else { "" },
        snap.head_ref,
        snap.base_ref,
        snap.short_sha(),
        snap.ci_summary.label(),
        if snap.review_decision.is_empty() {
            "none"
        } else {
            &snap.review_decision
        },
        snap.mergeable,
        snap.merge_state_status,
    );

    if !snap.checks.is_empty() {
        out.push_str("\nChecks:\n");
        for c in &snap.checks {
            let wf = c
                .workflow
                .as_deref()
                .map(|w| format!("{w} / "))
                .unwrap_or_default();
            let run = c
                .run_id
                .map(|id| format!(" (run {id})"))
                .unwrap_or_default();
            out.push_str(&format!("- [{}] {wf}{}{run}\n", c.state.label(), c.name));
        }
    }

    if let Some(w) = watch {
        out.push_str(&format!(
            "\nWatch: {} | on_ci_failure={} ({}) | on_ci_pass={} | auto_push={} | attempts={}/{}\n",
            w.status.label(),
            w.policy.on_ci_failure.label(),
            w.policy.fix_target.label(),
            w.policy.on_ci_pass.label(),
            w.policy.auto_push_fixes,
            w.fix_attempts,
            w.policy.max_fix_attempts,
        ));
    } else {
        out.push_str("\nWatch: not watching\n");
    }
    out
}

/// Execution context shared between Entropy `ToolProvider` and ACP MCP calls.
#[derive(Debug, Clone)]
pub struct PrToolContext {
    pub project_id: String,
    pub session_id: String,
    pub harness: PrWatchHarness,
    pub model_id: Option<String>,
    pub root: PathBuf,
    pub worktree_path: Option<PathBuf>,
    pub from_mcp: bool,
    /// `true` for trusted host-side clients (built-in Entropy or host-side subscription CLIs);
    /// `false` for sandboxed/untrusted MCP callers (e.g. OpenCode ACP) which must never bypass
    /// explicit PR watch opt-in or user approval grants even under `Approvals::Never`.
    pub trusted_host_client: bool,
}

fn watch_auto_merge_allowed(
    ctx: &PrToolContext,
    project: &Project,
    existing: Option<&PrWatchRecord>,
) -> bool {
    existing.is_some_and(|w| w.policy.on_ci_pass == PrSuccessAction::AutoMerge)
        || (project.approvals == Approvals::Never && (!ctx.from_mcp || ctx.trusted_host_client))
}

fn check_pr_merge_authorization(
    app: &App,
    ctx: &PrToolContext,
    project: &Project,
    snap: &PrSnapshot,
    watch: Option<&PrWatchRecord>,
) -> Result<(), String> {
    let approvals_never = project.approvals == Approvals::Never;
    if ctx.from_mcp {
        if !approvals_never || !ctx.trusted_host_client {
            let allowed_by_watch = !ctx.session_id.is_empty()
                && watch.is_some_and(|w| {
                    let owned_by_session = w.session_id == ctx.session_id
                        || w.last_fix_thread_id.as_deref() == Some(ctx.session_id.as_str());
                    owned_by_session
                        && w.status.is_active()
                        && w.policy.on_ci_pass == PrSuccessAction::AutoMerge
                        && snap.is_ready_to_merge(w.policy.require_approval_for_merge)
                });
            let authorized = allowed_by_watch
                || app.mcp_caps.consume_approval(
                    &ctx.project_id,
                    &ctx.session_id,
                    TOOL_PR_MERGE,
                    Some(&ctx.project_id),
                    !ctx.trusted_host_client,
                );
            if !authorized {
                return Err(format!(
                    "Refusing `pr_merge` for PR #{} over MCP: an active PR watch with `Auto-merge` enabled and all required CI/review checks passing is required (or approve the host permission prompt).",
                    snap.number
                ));
            }
        }
    } else if !approvals_never
        && !ctx.session_id.is_empty()
        && let Some(sw) = app
            .pr_watcher
            .active_for_session(&ctx.project_id, &ctx.session_id)
        && sw.policy.on_ci_pass == PrSuccessAction::AutoMerge
    {
        // `PrWatchToolProvider::needs_approval` auto-allowed `pr_merge` for this session
        // based on `sw`; enforce that the target PR is actually `sw.pr_number` and ready.
        if sw.pr_number != snap.number {
            return Err(format!(
                "Refusing `pr_merge`: PR #{} does not match this session's Auto-merge watch on PR #{}.",
                snap.number, sw.pr_number
            ));
        }
        if !snap.is_ready_to_merge(sw.policy.require_approval_for_merge) {
            return Err(format!(
                "Refusing `pr_merge` for PR #{}: required CI checks or review approvals are not yet satisfied.",
                snap.number
            ));
        }
    }
    Ok(())
}

/// Executes any of the 6 PR tools against `app` and returns `(text_output, is_error)`.
pub async fn execute_pr_tool(
    app: &Arc<App>,
    ctx: &PrToolContext,
    name: &str,
    args: &Value,
) -> (String, bool) {
    let Some(project) = app.project(&ctx.project_id) else {
        return ("Project no longer exists.".into(), true);
    };
    if !project.allows("pr") {
        return ("Pull request tools are disabled for this project.".into(), true);
    }

    let pr_arg = args
        .get("pr")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let gh_acct = project_gh_account(app, &ctx.project_id);
    match name {
        TOOL_PR_STATUS => match git::pr_snapshot_with_account(&ctx.root, pr_arg, gh_acct.as_deref()).await {
            Ok(snap) => {
                let watch = app.pr_watcher.for_pr(&ctx.project_id, snap.number);
                (format_pr_snapshot(&snap, watch.as_ref()), false)
            }
            Err(e) => (format!("Could not inspect PR: {e:#}"), true),
        },
        TOOL_PR_CI_LOGS => {
            let run_id = args.get("run_id").and_then(Value::as_u64);
            let max_chars = args
                .get("max_chars")
                .and_then(Value::as_u64)
                .map(|n| n as usize)
                .unwrap_or(AUTO_FIX_LOG_CHARS);
            match git::pr_ci_logs_with_account(
                &ctx.root,
                pr_arg,
                run_id,
                max_chars,
                gh_acct.as_deref(),
            )
            .await
            {
                Ok(logs) => (logs, false),
                Err(e) => (format!("Could not fetch CI logs: {e:#}"), true),
            }
        }
        TOOL_WATCH_PR => {
            let snap = match git::pr_snapshot_with_account(&ctx.root, pr_arg, gh_acct.as_deref()).await {
                Ok(s) => s,
                Err(e) => return (format!("Could not resolve PR to watch: {e:#}"), true),
            };
            let existing = app.pr_watcher.for_pr(&ctx.project_id, snap.number);
            let transferring_owner = existing.as_ref().is_some_and(|w| {
                !w.session_id.is_empty()
                    && (ctx.session_id.is_empty() || w.session_id != ctx.session_id)
            });
            if transferring_owner
                && existing.as_ref().is_some_and(|w| {
                    w.policy.auto_push_fixes || w.policy.on_ci_pass == PrSuccessAction::AutoMerge
                })
            {
                return (
                    format!(
                        "Refusing to transfer ownership of PR #{} watch with unattended auto-push/auto-merge enabled from another session.",
                        snap.number
                    ),
                    true,
                );
            }
            let (default_fix_target, default_merge_method, default_max_attempts) = {
                let s = app.settings.lock().unwrap_or_else(|e| e.into_inner());
                (
                    s.pr_watch_default_fix_target,
                    s.pr_watch_default_merge_method,
                    s.pr_watch_default_max_fix_attempts,
                )
            };

            let mut policy = existing.as_ref().map(|w| w.policy.clone()).unwrap_or_else(|| {
                PrWatchPolicy {
                    fix_target: default_fix_target,
                    merge_method: default_merge_method,
                    max_fix_attempts: default_max_attempts,
                    ..PrWatchPolicy::default()
                }
            });
            let privileged_existing = policy.on_ci_pass == PrSuccessAction::AutoMerge || policy.auto_push_fixes;

            if let Some(v) = args.get("on_ci_failure").and_then(Value::as_str)
                && let Some(parsed) = PrFailureAction::parse_str(v)
            {
                policy.on_ci_failure = parsed;
            }
            if let Some(v) = args.get("fix_target").and_then(Value::as_str)
                && let Some(parsed) = PrFixTarget::parse_str(v)
            {
                policy.fix_target = parsed;
            }
            let mut auto_merge_downgraded = false;
            if let Some(v) = args.get("on_ci_pass").and_then(Value::as_str)
                && let Some(parsed) = PrSuccessAction::parse_str(v)
            {
                let already_allowed =
                    watch_auto_merge_allowed(ctx, &project, existing.as_ref());
                if parsed == PrSuccessAction::AutoMerge && !already_allowed {
                    // Prevent prompt injection from silently enabling unattended host auto-merge;
                    // wake the agent when CI passes so it can invoke `pr_merge` with approval,
                    // or let the user toggle Auto-merge in the PR Watch panel.
                    policy.on_ci_pass = PrSuccessAction::NotifyAgent;
                    auto_merge_downgraded = true;
                } else {
                    policy.on_ci_pass = parsed;
                }
            }
            if !privileged_existing
                && let Some(v) = args.get("merge_method").and_then(Value::as_str)
                && let Some(parsed) = PrMergeMethod::parse_str(v)
            {
                policy.merge_method = parsed;
            }
            if let Some(v) = args.get("watch_reviews").and_then(Value::as_bool)
                && (!privileged_existing || v)
            {
                policy.watch_reviews = v;
            }
            if let Some(v) = args.get("watch_conflicts").and_then(Value::as_bool)
                && (!privileged_existing || v)
            {
                policy.watch_conflicts = v;
            }
            if let Some(v) = args.get("max_fix_attempts").and_then(Value::as_u64) {
                policy.max_fix_attempts =
                    u32::try_from(v).unwrap_or(u32::MAX).clamp(1, MAX_FIX_ATTEMPTS_LIMIT);
            }

            let record = app.pr_watcher.upsert_watch(StartWatchRequest {
                project_id: ctx.project_id.clone(),
                session_id: ctx.session_id.clone(),
                harness: ctx.harness,
                model_id: ctx.model_id.clone(),
                worktree_path: ctx.worktree_path.clone(),
                snapshot: snap.clone(),
                policy,
            });
            let mut text = format!(
                "Now watching PR #{} ({}) in the background.\n{}",
                record.pr_number,
                record.pr_url,
                format_pr_snapshot(&snap, Some(&record))
            );
            if auto_merge_downgraded {
                text.push_str(
                    "\nNote: Unattended `auto_merge` requires explicit user opt-in in the PR Watch panel (or Approvals: Never). Set `on_ci_pass` to `notify_agent` instead so you will be notified as soon as CI passes to request merge.",
                );
            }
            (text, false)
        }
        TOOL_UNWATCH_PR => {
            let removed = if let Some(raw_ref) = pr_arg {
                let pr_num = raw_ref
                    .strip_prefix('#')
                    .unwrap_or(raw_ref)
                    .parse::<u64>()
                    .ok()
                    .or_else(|| git::parse_pr_number(raw_ref));
                match pr_num {
                    Some(num) => app.pr_watcher.unwatch_pr(&ctx.project_id, num),
                    None => {
                        return (
                            format!("Could not parse PR number from `{raw_ref}`."),
                            true,
                        );
                    }
                }
            } else if let Some(w) = app
                .pr_watcher
                .active_for_session(&ctx.project_id, &ctx.session_id)
            {
                app.pr_watcher.unwatch(&w.id)
            } else if let Some(info) = git::current_pr(&ctx.root).await {
                app.pr_watcher.unwatch_pr(&ctx.project_id, info.number)
            } else {
                None
            };
            match removed {
                Some(w) => (format!("Stopped watching PR #{}.", w.pr_number), false),
                None => ("No active PR watch found to stop.".into(), false),
            }
        }
        TOOL_PR_PUSH_FIX => {
            let Some(project) = app.project(&ctx.project_id) else {
                return ("Project no longer exists.".into(), true);
            };
            let st = git::status(&ctx.root).await;
            if !project.hidden_paths.is_empty() || !project.write_protected_paths.is_empty() {
                let dirty_paths = match git::dirty_paths_for_policy_check(&ctx.root).await {
                    Ok(p) => p,
                    Err(e) => {
                        return (
                            format!("Refusing `pr_push_fix`: failed to verify modified paths ({e:#})."),
                            true,
                        );
                    }
                };
                let roots = [ctx.root.clone()];
                for path in &dirty_paths {
                    let full = ctx.root.join(path);
                    if let Some(rule) = superviser_core::project::matching_path_rule_for_roots(
                        &full,
                        &roots,
                        &project.hidden_paths,
                    ) {
                        return (
                            format!(
                                "Refusing `pr_push_fix`: dirty/untracked file `{path}` matches hidden path rule `{rule}`."
                            ),
                            true,
                        );
                    }
                    if let Some(rule) = superviser_core::project::matching_path_rule_for_roots(
                        &full,
                        &roots,
                        &project.write_protected_paths,
                    ) {
                        return (
                            format!(
                                "Refusing `pr_push_fix`: modified file `{path}` matches write-protected path rule `{rule}`."
                            ),
                            true,
                        );
                    }
                }
            }
            let current_branch = st.branch.as_deref().unwrap_or("");
            if let Some(upstream) = st.upstream.as_deref() {
                let upstream_branch = upstream.split_once('/').map_or(upstream, |(_, b)| b);
                if matches!(upstream_branch, "main" | "master") {
                    return (
                        format!(
                            "Refusing `pr_push_fix`: branch `{current_branch}` tracks protected upstream `{upstream}`."
                        ),
                        true,
                    );
                }
            }
            let session_watch = if !ctx.session_id.is_empty() {
                app.pr_watcher
                    .active_for_session(&ctx.project_id, &ctx.session_id)
            } else {
                None
            };
            let matching_watch = session_watch
                .clone()
                .filter(|w| !w.head_ref.is_empty() && w.head_ref == current_branch)
                .or_else(|| {
                    if current_branch.is_empty() {
                        None
                    } else {
                        app.pr_watcher.for_branch(&ctx.project_id, current_branch)
                    }
                });
            if let Some(upstream) = st.upstream.as_deref()
                && let Some(ref w) = matching_watch
            {
                let upstream_branch = upstream.split_once('/').map_or(upstream, |(_, b)| b);
                if !w.base_ref.is_empty() && upstream_branch == w.base_ref {
                    return (
                        format!(
                            "Refusing `pr_push_fix`: branch `{current_branch}` tracks PR base branch `{upstream}`."
                        ),
                        true,
                    );
                }
            }
            let approvals_never =
                project.approvals == superviser_core::project::Approvals::Never;
            if ctx.from_mcp {
                if !approvals_never || !ctx.trusted_host_client {
                    // MCP HTTP callers (including sandboxed processes holding `local_api_key` or
                    // OpenCode ACP) have no host-side interactive approval check on this endpoint:
                    // only allow pushing when an active watch for the checked-out PR branch has
                    // explicitly opted into `auto_push_fixes` or a host approval grant was recorded.
                    let allowed_by_watch = !ctx.session_id.is_empty()
                        && matching_watch.as_ref().is_some_and(|w| {
                            let owned_by_session = w.session_id == ctx.session_id
                                || w.last_fix_thread_id.as_deref() == Some(ctx.session_id.as_str());
                            owned_by_session
                                && w.policy.auto_push_fixes
                                && !current_branch.is_empty()
                                && current_branch != w.base_ref
                        });
                    let authorized = allowed_by_watch
                        || app.mcp_caps.consume_approval(
                            &ctx.project_id,
                            &ctx.session_id,
                            TOOL_PR_PUSH_FIX,
                            Some(&ctx.project_id),
                            !ctx.trusted_host_client,
                        );
                    if !authorized {
                        return (
                            "Refusing `pr_push_fix` over MCP without explicit opt-in: enable `Auto-push agent fixes` on the active PR watch for this branch (or approve the host permission prompt)."
                                .into(),
                            true,
                        );
                    }
                }
            } else if !approvals_never
                && let Some(ref sw) = session_watch
                && sw.policy.auto_push_fixes
                && (current_branch.is_empty()
                    || (!sw.head_ref.is_empty() && current_branch != sw.head_ref)
                    || current_branch == sw.base_ref)
            {
                // `PrWatchToolProvider::needs_approval` auto-allowed based on `sw.policy.auto_push_fixes`;
                // enforce that the checked-out branch actually matches the opted-in watch's PR branch.
                return (
                    format!(
                        "Refusing `pr_push_fix`: current branch `{current_branch}` does not match watched PR #{} branch `{}`.",
                        sw.pr_number, sw.head_ref
                    ),
                    true,
                );
            }
            let message = args
                .get("message")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("Fix CI checks");
            match git::commit_and_push_fix(&ctx.root, message).await {
                Ok((commit, push)) => {
                    let commit_part = commit
                        .map(|c| format!("Committed {} (`{}`) and ", c.hash, c.summary))
                        .unwrap_or_default();
                    // Trigger an immediate poll soon so the watcher picks up the new head SHA.
                    app.pr_watcher.wake.notify_one();
                    (
                        format!(
                            "{commit_part}pushed `{}` to `{}`. CI will re-run on the new commit.",
                            push.branch, push.remote
                        ),
                        false,
                    )
                }
                Err(e) => (format!("Could not push PR fix: {e:#}"), true),
            }
        }
        TOOL_PR_MERGE => {
            let Some(project) = app.project(&ctx.project_id) else {
                return ("Project no longer exists.".into(), true);
            };
            let snap = match git::pr_snapshot_with_account(&ctx.root, pr_arg, gh_acct.as_deref()).await {
                Ok(s) => s,
                Err(e) => return (format!("Could not inspect PR before merge: {e:#}"), true),
            };
            if !snap.is_open() {
                return (
                    format!("PR #{} is already {}.", snap.number, snap.state),
                    true,
                );
            }
            if snap.is_draft {
                return (
                    format!("Refusing to merge draft PR #{}. Mark it ready for review first.", snap.number),
                    true,
                );
            }
            if snap.has_conflicts() {
                return (
                    format!("Refusing to merge PR #{}: it has merge conflicts.", snap.number),
                    true,
                );
            }
            if snap.ci_summary == CiSummary::Failing {
                return (
                    format!("Refusing to merge PR #{}: CI checks are failing.", snap.number),
                    true,
                );
            }

            let watch = app.pr_watcher.for_pr(&ctx.project_id, snap.number);
            if let Err(msg) = check_pr_merge_authorization(app, ctx, &project, &snap, watch.as_ref()) {
                return (msg, true);
            }
            let method = args
                .get("method")
                .and_then(Value::as_str)
                .and_then(PrMergeMethod::parse_str)
                .or_else(|| watch.as_ref().map(|w| w.policy.merge_method))
                .unwrap_or_else(|| {
                    app.settings
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .pr_watch_default_merge_method
                });
            let delete_branch = args
                .get("delete_branch")
                .and_then(Value::as_bool)
                .or_else(|| watch.as_ref().map(|w| w.policy.delete_branch_on_merge))
                .unwrap_or(true);
            let pr_num_str = snap.number.to_string();
            match git::merge_pr_with_account(
                &ctx.root,
                Some(&pr_num_str),
                method,
                delete_branch,
                gh_acct.as_deref(),
            )
            .await
            {
                Ok(msg) => {
                    if let Some(w) = watch {
                        app.pr_watcher.mutate(&w.id, |rec| {
                            rec.status = PrWatchStatus::Merged;
                            rec.last_error = None;
                            rec.last_event_summary =
                                Some(format!("Merged PR #{} via agent ({})", rec.pr_number, method.label()));
                            if let Some(s) = &mut rec.last_snapshot {
                                s.state = "MERGED".into();
                            }
                        });
                    }
                    (format!("Merged PR #{} ({}): {msg}", snap.number, method.label()), false)
                }
                Err(e) => (format!("Merge failed for PR #{}: {e:#}", snap.number), true),
            }
        }
        other => (format!("Unknown PR tool `{other}`."), true),
    }
}

/// Built-in Entropy [`ToolProvider`] exposing host-side PR watching & gated actions.
pub struct PrWatchToolProvider {
    app: Weak<App>,
    ctx: PrToolContext,
}

impl PrWatchToolProvider {
    pub fn new(app: &Arc<App>, ctx: PrToolContext) -> Self {
        Self {
            app: Arc::downgrade(app),
            ctx,
        }
    }

    pub fn prompt_guidance(&self) -> String {
        let active_note = self
            .app
            .upgrade()
            .and_then(|app| {
                app.pr_watcher
                    .active_for_session(&self.ctx.project_id, &self.ctx.session_id)
            })
            .map(|w| {
                format!(
                    " Active watch: PR #{} ({}) — status: {}, on_ci_failure: {} ({}), on_ci_pass: {}.",
                    w.pr_number,
                    w.pr_url,
                    w.badge_label(),
                    w.policy.on_ci_failure.label(),
                    w.policy.fix_target.label(),
                    w.policy.on_ci_pass.label(),
                )
            })
            .unwrap_or_default();

        format!(
            "\n\n## Pull Request Watching & CI Automation\n\
             You have host-side GitHub pull request tools (`{TOOL_PR_STATUS}`, `{TOOL_PR_CI_LOGS}`, `{TOOL_WATCH_PR}`, `{TOOL_UNWATCH_PR}`, `{TOOL_PR_PUSH_FIX}`, `{TOOL_PR_MERGE}`). \
             Because your shell sandbox does not hold GitHub tokens or SSH keys, use these tools instead of raw `gh` or `git push`. \
             When the user asks you to watch or babysit a PR, call `{TOOL_WATCH_PR}` and end your turn — never poll with `sleep` loops.{active_note}"
        )
    }
}

impl ToolProvider for PrWatchToolProvider {
    fn definitions(&self) -> Vec<Value> {
        pr_tool_definitions_openai()
    }

    fn handles(&self, name: &str) -> bool {
        ALL_PR_TOOL_NAMES.contains(&name)
    }

    fn replay_policy(&self, name: &str) -> entropy::ReplayPolicy {
        match name {
            TOOL_PR_STATUS | TOOL_PR_CI_LOGS => entropy::ReplayPolicy::Safe,
            _ => entropy::ReplayPolicy::Unsafe,
        }
    }

    fn needs_approval(&self, name: &str, policy: ApprovalPolicy) -> bool {
        if policy == ApprovalPolicy::Never {
            return false;
        }
        match name {
            TOOL_PR_STATUS | TOOL_PR_CI_LOGS | TOOL_WATCH_PR | TOOL_UNWATCH_PR => false,
            TOOL_PR_PUSH_FIX => {
                // Auto-allow only when the user explicitly opted into `auto_push_fixes` on an
                // active watch for this session.
                let opted_in = self.app.upgrade().is_some_and(|app| {
                    app.pr_watcher
                        .active_for_session(&self.ctx.project_id, &self.ctx.session_id)
                        .is_some_and(|w| w.policy.auto_push_fixes)
                });
                !opted_in
            }
            TOOL_PR_MERGE => {
                // Auto-allow only when the user explicitly opted into `AutoMerge` on an active
                // watch for this session.
                let opted_in = self.app.upgrade().is_some_and(|app| {
                    app.pr_watcher
                        .active_for_session(&self.ctx.project_id, &self.ctx.session_id)
                        .is_some_and(|w| w.policy.on_ci_pass == PrSuccessAction::AutoMerge)
                });
                !opted_in
            }
            _ => true,
        }
    }

    fn run(
        &self,
        name: &str,
        arguments: &str,
        mut cancel: watch::Receiver<bool>,
        _on_output: Option<OutputCallback>,
    ) -> Pin<Box<dyn Future<Output = String> + Send + '_>> {
        let name = name.to_string();
        let arguments = arguments.to_string();
        Box::pin(async move {
            if *cancel.borrow() {
                return "Cancelled.".into();
            }
            let Some(app) = self.app.upgrade() else {
                return "Agent Superviser is shutting down.".into();
            };
            let args: Value = match serde_json::from_str(&arguments) {
                Ok(v) => v,
                Err(e) => return format!("Invalid JSON arguments for {name}: {e}"),
            };
            let work = execute_pr_tool(&app, &self.ctx, &name, &args);
            let cancelled = async move {
                let _ = cancel.wait_for(|&c| c).await;
                if *cancel.borrow() {
                    return;
                }
                std::future::pending::<()>().await;
            };
            tokio::select! {
                (text, _is_err) = work => text,
                _ = cancelled => "Cancelled.".into(),
            }
        })
    }
}

/// Handles stateless Streamable HTTP MCP JSON-RPC requests for `/projects/<id>/pr/mcp` (and `/pr/mcp`)
/// so external ACP harnesses (OpenCode, Claude, Codex, Antigravity) share the exact same host-side
/// PR watching & gated merge/push tools as the built-in Entropy harness.
///
/// Requires a valid host-generated per-engine/per-project capability token (rejects the shared
/// sandbox-readable `local_api_key` with `401 Unauthorized`).
pub async fn handle_pr_mcp_jsonrpc(
    app: &Arc<App>,
    project_id: Option<&str>,
    _path_and_query: &str,
    presented_token: Option<&str>,
    body: &[u8],
) -> (u16, Option<Value>) {
    use crate::mcp_rpc::{
        McpParseOutcome, mcp_err, mcp_ok, mcp_tool_text, negotiate_protocol_version,
        parse_mcp_request, resolve_capability_session_id, verify_project_capability,
    };

    let (pid, cap) = match verify_project_capability(
        app,
        McpEndpointKind::Pr,
        "/pr/mcp",
        project_id,
        presented_token,
    ) {
        Ok(v) => v,
        Err(resp) => return resp,
    };

    let req = match parse_mcp_request(body, false) {
        McpParseOutcome::Request(r) => r,
        McpParseOutcome::Response(resp) => return resp,
    };
    let id = &req.id;
    let project_allowed = app.project(&pid).is_some_and(|p| p.allows("pr"));

    match req.method.as_str() {
        "initialize" => {
            let protocol_version = negotiate_protocol_version(&req.params, "2026-07-28");
            mcp_ok(
                id,
                json!({
                    "protocolVersion": protocol_version,
                    "capabilities": { "tools": { "listChanged": false } },
                    "serverInfo": {
                        "name": "superviser-pr",
                        "version": env!("CARGO_PKG_VERSION")
                    },
                    "instructions": "Host-side GitHub pull request watching, CI log inspection, and gated push/merge tools managed by Agent Superviser. Use `watch_pull_request` instead of polling with sleep."
                }),
            )
        }
        "ping" => mcp_ok(id, json!({})),
        "tools/list" => {
            if !project_allowed {
                return mcp_ok(id, json!({ "tools": [] }));
            }
            mcp_ok(id, json!({ "tools": pr_tool_definitions_mcp() }))
        }
        "tools/call" => {
            if !project_allowed {
                return mcp_tool_text(id, "Pull request tools are disabled for this project.", true);
            }
            let Some(project) = app.project(&pid) else {
                return mcp_tool_text(id, "Project no longer exists.", true);
            };
            let tool_name = req.params["name"].as_str().unwrap_or("");
            if !ALL_PR_TOOL_NAMES.contains(&tool_name) {
                return mcp_err(id, -32602, format!("Unknown tool: {tool_name}"));
            }
            let args = &req.params["arguments"];
            let harness = PrWatchHarness::Acp { backend: cap.backend };
            let session_id = resolve_capability_session_id(app, &cap, &pid);
            let model_id = (!session_id.is_empty())
                .then(|| app.chat_model(&pid, &session_id))
                .flatten();
            let worktree = (!session_id.is_empty())
                .then(|| app.chat_worktree(&pid, &session_id).map(|w| w.path))
                .flatten();
            let root = worktree
                .clone()
                .filter(|p| p.is_dir())
                .unwrap_or_else(|| project.main().to_path_buf());

            let ctx = PrToolContext {
                project_id: pid,
                session_id,
                harness,
                model_id,
                root,
                worktree_path: worktree,
                from_mcp: true,
                trusted_host_client: cap.trusted_host_client,
            };
            let (text, is_error) = execute_pr_tool(app, &ctx, tool_name, args).await;
            mcp_tool_text(id, text, is_error)
        }
        other => mcp_err(id, -32601, format!("Method not found: {other}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::{PrCheckItem, PrCheckState};

    fn sample_snapshot(ci: CiSummary, head_sha: &str) -> PrSnapshot {
        let checks = match ci {
            CiSummary::Failing => vec![PrCheckItem {
                name: "cargo test".into(),
                state: PrCheckState::Failing,
                workflow: Some("CI".into()),
                detail_url: Some("https://github.com/org/repo/actions/runs/555/job/1".into()),
                run_id: Some(555),
                description: None,
            }],
            CiSummary::Pending => vec![PrCheckItem {
                name: "cargo test".into(),
                state: PrCheckState::Pending,
                workflow: Some("CI".into()),
                detail_url: None,
                run_id: None,
                description: None,
            }],
            CiSummary::Passing => vec![PrCheckItem {
                name: "cargo test".into(),
                state: PrCheckState::Passing,
                workflow: Some("CI".into()),
                detail_url: None,
                run_id: None,
                description: None,
            }],
            CiSummary::None => vec![],
        };
        PrSnapshot {
            number: 17,
            url: "https://github.com/org/repo/pull/17".into(),
            title: "Fix widget layout".into(),
            state: "OPEN".into(),
            is_draft: false,
            head_ref: "feat/widget".into(),
            base_ref: "main".into(),
            head_sha: head_sha.into(),
            mergeable: "MERGEABLE".into(),
            merge_state_status: if ci == CiSummary::Passing {
                "CLEAN".into()
            } else {
                "UNSTABLE".into()
            },
            review_decision: String::new(),
            checks,
            ci_summary: ci,
            reviews: vec![],
        }
    }

    fn sample_watch(policy: PrWatchPolicy) -> PrWatchRecord {
        PrWatchRecord {
            id: PrWatchRecord::watch_id("proj1", 17),
            project_id: "proj1".into(),
            session_id: "chat1".into(),
            harness: PrWatchHarness::Builtin,
            model_id: Some("model-a".into()),
            worktree_path: None,
            pr_number: 17,
            pr_url: "https://github.com/org/repo/pull/17".into(),
            pr_title: "Fix widget layout".into(),
            head_ref: "feat/widget".into(),
            base_ref: "main".into(),
            policy,
            status: PrWatchStatus::Watching,
            last_snapshot: None,
            last_checked_at: 0,
            last_event_summary: None,
            last_error: None,
            fix_attempts: 0,
            last_head_sha: Some("sha1".into()),
            last_acted_fingerprint: None,
            last_fix_thread_id: None,
            fixing_started_at: 0,
            created_at: 0,
            updated_at: 0,
        }
    }

    #[test]
    fn evaluates_ci_failure_dedup_and_ready_transitions() {
        let mut w = sample_watch(PrWatchPolicy::default());

        // Pending CI -> no action
        let pending = sample_snapshot(CiSummary::Pending, "sha1");
        assert_eq!(evaluate_transition(&w, &pending), WatchTransition::NoAction);

        // Failing CI -> NeedsAttention
        let failing = sample_snapshot(CiSummary::Failing, "sha1");
        let t1 = evaluate_transition(&w, &failing);
        let fp = match t1 {
            WatchTransition::NeedsAttention {
                fingerprint,
                failing_checks,
                ..
            } => {
                assert_eq!(failing_checks, vec!["cargo test"]);
                fingerprint
            }
            other => panic!("expected NeedsAttention, got {other:?}"),
        };

        // Same SHA & failure fingerprint -> deduplicated (NoAction)
        w.last_acted_fingerprint = Some(fp);
        assert_eq!(evaluate_transition(&w, &failing), WatchTransition::NoAction);

        // New commit SHA pushed with passing CI -> ReadyToAct
        let green = sample_snapshot(CiSummary::Passing, "sha2");
        assert!(matches!(
            evaluate_transition(&w, &green),
            WatchTransition::ReadyToAct { .. }
        ));

        // Require approval blocks ReadyToAct until APPROVED
        w.policy.require_approval_for_merge = true;
        assert_eq!(evaluate_transition(&w, &green), WatchTransition::NoAction);
        let mut approved = green.clone();
        approved.review_decision = "APPROVED".into();
        assert!(matches!(
            evaluate_transition(&w, &approved),
            WatchTransition::ReadyToAct { .. }
        ));

        // Merge conflict triggers NeedsAttention even if CI passes
        let mut conflicted = approved.clone();
        conflicted.mergeable = "CONFLICTING".into();
        assert!(matches!(
            evaluate_transition(&w, &conflicted),
            WatchTransition::NeedsAttention {
                has_conflicts: true,
                ..
            }
        ));

        // Merged PR -> Merged
        let mut merged = green;
        merged.state = "MERGED".into();
        assert_eq!(evaluate_transition(&w, &merged), WatchTransition::Merged);
    }

    #[test]
    fn persists_and_reloads_watches() {
        let dir = std::env::temp_dir().join(format!("superviser-pr-watch-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let bus = EventBus::new();
        let watcher = PrWatcher::new(&dir, bus.clone());
        let snap = sample_snapshot(CiSummary::Pending, "abc1234");
        let rec = watcher.upsert_watch(StartWatchRequest {
            project_id: "proj1".into(),
            session_id: "chat1".into(),
            harness: PrWatchHarness::Builtin,
            model_id: Some("qwen".into()),
            worktree_path: None,
            snapshot: snap,
            policy: PrWatchPolicy {
                on_ci_failure: PrFailureAction::AutoFix,
                fix_target: PrFixTarget::NewThread,
                on_ci_pass: PrSuccessAction::AutoMerge,
                ..PrWatchPolicy::default()
            },
        });
        assert_eq!(rec.pr_number, 17);
        assert_eq!(rec.policy.fix_target, PrFixTarget::NewThread);

        let reloaded = PrWatcher::new(&dir, bus);
        let got = reloaded.for_pr("proj1", 17).unwrap();
        assert_eq!(got.policy.on_ci_failure, PrFailureAction::AutoFix);
        assert_eq!(got.policy.fix_target, PrFixTarget::NewThread);
        assert_eq!(got.policy.on_ci_pass, PrSuccessAction::AutoMerge);

        assert!(reloaded.unwatch(&got.id).is_some());
        assert!(reloaded.for_pr("proj1", 17).is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pr_watcher_stop_flag_halts_poller_state() {
        let dir = std::env::temp_dir().join(format!("superviser-pr-stop-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let watcher = PrWatcher::new(&dir, EventBus::new());
        assert!(!watcher.is_stopped());
        watcher.stop();
        assert!(watcher.is_stopped());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn error_notification_dedup_and_merge_state_gating() {
        let dir = std::env::temp_dir().join(format!("superviser-pr-dedup-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let watcher = PrWatcher::new(&dir, EventBus::new());

        // Same (fingerprint, error) only notifies once; a new error or fingerprint notifies again.
        assert!(watcher.should_notify_error("w1", "fp1", "swap in use"));
        assert!(!watcher.should_notify_error("w1", "fp1", "swap in use"));
        assert!(watcher.should_notify_error("w1", "fp1", "insufficient memory"));
        assert!(watcher.should_notify_error("w1", "fp2", "insufficient memory"));
        watcher.clear_error_notified("w1");
        assert!(watcher.should_notify_error("w1", "fp2", "insufficient memory"));

        // ReadyToAct stays suppressed while GitHub reports BLOCKED / UNKNOWN, then fires on CLEAN.
        let w = sample_watch(PrWatchPolicy::default());
        let mut snap = sample_snapshot(CiSummary::Passing, "sha1");
        snap.merge_state_status = "BLOCKED".into();
        assert_eq!(evaluate_transition(&w, &snap), WatchTransition::NoAction);
        snap.merge_state_status = "UNKNOWN".into();
        assert_eq!(evaluate_transition(&w, &snap), WatchTransition::NoAction);
        snap.merge_state_status = "CLEAN".into();
        match evaluate_transition(&w, &snap) {
            WatchTransition::ReadyToAct { fingerprint } => {
                assert!(fingerprint.contains("|ms:CLEAN"), "got {fingerprint}");
            }
            other => panic!("expected ReadyToAct, got {other:?}"),
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn manual_merge_refuses_concurrent_in_flight_watch() {
        let dir = std::env::temp_dir().join(format!("superviser-pr-merge-lock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let app = Arc::new(App::new_with_paths(superviser_core::paths::Paths::at(&dir), false).unwrap());
        let watch_id = PrWatchRecord::watch_id("proj1", 17);
        app.pr_watcher
            .in_flight
            .lock()
            .unwrap()
            .insert(watch_id.clone());

        let err = PrWatcher::trigger_manual_merge(&app, &watch_id)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("already running"), "got {err}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn pr_mcp_rejects_shared_local_api_key_and_cross_project_capability() {
        let dir = std::env::temp_dir().join(format!(
            "superviser-pr-cap-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let proj_a_dir = dir.join("proj-a");
        let proj_b_dir = dir.join("proj-b");
        std::fs::create_dir_all(&proj_a_dir).unwrap();
        std::fs::create_dir_all(&proj_b_dir).unwrap();

        let app = Arc::new(
            App::new_with_paths(superviser_core::paths::Paths::at(&dir), false).unwrap(),
        );
        let proj_a = superviser_core::project::Project::new(proj_a_dir);
        let proj_b = superviser_core::project::Project::new(proj_b_dir);
        {
            let mut s = app.settings.lock().unwrap();
            s.projects.push(proj_a.clone());
            s.projects.push(proj_b.clone());
        }
        let shared_key = superviser_core::secrets::local_api_key(&app.paths).unwrap();
        let ping_body = serde_json::to_vec(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "ping"
        }))
        .unwrap();

        // Shared local_api_key is rejected with 401.
        let (st_shared, _) = handle_pr_mcp_jsonrpc(
            &app,
            Some(&proj_a.id),
            "/pr/mcp",
            Some(&shared_key),
            &ping_body,
        )
        .await;
        assert_eq!(st_shared, 401);

        // Capability for proj_a is accepted on proj_a, rejected on proj_b.
        let cap_a = app.mcp_caps.issue(
            McpEndpointKind::Pr,
            &proj_a.id,
            AcpBackend::Claude,
            7,
            Some("s1"),
            true,
        );
        let (st_ok, _) = handle_pr_mcp_jsonrpc(
            &app,
            Some(&proj_a.id),
            "/pr/mcp",
            Some(&cap_a),
            &ping_body,
        )
        .await;
        assert_eq!(st_ok, 200);
        let (st_cross, _) = handle_pr_mcp_jsonrpc(
            &app,
            Some(&proj_b.id),
            "/pr/mcp",
            Some(&cap_a),
            &ping_body,
        )
        .await;
        assert_eq!(st_cross, 401);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn untrusted_mcp_caller_under_approvals_never_cannot_push_merge_or_auto_merge() {
        let dir = std::env::temp_dir().join(format!(
            "superviser-pr-untrusted-mcp-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let proj_dir = dir.join("proj");
        std::fs::create_dir_all(&proj_dir).unwrap();

        let app = Arc::new(
            App::new_with_paths(superviser_core::paths::Paths::at(&dir), false).unwrap(),
        );
        let mut proj = Project::new(proj_dir.clone());
        proj.approvals = Approvals::Never;
        {
            let mut s = app.settings.lock().unwrap();
            s.projects.push(proj.clone());
        }

        // Untrusted MCP capability (OpenCode ACP): trusted_host_client = false.
        let untrusted_cap = app.mcp_caps.issue(
            McpEndpointKind::Pr,
            &proj.id,
            AcpBackend::OpenCode,
            42,
            Some("sess-oc"),
            false,
        );

        // 1. `pr_push_fix` over MCP MUST be refused even with Approvals::Never when untrusted.
        let push_body = serde_json::to_vec(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": TOOL_PR_PUSH_FIX,
                "arguments": { "message": "unapproved push" }
            }
        }))
        .unwrap();
        let (st, payload) = handle_pr_mcp_jsonrpc(
            &app,
            Some(&proj.id),
            "/pr/mcp",
            Some(&untrusted_cap),
            &push_body,
        )
        .await;
        assert_eq!(st, 200);
        let val = payload.unwrap();
        assert_eq!(val["result"]["isError"], true);
        let text = val["result"]["content"][0]["text"].as_str().unwrap_or("");
        assert!(
            text.contains("Refusing `pr_push_fix` over MCP"),
            "expected refusal for untrusted MCP pr_push_fix under Approvals::Never, got: {text}"
        );

        // Non-explicit (auto-allow) grant must NOT authorize untrusted MCP caller.
        app.mcp_caps.record_approval(
            &proj.id,
            "sess-oc",
            TOOL_PR_PUSH_FIX,
            Some(&proj.id),
            false,
        );
        let (_, payload_non_explicit) = handle_pr_mcp_jsonrpc(
            &app,
            Some(&proj.id),
            "/pr/mcp",
            Some(&untrusted_cap),
            &push_body,
        )
        .await;
        assert_eq!(payload_non_explicit.unwrap()["result"]["isError"], true);

        // 2. `pr_merge` authorization MUST refuse untrusted MCP under Approvals::Never without
        //    explicit opt-in or explicit user approval grant.
        let untrusted_ctx = PrToolContext {
            project_id: proj.id.clone(),
            session_id: "sess-oc".into(),
            harness: PrWatchHarness::Acp {
                backend: AcpBackend::OpenCode,
            },
            model_id: None,
            root: proj_dir.clone(),
            worktree_path: None,
            from_mcp: true,
            trusted_host_client: false,
        };
        let snap = sample_snapshot(CiSummary::Passing, "sha-ready");
        assert!(check_pr_merge_authorization(&app, &untrusted_ctx, &proj, &snap, None).is_err());

        // Non-explicit grant still rejected for untrusted MCP pr_merge.
        app.mcp_caps
            .record_approval(&proj.id, "sess-oc", TOOL_PR_MERGE, Some(&proj.id), false);
        assert!(check_pr_merge_authorization(&app, &untrusted_ctx, &proj, &snap, None).is_err());

        // Explicit user approval grant authorizes one pr_merge call and is consumed.
        app.mcp_caps
            .record_approval(&proj.id, "sess-oc", TOOL_PR_MERGE, Some(&proj.id), true);
        assert!(check_pr_merge_authorization(&app, &untrusted_ctx, &proj, &snap, None).is_ok());
        assert!(check_pr_merge_authorization(&app, &untrusted_ctx, &proj, &snap, None).is_err());

        // 3. `watch_pull_request(on_ci_pass = "auto_merge")` MUST NOT allow unattended auto_merge
        //    for untrusted MCP callers even under Approvals::Never.
        assert!(!watch_auto_merge_allowed(&untrusted_ctx, &proj, None));

        // Trusted MCP caller and built-in caller under Approvals::Never ARE allowed.
        let trusted_mcp_ctx = PrToolContext {
            trusted_host_client: true,
            ..untrusted_ctx.clone()
        };
        assert!(watch_auto_merge_allowed(&trusted_mcp_ctx, &proj, None));
        assert!(check_pr_merge_authorization(&app, &trusted_mcp_ctx, &proj, &snap, None).is_ok());

        let builtin_ctx = PrToolContext {
            from_mcp: false,
            trusted_host_client: true,
            ..untrusted_ctx
        };
        assert!(watch_auto_merge_allowed(&builtin_ctx, &proj, None));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
