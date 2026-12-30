//! First-class app-managed sub-agent tracking.
//!
//! Tracks sub-agents triggered during a chat — both OpenCode ACP `task`/`subagent` tool calls
//! and the built-in agent's isolated `subagent` runs — so the UI can show a live T3 Code-style
//! sub-agent strip, elapsed timers, step timelines, model badges, cancellation, and an
//! inspector drawer without cluttering the main conversation.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use superviser_core::paths::write_private;
use tokio::sync::watch;

use crate::events::{AppEvent, EventBus};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubagentState {
    Running,
    Completed,
    Failed,
    Cancelled,
}

impl SubagentState {
    pub fn is_active(self) -> bool {
        matches!(self, Self::Running)
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "stopped",
        }
    }
}

/// One tool call or notable action taken inside a sub-agent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubagentStep {
    pub id: String,
    pub verb: String,
    pub subject: String,
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
}

/// One follow-up question asked directly to a completed sub-agent in its own preserved context.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubagentFollowUp {
    pub question: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub asked_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answered_ms: Option<u64>,
}

fn is_zero_usize(v: &usize) -> bool {
    *v == 0
}

/// Live snapshot of one sub-agent run tied to a parent chat session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubagentRecord {
    pub id: String,
    pub project: String,
    pub parent_session: String,
    /// OpenCode child session id or built-in sub-agent transcript id (`subagent:<id>`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub child_session: Option<String>,
    pub role: String,
    pub title: String,
    pub prompt: String,
    /// Model name running this sub-agent (helps highlight when a secondary fast model handles it).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    pub state: SubagentState,
    pub started_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub finished_ms: Option<u64>,
    pub steps: Vec<SubagentStep>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub live_text: Option<String>,
    /// Live reasoning/thinking text streamed during the current sub-agent step.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub live_thinking: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Approximate or reported tokens consumed by this sub-agent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens: Option<u64>,
    /// Current context window token occupancy (pre-flight estimate or post-step reported usage).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_tokens: Option<u64>,
    /// Model context window capacity in tokens for this sub-agent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
    /// True when `context_tokens` is a pre-flight estimate rather than exact reported usage.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub context_estimated: bool,
    /// Optional cumulative token budget cap for this sub-agent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u64>,
    /// Maximum LLM turns allocated to this sub-agent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_steps: Option<usize>,
    /// Current 1-based LLM turn number (`0` before the first step starts).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn: Option<usize>,
    /// Number of Stage 1 context pruning epochs triggered inside this sub-agent.
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub pruned_epochs: usize,
    /// Execution mode (`"read_only"`, `"verify"`, or `"worktree"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    /// Saved unified-diff patch path emitted by a completed `worktree` sub-agent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub patch_path: Option<String>,
    /// Resolution state of `patch_path` (`"applied"` or `"discarded"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub patch_status: Option<String>,
    /// Follow-up Q&A turns conducted inside this sub-agent's own context.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub follow_ups: Vec<SubagentFollowUp>,
    /// True when the host app directly owns cancellation for this sub-agent.
    pub cancellable: bool,
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// Composite `(project, session)` key supporting zero-allocation `O(1)` lookups via `(&str, &str)`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SessionKey(String, String);

impl std::hash::Hash for SessionKey {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        (self.0.as_str(), self.1.as_str()).hash(state);
    }
}

trait SessionKeyRef {
    fn as_tuple(&self) -> (&str, &str);
}

impl SessionKeyRef for SessionKey {
    fn as_tuple(&self) -> (&str, &str) {
        (&self.0, &self.1)
    }
}

impl SessionKeyRef for (&str, &str) {
    fn as_tuple(&self) -> (&str, &str) {
        *self
    }
}

impl<'a> std::borrow::Borrow<dyn SessionKeyRef + 'a> for SessionKey {
    fn borrow(&self) -> &(dyn SessionKeyRef + 'a) {
        self
    }
}

impl PartialEq for dyn SessionKeyRef + '_ {
    fn eq(&self, other: &Self) -> bool {
        self.as_tuple() == other.as_tuple()
    }
}

impl Eq for dyn SessionKeyRef + '_ {}

impl std::hash::Hash for dyn SessionKeyRef + '_ {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.as_tuple().hash(state);
    }
}

/// Composite registry key `(project, parent_session, id)` so models that emit sequential
/// deterministic `toolCallId`s (e.g. `"call_0"`) across different chats/projects never collide.
/// Supports zero-allocation `O(1)` lookups via `(&str, &str, &str)`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SubagentKey(String, String, String);

impl std::hash::Hash for SubagentKey {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        (self.0.as_str(), self.1.as_str(), self.2.as_str()).hash(state);
    }
}

trait SubagentKeyRef {
    fn as_tuple(&self) -> (&str, &str, &str);
}

impl SubagentKeyRef for SubagentKey {
    fn as_tuple(&self) -> (&str, &str, &str) {
        (&self.0, &self.1, &self.2)
    }
}

impl SubagentKeyRef for (&str, &str, &str) {
    fn as_tuple(&self) -> (&str, &str, &str) {
        *self
    }
}

impl<'a> std::borrow::Borrow<dyn SubagentKeyRef + 'a> for SubagentKey {
    fn borrow(&self) -> &(dyn SubagentKeyRef + 'a) {
        self
    }
}

impl PartialEq for dyn SubagentKeyRef + '_ {
    fn eq(&self, other: &Self) -> bool {
        self.as_tuple() == other.as_tuple()
    }
}

impl Eq for dyn SubagentKeyRef + '_ {}

impl std::hash::Hash for dyn SubagentKeyRef + '_ {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.as_tuple().hash(state);
    }
}

/// Single-lock state for `SubagentTracker` so `order`, `records`, and `hydrated` can never
/// suffer AB/BA lock-order deadlocks or observe half-hydrated sessions.
#[derive(Default)]
struct TrackerState {
    order: Vec<SubagentKey>,
    records: HashMap<SubagentKey, SubagentRecord>,
    /// Secondary O(1) index mapping `(project, child_session)` -> `SubagentKey`.
    child_sessions: HashMap<SessionKey, SubagentKey>,
    /// Per-subagent last transient `live_text` emit time so streaming deltas coalesce to ~30 Hz.
    last_transient_emit: HashMap<SubagentKey, std::time::Instant>,
    hydrated: HashSet<SessionKey>,
}

impl TrackerState {
    fn index_child_session(&mut self, key: &SubagentKey, child_session: Option<&str>) {
        if let Some(child) = child_session.filter(|s| !s.is_empty()) {
            self.child_sessions
                .insert(SessionKey(key.0.clone(), child.to_string()), key.clone());
        }
    }
}

/// Registry of active and recent sub-agents across all projects and sessions, with optional
/// per-session JSON persistence so sub-agent timelines survive app restarts.
#[derive(Default)]
pub struct SubagentTracker {
    state: Arc<Mutex<TrackerState>>,
    /// Serializes per-session disk writes so concurrent updates cannot clobber newer snapshots.
    persist_lock: Arc<Mutex<()>>,
    /// Coalesces rapid in-flight async persist requests per `(project, parent_session)`.
    pending_persist: Arc<Mutex<HashSet<SessionKey>>>,
    /// Direct cancellation channels for built-in/app-managed sub-agents.
    cancels: Mutex<HashMap<SubagentKey, watch::Sender<bool>>>,
    /// Optional directory for persisting `<project>/<parent_session>.json`.
    persist_dir: Option<PathBuf>,
}

fn sanitize_path_part(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') { c } else { '_' })
        .collect();
    if cleaned.is_empty() || cleaned == "." || cleaned == ".." {
        "_".into()
    } else {
        cleaned
    }
}

impl SubagentTracker {
    pub fn in_dir(dir: PathBuf) -> Self {
        Self {
            persist_dir: Some(dir),
            ..Self::default()
        }
    }

    fn session_file(&self, project: &str, parent_session: &str) -> Option<PathBuf> {
        let dir = self.persist_dir.as_ref()?;
        Some(
            dir.join(sanitize_path_part(project))
                .join(format!("{}.json", sanitize_path_part(parent_session))),
        )
    }

    fn project_dir(&self, project: &str) -> Option<PathBuf> {
        let dir = self.persist_dir.as_ref()?;
        Some(dir.join(sanitize_path_part(project)))
    }

    fn hydrate_session(&self, project: &str, parent_session: &str) {
        let lookup = (project, parent_session);
        if self
            .state
            .lock()
            .unwrap()
            .hydrated
            .contains(&lookup as &dyn SessionKeyRef)
        {
            return;
        }
        // Hold `persist_lock` across disk read + state insertion (matching the `persist_lock -> state`
        // lock order of `delete_session`/`delete_project`) so a concurrent deletion cannot be
        // resurrected by an in-flight read.
        let _io_guard = self.persist_lock.lock().unwrap_or_else(|e| e.into_inner());
        if self
            .state
            .lock()
            .unwrap()
            .hydrated
            .contains(&lookup as &dyn SessionKeyRef)
        {
            return;
        }
        let saved: Vec<SubagentRecord> = self
            .session_file(project, parent_session)
            .and_then(|path| std::fs::read_to_string(&path).ok())
            .and_then(|raw| serde_json::from_str::<Vec<SubagentRecord>>(&raw).ok())
            .unwrap_or_default();
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let key = SessionKey(project.to_string(), parent_session.to_string());
        if !st.hydrated.insert(key) {
            return;
        }
        for mut rec in saved {
            let rec_key = SubagentKey(
                rec.project.clone(),
                rec.parent_session.clone(),
                rec.id.clone(),
            );
            if st.records.contains_key(&rec_key) {
                continue;
            }
            // Any record left `Running` on disk belonged to a previous terminated process.
            if rec.state == SubagentState::Running {
                rec.state = SubagentState::Cancelled;
                rec.cancellable = false;
                rec.live_text = None;
                rec.live_thinking = None;
                rec.finished_ms.get_or_insert(rec.started_ms);
            }
            // Any worktree patch left mid-apply across a crash must not lock out future retries.
            if rec.patch_status.as_deref() == Some("applying") {
                rec.patch_status = None;
            }
            st.order.push(rec_key.clone());
            let child_sid = rec.child_session.clone();
            st.records.insert(rec_key.clone(), rec);
            st.index_child_session(&rec_key, child_sid.as_deref());
        }
    }

    fn persist_session(&self, project: &str, parent_session: &str) {
        let Some(path) = self.session_file(project, parent_session) else {
            return;
        };
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let key = SessionKey(project.to_string(), parent_session.to_string());
            {
                let mut pending = self.pending_persist.lock().unwrap_or_else(|e| e.into_inner());
                if !pending.insert(key.clone()) {
                    return;
                }
            }
            let state = Arc::clone(&self.state);
            let persist_lock = Arc::clone(&self.persist_lock);
            let pending_persist = Arc::clone(&self.pending_persist);
            let project_owned = project.to_string();
            let parent_owned = parent_session.to_string();
            handle.spawn_blocking(move || {
                let _io_guard = persist_lock.lock().unwrap_or_else(|e| e.into_inner());
                pending_persist
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&key);
                let snapshot: Vec<SubagentRecord> = {
                    let st = state.lock().unwrap_or_else(|e| e.into_inner());
                    st.order
                        .iter()
                        .filter_map(|id| st.records.get(id))
                        .filter(|r| r.project == project_owned && r.parent_session == parent_owned)
                        .cloned()
                        .collect()
                };
                if let Ok(json) = serde_json::to_string_pretty(&snapshot) {
                    let _ = write_private(&path, json.as_bytes());
                }
            });
            return;
        }
        let _io_guard = self.persist_lock.lock().unwrap_or_else(|e| e.into_inner());
        let snapshot: Vec<SubagentRecord> = {
            let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.order
                .iter()
                .filter_map(|id| st.records.get(id))
                .filter(|r| r.project == project && r.parent_session == parent_session)
                .cloned()
                .collect()
        };
        if let Ok(json) = serde_json::to_string_pretty(&snapshot) {
            let _ = write_private(&path, json.as_bytes());
        }
    }

    /// Deletes persisted and in-memory sub-agent records for one deleted chat session.
    pub fn delete_session(&self, project: &str, parent_session: &str) {
        let _io_guard = self.persist_lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut removed_keys = Vec::new();
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let session_lookup = (project, parent_session);
            st.hydrated.remove(&session_lookup as &dyn SessionKeyRef);
            st.records.retain(|key, r| {
                let keep = !(r.project == project && r.parent_session == parent_session);
                if !keep {
                    removed_keys.push(key.clone());
                }
                keep
            });
            if !removed_keys.is_empty() {
                let drop_set: HashSet<&SubagentKey> = removed_keys.iter().collect();
                st.order.retain(|key| !drop_set.contains(key));
                st.child_sessions.retain(|_, key| !drop_set.contains(key));
                st.last_transient_emit.retain(|key, _| !drop_set.contains(key));
            }
        }
        if !removed_keys.is_empty() {
            let mut cancels = self.cancels.lock().unwrap_or_else(|e| e.into_inner());
            for key in removed_keys {
                if let Some(tx) = cancels.remove(&key) {
                    let _ = tx.send(true);
                }
            }
        }
        if let Some(path) = self.session_file(project, parent_session) {
            let _ = std::fs::remove_file(path);
        }
    }

    /// Deletes all persisted and in-memory sub-agent records for a deleted project.
    pub fn delete_project(&self, project: &str) {
        let _io_guard = self.persist_lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut removed_keys = Vec::new();
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.hydrated.retain(|k| k.0 != project);
            st.records.retain(|key, r| {
                let keep = r.project != project;
                if !keep {
                    removed_keys.push(key.clone());
                }
                keep
            });
            if !removed_keys.is_empty() {
                let drop_set: HashSet<&SubagentKey> = removed_keys.iter().collect();
                st.order.retain(|key| !drop_set.contains(key));
                st.child_sessions.retain(|_, key| !drop_set.contains(key));
                st.last_transient_emit.retain(|key, _| !drop_set.contains(key));
            }
        }
        if !removed_keys.is_empty() {
            let mut cancels = self.cancels.lock().unwrap_or_else(|e| e.into_inner());
            for key in removed_keys {
                if let Some(tx) = cancels.remove(&key) {
                    let _ = tx.send(true);
                }
            }
        }
        if let Some(dir) = self.project_dir(project) {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    pub fn upsert(&self, record: SubagentRecord, bus: &EventBus) {
        self.hydrate_session(&record.project, &record.parent_session);
        let project = record.project.clone();
        let parent_session = record.parent_session.clone();
        let key = SubagentKey(project.clone(), parent_session.clone(), record.id.clone());
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if !st.records.contains_key(&key) {
                st.order.push(key.clone());
            }
            st.records.insert(key.clone(), record.clone());
            st.index_child_session(&key, record.child_session.as_deref());
        }
        self.persist_session(&project, &parent_session);
        bus.emit(AppEvent::Subagent(Box::new(record)));
    }

    pub fn update_with_scoped(
        &self,
        project: &str,
        parent_session: &str,
        id: &str,
        bus: &EventBus,
        mutate: impl FnOnce(&mut SubagentRecord),
    ) -> Option<SubagentRecord> {
        self.hydrate_session(project, parent_session);
        let key = SubagentKey(project.to_string(), parent_session.to_string(), id.to_string());
        let updated = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let rec = st.records.get_mut(&key)?;
            mutate(rec);
            let out = rec.clone();
            st.index_child_session(&key, out.child_session.as_deref());
            out
        };
        self.persist_session(&updated.project, &updated.parent_session);
        bus.emit(AppEvent::Subagent(Box::new(updated.clone())));
        Some(updated)
    }

    /// Atomically validates a `worktree` sub-agent's patch state and transitions `patch_status`
    /// to `Some("applying")` under a single lock acquisition, preventing TOCTOU double-apply races.
    /// Returns `(updated_record, previous_patch_status)` on success.
    pub fn try_begin_patch_apply(
        &self,
        project_id: &str,
        parent_session: &str,
        id: &str,
        bus: &EventBus,
    ) -> anyhow::Result<(SubagentRecord, Option<String>)> {
        self.hydrate_session(project_id, parent_session);
        let key = (project_id, parent_session, id);
        let (updated, prev_status) = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let rec = st
                .records
                .get_mut(&key as &dyn SubagentKeyRef)
                .ok_or_else(|| anyhow::anyhow!("that sub-agent is no longer available"))?;
            anyhow::ensure!(
                rec.project == project_id,
                "sub-agent does not belong to the selected project"
            );
            anyhow::ensure!(
                rec.mode.as_deref() == Some("worktree"),
                "only worktree sub-agents can apply patches"
            );
            anyhow::ensure!(
                rec.patch_path
                    .as_deref()
                    .is_some_and(|s| !s.trim().is_empty()),
                "this sub-agent has no saved worktree patch"
            );
            match rec.patch_status.as_deref() {
                Some("applied") => anyhow::bail!("This worktree patch was already applied."),
                Some("applying") => anyhow::bail!("This worktree patch is already being applied."),
                Some("discarded") => anyhow::bail!("This worktree patch was already discarded."),
                _ => {}
            }
            let prev = rec.patch_status.clone();
            rec.patch_status = Some("applying".into());
            (rec.clone(), prev)
        };
        self.persist_session(&updated.project, &updated.parent_session);
        bus.emit(AppEvent::Subagent(Box::new(updated.clone())));
        Ok((updated, prev_status))
    }

    /// Atomically validates a `worktree` sub-agent's patch state and transitions `patch_status`
    /// to `Some("discarded")`, preventing races with `try_begin_patch_apply` and avoiding
    /// corrupting already-applied or non-worktree records. Returns the saved `patch_path` (if any).
    pub fn try_discard_patch(
        &self,
        project_id: &str,
        parent_session: &str,
        id: &str,
        bus: &EventBus,
    ) -> anyhow::Result<Option<String>> {
        self.hydrate_session(project_id, parent_session);
        let key = (project_id, parent_session, id);
        let (updated, patch_path) = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let rec = st
                .records
                .get_mut(&key as &dyn SubagentKeyRef)
                .ok_or_else(|| anyhow::anyhow!("that sub-agent is no longer available"))?;
            anyhow::ensure!(
                rec.mode.as_deref() == Some("worktree"),
                "only worktree sub-agents have patches to discard"
            );
            anyhow::ensure!(
                rec.patch_path
                    .as_deref()
                    .is_some_and(|s| !s.trim().is_empty()),
                "this sub-agent has no saved worktree patch"
            );
            match rec.patch_status.as_deref() {
                Some("applying") => {
                    anyhow::bail!("Cannot discard a worktree patch while it is being applied.")
                }
                Some("applied") => anyhow::bail!("This worktree patch was already applied."),
                Some("discarded") => anyhow::bail!("This worktree patch was already discarded."),
                _ => {}
            }
            rec.patch_status = Some("discarded".into());
            (rec.clone(), rec.patch_path.clone())
        };
        self.persist_session(&updated.project, &updated.parent_session);
        bus.emit(AppEvent::Subagent(Box::new(updated)));
        Ok(patch_path)
    }

    /// Updates in memory and emits immediately on the bus without hitting disk (used for
    /// low-frequency live telemetry such as per-step context window updates).
    pub fn update_live_scoped(
        &self,
        project: &str,
        parent_session: &str,
        id: &str,
        bus: &EventBus,
        mutate: impl FnOnce(&mut SubagentRecord),
    ) -> Option<SubagentRecord> {
        let key = SubagentKey(project.to_string(), parent_session.to_string(), id.to_string());
        let updated = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let rec = st.records.get_mut(&key)?;
            mutate(rec);
            let out = rec.clone();
            st.last_transient_emit.insert(key, std::time::Instant::now());
            out
        };
        bus.emit(AppEvent::Subagent(Box::new(updated.clone())));
        Some(updated)
    }

    /// Updates in memory and emits on the bus without hitting disk (used for high-frequency
    /// streaming `live_text` / `live_thinking` deltas).
    pub fn update_transient_scoped(
        &self,
        project: &str,
        parent_session: &str,
        id: &str,
        bus: &EventBus,
        mutate: impl FnOnce(&mut SubagentRecord),
    ) {
        const TRANSIENT_COALESCE: std::time::Duration = std::time::Duration::from_millis(33);
        let lookup = (project, parent_session, id);
        let updated = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            {
                let Some(rec) = st.records.get_mut(&lookup as &dyn SubagentKeyRef) else {
                    return;
                };
                mutate(rec);
            }
            let now = std::time::Instant::now();
            let emit = st
                .last_transient_emit
                .get(&lookup as &dyn SubagentKeyRef)
                .is_none_or(|prev| now.duration_since(*prev) >= TRANSIENT_COALESCE);
            if emit {
                let rec = st.records.get(&lookup as &dyn SubagentKeyRef).cloned();
                if let Some(slot) = st.last_transient_emit.get_mut(&lookup as &dyn SubagentKeyRef) {
                    *slot = now;
                } else {
                    st.last_transient_emit.insert(
                        SubagentKey(project.to_string(), parent_session.to_string(), id.to_string()),
                        now,
                    );
                }
                rec
            } else {
                None
            }
        };
        if let Some(rec) = updated {
            bus.emit(AppEvent::Subagent(Box::new(rec)));
        }
    }

    /// Active (running) sub-agent counts keyed by `(project, parent_session)` for sidebar badges.
    pub fn active_count_by_session(&self) -> HashMap<(String, String), usize> {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let mut counts = HashMap::new();
        for rec in st.records.values() {
            if rec.state.is_active() {
                *counts
                    .entry((rec.project.clone(), rec.parent_session.clone()))
                    .or_insert(0) += 1;
            }
        }
        counts
    }

    pub fn register_cancel(
        &self,
        project: &str,
        parent_session: &str,
        id: &str,
        tx: watch::Sender<bool>,
    ) {
        self.cancels
            .lock()
            .unwrap()
            .insert(SubagentKey(project.to_string(), parent_session.to_string(), id.to_string()), tx);
    }

    pub fn unregister_cancel(&self, project: &str, parent_session: &str, id: &str) {
        let lookup = (project, parent_session, id);
        self.cancels
            .lock()
            .unwrap()
            .remove(&lookup as &dyn SubagentKeyRef);
    }

    /// Cancels an app-managed sub-agent if it has a registered stop channel.
    pub fn cancel_scoped(
        &self,
        project: &str,
        parent_session: &str,
        id: &str,
        bus: &EventBus,
    ) -> bool {
        let lookup = (project, parent_session, id);
        let tx = self
            .cancels
            .lock()
            .unwrap()
            .remove(&lookup as &dyn SubagentKeyRef);
        let Some(tx) = tx else {
            return false;
        };
        let _ = tx.send(true);
        self.update_with_scoped(project, parent_session, id, bus, |rec| {
            if rec.state == SubagentState::Running {
                rec.state = SubagentState::Cancelled;
                rec.finished_ms = Some(now_ms());
                rec.cancellable = false;
            }
        });
        true
    }

    /// Cancels all running app-managed sub-agents belonging to `parent_session`.
    pub fn cancel_for_session(&self, parent_session: &str, bus: &EventBus) {
        let keys: Vec<SubagentKey> = self
            .state
            .lock()
            .unwrap()
            .records
            .iter()
            .filter(|(_, r)| r.parent_session == parent_session && r.state == SubagentState::Running)
            .map(|(k, _)| k.clone())
            .collect();
        for SubagentKey(project, session, id) in keys {
            self.cancel_scoped(&project, &session, &id, bus);
        }
    }

    /// Cancels all running app-managed sub-agents belonging to `(project, parent_session)` and
    /// returns how many were actually cancelled.
    pub fn cancel_all_scoped(
        &self,
        project: &str,
        parent_session: &str,
        bus: &EventBus,
    ) -> usize {
        let keys: Vec<SubagentKey> = self
            .state
            .lock()
            .unwrap()
            .records
            .iter()
            .filter(|(SubagentKey(p, s, _), r)| {
                p == project && s == parent_session && r.state == SubagentState::Running
            })
            .map(|(k, _)| k.clone())
            .collect();
        let mut cancelled = 0usize;
        for SubagentKey(p, s, id) in keys {
            if self.cancel_scoped(&p, &s, &id, bus) {
                cancelled += 1;
            }
        }
        cancelled
    }

    /// Sub-agents triggered in `(project, parent_session)`, in creation order (hydrating from disk on first read).
    /// "Delete old tool-call output": drops the step output and leftover live text of sub-agents
    /// that finished at least `idle_ms` before `now_ms`, on disk and in memory. Prompts, answers,
    /// errors and failed steps stay. Holds `persist_lock`, so it never races a persist.
    pub fn trim_old_step_output(
        &self,
        now_ms: u64,
        idle_ms: u64,
    ) -> crate::tool_output_retention::CleanupReport {
        let mut report = crate::tool_output_retention::CleanupReport::default();
        let Some(root) = self.persist_dir.clone() else {
            return report;
        };
        let trim = |rec: &mut SubagentRecord| -> bool {
            let old_enough = rec.state != SubagentState::Running
                && rec
                    .finished_ms
                    .is_some_and(|f| now_ms.saturating_sub(f) >= idle_ms);
            if !old_enough {
                return false;
            }
            let mut changed = rec.live_text.take().is_some() | rec.live_thinking.take().is_some();
            for step in &mut rec.steps {
                if step.status != "failed" && step.output.take().is_some() {
                    changed = true;
                }
            }
            changed
        };
        let _io_guard = self.persist_lock.lock().unwrap_or_else(|e| e.into_inner());
        for project_dir in std::fs::read_dir(&root).into_iter().flatten().flatten() {
            let Some(project) = project_dir.file_name().to_str().map(str::to_string) else {
                continue;
            };
            for file in std::fs::read_dir(project_dir.path()).into_iter().flatten().flatten() {
                let path = file.path();
                let Some(session) = path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .and_then(|n| n.strip_suffix(".json"))
                    .filter(|n| !n.starts_with('.'))
                    .map(str::to_string)
                else {
                    continue;
                };
                report.chats_scanned += 1;
                let Ok(raw) = std::fs::read(&path) else {
                    continue;
                };
                let snapshot: Vec<SubagentRecord> = {
                    let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                    // Directory names are sanitized; match the in-memory session by its file key.
                    let same_file = |p: &str, s: &str| {
                        sanitize_path_part(p) == project && sanitize_path_part(s) == session
                    };
                    let hydrated = st.hydrated.iter().any(|k| same_file(&k.0, &k.1));
                    if !hydrated {
                        let Ok(mut saved) = serde_json::from_slice::<Vec<SubagentRecord>>(&raw)
                        else {
                            continue;
                        };
                        let mut changed = false;
                        for rec in &mut saved {
                            changed |= trim(rec);
                        }
                        if !changed {
                            continue;
                        }
                        saved
                    } else {
                        // Loaded sessions hold every record of the file; trim and save those.
                        let in_memory: Vec<SubagentKey> = st
                            .records
                            .iter()
                            .filter(|(_, r)| same_file(&r.project, &r.parent_session))
                            .map(|(k, _)| k.clone())
                            .collect();
                        let mut changed = false;
                        for key in &in_memory {
                            if let Some(rec) = st.records.get_mut(key) {
                                changed |= trim(rec);
                            }
                        }
                        if !changed {
                            continue;
                        }
                        st.order
                            .iter()
                            .filter(|k| in_memory.contains(k))
                            .filter_map(|k| st.records.get(k))
                            .cloned()
                            .collect()
                    }
                };
                let Ok(json) = serde_json::to_string_pretty(&snapshot) else {
                    continue;
                };
                match write_private(&path, json.as_bytes()) {
                    Ok(()) => {
                        report.chats_trimmed += 1;
                        report.bytes_freed = report
                            .bytes_freed
                            .saturating_add(raw.len().saturating_sub(json.len()) as u64);
                    }
                    Err(e) => report.errors.push(format!("{}: {e}", path.display())),
                }
            }
        }
        report
    }

    pub fn for_session(&self, project: &str, parent_session: &str) -> Vec<SubagentRecord> {
        self.hydrate_session(project, parent_session);
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.order
            .iter()
            .filter_map(|key| st.records.get(key))
            .filter(|r| r.project == project && r.parent_session == parent_session)
            .cloned()
            .collect()
    }

    pub fn get_scoped(&self, project: &str, parent_session: &str, id: &str) -> Option<SubagentRecord> {
        self.hydrate_session(project, parent_session);
        let lookup = (project, parent_session, id);
        self.state
            .lock()
            .unwrap()
            .records
            .get(&lookup as &dyn SubagentKeyRef)
            .cloned()
    }

    /// Finds a tracked sub-agent whose `child_session` matches `session` in O(1).
    fn find_key_by_child_session(&self, project: &str, child_session: &str) -> Option<SubagentKey> {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.child_sessions.is_empty() {
            return None;
        }
        let lookup = (project, child_session);
        st.child_sessions
            .get(&lookup as &dyn SessionKeyRef)
            .cloned()
    }

    /// Returns the parent session id that spawned `child_session`, if tracked.
    pub fn parent_session_for_child(&self, project: &str, child_session: &str) -> Option<String> {
        self.find_key_by_child_session(project, child_session)
            .map(|SubagentKey(_, parent_session, _)| parent_session)
    }

    /// Inspects an OpenCode ACP `session/update` payload and updates tracked sub-agents when:
    /// 1. The update is a `tool_call` / `tool_call_update` invoking `task` or `subagent`, or
    /// 2. The update belongs to a known `child_session` of a tracked sub-agent.
    pub fn ingest_acp_update(
        &self,
        project: &str,
        session: &str,
        update: &Value,
        default_model: Option<String>,
        bus: &EventBus,
    ) {
        // Case 1: update arriving directly for a known child session.
        if let Some(parent_key) = self.find_key_by_child_session(project, session) {
            self.ingest_child_session_update(&parent_key, update, bus);
            return;
        }

        // Case 2: `task` / `subagent` tool call inside a parent session.
        let kind = update["sessionUpdate"].as_str().unwrap_or("");
        if !matches!(kind, "tool_call" | "tool_call_update") {
            return;
        }
        let Some(call_id) = update["toolCallId"].as_str().filter(|s| !s.is_empty()) else {
            return;
        };

        let maybe_subagent = looks_like_subagent_call(update);
        if !maybe_subagent {
            // Fast path for normal tool calls (Read/Edit/Bash): O(1) borrowed lookups under a
            // single state lock without taking `persist_lock` or allocating owned key strings.
            let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let session_lookup = (project, session);
            if st.hydrated.contains(&session_lookup as &dyn SessionKeyRef) {
                let record_lookup = (project, session, call_id);
                if !st.records.contains_key(&record_lookup as &dyn SubagentKeyRef) {
                    return;
                }
            }
        }

        self.hydrate_session(project, session);
        let key = SubagentKey(project.to_string(), session.to_string(), call_id.to_string());
        let updated = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let already_tracked = st.records.contains_key(&key);
            if !already_tracked && !maybe_subagent {
                return;
            }
            if !already_tracked {
                st.order.push(key.clone());
            }
            let rec = st.records.entry(key.clone()).or_insert_with(|| SubagentRecord {
                id: call_id.to_string(),
                project: project.to_string(),
                parent_session: session.to_string(),
                child_session: None,
                role: "Sub-agent".into(),
                title: "Delegated task".into(),
                prompt: String::new(),
                model: default_model.clone(),
                state: SubagentState::Running,
                started_ms: now_ms(),
                finished_ms: None,
                steps: Vec::new(),
                live_text: None,
                live_thinking: None,
                result: None,
                error: None,
                tokens: None,
                context_tokens: None,
                context_window: None,
                context_estimated: false,
                max_tokens: None,
                max_steps: None,
                turn: None,
                pruned_epochs: 0,
                mode: None,
                patch_path: None,
                patch_status: None,
                follow_ups: Vec::new(),
                cancellable: false,
            });

            let raw_in = &update["rawInput"];
            if let Some(role) = raw_in["subagent_type"]
                .as_str()
                .or_else(|| raw_in["subagentType"].as_str())
                .or_else(|| raw_in["role"].as_str())
                .filter(|s| !s.trim().is_empty())
            {
                rec.role = title_case_role(role);
            }
            if let Some(desc) = raw_in["description"]
                .as_str()
                .or_else(|| raw_in["title"].as_str())
                .filter(|s| !s.trim().is_empty())
            {
                rec.title = desc.trim().to_string();
            } else if rec.title == "Delegated task"
                && let Some(t) = update["title"].as_str()
                && !t.trim().is_empty()
                && !t.eq_ignore_ascii_case("task")
                && !t.eq_ignore_ascii_case("subagent")
            {
                rec.title = t.trim().to_string();
            }
            if let Some(prompt) = raw_in["prompt"]
                .as_str()
                .or_else(|| raw_in["task"].as_str())
                .filter(|s| !s.trim().is_empty())
            {
                rec.prompt = prompt.trim().to_string();
            }
            if rec.model.is_none() {
                rec.model = default_model;
            }

            // Extract child session id and nested step summaries when OpenCode includes them.
            if let Some(child_sid) = extract_child_session_id(update) {
                rec.child_session = Some(child_sid);
            }
            let extracted_steps = extract_summary_steps(update);
            if !extracted_steps.is_empty() {
                rec.steps = extracted_steps;
            }

            // Extract textual content / output.
            let text = extract_tool_content_text(update);
            if !text.is_empty() {
                if rec.child_session.is_none()
                    && let Some(sid) = parse_task_id_from_text(&text)
                {
                    rec.child_session = Some(sid);
                }
                if matches!(update["status"].as_str(), Some("failed")) {
                    rec.error = Some(text);
                } else if matches!(update["status"].as_str(), Some("completed")) {
                    rec.result = Some(text);
                    rec.live_text = None;
                } else {
                    rec.live_text = Some(text);
                }
            }

            match update["status"].as_str() {
                Some("completed") => {
                    rec.state = SubagentState::Completed;
                    rec.finished_ms.get_or_insert_with(now_ms);
                }
                Some("failed") => {
                    rec.state = SubagentState::Failed;
                    rec.finished_ms.get_or_insert_with(now_ms);
                }
                Some("cancelled") => {
                    rec.state = SubagentState::Cancelled;
                    rec.finished_ms.get_or_insert_with(now_ms);
                }
                Some("in_progress") | Some("pending") => {
                    rec.state = SubagentState::Running;
                }
                _ => {}
            }

            let out = rec.clone();
            st.index_child_session(&key, out.child_session.as_deref());
            out
        };

        self.persist_session(&updated.project, &updated.parent_session);
        bus.emit(AppEvent::Subagent(Box::new(updated)));
    }

    fn ingest_child_session_update(&self, key: &SubagentKey, update: &Value, bus: &EventBus) {
        let (project, parent_session, id) = (&key.0, &key.1, &key.2);
        let kind = update["sessionUpdate"].as_str().unwrap_or("");
        match kind {
            "agent_message_chunk" => {
                const MAX_LIVE_TEXT_BYTES: usize = 128 * 1024;
                let chunk = update["content"]["text"].as_str().unwrap_or("");
                if chunk.is_empty() {
                    return;
                }
                self.update_transient_scoped(project, parent_session, id, bus, |rec| {
                    let buf = rec.live_text.get_or_insert_with(String::new);
                    buf.push_str(chunk);
                    if buf.len() > MAX_LIVE_TEXT_BYTES {
                        let cut = buf.ceil_char_boundary(buf.len() - MAX_LIVE_TEXT_BYTES);
                        buf.drain(..cut);
                    }
                });
            }
            "tool_call" | "tool_call_update" => {
                let Some(step_id) = update["toolCallId"].as_str().filter(|s| !s.is_empty()) else {
                    return;
                };
                let verb = step_verb(update);
                let subject = step_subject(update);
                let status = update["status"].as_str().unwrap_or("in_progress").to_string();
                let output = {
                    let t = extract_tool_content_text(update);
                    (!t.is_empty()).then_some(t)
                };
                self.update_with_scoped(project, parent_session, id, bus, |rec| {
                    if let Some(existing) = rec.steps.iter_mut().find(|s| s.id == step_id) {
                        if !verb.is_empty() {
                            existing.verb = verb;
                        }
                        if !subject.is_empty() {
                            existing.subject = subject;
                        }
                        existing.status = status;
                        if output.is_some() {
                            existing.output = output;
                        }
                    } else {
                        rec.steps.push(SubagentStep {
                            id: step_id.to_string(),
                            verb,
                            subject,
                            status,
                            output,
                        });
                    }
                });
            }
            _ => {}
        }
    }
}

/// Returns true if an ACP `tool_call` / `tool_call_update` payload represents a sub-agent invocation.
pub fn looks_like_subagent_call(update: &Value) -> bool {
    let name = update["name"].as_str().unwrap_or("");
    let title = update["title"].as_str().unwrap_or("");
    if name.eq_ignore_ascii_case("task")
        || name.eq_ignore_ascii_case("subagent")
        || title.eq_ignore_ascii_case("task")
        || title.eq_ignore_ascii_case("subagent")
    {
        return true;
    }
    let raw_in = &update["rawInput"];
    raw_in.get("subagent_type").and_then(Value::as_str).is_some()
        || raw_in.get("subagentType").and_then(Value::as_str).is_some()
        || (raw_in.get("prompt").and_then(Value::as_str).is_some()
            && raw_in.get("description").and_then(Value::as_str).is_some()
            && update["kind"].as_str().unwrap_or("") != "execute")
}

pub fn title_case_role(raw: &str) -> String {
    let trimmed = raw.trim().replace(['_', '-'], " ");
    let mut out = String::new();
    for (i, word) in trimmed.split_whitespace().enumerate() {
        if i > 0 {
            out.push(' ');
        }
        let mut chars = word.chars();
        if let Some(first) = chars.next() {
            out.extend(first.to_uppercase());
            out.push_str(chars.as_str());
        }
    }
    if out.is_empty() {
        "Sub-agent".into()
    } else {
        out
    }
}

fn extract_child_session_id(update: &Value) -> Option<String> {
    let candidates = [
        update.pointer("/rawOutput/sessionId"),
        update.pointer("/rawOutput/session_id"),
        update.pointer("/rawOutput/metadata/sessionId"),
        update.pointer("/rawOutput/metadata/session_id"),
        update.pointer("/meta/sessionId"),
        update.pointer("/_meta/sessionId"),
        update.pointer("/rawInput/task_id"),
        update.pointer("/rawInput/sessionId"),
    ];
    candidates
        .into_iter()
        .flatten()
        .find_map(|v| v.as_str().filter(|s| !s.trim().is_empty()).map(str::to_string))
}

fn parse_task_id_from_text(text: &str) -> Option<String> {
    for line in text.lines().take(6) {
        let trimmed = line.trim();
        for prefix in ["task_id:", "session_id:", "sessionId:"] {
            if let Some(rest) = trimmed.strip_prefix(prefix) {
                let id = rest.split_whitespace().next().unwrap_or("").trim();
                if !id.is_empty() {
                    return Some(id.to_string());
                }
            }
        }
    }
    None
}

fn extract_summary_steps(update: &Value) -> Vec<SubagentStep> {
    let arr = update
        .pointer("/rawOutput/metadata/summary")
        .or_else(|| update.pointer("/rawOutput/summary"))
        .and_then(Value::as_array);
    let Some(items) = arr else {
        return Vec::new();
    };
    items
        .iter()
        .enumerate()
        .filter_map(|(i, item)| {
            let tool = item["tool"].as_str().or_else(|| item["name"].as_str())?;
            let id = item["id"]
                .as_str()
                .map(str::to_string)
                .unwrap_or_else(|| format!("step-{i}"));
            let status = item
                .pointer("/state/status")
                .or_else(|| item.get("status"))
                .and_then(Value::as_str)
                .unwrap_or("completed")
                .to_string();
            let subject = item
                .pointer("/state/title")
                .or_else(|| item.get("title"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            Some(SubagentStep {
                id,
                verb: title_case_role(tool),
                subject,
                status,
                output: None,
            })
        })
        .collect()
}

fn extract_tool_content_text(update: &Value) -> String {
    let mut parts = Vec::new();
    for item in update["content"].as_array().into_iter().flatten() {
        if item["type"].as_str() == Some("content")
            && item["content"]["type"].as_str() == Some("text")
            && let Some(t) = item["content"]["text"].as_str()
            && !t.trim().is_empty()
        {
            parts.push(t.trim().to_string());
        }
    }
    if parts.is_empty()
        && let Some(s) = update["rawOutput"].as_str()
        && !s.trim().is_empty()
    {
        parts.push(s.trim().to_string());
    }
    parts.join("\n\n")
}

fn step_verb(update: &Value) -> String {
    match update["kind"].as_str().unwrap_or("") {
        "read" => "Read".into(),
        "edit" => "Edit".into(),
        "delete" => "Delete".into(),
        "move" => "Move".into(),
        "search" => "Search".into(),
        "execute" => "Run".into(),
        "fetch" => "Fetch".into(),
        _ => update["name"]
            .as_str()
            .or_else(|| update["title"].as_str())
            .map(title_case_role)
            .unwrap_or_else(|| "Tool".into()),
    }
}

fn step_subject(update: &Value) -> String {
    let input = &update["rawInput"];
    input["path"]
        .as_str()
        .or_else(|| input["filePath"].as_str())
        .or_else(|| input["pattern"].as_str())
        .or_else(|| input["query"].as_str())
        .or_else(|| input["command"].as_str())
        .or_else(|| update["title"].as_str())
        .unwrap_or("")
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn ingests_acp_task_lifecycle_and_child_session_updates() {
        let tracker = SubagentTracker::default();
        let bus = EventBus::new();
        let mut rx = bus.subscribe();

        let start = json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "call_task_1",
            "name": "task",
            "title": "task",
            "status": "in_progress",
            "rawInput": {
                "subagent_type": "explore",
                "description": "Find auth middleware",
                "prompt": "Search the repo for JWT verification."
            }
        });
        tracker.ingest_acp_update("proj1", "sess_parent", &start, Some("Qwen3.8 27B".into()), &bus);

        let list = tracker.for_session("proj1", "sess_parent");
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].role, "Explore");
        assert_eq!(list[0].title, "Find auth middleware");
        assert_eq!(list[0].state, SubagentState::Running);
        assert_eq!(list[0].model.as_deref(), Some("Qwen3.8 27B"));

        let complete = json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "call_task_1",
            "status": "completed",
            "rawOutput": {
                "metadata": {
                    "sessionId": "sess_child_1",
                    "summary": [
                        { "id": "s1", "tool": "grep", "state": { "status": "completed", "title": "verify_jwt" } },
                        { "id": "s2", "tool": "read", "state": { "status": "completed", "title": "src/auth.rs" } }
                    ]
                }
            },
            "content": [
                { "type": "content", "content": { "type": "text", "text": "JWT checks live in src/auth.rs." } }
            ]
        });
        tracker.ingest_acp_update("proj1", "sess_parent", &complete, None, &bus);

        let updated = tracker.get_scoped("proj1", "sess_parent", "call_task_1").unwrap();
        assert_eq!(updated.state, SubagentState::Completed);
        assert_eq!(updated.child_session.as_deref(), Some("sess_child_1"));
        assert_eq!(updated.steps.len(), 2);
        assert_eq!(updated.steps[0].verb, "Grep");
        assert_eq!(updated.result.as_deref(), Some("JWT checks live in src/auth.rs."));
        assert!(matches!(rx.try_recv().as_deref(), Ok(AppEvent::Subagent(_))));
    }

    #[test]
    fn ignores_non_subagent_tool_calls() {
        let tracker = SubagentTracker::default();
        let bus = EventBus::new();
        let read = json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "call_read_1",
            "kind": "read",
            "name": "read",
            "rawInput": { "path": "Cargo.toml" }
        });
        tracker.ingest_acp_update("proj1", "sess_parent", &read, None, &bus);
        assert!(tracker.for_session("proj1", "sess_parent").is_empty());
    }

    #[test]
    fn persists_subagents_across_restarts_and_recovers_stale_running() {
        let dir = std::env::temp_dir().join(format!("superviser-sub-persist-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let bus = EventBus::new();

        {
            let tracker = SubagentTracker::in_dir(dir.clone());
            tracker.upsert(
                SubagentRecord {
                    id: "sub_done".into(),
                    project: "p1".into(),
                    parent_session: "chat1".into(),
                    child_session: Some("subagent:sub_done".into()),
                    role: "Explore".into(),
                    title: "Find auth".into(),
                    prompt: "Locate auth".into(),
                    model: Some("Qwen3.5 4B".into()),
                    state: SubagentState::Completed,
                    started_ms: 1000,
                    finished_ms: Some(2500),
                    steps: vec![SubagentStep {
                        id: "s1".into(),
                        verb: "Read".into(),
                        subject: "src/auth.rs".into(),
                        status: "completed".into(),
                        output: Some("fn verify() {}".into()),
                    }],
                    live_text: None,
                    live_thinking: None,
                    result: Some("Auth lives in src/auth.rs".into()),
                    error: None,
                    tokens: Some(420),
                    context_tokens: None,
                    context_window: None,
                    context_estimated: false,
                    max_tokens: None,
                    max_steps: None,
                    turn: None,
                    pruned_epochs: 0,
                    mode: Some("read_only".into()),
                    patch_path: None,
                    patch_status: None,
                    follow_ups: Vec::new(),
                    cancellable: false,
                },
                &bus,
            );
            tracker.upsert(
                SubagentRecord {
                    id: "sub_stale".into(),
                    project: "p1".into(),
                    parent_session: "chat1".into(),
                    child_session: Some("subagent:sub_stale".into()),
                    role: "Search".into(),
                    title: "In flight".into(),
                    prompt: "Scan".into(),
                    model: None,
                    state: SubagentState::Running,
                    started_ms: 3000,
                    finished_ms: None,
                    steps: Vec::new(),
                    live_text: None,
                    live_thinking: None,
                    result: None,
                    error: None,
                    tokens: None,
                    context_tokens: None,
                    context_window: None,
                    context_estimated: false,
                    max_tokens: None,
                    max_steps: None,
                    turn: None,
                    pruned_epochs: 0,
                    mode: None,
                    patch_path: None,
                    patch_status: None,
                    follow_ups: Vec::new(),
                    cancellable: true,
                },
                &bus,
            );
            assert_eq!(
                tracker.active_count_by_session().get(&("p1".into(), "chat1".into())),
                Some(&1)
            );
        }

        // Fresh tracker simulates an app restart.
        let reloaded = SubagentTracker::in_dir(dir.clone());
        let list = reloaded.for_session("p1", "chat1");
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].id, "sub_done");
        assert_eq!(list[0].state, SubagentState::Completed);
        assert_eq!(list[0].steps[0].output.as_deref(), Some("fn verify() {}"));
        assert_eq!(list[0].tokens, Some(420));
        assert_eq!(list[1].id, "sub_stale");
        assert_eq!(list[1].state, SubagentState::Cancelled);
        assert!(!list[1].cancellable);

        reloaded.delete_session("p1", "chat1");
        assert!(reloaded.for_session("p1", "chat1").is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn concurrent_upsert_and_for_session_never_deadlocks() {
        use std::sync::Arc;
        let dir = std::env::temp_dir().join(format!("superviser-sub-conc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let tracker = Arc::new(SubagentTracker::in_dir(dir.clone()));
        let bus = Arc::new(EventBus::new());

        let mut handles = Vec::new();
        for t in 0..4 {
            let tracker = tracker.clone();
            let bus = bus.clone();
            handles.push(std::thread::spawn(move || {
                for i in 0..50 {
                    tracker.upsert(
                        SubagentRecord {
                            id: format!("sub_{t}_{i}"),
                            project: "p1".into(),
                            parent_session: "chat1".into(),
                            child_session: None,
                            role: "Explore".into(),
                            title: format!("Task {i}"),
                            prompt: "scan".into(),
                            model: None,
                            state: SubagentState::Running,
                            started_ms: i as u64,
                            finished_ms: None,
                            steps: Vec::new(),
                            live_text: None,
                            live_thinking: None,
                            result: None,
                            error: None,
                            tokens: None,
                            context_tokens: None,
                            context_window: None,
                            context_estimated: false,
                            max_tokens: None,
                            max_steps: None,
                            turn: None,
                            pruned_epochs: 0,
                            mode: None,
                            patch_path: None,
                            patch_status: None,
                            follow_ups: Vec::new(),
                            cancellable: false,
                        },
                        &bus,
                    );
                    let _ = tracker.for_session("p1", "chat1");
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        assert_eq!(tracker.for_session("p1", "chat1").len(), 200);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn try_begin_patch_apply_is_atomic_under_concurrent_callers() {
        use std::sync::{Arc, Barrier};
        let tracker = Arc::new(SubagentTracker::default());
        let bus = Arc::new(EventBus::new());
        tracker.upsert(
            SubagentRecord {
                id: "wt_1".into(),
                project: "p1".into(),
                parent_session: "chat1".into(),
                child_session: None,
                role: "Implementer".into(),
                title: "Fix bug".into(),
                prompt: "fix".into(),
                model: None,
                state: SubagentState::Completed,
                started_ms: 1,
                finished_ms: Some(2),
                steps: Vec::new(),
                live_text: None,
                live_thinking: None,
                result: None,
                error: None,
                tokens: None,
                context_tokens: None,
                context_window: None,
                context_estimated: false,
                max_tokens: None,
                max_steps: None,
                turn: None,
                pruned_epochs: 0,
                mode: Some("worktree".into()),
                patch_path: Some("/tmp/entropy-out-test.txt".into()),
                patch_status: None,
                follow_ups: Vec::new(),
                cancellable: false,
            },
            &bus,
        );

        let barrier = Arc::new(Barrier::new(8));
        let mut handles = Vec::new();
        for _ in 0..8 {
            let t = Arc::clone(&tracker);
            let b = Arc::clone(&bus);
            let bar = Arc::clone(&barrier);
            handles.push(std::thread::spawn(move || {
                bar.wait();
                t.try_begin_patch_apply("p1", "chat1", "wt_1", &b).is_ok()
            }));
        }
        let winners: usize = handles
            .into_iter()
            .map(|h| h.join().unwrap())
            .filter(|&won| won)
            .count();
        assert_eq!(winners, 1, "exactly one concurrent caller may enter applying state");
        assert_eq!(
            tracker.get_scoped("p1", "chat1", "wt_1").unwrap().patch_status.as_deref(),
            Some("applying")
        );
        // Discarding while `applying` must fail rather than corrupting state.
        assert!(tracker.try_discard_patch("p1", "chat1", "wt_1", &bus).is_err());
    }

    #[test]
    fn duplicate_tool_call_ids_across_sessions_are_isolated() {
        let dir = std::env::temp_dir().join(format!("superviser-sub-iso-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let tracker = SubagentTracker::in_dir(dir.clone());
        let bus = EventBus::new();

        for (session, title) in [("chatA", "Task A"), ("chatB", "Task B")] {
            tracker.upsert(
                SubagentRecord {
                    id: "call_0".into(),
                    project: "p1".into(),
                    parent_session: session.into(),
                    child_session: None,
                    role: "Explore".into(),
                    title: title.into(),
                    prompt: title.into(),
                    model: None,
                    state: SubagentState::Running,
                    started_ms: 1,
                    finished_ms: None,
                    steps: Vec::new(),
                    live_text: None,
                    live_thinking: None,
                    result: None,
                    error: None,
                    tokens: None,
                    context_tokens: None,
                    context_window: None,
                    context_estimated: false,
                    max_tokens: None,
                    max_steps: None,
                    turn: None,
                    pruned_epochs: 0,
                    mode: None,
                    patch_path: None,
                    patch_status: None,
                    follow_ups: Vec::new(),
                    cancellable: true,
                },
                &bus,
            );
        }

        let (tx_a, rx_a) = watch::channel(false);
        let (tx_b, rx_b) = watch::channel(false);
        tracker.register_cancel("p1", "chatA", "call_0", tx_a);
        tracker.register_cancel("p1", "chatB", "call_0", tx_b);

        // Cancelling chatA's `call_0` leaves chatB's `call_0` untouched.
        assert!(tracker.cancel_scoped("p1", "chatA", "call_0", &bus));
        assert!(*rx_a.borrow());
        assert!(!*rx_b.borrow());
        assert_eq!(tracker.get_scoped("p1", "chatA", "call_0").unwrap().state, SubagentState::Cancelled);
        assert_eq!(tracker.get_scoped("p1", "chatB", "call_0").unwrap().state, SubagentState::Running);

        // Fresh tracker hydrates both sessions cleanly even with identical `call_0`.
        let reloaded = SubagentTracker::in_dir(dir.clone());
        let a = reloaded.for_session("p1", "chatA");
        let b = reloaded.for_session("p1", "chatB");
        assert_eq!(a.len(), 1);
        assert_eq!(b.len(), 1);
        assert_eq!(a[0].title, "Task A");
        assert_eq!(b[0].title, "Task B");

        let _ = std::fs::remove_dir_all(&dir);
    }

    fn retention_record(id: &str, state: SubagentState, finished_ms: Option<u64>) -> SubagentRecord {
        serde_json::from_value(json!({
            "id": id,
            "project": "p1",
            "parent_session": "chat1",
            "role": "Explore",
            "title": "t",
            "prompt": "the prompt",
            "state": state,
            "started_ms": 1,
            "finished_ms": finished_ms,
            "result": "the answer",
            "live_thinking": "hmm",
            "cancellable": false,
            "steps": [
                { "id": "s1", "verb": "Read", "subject": "a.rs", "status": "completed", "output": "x".repeat(4000) },
                { "id": "s2", "verb": "Run", "subject": "cargo", "status": "failed", "output": "boom" }
            ]
        }))
        .unwrap()
    }

    #[test]
    fn trim_old_step_output_keeps_prompts_answers_and_failures() {
        let dir = std::env::temp_dir().join(format!("superviser-sub-trim-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("p1")).unwrap();
        let day = 86_400_000u64;
        let now = 100 * day;
        let records = vec![
            retention_record("old", SubagentState::Completed, Some(now - 3 * day)),
            retention_record("recent", SubagentState::Completed, Some(now - day)),
            retention_record("running", SubagentState::Running, None),
        ];
        let file = dir.join("p1").join("chat1.json");
        std::fs::write(&file, serde_json::to_string_pretty(&records).unwrap()).unwrap();

        // Not loaded in memory: trims the file.
        let tracker = SubagentTracker::in_dir(dir.clone());
        let report = tracker.trim_old_step_output(now, 2 * day);
        assert_eq!(report.chats_trimmed, 1);
        assert!(report.bytes_freed > 3000);
        let saved: Vec<SubagentRecord> =
            serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(saved[0].steps[0].output, None);
        assert_eq!(saved[0].steps[1].output.as_deref(), Some("boom"));
        assert_eq!(saved[0].prompt, "the prompt");
        assert_eq!(saved[0].result.as_deref(), Some("the answer"));
        assert_eq!(saved[0].live_thinking, None);
        assert!(saved[1].steps[0].output.is_some(), "finished a day ago: kept");
        assert!(saved[2].steps[0].output.is_some(), "running: kept");

        // Loaded in memory: trims memory too, so a later save cannot bring it back.
        std::fs::write(&file, serde_json::to_string_pretty(&records).unwrap()).unwrap();
        let loaded = SubagentTracker::in_dir(dir.clone());
        assert_eq!(loaded.for_session("p1", "chat1").len(), 3);
        let report = loaded.trim_old_step_output(now, 2 * day);
        assert_eq!(report.chats_trimmed, 1);
        assert_eq!(loaded.for_session("p1", "chat1")[0].steps[0].output, None);
        let saved: Vec<SubagentRecord> =
            serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(saved.len(), 3);
        assert_eq!(saved[0].steps[0].output, None);
        // Nothing left to do on a second pass.
        assert_eq!(loaded.trim_old_step_output(now, 2 * day).chats_trimmed, 0);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
