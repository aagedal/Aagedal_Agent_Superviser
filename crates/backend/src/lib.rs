//! Shared UI-agnostic application runtime for Agent Superviser.
//!
//! Drives `App`, `Engines` (OpenCode ACP), `Chats` (Entropy built-in agent), downloads,
//! model servers, guard proxy, and file-opening security rules through [`events::EventBus`].

pub mod acp;
pub mod agent;
pub mod app_update_bg;
pub mod attachments;
pub mod automations;
pub mod broadcast;
pub mod checkpoints;
pub mod docs;
pub mod doctor;
pub mod events;
pub mod explain;
pub mod feeds;
pub mod files;
pub mod git;
pub mod host_build;
pub mod knowledge;
pub mod mcp_rpc;
pub mod memory;
pub mod memory_watch;
pub mod notify;
pub mod omni_duplex;
pub mod paused_downloads;
pub mod peer_tasks;
pub mod peer_updates;
pub mod peers;
pub mod pr_watch;
pub mod project_apps;
pub mod skills;
pub mod speech;
pub mod state;
pub mod subagents;
pub mod t3_import;
pub mod thread_family;
pub mod threads;
pub mod tool_output_retention;
pub mod turn_stats;
pub mod usage_history;
pub mod usage_limit;
pub mod usage_tool;
pub mod voice;

pub use acp::{AcpBackend, AcpModelOption};
pub use agent::{
    ApprovalScope, FreshReviewResult, GlobalMcpServerEntry, PendingUserQuestionRequest,
    PromptContextBreakdown, TurnOptions, TurnSecret, import_global_mcp_servers,
    list_global_mcp_servers, parse_mcp_args_line, remove_global_mcp_server,
    set_global_mcp_server_enabled, upsert_global_mcp_server, validate_mcp_server_name,
    validate_secret_env_name,
};
pub use doctor::{AuditFinding, AuditSeverity, AuditSourceSummary, DoctorReport};
pub use attachments::ImageAttachment;
pub use automations::{
    AutomationCreator, AutomationEngine, AutomationManager, AutomationRecord, AutomationRunRecord,
    AutomationSchedule, AutomationStatus, AutomationThreadMode, AutomationToolContext,
    AutomationToolProvider, CreateAutomationRequest, InFlightAutomationRun,
    UpdateAutomationRequest,
};
pub use checkpoints::{CheckpointStore, TurnCheckpoint};
pub use docs::{
    DocsToolProvider, ProjectDocumentSummary, ProjectPresentationSummary,
    TOOL_CREATE_PRESENTATION, TOOL_UPDATE_PRESENTATION,
    delete_project_presentation, delete_project_presentation_for_project,
    export_project_presentation_pdf, export_project_presentation_pdf_for_project,
    export_project_presentation_pdf_from_deck,
    export_project_presentation_pdf_from_deck_for_project, list_project_documents,
    list_project_documents_for_project, list_project_presentations,
    list_project_presentations_for_project,
};
pub use feeds::{
    FeedEntry, FeedHeadline, FeedsManager, FeedsSettings, FeedsToolProvider, TOOL_GET_WEATHER,
    TOOL_NEWS_HEADLINES, default_feeds,
};
pub use events::{
    AcpEvent, AppEvent, ChatEvent, DownloadEvent, EventBus, EventMask, UserQuestionItem,
    VoiceAssistantEvent,
};
pub use knowledge::{
    CitationStore, KnowledgeCitation, KnowledgeManager, KnowledgeOpenTarget, KnowledgeToolProvider,
    TurnCitations,
};
pub use omni_duplex::{OmniDuplexManager, clean_omni_duplex_output, extract_omni_sse_token};
pub use pr_watch::{
    PrFailureAction, PrFixTarget, PrSuccessAction, PrToolContext, PrWatchEvent, PrWatchHarness,
    PrWatchPolicy, PrWatchRecord, PrWatchStatus, PrWatchToolProvider, PrWatcher, StartWatchRequest,
};
pub use project_apps::{
    APPS_REL_DIR, CreateProjectAppRequest, ProjectApp, ProjectAppEvent, ProjectAppManifest,
    ProjectAppStateSnapshot, ProjectAppStateSource, ProjectAppToolProvider, TOOL_PROJECT_APP_CREATE,
    TOOL_PROJECT_APP_LIST, TOOL_PROJECT_APP_STATE_READ, TOOL_PROJECT_APP_STATE_WRITE,
    create_project_app, delete_project_app, extract_app_slug_from_rel_path, get_project_app,
    list_project_apps, read_project_app_state, read_project_app_state_with_rev, slugify_app_name,
    validate_app_slug, validate_json_against_schema, write_project_app_state,
    write_project_app_state_checked,
};
pub use speech::{
    ActiveMeetingSnapshot, DictationDraftOutcome, MeetingDetail, MeetingFileSummary,
    MeetingSearchHit, MeetingSearchSnippet, MeetingSummaryTemplate, ParsedTranscriptLine,
    ProjectAudioFile, SpeechManager, SpeechSettings, SpeechToolProvider,
    TOOL_READ_MEETING_TRANSCRIPT, TOOL_SEARCH_MEETINGS, TOOL_TRANSCRIBE_AUDIO, VocabularyBundle,
    VocabularyScope, delete_project_meeting, edit_meeting_segment, list_project_audio_files,
    list_project_meetings, read_meeting_detail, rename_meeting_speaker, save_meeting_summary,
    search_project_meetings, update_meeting_metadata,
};
pub use state::{
    AcpReasoningConfig, App, AppMode, ChatWorktree, CloudModelFamily, CloudModelSelection,
    CloudModelVersion, CompanionAddons, ContainerInstallStatus, DEFAULT_GUARD_PORT,
    GuardProbeResult, GuardTotals,
    ImageResizePolicy, InstalledCompanions, JUDGE_DOWNLOAD, JUDGE_NAME, JudgeStatus, LoadState,
    LoadedModel,
    ModelPerfStats, ModelRunConfig, RawCloudModel, ReasoningLevel, ResolvedCloudModel, Room,
    ServerStatus, Settings,
    StalePinWarning, StartupModelPolicy, WindowFrame, WindowFrameState, WorktreeCleanupReport,
    WorktreeMode,
    WorktreeStorageSummary, group_cloud_models,
    is_model_unavailable_error, recommended_default_reasoning, resolve_cloud_model,
    selection_from_legacy_raw_id,
};
pub use subagents::{SubagentFollowUp, SubagentRecord, SubagentState, SubagentStep};
pub use voice::{
    Stage1Gate, VoiceGateContext, VoiceGateDecision, VoiceQuickAction, classify_voice_utterance,
    evaluate_stage1,
};
pub use threads::{
    AgentRole, AgentRoleEngine, AgentRoleTarget, AgentRolesConfig, ReferencedThread,
    ThreadCoordinator, ThreadEvent, ThreadToolContext, ThreadToolProvider,
    format_referenced_threads_prompt,
};
pub use t3_import::{
    T3ImportOptions, T3ImportPreview, T3ImportReport, default_t3_userdata_dir,
    import_from_t3_code, inspect_t3_userdata,
};
pub use usage_history::{
    DailyModelUsage, DailyUsage, ExternalUsageBucket, ImportedUsageSummary, ModelUsageTotal,
    UsageHistoryStore, UsagePeriod, UsageSummary, estimate_cloud_savings_usd,
};
pub use usage_limit::{LimitPause, LimitPauseEvent, LimitResetAction, LimitWindow};
pub use superviser_core::hardware::{ThermalLevel, ThermalMode, ThermalStatus};
pub use entropy::{
    AgentScope, Chat, ChatSearchHit, ChatStore, ChatSummary, Compaction, CustomAgent, EditMode,
    GOAL_MAX_STEPS, HandoffResult, PromptBreakdown, RateLimitSnapshot, ReconcileReport,
    RuntimeProfile, RuntimeTier, TaskItem, TaskStatus, TextVerbosity, ToolCategory, ToolId,
    ToolPreset, ToolSet, ToolSetConfig, TurnMetrics, WebSearchConfig, WebSearchProviderKind,
};
