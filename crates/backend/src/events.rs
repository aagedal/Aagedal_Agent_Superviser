//! UI-agnostic event bus bridging Tokio background tasks to GPUI views and tray controllers.
//!
//! Uses unbounded per-subscriber channels rather than a fixed-capacity broadcast ring so
//! bursts such as OpenCode ACP `session/load` replays never drop updates or permission asks.

use std::sync::{Arc, Mutex};

use serde::Serialize;
use serde_json::Value;
use superviser_guard::CallEvent;
use tokio::sync::mpsc;

use crate::pr_watch::PrWatchEvent;
use crate::state::{AppMode, ServerStatus};
use crate::subagents::SubagentRecord;

/// What a chat window hears from an ACP harness (local OpenCode or an external subscription harness).
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AcpEvent {
    /// A `session/update` from the ACP server, as it sent it.
    Update { project: String, session: String, update: Value },
    /// The ACP harness asks before a call; answer with `Engine::answer`.
    Permission { project: String, session: String, request: String, tool_call: Value, options: Value },
    /// Agent Superviser's guard blocked an ACP tool call before it could run.
    GuardBlocked { project: String, session: String, tool_call_id: String, notice: String },
    /// Available subscription models reported by an external ACP harness (e.g. Antigravity, Claude, Codex, OpenCode Go).
    ModelsUpdated {
        backend: crate::acp::AcpBackend,
        project: String,
        models: Vec<crate::acp::AcpModelOption>,
        current: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reasoning_config: Option<superviser_core::model_families::AcpReasoningConfig>,
    },
    /// Token and prompt-cache usage reported by an ACP harness (e.g. `session/prompt` result).
    Usage {
        project: String,
        session: String,
        used: Option<u64>,
        size: Option<u64>,
        prompt: Option<u64>,
        cached: Option<u64>,
        cache_write: Option<u64>,
    },
    /// A prompt started or ended.
    State { project: String, session: String, busy: bool, stop_reason: Option<String>, error: Option<String> },
    /// The ACP harness is starting slowly for the project: why.
    Starting { project: String, text: String },
}

/// A single structured multiple-choice clarification question emitted by the `ask_user` tool.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
pub struct UserQuestionItem {
    pub question: String,
    pub options: Vec<String>,
    #[serde(default)]
    pub multi_select: bool,
}

/// What a chat window hears from the built-in harness.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ChatEvent {
    /// A message was added to the chat.
    Message { chat: String, message: Value },
    /// The reply so far.
    Delta { chat: String, content: String, reasoning: String },
    /// Live stdout/stderr chunk from a running tool (such as `bash`).
    ToolOutput { chat: String, call: String, chunk: String },
    /// A call waits for the user's yes or no.
    Approval { chat: String, call: String, name: String, arguments: String },
    /// Structured interactive multiple-choice question card waiting for user selection.
    UserQuestion {
        chat: String,
        request_id: String,
        questions: Vec<UserQuestionItem>,
    },
    /// A pending `ask_user` question was answered or cleared (keeps multiple windows in sync).
    UserQuestionResolved {
        chat: String,
        request_id: String,
    },
    /// Live context window usage (tokens used out of model context size, plus KV/prompt cache telemetry).
    Usage {
        chat: String,
        used: u64,
        size: u64,
        #[serde(default)]
        prompt: u64,
        #[serde(default)]
        completion: u64,
        #[serde(default)]
        cached: u64,
        #[serde(default)]
        cache_write: u64,
        #[serde(default)]
        estimated: bool,
    },
    /// Per-turn latency, throughput, token, and estimated USD cost telemetry.
    Metrics { chat: String, metrics: entropy::TurnMetrics },
    /// A finished turn's metrics were saved with the chat for the reply at `msg_index`.
    TurnStats { chat: String, msg_index: usize, metrics: entropy::TurnMetrics },
    /// Informational status notice (e.g. automatic context compaction).
    Notice { chat: String, text: String },
    /// Shared task checklist updated by Entropy's `tasks` tool.
    Tasks { chat: String, tasks: Vec<entropy::TaskItem> },
    /// Active autonomous `/goal` objective updated or cleared.
    Goal { chat: String, goal: Option<String> },
    /// Deterministic offline knowledge sources recorded for the assistant turn that just ended.
    Sources { chat: String, citations: crate::knowledge::TurnCitations },
    /// The turn started or ended (with what went wrong, if something did).
    State { chat: String, busy: bool, error: Option<String> },
}

/// Progress or completion of a model or judge download.
#[derive(Debug, Clone, Serialize)]
pub struct DownloadEvent {
    pub id: String,
    /// What's downloading, and the memory it takes while running: a window opened
    /// mid-download learns them from active downloads or the next event.
    pub name: String,
    pub needs: Option<u64>,
    pub done: u64,
    pub total: u64,
    pub finished: bool,
    pub error: Option<String>,
    /// Paused by the user: partial files are kept and Resume continues where it stopped.
    pub paused: bool,
}

/// Live hands-free Voice Live assistant events emitted by `SpeechManager`.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum VoiceAssistantEvent {
    /// Voice Live is still preparing; `stage` is a short human-readable progress label
    /// (e.g. "Loading speech model…", "Warming up…") shown in the composer banner.
    Starting { stage: String },
    /// Voice Live listening started or stopped.
    StateChanged { active: bool },
    /// Partial in-progress transcript being buffered while waiting for the speaker to finish.
    Partial { text: String },
    /// A completed spoken utterance transcribed locally from the live microphone stream.
    Utterance { text: String, duration_secs: f32 },
    /// A text/action response emitted natively by the Phase 2 MiniCPM-o full-duplex engine.
    OmniResponse { text: String },
    /// A non-fatal microphone or speech-model error while Voice Live was running.
    Error { message: String },
}

/// Every event emitted by the shared backend runtime.
#[derive(Debug, Clone)]
pub enum AppEvent {
    Status(ServerStatus),
    /// Intermediate model-loading progress update (doesn't require rebuilding the macOS tray menu).
    LoadProgress { model: String, name: String, progress: f32, stage: String },
    GuardCall(CallEvent),
    ProxyStats,
    Discovery,
    Projects,
    Providers,
    Judge,
    Reasoning,
    /// Offline Kiwix knowledge libraries, settings, or update status changed.
    Knowledge,
    /// Speech models, settings, or live meeting recording/transcript state changed.
    Speech,
    /// Hands-free Voice Live assistant state or transcribed utterance.
    VoiceAssistant(VoiceAssistantEvent),
    /// Project documents or presentation decks changed.
    Docs,
    Mode(AppMode),
    Download(DownloadEvent),
    Acp(AcpEvent),
    Chat(ChatEvent),
    Subagent(Box<SubagentRecord>),
    PrWatch(PrWatchEvent),
    Thread(crate::threads::ThreadEvent),
    /// Scheduled automations were created, updated, deleted, or ran.
    Automations,
    /// Sandboxed interactive Project Apps or their shared JSON state changed.
    ProjectApp(crate::project_apps::ProjectAppEvent),
    /// App self-update check, download progress, or staged install status changed.
    AppUpdate,
    /// A subscription thread was paused by a usage limit, its pause changed, or it resumed.
    LimitPause(crate::usage_limit::LimitPauseEvent),
    /// Paired or discovered machines, their models or pairing state changed.
    Peers,
}

/// Bitmask of [`AppEvent`] categories for filtered [`EventBus`] subscriptions.
///
/// Prevents non-chat subscribers (tray, Settings, Setup, model-load waiters) from waking
/// on high-frequency streaming `ChatEvent::Delta` / `AcpEvent::Update` traffic.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EventMask(u32);

impl EventMask {
    pub const STATUS: Self = Self(1 << 0);
    pub const LOAD_PROGRESS: Self = Self(1 << 1);
    pub const GUARD: Self = Self(1 << 2);
    pub const PROXY_STATS: Self = Self(1 << 3);
    pub const DISCOVERY: Self = Self(1 << 4);
    pub const PROJECTS: Self = Self(1 << 5);
    pub const PROVIDERS: Self = Self(1 << 6);
    pub const JUDGE: Self = Self(1 << 7);
    pub const REASONING: Self = Self(1 << 8);
    pub const KNOWLEDGE: Self = Self(1 << 9);
    pub const SPEECH: Self = Self(1 << 10);
    pub const DOCS: Self = Self(1 << 11);
    pub const MODE: Self = Self(1 << 12);
    pub const DOWNLOAD: Self = Self(1 << 13);
    pub const ACP: Self = Self(1 << 14);
    pub const CHAT: Self = Self(1 << 15);
    pub const SUBAGENT: Self = Self(1 << 16);
    pub const PR_WATCH: Self = Self(1 << 17);
    pub const THREAD: Self = Self(1 << 18);
    pub const AUTOMATIONS: Self = Self(1 << 19);
    pub const APP_UPDATE: Self = Self(1 << 20);
    pub const PROJECT_APPS: Self = Self(1 << 21);
    pub const LIMIT_PAUSE: Self = Self(1 << 22);
    pub const PEERS: Self = Self(1 << 23);
    pub const ALL: Self = Self(u32::MAX);

    #[inline]
    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }

    #[inline]
    pub const fn intersects(self, other: Self) -> bool {
        (self.0 & other.0) != 0
    }

    #[inline]
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
}

impl std::ops::BitOr for EventMask {
    type Output = Self;

    #[inline]
    fn bitor(self, rhs: Self) -> Self::Output {
        Self(self.0 | rhs.0)
    }
}

impl AppEvent {
    /// Returns the single-bit [`EventMask`] category for this event.
    #[inline]
    pub const fn mask(&self) -> EventMask {
        match self {
            Self::Status(_) => EventMask::STATUS,
            Self::LoadProgress { .. } => EventMask::LOAD_PROGRESS,
            Self::GuardCall(_) => EventMask::GUARD,
            Self::ProxyStats => EventMask::PROXY_STATS,
            Self::Discovery => EventMask::DISCOVERY,
            Self::Projects => EventMask::PROJECTS,
            Self::Providers => EventMask::PROVIDERS,
            Self::Judge => EventMask::JUDGE,
            Self::Reasoning => EventMask::REASONING,
            Self::Knowledge => EventMask::KNOWLEDGE,
            Self::Speech | Self::VoiceAssistant(_) => EventMask::SPEECH,
            Self::Docs => EventMask::DOCS,
            Self::Mode(_) => EventMask::MODE,
            Self::Download(_) => EventMask::DOWNLOAD,
            Self::Acp(_) => EventMask::ACP,
            Self::Chat(_) => EventMask::CHAT,
            Self::Subagent(_) => EventMask::SUBAGENT,
            Self::PrWatch(_) => EventMask::PR_WATCH,
            Self::Thread(_) => EventMask::THREAD,
            Self::Automations => EventMask::AUTOMATIONS,
            Self::ProjectApp(_) => EventMask::PROJECT_APPS,
            Self::AppUpdate => EventMask::APP_UPDATE,
            Self::LimitPause(_) => EventMask::LIMIT_PAUSE,
            Self::Peers => EventMask::PEERS,
        }
    }
}

type EventSubscriber = (EventMask, mpsc::UnboundedSender<Arc<AppEvent>>);

/// Lossless fan-out event bus backed by per-subscriber unbounded mpsc channels.
///
/// Events are wrapped once in [`Arc`] so fan-out across windows and background tasks
/// avoids deep-cloning high-frequency streaming payloads.
#[derive(Clone, Default)]
pub struct EventBus {
    subscribers: Arc<Mutex<Vec<EventSubscriber>>>,
}

impl EventBus {
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns a receiver for all future events. Dropping the receiver unsubscribes it automatically.
    pub fn subscribe(&self) -> mpsc::UnboundedReceiver<Arc<AppEvent>> {
        self.subscribe_filtered(EventMask::ALL)
    }

    /// Returns a receiver for future events matching `mask`. Dropping the receiver unsubscribes automatically.
    pub fn subscribe_filtered(&self, mask: EventMask) -> mpsc::UnboundedReceiver<Arc<AppEvent>> {
        let (tx, rx) = mpsc::unbounded_channel();
        self.subscribers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((mask, tx));
        rx
    }

    /// Delivers `event` to every live subscriber whose mask matches, pruning dropped ones.
    pub fn emit(&self, event: AppEvent) {
        let mask = event.mask();
        let shared = Arc::new(event);
        let mut subs = self.subscribers.lock().unwrap_or_else(|e| e.into_inner());
        subs.retain(|(sub_mask, tx)| {
            if tx.is_closed() {
                return false;
            }
            if sub_mask.intersects(mask) {
                tx.send(Arc::clone(&shared)).is_ok()
            } else {
                true
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bus_fans_out_and_prunes_closed_subscribers() {
        let bus = EventBus::new();
        let mut rx1 = bus.subscribe();
        let rx2 = bus.subscribe();
        drop(rx2);

        bus.emit(AppEvent::Discovery);
        bus.emit(AppEvent::Projects);

        assert!(matches!(rx1.try_recv().as_deref(), Ok(AppEvent::Discovery)));
        assert!(matches!(rx1.try_recv().as_deref(), Ok(AppEvent::Projects)));
        assert_eq!(bus.subscribers.lock().unwrap_or_else(|e| e.into_inner()).len(), 1);
    }

    #[test]
    fn bus_filters_events_by_mask_without_dropping_subscriber() {
        let bus = EventBus::new();
        let mut status_rx = bus.subscribe_filtered(EventMask::DISCOVERY | EventMask::PROJECTS);
        let mut all_rx = bus.subscribe();

        bus.emit(AppEvent::ProxyStats);
        bus.emit(AppEvent::Discovery);
        bus.emit(AppEvent::Docs);
        bus.emit(AppEvent::Projects);

        assert!(matches!(status_rx.try_recv().as_deref(), Ok(AppEvent::Discovery)));
        assert!(matches!(status_rx.try_recv().as_deref(), Ok(AppEvent::Projects)));
        assert!(status_rx.try_recv().is_err());

        assert!(matches!(all_rx.try_recv().as_deref(), Ok(AppEvent::ProxyStats)));
        assert!(matches!(all_rx.try_recv().as_deref(), Ok(AppEvent::Discovery)));
        assert!(matches!(all_rx.try_recv().as_deref(), Ok(AppEvent::Docs)));
        assert!(matches!(all_rx.try_recv().as_deref(), Ok(AppEvent::Projects)));
        assert_eq!(bus.subscribers.lock().unwrap_or_else(|e| e.into_inner()).len(), 2);
    }
}
