//! Shared UI-agnostic application runtime for Agent Superviser.
//!
//! Drives `App`, `Engines` (OpenCode ACP), `Chats` (Entropy built-in agent), downloads,
//! model servers, guard proxy, and file-opening security rules through [`events::EventBus`].

pub mod acp;
pub mod agent;
pub mod attachments;
pub mod checkpoints;
pub mod events;
pub mod explain;
pub mod files;
pub mod git;
pub mod knowledge;
pub mod notify;
pub mod pr_watch;
pub mod skills;
pub mod state;
pub mod subagents;

pub use acp::{AcpBackend, AcpModelOption};
pub use agent::{ApprovalScope, TurnOptions};
pub use attachments::ImageAttachment;
pub use checkpoints::{CheckpointStore, TurnCheckpoint};
pub use events::{AcpEvent, AppEvent, ChatEvent, DownloadEvent, EventBus};
pub use knowledge::{
    CitationStore, KnowledgeCitation, KnowledgeManager, KnowledgeOpenTarget, KnowledgeToolProvider,
    TurnCitations,
};
pub use pr_watch::{
    PrFailureAction, PrFixTarget, PrSuccessAction, PrToolContext, PrWatchEvent, PrWatchHarness,
    PrWatchPolicy, PrWatchRecord, PrWatchStatus, PrWatchToolProvider, PrWatcher, StartWatchRequest,
};
pub use state::{
    App, AppMode, ChatWorktree, CompanionAddons, DEFAULT_GUARD_PORT, GuardProbeResult, GuardTotals,
    InstalledCompanions, JUDGE_DOWNLOAD, JUDGE_NAME, JudgeStatus, LoadState, LoadedModel,
    ReasoningLevel, Room, ServerStatus, Settings, StartupModelPolicy,
};
pub use subagents::{SubagentFollowUp, SubagentRecord, SubagentState, SubagentStep};
pub use entropy::{
    Chat, ChatSearchHit, ChatStore, ChatSummary, Compaction, ReconcileReport, RuntimeProfile,
    RuntimeTier, TaskItem, TaskStatus, TurnMetrics, WebSearchConfig, WebSearchProviderKind,
};
