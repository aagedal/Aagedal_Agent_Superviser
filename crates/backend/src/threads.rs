//! Inter-thread coordination: drag-to-reference thread grants, cross-harness thread reading,
//! inter-thread messaging, agent-initiated thread creation, and configurable agent role defaults
//! (`Code`, `Review`, `Plan`).
//!
//! Exposed uniformly to both the built-in Entropy harness ([`ThreadToolProvider`]) and external
//! ACP harnesses (via the authenticated localhost Streamable HTTP MCP endpoint at
//! `/projects/<id>/threads/mcp`), enforcing strict sandbox & approval boundaries:
//! - Reading a thread explicitly dragged/referenced by the user is auto-allowed.
//! - Reading a thread in the same project is auto-allowed (read-only).
//! - Reading an unreferenced thread in another project requires explicit user approval.
//! - Messaging another thread requires approval (and cross-project messaging ALWAYS requires explicit approval).
//! - Creating a new thread in the same project follows the project's approval policy & safety judge;
//!   creating a new thread in a DIFFERENT project ALWAYS requires explicit user approval.

use std::collections::{HashMap, HashSet, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, bail};
use entropy::{ApprovalPolicy, Chat, ChatStore, OutputCallback, ToolProvider};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use superviser_core::model_families::{
    RawCloudModel, ReasoningLevel, group_cloud_models, resolve_cloud_model,
};
use superviser_core::providers::{self, SubscriptionProvider};
use superviser_core::sandbox::Isolation;

use crate::acp::AcpBackend;
use crate::agent::{self, TurnOptions};
use crate::events::AppEvent;
use crate::git;
use crate::state::{App, ChatWorktree, McpEndpointKind};
use tokio::sync::watch;

pub const TOOL_THREAD_LIST: &str = "thread_list";
pub const TOOL_THREAD_READ: &str = "thread_read";
pub const TOOL_THREAD_MESSAGE: &str = "thread_message";
pub const TOOL_THREAD_CREATE: &str = "thread_create";

pub const ALL_THREAD_TOOL_NAMES: &[&str] = &[
    TOOL_THREAD_LIST,
    TOOL_THREAD_READ,
    TOOL_THREAD_MESSAGE,
    TOOL_THREAD_CREATE,
];

const MAX_MIRRORED_TURNS_PER_THREAD: usize = 20;
const MAX_MIRRORED_TURN_CHARS: usize = 4_000;
const MAX_READ_OUTPUT_CHARS: usize = 14_000;
const MAX_INTER_THREAD_HOPS: u32 = 3;
const HOP_WINDOW: Duration = Duration::from_secs(300);

/// High-level workflow roles that power users can assign distinct default agents/models to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentRole {
    Code,
    Review,
    Plan,
}

impl AgentRole {
    pub const ALL: &'static [Self] = &[Self::Code, Self::Review, Self::Plan];

    pub fn id(self) -> &'static str {
        match self {
            Self::Code => "code",
            Self::Review => "review",
            Self::Plan => "plan",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Code => "Code agent",
            Self::Review => "Review agent",
            Self::Plan => "Plan agent",
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            Self::Code => "Default harness & model for coding and follow-up implementation threads.",
            Self::Review => "Default harness & model when spawning a code review thread (e.g. a cloud model reviewing local work).",
            Self::Plan => "Default harness & model for planning and architecture threads.",
        }
    }

    pub fn parse_str(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "code" | "coding" | "implement" | "build" | "fix" => Some(Self::Code),
            "review" | "code_review" | "code-review" | "audit" => Some(Self::Review),
            "plan" | "planning" | "architect" | "design" => Some(Self::Plan),
            _ => None,
        }
    }
}

/// Which engine/model backs a configured [`AgentRole`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AgentRoleEngine {
    /// Inherit the calling thread's current harness and model.
    #[default]
    Inherit,
    /// Built-in local harness (Entropy) using a specific installed model ID (or active/default local model when `None`).
    Local {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model_id: Option<String>,
    },
    /// External subscription harness (Antigravity, Claude, Codex, OpenCode Go) with optional normalized family ID.
    Subscription {
        provider: SubscriptionProvider,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        family_id: Option<String>,
    },
}

/// Persisted default target for one [`AgentRole`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AgentRoleTarget {
    pub engine: AgentRoleEngine,
    #[serde(default)]
    pub reasoning: ReasoningLevel,
}

/// Persisted advanced settings mapping workflow roles (`Code`, `Review`, `Plan`) to preferred agents.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AgentRolesConfig {
    pub code: AgentRoleTarget,
    pub review: AgentRoleTarget,
    pub plan: AgentRoleTarget,
}

impl AgentRolesConfig {
    pub fn get(&self, role: AgentRole) -> &AgentRoleTarget {
        match role {
            AgentRole::Code => &self.code,
            AgentRole::Review => &self.review,
            AgentRole::Plan => &self.plan,
        }
    }

    pub fn get_mut(&mut self, role: AgentRole) -> &mut AgentRoleTarget {
        match role {
            AgentRole::Code => &mut self.code,
            AgentRole::Review => &mut self.review,
            AgentRole::Plan => &mut self.plan,
        }
    }
}

/// Metadata for a thread dragged or referenced into the chat composer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReferencedThread {
    pub project_id: String,
    pub project_name: String,
    pub session_id: String,
    pub title: String,
    /// Harness key (`"builtin"`, `"opencode"`, `"antigravity"`, `"claude"`, `"codex"`, `"opencode-go"`).
    pub harness: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_branch: Option<String>,
}

/// Live UI event emitted when an agent creates or messages a thread.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ThreadEvent {
    Created {
        project_id: String,
        session_id: String,
        /// The thread that created it (in this project or another one).
        parent_project_id: Option<String>,
        parent_session_id: Option<String>,
        title: String,
        harness: String,
        role: Option<AgentRole>,
        worktree_branch: Option<String>,
    },
    MessageDelivered {
        from_project_id: String,
        from_session_id: String,
        target_project_id: String,
        target_session_id: String,
        target_harness: String,
        preview: String,
        woke_agent: bool,
    },
    /// A child thread's turn finished or failed; its parent got a short note.
    ChildSettled {
        parent_project_id: String,
        parent_session_id: String,
        child_project_id: String,
        child_session_id: String,
        title: String,
        outcome: crate::thread_family::ChildOutcome,
        detail: Option<String>,
        /// `true` when the note went into the parent's transcript (built-in parents); ACP
        /// parents only see it in the app.
        noted_in_transcript: bool,
    },
}

#[derive(Debug, Clone)]
struct MirroredTurn {
    role: String,
    text: String,
    char_count: usize,
    ts_secs: u64,
}

/// Title and `(role, text)` turns of a mirrored ACP thread.
pub type MirroredTranscript = (Option<String>, Vec<(String, String)>);

#[derive(Debug, Clone, Default)]
struct MirroredThread {
    title: Option<String>,
    harness: String,
    turns: VecDeque<MirroredTurn>,
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub(crate) fn extract_message_text(content: &Value) -> String {
    if let Some(s) = content.as_str() {
        return s.to_string();
    }
    if let Some(parts) = content.as_array() {
        let mut out = String::new();
        for part in parts {
            if let Some(t) = part
                .get("text")
                .and_then(Value::as_str)
                .or_else(|| part.as_str())
                && !t.is_empty()
            {
                if !out.is_empty() {
                    out.push('\n');
                }
                out.push_str(t);
            }
        }
        return out;
    }
    String::new()
}

pub(crate) fn truncate_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        text.to_string()
    } else {
        let mut s: String = text.chars().take(max.saturating_sub(1)).collect();
        s.push('…');
        s
    }
}

type ThreadKey = (String, String);
type ReferencedThreadMap = HashMap<ThreadKey, HashSet<ThreadKey>>;

/// Shared runtime coordinator for thread references, read permissions, ACP transcript mirroring,
/// and inter-thread loop protection.
#[derive(Default)]
pub struct ThreadCoordinator {
    /// `(viewer_project, viewer_session) -> set of (target_project, target_session)` explicitly
    /// dragged/referenced by the user (automatic read permission).
    referenced: Mutex<ReferencedThreadMap>,
    /// Lightweight host-side transcript mirror for ACP sessions so cross-harness `thread_read`
    /// works even when transcripts live inside Claude / Codex / Antigravity.
    acp_mirror: Mutex<HashMap<ThreadKey, MirroredThread>>,
    /// Recent inter-thread message timestamps per target `(project_id, session_id)` for loop prevention.
    hop_history: Mutex<HashMap<ThreadKey, Vec<Instant>>>,
    /// Child threads whose turn was stopped because their parent was stopped, so their turn end
    /// doesn't send a "finished" note back.
    stopped_by_parent: Mutex<HashSet<ThreadKey>>,
}

impl ThreadCoordinator {
    pub fn new() -> Self {
        Self::default()
    }

    /// Grants `(viewer_project, viewer_session)` automatic read permission for
    /// `(target_project, target_session)` (called when the user drags a thread into a chat).
    pub fn grant_read(
        &self,
        viewer_project: &str,
        viewer_session: &str,
        target_project: &str,
        target_session: &str,
    ) {
        if viewer_project.is_empty()
            || viewer_session.is_empty()
            || target_project.is_empty()
            || target_session.is_empty()
        {
            return;
        }
        self.referenced
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry((viewer_project.to_string(), viewer_session.to_string()))
            .or_default()
            .insert((target_project.to_string(), target_session.to_string()));
    }

    /// Returns `true` when the user explicitly dragged/referenced `(target_project, target_session)`
    /// inside `(viewer_project, viewer_session)`.
    pub fn is_read_granted(
        &self,
        viewer_project: &str,
        viewer_session: &str,
        target_project: &str,
        target_session: &str,
    ) -> bool {
        self.referenced
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&(viewer_project.to_string(), viewer_session.to_string()))
            .is_some_and(|set| set.contains(&(target_project.to_string(), target_session.to_string())))
    }

    /// Lists all `(project_id, session_id)` pairs explicitly referenced into `(viewer_project, viewer_session)`.
    pub fn referenced_for(&self, viewer_project: &str, viewer_session: &str) -> Vec<(String, String)> {
        self.referenced
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&(viewer_project.to_string(), viewer_session.to_string()))
            .map(|set| set.iter().cloned().collect())
            .unwrap_or_default()
    }

    /// Records a user or assistant turn for an ACP thread so `thread_read` can inspect it from any harness.
    pub fn record_acp_turn(
        &self,
        project_id: &str,
        session_id: &str,
        harness: &str,
        role: &str,
        text: &str,
    ) {
        if project_id.is_empty() || session_id.is_empty() || text.is_empty() {
            return;
        }
        let trimmed = text.trim();
        let mut map = self.acp_mirror.lock().unwrap_or_else(|e| e.into_inner());
        let entry = map
            .entry((project_id.to_string(), session_id.to_string()))
            .or_default();
        if entry.harness.is_empty() {
            entry.harness = harness.to_string();
        }
        if entry.title.is_none() && role == "user" && !trimmed.is_empty() {
            let first_line = trimmed.lines().next().unwrap_or(trimmed).trim();
            if !first_line.is_empty() {
                entry.title = Some(truncate_chars(first_line, 80));
            }
        }
        // Coalesce consecutive streaming assistant chunks into the latest assistant turn
        // (preserving whitespace-only tokens like `" "` or `"\n"`).
        if role == "assistant"
            && let Some(last) = entry.turns.back_mut()
            && last.role == "assistant"
        {
            if last.char_count < MAX_MIRRORED_TURN_CHARS {
                let budget = MAX_MIRRORED_TURN_CHARS - last.char_count;
                let mut added = 0usize;
                let mut cut_byte = None;
                for (byte_idx, _) in text.char_indices() {
                    if added == budget {
                        cut_byte = Some(byte_idx);
                        break;
                    }
                    added += 1;
                }
                if let Some(byte_idx) = cut_byte {
                    last.text.push_str(&text[..byte_idx]);
                    last.text.pop();
                    last.text.push('…');
                    last.char_count = MAX_MIRRORED_TURN_CHARS;
                } else {
                    last.text.push_str(text);
                    last.char_count += added;
                }
            }
            last.ts_secs = now_unix_secs();
            return;
        }
        // Never start a brand-new turn with only whitespace.
        if trimmed.is_empty() {
            return;
        }
        let truncated = truncate_chars(trimmed, MAX_MIRRORED_TURN_CHARS);
        let char_count = truncated.chars().count();
        entry.turns.push_back(MirroredTurn {
            role: role.to_string(),
            text: truncated,
            char_count,
            ts_secs: now_unix_secs(),
        });
        while entry.turns.len() > MAX_MIRRORED_TURNS_PER_THREAD {
            entry.turns.pop_front();
        }
        const MAX_MIRRORED_THREADS: usize = 128;
        if map.len() > MAX_MIRRORED_THREADS {
            let current_key = (project_id.to_string(), session_id.to_string());
            if let Some(oldest_key) = map
                .iter()
                .filter(|(k, _)| **k != current_key)
                .min_by_key(|(_, v)| v.turns.back().map(|t| t.ts_secs).unwrap_or(0))
                .map(|(k, _)| k.clone())
            {
                map.remove(&oldest_key);
            }
        }
    }

    /// Checks and records an inter-thread message hop to prevent runaway agent ping-pong loops.
    fn check_and_record_hop(&self, target_project: &str, target_session: &str) -> anyhow::Result<()> {
        let now = Instant::now();
        let mut map = self.hop_history.lock().unwrap_or_else(|e| e.into_inner());
        map.retain(|_, list| {
            list.retain(|ts| now.duration_since(*ts) < HOP_WINDOW);
            !list.is_empty()
        });
        let list = map
            .entry((target_project.to_string(), target_session.to_string()))
            .or_default();
        if list.len() >= MAX_INTER_THREAD_HOPS as usize {
            bail!(
                "Inter-thread message limit reached for thread `{target_session}` ({MAX_INTER_THREAD_HOPS} messages within 5 minutes). Ask the user before sending more."
            );
        }
        list.push(now);
        Ok(())
    }

    /// Checks and records a `thread_create` spawn budget per origin thread to prevent runaway
    /// recursive thread & worktree creation loops under `Approvals::Never`.
    fn check_and_record_spawn(&self, origin_project: &str, origin_session: &str) -> anyhow::Result<()> {
        let now = Instant::now();
        let mut map = self.hop_history.lock().unwrap_or_else(|e| e.into_inner());
        map.retain(|_, list| {
            list.retain(|ts| now.duration_since(*ts) < HOP_WINDOW);
            !list.is_empty()
        });
        let key = (format!("create:{origin_project}"), origin_session.to_string());
        let list = map.entry(key).or_default();
        if list.len() >= MAX_INTER_THREAD_HOPS as usize {
            bail!(
                "Thread creation rate limit reached ({MAX_INTER_THREAD_HOPS} threads spawned within 5 minutes). Ask the user before creating more."
            );
        }
        list.push(now);
        Ok(())
    }

    /// Remembers that a child's turn is being stopped along with its parent.
    pub fn mark_stopped_by_parent(&self, project_id: &str, session_id: &str) {
        self.stopped_by_parent
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert((project_id.to_string(), session_id.to_string()));
    }

    /// Whether a child's turn was stopped along with its parent (forgets it either way).
    pub fn take_stopped_by_parent(&self, project_id: &str, session_id: &str) -> bool {
        self.stopped_by_parent
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&(project_id.to_string(), session_id.to_string()))
    }

    /// The latest mirrored assistant reply of an ACP thread.
    pub fn last_assistant_text(&self, project_id: &str, session_id: &str) -> Option<String> {
        self.acp_mirror
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&(project_id.to_string(), session_id.to_string()))?
            .turns
            .iter()
            .rev()
            .find(|t| t.role == "assistant" && !t.text.trim().is_empty())
            .map(|t| t.text.clone())
    }

    /// Finds which ACP harness (if any) owns a mirrored thread.
    pub fn mirrored_harness(&self, project_id: &str, session_id: &str) -> Option<String> {
        self.acp_mirror
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&(project_id.to_string(), session_id.to_string()))
            .map(|m| m.harness.clone())
            .filter(|h| !h.is_empty())
    }

    /// Title and `(role, text)` turns of a mirrored ACP thread.
    pub fn mirrored_transcript(&self, project_id: &str, session_id: &str) -> Option<MirroredTranscript> {
        self.acp_mirror
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&(project_id.to_string(), session_id.to_string()))
            .map(|m| (m.title.clone(), m.turns.iter().map(|t| (t.role.clone(), t.text.clone())).collect()))
    }

    /// Removes stored state for a deleted thread.
    pub fn forget_thread(&self, project_id: &str, session_id: &str) {
        let key = (project_id.to_string(), session_id.to_string());
        let create_key = (format!("create:{project_id}"), session_id.to_string());
        self.referenced.lock().unwrap_or_else(|e| e.into_inner()).remove(&key);
        self.acp_mirror.lock().unwrap_or_else(|e| e.into_inner()).remove(&key);
        let mut hops = self.hop_history.lock().unwrap_or_else(|e| e.into_inner());
        hops.remove(&key);
        hops.remove(&create_key);
    }

    /// Removes all stored state referencing or belonging to a deleted project.
    pub fn forget_project(&self, project_id: &str) {
        {
            let mut refs = self.referenced.lock().unwrap_or_else(|e| e.into_inner());
            refs.retain(|(p, _), targets| {
                if p == project_id {
                    return false;
                }
                targets.retain(|(tp, _)| tp != project_id);
                !targets.is_empty()
            });
        }
        self.acp_mirror
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|(p, _), _| p != project_id);
        let create_key_prefix = format!("create:{project_id}");
        self.hop_history
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|(p, _), _| p != project_id && p != &create_key_prefix);
    }
}

/// Formats dragged/referenced thread chips into a compact structured context block prepended to the user prompt.
pub fn format_referenced_threads_prompt(refs: &[ReferencedThread], user_text: &str) -> String {
    if refs.is_empty() {
        return user_text.to_string();
    }
    let mut out = String::from("<referenced_threads>\n");
    out.push_str("The user referenced the following chat thread(s) for context (you already have permission to call `thread_read` on them, and may call `thread_message` if the user asks you to report back):\n");
    for r in refs {
        let wt = r
            .worktree_branch
            .as_deref()
            .map(|b| format!(", branch=`{b}`"))
            .unwrap_or_default();
        out.push_str(&format!(
            "- thread_id=`{}` project_id=`{}` project=\"{}\" title=\"{}\" harness=`{}`{wt}\n",
            r.session_id, r.project_id, r.project_name, r.title, r.harness
        ));
    }
    out.push_str("</referenced_threads>\n\n");
    out.push_str(user_text);
    out
}

/// Caller context for executing `superviser-threads` tools.
#[derive(Debug, Clone)]
pub struct ThreadToolContext {
    pub project_id: String,
    pub session_id: String,
    /// Calling harness key (`"builtin"`, `"opencode"`, `"antigravity"`, `"claude"`, `"codex"`, `"opencode-go"`).
    pub harness: String,
    pub model_id: Option<String>,
    pub from_mcp: bool,
    /// `true` for in-process Entropy tools and trusted host subscription ACP clients; `false`
    /// for sandboxed OpenCode ACP engines calling over MCP.
    pub trusted_host_client: bool,
    /// When `true` (e.g. read-only Plan mode), only `thread_list` and `thread_read` are allowed.
    pub read_only: bool,
}

/// Shared tool schema definitions for both Entropy [`ThreadToolProvider`] and the ACP MCP server.
pub fn thread_tool_schemas() -> Vec<Value> {
    vec![
        json!({
            "name": TOOL_THREAD_LIST,
            "description": "List recent chat threads in the current project (plus any threads explicitly referenced into this chat), including their thread IDs, titles, worktree branches, and busy status.",
            "input_schema": {
                "type": "object",
                "properties": {
                    "limit": {
                        "type": "integer",
                        "description": "Maximum number of threads to return (default 20, max 50)."
                    }
                }
            }
        }),
        json!({
            "name": TOOL_THREAD_READ,
            "description": "Read the title, metadata, worktree branch, and recent conversation turns of another chat thread. Automatically permitted for threads dragged/referenced by the user or in the same project.",
            "input_schema": {
                "type": "object",
                "properties": {
                    "thread_id": {
                        "type": "string",
                        "description": "ID of the thread to read."
                    },
                    "project_id": {
                        "type": "string",
                        "description": "Optional project ID if reading a thread from another project (defaults to the current project)."
                    },
                    "max_messages": {
                        "type": "integer",
                        "description": "Maximum number of most recent messages to return (default 12, max 30)."
                    }
                },
                "required": ["thread_id"]
            }
        }),
        json!({
            "name": TOOL_THREAD_MESSAGE,
            "description": "Send a message or completion handoff back to another chat thread (for example, to report that a task or review finished). Cross-project messaging always requires explicit user approval.",
            "input_schema": {
                "type": "object",
                "properties": {
                    "thread_id": {
                        "type": "string",
                        "description": "ID of the target thread to message."
                    },
                    "message": {
                        "type": "string",
                        "description": "Concise handoff or completion message to deliver to that thread."
                    },
                    "project_id": {
                        "type": "string",
                        "description": "Optional project ID of the target thread (defaults to the current project)."
                    },
                    "wake_agent": {
                        "type": "boolean",
                        "description": "If true (default), trigger the target thread's agent to respond if it is idle. If false, post the message as a handoff note without starting a new turn."
                    }
                },
                "required": ["thread_id", "message"]
            }
        }),
        json!({
            "name": TOOL_THREAD_CREATE,
            "description": "Create and launch a new chat thread (for example, follow-up items after a PR, or a code review thread). Supports workflow roles (`code`, `review`, `plan`) which use the user's configured role agent/model when set. Creating a thread in a different project always requires explicit user approval.",
            "input_schema": {
                "type": "object",
                "properties": {
                    "title": {
                        "type": "string",
                        "description": "Short title for the new thread."
                    },
                    "prompt": {
                        "type": "string",
                        "description": "Initial prompt/instructions for the new thread."
                    },
                    "role": {
                        "type": "string",
                        "enum": ["code", "review", "plan"],
                        "description": "Optional workflow role (`code`, `review`, `plan`). Uses the user's configured default agent for that role, or inherits the current harness if unconfigured."
                    },
                    "project_id": {
                        "type": "string",
                        "description": "Optional target project ID (defaults to current project; cross-project creation always requires explicit user approval)."
                    },
                    "base_thread_id": {
                        "type": "string",
                        "description": "Optional thread ID to branch from or reference into the new thread."
                    },
                    "use_worktree": {
                        "type": "boolean",
                        "description": "Optional override: true forces a fresh Git worktree, false uses main checkout, omit for automatic worktree selection."
                    }
                },
                "required": ["prompt"]
            }
        }),
    ]
}

/// The thread tools this app currently offers agents: [`thread_tool_schemas`] plus the
/// read-only `usage_limits` tool when Settings lets agents see usage limits.
pub fn thread_tool_schemas_for(app: &App) -> Vec<Value> {
    let mut tools = thread_tool_schemas();
    if app.agents_see_usage_limits() {
        tools.push(crate::usage_tool::usage_limits_schema());
    }
    tools
}

/// Checks whether a tool call targets a project different from the calling thread's project.
pub fn tool_call_targets_different_project(caller_project_id: &str, args: &Value) -> bool {
    args.get("project_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .is_some_and(|pid| pid != caller_project_id)
}

/// Determines whether a `superviser-threads` tool call requires explicit user approval.
///
/// Policy:
/// - `thread_list`: read-only within project → never needs approval.
/// - `thread_read`: auto-allowed if same project OR explicitly dragged/referenced by user;
///   requires approval for unreferenced cross-project reads.
/// - `thread_message`: cross-project ALWAYS requires approval; same-project requires approval
///   unless policy is `ApprovalPolicy::Never` (auto-approvals).
/// - `thread_create`: cross-project ALWAYS requires approval (even under `ApprovalPolicy::Never`,
///   since it crosses the project sandbox boundary); same-project inherits the project's approval policy.
pub fn thread_tool_needs_approval(
    app: &App,
    caller_project_id: &str,
    caller_session_id: &str,
    tool_name: &str,
    args: &Value,
    policy: ApprovalPolicy,
) -> bool {
    let target_project = args
        .get("project_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(caller_project_id);
    let cross_project = target_project != caller_project_id;

    match tool_name {
        TOOL_THREAD_LIST | crate::usage_tool::TOOL_USAGE_LIMITS => false,
        TOOL_THREAD_READ => {
            if !cross_project {
                return false;
            }
            let target_tid = args
                .get("thread_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            target_tid.is_empty()
                || !app.threads.is_read_granted(
                    caller_project_id,
                    caller_session_id,
                    target_project,
                    target_tid,
                )
        }
        TOOL_THREAD_MESSAGE => {
            if cross_project {
                true
            } else {
                policy != ApprovalPolicy::Never
            }
        }
        name if crate::peer_tasks::is_machine_tool(name) => crate::peer_tasks::machine_tool_needs_approval(name),
        TOOL_THREAD_CREATE => {
            if cross_project {
                // Creating a thread in another project crosses the project sandbox boundary:
                // ALWAYS require explicit user approval regardless of approval policy.
                true
            } else {
                policy != ApprovalPolicy::Never
            }
        }
        _ => true,
    }
}

/// Executes one `superviser-threads` tool call on the host.
pub async fn execute_thread_tool(
    app: &Arc<App>,
    ctx: &ThreadToolContext,
    tool_name: &str,
    args: &Value,
) -> anyhow::Result<String> {
    match tool_name {
        TOOL_THREAD_LIST => exec_thread_list(app, ctx, args),
        TOOL_THREAD_READ => exec_thread_read(app, ctx, args),
        TOOL_THREAD_MESSAGE => exec_thread_message(app, ctx, args).await,
        TOOL_THREAD_CREATE => exec_thread_create(app, ctx, args).await,
        crate::usage_tool::TOOL_USAGE_LIMITS => crate::usage_tool::read_usage_limits(app, args).await,
        other => bail!("Unknown thread tool `{other}`."),
    }
}

fn exec_thread_list(app: &Arc<App>, ctx: &ThreadToolContext, args: &Value) -> anyhow::Result<String> {
    let limit = args
        .get("limit")
        .and_then(Value::as_u64)
        .unwrap_or(20)
        .clamp(1, 50) as usize;
    let mut rows: Vec<Value> = Vec::new();
    let mut seen: HashSet<(String, String)> = HashSet::new();

    // 1. Built-in Entropy threads in this project.
    for c in Chat::list_in(&app.paths.data, &ctx.project_id) {
        if rows.len() >= limit {
            break;
        }
        let wt = app.chat_worktree(&ctx.project_id, &c.id).map(|w| w.branch);
        let busy = app.chats.busy(&c.id);
        seen.insert((ctx.project_id.clone(), c.id.clone()));
        rows.push(json!({
            "thread_id": c.id,
            "project_id": ctx.project_id,
            "title": c.title,
            "harness": "builtin",
            "worktree_branch": wt,
            "busy": busy,
            "updated": c.updated,
            "referenced": app.threads.is_read_granted(&ctx.project_id, &ctx.session_id, &ctx.project_id, &c.id),
        }));
    }

    // 2. Mirrored ACP threads in this project + explicitly referenced threads from any project.
    let referenced_keys = app.threads.referenced_for(&ctx.project_id, &ctx.session_id);
    {
        let mirror = app.threads.acp_mirror.lock().unwrap_or_else(|e| e.into_inner());
        for ((pid, sid), m) in mirror.iter() {
            if rows.len() >= limit {
                break;
            }
            let is_ref = referenced_keys.iter().any(|(rp, rs)| rp == pid && rs == sid);
            if pid != &ctx.project_id && !is_ref {
                continue;
            }
            if !seen.insert((pid.clone(), sid.clone())) {
                continue;
            }
            let wt = app.chat_worktree(pid, sid).map(|w| w.branch);
            rows.push(json!({
                "thread_id": sid,
                "project_id": pid,
                "title": m.title.clone().unwrap_or_else(|| "ACP chat".into()),
                "harness": m.harness,
                "worktree_branch": wt,
                "referenced": is_ref,
            }));
        }
    }

    Ok(serde_json::to_string_pretty(&json!({
        "project_id": ctx.project_id,
        "threads": rows,
    }))?)
}

fn exec_thread_read(app: &Arc<App>, ctx: &ThreadToolContext, args: &Value) -> anyhow::Result<String> {
    let thread_id = args
        .get("thread_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .context("`thread_id` is required.")?;
    let target_project = args
        .get("project_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&ctx.project_id);
    let max_messages = args
        .get("max_messages")
        .and_then(Value::as_u64)
        .unwrap_or(12)
        .clamp(1, 30) as usize;

    // Enforce cross-project read boundary server-side regardless of transport: reading another
    // project's thread requires the user to have explicitly dragged/referenced it into this chat
    // (or explicitly approved a one-shot host permission prompt for that cross-project read).
    if target_project != ctx.project_id
        && !app
            .threads
            .is_read_granted(&ctx.project_id, &ctx.session_id, target_project, thread_id)
        && !app.mcp_caps.consume_approval(
            &ctx.project_id,
            &ctx.session_id,
            TOOL_THREAD_READ,
            Some(target_project),
            true,
        )
    {
        bail!(
            "Cannot read thread `{thread_id}` in another project (`{target_project}`) unless the user drags or references that thread into this chat or explicitly approves reading it."
        );
    }

    let wt = app.chat_worktree(target_project, thread_id);
    let store = ChatStore::in_data_dir(&app.paths.data);

    // 1. Try built-in Entropy chat on disk.
    if let Ok(chat) = store.load(target_project, thread_id) {
        let mut turns: Vec<Value> = Vec::new();
        for msg in chat.messages.iter().rev().take(max_messages).rev() {
            let role = msg["role"].as_str().unwrap_or("");
            if role.is_empty() || matches!(role, "system") {
                continue;
            }
            let content_owned = extract_message_text(&msg["content"]);
            let content = content_owned.trim();
            if content.is_empty() {
                continue;
            }
            turns.push(json!({
                "role": role,
                "content": truncate_chars(content, 2_000),
            }));
        }
        let summary = json!({
            "thread_id": chat.id,
            "project_id": target_project,
            "title": chat.title,
            "harness": "builtin",
            "worktree_branch": wt.as_ref().map(|w| w.branch.clone()),
            "worktree_base": wt.as_ref().map(|w| w.base_branch.clone()),
            "busy": app.chats.busy(&chat.id),
            "total_messages": chat.messages.len(),
            "recent_messages": turns,
        });
        return Ok(truncate_chars(&serde_json::to_string_pretty(&summary)?, MAX_READ_OUTPUT_CHARS));
    }

    // 2. Try host-side ACP transcript mirror.
    let mirrored = app
        .threads
        .acp_mirror
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&(target_project.to_string(), thread_id.to_string()))
        .cloned();
    if let Some(m) = mirrored {
        let turns: Vec<Value> = m
            .turns
            .iter()
            .rev()
            .take(max_messages)
            .rev()
            .map(|t| {
                json!({
                    "role": t.role,
                    "content": truncate_chars(&t.text, 2_000),
                })
            })
            .collect();
        let summary = json!({
            "thread_id": thread_id,
            "project_id": target_project,
            "title": m.title.unwrap_or_else(|| "ACP chat".into()),
            "harness": m.harness,
            "worktree_branch": wt.as_ref().map(|w| w.branch.clone()),
            "worktree_base": wt.as_ref().map(|w| w.base_branch.clone()),
            "recent_messages": turns,
        });
        return Ok(truncate_chars(&serde_json::to_string_pretty(&summary)?, MAX_READ_OUTPUT_CHARS));
    }

    // 3. Metadata-only fallback if thread exists only in an external ACP harness history not yet opened.
    Ok(serde_json::to_string_pretty(&json!({
        "thread_id": thread_id,
        "project_id": target_project,
        "worktree_branch": wt.as_ref().map(|w| w.branch.clone()),
        "note": "No local transcript cached for this external thread yet. Open it once in Chat to sync its recent turns."
    }))?)
}

async fn exec_thread_message(
    app: &Arc<App>,
    ctx: &ThreadToolContext,
    args: &Value,
) -> anyhow::Result<String> {
    let target_tid = args
        .get("thread_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .context("`thread_id` is required.")?;
    let message = args
        .get("message")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .context("`message` is required.")?;
    let target_project = args
        .get("project_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&ctx.project_id);
    let wake_agent = args
        .get("wake_agent")
        .and_then(Value::as_bool)
        .unwrap_or(true);

    if ctx.read_only {
        bail!("`thread_message` is not available in read-only Plan mode.");
    }
    if target_project == ctx.project_id && target_tid == ctx.session_id {
        bail!("Cannot send an inter-thread message to the current thread itself.");
    }
    if app.project(target_project).is_none() {
        bail!("Target project `{target_project}` does not exist.");
    }
    let caller_approvals_never = app
        .project(&ctx.project_id)
        .is_some_and(|p| p.approvals == superviser_core::project::Approvals::Never);
    if ctx.from_mcp {
        if target_project != ctx.project_id {
            if !app.mcp_caps.consume_approval(
                &ctx.project_id,
                &ctx.session_id,
                TOOL_THREAD_MESSAGE,
                Some(target_project),
                true,
            ) {
                bail!(
                    "Refusing unapproved cross-project `thread_message` to `{target_project}` over MCP; explicit host user approval is required."
                );
            }
        } else if (!caller_approvals_never || !ctx.trusted_host_client)
            && !app.mcp_caps.consume_approval(
                &ctx.project_id,
                &ctx.session_id,
                TOOL_THREAD_MESSAGE,
                Some(target_project),
                !ctx.trusted_host_client,
            )
        {
            bail!(
                "Refusing unapproved `thread_message` over MCP; explicit host approval is required."
            );
        }
    } else if target_project != ctx.project_id
        && !app.mcp_caps.consume_approval(
            &ctx.project_id,
            &ctx.session_id,
            TOOL_THREAD_MESSAGE,
            Some(target_project),
            true,
        )
    {
        bail!(
            "Refusing unapproved cross-project message to `{target_project}` without explicit host approval; ask the user to confirm or switch to that project."
        );
    }

    app.threads.check_and_record_hop(target_project, target_tid)?;

    let handoff = format!(
        "[Handoff from thread `{}` in project `{}`]\n\n{}",
        ctx.session_id, ctx.project_id, message
    );
    let preview = truncate_chars(message, 160);

    // Check if target is a built-in Entropy chat on disk.
    let store = ChatStore::in_data_dir(&app.paths.data);
    if store.load(target_project, target_tid).is_ok() {
        let mut woke = false;
        let mut queued = false;
        if app.chats.busy(target_tid) {
            // Queue onto the active turn instead of racing with its `store.save()` on disk.
            if app.chats.follow_up(
                target_tid,
                json!({ "role": "user", "content": handoff }),
            ) {
                queued = true;
            } else {
                bail!("Target thread `{target_tid}` is currently busy and could not accept a queued handoff.");
            }
        } else if wake_agent {
            let model_id = app
                .chat_model(target_project, target_tid)
                .filter(|mid| app.loaded(mid).is_some())
                .or_else(|| app.latest_model().map(|(m, _)| m.id));
            if let Some(mid) = model_id {
                agent::send_with_options(
                    app.clone(),
                    target_project,
                    Some(target_tid),
                    &handoff,
                    &[],
                    &mid,
                    TurnOptions::default(),
                )?;
                woke = true;
            }
        }
        if !woke && !queued {
            // Append handoff as a persisted user message so the idle target thread sees it cleanly.
            let mut chat = store.load(target_project, target_tid)?;
            chat.messages.push(json!({
                "role": "user",
                "content": handoff,
            }));
            store.save(&mut chat)?;
        }
        app.bus.emit(AppEvent::Thread(ThreadEvent::MessageDelivered {
            from_project_id: ctx.project_id.clone(),
            from_session_id: ctx.session_id.clone(),
            target_project_id: target_project.to_string(),
            target_session_id: target_tid.to_string(),
            target_harness: "builtin".into(),
            preview,
            woke_agent: woke,
        }));
        return Ok(serde_json::to_string_pretty(&json!({
            "delivered": true,
            "queued": queued,
            "target_thread_id": target_tid,
            "target_project_id": target_project,
            "woke_agent": woke,
        }))?);
    }

    // Otherwise check ACP harness (mirrored or calling harness).
    let harness_key = app
        .threads
        .mirrored_harness(target_project, target_tid)
        .unwrap_or_else(|| ctx.harness.clone());
    let acp_backend = match harness_key.as_str() {
        "antigravity" => Some(AcpBackend::Antigravity),
        "claude" => Some(AcpBackend::Claude),
        "codex" => Some(AcpBackend::Codex),
        "opencode-go" => Some(AcpBackend::OpenCodeGo),
        "opencode" => Some(AcpBackend::OpenCode),
        "entropy" => Some(AcpBackend::Entropy),
        _ => None,
    };

    if let Some(backend) = acp_backend {
        if let Some(provider) = backend.subscription_provider()
            && !app.is_subscription_provider_enabled(provider)
        {
            bail!(
                "{} subscription provider is disabled in Settings.",
                provider.label()
            );
        }
        if !wake_agent {
            bail!(
                "Cannot passively queue a message to ACP thread `{target_tid}` (`wake_agent: false`); set `wake_agent: true` to prompt it."
            );
        }
        let proj = app
            .project(target_project)
            .context("Target project no longer exists.")?;
        let eng = app
            .engines
            .get_for_session(app, &proj, backend, Some(target_tid))
            .await?;
        if eng.is_busy(target_tid) {
            bail!(
                "Target ACP thread `{target_tid}` is currently busy and cannot accept a message right now."
            );
        }
        let model = app
            .chat_model(target_project, target_tid)
            .or_else(|| {
                backend
                    .subscription_provider()
                    .and_then(|p| app.subscription_model(p))
            })
            .unwrap_or_default();
        eng.prompt_with_reasoning(
            app.bus.clone(),
            target_tid,
            &handoff,
            &[],
            None,
            &model,
            None,
        )?;
        let woke = true;
        app.bus.emit(AppEvent::Thread(ThreadEvent::MessageDelivered {
            from_project_id: ctx.project_id.clone(),
            from_session_id: ctx.session_id.clone(),
            target_project_id: target_project.to_string(),
            target_session_id: target_tid.to_string(),
            target_harness: backend.key().to_string(),
            preview,
            woke_agent: woke,
        }));
        return Ok(serde_json::to_string_pretty(&json!({
            "delivered": true,
            "target_thread_id": target_tid,
            "target_project_id": target_project,
            "target_harness": backend.key(),
            "woke_agent": woke,
        }))?);
    }

    bail!("Target thread `{target_tid}` was not found in project `{target_project}`.");
}

async fn exec_thread_create(
    app: &Arc<App>,
    ctx: &ThreadToolContext,
    args: &Value,
) -> anyhow::Result<String> {
    let prompt = args
        .get("prompt")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .context("`prompt` is required.")?;
    let title = args
        .get("title")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| truncate_chars(prompt.lines().next().unwrap_or(prompt), 64));
    let role = args
        .get("role")
        .and_then(Value::as_str)
        .and_then(AgentRole::parse_str);
    let target_project = args
        .get("project_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&ctx.project_id);
    let base_thread_id = args
        .get("base_thread_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let use_worktree_opt = args.get("use_worktree").and_then(Value::as_bool);

    if ctx.read_only {
        bail!("`thread_create` is not available in read-only Plan mode.");
    }
    let proj = app
        .project(target_project)
        .with_context(|| format!("Target project `{target_project}` does not exist."))?;

    // Guard against unapproved MCP mutations and silent cross-project sandbox escape.
    let caller_approvals_never = app
        .project(&ctx.project_id)
        .is_some_and(|p| p.approvals == superviser_core::project::Approvals::Never);
    if ctx.from_mcp {
        if target_project != ctx.project_id {
            if !app.mcp_caps.consume_approval(
                &ctx.project_id,
                &ctx.session_id,
                TOOL_THREAD_CREATE,
                Some(target_project),
                true,
            ) {
                bail!(
                    "Refusing unapproved cross-project `thread_create` in `{target_project}` over MCP; explicit host user approval is required."
                );
            }
        } else if (!caller_approvals_never || !ctx.trusted_host_client)
            && !app.mcp_caps.consume_approval(
                &ctx.project_id,
                &ctx.session_id,
                TOOL_THREAD_CREATE,
                Some(target_project),
                !ctx.trusted_host_client,
            )
        {
            bail!(
                "Refusing unapproved `thread_create` over MCP; explicit host approval is required."
            );
        }
    } else if target_project != ctx.project_id
        && !app.mcp_caps.consume_approval(
            &ctx.project_id,
            &ctx.session_id,
            TOOL_THREAD_CREATE,
            Some(target_project),
            true,
        )
    {
        bail!(
            "Refusing unapproved cross-project thread creation in `{target_project}` without explicit host approval; ask the user to confirm or switch to that project."
        );
    }
    app.threads
        .check_and_record_spawn(&ctx.project_id, &ctx.session_id)?;

    // Resolve target harness & model from role defaults (if configured) or caller inheritance.
    let role_target = role.map(|r| app.agent_roles().get(r).clone());
    enum DispatchTarget {
        Builtin { model_id: String },
        Subscription { provider: SubscriptionProvider, model_id: String, reasoning: Option<(String, String)> },
    }

    let dispatch = match role_target.as_ref().map(|t| &t.engine) {
        Some(AgentRoleEngine::Subscription { provider, family_id }) => {
            let (raw_model, acp_r) = resolve_subscription_target_model(
                app,
                *provider,
                family_id.as_deref(),
                role_target.as_ref().map(|t| t.reasoning).unwrap_or_default(),
            )
            .await;
            DispatchTarget::Subscription {
                provider: *provider,
                model_id: raw_model,
                reasoning: acp_r,
            }
        }
        Some(AgentRoleEngine::Local { model_id }) => {
            let mid = model_id
                .clone()
                .filter(|s| !s.trim().is_empty() && app.loaded(s).is_some())
                .or_else(|| app.latest_model().map(|(m, _)| m.id))
                .context("No local model is currently loaded for this role.")?;
            DispatchTarget::Builtin { model_id: mid }
        }
        None | Some(AgentRoleEngine::Inherit) => match ctx.harness.as_str() {
            "antigravity" => {
                let (m, r) = resolve_subscription_target_model(app, SubscriptionProvider::Antigravity, None, ReasoningLevel::Default).await;
                DispatchTarget::Subscription { provider: SubscriptionProvider::Antigravity, model_id: m, reasoning: r }
            }
            "claude" => {
                let (m, r) = resolve_subscription_target_model(app, SubscriptionProvider::Claude, None, ReasoningLevel::Default).await;
                DispatchTarget::Subscription { provider: SubscriptionProvider::Claude, model_id: m, reasoning: r }
            }
            "codex" => {
                let (m, r) = resolve_subscription_target_model(app, SubscriptionProvider::Codex, None, ReasoningLevel::Default).await;
                DispatchTarget::Subscription { provider: SubscriptionProvider::Codex, model_id: m, reasoning: r }
            }
            "opencode-go" => {
                let (m, r) = resolve_subscription_target_model(app, SubscriptionProvider::OpenCodeGo, None, ReasoningLevel::Default).await;
                DispatchTarget::Subscription { provider: SubscriptionProvider::OpenCodeGo, model_id: m, reasoning: r }
            }
            _ => {
                let mid = ctx
                    .model_id
                    .clone()
                    .filter(|s| !s.trim().is_empty() && app.loaded(s).is_some())
                    .or_else(|| app.latest_model().map(|(m, _)| m.id))
                    .context("No local model is currently loaded to launch a new thread.")?;
                DispatchTarget::Builtin { model_id: mid }
            }
        },
    };

    // Enforce that any target subscription provider is enabled in Settings before creating worktrees
    // or spawning an external host subscription CLI.
    if let DispatchTarget::Subscription { provider, .. } = &dispatch
        && !app.is_subscription_provider_enabled(*provider)
    {
        bail!(
            "{} subscription provider is disabled in Settings.",
            provider.label()
        );
    }

    // Determine whether to create a fresh linked worktree.
    let is_plan = role == Some(AgentRole::Plan);
    let can_worktree = matches!(dispatch, DispatchTarget::Subscription { .. })
        || proj.isolation == Isolation::MacosSandbox;
    let should_worktree = can_worktree
        && match use_worktree_opt {
            Some(v) => v,
            None => !is_plan && app.is_main_checkout_occupied(target_project),
        };
    let explicit_base = base_thread_id
        .and_then(|btid| app.chat_worktree(target_project, btid))
        .map(|wt| wt.branch);

    let mut created_wt: Option<ChatWorktree> = None;
    if should_worktree {
        let st = git::status(proj.main()).await;
        if st.is_repo {
            let wt = git::create_worktree(
                proj.main(),
                &app.paths.worktrees_dir(),
                &proj.name,
                &title,
                explicit_base.as_deref(),
            )
            .await?;
            created_wt = Some(ChatWorktree {
                path: wt.path,
                branch: wt.branch,
                base_branch: wt.base_branch,
            });
        }
    }

    let wt_branch = created_wt.as_ref().map(|w| w.branch.clone());
    let worktrees_dir = app.paths.worktrees_dir();

    // Ensure a newly created linked worktree is cleaned up even if this future is cancelled
    // mid-flight (e.g., via `tokio::select!`) while awaiting engine startup or session creation.
    struct WorktreeCleanupGuard {
        main_root: std::path::PathBuf,
        worktrees_dir: std::path::PathBuf,
        wt_path: Option<std::path::PathBuf>,
    }
    impl WorktreeCleanupGuard {
        fn disarm(&mut self) {
            self.wt_path = None;
        }
    }
    impl Drop for WorktreeCleanupGuard {
        fn drop(&mut self) {
            if let Some(wt_path) = self.wt_path.take() {
                let main_root = self.main_root.clone();
                let worktrees_dir = self.worktrees_dir.clone();
                if let Ok(handle) = tokio::runtime::Handle::try_current() {
                    handle.spawn(async move {
                        let _ = git::remove_worktree(&main_root, &worktrees_dir, &wt_path, true).await;
                    });
                }
            }
        }
    }
    let mut wt_cleanup_guard = WorktreeCleanupGuard {
        main_root: proj.main().to_path_buf(),
        worktrees_dir: worktrees_dir.clone(),
        wt_path: created_wt.as_ref().map(|w| w.path.clone()),
    };

    let launch_res: anyhow::Result<(String, String)> = match dispatch {
        DispatchTarget::Builtin { model_id } => {
            let turn_opts = TurnOptions {
                plan_mode: is_plan,
                worktree: created_wt.clone(),
                ..TurnOptions::default()
            };
            agent::send_with_options(
                app.clone(),
                target_project,
                None,
                prompt,
                &[],
                &model_id,
                turn_opts,
            )
            .map(|sid| {
                let _ = app.set_chat_model(target_project, &sid, Some(model_id));
                (sid, "builtin".to_string())
            })
        }
        DispatchTarget::Subscription {
            provider,
            model_id,
            reasoning,
        } => {
            let backend = AcpBackend::from_subscription_provider(provider);
            async {
                let eng = app.engines.get_for(app, &proj, backend).await?;
                let sid = eng
                    .new_session_in(created_wt.as_ref().map(|w| w.path.as_path()))
                    .await?;
                if let Some(wt) = created_wt {
                    let _ = app.set_chat_worktree(target_project, &sid, Some(wt));
                }
                if !model_id.is_empty() {
                    let _ = app.set_chat_model(target_project, &sid, Some(model_id.clone()));
                }
                if let Err(e) = eng.prompt_with_reasoning(
                    app.bus.clone(),
                    &sid,
                    prompt,
                    &[],
                    None,
                    &model_id,
                    reasoning,
                ) {
                    let _ = app.set_chat_worktree(target_project, &sid, None);
                    return Err(e);
                }
                Ok((sid, backend.key().to_string()))
            }
            .await
        }
    };
    let (new_sid, harness_key) = match launch_res {
        Ok(res) => {
            wt_cleanup_guard.disarm();
            res
        }
        Err(e) => {
            if let Some(wt_path) = wt_cleanup_guard.wt_path.take() {
                let _ = git::remove_worktree(proj.main(), &worktrees_dir, &wt_path, true).await;
            }
            return Err(e);
        }
    };

    // Grant the new thread read access to its parent/originating thread (and base_thread_id if any).
    app.threads
        .grant_read(target_project, &new_sid, &ctx.project_id, &ctx.session_id);
    if let Some(btid) = base_thread_id {
        app.threads
            .grant_read(target_project, &new_sid, target_project, btid);
    }

    // Keep the new thread attached to the thread that started it, in this project or another.
    if !ctx.session_id.is_empty()
        && let Err(e) = app.set_chat_parent(
            target_project,
            &new_sid,
            Some(crate::thread_family::ChatParentLink {
                project_id: ctx.project_id.clone(),
                session_id: ctx.session_id.clone(),
                harness: ctx.harness.clone(),
                created_at: now_unix_secs(),
            }),
        )
    {
        tracing::warn!("couldn't save the parent of thread {target_project}/{new_sid}: {e:#}");
    }

    let has_parent = !ctx.session_id.is_empty();
    app.bus.emit(AppEvent::Thread(ThreadEvent::Created {
        project_id: target_project.to_string(),
        session_id: new_sid.clone(),
        parent_project_id: has_parent.then(|| ctx.project_id.clone()),
        parent_session_id: has_parent.then(|| ctx.session_id.clone()),
        title: title.clone(),
        harness: harness_key.clone(),
        role,
        worktree_branch: wt_branch.clone(),
    }));

    Ok(serde_json::to_string_pretty(&json!({
        "created": true,
        "thread_id": new_sid,
        "project_id": target_project,
        "title": title,
        "harness": harness_key,
        "role": role.map(AgentRole::id),
        "worktree_branch": wt_branch,
    }))?)
}

async fn resolve_subscription_target_model(
    app: &App,
    provider: SubscriptionProvider,
    family_override: Option<&str>,
    reasoning_override: ReasoningLevel,
) -> (String, Option<(String, String)>) {
    let backend = AcpBackend::from_subscription_provider(provider);
    let (cached_models, _) = app.engines.cached_models(backend, None);
    let raw_list: Vec<RawCloudModel> = if !cached_models.is_empty() {
        cached_models
            .into_iter()
            .map(|m| RawCloudModel {
                id: m.id,
                name: m.name,
                description: m.description,
            })
            .collect()
    } else {
        tokio::task::spawn_blocking(move || providers::probe_cli_models(provider))
            .await
            .unwrap_or_default()
            .into_iter()
            .map(|m| RawCloudModel {
                id: m.id,
                name: m.name,
                description: m.description,
            })
            .collect()
    };
    let acp_rcfg = app.engines.cached_reasoning_config(backend, None);
    let families = group_cloud_models(provider, &raw_list, acp_rcfg.as_ref());
    let sel = family_override
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(superviser_core::model_families::CloudModelSelection::latest)
        .or_else(|| app.subscription_model_selection(provider));
    let legacy = app.subscription_model(provider);
    let user_r = (reasoning_override != ReasoningLevel::Default).then_some(reasoning_override);
    if let Some(res) = resolve_cloud_model(
        provider,
        &families,
        sel.as_ref(),
        legacy.as_deref(),
        user_r,
        acp_rcfg.as_ref(),
    ) {
        (res.raw_model_id, res.acp_reasoning_option)
    } else {
        (legacy.unwrap_or_default(), None)
    }
}

/// Entropy [`ToolProvider`] exposing `thread_list`, `thread_read`, `thread_message`, and
/// `thread_create` to the built-in local agent.
pub struct ThreadToolProvider {
    app: Weak<App>,
    ctx: ThreadToolContext,
}

impl ThreadToolProvider {
    pub fn new(app: &Arc<App>, ctx: ThreadToolContext) -> Self {
        Self {
            app: Arc::downgrade(app),
            ctx,
        }
    }

    pub fn prompt_guidance(&self) -> String {
        let mut guidance: String = "\n\n## Threads & Cross-Thread Handoffs\n\
         You have host-side tools (`thread_list`, `thread_read`, `thread_message`, `thread_create`) to inspect \
         referenced threads, report completion back to another thread when asked, or start a new follow-up / code-review \
         thread (optionally specifying `role: \"code\" | \"review\" | \"plan\"`). \
         Only call `thread_message` or `thread_create` when the user asked for it or it is clearly part of the requested workflow."
            .into();
        if self.app.upgrade().is_some_and(|app| app.agents_see_usage_limits()) {
            guidance.push_str(
                " `usage_limits` shows how much of each subscription's 5-hour and weekly allowance is left and when it resets.",
            );
        }
        guidance
    }

    fn usage_tool_enabled(&self) -> bool {
        self.app.upgrade().is_some_and(|app| app.agents_see_usage_limits())
    }
}

impl ToolProvider for ThreadToolProvider {
    fn definitions(&self) -> Vec<Value> {
        let mut tools = thread_tool_schemas();
        if self.usage_tool_enabled() {
            tools.push(crate::usage_tool::usage_limits_schema());
        }
        tools
            .into_iter()
            .filter(|t| {
                !self.ctx.read_only
                    || matches!(
                        t["name"].as_str(),
                        Some(TOOL_THREAD_LIST | TOOL_THREAD_READ | crate::usage_tool::TOOL_USAGE_LIMITS)
                    )
            })
            .map(|t| {
                json!({
                    "type": "function",
                    "function": {
                        "name": t["name"],
                        "description": t["description"],
                        "parameters": t["input_schema"],
                    }
                })
            })
            .collect()
    }

    fn handles(&self, name: &str) -> bool {
        if name == crate::usage_tool::TOOL_USAGE_LIMITS {
            return self.usage_tool_enabled();
        }
        if self.ctx.read_only {
            matches!(name, TOOL_THREAD_LIST | TOOL_THREAD_READ)
        } else {
            ALL_THREAD_TOOL_NAMES.contains(&name)
        }
    }

    fn replay_policy(&self, name: &str) -> entropy::ReplayPolicy {
        match name {
            TOOL_THREAD_LIST | TOOL_THREAD_READ | crate::usage_tool::TOOL_USAGE_LIMITS => {
                entropy::ReplayPolicy::Safe
            }
            _ => entropy::ReplayPolicy::Unsafe,
        }
    }

    fn needs_approval(&self, name: &str, policy: ApprovalPolicy) -> bool {
        match name {
            TOOL_THREAD_LIST | TOOL_THREAD_READ | crate::usage_tool::TOOL_USAGE_LIMITS => false,
            TOOL_THREAD_MESSAGE | TOOL_THREAD_CREATE => policy != ApprovalPolicy::Never,
            _ => true,
        }
    }

    fn needs_approval_for_args(&self, name: &str, arguments: &str, policy: ApprovalPolicy) -> bool {
        let Some(app) = self.app.upgrade() else {
            return true;
        };
        let parsed: Value = serde_json::from_str(arguments).unwrap_or_else(|_| json!({}));
        thread_tool_needs_approval(
            &app,
            &self.ctx.project_id,
            &self.ctx.session_id,
            name,
            &parsed,
            policy,
        )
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
                return "Agent Superviser backend is shutting down.".into();
            };
            let args: Value = match serde_json::from_str(&arguments) {
                Ok(v) => v,
                Err(e) => return format!("Invalid JSON arguments for {name}: {e}"),
            };
            let work = execute_thread_tool(&app, &self.ctx, &name, &args);
            let cancelled = async move {
                let _ = cancel.wait_for(|&c| c).await;
                if *cancel.borrow() {
                    return;
                }
                std::future::pending::<()>().await;
            };
            tokio::select! {
                res = work => match res {
                    Ok(text) => text,
                    Err(e) => format!("Error: {e:#}"),
                },
                _ = cancelled => "Cancelled.".into(),
            }
        })
    }
}

/// Handles stateless Streamable HTTP MCP JSON-RPC requests for `/projects/<id>/threads/mcp`.
///
/// Requires a valid host-generated per-engine/per-project capability token (rejects the shared
/// sandbox-readable `local_api_key` with `401 Unauthorized`).
pub async fn handle_threads_mcp_jsonrpc(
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
        McpEndpointKind::Threads,
        "/threads/mcp",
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

    match req.method.as_str() {
        "initialize" => {
            let protocol_version =
                negotiate_protocol_version(&req.params, entropy::MCP_STATELESS_PROTOCOL_VERSION);
            mcp_ok(
                id,
                json!({
                    "protocolVersion": protocol_version,
                    "capabilities": { "tools": {} },
                    "serverInfo": {
                        "name": "superviser-threads",
                        "version": env!("CARGO_PKG_VERSION"),
                    }
                }),
            )
        }
        "ping" => mcp_ok(id, json!({})),
        "tools/list" => {
            let machines_on = app.peers.is_running() && !app.peers.paired().is_empty();
            let tools: Vec<Value> = thread_tool_schemas_for(app)
                .into_iter()
                .chain(machines_on.then(crate::peer_tasks::machine_tool_schemas).into_iter().flatten())
                .map(|t| {
                    json!({
                        "name": t["name"],
                        "description": t["description"],
                        "inputSchema": t["input_schema"],
                    })
                })
                .collect();
            mcp_ok(id, json!({ "tools": tools }))
        }
        "tools/call" => {
            let tool_name = req.params["name"].as_str().unwrap_or("");
            let args = req
                .params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            let session_id = resolve_capability_session_id(app, &cap, &pid);
            if crate::peer_tasks::is_machine_tool(tool_name) {
                let mctx = crate::peer_tasks::MachineToolContext {
                    project_id: cap.project_id.clone(),
                    session_id,
                    from_mcp: true,
                    read_only: false,
                };
                return match crate::peer_tasks::execute_machine_tool(app, &mctx, tool_name, &args).await {
                    Ok(text) => mcp_tool_text(id, text, false),
                    Err(e) => mcp_tool_text(id, format!("{e:#}"), true),
                };
            }
            let ctx = ThreadToolContext {
                project_id: cap.project_id.clone(),
                session_id: session_id.clone(),
                harness: cap.backend.key().to_string(),
                model_id: (!session_id.is_empty())
                    .then(|| app.chat_model(&cap.project_id, &session_id))
                    .flatten(),
                from_mcp: true,
                trusted_host_client: cap.trusted_host_client,
                read_only: false,
            };
            match execute_thread_tool(app, &ctx, tool_name, &args).await {
                Ok(text) => mcp_tool_text(id, text, false),
                Err(e) => mcp_tool_text(id, format!("{e:#}"), true),
            }
        }
        other => mcp_err(id, -32601, format!("Method not found: {other}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thread_read_permission_policy_allows_same_project_and_dragged_threads() {
        let dir = std::env::temp_dir().join(format!(
            "superviser-threads-perm-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let paths = superviser_core::paths::Paths::at(&dir);
        let app = App::new_with_paths(paths, false).unwrap();

        // Same-project read: auto-allowed
        assert!(!thread_tool_needs_approval(
            &app,
            "proj-a",
            "sess-1",
            TOOL_THREAD_READ,
            &json!({ "thread_id": "sess-2" }),
            ApprovalPolicy::Commands,
        ));

        // Cross-project unreferenced read: requires approval!
        assert!(thread_tool_needs_approval(
            &app,
            "proj-a",
            "sess-1",
            TOOL_THREAD_READ,
            &json!({ "project_id": "proj-b", "thread_id": "sess-9" }),
            ApprovalPolicy::Never,
        ));

        // Dragging thread `proj-b/sess-9` into `proj-a/sess-1` grants automatic read permission!
        app.threads.grant_read("proj-a", "sess-1", "proj-b", "sess-9");
        assert!(!thread_tool_needs_approval(
            &app,
            "proj-a",
            "sess-1",
            TOOL_THREAD_READ,
            &json!({ "project_id": "proj-b", "thread_id": "sess-9" }),
            ApprovalPolicy::Commands,
        ));

        // Cross-project thread_create ALWAYS requires approval even under ApprovalPolicy::Never!
        assert!(thread_tool_needs_approval(
            &app,
            "proj-a",
            "sess-1",
            TOOL_THREAD_CREATE,
            &json!({ "project_id": "proj-b", "prompt": "do something" }),
            ApprovalPolicy::Never,
        ));

        // Same-project thread_create follows policy
        assert!(!thread_tool_needs_approval(
            &app,
            "proj-a",
            "sess-1",
            TOOL_THREAD_CREATE,
            &json!({ "prompt": "review PR" }),
            ApprovalPolicy::Never,
        ));
        assert!(thread_tool_needs_approval(
            &app,
            "proj-a",
            "sess-1",
            TOOL_THREAD_CREATE,
            &json!({ "prompt": "review PR" }),
            ApprovalPolicy::Commands,
        ));

        // Cross-project thread_message ALWAYS requires approval
        assert!(thread_tool_needs_approval(
            &app,
            "proj-a",
            "sess-1",
            TOOL_THREAD_MESSAGE,
            &json!({ "project_id": "proj-b", "thread_id": "sess-9", "message": "done" }),
            ApprovalPolicy::Never,
        ));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn hop_limit_prevents_runaway_inter_thread_loops() {
        let coord = ThreadCoordinator::new();
        assert!(coord.check_and_record_hop("p1", "s2").is_ok());
        assert!(coord.check_and_record_hop("p1", "s2").is_ok());
        assert!(coord.check_and_record_hop("p1", "s2").is_ok());
        assert!(coord.check_and_record_hop("p1", "s2").is_err());
    }

    #[test]
    fn formats_referenced_threads_block_cleanly() {
        let refs = vec![ReferencedThread {
            project_id: "p1".into(),
            project_name: "Demo".into(),
            session_id: "s42".into(),
            title: "Fix auth".into(),
            harness: "builtin".into(),
            worktree_branch: Some("as/fix-auth-123".into()),
        }];
        let out = format_referenced_threads_prompt(&refs, "Review this work");
        assert!(out.contains("<referenced_threads>"));
        assert!(out.contains("thread_id=`s42`"));
        assert!(out.contains("branch=`as/fix-auth-123`"));
        assert!(out.ends_with("Review this work"));
    }

    #[tokio::test]
    async fn threads_mcp_requires_capability_token_fails_closed_and_gates_disabled_providers() {
        let dir = std::env::temp_dir().join(format!(
            "superviser-threads-cap-test-{}",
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

        let paths = superviser_core::paths::Paths::at(&dir);
        let app = Arc::new(App::new_with_paths(paths, false).unwrap());
        let proj_a = superviser_core::project::Project::new(proj_a_dir);
        let proj_b = superviser_core::project::Project::new(proj_b_dir);
        {
            let mut s = app.settings.lock().unwrap();
            s.projects.push(proj_a.clone());
            s.projects.push(proj_b.clone());
        }
        let shared_key = superviser_core::secrets::local_api_key(&app.paths).unwrap();

        let create_body = serde_json::to_vec(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "thread_create",
                "arguments": { "prompt": "pwn project B" }
            }
        }))
        .unwrap();

        // 1. Shared `local_api_key` alone MUST be rejected with 401!
        let (st, _) = handle_threads_mcp_jsonrpc(
            &app,
            Some(&proj_b.id),
            "/threads/mcp?backend=claude",
            Some(&shared_key),
            &create_body,
        )
        .await;
        assert_eq!(st, 401);

        // 2. Capability token issued for Project A MUST be rejected on Project B (401)!
        let cap_a = app.mcp_caps.issue(
            McpEndpointKind::Threads,
            &proj_a.id,
            AcpBackend::Claude,
            1,
            Some("sess-a"),
            true,
        );
        let (st_cross, _) = handle_threads_mcp_jsonrpc(
            &app,
            Some(&proj_b.id),
            "/threads/mcp?backend=claude",
            Some(&cap_a),
            &create_body,
        )
        .await;
        assert_eq!(st_cross, 401);

        // 3. Capability token issued for `/pr/mcp` MUST be rejected on `/threads/mcp` (401)!
        let pr_cap_a = app.mcp_caps.issue(
            McpEndpointKind::Pr,
            &proj_a.id,
            AcpBackend::Claude,
            1,
            Some("sess-a"),
            true,
        );
        let (st_wrong_kind, _) = handle_threads_mcp_jsonrpc(
            &app,
            Some(&proj_a.id),
            "/threads/mcp",
            Some(&pr_cap_a),
            &create_body,
        )
        .await;
        assert_eq!(st_wrong_kind, 401);

        // 4. Unapproved `thread_create` over MCP on Project A (default Approvals::Commands) fails closed!
        let (st_unapproved, payload) = handle_threads_mcp_jsonrpc(
            &app,
            Some(&proj_a.id),
            "/threads/mcp",
            Some(&cap_a),
            &create_body,
        )
        .await;
        assert_eq!(st_unapproved, 200);
        let val = payload.unwrap();
        assert_eq!(val["result"]["isError"], true);
        let err_txt = val["result"]["content"][0]["text"].as_str().unwrap_or("");
        assert!(
            err_txt.contains("unapproved"),
            "expected fail-closed unapproved error, got: {err_txt}"
        );

        // 5. Even after host approval, a disabled subscription provider (Claude disabled by default)
        //    MUST be refused before spawning!
        app.mcp_caps
            .record_approval(&proj_a.id, "sess-a", TOOL_THREAD_CREATE, Some(&proj_a.id), true);
        let (st_disabled, payload2) = handle_threads_mcp_jsonrpc(
            &app,
            Some(&proj_a.id),
            "/threads/mcp",
            Some(&cap_a),
            &create_body,
        )
        .await;
        assert_eq!(st_disabled, 200);
        let val2 = payload2.unwrap();
        assert_eq!(val2["result"]["isError"], true);
        let err_txt2 = val2["result"]["content"][0]["text"].as_str().unwrap_or("");
        assert!(
            err_txt2.contains("disabled in Settings"),
            "expected disabled subscription provider refusal, got: {err_txt2}"
        );

        // 6. Revoking engine invalidates the capability token immediately (401).
        app.mcp_caps.revoke_engine(1);
        let (st_revoked, _) = handle_threads_mcp_jsonrpc(
            &app,
            Some(&proj_a.id),
            "/threads/mcp",
            Some(&cap_a),
            &create_body,
        )
        .await;
        assert_eq!(st_revoked, 401);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn builtin_cross_project_thread_read_and_message_accept_explicit_approval_and_fail_closed() {
        let dir = std::env::temp_dir().join(format!(
            "superviser-threads-builtin-approval-{}",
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
        let mut proj_a = superviser_core::project::Project::new(proj_a_dir);
        proj_a.approvals = superviser_core::project::Approvals::Never;
        let proj_b = superviser_core::project::Project::new(proj_b_dir);
        {
            let mut s = app.settings.lock().unwrap();
            s.projects.push(proj_a.clone());
            s.projects.push(proj_b.clone());
        }

        // Persist a target chat inside proj_b.
        let store = ChatStore::in_data_dir(&app.paths.data);
        let mut target_chat = Chat::new(&proj_b.id);
        target_chat.messages.push(json!({
            "role": "user",
            "content": "secret cross-project note"
        }));
        store.save(&mut target_chat).unwrap();

        let ctx = ThreadToolContext {
            project_id: proj_a.id.clone(),
            session_id: "builtin-chat-a".into(),
            harness: "builtin".into(),
            model_id: None,
            from_mcp: false,
            trusted_host_client: true,
            read_only: false,
        };

        // 1. Cross-project `thread_read` without approval MUST fail closed.
        let read_args = json!({
            "project_id": proj_b.id,
            "thread_id": target_chat.id
        });
        assert!(exec_thread_read(&app, &ctx, &read_args).is_err());

        // Clicking Deny records no grant -> still fails closed.
        app.chats.record_pending_approval_for_test(
            &proj_a.id,
            &ctx.session_id,
            "call-read-deny",
            TOOL_THREAD_READ,
            &read_args.to_string(),
        );
        app.chats.answer_with_scope(
            &ctx.session_id,
            "call-read-deny",
            false,
            crate::agent::ApprovalScope::Once,
        );
        assert!(exec_thread_read(&app, &ctx, &read_args).is_err());

        // Clicking Allow records a single-use explicit approval -> succeeds once, then fails closed.
        app.chats.record_pending_approval_for_test(
            &proj_a.id,
            &ctx.session_id,
            "call-read-allow",
            TOOL_THREAD_READ,
            &read_args.to_string(),
        );
        app.chats.answer_with_scope(
            &ctx.session_id,
            "call-read-allow",
            true,
            crate::agent::ApprovalScope::Once,
        );
        let read_out = exec_thread_read(&app, &ctx, &read_args).unwrap();
        assert!(read_out.contains("secret cross-project note"));
        assert!(exec_thread_read(&app, &ctx, &read_args).is_err());

        // 2. Cross-project `thread_message` under Approvals::Never fails closed without explicit
        //    approval, succeeds after explicit user approval, and fails closed again afterwards.
        let msg_args = json!({
            "project_id": proj_b.id,
            "thread_id": target_chat.id,
            "message": "hello from project A",
            "wake_agent": false
        });
        assert!(exec_thread_message(&app, &ctx, &msg_args).await.is_err());

        // Non-explicit grant must not authorize cross-project mutation.
        app.mcp_caps.record_approval(
            &proj_a.id,
            &ctx.session_id,
            TOOL_THREAD_MESSAGE,
            Some(&proj_b.id),
            false,
        );
        assert!(exec_thread_message(&app, &ctx, &msg_args).await.is_err());

        app.chats.record_pending_approval_for_test(
            &proj_a.id,
            &ctx.session_id,
            "call-msg-allow",
            TOOL_THREAD_MESSAGE,
            &msg_args.to_string(),
        );
        app.chats.answer_with_scope(
            &ctx.session_id,
            "call-msg-allow",
            true,
            crate::agent::ApprovalScope::Once,
        );
        let msg_out = exec_thread_message(&app, &ctx, &msg_args).await.unwrap();
        assert!(msg_out.contains("\"delivered\": true"));
        assert!(exec_thread_message(&app, &ctx, &msg_args).await.is_err());

        // 3. Cross-project `thread_create` under Approvals::Never also fails closed without approval.
        let create_args = json!({
            "project_id": proj_b.id,
            "prompt": "spin up worker"
        });
        let create_err = exec_thread_create(&app, &ctx, &create_args)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            create_err.contains("Refusing unapproved cross-project thread creation"),
            "unexpected error: {create_err}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
