//! Native GPUI Chat window wired end-to-end to `superviser-backend`:
//! - OpenCode ACP (`opencode acp`) when available, with automatic fallback to the built-in agent
//! - Real session list, replay, archiving, deletion, and per-chat model persistence
//! - Live streaming Markdown (`TextView::markdown`), collapsible Thinking & Tool call cards,
//!   +/- diffs, real Allow/Allow-for-chat/Deny permission prompts, and Guard block notices
//! - Automatic model loading & room-check confirmation before sending, plus context-usage warning

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::chart::PieChart;
use gpui_kit::component::input::{Input, InputEvent, InputState, Textarea, TextareaState};
use gpui_kit::component::plot::shape::{Arc as PlotArc, ArcData};
use gpui_kit::component::popover::Popover;
use gpui_kit::component::scroll::ScrollableElement;
use gpui_kit::component::tag::Tag;
use gpui_kit::component::text::TextView;
use gpui_kit::component::theme::{ActiveTheme, ThemeMode};
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{Disableable, Icon, Selectable, Sizable, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    Anchor, App, AppContext, Bounds, ClipboardEntry, ClipboardItem, Context, Div, Entity,
    ExternalPaths, FocusHandle, Focusable, Hsla, Image, ImageFormat, InteractiveElement,
    IntoElement, KeyDownEvent, ModifiersChangedEvent, MouseButton, ObjectFit, ParentElement,
    PathPromptOptions, Pixels, Render, ScrollHandle, SharedString, Stateful,
    StatefulInteractiveElement, Styled, StyledImage, Subscription, Window, canvas, div, hsla, img,
    point, px, rgb,
};
use serde_json::Value;
use superviser_backend::attachments::{self, ImageAttachment, MAX_IMAGES_PER_MESSAGE};
use superviser_backend::explain::{self, TokenKind};
use superviser_backend::files;
use superviser_backend::git::{self, CiSummary, DiffReport, GitStatus, PrCheckState, PrMergeMethod};
use superviser_backend::skills::{self, Skill, SkillScope};
use superviser_backend::subagents::{self, SubagentRecord, SubagentState};
use superviser_backend::{
    AcpBackend, AcpEvent, AcpModelOption, AcpReasoningConfig, AppEvent, ApprovalScope,
    ChatEvent, ChatSearchHit, ChatWorktree, CloudModelFamily, CloudModelSelection, CustomAgent,
    EditMode, GOAL_MAX_STEPS, JudgeStatus, LoadState, PrFailureAction, PrFixTarget,
    PrSuccessAction, PrWatchEvent, PrWatchHarness, PrWatchPolicy, PrWatchRecord, PrWatchStatus,
    PrWatcher, PromptContextBreakdown, RawCloudModel, ReasoningLevel, ReferencedThread,
    ResolvedCloudModel, StalePinWarning, StartWatchRequest, TaskItem, TaskStatus, ThreadEvent,
    ToolId, ToolPreset, ToolSet, TurnMetrics, TurnOptions, WebSearchConfig, WebSearchProviderKind,
    WorktreeMode,
    format_referenced_threads_prompt, group_cloud_models, is_model_unavailable_error,
    resolve_cloud_model,
};
use superviser_core::project::{Approvals, Project, ProjectJudge};
use superviser_core::providers::{
    self, AuthState as ProviderAuthState, ProviderProbe, ProviderUsageLimits, SubscriptionProvider,
};
use superviser_core::sandbox::{self, Isolation, Network};
use entropy::Chat;

use crate::backend::{Backend, MutexExt};
use crate::settings::{ProjectEditorTab, SettingsTab};
use crate::theme::palette;
use crate::windows::{
    choose_folder, open_folder_in_file_manager, open_project_settings, open_settings,
    open_settings_subscriptions,
};
use crate::{
    AddProject, ArchiveActiveChat, AttachImage, ConfirmVoiceUtterance, CopyLastReply, Dismiss, FocusChatSearch,
    FocusComposer, FocusModelPicker, FocusProjectPicker, FocusReasoningPicker, JumpToThread1,
    JumpToThread2, JumpToThread3, JumpToThread4, JumpToThread5, JumpToThread6, JumpToThread7,
    JumpToThread8, JumpToThread9, NewChat, NewChatInCurrentProject, NextChat, OpenCommandPalette,
    PrevChat, RenameActiveChat, StopGeneration, ToggleDeskDrawer, ToggleDictation,
    ToggleFilesViewer, ToggleGitCommit, ToggleInfoPanel, ToggleShortcutsHelp, ToggleSidebar,
    ToggleSplitThread, ToggleTerminal, ToggleVoiceLive,
};


mod alerts;
mod ask_user_card;
mod command_palette;
mod composer_ux;
mod diff_review;
mod doc_preview;
mod effort_step;
mod file_viewer;
mod html_preview;
mod split_pane;
mod terminal_drawer;
pub use terminal_drawer::terminate_all_active_terminal_trees;
mod context_popovers;
mod desk_drawer;
mod events;
mod git_modals;
mod helpers;
mod info_panel;
mod input;
mod limit_pause_ui;
mod messages;
mod minimap;
mod path_fallback;
mod presenter;
mod prompt_link_ui;
mod queue_reorder;
mod session;
mod side_chat;
mod sidebar_list;
mod skill_expand;
mod skills_panel;
mod subagents_panel;
mod turn_folding;
mod thread_family_ui;
mod thread_group_style;
mod turn_stats;
mod types;
mod ux_enhancements;
mod visuals;
mod voice_live;
mod weather_card;
mod workspace;

use helpers::*;
pub(crate) use helpers::{project_badge_colors, project_monogram};
use types::*;

struct PartitionedSidebarSessions {
    pinned: SessionTree,
    active: SessionTree,
    working: SessionTree,
    snoozed: SessionTree,
    archived: SessionTree,
    group_by_project: bool,
    search_empty: bool,
}

type ProjectFileProbeKey = (String, Option<String>, String);
type MentionedFilesProbeKey = (String, Option<String>, usize);
type MentionedFilesProbeReq = (usize, u64, String);
type DiffPrecomputedCache = HashMap<(u64, usize, bool), Arc<diff_review::PrecomputedDiffMode>>;

#[derive(Default)]
struct PendingFsProbes {
    project_files: HashSet<ProjectFileProbeKey>,
    in_flight_project_files: HashSet<ProjectFileProbeKey>,
    mentioned_files: HashMap<MentionedFilesProbeKey, MentionedFilesProbeReq>,
    in_flight_mentioned_files: HashMap<MentionedFilesProbeKey, (usize, u64)>,
    image_rels: HashSet<(String, std::path::PathBuf)>,
    in_flight_image_rels: HashSet<(String, std::path::PathBuf)>,
    editors: bool,
    in_flight_editors: bool,
}

type MentionedFilesCache =
    HashMap<(String, usize), (usize, u64, Vec<(String, files::FileInfo)>)>;
type VisualPartsCache = HashMap<usize, (usize, u64, std::sync::Arc<Vec<visuals::MarkdownPart>>)>;
type ProjectFileCache = HashMap<(String, String), Option<files::FileInfo>>;
type ImageRelCache = HashMap<(String, std::path::PathBuf), Option<String>>;
type ExplainedCmdCache = HashMap<String, std::sync::Arc<Vec<explain::ExplainedToken>>>;
type TurnFoldsCache = (
    (u64, u64, bool, turn_folding::ToolCallVisibility),
    std::sync::Arc<Vec<turn_folding::TurnFoldSpan>>,
);
type TurnEditSummariesCache = (
    (u64, u64),
    std::sync::Arc<HashMap<usize, (usize, usize, usize, bool)>>,
);

pub struct ChatWindow {
    backend: Arc<Backend>,
    focus_handle: FocusHandle,
    session_focus_handles: HashMap<(String, String), FocusHandle>,
    engine: ChatEngine,
    provider_probes: HashMap<SubscriptionProvider, ProviderProbe>,
    provider_probe_gen: HashMap<SubscriptionProvider, u64>,
    provider_models: HashMap<SubscriptionProvider, Vec<AcpModelOption>>,
    provider_reasoning_config: HashMap<SubscriptionProvider, AcpReasoningConfig>,
    provider_selected_model: HashMap<SubscriptionProvider, String>,
    provider_auth_needed: HashMap<SubscriptionProvider, bool>,
    provider_usage: HashMap<SubscriptionProvider, ProviderUsageLimits>,
    provider_usage_last_failed: HashMap<SubscriptionProvider, i64>,
    provider_usage_loading: HashSet<SubscriptionProvider>,
    /// Subscription threads paused by a usage limit, mirrored from `App::limit_pauses`.
    limit_pauses: HashMap<(String, String), superviser_backend::LimitPause>,
    /// Last 20-second bucket the sidebar's usage-limit countdowns were repainted in.
    limit_pause_tick_bucket: i64,
    selected_project: Option<String>,
    filter_project: Option<String>,
    /// Unified mutually-exclusive top-level modal overlay (`CommandPalette`, `ShortcutsHelp`,
    /// `ProjectsPopout`, `NewChat`, `NewProject`, `RecentSwitcher`, `StashDrawer`,
    /// `SnoozePicker`, `FileViewer`, `ImageInspector`).
    active_modal: Option<ActiveModal>,
    projects_popout_search: Entity<InputState>,
    _projects_popout_sub: Subscription,
    projects_popout_selected: usize,
    new_chat_search: Entity<InputState>,
    _new_chat_sub: Subscription,
    new_chat_selected: usize,
    new_project_name_input: Entity<InputState>,
    new_project_kind: superviser_core::project::ProjectKind,
    new_project_isolation: superviser_core::sandbox::Isolation,
    _new_project_name_sub: Subscription,
    show_model_popover: bool,
    show_reasoning_popover: bool,
    expanded_family_versions: Option<(SubscriptionProvider, String)>,
    stale_pin_warning: Option<StalePinWarning>,
    show_context_popover: bool,
    show_spec_how_explainer: bool,
    show_kv_cache_explainer: bool,
    show_tokens_explainer: bool,
    selected_model: Option<String>,
    sessions: Vec<SessionMeta>,
    archived: HashSet<(String, String)>,
    snoozed: HashMap<(String, String), u64>,
    pinned: HashSet<(String, String)>,
    show_working_shelf: bool,
    show_snoozed: bool,
    last_sidebar_order: std::cell::RefCell<Vec<(String, String)>>,
    last_sidebar_shift_at: std::cell::Cell<Option<Instant>>,
    last_sidebar_user_action_at: Option<Instant>,
    sidebar_filter: SidebarFilter,
    sidebar_search_open: bool,
    sidebar_filters_open: bool,
    sidebar_width: f32,
    sidebar_resizing: Option<(f32, f32)>,
    sidebar_list_snapshot: std::rc::Rc<std::cell::RefCell<sidebar_list::SidebarListSnapshot>>,
    sidebar_list_view: Entity<sidebar_list::SidebarListView>,
    sidebar_partition_gen: u64,
    sidebar_partition_cache: std::cell::RefCell<Option<(u64, Arc<PartitionedSidebarSessions>)>>,
    hovered_sidebar_session: Option<(String, String)>,
    open_sidebar_menu_session: Option<(String, String)>,
    mru_sessions: Vec<(String, String, ChatEngine)>,
    collapsed_projects: HashSet<String>,
    sidebar_group_by_project: bool,
    show_archived: bool,
    sidebar_search: Entity<InputState>,
    _sidebar_search_sub: Subscription,
    sidebar_search_hits: HashMap<(String, String), ChatSearchHit>,
    sidebar_search_gen: u64,
    active_session: Option<String>,
    /// `true` only when the user explicitly chose to start a new chat draft (via New chat / ⌘N
    /// or the empty-state button). Startup and engine/model switching keep this `false`.
    draft_open: bool,
    active_parent_id: Option<String>,
    blocks: Vec<ChatBlock>,
    builtin_msg_count: usize,
    compacting: bool,
    /// Queued `/compact [focus]` scheduled while a turn is busy (`(session_id, focus)`).
    pending_compact: Option<(String, Option<String>)>,
    copied_block: Option<usize>,
    copied_code_key: Option<u64>,
    usage: Option<UsageTelemetry>,
    acp_usage_updated_this_turn: bool,
    last_turn_metrics: Option<TurnMetrics>,
    session_metrics: TurnMetrics,
    /// Per-turn token stats pinned to each turn's final reply block.
    turn_stats: turn_stats::TurnStatsMap,
    chat_mode: ChatMode,
    show_desk_drawer: bool,
    desk_tab: DeskDrawerTab,
    desk_git_warning_dismissed: bool,
    desk_busy: Option<String>,
    desk_inspecting_doc: Option<String>,
    desk_error: Option<String>,
    desk_notice: Option<String>,
    desk_notice_gen: u64,
    desk_ticker_active: bool,
    desk_playback_ticker_active: bool,
    desk_files_gen: u64,
    desk_op_gen: u64,
    desk_audio_gen: u64,
    dictation_ticker_active: bool,
    dictating_busy: bool,
    dictating_starting: bool,
    voice_live_starting: bool,
    /// Progress label shown while Voice Live prepares ("Loading…", "Warming up…").
    voice_live_start_stage: Option<String>,
    voice_live_engine: voice_live::VoiceLiveEngine,
    voice_live_omni_setup_open: bool,
    voice_live_omni_notice: Option<String>,
    voice_live_ticker_active: bool,
    voice_live_phase: f32,
    voice_live_smoothed_level: f32,
    voice_live_smart_listen: bool,
    voice_live_chimes: bool,
    voice_live_checking: bool,
    voice_live_partial: Option<String>,
    voice_live_pending_confirm: Option<voice_live::VoicePendingConfirm>,
    voice_live_turn_pending_chime: bool,
    last_attachment_at: Option<Instant>,
    desk_meetings: Vec<superviser_backend::MeetingFileSummary>,
    desk_audio_files: Vec<superviser_backend::ProjectAudioFile>,
    desk_documents: Vec<superviser_backend::ProjectDocumentSummary>,
    desk_presentations: Vec<superviser_backend::ProjectPresentationSummary>,
    desk_selected_meeting: Option<superviser_backend::MeetingDetail>,
    desk_inspected_doc: Option<desk_drawer::DeskInspectedDocument>,
    desk_doc_inspect_gen: u64,
    desk_doc_search_gen: u64,
    desk_doc_search_input: Entity<InputState>,
    _desk_doc_search_sub: Subscription,
    desk_confirm_delete_meeting: Option<PathBuf>,
    desk_confirm_delete_deck: Option<PathBuf>,
    desk_confirm_clear_summary: bool,
    active_presentation: Option<presenter::ActivePresentation>,
    pres_edit_title_input: Entity<InputState>,
    pres_edit_bullets_input: Entity<TextareaState>,
    pres_edit_notes_input: Entity<TextareaState>,
    _pres_edit_notes_sub: Subscription,
    pres_edit_element_text_input: Entity<TextareaState>,
    pres_edit_image_caption_input: Entity<InputState>,
    presentation_load_gen: u64,
    desk_detail_gen: u64,
    memory_load_gen: u64,
    desk_notes_flush_seq: Arc<std::sync::atomic::AtomicU64>,
    desk_editing_title: bool,
    desk_meeting_title_input: Entity<InputState>,
    _desk_meeting_title_sub: Subscription,
    desk_meeting_notes_input: Entity<TextareaState>,
    _desk_meeting_notes_sub: Subscription,
    desk_detail_title_input: Entity<InputState>,
    _desk_detail_title_sub: Subscription,
    desk_detail_notes_input: Entity<TextareaState>,
    _desk_detail_notes_sub: Subscription,
    desk_filter_input: Entity<InputState>,
    _desk_filter_sub: Subscription,
    desk_meeting_search_hits: Vec<superviser_backend::MeetingSearchHit>,
    desk_meeting_search_gen: u64,
    desk_meeting_searching: bool,
    desk_show_all_meetings: bool,
    desk_show_all_docs: bool,
    desk_show_all_audio: bool,
    desk_show_all_slides: bool,
    desk_summary_template: superviser_backend::MeetingSummaryTemplate,
    desk_transcript_search_input: Entity<InputState>,
    _desk_transcript_search_sub: Subscription,
    desk_renaming_speaker: Option<String>,
    desk_speaker_rename_input: Entity<InputState>,
    _desk_speaker_rename_sub: Subscription,
    desk_editing_segment: Option<usize>,
    desk_segment_edit_input: Entity<InputState>,
    _desk_segment_edit_sub: Subscription,
    desk_copied_target: Option<DeskCopyTarget>,
    post_edit_check_override: Option<String>,
    cached_post_edit_configured: Option<String>,
    cached_post_edit_detected: Option<String>,
    cached_post_edit_is_lsp: bool,
    persistent_shell_overrides: HashMap<String, bool>,
    draft_persistent_shell_override: Option<bool>,
    cached_persistent_shell_configured: bool,
    minimal_context_overrides: HashMap<String, bool>,
    draft_minimal_context_override: Option<bool>,
    cached_minimal_context_configured: bool,
    toolset_overrides: HashMap<String, ToolSet>,
    draft_toolset_override: Option<ToolSet>,
    cached_toolset_configured: ToolSet,
    edit_mode_overrides: HashMap<String, EditMode>,
    draft_edit_mode_override: Option<EditMode>,
    cached_edit_mode_configured: EditMode,
    project_config_gen: u64,
    custom_agents: Vec<CustomAgent>,
    active_goal: Option<String>,
    goal_interrupted_recovery: bool,
    prompt_context_breakdown: Option<PromptContextBreakdown>,
    prompt_breakdown_gen: u64,
    web_search_overrides: HashMap<String, bool>,
    draft_web_search_override: Option<bool>,
    web_search_provider_overrides: HashMap<String, WebSearchProviderKind>,
    draft_web_search_provider_override: Option<WebSearchProviderKind>,
    cached_web_search_cfg: WebSearchConfig,
    tasks: Vec<TaskItem>,
    tasks_expanded: bool,
    starting_note: Option<String>,
    sessions_error: Option<String>,
    pending_send: Option<PendingSend>,
    pending_harness_switch: Option<PendingHarnessSwitch>,
    mid_thread_model_warning: Option<MidThreadModelWarning>,
    prompt_link: prompt_link_ui::PromptLinkState,
    pending_handoff: Option<String>,
    pending_images: Vec<AttachedImage>,
    pending_referenced_threads: Vec<ReferencedThread>,
    pending_pasted_texts: Vec<composer_ux::PastedTextAttachment>,
    /// Masked turn-scoped secrets attached via `/secret` or paste-time API-key detection.
    pending_secrets: Vec<composer_ux::ComposerSecret>,
    /// Transient handoff slots for secrets travelling from queued follow-ups / PendingSend into `dispatch_send`.
    queued_dispatch_secrets: Option<Vec<composer_ux::ComposerSecret>>,
    active_dispatch_secrets: Vec<composer_ux::ComposerSecret>,
    pending_quotes: Vec<side_chat::AssistantQuote>,
    pending_voice_drafts: Vec<ux_enhancements::VoiceDraft>,
    thread_groups: Vec<ux_enhancements::ThreadGroup>,
    /// Group whose "Icon and colour" picker is open.
    thread_group_style_editing: Option<String>,
    show_new_group_input: bool,
    new_group_input: Entity<InputState>,
    _new_group_input_sub: Subscription,
    enhancing_prompt: bool,
    enhance_gen: u64,
    pre_enhance_draft: Option<String>,
    show_custom_enhance_editor: bool,
    custom_enhance_input: Entity<InputState>,
    tts_child: Option<(usize, std::process::Child)>,
    voice_play_child: Option<(usize, std::process::Child)>,
    desk_inspected_cache: HashMap<(String, String), desk_drawer::DeskInspectedDocument>,
    show_side_chat: bool,
    side_chat_focus: Option<String>,
    side_chat_messages: Vec<side_chat::SideChatMessage>,
    side_chat_busy: bool,
    side_chat_gen: u64,
    side_chat_input: Entity<InputState>,
    _side_chat_input_sub: Subscription,
    prompt_stash: Vec<composer_ux::StashedPrompt>,
    stash_selected: usize,
    recent_switcher_selected: usize,
    attach_notice: Option<String>,
    next_image_id: usize,
    confirm_delete_chat: Option<(String, String, String, ChatEngine)>, // (project_id, chat_id, title, engine)
    /// True while this `ChatWindow` is the active view in `MainWindow` (or a standalone window).
    is_visible_in_main: std::cell::Cell<bool>,
    /// True while the user holds Command (`⌘`) in this window, revealing `⌘1`–`⌘9` jump badges.
    cmd_held: bool,
    composer: Entity<TextareaState>,
    scroll_handle: ScrollHandle,
    auto_scroll: bool,
    last_offset_y: Pixels,
    busy: bool,
    working_since: Option<Instant>,
    working_phase: WorkingPhase,
    working_since_by_session: HashMap<String, Instant>,
    working_phase_by_session: HashMap<String, WorkingPhase>,
    pending_approvals_by_session: HashMap<String, Vec<(String, PendingApproval)>>,
    done_sessions: HashSet<String>,
    errored_sessions: HashSet<String>,
    thread_ui_states: HashMap<(Option<String>, Option<String>), ThreadUiState>,
    toast: Option<ChatToast>,
    slash_menu_scroll: ScrollHandle,
    creating_session: bool,
    sending_pre_turn: bool,
    buffered_events: Vec<AppEvent>,
    /// Tracks an in-flight `show_chat` load so live streaming deltas arriving during disk/ACP
    /// load are buffered and replayed rather than wiped by `replay_builtin_chat`.
    loading_chat_gen: Option<u64>,
    loading_chat_events: Vec<AppEvent>,
    /// Preserves live transcripts and background `session/update` deltas for busy ACP /
    /// Subscription sessions while the user views another chat, since `eng.load_session` is
    /// skipped while busy.
    acp_live_blocks: HashMap<(String, String), Vec<ChatBlock>>,
    acp_bg_updates: HashMap<(String, String), Vec<Value>>,
    chat_gen: u64,
    list_gen: u64,
    builtin_refresh_gen: HashMap<String, u64>,
    send_gen: u64,
    last_dispatch_gen: u64,
    /// Per-dispatch cancellation flag for the currently viewed chat's pre-turn send so sending
    /// or stopping in another chat never aborts an earlier chat's in-flight dispatch.
    active_send_cancel: Option<Arc<std::sync::atomic::AtomicBool>>,
    /// Model ID whose pre-turn `load_model` was triggered by the active send (so Stop can abort it).
    active_send_loading_model: Option<String>,
    next_block_id: usize,
    model_explanations: HashMap<String, ModelExplainState>,
    skills: Vec<Skill>,
    active_skill: Option<Skill>,
    show_slash_menu: bool,
    slash_selected: usize,
    slash_dismissed_query: Option<String>,
    show_skills_panel: bool,
    confirm_delete_skill: Option<String>,
    skill_editor: Option<SkillEditor>,
    skill_drafting: bool,
    skill_notice: Option<(String, bool)>,
    // Compact persistent project memory (.entropy/MEMORY.md)
    show_memory_panel: bool,
    cached_project_memory: Option<String>,
    memory_input: Entity<InputState>,
    _memory_input_sub: Subscription,
    memory_notice: Option<(String, bool)>,
    confirm_clear_memory: bool,
    learning_memory: bool,
    // SHA-256-pinned workspace trust for project `.entropy/config.toml` & MCP status
    workspace_trust: superviser_backend::agent::ProjectWorkspaceTrustStatus,
    workspace_trust_dismissed_project: Option<String>,
    mcp_busy: bool,
    cached_global_mcp_servers: Vec<superviser_backend::GlobalMcpServerEntry>,
    git_status: Option<GitStatus>,
    git_pr_snapshot: Option<git::PrSnapshot>,
    git_branches: Vec<git::BranchInfo>,
    new_branch_input: Entity<InputState>,
    _new_branch_sub: Subscription,
    draft_worktree_mode: WorktreeMode,
    show_worktree_explainer: bool,
    git_gen: u64,
    git_op_gen: u64,
    git_panel: Option<GitPanel>,
    git_busy: Option<String>,
    git_drafting: bool,
    git_notice: Option<GitNotice>,
    git_notice_copied: bool,
    confirm_git_merge: Option<String>,
    confirm_git_ship: bool,
    pr_watch_busy: bool,
    subagents: Vec<SubagentRecord>,
    inspected_subagent: Option<String>,
    subagent_full_view: bool,
    expanded_subagent_steps: HashSet<(String, String)>,
    subagent_followup_input: Entity<InputState>,
    _subagent_followup_sub: Subscription,
    subagent_followup_error: Option<String>,
    // Worktree sub-agent patch previews, apply state, and notices
    patch_previews: HashMap<String, Result<DiffReport, String>>,
    patch_busy: HashSet<String>,
    patch_three_way_ready: HashSet<String>,
    patch_notice: HashMap<String, (String, bool)>,
    expanded_patch_preview: HashSet<String>,
    confirm_discard_subagent_patch: Option<String>,
    expanded_full_diffs: HashSet<usize>,
    // @file workspace autocomplete
    workspace_files: Vec<String>,
    workspace_files_project: Option<String>,
    workspace_files_root: Option<std::path::PathBuf>,
    workspace_files_loaded: bool,
    workspace_files_gen: u64,
    at_file_selected: usize,
    at_file_dismissed_token: Option<String>,
    // #PR contextual autocomplete
    repo_prs: Vec<git::PrListItem>,
    repo_prs_project: Option<String>,
    repo_prs_root: Option<std::path::PathBuf>,
    repo_prs_loaded_at: Option<Instant>,
    repo_prs_loading: bool,
    repo_prs_error: Option<String>,
    repo_prs_gen: u64,
    hash_pr_selected: usize,
    hash_pr_dismissed_token: Option<String>,
    /// `:skill` text-expander picker state.
    colon_skill: skill_expand::ColonSkillState,
    hash_pr_scroll: ScrollHandle,
    known_pr_mentions: HashMap<u64, git::PrListItem>,
    known_pr_mentions_project: Option<String>,
    prompt_history_idx: Option<usize>,
    prompt_history_draft: Option<String>,
    prompt_history_applying: bool,
    // Follow-up queue (distinct from mid-turn steering)
    queued_followups: Vec<QueuedFollowup>,
    queue_paused: bool,
    /// "Send now" stopped this thread's turn: send the first queued follow-up once it ends.
    send_queued_after_stop: Option<(String, String)>,
    // Turn checkpoints, Rewind menu, and inverse /undo /redo state
    checkpoints: HashSet<usize>,
    can_redo: bool,
    checkpoint_busy: bool,
    rewind_menu_msg: Option<usize>,
    // Deterministic offline knowledge citations recorded per assistant turn
    citations_by_msg: HashMap<usize, superviser_backend::TurnCitations>,
    expanded_citation: Option<(usize, u32)>,
    expanded_citation_full: Option<(usize, u32, String)>,
    loading_citation_full: Option<(usize, u32)>,
    citation_full_gen: u64,
    expanded_consulted_msgs: HashSet<usize>,
    // Multi-scope Diff Review Drawer
    show_diff_drawer: bool,
    diff_scope: DiffScope,
    diff_report: Option<DiffReport>,
    diff_loading: bool,
    diff_gen: u64,
    diff_error: Option<String>,
    diff_expanded_files: HashSet<String>,
    diff_copied_path: Option<String>,
    diff_confirm_discard: Option<String>,
    /// Workspace app slug awaiting delete confirmation in the Preview dock.
    confirm_delete_project_app: Option<String>,
    diff_untruncated_files: HashSet<String>,
    diff_show_filter: bool,
    diff_split_view: bool,
    diff_precomputed_cache: DiffPrecomputedCache,
    diff_precompute_in_flight: HashSet<(u64, bool)>,
    diff_list_snapshot: std::rc::Rc<std::cell::RefCell<diff_review::DiffListSnapshot>>,
    diff_list_view: Entity<diff_review::DiffListView>,
    diff_expanded_context: HashMap<(String, usize), Vec<(usize, diff_review::PrecomputedDiffLine)>>,
    diff_review_comments: Vec<diff_review::DiffReviewComment>,
    diff_comment_draft_target: Option<(String, usize, bool, String)>,
    diff_comment_input: Entity<InputState>,
    _diff_comment_sub: Subscription,
    diff_comment_next_id: usize,
    diff_filter_input: Entity<InputState>,
    _diff_filter_sub: Subscription,
    diff_drawer_width: f32,
    diff_resizing: Option<(f32, f32)>,
    // Unified right-hand Workspace Dock (Workspace | Diff | Files | Preview | Side | Agent)
    right_dock_tab: file_viewer::RightDockTab,
    right_dock_expanded: bool,
    show_files_viewer: bool,
    show_preview_panel: bool,
    files_filter_input: Entity<InputState>,
    _files_filter_sub: Subscription,
    viewed_file: Option<file_viewer::ViewedFile>,
    file_viewer_loading: Option<String>,
    file_viewer_error: Option<String>,
    file_viewer_gen: u64,
    file_viewer_untruncated: bool,
    file_viewer_code_snapshot: std::rc::Rc<std::cell::RefCell<file_viewer::FileCodeListSnapshot>>,
    file_viewer_code_view: Entity<file_viewer::FileCodeListView>,
    file_modal_code_snapshot: std::rc::Rc<std::cell::RefCell<file_viewer::FileCodeListSnapshot>>,
    file_modal_code_view: Entity<file_viewer::FileCodeListView>,
    file_tree_snapshot: std::rc::Rc<std::cell::RefCell<file_viewer::FileTreeListSnapshot>>,
    file_tree_view: Entity<file_viewer::FileTreeListView>,
    file_modal_gen: u64,
    file_modal_editor: Entity<TextareaState>,
    pending_user_questions_by_session:
        HashMap<String, std::collections::VecDeque<ask_user_card::PendingUserQuestion>>,
    ask_user_other_input: Entity<InputState>,
    _ask_user_other_sub: Subscription,
    // Single-window side-by-side Split Thread View (⌘\)
    split_thread_pane: Option<split_pane::SplitThreadPane>,
    split_pane_gen: u64,
    split_pane_refresh_pending: bool,
    // Integrated per-thread bottom Terminal drawer (⌘J) & Live Preview probe
    show_terminal_drawer: bool,
    terminal_drawer_height: f32,
    terminal_resizing: Option<(f32, f32)>,
    terminal_tabs: Vec<terminal_drawer::TerminalTab>,
    active_terminal_tab: Option<usize>,
    terminal_next_tab_id: usize,
    terminal_cmd_input: Entity<InputState>,
    _terminal_cmd_sub: Subscription,
    show_terminal_search: bool,
    terminal_search_input: Entity<InputState>,
    _terminal_search_sub: Subscription,
    terminal_search_idx: usize,
    terminal_output_snapshot: std::rc::Rc<std::cell::RefCell<terminal_drawer::TerminalOutputSnapshot>>,
    terminal_output_view: Entity<terminal_drawer::TerminalOutputView>,
    preview_url_input: Entity<InputState>,
    _preview_url_sub: Subscription,
    detected_preview_urls: Vec<String>,
    active_preview_url: Option<String>,
    preview_probe: Option<terminal_drawer::PreviewProbe>,
    preview_loading: bool,
    preview_gen: u64,
    preview_target: Option<terminal_drawer::PreviewTarget>,
    preview_dismissed_auto: bool,
    preview_show_source: bool,
    preview_auto_refresh: bool,
    preview_web_change_stamp: Option<std::time::SystemTime>,
    preview_source_text: Option<String>,
    preview_error: Option<String>,
    project_apps: Vec<superviser_backend::ProjectApp>,
    project_apps_gen: u64,
    html_preview_host: std::rc::Rc<std::cell::RefCell<html_preview::NativeHtmlPreview>>,
    /// A document preview owns the shared WebView this frame (see `doc_preview.rs`).
    doc_preview_webview_active: bool,
    // Off-thread project scripts cache (avoids disk I/O during render())
    cached_discovered_scripts: HashMap<PathBuf, Vec<superviser_core::project::ProjectScript>>,
    scripts_discover_gen: u64,
    // In-memory LRU transcript cache + git refresh throttle for instant thread switching
    session_snapshot_cache: HashMap<(String, String, &'static str), CachedSessionSnapshot>,
    git_last_refreshed: Option<(PathBuf, Instant)>,
    // Floating right-side workspace info panel (now hosted inside the unified right dock)
    show_info_panel: bool,
    info_panel_before_desk: Option<bool>,
    info_panel_last_rendered: std::cell::Cell<Option<Instant>>,
    system_metrics: Option<superviser_core::hardware::SystemMetrics>,
    // In-chat transcript find bar (⌘⌥F)
    show_transcript_find: bool,
    transcript_find_input: Entity<InputState>,
    _transcript_find_sub: Subscription,
    transcript_find_idx: usize,
    // Thread chapter indicator (TimelineMinimap) + exact block scroll coordinates
    block_content_tops: std::rc::Rc<std::cell::RefCell<HashMap<usize, f32>>>,
    minimap_items_cache: std::cell::RefCell<Option<minimap::MinimapCacheEntry>>,
    minimap_last_visible_turns: std::cell::RefCell<(Vec<bool>, Option<usize>)>,
    minimap_hover_idx: Option<usize>,
    minimap_rail_hovered: bool,
    minimap_rail_bounds: std::rc::Rc<std::cell::Cell<Option<(f32, f32)>>>,
    // Opening highlighted files
    file_open_error: Option<String>,
    // Collapsible work sections (hammer groups + consecutive same-CLI command sub-groups)
    expanded_work_groups: HashSet<usize>,
    expanded_cli_groups: HashSet<usize>,
    // Whole-turn folding, tool-call visibility mode, long-thread turn windowing, and long user-prompt folding
    tool_visibility: turn_folding::ToolCallVisibility,
    /// Show the token stats footer under finished replies.
    show_turn_stats: bool,
    expanded_turn_folds: HashSet<usize>,
    expanded_user_prompts: HashSet<usize>,
    visible_turn_window: Option<usize>,
    command_palette_search: Entity<InputState>,
    _command_palette_sub: Subscription,
    command_palette_selected: usize,
    command_palette_last_mouse: Option<gpui_kit::Point<Pixels>>,
    command_palette_scroll: ScrollHandle,
    projects_popout_scroll: ScrollHandle,
    new_chat_modal_scroll: ScrollHandle,
    sidebar_collapsed: bool,
    renaming_session: Option<(String, String)>,
    rename_session_input: Entity<InputState>,
    _rename_session_sub: Subscription,
    last_esc_stop_prompt: Option<Instant>,
    show_judge_explainer: bool,
    show_isolation_explainer: bool,
    empty_chat_entered_at: Instant,
    empty_hint_phase: usize,
    isolation_choices: HashMap<String, Vec<sandbox::Choice>>,
    // Streaming UI coalesce flag (prevents per-token full-window re-renders)
    stream_notify_pending: bool,
    initial_probes_started: bool,
    // Pending scroll offset restored after async chat load completes (prevents loading frame reset)
    pending_restore_scroll_y: Option<Pixels>,
    // Pending `(chat_gen, block_idx)` jump applied after expanding windowed turns or collapsed folds
    pending_jump_block: Option<(u64, usize)>,
    // Optimistic custom chat titles while `set_chat_title` persists off-thread
    optimistic_chat_titles: HashMap<(String, String), (u64, Option<String>)>,
    optimistic_title_seq: u64,
    // Render-time read-only caches for filesystem `stat` lookups and installed editors
    // (misses are queued into `pending_fs_probes` and resolved in batched `spawn_blocking` tasks)
    mentioned_files_cache: std::cell::RefCell<MentionedFilesCache>,
    project_file_cache: std::cell::RefCell<ProjectFileCache>,
    image_rel_cache: std::cell::RefCell<ImageRelCache>,
    cached_installed_editors: Option<Vec<&'static str>>,
    editors_probe_at: Option<Instant>,
    pending_fs_probes: std::cell::RefCell<PendingFsProbes>,
    fs_probe_gen: std::cell::Cell<u64>,
    visual_parts_cache: std::cell::RefCell<VisualPartsCache>,
    explained_cmd_cache: std::cell::RefCell<ExplainedCmdCache>,
    turn_folds_cache: std::cell::RefCell<Option<TurnFoldsCache>>,
    turn_edit_summaries_cache: std::cell::RefCell<Option<TurnEditSummariesCache>>,
    context_breakdown_cache: std::cell::RefCell<Option<(ContextBreakdownKey, ContextBreakdown)>>,
    _composer_sub: Subscription,
    _keystroke_sub: Subscription,
}

impl Focusable for ChatWindow {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl ChatWindow {
    pub fn set_visible_in_main(&self, visible: bool) {
        self.is_visible_in_main.set(visible);
    }

    pub fn new(
        backend: Arc<Backend>,
        initial_project: Option<String>,
        eager_init: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus_handle = cx.focus_handle();
        let engine = ChatEngine::Builtin;

        let projects = backend.app.settings.lock_or_recover().projects.clone();
        let sidebar_group_by_project = backend.app.sidebar_group_by_project();
        let selected_project = initial_project
            .filter(|id| projects.iter().any(|p| &p.id == id))
            .or_else(|| projects.first().map(|p| p.id.clone()));

        let projects_popout_search =
            cx.new(|cx| InputState::new(window, cx).placeholder("Search projects…"));
        let projects_popout_sub = cx.subscribe_in(
            &projects_popout_search,
            window,
            |this, _, event: &InputEvent, window, cx| match event {
                InputEvent::Change => {
                    let q = this.projects_popout_search.read(cx).value().to_string();
                    this.projects_popout_selected = if q.trim().is_empty() {
                        1
                    } else if !this.ordered_projects(&q).is_empty() {
                        2
                    } else {
                        0
                    };
                    cx.notify();
                }
                InputEvent::PressEnter { .. } => {
                    this.confirm_projects_popout_selection(window, cx);
                }
                _ => {}
            },
        );

        let new_chat_search = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Search projects or type a new project name…")
        });
        let new_chat_sub = cx.subscribe_in(
            &new_chat_search,
            window,
            |this, _, event: &InputEvent, window, cx| match event {
                InputEvent::Change => {
                    this.new_chat_selected = 0;
                    cx.notify();
                }
                InputEvent::PressEnter { .. } => {
                    this.confirm_new_chat_selection(window, cx);
                }
                _ => {}
            },
        );

        let command_palette_search = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Jump to thread, project, model, or command…")
        });
        let command_palette_sub = cx.subscribe_in(
            &command_palette_search,
            window,
            |this, _, event: &InputEvent, window, cx| match event {
                InputEvent::Change => {
                    this.command_palette_selected = 0;
                    this.command_palette_scroll.scroll_to_item(0);
                    cx.notify();
                }
                InputEvent::PressEnter { .. } => {
                    let entries = this.command_palette_entries(cx);
                    if !entries.is_empty() {
                        let idx = this.command_palette_selected.min(entries.len() - 1);
                        if let Some(entry) = entries.get(idx) {
                            this.execute_command_palette_action(entry.action.clone(), window, cx);
                        }
                    }
                }
                _ => {}
            },
        );

        let rename_session_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("Thread title…"));
        let rename_session_sub = cx.subscribe_in(
            &rename_session_input,
            window,
            |this, _, event: &InputEvent, window, cx| match event {
                InputEvent::PressEnter { .. } => {
                    this.commit_rename_session(window, cx);
                }
                InputEvent::Blur if this.renaming_session.is_some() => {
                    this.commit_rename_session(window, cx);
                }
                _ => {}
            },
        );

        let new_project_name_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("e.g. my-project"));
        let new_project_name_sub = cx.subscribe_in(
            &new_project_name_input,
            window,
            |this, _, event: &InputEvent, window, cx| match event {
                InputEvent::Change => {
                    if let Some(ActiveModal::NewProject { error, .. }) = this.active_modal.as_mut()
                    {
                        *error = None;
                    }
                    cx.notify();
                }
                InputEvent::PressEnter { .. } => {
                    this.submit_new_project_in_developer(window, cx);
                }
                _ => {}
            },
        );

        let desk_meeting_title_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("Meeting title (optional)"));
        let desk_meeting_title_sub = cx.subscribe_in(
            &desk_meeting_title_input,
            window,
            |this, entity, event: &InputEvent, _, cx| {
                if matches!(event, InputEvent::Change) && this.backend.app.speech.is_recording() {
                    let title = entity.read(cx).value().to_string();
                    this.backend.app.speech.set_live_meeting_title(&title);
                    let seq = this
                        .desk_notes_flush_seq
                        .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                        .wrapping_add(1);
                    let seq_ref = this.desk_notes_flush_seq.clone();
                    let app = this.backend.app.clone();
                    this.backend.tokio.spawn(async move {
                        tokio::time::sleep(std::time::Duration::from_millis(400)).await;
                        if seq_ref.load(std::sync::atomic::Ordering::SeqCst) != seq {
                            return;
                        }
                        let _ = tokio::task::spawn_blocking(move || {
                            app.speech.flush_live_notes_disk();
                        })
                        .await;
                    });
                }
            },
        );
        let desk_meeting_notes_input = cx.new(|cx| {
            TextareaState::new(window, cx)
                .placeholder("")
                .rows(6)
                .auto_grow(6, 16)
        });
        let desk_meeting_notes_sub = cx.subscribe_in(
            &desk_meeting_notes_input,
            window,
            |this, entity, event: &InputEvent, _, cx| {
                if matches!(event, InputEvent::Change) {
                    let notes = entity.read(cx).value().to_string();
                    this.backend.app.speech.set_live_notes_memory(&notes);
                    // Debounce disk flushes so rapid typing coalesces into one background write.
                    let seq = this
                        .desk_notes_flush_seq
                        .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                        .wrapping_add(1);
                    let seq_ref = this.desk_notes_flush_seq.clone();
                    let app = this.backend.app.clone();
                    this.backend.tokio.spawn(async move {
                        tokio::time::sleep(std::time::Duration::from_millis(400)).await;
                        if seq_ref.load(std::sync::atomic::Ordering::SeqCst) != seq {
                            return;
                        }
                        let _ = tokio::task::spawn_blocking(move || {
                            app.speech.flush_live_notes_disk();
                        })
                        .await;
                    });
                }
            },
        );
        let desk_detail_title_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("Meeting title"));
        let desk_detail_title_sub = cx.subscribe_in(
            &desk_detail_title_input,
            window,
            |this, _, event: &InputEvent, window, cx| match event {
                InputEvent::PressEnter { .. } => {
                    this.save_desk_meeting_metadata(window, cx);
                }
                InputEvent::Change => {
                    cx.notify();
                }
                _ => {}
            },
        );
        let desk_detail_notes_input = cx.new(|cx| {
            TextareaState::new(window, cx)
                .placeholder("")
                .rows(6)
                .auto_grow(6, 16)
        });
        let desk_detail_notes_sub = cx.subscribe_in(
            &desk_detail_notes_input,
            window,
            |_this, _, event: &InputEvent, _, cx| {
                if matches!(event, InputEvent::Change) {
                    cx.notify();
                }
            },
        );
        let desk_filter_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("Search meetings, docs, slides…"));
        let desk_filter_sub = cx.subscribe_in(
            &desk_filter_input,
            window,
            |this, _, event: &InputEvent, _, cx| {
                if matches!(event, InputEvent::Change) {
                    this.refresh_desk_meeting_search(cx);
                    cx.notify();
                }
            },
        );
        let desk_transcript_search_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("Search transcript…"));
        let desk_transcript_search_sub = cx.subscribe_in(
            &desk_transcript_search_input,
            window,
            |_this, _, event: &InputEvent, _, cx| {
                if matches!(event, InputEvent::Change) {
                    cx.notify();
                }
            },
        );
        let desk_speaker_rename_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("New speaker name…"));
        let desk_speaker_rename_sub = cx.subscribe_in(
            &desk_speaker_rename_input,
            window,
            |this, _, event: &InputEvent, window, cx| match event {
                InputEvent::PressEnter { .. } => {
                    this.commit_desk_speaker_rename(window, cx);
                }
                InputEvent::Change => {
                    cx.notify();
                }
                _ => {}
            },
        );
        let desk_segment_edit_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("Edit transcript line…"));
        let desk_segment_edit_sub = cx.subscribe_in(
            &desk_segment_edit_input,
            window,
            |this, _, event: &InputEvent, window, cx| match event {
                InputEvent::PressEnter { .. } => {
                    this.commit_desk_segment_edit(window, cx);
                }
                InputEvent::Change => {
                    cx.notify();
                }
                _ => {}
            },
        );
        let desk_doc_search_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("Search inside document…"));
        let desk_doc_search_sub = cx.subscribe_in(
            &desk_doc_search_input,
            window,
            |this, _, event: &InputEvent, _window, cx| match event {
                InputEvent::PressEnter { .. } | InputEvent::Change => {
                    this.search_inspected_desk_document(cx);
                }
                _ => {}
            },
        );
        let pres_edit_title_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("Slide title"));
        let pres_edit_bullets_input = cx.new(|cx| {
            TextareaState::new(window, cx)
                .placeholder("One bullet per line…")
                .rows(4)
                .auto_grow(4, 12)
        });
        let pres_edit_notes_input =
            cx.new(|cx| TextareaState::new(window, cx).placeholder("Click to type speaker notes for this slide…"));
        let pres_edit_notes_sub = cx.subscribe_in(
            &pres_edit_notes_input,
            window,
            |this, _, event: &InputEvent, _window, cx| match event {
                InputEvent::Change => {
                    this.on_presentation_notes_changed(cx);
                }
                InputEvent::Blur => {
                    this.flush_presentation_notes_save(cx);
                }
                _ => {}
            },
        );
        let pres_edit_element_text_input =
            cx.new(|cx| TextareaState::new(window, cx).placeholder("Text block content…"));
        let pres_edit_image_caption_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("Optional image caption…"));
        let initial_desk_mode = selected_project
            .as_deref()
            .and_then(|pid| backend.app.project(pid))
            .is_some_and(|pr| pr.prefers_desk_mode());

        let selected_model = Self::default_model(&backend);

        let sidebar_search = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Search chats & messages…")
        });
        let sidebar_search_sub = cx.subscribe_in(
            &sidebar_search,
            window,
            |this, _, event: &InputEvent, window, cx| match event {
                InputEvent::Change => {
                    this.refresh_sidebar_search(cx);
                    cx.notify();
                }
                InputEvent::PressEnter { .. } => {
                    let (active, archived) = this.filtered_sessions(cx);
                    if let Some((first, _)) = active.into_iter().chain(archived).next() {
                        this.open_session(first.project_id, first.id, first.engine, window, cx);
                    }
                }
                _ => {}
            },
        );

        let memory_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Add a durable project note (e.g. Always run cargo test --workspace)…")
        });
        let memory_input_sub = cx.subscribe_in(
            &memory_input,
            window,
            |this, _, event: &InputEvent, window, cx| match event {
                InputEvent::PressEnter { .. } => {
                    this.add_project_memory_from_input(window, cx);
                }
                InputEvent::Change => {
                    this.memory_notice = None;
                    cx.notify();
                }
                _ => {}
            },
        );

        let subagent_followup_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Ask this sub-agent a follow-up question…")
        });
        let subagent_followup_sub = cx.subscribe_in(
            &subagent_followup_input,
            window,
            |this, _, event: &InputEvent, window, cx| match event {
                InputEvent::PressEnter { .. } => {
                    this.submit_subagent_followup(window, cx);
                }
                InputEvent::Change => {
                    this.subagent_followup_error = None;
                    cx.notify();
                }
                _ => {}
            },
        );

        let transcript_find_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Find in this chat…")
        });
        let files_filter_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Filter workspace files…")
        });
        let file_modal_editor = cx.new(|cx| {
            TextareaState::new(window, cx)
                .placeholder("Edit file content…")
                .rows(20)
                .auto_grow(16, 40)
        });
        let diff_comment_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Write an inline review comment… (Enter to add)")
        });
        let diff_comment_sub = cx.subscribe_in(
            &diff_comment_input,
            window,
            |this, _, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.commit_diff_line_comment(window, cx);
                }
            },
        );
        let terminal_cmd_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Run a command in this project/worktree… (Enter to run)")
        });
        let terminal_cmd_sub = cx.subscribe_in(
            &terminal_cmd_input,
            window,
            |this, _, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.submit_terminal_command(window, cx);
                }
            },
        );
        let terminal_search_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Find in terminal output… (Enter / Shift+Enter)")
        });
        let terminal_search_sub = cx.subscribe_in(
            &terminal_search_input,
            window,
            |this, _, event: &InputEvent, _, cx| match event {
                InputEvent::Change => {
                    this.terminal_search_idx = 0;
                    cx.notify();
                }
                InputEvent::PressEnter { shift, .. } => {
                    this.step_terminal_search(if *shift { -1 } else { 1 }, cx);
                }
                _ => {}
            },
        );
        let preview_url_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("http://localhost:3000")
        });
        let preview_url_sub = cx.subscribe_in(
            &preview_url_input,
            window,
            |this, _, event: &InputEvent, _, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    let url = this.preview_url_input.read(cx).value().trim().to_string();
                    if !url.is_empty() {
                        this.open_preview_url(url, cx);
                    }
                }
            },
        );
        let ask_user_other_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Or type a custom answer… (Enter to submit)")
        });
        let ask_user_other_sub = cx.subscribe_in(
            &ask_user_other_input,
            window,
            |this, _, event: &InputEvent, window, cx| match event {
                InputEvent::PressEnter { .. } => {
                    this.submit_pending_user_question(false, window, cx);
                }
                InputEvent::Change => {
                    cx.notify();
                }
                _ => {}
            },
        );
        let files_filter_sub = cx.subscribe_in(
            &files_filter_input,
            window,
            |_this, _, event: &InputEvent, _, cx| {
                if matches!(event, InputEvent::Change) {
                    cx.notify();
                }
            },
        );
        let side_chat_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Ask a quick side question…")
        });
        let side_chat_input_sub = cx.subscribe_in(
            &side_chat_input,
            window,
            |this, _, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.submit_side_chat_input(window, cx);
                }
            },
        );
        let new_group_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Group name (e.g. Release v0.9)…")
        });
        let new_group_input_sub = cx.subscribe_in(
            &new_group_input,
            window,
            |this, _, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.create_thread_group_from_input(window, cx);
                }
            },
        );
        let saved_enhance_inst =
            explain::load_custom_enhance_instruction(&backend.app.paths.data);
        let custom_enhance_input = cx.new(|cx| {
            let mut s = InputState::new(window, cx)
                .placeholder("Custom rewrite instruction for Enhance prompt…");
            s.set_value(saved_enhance_inst, window, cx);
            s
        });
        let thread_groups = ux_enhancements::load_thread_groups(&backend.app.paths.data);
        let diff_filter_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Filter changed files…")
        });
        let diff_filter_sub = cx.subscribe_in(
            &diff_filter_input,
            window,
            |_this, _, event: &InputEvent, _window, cx| {
                if matches!(event, InputEvent::Change) {
                    cx.notify();
                }
            },
        );
        let transcript_find_sub = cx.subscribe_in(
            &transcript_find_input,
            window,
            |this, _, event: &InputEvent, window, cx| match event {
                InputEvent::Change => {
                    this.transcript_find_idx = 0;
                    this.jump_to_transcript_find_match(window, cx);
                }
                InputEvent::PressEnter { shift, .. } => {
                    this.step_transcript_find(!*shift, window, cx);
                }
                _ => {}
            },
        );

        let new_branch_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("feat/my-branch")
        });
        let new_branch_sub = cx.subscribe_in(
            &new_branch_input,
            window,
            |this, _, event: &InputEvent, window, cx| {
                if let InputEvent::PressEnter { .. } = event {
                    let val = this.new_branch_input.read(cx).value().trim().to_string();
                    if !val.is_empty() {
                        this.new_branch_input
                            .update(cx, |s, cx| s.set_value("", window, cx));
                        this.run_checkout_branch(val, true, cx);
                    }
                }
            },
        );

        let composer = cx.new(|cx| {
            TextareaState::new(window, cx)
                .placeholder("")
                .rows(2)
                .auto_grow(2, 6)
                .submit_on_enter(true)
        });
        composer.update(cx, |s, cx| s.focus(window, cx));

        let composer_sub = cx.subscribe_in(
            &composer,
            window,
            |this, _, event: &InputEvent, window, cx| match event {
                InputEvent::PressEnter {
                    shift: false,
                    secondary: false,
                } => {
                    // Defense in depth: if autocomplete is open, apply selection rather than sending.
                    if let Some(query) = this.active_slash_query(cx) {
                        let items = this.slash_menu_items(&query);
                        if !items.is_empty() {
                            let idx = this.slash_selected.min(items.len() - 1);
                            if let Some(chosen) = items.into_iter().nth(idx) {
                                this.activate_slash_item(chosen, window, cx);
                            }
                            return;
                        }
                    }
                    if let Some((start_byte, token)) = this.active_at_query(cx) {
                        let matches = this.at_mention_matches(&token);
                        if !matches.is_empty() {
                            let idx = this.at_file_selected.min(matches.len() - 1);
                            let chosen = matches[idx].clone();
                            this.apply_at_mention(start_byte, chosen, window, cx);
                            return;
                        }
                    }
                    if let Some((start_byte, token)) = this.active_hash_query(cx) {
                        let matches = this.hash_pr_matches(&token);
                        if !matches.is_empty() {
                            let idx = this.hash_pr_selected.min(matches.len() - 1);
                            let chosen = matches[idx].clone();
                            this.apply_hash_pr(start_byte, chosen, window, cx);
                            return;
                        }
                    }
                    if this.accept_colon_skill(window, cx) {
                        return;
                    }
                    this.send_current(window, cx);
                }
                InputEvent::Change => {
                    if !this.prompt_history_applying {
                        this.prompt_history_idx = None;
                        this.prompt_history_draft = None;
                    }
                    this.show_slash_menu = false;
                    this.slash_selected = 0;
                    this.at_file_selected = 0;
                    this.hash_pr_selected = 0;
                    if let Some(sid) = this.active_session.as_deref() {
                        this.done_sessions.remove(sid);
                    }
                    let val = this.composer.read(cx).value().trim_start().to_string();
                    if this.slash_dismissed_query.as_deref() != Some(val.as_str()) {
                        this.slash_dismissed_query = None;
                    }
                    let raw_val = this.composer.read(cx).value().to_string();
                    if let Some((_, tok)) = extract_at_token(&raw_val) {
                        if this.at_file_dismissed_token.as_deref() != Some(tok.as_str()) {
                            this.at_file_dismissed_token = None;
                        }
                    } else {
                        this.at_file_dismissed_token = None;
                    }
                    if let Some((_, tok)) = extract_hash_token(&raw_val) {
                        if this.hash_pr_dismissed_token.as_deref() != Some(tok.as_str()) {
                            this.hash_pr_dismissed_token = None;
                        }
                        if this.active_hash_query(cx).is_some() {
                            this.refresh_repo_prs_if_needed(cx);
                        }
                    } else {
                        this.hash_pr_dismissed_token = None;
                    }
                    this.colon_skill_on_change(&raw_val);
                    if this.composer.read(cx).value().is_empty() {
                        this.empty_chat_entered_at = Instant::now();
                        this.empty_hint_phase = 0;
                    }
                    cx.notify();
                }
                _ => {}
            },
        );

        // Listen for chat-relevant backend events (skipping high-frequency server/guard/stats
        // traffic that `ChatWindow` ignores).
        let mut rx = backend.app.bus.subscribe_filtered(
            superviser_backend::events::EventMask::STATUS
                | superviser_backend::events::EventMask::PEERS
                | superviser_backend::events::EventMask::LOAD_PROGRESS
                | superviser_backend::events::EventMask::DISCOVERY
                | superviser_backend::events::EventMask::PROJECTS
                | superviser_backend::events::EventMask::PROVIDERS
                | superviser_backend::events::EventMask::JUDGE
                | superviser_backend::events::EventMask::REASONING
                | superviser_backend::events::EventMask::KNOWLEDGE
                | superviser_backend::events::EventMask::SPEECH
                | superviser_backend::events::EventMask::DOCS
                | superviser_backend::events::EventMask::DOWNLOAD
                | superviser_backend::events::EventMask::ACP
                | superviser_backend::events::EventMask::CHAT
                | superviser_backend::events::EventMask::SUBAGENT
                | superviser_backend::events::EventMask::PR_WATCH
                | superviser_backend::events::EventMask::THREAD
                | superviser_backend::events::EventMask::PROJECT_APPS
                | superviser_backend::events::EventMask::LIMIT_PAUSE,
        );
        cx.spawn_in(window, async move |this, cx| {
            const MAX_DRAIN_BATCH: usize = 256;
            while let Some(first) = rx.recv().await {
                let mut batch = Vec::with_capacity(8);
                batch.push(first);
                while batch.len() < MAX_DRAIN_BATCH {
                    match rx.try_recv() {
                        Ok(next) => batch.push(next),
                        Err(_) => break,
                    }
                }
                if this
                    .update_in(cx, |this, window, cx| {
                        // Coalesce consecutive full-snapshot `ChatEvent::Delta` events for the same
                        // chat within this burst, only skipping an earlier delta when the next one
                        // supersedes every non-empty channel (`content` and/or `reasoning`) it carries.
                        let mut i = 0;
                        while i < batch.len() {
                            if let AppEvent::Chat(ChatEvent::Delta { chat, content, reasoning }) =
                                batch[i].as_ref()
                                && (!content.is_empty() || !reasoning.is_empty())
                                && i + 1 < batch.len()
                                && matches!(
                                    batch[i + 1].as_ref(),
                                    AppEvent::Chat(ChatEvent::Delta {
                                        chat: next_chat,
                                        content: next_content,
                                        reasoning: next_reasoning,
                                    }) if next_chat == chat
                                        && (content.is_empty() || !next_content.is_empty())
                                        && (reasoning.is_empty() || !next_reasoning.is_empty())
                                )
                            {
                                i += 1;
                                continue;
                            }
                            let event = std::sync::Arc::try_unwrap(
                                std::mem::replace(&mut batch[i], std::sync::Arc::new(AppEvent::ProxyStats)),
                            )
                            .unwrap_or_else(|arc| (*arc).clone());
                            this.handle_app_event(event, window, cx);
                            i += 1;
                        }
                    })
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();

        // 1-second tick for elapsed "Working… Xs" timers, live sub-agents, and rotating
        // empty-chat placeholder prompt ideas (every 10 seconds while idle).
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(1)).await;
                let alive = this
                    .update(cx, |this, cx| {
                        let any_subagent_running =
                            this.subagents.iter().any(|s| s.state.is_active());
                        let visible_bg_working =
                            !this.sidebar_collapsed && !this.working_since_by_session.is_empty();
                        let reaped_audio = ux_enhancements::reap_finished_child(&mut this.tts_child)
                            | ux_enhancements::reap_finished_child(&mut this.voice_play_child);
                        let woke_snoozed = this.check_expired_snoozes(cx);
                        let limit_countdown = this.limit_pause_tick_due();
                        let mut should_notify = this.busy
                            || visible_bg_working
                            || any_subagent_running
                            || reaped_audio
                            || woke_snoozed
                            || limit_countdown;
                        let idle_empty_chat = this.blocks.is_empty()
                            && this.active_session.is_none()
                            && !this.busy
                            && this.selected_project.is_some()
                            && this.composer.read(cx).value().is_empty()
                            && this.pending_images.is_empty()
                            && this.active_skill.is_none();
                        if idle_empty_chat {
                            let next_phase =
                                (this.empty_chat_entered_at.elapsed().as_secs() / 10) as usize;
                            if next_phase != this.empty_hint_phase {
                                this.empty_hint_phase = next_phase;
                                should_notify = true;
                            }
                        } else if this.empty_hint_phase != 0 {
                            this.empty_hint_phase = 0;
                        }
                        if should_notify {
                            cx.notify();
                        }
                    })
                    .is_ok();
                if !alive {
                    break;
                }
            }
        })
        .detach();

        let weak_self = cx.entity().downgrade();
        let my_window_id = window.window_handle().window_id();
        let keystroke_sub = cx.intercept_keystrokes(move |event, window, cx| {
            if window.window_handle().window_id() != my_window_id {
                return;
            }
            let handled = weak_self
                .update(cx, |this, cx| {
                    if !this.focus_handle.contains_focused(window, cx)
                        && !(this.is_visible_in_main.get() && window.focused(cx).is_none())
                    {
                        return false;
                    }
                    this.handle_intercept_keystroke(&event.keystroke, window, cx)
                })
                .unwrap_or(false);
            if handled {
                cx.stop_propagation();
            }
        });

        let provider_selected_model: HashMap<SubscriptionProvider, String> =
            SubscriptionProvider::ALL
                .iter()
                .filter_map(|&p| backend.app.subscription_model(p).map(|m| (p, m)))
                .collect();

        let initial_pinned: HashSet<(String, String)> =
            backend.app.all_pinned_chats().into_iter().collect();
        let initial_snoozed: HashMap<(String, String), u64> = backend
            .app
            .all_snoozed_chats()
            .into_iter()
            .map(|(p, c, ts)| ((p, c), ts))
            .collect();
        let sidebar_list_snapshot = std::rc::Rc::new(std::cell::RefCell::new(
            sidebar_list::SidebarListSnapshot::default(),
        ));
        let chat_entity_for_sidebar = cx.entity();
        let snap_for_sidebar = sidebar_list_snapshot.clone();
        let sidebar_list_view = cx.new(|cx| {
            sidebar_list::SidebarListView::new(chat_entity_for_sidebar, snap_for_sidebar, cx)
        });
        let diff_list_snapshot = std::rc::Rc::new(std::cell::RefCell::new(
            diff_review::DiffListSnapshot::default(),
        ));
        let chat_entity_for_diff = cx.entity();
        let snap_for_diff = diff_list_snapshot.clone();
        let diff_list_view = cx.new(|cx| {
            diff_review::DiffListView::new(chat_entity_for_diff, snap_for_diff, cx)
        });
        let file_viewer_code_snapshot = std::rc::Rc::new(std::cell::RefCell::new(
            file_viewer::FileCodeListSnapshot::default(),
        ));
        let file_viewer_code_view = {
            let chat_ent = cx.entity();
            let snap = file_viewer_code_snapshot.clone();
            cx.new(|cx| {
                file_viewer::FileCodeListView::new(
                    chat_ent,
                    file_viewer::FileCodeSource::Dock,
                    snap,
                    cx,
                )
            })
        };
        let file_modal_code_snapshot = std::rc::Rc::new(std::cell::RefCell::new(
            file_viewer::FileCodeListSnapshot::default(),
        ));
        let file_modal_code_view = {
            let chat_ent = cx.entity();
            let snap = file_modal_code_snapshot.clone();
            cx.new(|cx| {
                file_viewer::FileCodeListView::new(
                    chat_ent,
                    file_viewer::FileCodeSource::Modal,
                    snap,
                    cx,
                )
            })
        };
        let file_tree_snapshot = std::rc::Rc::new(std::cell::RefCell::new(
            file_viewer::FileTreeListSnapshot::default(),
        ));
        let file_tree_view = {
            let chat_ent = cx.entity();
            let snap = file_tree_snapshot.clone();
            cx.new(|cx| file_viewer::FileTreeListView::new(chat_ent, snap, cx))
        };
        let terminal_output_snapshot = std::rc::Rc::new(std::cell::RefCell::new(
            terminal_drawer::TerminalOutputSnapshot::default(),
        ));
        let terminal_output_view = {
            let chat_ent = cx.entity();
            let snap = terminal_output_snapshot.clone();
            cx.new(|cx| terminal_drawer::TerminalOutputView::new(chat_ent, snap, cx))
        };
        let show_turn_stats = backend.app.show_turn_stats();
        let mut this = Self {
            backend,
            focus_handle,
            session_focus_handles: HashMap::new(),
            engine,
            provider_probes: SubscriptionProvider::ALL
                .iter()
                .map(|&p| (p, ProviderProbe::unknown(p)))
                .collect(),
            provider_probe_gen: HashMap::new(),
            provider_models: HashMap::new(),
            provider_reasoning_config: HashMap::new(),
            provider_selected_model,
            provider_auth_needed: HashMap::new(),
            provider_usage: HashMap::new(),
            provider_usage_last_failed: HashMap::new(),
            provider_usage_loading: HashSet::new(),
            limit_pauses: HashMap::new(),
            limit_pause_tick_bucket: 0,
            selected_project: selected_project.clone(),
            filter_project: None,
            active_modal: None,
            projects_popout_search,
            _projects_popout_sub: projects_popout_sub,
            projects_popout_selected: 0,
            new_chat_search,
            _new_chat_sub: new_chat_sub,
            new_chat_selected: 0,
            new_project_name_input,
            new_project_kind: superviser_core::project::ProjectKind::Develop,
            new_project_isolation: superviser_core::sandbox::Isolation::default_for_host(),
            _new_project_name_sub: new_project_name_sub,
            show_model_popover: false,
            show_reasoning_popover: false,
            expanded_family_versions: None,
            stale_pin_warning: None,
            show_context_popover: false,
            show_spec_how_explainer: false,
            show_kv_cache_explainer: false,
            show_tokens_explainer: false,
            selected_model,
            sessions: Vec::new(),
            archived: HashSet::new(),
            snoozed: initial_snoozed,
            pinned: initial_pinned,
            show_working_shelf: true,
            show_snoozed: false,
            last_sidebar_order: std::cell::RefCell::new(Vec::new()),
            last_sidebar_shift_at: std::cell::Cell::new(None),
            last_sidebar_user_action_at: None,
            sidebar_filter: SidebarFilter::All,
            sidebar_search_open: false,
            sidebar_filters_open: false,
            sidebar_width: 286.0,
            sidebar_resizing: None,
            sidebar_list_snapshot,
            sidebar_list_view,
            sidebar_partition_gen: 0,
            sidebar_partition_cache: std::cell::RefCell::new(None),
            hovered_sidebar_session: None,
            open_sidebar_menu_session: None,
            mru_sessions: Vec::new(),
            collapsed_projects: HashSet::new(),
            sidebar_group_by_project,
            show_archived: false,
            sidebar_search,
            _sidebar_search_sub: sidebar_search_sub,
            sidebar_search_hits: HashMap::new(),
            sidebar_search_gen: 0,
            active_session: None,
            draft_open: false,
            active_parent_id: None,
            blocks: Vec::new(),
            builtin_msg_count: 0,
            compacting: false,
            pending_compact: None,
            copied_block: None,
            copied_code_key: None,
            usage: None,
            acp_usage_updated_this_turn: false,
            last_turn_metrics: None,
            session_metrics: TurnMetrics::default(),
            turn_stats: Default::default(),
            chat_mode: if initial_desk_mode {
                ChatMode::Desk
            } else {
                ChatMode::Build
            },
            show_desk_drawer: initial_desk_mode,
            desk_tab: DeskDrawerTab::Meetings,
            desk_git_warning_dismissed: false,
            desk_busy: None,
            desk_inspecting_doc: None,
            desk_error: None,
            desk_notice: None,
            desk_notice_gen: 0,
            desk_ticker_active: false,
            desk_playback_ticker_active: false,
            desk_files_gen: 0,
            desk_op_gen: 0,
            desk_audio_gen: 0,
            dictation_ticker_active: false,
            dictating_busy: false,
            dictating_starting: false,
            voice_live_starting: false,
            voice_live_start_stage: None,
            voice_live_engine: voice_live::VoiceLiveEngine::LocalStt,
            voice_live_omni_setup_open: false,
            voice_live_omni_notice: None,
            voice_live_ticker_active: false,
            voice_live_phase: 0.0,
            voice_live_smoothed_level: 0.0,
            voice_live_smart_listen: true,
            voice_live_chimes: true,
            voice_live_checking: false,
            voice_live_partial: None,
            voice_live_pending_confirm: None,
            voice_live_turn_pending_chime: false,
            last_attachment_at: None,
            desk_meetings: Vec::new(),
            desk_audio_files: Vec::new(),
            desk_documents: Vec::new(),
            desk_presentations: Vec::new(),
            desk_selected_meeting: None,
            desk_inspected_doc: None,
            desk_doc_inspect_gen: 0,
            desk_doc_search_gen: 0,
            desk_doc_search_input,
            _desk_doc_search_sub: desk_doc_search_sub,
            desk_confirm_delete_meeting: None,
            desk_confirm_delete_deck: None,
            desk_confirm_clear_summary: false,
            active_presentation: None,
            pres_edit_title_input,
            pres_edit_bullets_input,
            pres_edit_notes_input,
            _pres_edit_notes_sub: pres_edit_notes_sub,
            pres_edit_element_text_input,
            pres_edit_image_caption_input,
            presentation_load_gen: 0,
            desk_detail_gen: 0,
            memory_load_gen: 0,
            desk_notes_flush_seq: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            desk_editing_title: false,
            desk_meeting_title_input,
            _desk_meeting_title_sub: desk_meeting_title_sub,
            desk_meeting_notes_input,
            _desk_meeting_notes_sub: desk_meeting_notes_sub,
            desk_detail_title_input,
            _desk_detail_title_sub: desk_detail_title_sub,
            desk_detail_notes_input,
            _desk_detail_notes_sub: desk_detail_notes_sub,
            desk_filter_input,
            _desk_filter_sub: desk_filter_sub,
            desk_meeting_search_hits: Vec::new(),
            desk_meeting_search_gen: 0,
            desk_meeting_searching: false,
            desk_show_all_meetings: false,
            desk_show_all_docs: false,
            desk_show_all_audio: false,
            desk_show_all_slides: false,
            desk_summary_template: superviser_backend::MeetingSummaryTemplate::Standard,
            desk_transcript_search_input,
            _desk_transcript_search_sub: desk_transcript_search_sub,
            desk_renaming_speaker: None,
            desk_speaker_rename_input,
            _desk_speaker_rename_sub: desk_speaker_rename_sub,
            desk_editing_segment: None,
            desk_segment_edit_input,
            _desk_segment_edit_sub: desk_segment_edit_sub,
            desk_copied_target: None,
            post_edit_check_override: None,
            cached_post_edit_configured: None,
            cached_post_edit_detected: None,
            cached_post_edit_is_lsp: false,
            persistent_shell_overrides: HashMap::new(),
            draft_persistent_shell_override: None,
            cached_persistent_shell_configured: false,
            minimal_context_overrides: HashMap::new(),
            draft_minimal_context_override: None,
            cached_minimal_context_configured: false,
            toolset_overrides: HashMap::new(),
            draft_toolset_override: None,
            cached_toolset_configured: ToolSet::default(),
            edit_mode_overrides: HashMap::new(),
            draft_edit_mode_override: None,
            cached_edit_mode_configured: EditMode::Replace,
            project_config_gen: 0,
            custom_agents: Vec::new(),
            active_goal: None,
            goal_interrupted_recovery: false,
            prompt_context_breakdown: None,
            prompt_breakdown_gen: 0,
            web_search_overrides: HashMap::new(),
            draft_web_search_override: None,
            web_search_provider_overrides: HashMap::new(),
            draft_web_search_provider_override: None,
            cached_web_search_cfg: WebSearchConfig::default(),
            tasks: Vec::new(),
            tasks_expanded: false,
            starting_note: None,
            sessions_error: None,
            pending_send: None,
            pending_harness_switch: None,
            mid_thread_model_warning: None,
            prompt_link: Default::default(),
            pending_handoff: None,
            pending_images: Vec::new(),
            pending_referenced_threads: Vec::new(),
            pending_pasted_texts: Vec::new(),
            pending_secrets: Vec::new(),
            queued_dispatch_secrets: None,
            active_dispatch_secrets: Vec::new(),
            pending_quotes: Vec::new(),
            pending_voice_drafts: Vec::new(),
            thread_groups,
            thread_group_style_editing: None,
            show_new_group_input: false,
            new_group_input,
            _new_group_input_sub: new_group_input_sub,
            enhancing_prompt: false,
            enhance_gen: 0,
            pre_enhance_draft: None,
            show_custom_enhance_editor: false,
            custom_enhance_input,
            tts_child: None,
            voice_play_child: None,
            desk_inspected_cache: HashMap::new(),
            show_side_chat: false,
            side_chat_focus: None,
            side_chat_messages: Vec::new(),
            side_chat_busy: false,
            side_chat_gen: 0,
            side_chat_input,
            _side_chat_input_sub: side_chat_input_sub,
            prompt_stash: Vec::new(),
            stash_selected: 0,
            recent_switcher_selected: 0,
            attach_notice: None,
            next_image_id: 1,
            confirm_delete_chat: None,
            is_visible_in_main: std::cell::Cell::new(eager_init),
            cmd_held: false,
            composer,
            scroll_handle: ScrollHandle::new(),
            auto_scroll: true,
            last_offset_y: px(0.0),
            busy: false,
            working_since: None,
            working_phase: WorkingPhase::ReadingPrompt,
            working_since_by_session: HashMap::new(),
            working_phase_by_session: HashMap::new(),
            pending_approvals_by_session: HashMap::new(),
            done_sessions: HashSet::new(),
            errored_sessions: HashSet::new(),
            thread_ui_states: HashMap::new(),
            toast: None,
            slash_menu_scroll: ScrollHandle::new(),
            creating_session: false,
            sending_pre_turn: false,
            buffered_events: Vec::new(),
            loading_chat_gen: None,
            loading_chat_events: Vec::new(),
            acp_live_blocks: HashMap::new(),
            acp_bg_updates: HashMap::new(),
            chat_gen: 0,
            list_gen: 0,
            builtin_refresh_gen: HashMap::new(),
            send_gen: 0,
            last_dispatch_gen: 0,
            active_send_cancel: None,
            active_send_loading_model: None,
            next_block_id: 1,
            model_explanations: HashMap::new(),
            skills: Vec::new(),
            active_skill: None,
            show_slash_menu: false,
            slash_selected: 0,
            slash_dismissed_query: None,
            show_skills_panel: false,
            confirm_delete_skill: None,
            skill_editor: None,
            skill_drafting: false,
            skill_notice: None,
            show_memory_panel: false,
            cached_project_memory: None,
            memory_input,
            _memory_input_sub: memory_input_sub,
            memory_notice: None,
            confirm_clear_memory: false,
            learning_memory: false,
            workspace_trust: superviser_backend::agent::ProjectWorkspaceTrustStatus::NoProjectConfig,
            workspace_trust_dismissed_project: None,
            mcp_busy: false,
            cached_global_mcp_servers: superviser_backend::list_global_mcp_servers(),
            git_status: None,
            git_pr_snapshot: None,
            git_branches: Vec::new(),
            new_branch_input,
            _new_branch_sub: new_branch_sub,
            draft_worktree_mode: WorktreeMode::Auto,
            show_worktree_explainer: false,
            git_gen: 0,
            git_op_gen: 0,
            git_panel: None,
            git_busy: None,
            git_drafting: false,
            git_notice: None,
            git_notice_copied: false,
            confirm_git_merge: None,
            confirm_git_ship: false,
            pr_watch_busy: false,
            subagents: Vec::new(),
            inspected_subagent: None,
            subagent_full_view: false,
            expanded_subagent_steps: HashSet::new(),
            subagent_followup_input,
            _subagent_followup_sub: subagent_followup_sub,
            subagent_followup_error: None,
            patch_previews: HashMap::new(),
            patch_busy: HashSet::new(),
            patch_three_way_ready: HashSet::new(),
            patch_notice: HashMap::new(),
            expanded_patch_preview: HashSet::new(),
            confirm_discard_subagent_patch: None,
            expanded_full_diffs: HashSet::new(),
            workspace_files: Vec::new(),
            workspace_files_project: None,
            workspace_files_root: None,
            workspace_files_loaded: false,
            workspace_files_gen: 0,
            at_file_selected: 0,
            at_file_dismissed_token: None,
            repo_prs: Vec::new(),
            repo_prs_project: None,
            repo_prs_root: None,
            repo_prs_loaded_at: None,
            repo_prs_loading: false,
            repo_prs_error: None,
            repo_prs_gen: 0,
            hash_pr_selected: 0,
            hash_pr_dismissed_token: None,
            colon_skill: Default::default(),
            hash_pr_scroll: ScrollHandle::new(),
            known_pr_mentions: HashMap::new(),
            known_pr_mentions_project: None,
            prompt_history_idx: None,
            prompt_history_draft: None,
            prompt_history_applying: false,
            queued_followups: Vec::new(),
            queue_paused: false,
            send_queued_after_stop: None,
            checkpoints: HashSet::new(),
            can_redo: false,
            checkpoint_busy: false,
            rewind_menu_msg: None,
            citations_by_msg: HashMap::new(),
            expanded_citation: None,
            expanded_citation_full: None,
            loading_citation_full: None,
            citation_full_gen: 0,
            expanded_consulted_msgs: HashSet::new(),
            show_diff_drawer: false,
            diff_scope: DiffScope::WorkingTree,
            diff_report: None,
            diff_loading: false,
            diff_gen: 0,
            diff_error: None,
            diff_expanded_files: HashSet::new(),
            diff_copied_path: None,
            diff_confirm_discard: None,
            confirm_delete_project_app: None,
            diff_untruncated_files: HashSet::new(),
            diff_show_filter: false,
            diff_split_view: false,
            diff_precomputed_cache: HashMap::new(),
            diff_precompute_in_flight: HashSet::new(),
            diff_list_snapshot,
            diff_list_view,
            diff_expanded_context: HashMap::new(),
            diff_review_comments: Vec::new(),
            diff_comment_draft_target: None,
            diff_comment_input,
            _diff_comment_sub: diff_comment_sub,
            diff_comment_next_id: 0,
            diff_filter_input,
            _diff_filter_sub: diff_filter_sub,
            diff_drawer_width: 400.0,
            diff_resizing: None,
            right_dock_tab: file_viewer::RightDockTab::Workspace,
            right_dock_expanded: false,
            show_files_viewer: false,
            show_preview_panel: false,
            files_filter_input,
            _files_filter_sub: files_filter_sub,
            viewed_file: None,
            file_viewer_loading: None,
            file_viewer_error: None,
            file_viewer_gen: 0,
            file_viewer_untruncated: false,
            file_viewer_code_snapshot,
            file_viewer_code_view,
            file_modal_code_snapshot,
            file_modal_code_view,
            file_tree_snapshot,
            file_tree_view,
            file_modal_gen: 0,
            file_modal_editor,
            pending_user_questions_by_session: HashMap::new(),
            ask_user_other_input,
            _ask_user_other_sub: ask_user_other_sub,
            split_thread_pane: None,
            split_pane_gen: 0,
            split_pane_refresh_pending: false,
            show_terminal_drawer: false,
            terminal_drawer_height: 220.0,
            terminal_resizing: None,
            terminal_tabs: Vec::new(),
            active_terminal_tab: None,
            terminal_next_tab_id: 0,
            terminal_cmd_input,
            _terminal_cmd_sub: terminal_cmd_sub,
            show_terminal_search: false,
            terminal_search_input,
            _terminal_search_sub: terminal_search_sub,
            terminal_search_idx: 0,
            terminal_output_snapshot,
            terminal_output_view,
            preview_url_input,
            _preview_url_sub: preview_url_sub,
            detected_preview_urls: Vec::new(),
            active_preview_url: None,
            preview_probe: None,
            preview_loading: false,
            preview_gen: 0,
            preview_target: None,
            preview_dismissed_auto: false,
            preview_show_source: false,
            preview_auto_refresh: false,
            preview_web_change_stamp: None,
            preview_source_text: None,
            preview_error: None,
            project_apps: Vec::new(),
            project_apps_gen: 0,
            html_preview_host: std::rc::Rc::new(std::cell::RefCell::new(
                html_preview::NativeHtmlPreview::new(),
            )),
            doc_preview_webview_active: false,
            cached_discovered_scripts: HashMap::new(),
            scripts_discover_gen: 0,
            session_snapshot_cache: HashMap::new(),
            git_last_refreshed: None,
            show_info_panel: !initial_desk_mode,
            info_panel_before_desk: initial_desk_mode.then_some(true),
            info_panel_last_rendered: std::cell::Cell::new(None),
            system_metrics: None,
            show_transcript_find: false,
            transcript_find_input,
            _transcript_find_sub: transcript_find_sub,
            transcript_find_idx: 0,
            block_content_tops: std::rc::Rc::new(std::cell::RefCell::new(HashMap::new())),
            minimap_items_cache: std::cell::RefCell::new(None),
            minimap_last_visible_turns: std::cell::RefCell::new((Vec::new(), None)),
            minimap_hover_idx: None,
            minimap_rail_hovered: false,
            minimap_rail_bounds: std::rc::Rc::new(std::cell::Cell::new(None)),
            file_open_error: None,
            expanded_work_groups: HashSet::new(),
            expanded_cli_groups: HashSet::new(),
            tool_visibility: turn_folding::ToolCallVisibility::ShowAll,
            show_turn_stats,
            expanded_turn_folds: HashSet::new(),
            expanded_user_prompts: HashSet::new(),
            visible_turn_window: Some(turn_folding::DEFAULT_VISIBLE_TURNS),
            command_palette_search,
            _command_palette_sub: command_palette_sub,
            command_palette_selected: 0,
            command_palette_last_mouse: None,
            command_palette_scroll: ScrollHandle::new(),
            projects_popout_scroll: ScrollHandle::new(),
            new_chat_modal_scroll: ScrollHandle::new(),
            sidebar_collapsed: false,
            renaming_session: None,
            rename_session_input,
            _rename_session_sub: rename_session_sub,
            last_esc_stop_prompt: None,
            show_judge_explainer: false,
            show_isolation_explainer: false,
            empty_chat_entered_at: Instant::now(),
            empty_hint_phase: 0,
            isolation_choices: HashMap::new(),
            stream_notify_pending: false,
            initial_probes_started: false,
            pending_restore_scroll_y: None,
            pending_jump_block: None,
            optimistic_chat_titles: HashMap::new(),
            optimistic_title_seq: 0,
            mentioned_files_cache: std::cell::RefCell::new(HashMap::new()),
            project_file_cache: std::cell::RefCell::new(HashMap::new()),
            image_rel_cache: std::cell::RefCell::new(HashMap::new()),
            cached_installed_editors: None,
            editors_probe_at: None,
            pending_fs_probes: std::cell::RefCell::new(PendingFsProbes::default()),
            fs_probe_gen: std::cell::Cell::new(0),
            visual_parts_cache: std::cell::RefCell::new(HashMap::new()),
            explained_cmd_cache: std::cell::RefCell::new(HashMap::new()),
            turn_folds_cache: std::cell::RefCell::new(None),
            turn_edit_summaries_cache: std::cell::RefCell::new(None),
            context_breakdown_cache: std::cell::RefCell::new(None),
            _composer_sub: composer_sub,
            _keystroke_sub: keystroke_sub,
        };
        this.refresh_limit_pauses();

        if eager_init {
            this.ensure_initialized(cx);
        }
        this
    }

    /// Hides the native embedded HTML preview view (called when leaving Chat mode or closing Preview).
    pub fn hide_native_preview(&self) {
        if let Ok(mut host) = self.html_preview_host.try_borrow_mut() {
            host.hide();
        }
    }

    /// Takes keyboard focus back from the native HTML preview, so GPUI text fields get keys
    /// again after the user clicked into the preview. Call on any mouse-down over GPUI content.
    pub fn release_native_preview_keyboard_focus(&self) {
        if let Ok(host) = self.html_preview_host.try_borrow() {
            host.release_keyboard_focus();
        }
    }

    /// Runs initial workspace, provider, session, and Git probes once when the Chat view first
    /// becomes active, avoiding unnecessary startup work while launching in Server Mode.
    pub fn ensure_initialized(&mut self, cx: &mut Context<Self>) {
        if self.initial_probes_started {
            return;
        }
        self.initial_probes_started = true;
        self.refresh_project_config_async(cx);
        self.refresh_project_memory(cx);
        self.probe_subscription_providers(cx);
        self.start_system_metrics_polling(cx);
        if self.selected_project.is_some() {
            if self.chat_mode.is_desk() {
                self.refresh_desk_files(cx);
            }
            self.refresh_workspace_files(cx);
            self.refresh_project_scripts(cx);
            self.refresh_isolation_choices(cx);
            self.refresh_sessions(cx);
            self.refresh_git(true, cx);
        }
    }

    fn start_system_metrics_polling(&mut self, cx: &mut Context<Self>) {
        let tokio_handle = self.backend.tokio.handle().clone();
        cx.spawn(async move |this, cx| {
            let collector = Arc::new(std::sync::Mutex::new(
                superviser_core::hardware::SystemMetricsCollector::new(),
            ));
            let mut first_sample = true;
            loop {
                let (should_sample, workspace_path) = match this.update(cx, |this, _| {
                    let visible = this
                        .info_panel_last_rendered
                        .get()
                        .is_some_and(|t| t.elapsed() < Duration::from_secs(6));
                    (first_sample || visible, this.project_root())
                }) {
                    Ok(val) => val,
                    Err(_) => break,
                };

                if should_sample {
                    let col = collector.clone();
                    let (tx, rx) = tokio::sync::oneshot::channel();
                    tokio_handle.spawn(async move {
                        let res = tokio::task::spawn_blocking(move || {
                            let mut guard = col.lock().unwrap_or_else(|e| e.into_inner());
                            guard.sample(workspace_path.as_deref())
                        })
                        .await
                        .ok();
                        if let Some(metrics) = res {
                            let _ = tx.send(metrics);
                        }
                    });
                    if let Ok(metrics) = rx.await {
                        let alive = this
                            .update(cx, |this, cx| {
                                this.system_metrics = Some(metrics);
                                let visible = this
                                    .info_panel_last_rendered
                                    .get()
                                    .is_some_and(|t| t.elapsed() < Duration::from_secs(6));
                                if visible || first_sample {
                                    cx.notify();
                                }
                            })
                            .is_ok();
                        if !alive {
                            break;
                        }
                    }
                    first_sample = false;
                }

                cx.background_executor().timer(Duration::from_secs(3)).await;
            }
        })
        .detach();
    }

    pub(super) fn probe_subscription_providers(&mut self, cx: &mut Context<Self>) {
        let mut gens: HashMap<SubscriptionProvider, u64> = HashMap::new();
        for &p in SubscriptionProvider::ALL {
            let entry = self.provider_probe_gen.entry(p).or_insert(0);
            *entry = entry.wrapping_add(1);
            gens.insert(p, *entry);
        }
        let app = self.backend.app.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let results = tokio::task::spawn_blocking(move || {
                SubscriptionProvider::ALL
                    .iter()
                    .map(|&p| {
                        let probe = providers::probe(p);
                        let cli_models: Vec<AcpModelOption> = if probe.is_signed_in() {
                            providers::probe_cli_models(p)
                                .into_iter()
                                .map(|m| AcpModelOption {
                                    id: m.id,
                                    name: m.name,
                                    description: m.description,
                                })
                                .collect()
                        } else {
                            Vec::new()
                        };
                        (p, probe, cli_models)
                    })
                    .collect::<Vec<_>>()
            })
            .await
            .unwrap_or_default();
            if results
                .iter()
                .any(|(p, probe, _)| *p == SubscriptionProvider::Antigravity && probe.can_launch())
            {
                app.seed_default_subscription_providers(&[SubscriptionProvider::Antigravity]);
            }
            let _ = tx.send(results);
        });
        cx.spawn(async move |this, cx| {
            if let Ok(results) = rx.await {
                let _ = this.update(cx, |this, cx| {
                    for (provider, probe, cli_models) in results {
                        if this.provider_probe_gen.get(&provider).copied()
                            != gens.get(&provider).copied()
                        {
                            continue;
                        }
                        let auth_needed = probe.auth == ProviderAuthState::SignedOut;
                        this.provider_probes.insert(provider, probe);
                        if auth_needed {
                            this.provider_auth_needed.insert(provider, true);
                        } else if !cli_models.is_empty() {
                            this.provider_auth_needed.insert(provider, false);
                        }
                        if !cli_models.is_empty()
                            && this
                                .provider_models
                                .get(&provider)
                                .is_none_or(Vec::is_empty)
                        {
                            this.provider_models.insert(provider, cli_models);
                            if this.engine == ChatEngine::Subscription(provider) {
                                this.check_stale_pin_for_provider(provider);
                            }
                        }
                    }
                    // Refresh unified sidebar now that we know which enabled subscription
                    // providers are installed and signed in.
                    if this.selected_project.is_some()
                        || !this
                            .backend
                            .app
                            .settings
                            .lock_or_recover()
                            .projects
                            .is_empty()
                    {
                        this.refresh_sessions(cx);
                    }
                    this.refresh_enabled_provider_usage(false, cx);
                    cx.notify();
                });
            }
        })
        .detach();
    }

    pub(super) fn launch_provider_login(
        &mut self,
        provider: SubscriptionProvider,
        cx: &mut Context<Self>,
    ) {
        self.backend
            .app
            .engines
            .stop_backend(AcpBackend::from_subscription_provider(provider));
        let app = self.backend.app.clone();
        let paths = app.paths.clone();
        let vm_workspace = self
            .selected_project
            .as_deref()
            .and_then(|id| app.project(id))
            .filter(|pr| pr.isolation == Isolation::LinuxVm)
            .map(|pr| pr.main().to_path_buf())
            .filter(|_| {
                superviser_core::sandbox::container::ExternalHarnessVm::supports(provider)
                    && superviser_core::sandbox::backend(Isolation::LinuxVm)
                        .available()
                        .is_ok()
            });
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            if vm_workspace.is_some() {
                app.start_egress_proxy().await;
            }
            let res = tokio::task::spawn_blocking(move || {
                if let Some(ws) = vm_workspace {
                    providers::launch_container_login(provider, &paths, &ws)
                } else {
                    providers::launch_login(provider, &paths)
                }
            })
            .await
            .unwrap_or_else(|e| Err(anyhow::anyhow!("login task failed: {e}")))
            .map_err(|e| format!("{e:#}"));
            let _ = tx.send(res);
        });
        let origin_gen = self.chat_gen;
        cx.spawn(async move |this, cx| {
            if let Ok(Err(err)) = rx.await {
                let _ = this.update(cx, |this, cx| {
                    if this.chat_gen == origin_gen {
                        this.blocks.push(ChatBlock::StatusNote {
                            text: format!("Could not launch {} login: {err}", provider.label()),
                            is_error: true,
                        });
                        cx.notify();
                    }
                });
            }
        })
        .detach();
    }

    pub(super) fn probe_provider_auth(
        &mut self,
        provider: SubscriptionProvider,
        cx: &mut Context<Self>,
    ) {
        let gen_entry = self.provider_probe_gen.entry(provider).or_insert(0);
        *gen_entry = gen_entry.wrapping_add(1);
        let my_gen = *gen_entry;
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let (probe, cli_models) = tokio::task::spawn_blocking(move || {
                let probe = providers::probe(provider);
                let models = if probe.is_signed_in() {
                    providers::probe_cli_models(provider)
                        .into_iter()
                        .map(|m| AcpModelOption {
                            id: m.id,
                            name: m.name,
                            description: m.description,
                        })
                        .collect()
                } else {
                    Vec::new()
                };
                (probe, models)
            })
            .await
            .unwrap_or_else(|_| (ProviderProbe::unknown(provider), Vec::new()));
            let _ = tx.send((probe, cli_models));
        });
        cx.spawn(async move |this, cx| {
            if let Ok((probe, cli_models)) = rx.await {
                let _ = this.update(cx, |this, cx| {
                    if this.provider_probe_gen.get(&provider).copied() != Some(my_gen) {
                        return;
                    }
                    let auth = probe.auth;
                    this.provider_probes.insert(provider, probe);
                    if !cli_models.is_empty()
                        && this
                            .provider_models
                            .get(&provider)
                            .is_none_or(Vec::is_empty)
                    {
                        this.provider_models.insert(provider, cli_models);
                    }
                    match auth {
                        ProviderAuthState::SignedIn => {
                            this.provider_auth_needed.insert(provider, false);
                            if this.engine == ChatEngine::Subscription(provider)
                                && this
                                    .sessions_error
                                    .as_deref()
                                    .is_some_and(superviser_backend::acp::is_auth_required_error)
                            {
                                this.sessions_error = None;
                            }
                            this.provider_usage_last_failed.remove(&provider);
                            this.refresh_provider_usage(provider, false, cx);
                            cx.notify();
                        }
                        ProviderAuthState::SignedOut => {
                            this.provider_auth_needed.insert(provider, true);
                            this.provider_usage.remove(&provider);
                            this.provider_usage_last_failed.remove(&provider);
                            cx.notify();
                        }
                        ProviderAuthState::NotInstalled
                        | ProviderAuthState::AdapterMissing
                        | ProviderAuthState::Unknown => {
                            cx.notify();
                        }
                    }
                });
            }
        })
        .detach();
    }

    pub(super) fn refresh_enabled_provider_usage(
        &mut self,
        force: bool,
        cx: &mut Context<Self>,
    ) {
        let mut providers_to_check = self.backend.app.enabled_subscription_providers();
        if let Some(active) = self.engine.subscription()
            && !providers_to_check.contains(&active)
        {
            providers_to_check.push(active);
        }
        for provider in providers_to_check {
            self.refresh_provider_usage(provider, force, cx);
        }
    }

    pub(super) fn refresh_provider_usage(
        &mut self,
        provider: SubscriptionProvider,
        force: bool,
        cx: &mut Context<Self>,
    ) {
        const CACHE_TTL_SECS: i64 = 60;
        const FAILURE_BACKOFF_SECS: i64 = 300;
        if self.provider_usage_loading.contains(&provider) {
            return;
        }
        if self.provider_auth_needed.get(&provider).copied().unwrap_or(false) {
            return;
        }
        if let Some(probe) = self.provider_probes.get(&provider)
            && matches!(
                probe.auth,
                ProviderAuthState::NotInstalled
                    | ProviderAuthState::AdapterMissing
                    | ProviderAuthState::SignedOut
            )
        {
            return;
        }
        let now_unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs() as i64);
        if !force {
            if let Some(existing) = self.provider_usage.get(&provider)
                && now_unix.saturating_sub(existing.fetched_at_unix) < CACHE_TTL_SECS
            {
                return;
            }
            if let Some(&failed_at) = self.provider_usage_last_failed.get(&provider)
                && now_unix.saturating_sub(failed_at) < FAILURE_BACKOFF_SECS
            {
                return;
            }
        }

        let plan_hint = self
            .provider_probes
            .get(&provider)
            .and_then(|p| p.detail.clone());
        self.provider_usage_loading.insert(provider);
        cx.notify();

        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let limits = providers::fetch_usage_limits(provider, plan_hint).await;
            let _ = tx.send(limits);
        });
        cx.spawn(async move |this, cx| {
            let result = rx.await.ok().flatten();
            let done_unix = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_secs() as i64);
            let _ = this.update(cx, |this, cx| {
                this.provider_usage_loading.remove(&provider);
                if let Some(limits) = result {
                    this.provider_usage.insert(provider, limits);
                    this.provider_usage_last_failed.remove(&provider);
                } else {
                    this.provider_usage_last_failed.insert(provider, done_unix);
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub fn use_subscription(
        &mut self,
        provider: SubscriptionProvider,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.backend.app.is_subscription_provider_enabled(provider) {
            let _ = self
                .backend
                .app
                .set_subscription_provider_enabled(provider, true);
        }
        self.switch_engine(ChatEngine::Subscription(provider), window, cx);
    }

    pub(super) fn retry_provider_connection(
        &mut self,
        provider: SubscriptionProvider,
        cx: &mut Context<Self>,
    ) {
        self.provider_auth_needed.insert(provider, false);
        self.sessions_error = None;
        self.backend
            .app
            .engines
            .stop_backend(AcpBackend::from_subscription_provider(provider));
        self.probe_provider_auth(provider, cx);
        self.refresh_sessions(cx);
        cx.notify();
    }


    /// Model, thinking, context, speculative-decoding, and unload controls rendered inside the
    /// unified window toolbar when in Chat Mode.
    pub fn render_toolbar_controls(&self, cx: &mut Context<Self>) -> Option<gpui_kit::AnyElement> {
        let is_dark = cx.theme().mode == ThemeMode::Dark;
        let p = palette(is_dark);
        let loaded = self.backend.app.models();
        let context_bd = self.context_breakdown();
        let is_subscription = self.engine.is_subscription();
        let selected_is_running = !is_subscription
            && self.selected_model.as_deref().is_some_and(|id| {
                loaded
                    .iter()
                    .any(|m| m.id == id && matches!(m.state, LoadState::Running { .. }))
            });
        let selected_spec_badge = if is_subscription {
            None
        } else {
            self.selected_model.as_deref().and_then(|id| {
                loaded.iter().find_map(|m| {
                    if m.id == id && matches!(m.state, LoadState::Running { .. }) {
                        m.speculative.clone()
                    } else {
                        None
                    }
                })
            })
        };

        let composer_visible =
            self.active_session.is_some() || self.draft_open || self.selected_project.is_some();

        if context_bd.is_none() && composer_visible && !selected_is_running {
            return None;
        }

        Some(
            h_flex()
                .flex_shrink_0()
                .gap_1p5()
                .items_center()
                .when_some(context_bd.as_ref(), |row, bd| {
                    row.child(self.render_context_popover(
                        bd,
                        selected_is_running,
                        selected_spec_badge.clone(),
                        p,
                        is_dark,
                        cx,
                    ))
                })
                .when(!composer_visible, |row| {
                    row.child(self.render_model_thinking_popover(&loaded, false, p, cx))
                        .child(self.render_reasoning_popover(false, p, cx))
                })
                .when(selected_is_running, |row| {
                    let mid = self.selected_model.clone();
                    let unload_tip = mid
                        .as_deref()
                        .map(|id| format!("Unload {} to free memory", self.model_name(id)))
                        .unwrap_or_else(|| "Unload the running model to free memory".into());
                    row.child(
                        Button::new("toolbar-unload")
                            .ghost()
                            .small()
                            .icon(IconName::Eject)
                            .tooltip(unload_tip)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if this.busy {
                                    this.stop_current(cx);
                                }
                                this.backend.spawn_unload_model(mid.clone());
                            })),
                    )
                })
                .into_any_element(),
        )
    }
    pub(super) fn refresh_isolation_choices(&mut self, cx: &mut Context<Self>) {
        let Some(pid) = self.selected_project.clone() else {
            return;
        };
        let Some(proj) = self.backend.app.project(&pid) else {
            return;
        };
        let main_dir = proj.main().to_path_buf();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let res = tokio::task::spawn_blocking(move || sandbox::choices(&main_dir)).await;
            if let Ok(choices) = res {
                let _ = tx.send(choices);
            }
        });
        cx.spawn(async move |this, cx| {
            if let Ok(choices) = rx.await {
                let _ = this.update(cx, |this, cx| {
                    this.isolation_choices.insert(pid, choices);
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn set_active_project_isolation(&mut self, isolation: Isolation, cx: &mut Context<Self>) {
        let Some(pid) = self.selected_project.clone() else {
            return;
        };
        if self
            .backend
            .app
            .project(&pid)
            .is_none_or(|p| p.isolation == isolation)
        {
            return;
        }
        let app = self.backend.app.clone();
        let pid_save = pid.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let res = tokio::task::spawn_blocking(move || {
                app.update_project(&pid_save, |proj| proj.isolation = isolation)
                    .map_err(|e| format!("{e:#}"))
            })
            .await;
            let mapped = match res {
                Ok(inner) => inner,
                Err(e) => Err(format!("Task failed: {e}")),
            };
            let _ = tx.send(mapped);
        });
        let origin_project = self.selected_project.clone();
        cx.spawn(async move |this, cx| {
            if let Ok(result) = rx.await {
                let _ = this.update(cx, |this, cx| {
                    if this.selected_project != origin_project {
                        return;
                    }
                    match result {
                        Ok(_) => {
                            this.refresh_persistent_shell();
                            this.refresh_minimal_context();
                            this.refresh_isolation_choices(cx);
                        }
                        Err(err) => {
                            this.blocks.push(ChatBlock::StatusNote {
                                text: format!("Couldn't switch isolation backend: {err}"),
                                is_error: true,
                            });
                            this.scroll_if_following();
                        }
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }

    pub(super) fn open_linux_vm_installer(&mut self, cx: &mut Context<Self>) {
        if superviser_core::sandbox::container::can_auto_install() {
            if let Err(err) = self
                .backend
                .app
                .start_container_install_on(self.backend.tokio.handle())
            {
                self.blocks.push(ChatBlock::StatusNote {
                    text: format!("Couldn't start Linux VM install: {err:#}"),
                    is_error: true,
                });
                self.scroll_if_following();
            }
            cx.notify();
            return;
        }
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let url = sandbox::container::installer_url().await;
            let res = files::open_url(&url).map_err(|e| format!("{e}"));
            let _ = tx.send(res);
        });
        cx.spawn(async move |this, cx| {
            if let Ok(Err(err)) = rx.await {
                let _ = this.update(cx, |this, cx| {
                    this.blocks.push(ChatBlock::StatusNote {
                        text: format!("Couldn't open Linux VM installer link: {err}"),
                        is_error: true,
                    });
                    this.scroll_if_following();
                    cx.notify();
                });
            }
        })
        .detach();
    }

    pub(super) fn active_project(&self) -> Option<Project> {
        self.selected_project
            .as_deref()
            .and_then(|pid| self.backend.app.project(pid))
    }

    fn set_active_project_network(&mut self, network: Network, cx: &mut Context<Self>) {
        let Some(pid) = self.selected_project.clone() else {
            return;
        };
        if self
            .backend
            .app
            .project(&pid)
            .is_none_or(|p| p.network == network)
        {
            return;
        }
        let app = self.backend.app.clone();
        let pid_save = pid.clone();
        let origin_project = self.selected_project.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let res = tokio::task::spawn_blocking(move || {
                app.update_project(&pid_save, |proj| proj.network = network)
            })
                .await
                .map_err(|e| format!("{e}"))
                .and_then(|r| r.map_err(|e| format!("{e:#}")));
            let _ = tx.send(res);
        });
        cx.spawn(async move |this, cx| {
            let Ok(res) = rx.await else { return };
            let _ = this.update(cx, |this, cx| {
                if this.selected_project != origin_project {
                    return;
                }
                if let Err(err) = res {
                    this.blocks.push(ChatBlock::StatusNote {
                        text: format!("Couldn't update project network setting: {err}"),
                        is_error: true,
                    });
                } else {
                    this.refresh_web_search();
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn set_active_project_approvals(&mut self, approvals: Approvals, cx: &mut Context<Self>) {
        let Some(pid) = self.selected_project.clone() else {
            return;
        };
        if self
            .backend
            .app
            .project(&pid)
            .is_none_or(|p| p.approvals == approvals)
        {
            return;
        }
        let app = self.backend.app.clone();
        let pid_save = pid.clone();
        let origin_project = self.selected_project.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let app_save = app.clone();
            let res = tokio::task::spawn_blocking(move || {
                app_save.update_project(&pid_save, |proj| proj.approvals = approvals)
            })
            .await
            .map_err(|e| format!("{e}"))
            .and_then(|r| r.map_err(|e| format!("{e:#}")));
            if res.is_ok() {
                app.sync_judge().await;
            }
            let _ = tx.send(res);
        });
        cx.spawn(async move |this, cx| {
            let Ok(res) = rx.await else { return };
            let _ = this.update(cx, |this, cx| {
                if this.selected_project != origin_project {
                    return;
                }
                if let Err(err) = res {
                    this.blocks.push(ChatBlock::StatusNote {
                        text: format!("Couldn't update project approvals setting: {err}"),
                        is_error: true,
                    });
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Quiet centered starter suggestions shown under the composer when the project folder is empty.
    fn render_empty_project_starters(
        &self,
        p: crate::theme::Palette,
        is_dark: bool,
        cx: &mut Context<Self>,
    ) -> Div {
        let chip_bg = if is_dark { p.surface_subtle } else { p.panel };
        v_flex()
            .w_full()
            .pt_3()
            .gap_2()
            .items_center()
            .child(
                div()
                    .text_xs()
                    .text_color(p.muted.opacity(0.85))
                    .child("Empty folder — pick an idea to get started:"),
            )
            .child(
                h_flex()
                    .w_full()
                    .flex_wrap()
                    .justify_center()
                    .gap_1p5()
                    .children(EMPTY_PROJECT_STARTERS.iter().enumerate().map(|(i, item)| {
                        let prompt = item.prompt;
                        let hint = item.hint;
                        h_flex()
                            .id(("empty-project-starter", i))
                            .cursor_pointer()
                            .px_2p5()
                            .py(px(5.0))
                            .gap_1p5()
                            .items_center()
                            .rounded(crate::design::radius::MD)
                            .bg(chip_bg)
                            .border_1()
                            .border_color(p.line.opacity(0.85))
                            .hover(move |d| d.bg(p.hover).border_color(p.accent.opacity(0.55)))
                            .tooltip(move |w, cx| {
                                build_info_tooltip(
                                    item.label,
                                    hint,
                                    Vec::new(),
                                    "Click to fill the chat input",
                                    w,
                                    cx,
                                )
                            })
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.composer.update(cx, |s, cx| {
                                    s.set_value(prompt, window, cx);
                                    s.focus(window, cx);
                                });
                                cx.notify();
                            }))
                            .child(
                                Icon::new(item.icon)
                                    .size(px(12.5))
                                    .flex_shrink_0()
                                    .text_color(p.muted),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(p.text.opacity(0.9))
                                    .child(item.label),
                            )
                    })),
            )
    }

    fn render_hero_project_switcher(
        &self,
        pr: &Project,
        p: crate::theme::Palette,
        is_dark: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let projects = self.backend.app.settings.lock_or_recover().projects.clone();
        let active_id = pr.id.clone();
        let active_folder = pr.main().to_path_buf();
        let entity = cx.entity().clone();
        let entity_add = entity.clone();
        let trigger = HeroProjectTrigger {
            label: pr.name.clone().into(),
            text_color: p.accent,
            hover_bg: p.chip,
            selected: false,
        };

        Popover::new("hero-project-switcher-pop")
            .anchor(Anchor::TopLeft)
            .arrow(true)
            .trigger(trigger)
            .content(move |_, _, cx| {
                let pop_state = cx.entity().downgrade();
                let pop_add = pop_state.clone();
                let pop_open = pop_state.clone();
                let entity = entity.clone();
                let entity_add = entity_add.clone();
                let active_folder = active_folder.clone();
                let active_id = active_id.clone();
                let projects = projects.clone();
                v_flex()
                    .w(px(300.0))
                    .gap_1p5()
                    .child(
                        div()
                            .px_1()
                            .text_xs()
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .text_color(p.muted)
                            .child("Switch project"),
                    )
                    .child(
                        div()
                            .id("hero-project-switcher-scroll")
                            .max_h(px(260.0))
                            .overflow_y_scroll()
                            .child(
                                v_flex()
                                    .gap_0p5()
                                    .children(projects.into_iter().enumerate().map(|(i, item)| {
                                        let is_active = item.id == active_id;
                                        let pid = item.id.clone();
                                        let ent = entity.clone();
                                        let pop_pick = pop_state.clone();
                                        let monogram = project_monogram(&item.name);
                                        let (badge_bg, badge_fg) =
                                            project_badge_colors(&item.id, is_dark);
                                        let path_str = item.main().display().to_string();
                                        h_flex()
                                            .id(("hero-proj-pick", i))
                                            .w_full()
                                            .cursor_pointer()
                                            .px_2()
                                            .py_1p5()
                                            .gap_2()
                                            .items_center()
                                            .rounded(px(6.0))
                                            .when(is_active, |row| row.bg(p.chip))
                                            .hover(move |row| row.bg(p.chip))
                                            .on_click(move |_, window, cx| {
                                                if let Some(pop) = pop_pick.upgrade() {
                                                    pop.update(cx, |s, cx| s.dismiss(window, cx));
                                                }
                                                ent.update(cx, |this, cx| {
                                                    this.start_new_chat_in_project(
                                                        pid.clone(),
                                                        window,
                                                        cx,
                                                    );
                                                });
                                            })
                                            .child(
                                                h_flex()
                                                    .size(px(20.0))
                                                    .flex_shrink_0()
                                                    .rounded(px(5.0))
                                                    .items_center()
                                                    .justify_center()
                                                    .bg(badge_bg)
                                                    .text_color(badge_fg)
                                                    .text_size(px(9.5))
                                                    .font_weight(gpui_kit::FontWeight::BOLD)
                                                    .child(monogram),
                                            )
                                            .child(
                                                v_flex()
                                                    .flex_1()
                                                    .min_w_0()
                                                    .child(
                                                        div()
                                                            .text_xs()
                                                            .font_weight(gpui_kit::FontWeight::MEDIUM)
                                                            .text_color(p.text)
                                                            .truncate()
                                                            .child(item.name),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_size(px(10.5))
                                                            .font_family(crate::design::font::MONO)
                                                            .text_color(p.muted)
                                                            .truncate()
                                                            .child(path_str),
                                                    ),
                                            )
                                            .when(is_active, |row| {
                                                row.child(
                                                    Icon::new(IconName::Check)
                                                        .size(px(12.0))
                                                        .flex_shrink_0()
                                                        .text_color(p.accent),
                                                )
                                            })
                                    })),
                            ),
                    )
                    .child(
                        h_flex()
                            .pt_1p5()
                            .gap_1()
                            .border_t_1()
                            .border_color(p.line)
                            .child(
                                Button::new("hero-pop-add-project")
                                    .ghost()
                                    .small()
                                    .flex_1()
                                    .icon(IconName::Plus)
                                    .label("New project…")
                                    .on_click(move |_, window, cx| {
                                        if let Some(pop) = pop_add.upgrade() {
                                            pop.update(cx, |s, cx| s.dismiss(window, cx));
                                        }
                                        entity_add.update(cx, |this, cx| {
                                            this.open_new_project_modal(window, cx);
                                        });
                                    }),
                            )
                            .child(
                                Button::new("hero-pop-open-folder")
                                    .ghost()
                                    .small()
                                    .icon(IconName::FolderOpen)
                                    .tooltip(format!(
                                        "Open project folder in Finder ({})",
                                        active_folder.display()
                                    ))
                                    .on_click(move |_, window, cx| {
                                        if let Some(pop) = pop_open.upgrade() {
                                            pop.update(cx, |s, cx| s.dismiss(window, cx));
                                        }
                                        open_folder_in_file_manager(&active_folder);
                                    }),
                            ),
                    )
            })
    }

    /// Quiet contextual footer bar directly below the composer (shown in both empty and active
    /// threads): isolation info, Git branch diff trigger, and direct popovers for Network and
    /// Approvals/Judge settings.
    fn render_project_footer_bar(
        &self,
        pr: &Project,
        git_st: Option<&GitStatus>,
        id_prefix: &'static str,
        show_git: bool,
        p: crate::theme::Palette,
        cx: &mut Context<Self>,
    ) -> Div {
        let iso_icon = match pr.isolation {
            Isolation::MacosSandbox => IconName::ShieldCheck,
            Isolation::LinuxVm => IconName::Container,
        };
        let iso_label = match pr.isolation {
            Isolation::MacosSandbox => "macOS sandbox",
            Isolation::LinuxVm => "Linux VM",
        };
        let net_is_on = pr.network == Network::Internet;
        let net_label = if net_is_on { "Internet" } else { "Offline" };
        let approvals_label = match pr.approvals {
            Approvals::Commands => "Ask before commands",
            Approvals::Everything => "Ask on commands & edits",
            Approvals::Never => "Auto (guarded)",
        };
        let pid_iso = pr.id.clone();
        let cur_isolation = pr.isolation;
        let cached_iso_choices = self
            .isolation_choices
            .get(&pr.id)
            .cloned()
            .unwrap_or_else(|| {
                vec![
                    sandbox::Choice {
                        isolation: Isolation::MacosSandbox,
                        label: "macOS sandbox",
                        unavailable: None,
                        setup: None,
                    },
                    sandbox::Choice {
                        isolation: Isolation::LinuxVm,
                        label: "Linux VM",
                        unavailable: (cur_isolation != Isolation::LinuxVm)
                            .then(|| "Checking availability…".to_string()),
                        setup: None,
                    },
                ]
            });
        let entity_iso = cx.entity().clone();
        let iso_trigger = FooterPopoverTrigger {
            id: SharedString::from(format!("{id_prefix}-iso-trig")),
            icon: Some(iso_icon),
            label: iso_label.into(),
            text_color: if cur_isolation == Isolation::LinuxVm {
                p.accent
            } else {
                p.muted
            },
            hover_bg: p.hover,
            selected: false,
        };

        let pid_net = pr.id.clone();
        let pid_appr_cap = pr.id.clone();
        let pid_appr_safety = pr.id.clone();
        let web_group_on = pr.allows("web");
        let cur_approvals = pr.approvals;
        let proj_judge = pr.judge;
        let is_builtin = self.engine == ChatEngine::Builtin;
        let web_search_on = self.web_search_available() && self.web_search_enabled();
        let web_search_provider = self.effective_web_search_provider().as_str();
        let global_judge_on = self.backend.app.settings.lock_or_recover().judge;
        let judge_installed = self.backend.app.judge_installed().is_some();
        let judge_fits = self.backend.app.judge_fits();
        let judge_status = self.backend.app.judge_status.lock_or_recover().clone();
        let (judge_label, judge_color) = if !judge_fits {
            ("Unavailable (RAM)", p.muted)
        } else if !judge_installed {
            ("Not downloaded", p.muted)
        } else {
            match &judge_status {
                JudgeStatus::Running => ("Running", p.good),
                JudgeStatus::Loading => ("Loading…", p.accent),
                JudgeStatus::Failed { .. } => ("Failed", p.bad),
                JudgeStatus::Idle => match proj_judge {
                    ProjectJudge::On => ("Ready (starts with model)", p.muted),
                    ProjectJudge::Off => ("Off for project", p.muted),
                    ProjectJudge::Default if global_judge_on => ("Ready (global on)", p.muted),
                    ProjectJudge::Default => ("Off", p.muted),
                },
            }
        };

        let entity_net = cx.entity().clone();
        let entity_appr = cx.entity().clone();

        let net_trigger = FooterPopoverTrigger {
            id: SharedString::from(format!("{id_prefix}-net-trig")),
            icon: Some(IconName::Globe),
            label: net_label.into(),
            text_color: if net_is_on { p.text.opacity(0.85) } else { p.muted },
            hover_bg: p.hover,
            selected: false,
        };
        let (appr_icon, appr_color) = match cur_approvals {
            Approvals::Everything => (IconName::ShieldAlert, p.warn),
            Approvals::Commands => (IconName::ShieldCheck, p.text.opacity(0.85)),
            Approvals::Never => (IconName::Zap, p.accent),
        };
        let appr_trigger = FooterPopoverTrigger {
            id: SharedString::from(format!("{id_prefix}-appr-trig")),
            icon: Some(appr_icon),
            label: approvals_label.into(),
            text_color: appr_color,
            hover_bg: p.hover,
            selected: false,
        };

        let active_wt = self.active_chat_worktree();
        let can_pick_worktree = show_git
            && git_st.is_some()
            && self.active_session.is_none()
            && (self.engine.is_subscription() || pr.isolation == Isolation::MacosSandbox);
        let wt_mode = self.draft_worktree_mode;
        let auto_will_use_wt = can_pick_worktree && self.draft_will_auto_create_worktree(&pr.id);
        let effective_wt = match wt_mode {
            WorktreeMode::NewWorktree => true,
            WorktreeMode::Main => false,
            WorktreeMode::Auto => auto_will_use_wt,
        };
        let entity_wt = cx.entity().clone();
        let wt_trigger = FooterPopoverTrigger {
            id: SharedString::from(format!("{id_prefix}-wt-trig")),
            icon: Some(IconName::GitBranch),
            label: match wt_mode {
                WorktreeMode::NewWorktree => "New worktree".into(),
                WorktreeMode::Main => "Main checkout".into(),
                WorktreeMode::Auto if auto_will_use_wt => "Worktree (auto)".into(),
                WorktreeMode::Auto => "Auto (main)".into(),
            },
            text_color: if effective_wt { p.accent } else { p.muted },
            hover_bg: p.hover,
            selected: false,
        };
        // Crisp 1-click Local | Worktree segmented pill on empty Git drafts (T3 Code–style)
        let wt_segmented_pill = can_pick_worktree.then(|| {
            let is_wt = effective_wt;
            let ent_loc = entity_wt.clone();
            let ent_new_wt = entity_wt.clone();
            h_flex()
                .flex_shrink_0()
                .p(px(2.0))
                .gap(px(2.0))
                .items_center()
                .rounded(crate::design::radius::SM)
                .bg(p.chip)
                .border_1()
                .border_color(p.line.opacity(0.75))
                .child(
                    h_flex()
                        .id(SharedString::from(format!("{id_prefix}-wt-seg-local")))
                        .cursor_pointer()
                        .px_1p5()
                        .py(px(1.5))
                        .rounded(crate::design::radius::XS)
                        .bg(if !is_wt {
                            p.panel
                        } else {
                            hsla(0.0, 0.0, 0.0, 0.0)
                        })
                        .text_size(px(10.5))
                        .font_weight(if !is_wt {
                            gpui_kit::FontWeight::SEMIBOLD
                        } else {
                            gpui_kit::FontWeight::NORMAL
                        })
                        .text_color(if !is_wt { p.text } else { p.muted })
                        .tooltip(|w, cx| {
                            Tooltip::new("Run in main project folder (Local)").build(w, cx)
                        })
                        .on_click(move |_, _, cx| {
                            ent_loc.update(cx, |this, cx| {
                                this.draft_worktree_mode = WorktreeMode::Main;
                                cx.notify();
                            });
                        })
                        .child("Local"),
                )
                .child(
                    h_flex()
                        .id(SharedString::from(format!("{id_prefix}-wt-seg-wt")))
                        .cursor_pointer()
                        .px_1p5()
                        .py(px(1.5))
                        .gap(px(3.0))
                        .items_center()
                        .rounded(crate::design::radius::XS)
                        .bg(if is_wt {
                            p.panel
                        } else {
                            hsla(0.0, 0.0, 0.0, 0.0)
                        })
                        .text_size(px(10.5))
                        .font_weight(if is_wt {
                            gpui_kit::FontWeight::SEMIBOLD
                        } else {
                            gpui_kit::FontWeight::NORMAL
                        })
                        .text_color(if is_wt { p.accent } else { p.muted })
                        .tooltip(|w, cx| {
                            Tooltip::new("Start in an isolated Git worktree branch").build(w, cx)
                        })
                        .on_click(move |_, _, cx| {
                            ent_new_wt.update(cx, |this, cx| {
                                this.draft_worktree_mode = WorktreeMode::NewWorktree;
                                cx.notify();
                            });
                        })
                        .child(
                            Icon::new(IconName::GitBranch)
                                .size(px(10.5))
                                .text_color(if is_wt { p.accent } else { p.muted }),
                        )
                        .child("Worktree"),
                )
        });
        let git_busy = self.git_busy.is_some();

        // Compact diff stats pill shown on empty hero chats when uncommitted changes exist
        // (active chats already expose diff stats in the header or floating info panel).
        let hero_diff_pill = show_git
            .then_some(())
            .and(git_st)
            .filter(|st| st.total_added > 0 || st.total_removed > 0)
            .map(|st| {
                let added = st.total_added;
                let removed = st.total_removed;
                h_flex()
                    .id(SharedString::from(format!("{id_prefix}-git-diff")))
                    .cursor_pointer()
                    .px_1p5()
                    .py(px(2.0))
                    .rounded(crate::design::radius::SM)
                    .hover(move |d| d.bg(p.hover))
                    .items_center()
                    .gap_1()
                    .font_family(crate::design::font::MONO)
                    .text_size(px(11.0))
                    .tooltip(|w, cx| {
                        Tooltip::new("Inspect uncommitted Git changes (⌘⇧D)").build(w, cx)
                    })
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.toggle_diff_drawer(None, cx);
                    }))
                    .child(div().text_color(p.good).child(format!("+{added}")))
                    .child(div().text_color(p.bad).child(format!("-{removed}")))
            });

        // Quiet Git branch switcher placed below the composer (T3 Code–style) with a
        // beginner-friendly tooltip explaining what branches and `main` are.
        let footer_branch_popover = git_st.map(|st| {
            let branch_label = if st.detached {
                "detached HEAD".to_string()
            } else {
                st.branch.clone().unwrap_or_else(|| "HEAD".into())
            };
            let wt_path = active_wt.as_ref().map(|wt| wt.path.display().to_string());
            let branches = self.git_branches.clone();
            let new_branch_input = self.new_branch_input.clone();
            let entity_branch = cx.entity().clone();
            let pop_prefix: &'static str = if show_git {
                "hero-foot-br"
            } else {
                "dock-foot-br"
            };
            let trigger = FooterBranchTrigger {
                id: SharedString::from(format!("{id_prefix}-branch-trig")),
                branch: branch_label.into(),
                detached: st.detached,
                worktree_path: wt_path,
                text_color: if active_wt.is_some() {
                    p.text.opacity(0.9)
                } else {
                    p.muted
                },
                accent_color: p.accent,
                hover_bg: p.hover,
                selected: false,
            };
            Popover::new(SharedString::from(format!("{id_prefix}-branch-pop")))
                .anchor(Anchor::BottomRight)
                .arrow(true)
                .trigger(trigger)
                .content(move |_, _, cx| {
                    Self::render_branch_switcher_popover_content(
                        pop_prefix,
                        &branches,
                        new_branch_input.clone(),
                        entity_branch.clone(),
                        cx.entity().downgrade(),
                        p,
                        cx,
                    )
                })
        });

        h_flex()
            .w_full()
            .px_2()
            .items_center()
            .justify_between()
            .flex_wrap()
            .gap_2()
            .child(
                h_flex()
                    .items_center()
                    .gap_3()
                    .child(
                        Popover::new(SharedString::from(format!("{id_prefix}-iso-pop")))
                            .anchor(Anchor::BottomLeft)
                            .arrow(true)
                            .trigger(iso_trigger)
                            .content(move |_, window, cx| {
                                let pop_iso = cx.entity().downgrade();
                                let show_iso_info = entity_iso.read(cx).show_isolation_explainer;
                                let ent_info_btn = entity_iso.clone();
                                let pid_folders = pid_iso.clone();
                                let choices = cached_iso_choices.clone();
                                let max_body_h = px(
                                    (window.viewport_size().height.as_f32() - 210.0)
                                        .clamp(160.0, 420.0),
                                );
                                v_flex()
                                    .w(px(360.0))
                                    .gap_2p5()
                                    .child(
                                        v_flex()
                                            .gap_0p5()
                                            .child(
                                                div()
                                                    .text_sm()
                                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                    .child("Project isolation"),
                                            )
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(p.muted)
                                                    .child("Choose how shell commands and tools are isolated for this project."),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .id(SharedString::from(format!(
                                                "{id_prefix}-iso-scroll"
                                            )))
                                            .w_full()
                                            .max_h(max_body_h)
                                            .overflow_y_scroll()
                                            .pr_1()
                                            .child(
                                                v_flex()
                                                    .w_full()
                                                    .gap_2()
                                                    .child(v_flex().gap_1p5().children(
                                                        choices.into_iter().enumerate().map(|(i, choice)| {
                                            let iso = choice.isolation;
                                            let active = cur_isolation == iso;
                                            let unavailable = choice.unavailable.clone();
                                            let has_setup = choice.setup.is_some();
                                            let disabled = unavailable.is_some() && !active;
                                            let ent_pick = entity_iso.clone();
                                            let ent_install = entity_iso.clone();
                                            let (icon, title, desc) = match iso {
                                                Isolation::MacosSandbox => (
                                                    IconName::ShieldCheck,
                                                    "macOS sandbox",
                                                    "Lightweight Apple Seatbelt isolation. Starts instantly and uses your Mac's installed compilers and tools.",
                                                ),
                                                Isolation::LinuxVm => (
                                                    IconName::Container,
                                                    "Linux VM",
                                                    "Isolated Linux container VM via Apple container. Stronger kernel boundary — never sees your Mac's home config or host binaries.",
                                                ),
                                            };
                                            v_flex()
                                                .gap_1()
                                                .child(
                                                    h_flex()
                                                        .id(SharedString::from(format!(
                                                            "{id_prefix}-iso-opt-{i}"
                                                        )))
                                                        .w_full()
                                                        .when(!disabled, |d| d.cursor_pointer())
                                                        .p_2()
                                                        .gap_2()
                                                        .items_start()
                                                        .rounded(px(6.0))
                                                        .border_1()
                                                        .border_color(if active {
                                                            p.accent
                                                        } else {
                                                            p.line
                                                        })
                                                        .bg(if active {
                                                            p.accent.opacity(0.10)
                                                        } else {
                                                            p.bg
                                                        })
                                                        .when(!disabled, |d| {
                                                            d.hover(move |d| d.border_color(p.accent))
                                                                .on_click(move |_, _, cx| {
                                                                    ent_pick.update(
                                                                        cx,
                                                                        |this, cx| {
                                                                            this.set_active_project_isolation(iso, cx);
                                                                        },
                                                                    );
                                                                })
                                                        })
                                                        .child(
                                                            Icon::new(icon)
                                                                .size(px(14.0))
                                                                .flex_shrink_0()
                                                                .text_color(if active {
                                                                    p.accent
                                                                } else {
                                                                    p.muted
                                                                }),
                                                        )
                                                        .child(
                                                            v_flex()
                                                                .flex_1()
                                                                .min_w_0()
                                                                .gap_0p5()
                                                                .child(
                                                                    div()
                                                                        .text_xs()
                                                                        .font_weight(
                                                                            gpui_kit::FontWeight::SEMIBOLD,
                                                                        )
                                                                        .text_color(if disabled {
                                                                            p.muted
                                                                        } else {
                                                                            p.text
                                                                        })
                                                                        .child(title),
                                                                )
                                                                .child(
                                                                    div()
                                                                        .text_size(px(11.0))
                                                                        .text_color(p.muted)
                                                                        .child(desc),
                                                                )
                                                                .when_some(unavailable, |col, why| {
                                                                    col.child(
                                                                        h_flex()
                                                                            .pt_0p5()
                                                                            .flex_wrap()
                                                                            .items_center()
                                                                            .gap_1p5()
                                                                            .child(
                                                                                div()
                                                                                    .text_size(px(
                                                                                        10.5,
                                                                                    ))
                                                                                    .text_color(
                                                                                        p.warn,
                                                                                    )
                                                                                    .child(why),
                                                                            )
                                                                            .when(has_setup, |row| {
                                                                                row.child(
                                                                                    Button::new(SharedString::from(format!(
                                                                                        "{id_prefix}-iso-inst-{i}"
                                                                                    )))
                                                                                    .link()
                                                                                    .xsmall()
                                                                                    .label("Get installer…")
                                                                                    .on_click(move |_, _, cx| {
                                                                                        cx.stop_propagation();
                                                                                        ent_install.update(
                                                                                            cx,
                                                                                            |this, cx| {
                                                                                                this.open_linux_vm_installer(cx);
                                                                                            },
                                                                                        );
                                                                                    }),
                                                                                )
                                                                            }),
                                                                    )
                                                                }),
                                                        )
                                                        .when(active, |row| {
                                                            row.child(
                                                                Icon::new(IconName::Check)
                                                                    .size(px(12.0))
                                                                        .flex_shrink_0()
                                                                        .text_color(p.accent),
                                                                )
                                                            }),
                                                    )
                                            }),
                                        ))
                                        .when(show_iso_info, |col| {
                                            col.child(crate::learn::render_concept_card(
                                                &crate::learn::ISOLATION_MODES_CONCEPT,
                                                p,
                                            ))
                                        }),
                                    ),
                                )
                                    .child(
                                        h_flex()
                                            .pt_1p5()
                                            .border_t_1()
                                            .border_color(p.line)
                                            .justify_between()
                                            .items_center()
                                            .gap_1()
                                            .child(
                                                div()
                                                    .id(SharedString::from(format!(
                                                        "{id_prefix}-iso-how"
                                                    )))
                                                    .cursor_pointer()
                                                    .px(px(2.0))
                                                    .rounded(px(3.0))
                                                    .border_b_1()
                                                    .border_dashed()
                                                    .border_color(p.accent.opacity(0.75))
                                                    .text_size(px(11.0))
                                                    .text_color(p.accent)
                                                    .hover(move |d| d.bg(p.chip))
                                                    .on_click(move |_, _, cx| {
                                                        ent_info_btn.update(cx, |this, cx| {
                                                            this.show_isolation_explainer =
                                                                !this.show_isolation_explainer;
                                                            cx.notify();
                                                        });
                                                    })
                                                    .child(if show_iso_info {
                                                        "Hide guide"
                                                    } else {
                                                        "Which should I pick?"
                                                    }),
                                            )
                                            .child(
                                                Button::new(SharedString::from(format!(
                                                    "{id_prefix}-iso-folders"
                                                )))
                                                .ghost()
                                                .xsmall()
                                                .label("Folders & isolation…")
                                                .on_click(move |_, window, cx| {
                                                    if let Some(pop) = pop_iso.upgrade() {
                                                        pop.update(cx, |s, cx| {
                                                            s.dismiss(window, cx)
                                                        });
                                                    }
                                                    open_project_settings(
                                                        pid_folders.clone(),
                                                        Some(ProjectEditorTab::Folders),
                                                        cx,
                                                    );
                                                }),
                                            ),
                                    )
                            }),
                    )
                    .when_some(wt_segmented_pill, |left, seg| left.child(seg))
                    .when(can_pick_worktree, |left| {
                        left.child(
                            Popover::new(SharedString::from(format!("{id_prefix}-wt-pop")))
                                .anchor(Anchor::BottomLeft)
                                .arrow(true)
                                .trigger(wt_trigger)
                                .content(move |_, window, cx| {
                                    let pop_wt = cx.entity().downgrade();
                                    let show_wt_info = entity_wt.read(cx).show_worktree_explainer;
                                    let ent_pick = entity_wt.clone();
                                    let ent_info = entity_wt.clone();
                                    let max_body_h = px(
                                        (window.viewport_size().height.as_f32() - 210.0)
                                            .clamp(160.0, 420.0),
                                    );
                                    let choices = [
                                        (
                                            WorktreeMode::Auto,
                                            if auto_will_use_wt {
                                                "Auto (will create worktree)"
                                            } else {
                                                "Auto (recommended)"
                                            },
                                            "Automatically creates a fresh linked worktree from origin/main whenever the main checkout is active or has uncommitted edits; otherwise uses main.",
                                        ),
                                        (
                                            WorktreeMode::NewWorktree,
                                            "New worktree",
                                            "Always create an isolated linked Git worktree and branch from the latest origin default branch.",
                                        ),
                                        (
                                            WorktreeMode::Main,
                                            "Main checkout",
                                            "Work directly in your project folder on the current branch.",
                                        ),
                                    ];
                                    v_flex()
                                        .w(px(360.0))
                                        .gap_2p5()
                                        .child(
                                            v_flex()
                                                .gap_0p5()
                                                .child(
                                                    div()
                                                        .text_sm()
                                                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                        .child("Workspace checkout for this thread"),
                                                )
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .text_color(p.muted)
                                                        .child("New worktrees automatically fetch origin's default branch so you never start from stale code."),
                                                ),
                                        )
                                        .child(
                                            div()
                                                .id(SharedString::from(format!(
                                                    "{id_prefix}-wt-scroll"
                                                )))
                                                .w_full()
                                                .max_h(max_body_h)
                                                .overflow_y_scroll()
                                                .pr_1()
                                                .child(
                                                    v_flex()
                                                        .w_full()
                                                        .gap_2()
                                                        .child(v_flex().gap_1().children(
                                                            choices.into_iter().enumerate().map(
                                                |(i, (val, title, desc))| {
                                                    let active = wt_mode == val;
                                                    let ent = ent_pick.clone();
                                                    let pop_pick = pop_wt.clone();
                                                    h_flex()
                                                        .id(SharedString::from(format!(
                                                            "{id_prefix}-wt-opt-{i}"
                                                        )))
                                                        .w_full()
                                                        .cursor_pointer()
                                                        .p_2()
                                                        .gap_2()
                                                        .items_start()
                                                        .rounded(px(6.0))
                                                        .border_1()
                                                        .border_color(if active {
                                                            p.accent
                                                        } else {
                                                            p.line
                                                        })
                                                        .bg(if active {
                                                            p.accent.opacity(0.10)
                                                        } else {
                                                            p.bg
                                                        })
                                                        .hover(move |d| d.border_color(p.accent))
                                                        .on_click(move |_, window, cx| {
                                                            if let Some(pop) = pop_pick.upgrade() {
                                                                pop.update(cx, |s, cx| {
                                                                    s.dismiss(window, cx)
                                                                });
                                                            }
                                                            ent.update(cx, |this, cx| {
                                                                this.draft_worktree_mode = val;
                                                                cx.notify();
                                                            });
                                                        })
                                                        .child(
                                                            v_flex()
                                                                .flex_1()
                                                                .min_w_0()
                                                                .gap_0p5()
                                                                .child(
                                                                    div()
                                                                        .text_xs()
                                                                        .font_weight(
                                                                            gpui_kit::FontWeight::SEMIBOLD,
                                                                        )
                                                                        .text_color(p.text)
                                                                        .child(title),
                                                                )
                                                                .child(
                                                                    div()
                                                                        .text_size(px(11.0))
                                                                        .text_color(p.muted)
                                                                        .child(desc),
                                                                ),
                                                        )
                                                        .when(active, |row| {
                                                            row.child(
                                                                Icon::new(IconName::Check)
                                                                    .size(px(12.0))
                                                                    .flex_shrink_0()
                                                                    .text_color(p.accent),
                                                            )
                                                        })
                                                },
                                            ),
                                        ))
                                        .when(show_wt_info, |col| {
                                            col.child(crate::learn::render_concept_card(
                                                &crate::learn::GIT_WORKTREES_CONCEPT,
                                                p,
                                            ))
                                        }),
                                        ),
                                        )
                                        .child(
                                            h_flex()
                                                .pt_1p5()
                                                .border_t_1()
                                                .border_color(p.line)
                                                .justify_between()
                                                .items_center()
                                                .child(
                                                    div()
                                                        .id(SharedString::from(format!(
                                                            "{id_prefix}-wt-how"
                                                        )))
                                                        .cursor_pointer()
                                                        .px(px(2.0))
                                                        .rounded(px(3.0))
                                                        .border_b_1()
                                                        .border_dashed()
                                                        .border_color(p.accent.opacity(0.75))
                                                        .text_size(px(11.0))
                                                        .text_color(p.accent)
                                                        .hover(move |d| d.bg(p.chip))
                                                        .on_click(move |_, _, cx| {
                                                            ent_info.update(cx, |this, cx| {
                                                                this.show_worktree_explainer =
                                                                    !this.show_worktree_explainer;
                                                                cx.notify();
                                                            });
                                                        })
                                                        .child(if show_wt_info {
                                                            "Hide guide"
                                                        } else {
                                                            "What's a worktree?"
                                                        }),
                                                )
                                                .child(
                                                    div()
                                                        .text_size(px(10.5))
                                                        .text_color(p.muted)
                                                        .child("Deleting thread removes worktree"),
                                                ),
                                        )
                                }),
                        )
                    })
                    .when_some(hero_diff_pill, |left, pill| left.child(pill))
                    .when(show_git && git_st.is_none(), |left| {
                        left.child(
                            h_flex()
                                .items_center()
                                .gap_1p5()
                                .child(
                                    Button::new(SharedString::from(format!(
                                        "{id_prefix}-init-git"
                                    )))
                                    .ghost()
                                    .xsmall()
                                    .disabled(git_busy)
                                    .icon(IconName::GitBranch)
                                    .label(if git_busy {
                                        "Initializing…"
                                    } else {
                                        "Initialize Git"
                                    })
                                    .tooltip("Create a local Git repository with main branch and starter .gitignore")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.run_git_init(cx);
                                    })),
                                )
                                .child(crate::learn::inline_explainer_popover(
                                    SharedString::from(format!("{id_prefix}-init-git-why")),
                                    "Why use Git?",
                                    &crate::learn::GIT_SOURCE_CONTROL_CONCEPT,
                                    None,
                                    px(11.0),
                                    gpui_kit::FontWeight::NORMAL,
                                    p.muted,
                                    p.muted.opacity(0.55),
                                    p,
                                )),
                        )
                    }),
            )
            .child(
                h_flex()
                    .items_center()
                    .gap_1p5()
                    .when_some(footer_branch_popover, |right, pop| right.child(pop))
                    .child(
                        Popover::new(SharedString::from(format!("{id_prefix}-net-pop")))
                            .anchor(Anchor::BottomRight)
                            .arrow(true)
                            .trigger(net_trigger)
                            .content(move |_, _, cx| {
                                let pop_net = cx.entity().downgrade();
                                let ent_on = entity_net.clone();
                                let ent_off = entity_net.clone();
                                let ent_ws = entity_net.clone();
                                let pid_cap = pid_net.clone();
                                v_flex()
                                    .w(px(320.0))
                                    .gap_2p5()
                                    .child(
                                        v_flex()
                                            .gap_0p5()
                                            .child(
                                                div()
                                                    .text_sm()
                                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                    .child("Project internet access"),
                                            )
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(p.muted)
                                                    .child("Controls whether commands, web search, and web fetch can reach the internet inside the sandbox."),
                                            ),
                                    )
                                    .child(
                                        h_flex()
                                            .gap_1p5()
                                            .child(
                                                Button::new(SharedString::from(format!(
                                                    "{id_prefix}-net-offline"
                                                )))
                                                .small()
                                                .flex_1()
                                                .when(!net_is_on, |b| b.primary())
                                                .label("Offline")
                                                .on_click(move |_, _, cx| {
                                                    ent_off.update(cx, |this, cx| {
                                                        this.set_active_project_network(
                                                            Network::LocalOnly,
                                                            cx,
                                                        );
                                                    });
                                                }),
                                            )
                                            .child(
                                                Button::new(SharedString::from(format!(
                                                    "{id_prefix}-net-online"
                                                )))
                                                .small()
                                                .flex_1()
                                                .when(net_is_on, |b| b.primary())
                                                .label("Internet")
                                                .on_click(move |_, _, cx| {
                                                    ent_on.update(cx, |this, cx| {
                                                        this.set_active_project_network(
                                                            Network::Internet,
                                                            cx,
                                                        );
                                                    });
                                                }),
                                            ),
                                    )
                                    .when(net_is_on && is_builtin, |col| {
                                        col.child(
                                            v_flex()
                                                .p_2()
                                                .gap_1()
                                                .rounded(px(6.0))
                                                .bg(p.bg)
                                                .border_1()
                                                .border_color(p.line)
                                                .child(
                                                    h_flex()
                                                        .justify_between()
                                                        .items_center()
                                                        .gap_2()
                                                        .child(
                                                            div()
                                                                .text_xs()
                                                                .font_weight(gpui_kit::FontWeight::MEDIUM)
                                                                .child(format!(
                                                                    "Web search ({web_search_provider})"
                                                                )),
                                                        )
                                                        .child(
                                                            Button::new(SharedString::from(format!(
                                                                "{id_prefix}-net-ws-toggle"
                                                            )))
                                                            .xsmall()
                                                            .when(web_search_on, |b| b.primary())
                                                            .disabled(!web_group_on)
                                                            .label(if !web_group_on {
                                                                "Disabled in tools"
                                                            } else if web_search_on {
                                                                "On"
                                                            } else {
                                                                "Off"
                                                            })
                                                            .on_click(move |_, _, cx| {
                                                                ent_ws.update(cx, |this, cx| {
                                                                    this.toggle_web_search(cx);
                                                                });
                                                            }),
                                                        ),
                                                )
                                                .child(
                                                    div()
                                                        .text_size(px(11.0))
                                                        .text_color(p.muted)
                                                        .child("Web search, URLs in chat, search results, and standard registries work automatically — no allowed websites needed."),
                                                ),
                                        )
                                    })
                                    .child(
                                        h_flex()
                                            .pt_1p5()
                                            .border_t_1()
                                            .border_color(p.line)
                                            .justify_end()
                                            .child(
                                                Button::new(SharedString::from(format!(
                                                    "{id_prefix}-net-more"
                                                )))
                                                .ghost()
                                                .xsmall()
                                                .label("Network & host settings…")
                                                .on_click(move |_, window, cx| {
                                                    if let Some(pop) = pop_net.upgrade() {
                                                        pop.update(cx, |s, cx| {
                                                            s.dismiss(window, cx)
                                                        });
                                                    }
                                                    open_project_settings(
                                                        pid_cap.clone(),
                                                        Some(ProjectEditorTab::Capabilities),
                                                        cx,
                                                    );
                                                }),
                                            ),
                                    )
                            }),
                    )
                    .child(
                        Popover::new(SharedString::from(format!("{id_prefix}-appr-pop")))
                            .anchor(Anchor::BottomRight)
                            .arrow(true)
                            .trigger(appr_trigger)
                            .content(move |_, window, cx| {
                                let pop_appr_cap = cx.entity().downgrade();
                                let pop_appr_safe = pop_appr_cap.clone();
                                let show_judge_info = entity_appr.read(cx).show_judge_explainer;
                                let ent_judge_btn = entity_appr.clone();
                                let pid_cap = pid_appr_cap.clone();
                                let pid_safe = pid_appr_safety.clone();
                                let max_body_h = px(
                                    (window.viewport_size().height.as_f32() - 210.0)
                                        .clamp(160.0, 420.0),
                                );
                                let modes = [
                                    (
                                        Approvals::Everything,
                                        "Manual (commands & edits)",
                                        "Ask before every shell command and file edit.",
                                    ),
                                    (
                                        Approvals::Commands,
                                        "Ask before commands",
                                        "File edits go ahead; shell commands ask first.",
                                    ),
                                    (
                                        Approvals::Never,
                                        "Auto-approve (guarded)",
                                        "Skip prompts — sandbox, scanner, and judge still protect you.",
                                    ),
                                ];
                                v_flex()
                                    .w(px(360.0))
                                    .gap_2p5()
                                    .child(
                                        v_flex()
                                            .gap_0p5()
                                            .child(
                                                div()
                                                    .text_sm()
                                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                    .child("Approvals & safety guard"),
                                            )
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(p.muted)
                                                    .child("Choose when the agent asks for permission. The sandbox and safety guard always stay active."),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .id(SharedString::from(format!(
                                                "{id_prefix}-appr-scroll"
                                            )))
                                            .w_full()
                                            .max_h(max_body_h)
                                            .overflow_y_scroll()
                                            .pr_1()
                                            .child(
                                                v_flex()
                                                    .w_full()
                                                    .gap_2()
                                                    .child(v_flex().gap_1().children(
                                                        modes.into_iter().enumerate().map(
                                            |(i, (val, title, desc))| {
                                                let active = cur_approvals == val;
                                                let ent = entity_appr.clone();
                                                h_flex()
                                                    .id(SharedString::from(format!(
                                                        "{id_prefix}-appr-opt-{i}"
                                                    )))
                                                    .w_full()
                                                    .cursor_pointer()
                                                    .p_2()
                                                    .gap_2()
                                                    .items_start()
                                                    .rounded(px(6.0))
                                                    .border_1()
                                                    .border_color(if active {
                                                        p.accent
                                                    } else {
                                                        p.line
                                                    })
                                                    .bg(if active {
                                                        p.accent.opacity(0.10)
                                                    } else {
                                                        p.bg
                                                    })
                                                    .hover(move |d| d.border_color(p.accent))
                                                    .on_click(move |_, _, cx| {
                                                        ent.update(cx, |this, cx| {
                                                            this.set_active_project_approvals(
                                                                val, cx,
                                                            );
                                                        });
                                                    })
                                                    .child(
                                                        v_flex()
                                                            .flex_1()
                                                            .min_w_0()
                                                            .gap_0p5()
                                                            .child(
                                                                div()
                                                                    .text_xs()
                                                                    .font_weight(
                                                                        gpui_kit::FontWeight::SEMIBOLD,
                                                                    )
                                                                    .text_color(p.text)
                                                                    .child(title),
                                                            )
                                                            .child(
                                                                div()
                                                                    .text_size(px(11.0))
                                                                    .text_color(p.muted)
                                                                    .child(desc),
                                                            ),
                                                    )
                                                    .when(active, |row| {
                                                        row.child(
                                                            Icon::new(IconName::Check)
                                                                .size(px(12.0))
                                                                .flex_shrink_0()
                                                                .text_color(p.accent),
                                                        )
                                                    })
                                            },
                                        ),
                                    ))
                                    // Decision judge status + inline explainer
                                    .child(
                                        v_flex()
                                            .p_2()
                                            .gap_1p5()
                                            .rounded(px(6.0))
                                            .bg(p.bg)
                                            .border_1()
                                            .border_color(p.line)
                                            .child(
                                                h_flex()
                                                    .justify_between()
                                                    .items_center()
                                                    .gap_2()
                                                    .child(
                                                        h_flex()
                                                            .gap_1p5()
                                                            .items_center()
                                                            .child(
                                                                div()
                                                                    .text_xs()
                                                                    .font_weight(
                                                                        gpui_kit::FontWeight::MEDIUM,
                                                                    )
                                                                    .child("Decision judge (d3-mini)"),
                                                            )
                                                            .child(
                                                                div()
                                                                    .id(SharedString::from(format!(
                                                                        "{id_prefix}-judge-how"
                                                                    )))
                                                                    .cursor_pointer()
                                                                    .px(px(2.0))
                                                                    .rounded(px(3.0))
                                                                    .border_b_1()
                                                                    .border_dashed()
                                                                    .border_color(
                                                                        p.accent.opacity(0.75),
                                                                    )
                                                                    .text_size(px(11.0))
                                                                    .text_color(p.accent)
                                                                    .hover(move |d| d.bg(p.chip))
                                                                    .on_click(move |_, _, cx| {
                                                                        ent_judge_btn.update(
                                                                            cx,
                                                                            |this, cx| {
                                                                                this.show_judge_explainer =
                                                                                    !this.show_judge_explainer;
                                                                                cx.notify();
                                                                            },
                                                                        );
                                                                    })
                                                                    .child(if show_judge_info {
                                                                        "Hide"
                                                                    } else {
                                                                        "How it works"
                                                                    }),
                                                            ),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_size(px(11.0))
                                                            .text_color(judge_color)
                                                            .child(judge_label),
                                                    ),
                                            )
                                            .when(show_judge_info, |card| {
                                                card.child(crate::learn::render_concept_card(
                                                    &crate::learn::DECISION_JUDGE_CONCEPT,
                                                    p,
                                                ))
                                            }),
                                    ),
                                    ),
                                    )
                                    .child(
                                        h_flex()
                                            .pt_1p5()
                                            .border_t_1()
                                            .border_color(p.line)
                                            .justify_between()
                                            .gap_1()
                                            .child(
                                                Button::new(SharedString::from(format!(
                                                    "{id_prefix}-appr-cap"
                                                )))
                                                .ghost()
                                                .xsmall()
                                                .label("Command rules…")
                                                .on_click(move |_, window, cx| {
                                                    if let Some(pop) = pop_appr_cap.upgrade() {
                                                        pop.update(cx, |s, cx| {
                                                            s.dismiss(window, cx)
                                                        });
                                                    }
                                                    open_project_settings(
                                                        pid_cap.clone(),
                                                        Some(ProjectEditorTab::Capabilities),
                                                        cx,
                                                    );
                                                }),
                                            )
                                            .child(
                                                Button::new(SharedString::from(format!(
                                                    "{id_prefix}-appr-safety"
                                                )))
                                                .ghost()
                                                .xsmall()
                                                .label("Safety & Judge…")
                                                .on_click(move |_, window, cx| {
                                                    if let Some(pop) = pop_appr_safe.upgrade() {
                                                        pop.update(cx, |s, cx| {
                                                            s.dismiss(window, cx)
                                                        });
                                                    }
                                                    open_project_settings(
                                                        pid_safe.clone(),
                                                        Some(ProjectEditorTab::Safety),
                                                        cx,
                                                    );
                                                }),
                                            ),
                                    )
                            }),
                    ),
            )
    }

    /// Sticky approval card rendered directly above the composer whenever the agent is paused
    /// awaiting permission, so beginners never miss it even when scrolled up.
    fn render_sticky_approval_dock(
        &self,
        steer_supported: bool,
        p: crate::theme::Palette,
        cx: &mut Context<Self>,
    ) -> Option<Div> {
        let pending_approval_count = self
            .blocks
            .iter()
            .filter(|b| matches!(b, ChatBlock::ToolCall(tc) if tc.approval.is_some()))
            .count();
        let tc = self.blocks.iter().find_map(|b| match b {
            ChatBlock::ToolCall(tc) if tc.approval.is_some() => Some(tc),
            _ => None,
        })?;
        let pending = tc.approval.as_ref()?.clone();
        let block_id = tc.id;
        let req_id = pending.request_id.clone();
        let kind = tc.kind.clone();
        let subject = tc.subject.clone();
        let diff_adds = tc
            .diff
            .iter()
            .filter(|l| l.kind == DiffKind::Add)
            .count();
        let diff_dels = tc
            .diff
            .iter()
            .filter(|l| l.kind == DiffKind::Del)
            .count();
        let project_name = self
            .selected_project
            .as_deref()
            .and_then(|id| self.backend.app.project(id))
            .map(|pr| pr.name)
            .unwrap_or_else(|| "this folder".into());

        let question = match kind.as_str() {
            "execute" => "Run this command?",
            "edit" => "Edit this file?",
            "delete" => "Delete this file?",
            "move" => "Move this file?",
            "fetch" => "Fetch this page?",
            _ => "Allow this action?",
        };
        let why = match kind.as_str() {
            "execute" => format!(
                "Runs in the sandbox — only files in {project_name} can change, and the guard has checked it."
            ),
            "edit" => format!("Only files inside {project_name} can change."),
            "delete" => format!("Only files inside {project_name} can be deleted."),
            "fetch" => "The guard has checked this address.".into(),
            _ => format!("Checked by the safety guard for {project_name}."),
        };

        let allow_opt = pending
            .options
            .iter()
            .find(|o| o.kind == "allow_once")
            .cloned()
            .or_else(|| pending.options.first().cloned());
        let deny_opt = pending
            .options
            .iter()
            .find(|o| o.kind == "reject_once" || o.kind == "reject_always")
            .cloned();
        let session_opt = pending
            .options
            .iter()
            .find(|o| {
                o.kind == "allow_always"
                    && allow_opt.as_ref().is_none_or(|a| a.option_id != o.option_id)
            })
            .cloned();
        let extra_opts: Vec<PermissionOption> = pending
            .options
            .iter()
            .filter(|o| {
                allow_opt.as_ref().is_none_or(|a| a.option_id != o.option_id)
                    && deny_opt.as_ref().is_none_or(|d| d.option_id != o.option_id)
                    && session_opt.as_ref().is_none_or(|s| s.option_id != o.option_id)
            })
            .cloned()
            .collect();
        let diff_snippet: Vec<(DiffKind, String)> = tc
            .diff
            .iter()
            .filter(|l| matches!(l.kind, DiffKind::Add | DiffKind::Del))
            .take(4)
            .map(|l| (l.kind, l.text.clone()))
            .collect();
        let diff_snippet_more = tc
            .diff
            .iter()
            .filter(|l| matches!(l.kind, DiffKind::Add | DiffKind::Del))
            .count()
            .saturating_sub(diff_snippet.len());

        let entity_more = cx.entity().downgrade();
        let req_for_more = req_id.clone();

        Some(
            v_flex()
                .w_full()
                .px_3p5()
                .py_2p5()
                .gap_2()
                .rounded(crate::design::radius::XL)
                .bg(p.warn.opacity(0.09))
                .border_1()
                .border_color(p.warn.opacity(0.55))
                .child(
                    h_flex()
                        .w_full()
                        .items_start()
                        .justify_between()
                        .gap_3()
                        .child(
                            v_flex()
                                .flex_1()
                                .min_w_0()
                                .gap_1()
                                .child(
                                    h_flex()
                                        .items_center()
                                        .gap_1p5()
                                        .child(
                                            Icon::new(tool_kind_icon(&kind))
                                                .size(px(13.0))
                                                .flex_shrink_0()
                                                .text_color(p.warn),
                                        )
                                        .child(
                                            div()
                                                .text_sm()
                                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                .text_color(p.text)
                                                .child(question),
                                        )
                                        .when(pending_approval_count > 1, |row| {
                                            row.child(
                                                div()
                                                    .px_1p5()
                                                    .py(px(1.0))
                                                    .rounded(crate::design::radius::XS)
                                                    .bg(p.warn.opacity(0.16))
                                                    .text_size(px(10.5))
                                                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                                                    .text_color(p.warn)
                                                    .child(format!("1 of {pending_approval_count}")),
                                            )
                                        })
                                        .when(diff_adds > 0 || diff_dels > 0, |row| {
                                            row.child(
                                                h_flex()
                                                    .gap_1()
                                                    .px_1p5()
                                                    .py(px(1.0))
                                                    .rounded(crate::design::radius::XS)
                                                    .bg(p.panel)
                                                    .border_1()
                                                    .border_color(p.line)
                                                    .text_size(px(10.5))
                                                    .font_family(crate::design::font::MONO)
                                                    .child(
                                                        div()
                                                            .text_color(p.good)
                                                            .child(format!("+{diff_adds}")),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_color(p.bad)
                                                            .child(format!("-{diff_dels}")),
                                                    ),
                                            )
                                        }),
                                )
                                .when(!subject.trim().is_empty(), |col| {
                                    col.child(
                                        div()
                                            .w_full()
                                            .px_2()
                                            .py_1()
                                            .rounded(crate::design::radius::SM)
                                            .bg(p.bg.opacity(0.85))
                                            .border_1()
                                            .border_color(p.line)
                                            .font_family(crate::design::font::MONO)
                                            .text_xs()
                                            .text_color(p.text)
                                            .truncate()
                                            .child(thought_preview(&subject)),
                                    )
                                })
                                .when(!diff_snippet.is_empty(), |col| {
                                    col.child(
                                        v_flex()
                                            .w_full()
                                            .px_2()
                                            .py_1()
                                            .gap(px(1.0))
                                            .rounded(crate::design::radius::SM)
                                            .bg(p.panel.opacity(0.85))
                                            .border_1()
                                            .border_color(p.line.opacity(0.8))
                                            .font_family(crate::design::font::MONO)
                                            .text_size(px(10.5))
                                            .children(diff_snippet.into_iter().map(|(dk, line)| {
                                                let (prefix, fg, bg) = match dk {
                                                    DiffKind::Add => ("+", p.good, p.good.opacity(0.08)),
                                                    DiffKind::Del => ("-", p.bad, p.bad.opacity(0.08)),
                                                    _ => (" ", p.muted, hsla(0.0, 0.0, 0.0, 0.0)),
                                                };
                                                div()
                                                    .w_full()
                                                    .px_1()
                                                    .rounded(crate::design::radius::XS)
                                                    .bg(bg)
                                                    .text_color(fg)
                                                    .truncate()
                                                    .child(format!("{prefix}{line}"))
                                            }))
                                            .when(diff_snippet_more > 0, |c| {
                                                c.child(
                                                    div()
                                                        .px_1()
                                                        .text_size(px(10.0))
                                                        .text_color(p.muted)
                                                        .child(format!(
                                                            "… +{diff_snippet_more} more changed line{}",
                                                            if diff_snippet_more == 1 { "" } else { "s" }
                                                        )),
                                                )
                                            }),
                                    )
                                })
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(p.muted)
                                        .child(if steer_supported {
                                            format!(
                                                "{why} Or type below and press Enter to decline and guide the agent."
                                            )
                                        } else {
                                            why
                                        }),
                                ),
                        )
                        .child(
                            v_flex()
                                .flex_shrink_0()
                                .items_end()
                                .gap_1()
                                .child(
                                    h_flex()
                                        .items_center()
                                        .gap_1p5()
                                        .child(
                                            Button::new("sticky-perm-view")
                                                .small()
                                                .ghost()
                                                .label("View ↓")
                                                .tooltip("Jump to the full diff or command in the transcript")
                                                .on_click(cx.listener(move |this, _, window, cx| {
                                                    for (gid, start, end) in this.work_group_ranges() {
                                                        if this.blocks[start..end].iter().any(|b| {
                                                            matches!(b, ChatBlock::ToolCall(tc) if tc.id == block_id)
                                                        }) {
                                                            this.expanded_work_groups.insert(gid);
                                                        }
                                                    }
                                                    for b in &mut this.blocks {
                                                        if let ChatBlock::ToolCall(tc) = b
                                                            && tc.id == block_id
                                                        {
                                                            tc.open = true;
                                                        }
                                                    }
                                                    this.jump_to_bottom();
                                                    let ent = cx.entity().downgrade();
                                                    window.defer(cx, move |_, cx| {
                                                        if let Some(v) = ent.upgrade() {
                                                            v.update(cx, |this, _| {
                                                                this.jump_to_bottom();
                                                            });
                                                        }
                                                    });
                                                    cx.notify();
                                                })),
                                        )
                                        .when_some(allow_opt, |row, opt| {
                                            let req = req_id.clone();
                                            row.child(
                                                Button::new("sticky-perm-allow")
                                                    .primary()
                                                    .small()
                                                    .label("Allow")
                                                    .tooltip("Allow this once (⌘↵)")
                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                        this.answer_permission(
                                                            block_id,
                                                            req.clone(),
                                                            opt.clone(),
                                                            cx,
                                                        );
                                                    })),
                                            )
                                        })
                                        .when_some(session_opt, |row, opt| {
                                            let req = req_id.clone();
                                            let short_lbl = if opt.label.len() > 20 {
                                                "Allow session".to_string()
                                            } else {
                                                opt.label.clone()
                                            };
                                            let tip = format!("{} (⌘⇧↵)", opt.label);
                                            row.child(
                                                Button::new("sticky-perm-session")
                                                    .small()
                                                    .label(short_lbl)
                                                    .tooltip(tip)
                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                        this.answer_permission(
                                                            block_id,
                                                            req.clone(),
                                                            opt.clone(),
                                                            cx,
                                                        );
                                                    })),
                                            )
                                        })
                                        .when_some(deny_opt, |row, opt| {
                                            let req = req_id.clone();
                                            row.child(
                                                Button::new("sticky-perm-deny")
                                                    .small()
                                                    .ghost()
                                                    .label("Deny")
                                                    .tooltip("Decline this request (⌘⇧⌫)")
                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                        this.answer_permission(
                                                            block_id,
                                                            req.clone(),
                                                            opt.clone(),
                                                            cx,
                                                        );
                                                    })),
                                            )
                                        })
                                        .when(!extra_opts.is_empty(), |row| {
                                            row.child(
                                                Popover::new("sticky-perm-more-pop")
                                                    .anchor(Anchor::BottomRight)
                                                    .arrow(true)
                                                    .trigger(FooterPopoverTrigger {
                                                        id: "sticky-perm-more-trig".into(),
                                                        icon: None,
                                                        label: "More…".into(),
                                                        text_color: p.muted,
                                                        hover_bg: p.chip,
                                                        selected: false,
                                                    })
                                                    .content(move |_, _, cx| {
                                                        let pop_s = cx.entity().downgrade();
                                                        let ent = entity_more.clone();
                                                        let req_base = req_for_more.clone();
                                                        let opts = extra_opts.clone();
                                                        v_flex().w(px(230.0)).gap_1().children(
                                                            opts.into_iter().enumerate().map(|(i, opt)| {
                                                                let pop_i = pop_s.clone();
                                                                let ent_i = ent.clone();
                                                                let req_i = req_base.clone();
                                                                let label = opt.label.clone();
                                                                h_flex()
                                                                    .id(("sticky-perm-extra", i))
                                                                    .w_full()
                                                                    .cursor_pointer()
                                                                    .px_2()
                                                                    .py_1p5()
                                                                    .rounded(crate::design::radius::SM)
                                                                    .hover(move |d| d.bg(p.chip))
                                                                    .text_xs()
                                                                    .text_color(p.text)
                                                                    .on_click(move |_, window, cx| {
                                                                        if let Some(pop) = pop_i.upgrade() {
                                                                            pop.update(cx, |s, cx| {
                                                                                s.dismiss(window, cx)
                                                                            });
                                                                        }
                                                                        if let Some(v) = ent_i.upgrade() {
                                                                            v.update(cx, |this, cx| {
                                                                                this.answer_permission(
                                                                                    block_id,
                                                                                    req_i.clone(),
                                                                                    opt.clone(),
                                                                                    cx,
                                                                                );
                                                                            });
                                                                        }
                                                                    })
                                                                    .child(label)
                                                            }),
                                                        )
                                                    }),
                                            )
                                        }),
                                )
                                .child(
                                    h_flex()
                                        .items_center()
                                        .gap_1p5()
                                        .text_size(px(10.0))
                                        .text_color(p.muted)
                                        .child(crate::ui::kbd_badge("⌘↵", p))
                                        .child("Allow")
                                        .child(crate::ui::kbd_badge("⌘⇧↵", p))
                                        .child("Session")
                                        .child(crate::ui::kbd_badge("⌘⇧⌫", p))
                                        .child("Deny"),
                                ),
                        ),
                ),
        )
    }

    /// Structured Plan Mode approval bar rendered directly above the composer once a read-only
    /// Plan turn finishes, letting the user transition straight to Build mode with one click.
    fn render_plan_approval_bar(
        &self,
        p: crate::theme::Palette,
        cx: &mut Context<Self>,
    ) -> Option<Div> {
        if self.engine != ChatEngine::Builtin
            || !self.chat_mode.is_plan()
            || self.busy
            || self.compacting
            || self.creating_session
            || self.sending_pre_turn
            || self.blocks.iter().any(|b| matches!(b, ChatBlock::ToolCall(tc) if tc.approval.is_some()))
        {
            return None;
        }
        let last_is_assistant = self.blocks.iter().rev().find_map(|b| match b {
            ChatBlock::Assistant { text, .. } if !text.trim().is_empty() => Some(true),
            ChatBlock::User { .. } => Some(false),
            _ => None,
        }) == Some(true);
        if !last_is_assistant {
            return None;
        }
        let is_dark = cx.theme().mode == ThemeMode::Dark;
        Some(
            h_flex()
                .w_full()
                .px_3p5()
                .py_2()
                .gap_3()
                .items_center()
                .justify_between()
                .rounded(crate::design::radius::LG)
                .bg(p.panel)
                .shadow(crate::design::shadow::notice(p.warn, is_dark))
                .child(
                    h_flex()
                        .flex_1()
                        .min_w_0()
                        .items_center()
                        .gap_2()
                        .child(
                            Icon::new(IconName::Sparkles)
                                .size(px(14.0))
                                .flex_shrink_0()
                                .text_color(p.warn),
                        )
                        .child(
                            v_flex()
                                .flex_1()
                                .min_w_0()
                                .gap(px(1.0))
                                .child(
                                    div()
                                        .text_xs()
                                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                        .text_color(p.text)
                                        .child("Plan ready to execute"),
                                )
                                .child(
                                    div()
                                        .text_size(px(11.0))
                                        .text_color(p.muted)
                                        .truncate()
                                        .child("Approve to switch into Build mode and start implementing, or reply below to refine."),
                                ),
                        ),
                )
                .child(
                    h_flex()
                        .flex_shrink_0()
                        .items_center()
                        .gap_1p5()
                        .child(
                            Button::new("plan-revise-btn")
                                .small()
                                .ghost()
                                .label("Revise")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.focus_composer(window, cx);
                                })),
                        )
                        .child(
                            Button::new("plan-approve-build-btn")
                                .primary()
                                .small()
                                .icon(IconName::Play)
                                .label("Approve & Build")
                                .tooltip("Switch to Build mode and start implementing this plan")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.set_chat_mode(ChatMode::Build, cx);
                                    let Some(model_id) = this.selected_model.clone() else {
                                        this.show_model_popover = true;
                                        this.show_toast("Select or load a local model first.".into(), None, cx);
                                        cx.notify();
                                        return;
                                    };
                                    let prompt = "Approved. Proceed with implementing the plan.".to_string();
                                    this.send_or_prompt_room(
                                        prompt.clone(),
                                        prompt.clone(),
                                        prompt,
                                        Vec::new(),
                                        Vec::new(),
                                        Vec::new(),
                                        Vec::new(),
                                        None,
                                        model_id,
                                        false,
                                        window,
                                        cx,
                                    );
                                })),
                        ),
                ),
        )
    }

    /// Renders the unified composer card (plus any attached autocomplete menus, drawers,
    /// active skill pill, image strip, and shared task checklist). Used both centered in an
    /// empty thread (T3 Code / Unsloth Desktop style) and docked at the bottom of active chats.
    /// Harness start-up progress and errors, shown above the composer of the thread they belong
    /// to instead of at the top of the thread list: progress with a spinner, errors dismissible.
    fn render_harness_status(
        &self,
        p: crate::theme::Palette,
        cx: &mut Context<Self>,
    ) -> Option<gpui_kit::AnyElement> {
        if let Some(err) = self.sessions_error.clone() {
            return Some(
                h_flex()
                    .id("harness-status-error")
                    .w_full()
                    .mb_2()
                    .px_3()
                    .py_2()
                    .gap_2()
                    .items_start()
                    .rounded_md()
                    .border_1()
                    .border_color(p.bad.opacity(0.35))
                    .bg(p.bad.opacity(0.08))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_sm()
                            .text_color(p.bad)
                            .child(err),
                    )
                    .child(
                        Button::new("harness-status-dismiss")
                            .ghost()
                            .xsmall()
                            .icon(IconName::Close)
                            .tooltip("Dismiss")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.sessions_error = None;
                                cx.notify();
                            })),
                    )
                    .into_any_element(),
            );
        }
        let note = self.starting_note.clone()?;
        Some(
            h_flex()
                .w_full()
                .mb_2()
                .px_3()
                .py_2()
                .gap_2()
                .items_center()
                .rounded_md()
                .bg(p.surface_subtle)
                .child(
                    gpui_kit::component::spinner::Spinner::new()
                        .xsmall()
                        .color(p.muted),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_sm()
                        .text_color(p.muted)
                        .child(note),
                )
                .into_any_element(),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn render_composer_dock(
        &self,
        centered: bool,
        show_tasks_strip: bool,
        can_send: bool,
        slash_query: &Option<String>,
        pending_images_snapshot: &[AttachedImage],
        p: crate::theme::Palette,
        is_dark: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let view_for_paste = cx.entity().downgrade();
        let composer_val = self.composer.read(cx).value();
        let min_rows = if centered { 3 } else { 2 };
        // Estimate wrapped visual lines (~76 chars per line at standard composer width) so long
        // single-paragraph prompts auto-grow cleanly instead of staying stuck at 2 rows.
        let approx_cols: usize = if centered { 72 } else { 76 };
        let visual_lines: usize = composer_val
            .split('\n')
            .map(|line| {
                let chars = line.chars().count();
                chars.div_ceil(approx_cols).max(1)
            })
            .sum();
        let line_count = visual_lines.clamp(min_rows, 7) as f32;
        let composer_h = px(line_count * 21.0 + 6.0);
        let composer_focused = self
            .composer
            .read(cx)
            .focus_handle(cx)
            .is_focused(window);
        let steer_supported = self.busy
            && self.engine == ChatEngine::Builtin
            && self.active_session.is_some()
            && !self.creating_session
            && !self.sending_pre_turn
            && !self.compacting;
        let has_draft = !composer_val.trim().is_empty()
            || !self.pending_images.is_empty()
            || !self.pending_pasted_texts.is_empty()
            || !self.pending_quotes.is_empty()
            || !self.pending_secrets.is_empty()
            || self.active_skill.is_some();
        let can_steer = steer_supported && has_draft;
        let has_pending_approval = self
            .blocks
            .iter()
            .any(|b| matches!(b, ChatBlock::ToolCall(tc) if tc.approval.is_some()));
        let is_builtin = self.engine == ChatEngine::Builtin;
        let (check_enabled, check_cmd) = if is_builtin {
            self.post_edit_check_state()
        } else {
            (false, None)
        };
        let web_search_avail = self.web_search_available();
        let web_search_on = web_search_avail && self.web_search_enabled();
        let web_search_provider = self.effective_web_search_provider();
        let mem_count = if is_builtin && self.selected_project.is_some() {
            self.project_memory_note_count()
        } else {
            0
        };
        let active_chat_id = self.active_session.as_deref();
        let session_auto_allow = is_builtin
            && active_chat_id
                .is_some_and(|cid| self.backend.app.chats.is_auto_allow_session_for(cid));
        let session_prefixes = if is_builtin {
            active_chat_id
                .map(|cid| self.backend.app.chats.session_allowed_prefixes_for(cid))
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        let session_tools = if is_builtin {
            active_chat_id
                .map(|cid| self.backend.app.chats.session_allowed_tools_for(cid))
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        let session_override_count = session_prefixes.len() + session_tools.len();
        let has_session_overrides = session_auto_allow || session_override_count > 0;
        let session_override_label = if session_auto_allow {
            "Auto-allow ×".to_string()
        } else {
            format!("{session_override_count} allowed ×")
        };
        let session_override_tip = {
            let mut parts = Vec::new();
            if session_auto_allow {
                parts.push("Auto-allow session active (hard denylist still enforced)".to_string());
            }
            if !session_prefixes.is_empty() {
                parts.push(format!("Commands: {}", session_prefixes.join(", ")));
            }
            if !session_tools.is_empty() {
                parts.push(format!("Tools: {}", session_tools.join(", ")));
            }
            parts.push("Click to reset session approval overrides".to_string());
            parts.join(" · ")
        };
        let is_dictating = self.backend.app.speech.is_dictating();
        let is_voice_live = self.is_voice_live_active();
        let voice_live_starting = self.voice_live_starting && !is_voice_live;
        let dictating_busy = self.dictating_busy;
        let dictating_starting = self.dictating_starting && !is_dictating;
        let has_model_for_send = self.engine.is_subscription() || self.selected_model.is_some();
        let build_color = p.info;
        let card_shadow = if is_dictating {
            crate::design::shadow::frame_accent(p.bad, centered, is_dark)
        } else if is_voice_live || voice_live_starting {
            let glow = p
                .good
                .opacity((0.65 + self.voice_live_smoothed_level * 0.35).clamp(0.65, 1.0));
            crate::design::shadow::frame_accent(glow, centered, is_dark)
        } else if dictating_busy {
            crate::design::shadow::frame_accent(p.accent, centered, is_dark)
        } else if self.busy {
            crate::design::shadow::frame_accent(p.accent.opacity(0.85), centered, is_dark)
        } else if is_builtin && self.chat_mode.is_plan() {
            crate::design::shadow::frame_accent(p.warn, centered, is_dark)
        } else if is_builtin && self.chat_mode.is_desk() {
            crate::design::shadow::frame_accent(p.good, centered, is_dark)
        } else if composer_focused {
            crate::design::shadow::frame_accent(p.accent, centered, is_dark)
        } else if centered {
            crate::design::shadow::frame_lifted(is_dark)
        } else {
            crate::design::shadow::frame(is_dark)
        };
        let card_bg = if is_dark { p.surface_subtle } else { p.panel };
        let metrics_pill = (!centered && !self.busy && is_builtin)
            .then(|| {
                self.last_turn_metrics
                    .as_ref()
                    .and_then(format_turn_metrics_pill)
            })
            .flatten();
        let loaded_models = self.backend.app.models();
        let stop_fg = p.bad_text;

        let mut dock = v_flex().w_full().flex_shrink_0().gap_2();

        // Active autonomous `/goal` strip above the docked composer.
        if !centered
            && is_builtin
            && let Some(goal_text) = self.active_goal.as_deref()
        {
            let busy_goal = self.busy || self.creating_session || self.sending_pre_turn;
            dock = dock.child(
                h_flex()
                    .w_full()
                    .px_3()
                    .py_1p5()
                    .gap_2()
                    .items_center()
                    .justify_between()
                    .rounded(px(10.0))
                    .bg(p.panel)
                    .border_1()
                    .border_color(p.accent.opacity(0.45))
                    .child(
                        h_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_2()
                            .items_center()
                            .child(
                                Tag::secondary()
                                    .small()
                                    .child(format!("Goal · ≤{GOAL_MAX_STEPS} steps")),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_xs()
                                    .text_color(p.text)
                                    .truncate()
                                    .child(goal_text.to_string()),
                            ),
                    )
                    .child(
                        h_flex()
                            .flex_shrink_0()
                            .gap_1p5()
                            .items_center()
                            .when(self.goal_interrupted_recovery, |row| {
                                row.child(
                                    Button::new("resume-interrupted-goal")
                                        .primary()
                                        .xsmall()
                                        .disabled(busy_goal)
                                        .icon(IconName::RefreshCw)
                                        .label("Resume goal")
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.resume_interrupted_goal(window, cx);
                                        })),
                                )
                            })
                            .child(
                                Button::new("clear-active-goal")
                                    .ghost()
                                    .xsmall()
                                    .disabled(busy_goal)
                                    .label("Clear")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.clear_active_goal(cx);
                                    })),
                            ),
                    ),
            );
        }

        // Collapsible shared task checklist above the docked composer (hidden when Tasks are
        // displayed in the floating right-side info panel to avoid duplication).
        if !centered && show_tasks_strip && !self.tasks.is_empty() {
            dock = dock.child(self.render_tasks_strip(p, cx));
        }

        // Sticky approval card right above the composer when scrolled away from the inline card.
        if !centered
            && !self.auto_scroll
            && let Some(approval_card) = self.render_sticky_approval_dock(steer_supported, p, cx)
        {
            dock = dock.child(approval_card);
        }

        // Structured interactive clarification card (`ask_user`) directly above the composer.
        if !centered
            && let Some(pending_q) = self.active_pending_user_question()
        {
            dock = dock.child(self.render_ask_user_card(pending_q, p, is_dark, cx));
        }

        // Structured Plan-to-Build approval bar once a read-only Plan turn finishes.
        if !centered
            && let Some(plan_bar) = self.render_plan_approval_bar(p, cx)
        {
            dock = dock.child(plan_bar);
        }

        // Slash autocomplete, @file autocomplete, follow-up queue, skills, memory, trust banner
        if let Some(menu) = slash_query
            .as_ref()
            .and_then(|q| self.render_slash_menu(q, p, cx))
        {
            dock = dock.child(menu);
        }
        if let Some(menu) = self
            .active_at_query(cx)
            .and_then(|(start, tok)| self.render_at_file_menu(start, &tok, p, cx))
        {
            dock = dock.child(menu);
        }
        if let Some(menu) = self
            .active_hash_query(cx)
            .and_then(|(start, tok)| self.render_hash_pr_menu(start, &tok, p, cx))
        {
            dock = dock.child(menu);
        }
        if let Some(menu) = self.render_colon_skill_menu(p, cx) {
            dock = dock.child(menu);
        }
        if let Some(strip) = self.render_enhance_controls_strip(p, cx) {
            dock = dock.child(strip);
        }
        if let Some(strip) = self.render_voice_drafts_strip(p, cx) {
            dock = dock.child(strip);
        }
        if !self.queued_followups.is_empty() {
            dock = dock.child(self.render_followup_queue(p, cx));
        }
        if matches!(self.active_modal, Some(ActiveModal::StashDrawer))
            && !self.prompt_stash.is_empty()
        {
            dock = dock.child(self.render_prompt_stash_drawer(p, cx));
        } else if !self.prompt_stash.is_empty() {
            let count = self.prompt_stash.len();
            dock = dock.child(
                h_flex()
                    .w_full()
                    .justify_end()
                    .child(
                        Button::new("composer-stash-badge")
                            .ghost()
                            .xsmall()
                            .icon(IconName::FileText)
                            .label(format!(
                                "Stashed ({count}) · ⌘S"
                            ))
                            .tooltip("Open stashed prompts (⌘S in an empty composer)")
                            .on_click(cx.listener(|this, _, window, cx| {
                                if this.prompt_stash.len() == 1
                                    && this.composer.read(cx).value().trim().is_empty()
                                {
                                    this.restore_stashed_prompt(0, window, cx);
                                } else {
                                    if matches!(this.active_modal, Some(ActiveModal::StashDrawer)) {
                                        this.active_modal = None;
                                    } else {
                                        this.active_modal = Some(ActiveModal::StashDrawer);
                                    }
                                    this.stash_selected = 0;
                                    cx.notify();
                                }
                            })),
                    ),
            );
        }
        if self.show_skills_panel {
            dock = dock.child(self.render_skills_panel(p, cx));
        }
        if self.show_memory_panel {
            dock = dock.child(self.render_memory_panel(p, cx));
        }
        if self.engine == ChatEngine::Builtin
            && self.workspace_trust_dismissed_project != self.selected_project
            && let Some(banner) = self.render_workspace_trust_banner(p, cx)
        {
            dock = dock.child(banner);
        }
        if let Some(editor) = self.skill_editor.as_ref() {
            dock = dock.child(self.render_skill_editor(editor, p, cx));
        }

        // Main softly-rounded composer card edged with a hairline ring + soft drop.
        let composer_drop_accent = p.accent;
        let card = v_flex()
            .w_full()
            .rounded(crate::design::radius::COMPOSER)
            .bg(card_bg)
            .shadow(card_shadow)
            .overflow_hidden()
            .can_drop(|value, _, _| value.downcast_ref::<ReferencedThread>().is_some())
            .drag_over::<ReferencedThread>(move |style, _, _, _| {
                style
                    .border_2()
                    .border_color(composer_drop_accent)
                    .bg(composer_drop_accent.opacity(0.06))
            })
            .on_drop(cx.listener(|this, dragged: &ReferencedThread, _, cx| {
                cx.stop_propagation();
                this.attach_referenced_thread(dragged.clone(), cx);
            }))
            // Active minimal context or custom Entropy v0.19.0 ToolSet indicator inside top of card
            .when(
                is_builtin
                    && !self.chat_mode.is_plan()
                    && !self.chat_mode.is_desk()
                    && self.minimal_context_enabled(),
                |card| {
                    card.child(
                        h_flex()
                            .flex_shrink_0()
                            .px_3p5()
                            .py_1p5()
                            .gap_2()
                            .items_center()
                            .bg(p.chip.opacity(0.6))
                            .border_b_1()
                            .border_color(p.line.opacity(0.7))
                            .child(Tag::warning().small().child("Minimal · bash-only"))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_xs()
                                    .text_color(p.muted)
                                    .truncate()
                                    .child("Minimal Step-0 prompt & single bash tool (sandbox, guard & approvals active)"),
                            )
                            .child(
                                Button::new("disable-minimal-context")
                                    .ghost()
                                    .xsmall()
                                    .label("Off")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.toggle_minimal_context(cx);
                                    })),
                            ),
                    )
                },
            )
            .when_some(
                (is_builtin && !self.minimal_context_enabled())
                    .then(|| self.non_default_active_toolset())
                    .flatten(),
                |card, ts| {
                    let badge = format!("Tools · {} ({})", ts.preset_label(), ts.enabled_count());
                    let summary = ts
                        .matching_preset()
                        .map(ToolPreset::description)
                        .unwrap_or("Custom Entropy toolset override (`/tools status` to inspect)");
                    card.child(
                        h_flex()
                            .flex_shrink_0()
                            .px_3p5()
                            .py_1p5()
                            .gap_2()
                            .items_center()
                            .bg(p.chip.opacity(0.6))
                            .border_b_1()
                            .border_color(p.line.opacity(0.7))
                            .child(Tag::secondary().small().child(badge))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_xs()
                                    .text_color(p.muted)
                                    .truncate()
                                    .child(summary),
                            )
                            .child(
                                Button::new("reset-toolset-override")
                                    .ghost()
                                    .xsmall()
                                    .label("Reset")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.handle_tools_command("reset", cx);
                                    })),
                            ),
                    )
                },
            )
            // Active skill pill inside top of card
            .when_some(self.active_skill.as_ref(), |card, skill| {
                card.child(
                    h_flex()
                        .flex_shrink_0()
                        .px_3p5()
                        .py_1p5()
                        .gap_2()
                        .items_center()
                        .bg(p.chip.opacity(0.6))
                        .border_b_1()
                        .border_color(p.line.opacity(0.7))
                        .child(Tag::secondary().small().child(format!("Skill: /{}", skill.name)))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_xs()
                                .text_color(p.muted)
                                .truncate()
                                .child(skill.description.clone()),
                        )
                        .child(
                            Button::new("clear-active-skill")
                                .ghost()
                                .xsmall()
                                .label("×")
                                .tooltip("Clear active skill")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.active_skill = None;
                                    cx.notify();
                                })),
                        ),
                )
            })
            // Referenced threads chips (dragged from sidebar or clicked via Link2)
            .when(!self.pending_referenced_threads.is_empty(), |card| {
                let refs = self.pending_referenced_threads.clone();
                card.child(
                    h_flex()
                        .flex_shrink_0()
                        .w_full()
                        .flex_wrap()
                        .px_3p5()
                        .py_1p5()
                        .gap_1p5()
                        .items_center()
                        .border_b_1()
                        .border_color(p.line.opacity(0.7))
                        .child(
                            div()
                                .text_size(px(10.0))
                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                .text_color(p.muted)
                                .child("REFERENCED"),
                        )
                        .children(refs.into_iter().enumerate().map(|(ri, r)| {
                            let sid_rm = r.session_id.clone();
                            let pid_rm = r.project_id.clone();
                            let tip = format!(
                                "Referenced thread: {} ({}) — agent automatically has permission to read it",
                                r.title, r.project_name
                            );
                            h_flex()
                                .id(("composer-ref-thread", ri))
                                .px_2()
                                .py(px(2.5))
                                .gap_1()
                                .items_center()
                                .max_w(px(260.0))
                                .rounded(px(6.0))
                                .bg(p.accent.opacity(0.12))
                                .border_1()
                                .border_color(p.accent.opacity(0.35))
                                .tooltip(move |w, cx| Tooltip::new(tip.clone()).build(w, cx))
                                .child(
                                    Icon::new(IconName::MessagesSquare)
                                        .size(px(11.0))
                                        .flex_shrink_0()
                                        .text_color(p.accent),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .text_size(px(11.0))
                                        .font_weight(gpui_kit::FontWeight::MEDIUM)
                                        .text_color(p.text)
                                        .truncate()
                                        .child(r.title.clone()),
                                )
                                .child(
                                    Button::new(("composer-ref-rm", ri))
                                        .ghost()
                                        .xsmall()
                                        .label("×")
                                        .tooltip("Remove thread reference")
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.pending_referenced_threads.retain(|t| {
                                                !(t.project_id == pid_rm && t.session_id == sid_rm)
                                            });
                                            cx.notify();
                                        })),
                                )
                        })),
                )
            })
            // Quoted assistant reply chips (clickable to jump back to source block)
            .when(!self.pending_quotes.is_empty(), |card| {
                card.child(
                    h_flex()
                        .flex_shrink_0()
                        .w_full()
                        .flex_wrap()
                        .px_3p5()
                        .py_1p5()
                        .gap_1p5()
                        .items_center()
                        .border_b_1()
                        .border_color(p.line.opacity(0.7))
                        .child(
                            div()
                                .text_size(px(10.0))
                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                .text_color(p.muted)
                                .child("QUOTED"),
                        )
                        .children(self.pending_quotes.iter().map(|q| {
                            let rm_id = q.id;
                            let jump_idx = q.source_block_idx;
                            let source_project_id = q.source_project_id.clone();
                            let source_session_id = q.source_session_id.clone();
                            let label = q.label.clone();
                            let tip = format!("“{}” — click to jump to source", q.excerpt);
                            h_flex()
                                .id(("composer-quote-chip", rm_id))
                                .cursor_pointer()
                                .px_2()
                                .py(px(2.5))
                                .gap_1()
                                .items_center()
                                .max_w(px(280.0))
                                .rounded(px(6.0))
                                .bg(p.accent.opacity(0.10))
                                .border_1()
                                .border_color(p.accent.opacity(0.32))
                                .hover(|d| d.bg(p.accent.opacity(0.16)))
                                .tooltip(move |w, cx| Tooltip::new(tip.clone()).build(w, cx))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if source_project_id != this.selected_project
                                        || source_session_id != this.active_session
                                        || jump_idx >= this.blocks.len()
                                    {
                                        this.show_toast(
                                            "Quoted passage belongs to another thread.".into(),
                                            None,
                                            cx,
                                        );
                                        return;
                                    }
                                    // Expand any collapsed turn fold containing the quoted block before jumping.
                                    let mut expanded = false;
                                    let folds = turn_folding::derive_turn_folds(
                                        &this.blocks,
                                        this.busy,
                                        this.tool_visibility,
                                    );
                                    for fold in folds {
                                        if jump_idx >= fold.start
                                            && jump_idx < fold.end
                                            && this.expanded_turn_folds.insert(fold.turn_key)
                                        {
                                            expanded = true;
                                        }
                                    }
                                    if expanded {
                                        this.block_content_tops.borrow_mut().clear();
                                        this.pending_jump_block = Some((this.chat_gen, jump_idx));
                                        cx.notify();
                                    } else {
                                        this.jump_to_block(jump_idx, cx);
                                    }
                                }))
                                .child(
                                    Icon::new(IconName::MessageSquare)
                                        .size(px(11.0))
                                        .flex_shrink_0()
                                        .text_color(p.accent),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .text_size(px(11.0))
                                        .font_weight(gpui_kit::FontWeight::MEDIUM)
                                        .text_color(p.text)
                                        .truncate()
                                        .child(format!("“{label}”")),
                                )
                                .child(
                                    Button::new(("composer-quote-rm", rm_id))
                                        .ghost()
                                        .xsmall()
                                        .label("×")
                                        .tooltip("Remove quote")
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            cx.stop_propagation();
                                            this.pending_quotes.retain(|x| x.id != rm_id);
                                            cx.notify();
                                        })),
                                )
                        })),
                )
            })
            // Masked composer secret chips (turn-scoped env vars / 1Password refs; never saved in chat)
            .when(!self.pending_secrets.is_empty(), |card| {
                card.child(
                    h_flex()
                        .flex_shrink_0()
                        .w_full()
                        .flex_wrap()
                        .px_3p5()
                        .py_1p5()
                        .gap_1p5()
                        .items_center()
                        .border_b_1()
                        .border_color(p.line.opacity(0.7))
                        .child(
                            div()
                                .text_size(px(10.0))
                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                .text_color(p.warn)
                                .child("SECRETS"),
                        )
                        .children(self.pending_secrets.iter().map(|sec| {
                            let rm_id = sec.id;
                            let preview = sec.masked_preview();
                            let name = sec.name.clone();
                            let tip = format!(
                                "{} (${name}) — injected into sandboxed commands for this turn only, masked in outputs, and never saved to chat history.",
                                sec.kind_label
                            );
                            h_flex()
                                .id(("composer-secret-chip", rm_id))
                                .px_2()
                                .py(px(2.5))
                                .gap_1()
                                .items_center()
                                .max_w(px(300.0))
                                .rounded(px(6.0))
                                .bg(p.warn.opacity(0.12))
                                .border_1()
                                .border_color(p.warn.opacity(0.45))
                                .tooltip(move |w, cx| Tooltip::new(tip.clone()).build(w, cx))
                                .child(
                                    Icon::new(IconName::ShieldCheck)
                                        .size(px(11.0))
                                        .flex_shrink_0()
                                        .text_color(p.warn),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .text_size(px(11.0))
                                        .font_weight(gpui_kit::FontWeight::MEDIUM)
                                        .text_color(p.text)
                                        .truncate()
                                        .child(format!("${name} · {preview}")),
                                )
                                .child(
                                    Button::new(("composer-secret-rm", rm_id))
                                        .ghost()
                                        .xsmall()
                                        .label("×")
                                        .tooltip("Remove secret")
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.pending_secrets.retain(|x| x.id != rm_id);
                                            cx.notify();
                                        })),
                                )
                        })),
                )
            })
            // Large pasted-text attachment chips (>= 32 KiB pastes guarded into clean chips)
            .when(!self.pending_pasted_texts.is_empty(), |card| {
                card.child(
                    h_flex()
                        .flex_shrink_0()
                        .w_full()
                        .flex_wrap()
                        .px_3p5()
                        .py_1p5()
                        .gap_1p5()
                        .items_center()
                        .border_b_1()
                        .border_color(p.line.opacity(0.7))
                        .child(
                            div()
                                .text_size(px(10.0))
                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                .text_color(p.muted)
                                .child("PASTED"),
                        )
                        .children(self.pending_pasted_texts.iter().map(|att| {
                            let rm_id = att.id;
                            let size_lbl = att.size_label();
                            let label = att.label.clone();
                            let tip = format!(
                                "Pasted text attachment ({size_lbl}, {} lines) — sent cleanly as an attachment",
                                att.line_count
                            );
                            h_flex()
                                .id(("composer-paste-chip", rm_id))
                                .px_2()
                                .py(px(2.5))
                                .gap_1()
                                .items_center()
                                .max_w(px(280.0))
                                .rounded(px(6.0))
                                .bg(p.chip)
                                .border_1()
                                .border_color(p.line)
                                .tooltip(move |w, cx| Tooltip::new(tip.clone()).build(w, cx))
                                .child(
                                    Icon::new(IconName::FileText)
                                        .size(px(11.0))
                                        .flex_shrink_0()
                                        .text_color(p.muted),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .text_size(px(11.0))
                                        .font_weight(gpui_kit::FontWeight::MEDIUM)
                                        .text_color(p.text)
                                        .truncate()
                                        .child(format!("{label} · {size_lbl}")),
                                )
                                .child(
                                    Button::new(("composer-paste-rm", rm_id))
                                        .ghost()
                                        .xsmall()
                                        .label("×")
                                        .tooltip("Remove pasted text")
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.pending_pasted_texts.retain(|x| x.id != rm_id);
                                            cx.notify();
                                        })),
                                )
                        })),
                )
            })
            // Attached images preview strip & attachment warnings inside top of card
            .when(
                !pending_images_snapshot.is_empty() || self.attach_notice.is_some(),
                |card| {
                    card.child(
                        v_flex()
                            .flex_shrink_0()
                            .px_3p5()
                            .py_2()
                            .gap_2()
                            .border_b_1()
                            .border_color(p.line.opacity(0.7))
                            .when_some(self.attach_notice.clone(), |strip, notice| {
                                strip.child(
                                    h_flex()
                                        .items_center()
                                        .justify_between()
                                        .gap_2()
                                        .child(
                                            div()
                                                .flex_1()
                                                .text_xs()
                                                .text_color(p.warn)
                                                .child(notice),
                                        )
                                        .child(
                                            Button::new("dismiss-attach-notice")
                                                .ghost()
                                                .xsmall()
                                                .label("×")
                                                .tooltip("Dismiss")
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.attach_notice = None;
                                                    cx.notify();
                                                })),
                                        ),
                                )
                            })
                            .when(!pending_images_snapshot.is_empty(), |strip| {
                                let count = pending_images_snapshot.len();
                                let active_root = self.project_root();
                                let external_count = active_root
                                    .as_deref()
                                    .map(|root| {
                                        pending_images_snapshot
                                            .iter()
                                            .filter(|img| {
                                                img.attachment
                                                    .source_path
                                                    .as_deref()
                                                    .and_then(|sp| {
                                                        self.cached_project_relative_image_path(
                                                            sp, root,
                                                        )
                                                    })
                                                    .is_none()
                                            })
                                            .count()
                                    })
                                    .unwrap_or(0);
                                strip.child(
                                    h_flex()
                                        .w_full()
                                        .flex_wrap()
                                        .gap_2()
                                        .items_center()
                                        .children(pending_images_snapshot.iter().map(|attached| {
                                            let img_id = attached.id;
                                            let in_project_rel = active_root.as_deref().and_then(|r| {
                                                attached.attachment.source_path.as_deref().and_then(
                                                    |sp| {
                                                        self.cached_project_relative_image_path(
                                                            sp, r,
                                                        )
                                                    },
                                                )
                                            });
                                            let size_label = attachments::format_bytes(
                                                attached.attachment.size_bytes,
                                            );
                                            let attached_for_copy = attached.clone();
                                            h_flex()
                                                .items_center()
                                                .gap_2()
                                                .p_1p5()
                                                .rounded(crate::design::radius::MD)
                                                .bg(p.bg)
                                                .border_1()
                                                .border_color(if in_project_rel.is_some() {
                                                    p.good.opacity(0.45)
                                                } else {
                                                    p.line
                                                })
                                                .when_some(
                                                    attached.preview.clone(),
                                                    |thumb, preview| {
                                                        let to_inspect = attached.clone();
                                                        let tip = format!(
                                                            "Click to preview {} larger",
                                                            attached.attachment.name
                                                        );
                                                        thumb.child(
                                                            div()
                                                                .id((
                                                                    "preview-pending-img",
                                                                    img_id,
                                                                ))
                                                                .cursor_pointer()
                                                                .rounded(px(5.0))
                                                                .flex_shrink_0()
                                                                .tooltip(move |w, cx| {
                                                                    Tooltip::new(tip.clone())
                                                                        .build(w, cx)
                                                                })
                                                                .on_click(cx.listener(
                                                                    move |this, _, _, cx| {
                                                                        this.active_modal = Some(
                                                                            ActiveModal::ImageInspector(
                                                                                Box::new(
                                                                                    to_inspect
                                                                                        .clone(),
                                                                                ),
                                                                            ),
                                                                        );
                                                                        cx.notify();
                                                                    },
                                                                ))
                                                                .child(
                                                                    img(preview)
                                                                        .size(px(40.0))
                                                                        .object_fit(
                                                                            ObjectFit::Cover,
                                                                        )
                                                                        .rounded(px(5.0)),
                                                                ),
                                                        )
                                                    },
                                                )
                                                .child(
                                                    v_flex()
                                                        .max_w(px(150.0))
                                                        .min_w_0()
                                                        .gap_0p5()
                                                        .child(
                                                            div()
                                                                .text_xs()
                                                                .font_weight(
                                                                    gpui_kit::FontWeight::MEDIUM,
                                                                )
                                                                .truncate()
                                                                .child(
                                                                    attached
                                                                        .attachment
                                                                        .name
                                                                        .clone(),
                                                                ),
                                                        )
                                                        .child(
                                                            h_flex()
                                                                .gap_1()
                                                                .items_center()
                                                                .child(
                                                                    div()
                                                                        .text_size(px(10.0))
                                                                        .text_color(p.muted)
                                                                        .child(size_label),
                                                                )
                                                                .when_some(
                                                                    in_project_rel.clone(),
                                                                    |row, rel| {
                                                                        let tip = format!(
                                                                            "In project workspace ({rel}) — agent can embed it in presentations, docs & code"
                                                                        );
                                                                        row.child(
                                                                            div()
                                                                                .id((
                                                                                    "img-in-proj",
                                                                                    img_id,
                                                                                ))
                                                                                .px_1()
                                                                                .rounded(
                                                                                    crate::design::radius::XS,
                                                                                )
                                                                                .bg(p.good
                                                                                    .opacity(0.14))
                                                                                .text_size(px(9.5))
                                                                                .font_weight(
                                                                                    gpui_kit::FontWeight::MEDIUM,
                                                                                )
                                                                                .text_color(p.good)
                                                                                .tooltip(move |w, cx| {
                                                                                    Tooltip::new(
                                                                                        tip.clone(),
                                                                                    )
                                                                                    .build(w, cx)
                                                                                })
                                                                                .child("In project"),
                                                                        )
                                                                    },
                                                                ),
                                                        ),
                                                )
                                                .when(
                                                    in_project_rel.is_none()
                                                        && active_root.is_some(),
                                                    |chip| {
                                                        chip.child(
                                                            Button::new((
                                                                "copy-pending-img-proj",
                                                                img_id,
                                                            ))
                                                            .ghost()
                                                            .xsmall()
                                                            .icon(IconName::FolderOpen)
                                                            .label("Copy to project")
                                                            .tooltip("Copy into assets/ so the agent can embed this image in presentations, docs, or code")
                                                            .on_click(cx.listener(
                                                                move |this, _, window, cx| {
                                                                    this.copy_attached_image_to_project(
                                                                        attached_for_copy.clone(),
                                                                        false,
                                                                        window,
                                                                        cx,
                                                                    );
                                                                },
                                                            )),
                                                        )
                                                    },
                                                )
                                                .child(
                                                    Button::new(("remove-pending-img", img_id))
                                                        .ghost()
                                                        .xsmall()
                                                        .label("×")
                                                        .tooltip("Remove image")
                                                        .on_click(cx.listener(
                                                            move |this, _, _, cx| {
                                                                this.remove_pending_image(
                                                                    img_id, cx,
                                                                );
                                                            },
                                                        )),
                                                )
                                        }))
                                        .when(external_count > 1, |row| {
                                            row.child(
                                                Button::new("copy-all-pending-imgs-proj")
                                                    .ghost()
                                                    .xsmall()
                                                    .icon(IconName::FolderOpen)
                                                    .label("Copy all to project")
                                                    .tooltip("Copy all external/pasted images into assets/ so the agent can access them")
                                                    .on_click(cx.listener(|this, _, window, cx| {
                                                        this.copy_all_pending_images_to_project(
                                                            window, cx,
                                                        );
                                                    })),
                                            )
                                        })
                                        .when(count > 1, |row| {
                                            row.child(
                                                Button::new("clear-pending-imgs")
                                                    .ghost()
                                                    .xsmall()
                                                    .label("Clear all")
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.pending_images.clear();
                                                        this.attach_notice = None;
                                                        cx.notify();
                                                    })),
                                            )
                                        }),
                                )
                            }),
                    )
                },
            )
            // Hands-free Voice Live listening strip with live mic-reactive pulsing halo,
            // Smart Listen addressee gating toggle, chimes toggle, and ignored-speech override.
            .when_some(self.render_voice_live_composer_bar(p, cx), |card, bar| {
                card.child(bar)
            })
            // Inline voice dictation indicator strip inside the composer so the user clearly sees
            // that this box is receiving voice input and where the text will land.
            .when(is_dictating || dictating_busy, |card| {
                let composer_empty_now = self.composer.read(cx).value().is_empty();
                let level = if is_dictating {
                    (self.backend.app.speech.dictation_mic_level() * 3.5).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                let model_label = self
                    .backend
                    .app
                    .speech
                    .resolve_active_target(None)
                    .map(|t| t.name);
                let accent = if is_dictating { p.bad } else { p.accent };
                let bar_weights = [0.45_f32, 0.85, 1.0, 0.78, 0.5];

                card.child(
                    h_flex()
                        .id("composer-dictation-bar")
                        .flex_shrink_0()
                        .w_full()
                        .px_3p5()
                        .py_1p5()
                        .gap_2()
                        .items_center()
                        .justify_between()
                        .bg(accent.opacity(0.09))
                        .border_b_1()
                        .border_color(accent.opacity(0.28))
                        .child(
                            h_flex()
                                .min_w_0()
                                .gap_2()
                                .items_center()
                                .child(if is_dictating {
                                    div()
                                        .size(px(8.0))
                                        .flex_shrink_0()
                                        .rounded_full()
                                        .bg(p.bad)
                                        .into_any_element()
                                } else {
                                    Icon::new(IconName::AudioWaveform)
                                        .size(px(13.0))
                                        .flex_shrink_0()
                                        .text_color(p.accent)
                                        .into_any_element()
                                })
                                .child(
                                    div()
                                        .text_xs()
                                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                        .text_color(accent)
                                        .flex_shrink_0()
                                        .child(if is_dictating {
                                            "Listening…"
                                        } else if dictating_starting {
                                            "Starting microphone…"
                                        } else {
                                            "Transcribing locally…"
                                        }),
                                )
                                .when(is_dictating, |row| {
                                    row.child(
                                        h_flex()
                                            .h(px(14.0))
                                            .gap(px(2.0))
                                            .items_center()
                                            .flex_shrink_0()
                                            .children(bar_weights.into_iter().map(|w| {
                                                let h = 3.0 + (level * w * 11.0);
                                                div()
                                                    .w(px(2.5))
                                                    .h(px(h))
                                                    .rounded_full()
                                                    .bg(p.bad.opacity(0.45 + level * 0.55))
                                            })),
                                    )
                                })
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(p.muted)
                                        .truncate()
                                        .child(if is_dictating {
                                            if composer_empty_now {
                                                "Inserts below when you stop"
                                            } else {
                                                "Inserts at cursor when you stop"
                                            }
                                        } else if dictating_starting {
                                            "Preparing audio capture…"
                                        } else if composer_empty_now {
                                            "Placing text below…"
                                        } else {
                                            "Placing text at cursor…"
                                        }),
                                ),
                        )
                        .child(
                            h_flex()
                                .gap_2()
                                .items_center()
                                .flex_shrink_0()
                                .when_some(model_label, |row, name| {
                                    row.child(
                                        div()
                                            .max_w(px(180.0))
                                            .text_size(px(11.0))
                                            .text_color(p.muted)
                                            .truncate()
                                            .child(name),
                                    )
                                })
                                .when(is_dictating, |row| {
                                    row.child(
                                        h_flex()
                                            .id("composer-dictation-bar-cancel")
                                            .cursor_pointer()
                                            .px_2()
                                            .py(px(2.0))
                                            .items_center()
                                            .rounded(px(6.0))
                                            .bg(p.surface_subtle)
                                            .border_1()
                                            .border_color(p.line)
                                            .hover(move |d| d.bg(p.hover))
                                            .text_size(px(11.0))
                                            .font_weight(gpui_kit::FontWeight::MEDIUM)
                                            .text_color(p.muted)
                                            .tooltip(|w, cx| {
                                                Tooltip::new("Discard recording (Esc)")
                                                    .build(w, cx)
                                            })
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.cancel_composer_dictation(window, cx);
                                            }))
                                            .child("Cancel"),
                                    )
                                    .child(
                                        h_flex()
                                            .id("composer-dictation-bar-stop")
                                            .cursor_pointer()
                                            .px_2()
                                            .py(px(2.0))
                                            .gap_1()
                                            .items_center()
                                            .rounded(px(6.0))
                                            .bg(p.bad.opacity(0.16))
                                            .border_1()
                                            .border_color(p.bad.opacity(0.45))
                                            .hover(move |d| d.bg(p.bad.opacity(0.26)))
                                            .text_size(px(11.0))
                                            .font_weight(gpui_kit::FontWeight::MEDIUM)
                                            .text_color(p.bad)
                                            .tooltip(|w, cx| {
                                                Tooltip::new("Stop & transcribe (⌘⇧V)")
                                                    .build(w, cx)
                                            })
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.toggle_composer_dictation(window, cx);
                                            }))
                                            .child("Stop & insert"),
                                    )
                                }),
                        ),
                )
            })
            // Borderless auto-growing textarea with subtle clickable rotating placeholder ideas
            .child({
                let composer_is_empty = self.composer.read(cx).value().is_empty();
                let composer_idle_ready = composer_is_empty
                    && !self.busy
                    && !is_dictating
                    && !dictating_busy
                    && self.selected_project.is_some()
                    && self.pending_images.is_empty()
                    && self.active_skill.is_none();
                let has_dirty_git = self
                    .git_status
                    .as_ref()
                    .is_some_and(|s| s.is_repo && s.dirty_count() > 0);
                let diff_drawer_has_changes = self.show_diff_drawer
                    && (has_dirty_git
                        || self
                            .diff_report
                            .as_ref()
                            .is_some_and(|r| !r.files.is_empty()));
                let show_rotating_ideas = composer_idle_ready
                    && self.blocks.is_empty()
                    && self.active_session.is_none()
                    && self.empty_hint_phase > 0;
                let project_has_files = self.workspace_files_project == self.selected_project
                    && !self.workspace_files.is_empty();
                let desk_has_content = project_has_files
                    || !self.desk_meetings.is_empty()
                    || !self.desk_documents.is_empty()
                    || !self.desk_presentations.is_empty();
                let idea_pair = if composer_idle_ready
                    && !self.chat_mode.is_desk()
                    && diff_drawer_has_changes
                {
                    Some(DIFF_REVIEW_IDEA_PAIR)
                } else if show_rotating_ideas {
                    let pool = if self.chat_mode.is_desk() {
                        if desk_has_content {
                            DESK_POPULATED_IDEAS
                        } else {
                            DESK_EMPTY_IDEAS
                        }
                    } else if project_has_files && has_dirty_git {
                        DIRTY_PROJECT_IDEAS
                    } else if project_has_files {
                        POPULATED_PROJECT_IDEAS
                    } else {
                        EMPTY_FOLDER_IDEAS
                    };
                    Some(pool[(self.empty_hint_phase - 1) % pool.len()])
                } else {
                    None
                };
                let placeholder_color = p.muted.opacity(0.86);
                let link_underline = p.muted.opacity(0.62);

                let editor_pad_x = gpui_kit::component::Size::Medium.input_px();
                let editor_pad_y = gpui_kit::component::Size::Medium.input_py();

                div()
                    .id("composer-input-area")
                    .w_full()
                    .min_w_0()
                    .px_3p5()
                    .pt_3()
                    .pb_1()
                    .cursor_text()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, window, cx| {
                            cx.stop_propagation();
                            if !this.composer.read(cx).focus_handle(cx).is_focused(window) {
                                this.focus_composer(window, cx);
                            }
                        }),
                    )
                    .child(
                        div()
                            .relative()
                            .w_full()
                            .min_w_0()
                            .child(
                                Textarea::new(&self.composer)
                                    .appearance(false)
                                    .bordered(false)
                                    .h(composer_h)
                                    .on_paste(move |item, window, cx| {
                                        let Some(view) = view_for_paste.upgrade() else {
                                            return false;
                                        };
                                        view.update(cx, |this, cx| {
                                            this.attach_clipboard_item(item, window, cx)
                                        })
                                    }),
                            )
                            .when(composer_is_empty, |wrap| {
                                wrap.child(
                                    h_flex()
                                        .id("composer-placeholder-overlay")
                                        .absolute()
                                        .top(editor_pad_y)
                                        .left(editor_pad_x)
                                        .right(editor_pad_x)
                                        .flex_wrap()
                                        .items_baseline()
                                        .text_sm()
                                        .line_height(gpui_kit::rems(1.25))
                                        .text_color(placeholder_color)
                                        .cursor_text()
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(|this, _, window, cx| {
                                                cx.stop_propagation();
                                                this.focus_composer(window, cx);
                                            }),
                                        )
                                        .map(|row| {
                                            if is_dictating {
                                                return row
                                                    .text_color(p.bad.opacity(0.78))
                                                    .child("Speak now — your transcription will appear here…");
                                            }
                                            if dictating_starting {
                                                return row
                                                    .text_color(p.accent.opacity(0.85))
                                                    .child("Starting microphone…");
                                            }
                                            if dictating_busy {
                                                return row
                                                    .text_color(p.accent.opacity(0.85))
                                                    .child("Transcribing your voice locally…");
                                            }
                                            if !has_model_for_send {
                                                return row
                                                    .text_color(p.muted)
                                                    .child("Select or download a model to start chatting…");
                                            }
                                            if self.busy {
                                                let busy_hint = if steer_supported {
                                                    "Type to steer mid-turn (Enter) or queue a follow-up (⌥↵)…"
                                                } else {
                                                    "Type a follow-up to queue for after this turn (Enter)…"
                                                };
                                                return row.child(busy_hint);
                                            }
                                            let row = row.child("Ask anything… ");
                                            match idea_pair {
                                            None => row.child(
                                                "Type @ for files, / for commands & skills",
                                            ),
                                            Some(((label_a, prompt_a), (label_b, prompt_b))) => {
                                                let prompt_a_str = prompt_a.to_string();
                                                let prompt_b_str = prompt_b.to_string();
                                                row.child("Like '")
                                                    .child(
                                                        div()
                                                            .id("composer-hint-idea-a")
                                                            .cursor_pointer()
                                                            .border_b_1()
                                                            .border_color(link_underline)
                                                            .text_color(p.muted.opacity(0.88))
                                                            .hover(move |d| {
                                                                d.text_color(p.accent)
                                                                    .border_color(p.accent)
                                                            })
                                                            .on_mouse_down(
                                                                MouseButton::Left,
                                                                |_, _, cx| cx.stop_propagation(),
                                                            )
                                                            .on_click(cx.listener(
                                                                move |this, _, window, cx| {
                                                                    cx.stop_propagation();
                                                                    this.composer.update(
                                                                        cx,
                                                                        |state, cx| {
                                                                            state.set_value(
                                                                                prompt_a_str
                                                                                    .clone(),
                                                                                window,
                                                                                cx,
                                                                            );
                                                                            state.focus(window, cx);
                                                                        },
                                                                    );
                                                                },
                                                            ))
                                                            .child(label_a),
                                                    )
                                                    .child("' or '")
                                                    .child(
                                                        div()
                                                            .id("composer-hint-idea-b")
                                                            .cursor_pointer()
                                                            .border_b_1()
                                                            .border_color(link_underline)
                                                            .text_color(p.muted.opacity(0.88))
                                                            .hover(move |d| {
                                                                d.text_color(p.accent)
                                                                    .border_color(p.accent)
                                                            })
                                                            .on_mouse_down(
                                                                MouseButton::Left,
                                                                |_, _, cx| cx.stop_propagation(),
                                                            )
                                                            .on_click(cx.listener(
                                                                move |this, _, window, cx| {
                                                                    cx.stop_propagation();
                                                                    this.composer.update(
                                                                        cx,
                                                                        |state, cx| {
                                                                            state.set_value(
                                                                                prompt_b_str
                                                                                    .clone(),
                                                                                window,
                                                                                cx,
                                                                            );
                                                                            state.focus(window, cx);
                                                                        },
                                                                    );
                                                                },
                                                            ))
                                                            .child(label_b),
                                                    )
                                                    .child("'")
                                            }
                                            }
                                        }),
                                )
                            }),
                    )
            })
            // Unified bottom action row (Left: attach + mode/tool pills · Right: meta + model + send/stop)
            // Wraps gracefully on narrow windows so Thinking, Mic, and Send are never clipped.
            .child(
                h_flex()
                    .w_full()
                    .min_w_0()
                    .px_3()
                    .pb_2p5()
                    .pt_1()
                    .flex_wrap()
                    .gap_x_2()
                    .gap_y_1p5()
                    .items_center()
                    .justify_between()
                    // Left controls: clean `+` menu + Build/Plan + active-only status pills
                    .child({
                        let plus_entity = cx.entity().downgrade();
                        let plus_web_avail = web_search_avail;
                        let plus_web_on = web_search_on;
                        let plus_web_prov = web_search_provider.as_str().to_string();
                        let plus_check_cmd = check_cmd.clone();
                        let plus_check_on =
                            !self.chat_mode.is_plan() && !self.chat_mode.is_desk() && check_enabled;
                        let plus_in_plan = self.chat_mode.is_plan();
                        let plus_has_proj = self.selected_project.is_some();
                        let plus_mem_count = mem_count;
                        let plus_skill_count = self.skills.len();
                        let plus_mcp_enabled = self.backend.app.mcp_enabled();
                        let plus_mcp_project_id = self.selected_project.clone();
                        let plus_active_proj = self.active_project();
                        let plus_project_mcp_off: Vec<String> = plus_active_proj
                            .as_ref()
                            .map(|pr| pr.mcp_off.clone())
                            .unwrap_or_default();
                        let plus_project_internet = plus_active_proj
                            .as_ref()
                            .is_some_and(|pr| pr.network == superviser_core::sandbox::Network::Internet);
                        let plus_project_vm = plus_active_proj
                            .as_ref()
                            .is_some_and(|pr| pr.isolation == superviser_core::sandbox::Isolation::LinuxVm);
                        let plus_mcp_servers: Vec<(String, bool, bool, Option<&'static str>)> = self
                            .cached_global_mcp_servers
                            .iter()
                            .take(6)
                            .map(|s| {
                                let on_for_proj = plus_mcp_enabled
                                    && s.enabled
                                    && !plus_project_mcp_off.iter().any(|off| off == &s.name);
                                let block_reason = if !on_for_proj {
                                    None
                                } else if s.is_http && !plus_project_internet {
                                    Some("Offline")
                                } else if !s.is_http && plus_project_vm {
                                    Some("VM blocked")
                                } else {
                                    None
                                };
                                (s.name.clone(), s.is_http, on_for_proj, block_reason)
                            })
                            .collect();
                        let plus_mcp_active_count = plus_mcp_servers
                            .iter()
                            .filter(|(_, _, on, blocked)| *on && blocked.is_none())
                            .count();
                        h_flex()
                            .items_center()
                            .flex_wrap()
                            .gap_1()
                            .child(
                                Popover::new("composer-plus-popover")
                                    .anchor(Anchor::BottomLeft)
                                    .arrow(true)
                                    .trigger(ComposerPlusTrigger {
                                        text_color: p.muted,
                                        hover_bg: p.chip,
                                        border_color: p.line,
                                        selected: false,
                                    })
                                    .content(move |_, _, cx| {
                                        let pop_state = cx.entity().downgrade();
                                        let ent_img = plus_entity.clone();
                                        let ent_doc = plus_entity.clone();
                                        let ent_audio = plus_entity.clone();
                                        let ent_ws = plus_entity.clone();
                                        let ent_chk = plus_entity.clone();
                                        let ent_mem = plus_entity.clone();
                                        let ent_skills = plus_entity.clone();
                                        let ent_enh_imp = plus_entity.clone();
                                        let ent_enh_rep = plus_entity.clone();
                                        let ent_enh_cus = plus_entity.clone();
                                        let chk_cmd = plus_check_cmd.clone();
                                        let ws_prov = plus_web_prov.clone();
                                        v_flex()
                                            .w(px(236.0))
                                            .gap_1()
                                            .child(
                                                h_flex()
                                                    .id("plus-opt-attach-img")
                                                    .w_full()
                                                    .cursor_pointer()
                                                    .px_2()
                                                    .py_1p5()
                                                    .gap_2()
                                                    .items_center()
                                                    .justify_between()
                                                    .rounded(px(6.0))
                                                    .hover(move |d| d.bg(p.chip))
                                                    .on_click(move |_, window, cx| {
                                                        if let Some(pop) = pop_state.upgrade() {
                                                            pop.update(cx, |s, cx| s.dismiss(window, cx));
                                                        }
                                                        if let Some(v) = ent_img.upgrade() {
                                                            v.update(cx, |this, cx| {
                                                                this.choose_images(window, cx);
                                                            });
                                                        }
                                                    })
                                                    .child(
                                                        h_flex()
                                                            .gap_2()
                                                            .items_center()
                                                            .child(
                                                                Icon::new(IconName::Paperclip)
                                                                    .size(px(13.0))
                                                                    .text_color(p.muted),
                                                            )
                                                            .child(
                                                                div()
                                                                    .text_xs()
                                                                    .text_color(p.text)
                                                                    .child("Attach image…"),
                                                            ),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_size(px(10.5))
                                                            .text_color(p.muted)
                                                            .child("⌘⇧I"),
                                                    ),
                                            )
                                            .when(plus_has_proj, |col| {
                                                let pop_doc = cx.entity().downgrade();
                                                let pop_aud = cx.entity().downgrade();
                                                col.child(
                                                    h_flex()
                                                        .id("plus-opt-import-doc")
                                                        .w_full()
                                                        .cursor_pointer()
                                                        .px_2()
                                                        .py_1p5()
                                                        .gap_2()
                                                        .items_center()
                                                        .justify_between()
                                                        .rounded(px(6.0))
                                                        .hover(move |d| d.bg(p.chip))
                                                        .on_click(move |_, window, cx| {
                                                            if let Some(pop) = pop_doc.upgrade() {
                                                                pop.update(cx, |s, cx| s.dismiss(window, cx));
                                                            }
                                                            if let Some(v) = ent_doc.upgrade() {
                                                                v.update(cx, |this, cx| {
                                                                    this.choose_and_import_document(window, cx);
                                                                });
                                                            }
                                                        })
                                                        .child(
                                                            h_flex()
                                                                .gap_2()
                                                                .items_center()
                                                                .child(
                                                                    Icon::new(IconName::FileText)
                                                                        .size(px(13.0))
                                                                        .text_color(p.muted),
                                                                )
                                                                .child(
                                                                    div()
                                                                        .text_xs()
                                                                        .text_color(p.text)
                                                                        .child("Import document…"),
                                                                ),
                                                        )
                                                        .child(
                                                            div()
                                                                .text_size(px(10.5))
                                                                .text_color(p.muted)
                                                                .child("PDF / Office"),
                                                        ),
                                                )
                                                .child(
                                                    h_flex()
                                                        .id("plus-opt-transcribe-audio")
                                                        .w_full()
                                                        .cursor_pointer()
                                                        .px_2()
                                                        .py_1p5()
                                                        .gap_2()
                                                        .items_center()
                                                        .justify_between()
                                                        .rounded(px(6.0))
                                                        .hover(move |d| d.bg(p.chip))
                                                        .on_click(move |_, window, cx| {
                                                            if let Some(pop) = pop_aud.upgrade() {
                                                                pop.update(cx, |s, cx| s.dismiss(window, cx));
                                                            }
                                                            if let Some(v) = ent_audio.upgrade() {
                                                                v.update(cx, |this, cx| {
                                                                    this.choose_and_transcribe_audio(window, cx);
                                                                });
                                                            }
                                                        })
                                                        .child(
                                                            h_flex()
                                                                .gap_2()
                                                                .items_center()
                                                                .child(
                                                                    Icon::new(IconName::AudioLines)
                                                                        .size(px(13.0))
                                                                        .text_color(p.muted),
                                                                )
                                                                .child(
                                                                    div()
                                                                        .text_xs()
                                                                        .text_color(p.text)
                                                                        .child("Transcribe audio…"),
                                                                ),
                                                        )
                                                        .child(
                                                            div()
                                                                .text_size(px(10.5))
                                                                .text_color(p.muted)
                                                                .child("Local STT"),
                                                        ),
                                                )
                                            })
                                            .when(plus_web_avail, |col| {
                                                let pop_ws = cx.entity().downgrade();
                                                col.child(
                                                    h_flex()
                                                        .id("plus-opt-web-search")
                                                        .w_full()
                                                        .cursor_pointer()
                                                        .px_2()
                                                        .py_1p5()
                                                        .gap_2()
                                                        .items_center()
                                                        .justify_between()
                                                        .rounded(px(6.0))
                                                        .hover(move |d| d.bg(p.chip))
                                                        .on_click(move |_, window, cx| {
                                                            if let Some(pop) = pop_ws.upgrade() {
                                                                pop.update(cx, |s, cx| s.dismiss(window, cx));
                                                            }
                                                            if let Some(v) = ent_ws.upgrade() {
                                                                v.update(cx, |this, cx| {
                                                                    this.toggle_web_search(cx);
                                                                });
                                                            }
                                                        })
                                                        .child(
                                                            h_flex()
                                                                .gap_2()
                                                                .items_center()
                                                                .child(
                                                                    Icon::new(IconName::Globe)
                                                                        .size(px(13.0))
                                                                        .text_color(if plus_web_on {
                                                                            p.accent
                                                                        } else {
                                                                            p.muted
                                                                        }),
                                                                )
                                                                .child(
                                                                    v_flex()
                                                                        .child(
                                                                            div()
                                                                                .text_xs()
                                                                                .text_color(p.text)
                                                                                .child("Web search"),
                                                                        )
                                                                        .child(
                                                                            div()
                                                                                .text_size(px(10.0))
                                                                                .text_color(p.muted)
                                                                                .child(ws_prov),
                                                                        ),
                                                                ),
                                                        )
                                                        .child(
                                                            div()
                                                                .text_size(px(10.5))
                                                                .font_weight(gpui_kit::FontWeight::MEDIUM)
                                                                .text_color(if plus_web_on {
                                                                    p.accent
                                                                } else {
                                                                    p.muted
                                                                })
                                                                .child(if plus_web_on { "On" } else { "Off" }),
                                                        ),
                                                )
                                            })
                                            .when_some(
                                                (is_builtin && !plus_in_plan)
                                                    .then_some(chk_cmd)
                                                    .flatten(),
                                                |col, cmd| {
                                                    let pop_chk = cx.entity().downgrade();
                                                    let subtitle = if cmd == "lsp" {
                                                        "LSP diagnostics".to_string()
                                                    } else {
                                                        cmd
                                                    };
                                                    col.child(
                                                        h_flex()
                                                            .id("plus-opt-auto-check")
                                                            .w_full()
                                                            .cursor_pointer()
                                                            .px_2()
                                                            .py_1p5()
                                                            .gap_2()
                                                            .items_center()
                                                            .justify_between()
                                                            .rounded(px(6.0))
                                                            .hover(move |d| d.bg(p.chip))
                                                            .on_click(move |_, window, cx| {
                                                                if let Some(pop) = pop_chk.upgrade() {
                                                                    pop.update(cx, |s, cx| s.dismiss(window, cx));
                                                                }
                                                                if let Some(v) = ent_chk.upgrade() {
                                                                    v.update(cx, |this, cx| {
                                                                        this.toggle_post_edit_check(cx);
                                                                    });
                                                                }
                                                            })
                                                            .child(
                                                                h_flex()
                                                                    .flex_1()
                                                                    .min_w_0()
                                                                    .gap_2()
                                                                    .items_center()
                                                                    .child(
                                                                        Icon::new(IconName::Check)
                                                                            .size(px(13.0))
                                                                            .text_color(if plus_check_on {
                                                                                p.accent
                                                                            } else {
                                                                                p.muted
                                                                            }),
                                                                    )
                                                                    .child(
                                                                        v_flex()
                                                                            .flex_1()
                                                                            .min_w_0()
                                                                            .child(
                                                                                div()
                                                                                    .text_xs()
                                                                                    .text_color(p.text)
                                                                                    .child("Auto-check edits"),
                                                                            )
                                                                            .child(
                                                                                div()
                                                                                    .text_size(px(10.0))
                                                                                    .text_color(p.muted)
                                                                                    .truncate()
                                                                                    .child(subtitle),
                                                                            ),
                                                                    ),
                                                            )
                                                            .child(
                                                                div()
                                                                    .flex_shrink_0()
                                                                    .text_size(px(10.5))
                                                                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                                                                    .text_color(if plus_check_on {
                                                                        p.accent
                                                                    } else {
                                                                        p.muted
                                                                    })
                                                                    .child(if plus_check_on { "On" } else { "Off" }),
                                                            ),
                                                    )
                                                },
                                            )
                                            .when(is_builtin && plus_has_proj, |col| {
                                                let pop_mem = cx.entity().downgrade();
                                                let mem_right = if plus_mem_count > 0 {
                                                    format!("{plus_mem_count}")
                                                } else {
                                                    "Empty".to_string()
                                                };
                                                col.child(
                                                    h_flex()
                                                        .id("plus-opt-memory")
                                                        .w_full()
                                                        .cursor_pointer()
                                                        .px_2()
                                                        .py_1p5()
                                                        .gap_2()
                                                        .items_center()
                                                        .justify_between()
                                                        .rounded(px(6.0))
                                                        .hover(move |d| d.bg(p.chip))
                                                        .on_click(move |_, window, cx| {
                                                            if let Some(pop) = pop_mem.upgrade() {
                                                                pop.update(cx, |s, cx| s.dismiss(window, cx));
                                                            }
                                                            if let Some(v) = ent_mem.upgrade() {
                                                                v.update(cx, |this, cx| {
                                                                    this.toggle_memory_panel(window, cx);
                                                                });
                                                            }
                                                        })
                                                        .child(
                                                            h_flex()
                                                                .gap_2()
                                                                .items_center()
                                                                .child(
                                                                    Icon::new(IconName::Brain)
                                                                        .size(px(13.0))
                                                                        .text_color(if plus_mem_count > 0 {
                                                                            p.accent
                                                                        } else {
                                                                            p.muted
                                                                        }),
                                                                )
                                                                .child(
                                                                    div()
                                                                        .text_xs()
                                                                        .text_color(p.text)
                                                                        .child("Project memory"),
                                                                ),
                                                        )
                                                        .child(
                                                            div()
                                                                .text_size(px(10.5))
                                                                .text_color(p.muted)
                                                                .child(mem_right),
                                                        ),
                                                )
                                            })
                                            .child({
                                                let pop_sk = cx.entity().downgrade();
                                                let sk_right = if plus_skill_count > 0 {
                                                    format!("{plus_skill_count}")
                                                } else {
                                                    "/".to_string()
                                                };
                                                h_flex()
                                                    .id("plus-opt-skills")
                                                    .w_full()
                                                    .cursor_pointer()
                                                    .px_2()
                                                    .py_1p5()
                                                    .gap_2()
                                                    .items_center()
                                                    .justify_between()
                                                    .rounded(px(6.0))
                                                    .hover(move |d| d.bg(p.chip))
                                                    .on_click(move |_, window, cx| {
                                                        if let Some(pop) = pop_sk.upgrade() {
                                                            pop.update(cx, |s, cx| s.dismiss(window, cx));
                                                        }
                                                        if let Some(v) = ent_skills.upgrade() {
                                                            v.update(cx, |this, cx| {
                                                                this.refresh_skills();
                                                                this.show_skills_panel = !this.show_skills_panel;
                                                                this.show_memory_panel = false;
                                                                this.skill_editor = None;
                                                                cx.notify();
                                                            });
                                                        }
                                                    })
                                                    .child(
                                                        h_flex()
                                                            .gap_2()
                                                            .items_center()
                                                            .child(
                                                                Icon::new(IconName::Sparkles)
                                                                    .size(px(13.0))
                                                                    .text_color(p.muted),
                                                            )
                                                            .child(
                                                                div()
                                                                    .text_xs()
                                                                    .text_color(p.text)
                                                                    .child("Skills & commands"),
                                                            ),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_size(px(10.5))
                                                            .text_color(p.muted)
                                                            .child(sk_right),
                                                    )
                                            })
                                            .child(
                                                div()
                                                    .w_full()
                                                    .h(px(1.0))
                                                    .my_0p5()
                                                    .bg(p.line.opacity(0.65)),
                                            )
                                            .child({
                                                let pop_mcp_mgr = cx.entity().downgrade();
                                                let ent_mcp_list = plus_entity.clone();
                                                let proj_id_mcp = plus_mcp_project_id.clone();
                                                let mcp_badge = if !plus_mcp_enabled {
                                                    "Off".to_string()
                                                } else if plus_mcp_servers.is_empty() {
                                                    "None".to_string()
                                                } else {
                                                    format!("{plus_mcp_active_count} on")
                                                };
                                                v_flex()
                                                    .w_full()
                                                    .gap_0p5()
                                                    .child(
                                                        h_flex()
                                                            .px_2()
                                                            .py(px(2.0))
                                                            .items_center()
                                                            .justify_between()
                                                            .child(
                                                                div()
                                                                    .text_size(px(10.0))
                                                                    .font_weight(
                                                                        gpui_kit::FontWeight::SEMIBOLD,
                                                                    )
                                                                    .text_color(p.muted)
                                                                    .child("MCP SERVERS"),
                                                            )
                                                            .child(
                                                                div()
                                                                    .text_size(px(10.0))
                                                                    .text_color(if plus_mcp_active_count > 0 {
                                                                        p.good
                                                                    } else {
                                                                        p.muted
                                                                    })
                                                                    .child(mcp_badge),
                                                            ),
                                                    )
                                                    .children(
                                                        plus_mcp_servers.iter().enumerate().map(
                                                            |(idx, (srv_name, is_http, is_on, block_reason))| {
                                                                let name_click = srv_name.clone();
                                                                let pid_click = proj_id_mcp.clone();
                                                                let ent_click = ent_mcp_list.clone();
                                                                let next_on = !*is_on;
                                                                let blocked_label = *block_reason;
                                                                h_flex()
                                                                    .id(("plus-opt-mcp-srv", idx))
                                                                    .w_full()
                                                                    .cursor_pointer()
                                                                    .px_2()
                                                                    .py(px(4.0))
                                                                    .gap_2()
                                                                    .items_center()
                                                                    .justify_between()
                                                                    .rounded(px(6.0))
                                                                    .hover(move |d| d.bg(p.chip))
                                                                    .tooltip(move |w, cx| {
                                                                        let tip = match blocked_label {
                                                                            Some("Offline") => "Remote HTTP MCP requires Internet access on this project (enable in project network settings)",
                                                                            Some("VM blocked") => "Local host stdio MCP is unavailable under Linux VM isolation (switch project to macOS Sandbox)",
                                                                            _ => "Click to toggle this MCP server for the current project",
                                                                        };
                                                                        Tooltip::new(tip).build(w, cx)
                                                                    })
                                                                    .on_click(move |_, _, cx| {
                                                                        if let Some(v) =
                                                                            ent_click.upgrade()
                                                                        {
                                                                            v.update(cx, |this, cx| {
                                                                                let res = if let Some(pid) =
                                                                                    pid_click.as_deref()
                                                                                {
                                                                                    let _ = superviser_backend::set_global_mcp_server_enabled(
                                                                                        &this.backend.app,
                                                                                        &name_click,
                                                                                        true,
                                                                                    );
                                                                                    this.backend
                                                                                        .app
                                                                                        .toggle_project_mcp_server(
                                                                                            pid,
                                                                                            &name_click,
                                                                                            next_on,
                                                                                        )
                                                                                } else {
                                                                                    if next_on {
                                                                                        let _ = this.backend.app.set_mcp_enabled(true);
                                                                                    }
                                                                                    superviser_backend::set_global_mcp_server_enabled(
                                                                                        &this.backend.app,
                                                                                        &name_click,
                                                                                        next_on,
                                                                                    )
                                                                                };
                                                                                match res {
                                                                                    Ok(()) => {
                                                                                        this.cached_global_mcp_servers = superviser_backend::list_global_mcp_servers();
                                                                                        this.show_toast(
                                                                                            if next_on {
                                                                                                format!("Enabled MCP `{name_click}`.")
                                                                                            } else {
                                                                                                format!("Disabled MCP `{name_click}` for this project.")
                                                                                            },
                                                                                            None,
                                                                                            cx,
                                                                                        );
                                                                                    }
                                                                                    Err(e) => {
                                                                                        this.show_toast(
                                                                                            format!("{e:#}"),
                                                                                            None,
                                                                                            cx,
                                                                                        );
                                                                                    }
                                                                                }
                                                                                cx.notify();
                                                                            });
                                                                        }
                                                                    })
                                                                    .child(
                                                                        h_flex()
                                                                            .flex_1()
                                                                            .min_w_0()
                                                                            .gap_2()
                                                                            .items_center()
                                                                            .child(
                                                                                div()
                                                                                    .size(px(6.5))
                                                                                    .rounded_full()
                                                                                    .flex_shrink_0()
                                                                                    .bg(if blocked_label.is_some() {
                                                                                        p.warn
                                                                                    } else if *is_on {
                                                                                        p.good
                                                                                    } else {
                                                                                        p.muted.opacity(0.45)
                                                                                    }),
                                                                            )
                                                                            .child(
                                                                                div()
                                                                                    .text_xs()
                                                                                    .text_color(p.text)
                                                                                    .truncate()
                                                                                    .child(srv_name.clone()),
                                                                            ),
                                                                    )
                                                                    .child(
                                                                        div()
                                                                            .text_size(px(10.0))
                                                                            .text_color(if blocked_label.is_some() {
                                                                                p.warn
                                                                            } else if *is_on {
                                                                                p.good
                                                                            } else {
                                                                                p.muted
                                                                            })
                                                                            .child(if let Some(reason) = blocked_label {
                                                                                reason
                                                                            } else if *is_on {
                                                                                if *is_http {
                                                                                    "HTTP · On"
                                                                                } else {
                                                                                    "On"
                                                                                }
                                                                            } else {
                                                                                "Off"
                                                                            }),
                                                                    )
                                                            },
                                                        ),
                                                    )
                                                    .child(
                                                        h_flex()
                                                            .id("plus-opt-add-mcp")
                                                            .w_full()
                                                            .cursor_pointer()
                                                            .px_2()
                                                            .py_1p5()
                                                            .gap_2()
                                                            .items_center()
                                                            .justify_between()
                                                            .rounded(px(6.0))
                                                            .hover(move |d| d.bg(p.chip))
                                                            .on_click(move |_, window, cx| {
                                                                if let Some(pop) =
                                                                    pop_mcp_mgr.upgrade()
                                                                {
                                                                    pop.update(cx, |s, cx| {
                                                                        s.dismiss(window, cx)
                                                                    });
                                                                }
                                                                open_settings(
                                                                    Some(SettingsTab::Mcp),
                                                                    cx,
                                                                );
                                                            })
                                                            .child(
                                                                h_flex()
                                                                    .gap_2()
                                                                    .items_center()
                                                                    .child(
                                                                        Icon::new(IconName::Plus)
                                                                            .size(px(13.0))
                                                                            .text_color(p.accent),
                                                                    )
                                                                    .child(
                                                                        div()
                                                                            .text_xs()
                                                                            .text_color(p.text)
                                                                            .child("Add / manage MCP…"),
                                                                    ),
                                                            )
                                                            .child(
                                                                div()
                                                                    .text_size(px(10.0))
                                                                    .text_color(p.muted)
                                                                    .child("Settings"),
                                                            ),
                                                    )
                                            })
                                            .child(
                                                div()
                                                    .w_full()
                                                    .h(px(1.0))
                                                    .my_0p5()
                                                    .bg(p.line.opacity(0.65)),
                                            )
                                            .child({
                                                let pop_imp = cx.entity().downgrade();
                                                h_flex()
                                                    .id("plus-opt-enhance-improve")
                                                    .w_full()
                                                    .cursor_pointer()
                                                    .px_2()
                                                    .py_1p5()
                                                    .gap_2()
                                                    .items_center()
                                                    .justify_between()
                                                    .rounded(px(6.0))
                                                    .hover(move |d| d.bg(p.chip))
                                                    .on_click(move |_, window, cx| {
                                                        if let Some(pop) = pop_imp.upgrade() {
                                                            pop.update(cx, |s, cx| s.dismiss(window, cx));
                                                        }
                                                        if let Some(v) = ent_enh_imp.upgrade() {
                                                            v.update(cx, |this, cx| {
                                                                this.enhance_composer_prompt(
                                                                    explain::PromptEnhanceMode::Improve,
                                                                    window,
                                                                    cx,
                                                                );
                                                            });
                                                        }
                                                    })
                                                    .child(
                                                        h_flex()
                                                            .gap_2()
                                                            .items_center()
                                                            .child(
                                                                Icon::new(IconName::Sparkles)
                                                                    .size(px(13.0))
                                                                    .text_color(p.accent),
                                                            )
                                                            .child(
                                                                div()
                                                                    .text_xs()
                                                                    .text_color(p.text)
                                                                    .child("Enhance prompt: Improve"),
                                                            ),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_size(px(10.0))
                                                            .text_color(p.muted)
                                                            .child("Local"),
                                                    )
                                            })
                                            .child({
                                                let pop_rep = cx.entity().downgrade();
                                                h_flex()
                                                    .id("plus-opt-enhance-rephrase")
                                                    .w_full()
                                                    .cursor_pointer()
                                                    .px_2()
                                                    .py_1p5()
                                                    .gap_2()
                                                    .items_center()
                                                    .justify_between()
                                                    .rounded(px(6.0))
                                                    .hover(move |d| d.bg(p.chip))
                                                    .on_click(move |_, window, cx| {
                                                        if let Some(pop) = pop_rep.upgrade() {
                                                            pop.update(cx, |s, cx| s.dismiss(window, cx));
                                                        }
                                                        if let Some(v) = ent_enh_rep.upgrade() {
                                                            v.update(cx, |this, cx| {
                                                                this.enhance_composer_prompt(
                                                                    explain::PromptEnhanceMode::Rephrase,
                                                                    window,
                                                                    cx,
                                                                );
                                                            });
                                                        }
                                                    })
                                                    .child(
                                                        h_flex()
                                                            .gap_2()
                                                            .items_center()
                                                            .child(
                                                                Icon::new(IconName::Pencil)
                                                                    .size(px(13.0))
                                                                    .text_color(p.muted),
                                                            )
                                                            .child(
                                                                div()
                                                                    .text_xs()
                                                                    .text_color(p.text)
                                                                    .child("Enhance prompt: Rephrase"),
                                                            ),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_size(px(10.0))
                                                            .text_color(p.muted)
                                                            .child("Concise"),
                                                    )
                                            })
                                            .child({
                                                let pop_cus = cx.entity().downgrade();
                                                h_flex()
                                                    .id("plus-opt-enhance-custom")
                                                    .w_full()
                                                    .cursor_pointer()
                                                    .px_2()
                                                    .py_1p5()
                                                    .gap_2()
                                                    .items_center()
                                                    .justify_between()
                                                    .rounded(px(6.0))
                                                    .hover(move |d| d.bg(p.chip))
                                                    .on_click(move |_, window, cx| {
                                                        if let Some(pop) = pop_cus.upgrade() {
                                                            pop.update(cx, |s, cx| s.dismiss(window, cx));
                                                        }
                                                        if let Some(v) = ent_enh_cus.upgrade() {
                                                            v.update(cx, |this, cx| {
                                                                this.show_custom_enhance_editor = true;
                                                                this.custom_enhance_input
                                                                    .update(cx, |s, cx| s.focus(window, cx));
                                                                cx.notify();
                                                            });
                                                        }
                                                    })
                                                    .child(
                                                        h_flex()
                                                            .gap_2()
                                                            .items_center()
                                                            .child(
                                                                Icon::new(IconName::Settings2)
                                                                    .size(px(13.0))
                                                                    .text_color(p.muted),
                                                            )
                                                            .child(
                                                                div()
                                                                    .text_xs()
                                                                    .text_color(p.text)
                                                                    .child("Enhance with custom rule…"),
                                                            ),
                                                    )
                                            })
                                    }),
                            )
                            // Compact 3-mode segmented pill: Build | Plan | Desk
                            .when(is_builtin, |row| {
                                let mode = self.chat_mode;
                                let modes = [
                                    (
                                        ChatMode::Build,
                                        "mode-pill-build",
                                        build_color,
                                        "Build mode · Engineering & coding",
                                        "Can edit files, run sandboxed commands, and view Git diffs.",
                                    ),
                                    (
                                        ChatMode::Plan,
                                        "mode-pill-plan",
                                        p.warn,
                                        "Plan mode · Read-only (safer)",
                                        "Write tools and shell commands are hard-disabled so you can explore and plan safely.",
                                    ),
                                    (
                                        ChatMode::Desk,
                                        "mode-pill-desk",
                                        p.good,
                                        "Desk mode · Meetings, audio & documents",
                                        "Replaces Git controls with live meeting recording, local Whisper/Parakeet transcription, and workspace transcripts.",
                                    ),
                                ];
                                let mut seg = h_flex()
                                    .items_center()
                                    .p(px(2.0))
                                    .gap(px(2.0))
                                    .rounded(px(8.0))
                                    .bg(p.surface_subtle)
                                    .border_1()
                                    .border_color(p.line);
                                for (m, id_str, accent_c, tip_t, tip_b) in modes {
                                    let active = mode == m;
                                    seg = seg.child(
                                        h_flex()
                                            .id(id_str)
                                            .cursor_pointer()
                                            .px_2()
                                            .py(px(2.0))
                                            .gap_1()
                                            .items_center()
                                            .rounded(px(6.0))
                                            .bg(if active {
                                                accent_c.opacity(0.18)
                                            } else {
                                                gpui_kit::transparent_black()
                                            })
                                            .hover(move |d| {
                                                d.bg(if active {
                                                    accent_c.opacity(0.24)
                                                } else {
                                                    p.hover
                                                })
                                            })
                                            .text_xs()
                                            .font_weight(if active {
                                                gpui_kit::FontWeight::SEMIBOLD
                                            } else {
                                                gpui_kit::FontWeight::MEDIUM
                                            })
                                            .text_color(if active { accent_c } else { p.muted })
                                            .tooltip(move |w, cx| {
                                                build_info_tooltip(
                                                    tip_t,
                                                    tip_b,
                                                    Vec::new(),
                                                    "Click to switch mode (or type /plan or /desk)",
                                                    w,
                                                    cx,
                                                )
                                            })
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.set_chat_mode(m, cx);
                                            }))
                                            .when(active, |d| {
                                                d.child(
                                                    div()
                                                        .size(px(5.5))
                                                        .rounded_full()
                                                        .bg(accent_c),
                                                )
                                            })
                                            .child(m.label()),
                                    );
                                }
                                row.child(seg)
                            })
                            // Active-only inline Web Search pill (toggled via `+` menu or `/web-search`)
                            .when(web_search_on, |row| {
                                let prov_label = web_search_provider.as_str();
                                let ws_title = format!("Web search · ON ({prov_label})");
                                let ws_body = "The built-in harness can query web search on the model's behalf and return titles, URLs, and snippets.";
                                row.child(
                                    h_flex()
                                        .id("toggle-web-search-btn")
                                        .cursor_pointer()
                                        .px_2()
                                        .py(px(3.0))
                                        .gap_1()
                                        .items_center()
                                        .rounded(px(7.0))
                                        .bg(p.accent.opacity(0.16))
                                        .border_1()
                                        .border_color(p.accent.opacity(0.4))
                                        .hover(move |d| d.bg(p.chip))
                                        .text_xs()
                                        .font_weight(gpui_kit::FontWeight::MEDIUM)
                                        .text_color(p.accent)
                                        .tooltip(move |w, cx| {
                                            build_info_tooltip(
                                                ws_title.clone(),
                                                ws_body,
                                                Vec::new(),
                                                "Click or type /web-search off to turn off",
                                                w,
                                                cx,
                                            )
                                        })
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.toggle_web_search(cx);
                                        }))
                                        .child(
                                            Icon::new(IconName::Globe)
                                                .size(px(12.0))
                                                .text_color(p.accent),
                                        )
                                        .child("Search"),
                                )
                            })
                            // Active-only inline Auto-check pill (toggled via `+` menu or `/check`)
                            .when(
                                is_builtin
                                    && !self.chat_mode.is_plan()
                                    && !self.chat_mode.is_desk()
                                    && check_enabled
                                    && check_cmd.is_some(),
                                |row| {
                                let cmd_label = check_cmd.clone().unwrap_or_default();
                                let is_lsp = cmd_label == "lsp";
                                let title = if is_lsp {
                                    "Auto-check · ON (LSP)"
                                } else {
                                    "Auto-check · ON"
                                };
                                let body = format!(
                                    "Automatically runs {} after edits so the agent catches errors on its own.",
                                    if is_lsp {
                                        "language-server diagnostics".to_string()
                                    } else {
                                        format!("`{cmd_label}`")
                                    }
                                );
                                row.child(
                                    h_flex()
                                        .id("toggle-post-edit-check-btn")
                                        .cursor_pointer()
                                        .px_2()
                                        .py(px(3.0))
                                        .gap_1()
                                        .items_center()
                                        .rounded(px(7.0))
                                        .bg(p.accent.opacity(0.16))
                                        .border_1()
                                        .border_color(p.accent.opacity(0.4))
                                        .hover(move |d| d.bg(p.chip))
                                        .text_xs()
                                        .font_weight(gpui_kit::FontWeight::MEDIUM)
                                        .text_color(p.accent)
                                        .tooltip(move |w, cx| {
                                            build_info_tooltip(
                                                title,
                                                body.clone(),
                                                Vec::new(),
                                                "Click or type /check to turn off",
                                                w,
                                                cx,
                                            )
                                        })
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.toggle_post_edit_check(cx);
                                        }))
                                        .child(
                                            Icon::new(IconName::Check)
                                                .size(px(12.0))
                                                .text_color(p.accent),
                                        )
                                        .child("Check"),
                                )
                            })
                            // Active-only inline Project Memory pill (shown when notes exist or panel is open)
                            .when(is_builtin && self.selected_project.is_some() && (mem_count > 0 || self.show_memory_panel), |row| {
                                let mem_title = if mem_count == 1 {
                                    "Project memory · 1 note active".to_string()
                                } else if mem_count > 1 {
                                    format!("Project memory · {mem_count} notes active")
                                } else {
                                    "Project memory · Empty".to_string()
                                };
                                let mem_label = if mem_count > 0 {
                                    format!("Memory ({mem_count})")
                                } else {
                                    "Memory".to_string()
                                };
                                let mem_open = self.show_memory_panel;
                                let mem_bg = if mem_open {
                                    p.accent.opacity(0.16)
                                } else {
                                    p.chip.opacity(0.6)
                                };
                                let mem_fg = if mem_open { p.accent } else { p.text };
                                let mem_border = if mem_open {
                                    p.accent.opacity(0.4)
                                } else {
                                    p.line
                                };
                                row.child(
                                    h_flex()
                                        .id("toggle-project-memory-btn")
                                        .cursor_pointer()
                                        .px_2()
                                        .py(px(3.0))
                                        .gap_1()
                                        .items_center()
                                        .rounded(px(7.0))
                                        .bg(mem_bg)
                                        .border_1()
                                        .border_color(mem_border)
                                        .hover(move |d| d.bg(p.chip))
                                        .text_xs()
                                        .font_weight(gpui_kit::FontWeight::MEDIUM)
                                        .text_color(mem_fg)
                                        .tooltip(move |w, cx| {
                                            build_info_tooltip(
                                                mem_title.clone(),
                                                "Short notes saved in .entropy/MEMORY.md that are automatically included in every chat for this project.",
                                                Vec::new(),
                                                "Click or type /memory to view or edit notes",
                                                w,
                                                cx,
                                            )
                                        })
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.toggle_memory_panel(window, cx);
                                        }))
                                        .child(
                                            Icon::new(IconName::Brain)
                                                .size(px(12.0))
                                                .text_color(mem_fg),
                                        )
                                        .child(mem_label),
                                )
                            })
                            .when(steer_supported, |row| {
                                row.child(
                                    div()
                                        .pl_1()
                                        .text_xs()
                                        .text_color(if has_pending_approval {
                                            p.warn
                                        } else {
                                            p.muted
                                        })
                                        .child(if has_pending_approval {
                                            "Enter declines & guides"
                                        } else {
                                            "Enter steers · ⌥↵ queues"
                                        }),
                                )
                            })
                            .when(self.busy && !steer_supported && has_draft, |row| {
                                row.child(
                                    div()
                                        .pl_1()
                                        .text_xs()
                                        .text_color(p.muted)
                                        .child("⌥↵ queues follow-up"),
                                )
                            })
                    })
                    // Right controls: session overrides, metrics, Model & Thinking chip, Send/Stop
                    .child(
                        h_flex()
                            .min_w_0()
                            .ml_auto()
                            .flex_wrap()
                            .justify_end()
                            .items_center()
                            .gap_1p5()
                            .when(has_session_overrides, |row| {
                                row.child(
                                    Button::new("reset-session-approvals-btn")
                                        .ghost()
                                        .xsmall()
                                        .label(session_override_label.clone())
                                        .tooltip(session_override_tip.clone())
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            if let Some(cid) = this.active_session.as_deref() {
                                                this.backend
                                                    .app
                                                    .chats
                                                    .clear_session_approvals_for(cid);
                                            }
                                            cx.notify();
                                        })),
                                )
                            })
                            .when_some(metrics_pill, |row, pill| {
                                row.child(
                                    Button::new("last-turn-metrics-pill")
                                        .ghost()
                                        .xsmall()
                                        .label(pill)
                                        .tooltip("Last turn throughput, latency & cost — click to inspect context & telemetry")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.show_context_popover = !this.show_context_popover;
                                            this.show_model_popover = false;
                                            this.show_reasoning_popover = false;
                                            cx.notify();
                                        })),
                                )
                            })
                            .child(self.render_model_thinking_popover(&loaded_models, true, p, cx))
                            .child(self.render_reasoning_popover(true, p, cx))
                            .child(if self.busy {
                                if can_steer {
                                    h_flex()
                                        .items_center()
                                        .gap_1()
                                        .child(
                                            Button::new("steer-btn")
                                                .primary()
                                                .xsmall()
                                                .label(if has_pending_approval {
                                                    "Decline & guide"
                                                } else {
                                                    "Steer"
                                                })
                                                .tooltip(if has_pending_approval {
                                                    "Decline the pending request and guide the agent instead (Enter)"
                                                } else {
                                                    "Guide the running agent mid-turn (Enter)"
                                                })
                                                .on_click(cx.listener(|this, _, window, cx| {
                                                    this.send_current(window, cx);
                                                })),
                                        )
                                        .child(
                                            Button::new("queue-btn")
                                                .xsmall()
                                                .label("Queue")
                                                .tooltip("Queue follow-up for after this turn finishes (⌥↵)")
                                                .on_click(cx.listener(|this, _, window, cx| {
                                                    this.queue_followup_current(window, cx);
                                                })),
                                        )
                                        .child(
                                            Button::new("stop-btn")
                                                .danger()
                                                .xsmall()
                                                .label("Stop")
                                                .tooltip("Stop generation (⌘.)")
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.stop_current(cx);
                                                })),
                                        )
                                        .into_any_element()
                                } else {
                                    let speech_ready = self.backend.app.speech.has_installed_model();
                                    h_flex()
                                        .flex_shrink_0()
                                        .items_center()
                                        .gap_1p5()
                                        .when(has_draft, |row| {
                                            row.child(
                                                Button::new("queue-btn-busy")
                                                    .primary()
                                                    .xsmall()
                                                    .label("Queue")
                                                    .tooltip("Queue follow-up for after this turn finishes (⌥↵)")
                                                    .on_click(cx.listener(|this, _, window, cx| {
                                                        this.queue_followup_current(window, cx);
                                                    })),
                                            )
                                        })
                                        .child(
                                            h_flex()
                                                .id("composer-voice-live-btn-busy")
                                                .h(px(28.0))
                                                .when(!is_voice_live && !voice_live_starting, |d| {
                                                    d.w(px(28.0))
                                                })
                                                .when(is_voice_live || voice_live_starting, |d| {
                                                    d.px_2()
                                                })
                                                .flex_shrink_0()
                                                .cursor_pointer()
                                                .items_center()
                                                .justify_center()
                                                .gap_1()
                                                .rounded_full()
                                                .border_1()
                                                .border_color(if is_voice_live {
                                                    p.good.opacity(0.65)
                                                } else if voice_live_starting {
                                                    p.accent.opacity(0.5)
                                                } else {
                                                    p.line
                                                })
                                                .bg(if is_voice_live {
                                                    p.good.opacity(0.16)
                                                } else if voice_live_starting {
                                                    p.accent.opacity(0.12)
                                                } else {
                                                    p.surface_subtle
                                                })
                                                .hover(move |d| {
                                                    d.bg(if is_voice_live {
                                                        p.good.opacity(0.24)
                                                    } else {
                                                        p.hover
                                                    })
                                                })
                                                .text_xs()
                                                .font_weight(gpui_kit::FontWeight::MEDIUM)
                                                .text_color(if is_voice_live {
                                                    p.good
                                                } else if voice_live_starting {
                                                    p.accent
                                                } else {
                                                    p.muted
                                                })
                                                .tooltip(move |w, cx| {
                                                    let msg = if is_voice_live {
                                                        "Voice Live is listening locally — click to stop (⌘⇧L)"
                                                    } else if voice_live_starting {
                                                        "Starting Voice Live…"
                                                    } else if speech_ready {
                                                        "Hands-free Voice Live assistant: speak to steer or act without clicking Send (⌘⇧L)"
                                                    } else {
                                                        "Install a local speech model in Settings → Speech to enable Voice Live"
                                                    };
                                                    Tooltip::new(msg).build(w, cx)
                                                })
                                                .on_click(cx.listener(|this, _, window, cx| {
                                                    this.toggle_voice_live(window, cx);
                                                }))
                                                .child(if is_voice_live {
                                                    self.render_pulsing_mic_orb(p.good, true)
                                                } else {
                                                    Icon::new(IconName::AudioWaveform)
                                                        .size(px(13.0))
                                                        .text_color(if voice_live_starting {
                                                            p.accent
                                                        } else if speech_ready {
                                                            p.text
                                                        } else {
                                                            p.muted
                                                        })
                                                        .into_any_element()
                                                })
                                                .when(is_voice_live, |d| d.child("Live")),
                                        )
                                        .child(
                                            h_flex()
                                                .id("composer-mic-btn-busy")
                                                .h(px(28.0))
                                                .when(!is_dictating && !dictating_busy, |d| d.w(px(28.0)))
                                                .when(is_dictating || dictating_busy, |d| d.px_2())
                                                .flex_shrink_0()
                                                .cursor_pointer()
                                                .items_center()
                                                .justify_center()
                                                .gap_1()
                                                .rounded_full()
                                                .border_1()
                                                .border_color(if is_dictating {
                                                    p.bad.opacity(0.65)
                                                } else if dictating_busy {
                                                    p.accent.opacity(0.5)
                                                } else {
                                                    p.line
                                                })
                                                .bg(if is_dictating {
                                                    p.bad.opacity(0.16)
                                                } else if dictating_busy {
                                                    p.accent.opacity(0.12)
                                                } else {
                                                    p.surface_subtle
                                                })
                                                .hover(move |d| {
                                                    d.bg(if is_dictating {
                                                        p.bad.opacity(0.24)
                                                    } else {
                                                        p.hover
                                                    })
                                                })
                                                .text_xs()
                                                .font_weight(gpui_kit::FontWeight::MEDIUM)
                                                .text_color(if is_dictating {
                                                    p.bad
                                                } else if dictating_busy {
                                                    p.accent
                                                } else {
                                                    p.muted
                                                })
                                                .tooltip(move |w, cx| {
                                                    let msg = if is_dictating {
                                                        "Click to stop speaking and transcribe into the chat box (⌘⇧V)"
                                                    } else if dictating_starting {
                                                        "Starting microphone…"
                                                    } else if dictating_busy {
                                                        "Transcribing voice input locally…"
                                                    } else if speech_ready {
                                                        "Dictate steer or follow-up (⌘⇧V)"
                                                    } else {
                                                        "Set up a local speech model in Settings → Speech to enable voice input"
                                                    };
                                                    Tooltip::new(msg).build(w, cx)
                                                })
                                                .on_click(cx.listener(|this, _, window, cx| {
                                                    this.toggle_composer_dictation(window, cx);
                                                }))
                                                .child(
                                                    Icon::new(if is_dictating {
                                                        IconName::AudioLines
                                                    } else if dictating_busy {
                                                        IconName::AudioWaveform
                                                    } else {
                                                        IconName::Mic
                                                    })
                                                    .size(px(13.0))
                                                    .text_color(if is_dictating {
                                                        p.bad
                                                    } else if dictating_busy {
                                                        p.accent
                                                    } else if speech_ready {
                                                        p.text
                                                    } else {
                                                        p.muted
                                                    }),
                                                )
                                                .when(is_dictating, |d| d.child("Stop")),
                                        )
                                        .child(
                                            h_flex()
                                                .id("stop-btn")
                                                .h(px(28.0))
                                                .px_3()
                                                .cursor_pointer()
                                                .items_center()
                                                .justify_center()
                                                .gap_1()
                                                .rounded_full()
                                                .bg(p.bad)
                                                .hover(move |d| d.bg(p.bad.opacity(0.88)))
                                                .text_xs()
                                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                .text_color(stop_fg)
                                                .tooltip(|w, cx| Tooltip::new("Stop generation (⌘.)").build(w, cx))
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.stop_current(cx);
                                                }))
                                                .child("■")
                                                .child("Stop"),
                                        )
                                        .into_any_element()
                                }
                            } else {
                                let speech_ready = self.backend.app.speech.has_installed_model();
                                let send_bg = if can_send { p.accent } else { p.chip };
                                let send_fg = if can_send {
                                    p.accent_text
                                } else {
                                    p.muted.opacity(0.65)
                                };
                                let send_disabled_tip: &'static str = if !has_model_for_send {
                                    "Select or download a model first"
                                } else if self.compacting {
                                    "Compacting conversation…"
                                } else if self.selected_project.is_none() {
                                    "Choose a project folder first"
                                } else {
                                    "Type a message (Enter sends · ⇧↵ newline)"
                                };
                                h_flex()
                                    .flex_shrink_0()
                                    .items_center()
                                    .gap_1p5()
                                    .child(
                                        h_flex()
                                            .id("composer-voice-live-btn")
                                            .h(px(30.0))
                                            .when(!is_voice_live && !voice_live_starting, |d| {
                                                d.w(px(30.0))
                                            })
                                            .when(is_voice_live || voice_live_starting, |d| {
                                                d.px_2p5()
                                            })
                                            .flex_shrink_0()
                                            .cursor_pointer()
                                            .items_center()
                                            .justify_center()
                                            .gap_1()
                                            .rounded_full()
                                            .border_1()
                                            .border_color(if is_voice_live {
                                                p.good.opacity(0.65)
                                            } else if voice_live_starting {
                                                p.accent.opacity(0.5)
                                            } else {
                                                p.line
                                            })
                                            .bg(if is_voice_live {
                                                p.good.opacity(0.16)
                                            } else if voice_live_starting {
                                                p.accent.opacity(0.12)
                                            } else {
                                                p.surface_subtle
                                            })
                                            .hover(move |d| {
                                                d.bg(if is_voice_live {
                                                    p.good.opacity(0.24)
                                                } else {
                                                    p.hover
                                                })
                                            })
                                            .text_xs()
                                            .font_weight(gpui_kit::FontWeight::MEDIUM)
                                            .text_color(if is_voice_live {
                                                p.good
                                            } else if voice_live_starting {
                                                p.accent
                                            } else if speech_ready {
                                                p.text
                                            } else {
                                                p.muted
                                            })
                                            .tooltip(move |w, cx| {
                                                let msg = if is_voice_live {
                                                    "Voice Live is listening locally — click to stop (⌘⇧L)"
                                                } else if voice_live_starting {
                                                    "Starting Voice Live…"
                                                } else if speech_ready {
                                                    "Hands-free Voice Live: drag images & speak to run tools automatically (⌘⇧L)"
                                                } else {
                                                    "Install a local speech model in Settings → Speech to enable Voice Live"
                                                };
                                                Tooltip::new(msg).build(w, cx)
                                            })
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.toggle_voice_live(window, cx);
                                            }))
                                            .child(if is_voice_live {
                                                self.render_pulsing_mic_orb(p.good, true)
                                            } else {
                                                Icon::new(IconName::AudioWaveform)
                                                    .size(px(14.0))
                                                    .text_color(if voice_live_starting {
                                                        p.accent
                                                    } else if speech_ready {
                                                        p.text
                                                    } else {
                                                        p.muted
                                                    })
                                                    .into_any_element()
                                            })
                                            .when(is_voice_live, |d| d.child("Live")),
                                    )
                                    .child(
                                        h_flex()
                                            .id("composer-mic-btn")
                                            .h(px(30.0))
                                            .when(!is_dictating && !dictating_busy, |d| d.w(px(30.0)))
                                            .when(is_dictating || dictating_busy, |d| d.px_2p5())
                                            .flex_shrink_0()
                                            .cursor_pointer()
                                            .items_center()
                                            .justify_center()
                                            .gap_1()
                                            .rounded_full()
                                            .border_1()
                                            .border_color(if is_dictating {
                                                p.bad.opacity(0.65)
                                            } else if dictating_busy {
                                                p.accent.opacity(0.5)
                                            } else {
                                                p.line
                                            })
                                            .bg(if is_dictating {
                                                p.bad.opacity(0.16)
                                            } else if dictating_busy {
                                                p.accent.opacity(0.12)
                                            } else {
                                                p.surface_subtle
                                            })
                                            .hover(move |d| {
                                                d.bg(if is_dictating {
                                                    p.bad.opacity(0.24)
                                                } else {
                                                    p.hover
                                                })
                                            })
                                            .text_xs()
                                            .font_weight(gpui_kit::FontWeight::MEDIUM)
                                            .text_color(if is_dictating {
                                                p.bad
                                            } else if dictating_busy {
                                                p.accent
                                            } else if speech_ready {
                                                p.text
                                            } else {
                                                p.muted
                                            })
                                            .tooltip(move |w, cx| {
                                                let msg = if is_dictating {
                                                    "Click to stop speaking and transcribe into the chat box (⌘⇧V)"
                                                } else if dictating_starting {
                                                    "Starting microphone…"
                                                } else if dictating_busy {
                                                    "Transcribing voice input locally…"
                                                } else if speech_ready {
                                                    "Dictate into the chat box using your local speech model (⌘⇧V)"
                                                } else {
                                                    "Set up a local speech model in Settings → Speech to enable voice input"
                                                };
                                                Tooltip::new(msg).build(w, cx)
                                            })
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.toggle_composer_dictation(window, cx);
                                            }))
                                            .child(
                                                Icon::new(if is_dictating {
                                                    IconName::AudioLines
                                                } else if dictating_busy {
                                                    IconName::AudioWaveform
                                                } else {
                                                    IconName::Mic
                                                })
                                                .size(px(14.0))
                                                .text_color(if is_dictating {
                                                    p.bad
                                                } else if dictating_busy {
                                                    p.accent
                                                } else if speech_ready {
                                                    p.text
                                                } else {
                                                    p.muted
                                                }),
                                            )
                                            .when(is_dictating, |d| d.child("Stop")),
                                    )
                                    .child(
                                        h_flex()
                                            .id("send-btn")
                                            .size(px(30.0))
                                            .flex_shrink_0()
                                            .items_center()
                                            .justify_center()
                                            .rounded_full()
                                            .bg(send_bg)
                                            .text_sm()
                                            .font_weight(gpui_kit::FontWeight::BOLD)
                                            .text_color(send_fg)
                                            .when(can_send, |el| {
                                                el.cursor_pointer()
                                                    .hover(move |d| d.bg(p.accent.opacity(0.88)))
                                                    .tooltip(|w, cx| Tooltip::new("Send message (Enter · ⇧↵ newline)").build(w, cx))
                                                    .on_click(cx.listener(|this, _, window, cx| {
                                                        this.send_current(window, cx);
                                                    }))
                                            })
                                            .when(!can_send, |el| {
                                                el.tooltip(move |w, cx| {
                                                    Tooltip::new(send_disabled_tip).build(w, cx)
                                                })
                                            })
                                            .child("↑"),
                                    )
                                    .into_any_element()
                            }),
                    ),
            );

        dock.child(card)
    }
}

/// Opt-in GPUI frame render telemetry enabled via `SUPERVISER_PERF_LOG=1`.
/// Costs a single relaxed `OnceLock` check (~0 ns) when unset.
struct RenderPerfGuard {
    started: Option<Instant>,
    total_blocks: usize,
    rendered_blocks: usize,
    sidebar_rows: usize,
    busy: bool,
}

impl RenderPerfGuard {
    #[inline]
    fn start(total_blocks: usize, busy: bool) -> Self {
        static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let enabled = *ENABLED.get_or_init(|| {
            std::env::var("SUPERVISER_PERF_LOG")
                .map(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "yes"))
                .unwrap_or(false)
        });
        Self {
            started: enabled.then(Instant::now),
            total_blocks,
            rendered_blocks: 0,
            sidebar_rows: 0,
            busy,
        }
    }

    #[inline]
    fn set_counts(&mut self, rendered_blocks: usize, sidebar_rows: usize) {
        self.rendered_blocks = rendered_blocks;
        self.sidebar_rows = sidebar_rows;
    }
}

impl Drop for RenderPerfGuard {
    fn drop(&mut self) {
        let Some(started) = self.started else {
            return;
        };
        let elapsed_us = started.elapsed().as_micros() as u64;
        use std::sync::atomic::{AtomicU64, Ordering};
        static FRAMES: AtomicU64 = AtomicU64::new(0);
        static TOTAL_US: AtomicU64 = AtomicU64::new(0);
        static MAX_US: AtomicU64 = AtomicU64::new(0);

        let frame_no = FRAMES.fetch_add(1, Ordering::Relaxed) + 1;
        let sum_us = TOTAL_US.fetch_add(elapsed_us, Ordering::Relaxed) + elapsed_us;
        let mut prev_max = MAX_US.load(Ordering::Relaxed);
        while elapsed_us > prev_max {
            match MAX_US.compare_exchange_weak(
                prev_max,
                elapsed_us,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(cur) => prev_max = cur,
            }
        }
        if elapsed_us >= 8_000 {
            tracing::info!(
                target: "superviser_perf",
                elapsed_ms = elapsed_us as f64 / 1_000.0,
                total_blocks = self.total_blocks,
                rendered_blocks = self.rendered_blocks,
                sidebar_rows = self.sidebar_rows,
                busy = self.busy,
                "slow ChatWindow::render frame"
            );
        }
        if frame_no.is_multiple_of(60) {
            let max_us = MAX_US.swap(0, Ordering::Relaxed);
            TOTAL_US.store(0, Ordering::Relaxed);
            tracing::info!(
                target: "superviser_perf",
                frames = frame_no,
                avg_ms = (sum_us as f64 / 60.0) / 1_000.0,
                max_ms = max_us as f64 / 1_000.0,
                total_blocks = self.total_blocks,
                rendered_blocks = self.rendered_blocks,
                sidebar_rows = self.sidebar_rows,
                busy = self.busy,
                "ChatWindow::render 60-frame summary"
            );
        }
    }
}

impl Render for ChatWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mut _perf_guard = RenderPerfGuard::start(self.blocks.len(), self.busy);
        // The open chat is never rewritten by "Delete old tool-call output".
        superviser_backend::tool_output_retention::note_open_chat(
            cx.entity_id().as_u64(),
            self.active_session.as_deref(),
        );
        // The split pane's thread is open too (keyed apart from the main pane).
        superviser_backend::tool_output_retention::note_open_chat(
            cx.entity_id().as_u64() | (1 << 63),
            self.split_thread_pane
                .as_ref()
                .map(|split| split.session_id.as_str()),
        );
        if self.loading_chat_gen.is_none() && self.pending_restore_scroll_y.is_none() {
            self.sync_scroll_state();
        }
        if let Some((target_gen, target_block)) = self.pending_jump_block.take()
            && target_gen == self.chat_gen
        {
            let ent = cx.entity().downgrade();
            window.on_next_frame(move |_, cx| {
                if let Some(view) = ent.upgrade() {
                    view.update(cx, |this, cx| {
                        if this.chat_gen == target_gen {
                            this.jump_to_block(target_block, cx);
                        }
                    });
                }
            });
        }

        let is_dark = cx.theme().mode == ThemeMode::Dark;
        let p = palette(is_dark);

        // Short-circuit building the hidden chat workspace when the opaque fullscreen
        // presentation overlay is active (and ensure any native WebView is hidden beneath it).
        if let Some(pres) = self.active_presentation.as_ref() {
            if let Ok(mut host) = self.html_preview_host.try_borrow_mut() {
                host.hide();
            }
            return h_flex()
                .id("chat-window-root")
                .relative()
                .size_full()
                .bg(p.bg)
                .text_color(p.text)
                .track_focus(&self.focus_handle)
                .key_context("ChatWindow")
                .on_action(cx.listener(|this, _: &Dismiss, window, cx| {
                    this.handle_dismiss(window, cx);
                }))
                .on_key_down(cx.listener(|this, ev: &KeyDownEvent, window, cx| {
                    this.handle_key_down(ev, window, cx);
                }))
                .child(self.render_presentation_overlay(pres, window, cx));
        }

        let proj = self
            .selected_project
            .as_deref()
            .and_then(|id| self.backend.app.project(id));
        let header_project_settings = proj.as_ref().map(|pr| {
            (
                pr.id.clone(),
                pr.name.clone(),
                pr.main().display().to_string(),
            )
        });

        let has_open_chat = self.active_session.is_some() || self.draft_open;
        let show_header = has_open_chat || proj.is_some();
        let active_title = self
            .active_session
            .as_deref()
            .and_then(|id| self.sessions.iter().find(|s| s.id == id))
            .map(|s| self.display_session_title(s))
            .unwrap_or_else(|| "New thread".into());

        let usage_ratio = self
            .usage
            .filter(|u| u.size > 0)
            .map(|u| u.used as f64 / u.size as f64);
        let is_long_chat =
            self.active_session.is_some() && !self.busy && usage_ratio.is_some_and(|r| r >= LONG_CHAT_RATIO);

        let loaded = self.backend.app.models();
        let loading_models: Vec<(String, String, f32, String)> = loaded
            .iter()
            .filter_map(|m| match &m.state {
                LoadState::Loading { progress, stage } => Some((
                    m.id.clone(),
                    m.name.clone(),
                    progress.unwrap_or(0.04).clamp(0.02, 0.99),
                    stage.clone().unwrap_or_else(|| "Loading model…".into()),
                )),
                _ => None,
            })
            .collect();
        let selected_is_running = self.selected_model.as_deref().is_some_and(|id| {
            loaded
                .iter()
                .any(|m| m.id == id && matches!(m.state, LoadState::Running { .. }))
        });
        let loaded_explain_model_name: Option<String> = self
            .selected_model
            .as_deref()
            .and_then(|sel| {
                loaded
                    .iter()
                    .find(|m| m.id == sel && matches!(m.state, LoadState::Running { .. }))
                    .map(|m| m.name.clone())
            })
            .or_else(|| {
                loaded
                    .iter()
                    .find(|m| matches!(m.state, LoadState::Running { .. }))
                    .map(|m| m.name.clone())
            });
        let selected_loading = self.selected_model.as_deref().and_then(|id| {
            loading_models.iter().find(|(mid, _, _, _)| mid == id).cloned()
        });
        let has_loading_models = !loading_models.is_empty();
        let has_model =
            self.engine.is_subscription() || self.selected_model.is_some();
        let composer_has_content = !self.composer.read(cx).value().trim().is_empty()
            || !self.pending_images.is_empty()
            || !self.pending_pasted_texts.is_empty()
            || !self.pending_quotes.is_empty()
            || !self.pending_secrets.is_empty()
            || self.active_skill.is_some();
        let can_send = !self.busy
            && !self.compacting
            && proj.is_some()
            && has_model
            && composer_has_content;

        let judge_loading = matches!(
            *self.backend.app.judge_status.lock_or_recover(),
            JudgeStatus::Loading
        );
        let waiting_for_user = self
            .blocks
            .iter()
            .any(|b| matches!(b, ChatBlock::ToolCall(tc) if tc.approval.is_some()));
        let elapsed_secs = self
            .working_since
            .map(|t| t.elapsed().as_secs())
            .unwrap_or(0);
        let elapsed = format_elapsed(elapsed_secs);
        let working_pulse_phase = (elapsed_secs % 3) as usize;
        let is_first_turn = self
            .blocks
            .iter()
            .filter(|b| matches!(b, ChatBlock::User { .. }))
            .count()
            <= 1;
        let esc_stop_armed = self.busy
            && self
                .last_esc_stop_prompt
                .is_some_and(|t| t.elapsed() < Duration::from_millis(1500));
        let (model_active_calls, model_parallel_slots) =
            if self.busy && !self.engine.is_subscription() {
                self.backend
                    .app
                    .model_concurrency_info(self.selected_model.as_deref())
            } else {
                (0, 1)
            };
        let live_thought_toks = if self.busy && matches!(self.working_phase, WorkingPhase::Thinking)
        {
            self.blocks
                .iter()
                .rev()
                .find_map(|b| match b {
                    ChatBlock::Thinking { key, text, .. }
                        if key == "live-thought" || key == "current" =>
                    {
                        Some(approx_thought_tokens(text))
                    }
                    _ => None,
                })
                .unwrap_or(0)
        } else {
            0
        };
        let slot_share_suffix =
            if model_active_calls > 1 && model_parallel_slots > 1 {
                format!(" · {model_active_calls}/{model_parallel_slots} slots active")
            } else {
                String::new()
            };
        let working_text = if esc_stop_armed {
            "Press Esc again (or ⌘.) to stop generation".to_string()
        } else if self.compacting {
            "Compacting earlier turns…".to_string()
        } else if waiting_for_user {
            "Waiting for you: allow or deny the request above.".to_string()
        } else if let Some((_, name, frac, stage)) = &selected_loading {
            format!("Loading {name} — {stage} ({:.0}%)", frac * 100.0)
        } else if judge_loading {
            format!("Starting safety judge… {elapsed}")
        } else {
            match self.working_phase {
                WorkingPhase::StartingAgent => format!("Starting agent… {elapsed}"),
                WorkingPhase::ReadingPrompt => {
                    if model_active_calls > 1 && model_parallel_slots <= 1 {
                        format!(
                            "Waiting for model slot… {elapsed} ({model_active_calls} threads sharing 1 slot)"
                        )
                    } else if is_first_turn {
                        format!(
                            "Reading prompt & tools… {elapsed} (first turn builds prompt cache){slot_share_suffix}"
                        )
                    } else {
                        format!("Reading prompt… {elapsed}{slot_share_suffix}")
                    }
                }
                WorkingPhase::Thinking => {
                    if live_thought_toks > 0 {
                        format!(
                            "Thinking… {elapsed} · ~{} tok{slot_share_suffix}",
                            format_tokens(live_thought_toks as u64)
                        )
                    } else {
                        format!("Thinking… {elapsed}{slot_share_suffix}")
                    }
                }
                WorkingPhase::Writing => format!("Writing… {elapsed}{slot_share_suffix}"),
                WorkingPhase::RunningTool => format!("Running tool… {elapsed}"),
            }
        };

        let slash_query = self.active_slash_query(cx);

        let (
            active_sessions_empty,
            working_count,
            working_expanded,
            snoozed_count,
            snoozed_expanded,
            archived_count,
            archived_expanded,
            search_empty,
            group_by_project,
            rendered_pinned_sessions,
            rendered_active_sessions,
            virtual_active_list,
            rendered_working_sessions,
            rendered_snoozed_sessions,
            rendered_archived_sessions,
        ) = if self.sidebar_collapsed {
            (
                false,
                0usize,
                false,
                0usize,
                false,
                0usize,
                false,
                true,
                false,
                Vec::new(),
                Vec::new(),
                None,
                Vec::new(),
                Vec::new(),
                Vec::new(),
            )
        } else {
        let part = self.partition_sidebar_sessions(cx);
        let pinned_sessions = &part.pinned;
        let active_sessions = &part.active;
        let working_sessions = &part.working;
        let snoozed_sessions = &part.snoozed;
        let archived_sessions = &part.archived;
        let group_by_project = part.group_by_project;
        let search_empty = part.search_empty;
        // Sidebar Shift Guard: detect non-user order changes so background arrivals/completions
        // cannot hijack a click that was already on its way.
        let current_order: Vec<(String, String)> = pinned_sessions
            .iter()
            .chain(active_sessions.iter())
            .chain(working_sessions.iter())
            .map(|(s, _)| (s.project_id.clone(), s.id.clone()))
            .collect();
        {
            let mut prev = self.last_sidebar_order.borrow_mut();
            if !prev.is_empty() && *prev != current_order {
                let own_move = self
                    .last_sidebar_user_action_at
                    .is_some_and(|t| t.elapsed() < Duration::from_millis(500));
                if !own_move {
                    self.last_sidebar_shift_at.set(Some(Instant::now()));
                }
            }
            *prev = current_order;
        }
        let active_subagents = std::rc::Rc::new(self.backend.app.subagents.active_count_by_session());
        let active_pr_watches = std::rc::Rc::new(self.backend.app.pr_watcher.active_watches_by_session());
        let chat_titles = self.chat_titles_snapshot_with_optimistic();
        let sidebar_theme_cfg = std::rc::Rc::new(crate::theme::current_theme_config());
        let any_subscription_session = self.sessions.iter().any(|item| item.engine.is_subscription());
        let working_count = working_sessions.len();
        let working_expanded = self.show_working_shelf
            || working_sessions
                .iter()
                .any(|(s, _)| self.active_session.as_deref() == Some(s.id.as_str()));
        let snoozed_count = snoozed_sessions.len();
        let snoozed_expanded = self.show_snoozed
            || !search_empty
            || snoozed_sessions
                .iter()
                .any(|(s, _)| self.active_session.as_deref() == Some(s.id.as_str()));
        let archived_count = archived_sessions.len();
        let archived_expanded = self.show_archived
            || !search_empty
            || archived_sessions
                .iter()
                .any(|(s, _)| self.active_session.as_deref() == Some(s.id.as_str()));
        // Only snapshot lightweight project header metadata when grouped sidebar view is active
        // (avoids cloning every full `Project` struct + rules + custom prompts on each 33ms frame).
        let sidebar_projects: Vec<(String, String, Isolation, std::path::PathBuf)> =
            if group_by_project {
                self.backend
                    .app
                    .settings
                    .lock_or_recover()
                    .projects
                    .iter()
                    .map(|pr| {
                        (
                            pr.id.clone(),
                            pr.name.clone(),
                            pr.isolation,
                            pr.main().to_path_buf(),
                        )
                    })
                    .collect()
            } else {
                Vec::new()
            };
        let draft_model = if self.engine.is_subscription() {
            self.selected_model_name()
        } else {
            self.selected_model
                .as_deref()
                .map(|id| self.model_name(id))
        };
        // Clear `⌘` jump badges if the window is no longer active (e.g., after `⌘+Tab` away).
        if self.cmd_held && !window.is_window_active() {
            self.cmd_held = false;
        }
        // Assign `⌘1`–`⌘9` jump badges in the exact top-to-bottom order used by
        // `jump_to_visible_thread_index` (Pinned → Active → expanded Working shelf).
        let mut next_shortcut: u8 = 1;
        let mut alloc_shortcut = || -> Option<u8> {
            if next_shortcut <= 9 {
                let n = next_shortcut;
                next_shortcut += 1;
                Some(n)
            } else {
                None
            }
        };
        let rendered_pinned_sessions: Vec<gpui_kit::AnyElement> = pinned_sessions
            .iter()
            .enumerate()
            .map(|(i, (s, depth))| {
                let sc = alloc_shortcut();
                self.render_session_row(
                    20_000 + i,
                    s,
                    *depth,
                    false,
                    true,
                    search_empty,
                    any_subscription_session,
                    sc,
                    &active_subagents,
                    &active_pr_watches,
                    &chat_titles,
                    &sidebar_theme_cfg,
                    p,
                    window,
                    cx,
                )
                .into_any_element()
            })
            .collect();

        // Build virtualized items for `SidebarListView`'s `uniform_list` across ALL three active
        // sidebar modes: flat list, grouped by project, and search results.
        let virtual_items: Vec<sidebar_list::SidebarVirtualItem> = if group_by_project {
            // Order projects by most-recently-active chat, then append any remaining configured projects.
            let mut project_order: Vec<(String, String, Isolation)> = Vec::new();
            for (s, _) in active_sessions {
                if !project_order.iter().any(|(pid, _, _)| pid == &s.project_id) {
                    project_order.push((s.project_id.clone(), s.project_name.clone(), s.isolation));
                }
            }
            for (pr_id, pr_name, pr_iso, _) in &sidebar_projects {
                if !project_order.iter().any(|(pid, _, _)| pid == pr_id) {
                    project_order.push((pr_id.clone(), pr_name.clone(), *pr_iso));
                }
            }
            let mut items = Vec::with_capacity(active_sessions.len() + project_order.len() + 1);
            for (gi, (pid, pname, piso)) in project_order.into_iter().enumerate() {
                let group_items: Vec<&(SessionMeta, usize)> = active_sessions
                    .iter()
                    .filter(|(s, _)| s.project_id == pid)
                    .collect();
                let has_draft_here = self.active_session.is_none()
                    && self.draft_open
                    && self.selected_project.as_deref() == Some(pid.as_str());
                let is_collapsed = self.collapsed_projects.contains(&pid) && !has_draft_here;
                let has_waiting_approval = group_items.iter().any(|(s, _)| {
                    self.pending_approvals_by_session
                        .get(&s.id)
                        .is_some_and(|list| !list.is_empty())
                        || self.pending_user_questions_by_session.contains_key(&s.id)
                });
                let has_busy = group_items
                    .iter()
                    .any(|(s, _)| self.working_since_by_session.contains_key(&s.id));
                let folder = sidebar_projects
                    .iter()
                    .find(|(id, _, _, _)| id == &pid)
                    .map(|(_, _, _, folder)| folder.clone());
                items.push(sidebar_list::SidebarVirtualItem::ProjectHeader {
                    group_idx: gi,
                    project_id: pid,
                    project_name: pname,
                    count: group_items.len(),
                    is_collapsed,
                    has_waiting_approval,
                    has_busy,
                    folder,
                });
                if !is_collapsed {
                    if has_draft_here {
                        items.push(sidebar_list::SidebarVirtualItem::ProjectDraft {
                            isolation: piso,
                            draft_model: draft_model.clone(),
                        });
                    }
                    for (s, depth) in group_items {
                        items.push(sidebar_list::SidebarVirtualItem::Session {
                            session: s.clone(),
                            depth: *depth,
                            show_project_header: false,
                            in_group: true,
                            shortcut_index: alloc_shortcut(),
                        });
                    }
                }
            }
            items
        } else {
            active_sessions
                .iter()
                .map(|(s, depth)| sidebar_list::SidebarVirtualItem::Session {
                    session: s.clone(),
                    depth: *depth,
                    show_project_header: true,
                    in_group: false,
                    shortcut_index: alloc_shortcut(),
                })
                .collect()
        };
        let use_virtual_active_list = !virtual_items.is_empty();
        let rendered_active_sessions: Vec<gpui_kit::AnyElement> = Vec::new();
        let rendered_working_sessions: Vec<gpui_kit::AnyElement> = if working_expanded {
            working_sessions
                .iter()
                .enumerate()
                .map(|(i, (s, depth))| {
                    let sc = alloc_shortcut();
                    self.render_session_row(
                        30_000 + i,
                        s,
                        *depth,
                        false,
                        true,
                        search_empty,
                        any_subscription_session,
                        sc,
                        &active_subagents,
                        &active_pr_watches,
                        &chat_titles,
                        &sidebar_theme_cfg,
                        p,
                        window,
                        cx,
                    )
                    .into_any_element()
                })
                .collect()
        } else {
            Vec::new()
        };
        let rendered_snoozed_sessions: Vec<gpui_kit::AnyElement> = if snoozed_expanded {
            snoozed_sessions
                .iter()
                .enumerate()
                .map(|(i, (s, depth))| {
                    let wake_badge = self
                        .snooze_wake_at(&s.project_id, &s.id)
                        .map(|ts| format_snooze_until(ts, now_unix_secs()));
                    v_flex()
                        .w_full()
                        .gap_0p5()
                        .child(
                            self.render_session_row(
                                40_000 + i,
                                s,
                                *depth,
                                false,
                                true,
                                search_empty,
                                any_subscription_session,
                                None,
                                &active_subagents,
                                &active_pr_watches,
                                &chat_titles,
                                &sidebar_theme_cfg,
                                p,
                                window,
                                cx,
                            ),
                        )
                        .when_some(wake_badge, |row, until| {
                            row.child(
                                h_flex()
                                    .px_2p5()
                                    .pb_0p5()
                                    .gap_1()
                                    .items_center()
                                    .text_size(px(10.5))
                                    .text_color(p.muted.opacity(0.85))
                                    .child(Icon::new(IconName::Clock).size(px(10.0)).text_color(p.warn))
                                    .child(format!("Wakes {until}")),
                            )
                        })
                        .into_any_element()
                })
                .collect()
        } else {
            Vec::new()
        };
        let rendered_archived_sessions: Vec<gpui_kit::AnyElement> = if archived_expanded {
            archived_sessions
                .iter()
                .enumerate()
                .map(|(i, (s, depth))| {
                    self.render_session_row(
                        10_000 + i,
                        s,
                        *depth,
                        true,
                        true,
                        search_empty,
                        any_subscription_session,
                        None,
                        &active_subagents,
                        &active_pr_watches,
                        &chat_titles,
                        &sidebar_theme_cfg,
                        p,
                        window,
                        cx,
                    )
                    .into_any_element()
                })
                .collect()
        } else {
            Vec::new()
        };
        let active_empty_all = active_sessions.is_empty()
            && pinned_sessions.is_empty()
            && working_sessions.is_empty();
        let virtual_active_list: Option<gpui_kit::AnyElement> = if use_virtual_active_list {
            {
                let mut snap = self.sidebar_list_snapshot.borrow_mut();
                snap.items = virtual_items;
                snap.search_empty = search_empty;
                snap.group_by_project = group_by_project;
                snap.active_subagents = std::rc::Rc::clone(&active_subagents);
                snap.active_pr_watches = std::rc::Rc::clone(&active_pr_watches);
                snap.chat_titles = std::sync::Arc::clone(&chat_titles);
                snap.theme_cfg = std::rc::Rc::clone(&sidebar_theme_cfg);
                snap.any_subscription_session = any_subscription_session;
                snap.cmd_held = self.cmd_held;
                snap.palette = Some(p);
                snap.is_dark = is_dark;
            }
            Some(
                div()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .flex()
                    .flex_col()
                    .child(self.sidebar_list_view.clone())
                    .into_any_element(),
            )
        } else {
            None
        };
        (
            active_empty_all,
            working_count,
            working_expanded,
            snoozed_count,
            snoozed_expanded,
            archived_count,
            archived_expanded,
            search_empty,
            group_by_project,
            rendered_pinned_sessions,
            rendered_active_sessions,
            virtual_active_list,
            rendered_working_sessions,
            rendered_snoozed_sessions,
            rendered_archived_sessions,
        )
        };

        let is_empty = self.blocks.is_empty();
        // Never flash the centered empty-state hero while an existing thread is loading from disk.
        let centered_empty =
            is_empty && proj.is_some() && self.loading_chat_gen.is_none() && self.active_session.is_none();
        let mut rendered_blocks: Vec<gpui_kit::AnyElement> = Vec::new();
        let turn_folds = self.turn_folds_cached();
        let turn_edit_summaries = self.turn_edit_summaries_cached();
        let loaded_explain_ref = loaded_explain_model_name.as_deref();
        let active_find_matches: Vec<usize> = if self.show_transcript_find {
            let q = self.transcript_find_input.read(cx).value().to_string();
            self.transcript_find_matches(&q)
        } else {
            Vec::new()
        };
        let (render_start_idx, hidden_earlier_turns) =
            turn_folding::compute_visible_window_start(&self.blocks, self.visible_turn_window);
        if hidden_earlier_turns > 0 {
            let step = turn_folding::DEFAULT_VISIBLE_TURNS;
            let show_more_count = hidden_earlier_turns.min(step);
            let plural = if hidden_earlier_turns == 1 { "" } else { "s" };
            rendered_blocks.push(
                h_flex()
                    .id("earlier-turns-window-bar")
                    .w_full()
                    .px_3()
                    .py_2()
                    .gap_2()
                    .items_center()
                    .justify_between()
                    .rounded(crate::design::radius::SM)
                    .bg(p.surface_subtle)
                    .border_1()
                    .border_color(p.line.opacity(0.75))
                    .child(
                        div()
                            .text_xs()
                            .text_color(p.muted)
                            .child(format!(
                                "{hidden_earlier_turns} earlier turn{plural} collapsed for fast scrolling"
                            )),
                    )
                    .child(
                        h_flex()
                            .gap_1p5()
                            .items_center()
                            .child(
                                Button::new("show-earlier-turns-step")
                                    .ghost()
                                    .xsmall()
                                    .label(format!("Show {show_more_count} earlier"))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        let next = this
                                            .visible_turn_window
                                            .map(|n| n.saturating_add(step));
                                        this.visible_turn_window = next;
                                        this.block_content_tops.borrow_mut().clear();
                                        cx.notify();
                                    })),
                            )
                            .child(
                                Button::new("show-all-turns")
                                    .ghost()
                                    .xsmall()
                                    .label("Show all")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.visible_turn_window = None;
                                        this.block_content_tops.borrow_mut().clear();
                                        cx.notify();
                                    })),
                            ),
                    )
                    .into_any_element(),
            );
        }
        let last_assistant_idx: Option<usize> = self.blocks.iter().rposition(|b| {
            matches!(b, ChatBlock::Assistant { text, .. } if !text.trim().is_empty())
        });
        let subagent_by_id: HashMap<&str, &SubagentRecord> = self
            .subagents
            .iter()
            .map(|s| (s.id.as_str(), s))
            .collect();
        let selected_proj_ref = proj.as_ref();
        let mut bi = render_start_idx;
        let mut fold_cursor = 0usize;
        let mut expanded_fold_end: usize = 0;
        while bi < self.blocks.len() {
            while fold_cursor < turn_folds.len() && turn_folds[fold_cursor].start < bi {
                fold_cursor += 1;
            }
            if let Some(fold) = turn_folds.get(fold_cursor).filter(|f| f.start == bi) {
                fold_cursor += 1;
                let has_find_hit = active_find_matches
                    .iter()
                    .any(|&m| m >= fold.start && m < fold.end);
                let fold_expanded =
                    self.expanded_turn_folds.contains(&fold.turn_key) || has_find_hit;
                rendered_blocks.push(
                    self.render_turn_fold_row(fold, fold_expanded, p, cx)
                        .into_any_element(),
                );
                if !fold_expanded {
                    bi = fold.end;
                    continue;
                }
                expanded_fold_end = expanded_fold_end.max(fold.end);
            }
            if is_work_block(&self.blocks[bi]) {
                let start = bi;
                while bi < self.blocks.len() && is_work_block(&self.blocks[bi]) {
                    bi += 1;
                }
                let slice = &self.blocks[start..bi];
                let group_id = work_group_id(&slice[0]).unwrap_or(start);
                let is_live = self.busy && bi == self.blocks.len();
                let has_find_hit = active_find_matches
                    .iter()
                    .any(|&m| m >= start && m < bi);
                let inside_expanded_fold = start < expanded_fold_end;
                if self.tool_visibility == turn_folding::ToolCallVisibility::ShowAll
                    || has_find_hit
                    || inside_expanded_fold
                {
                    let indices: Vec<usize> = (start..bi).collect();
                    let block_refs: Vec<&ChatBlock> = slice.iter().collect();
                    rendered_blocks.push(
                        self.render_work_group(
                            group_id,
                            &indices,
                            &block_refs,
                            is_live,
                            loaded_explain_ref,
                            selected_proj_ref,
                            &subagent_by_id,
                            window,
                            cx,
                        )
                        .into_any_element(),
                    );
                } else {
                    let mut filtered_indices = Vec::new();
                    let mut filtered_blocks: Vec<&ChatBlock> = Vec::new();
                    for (offset, b) in slice.iter().enumerate() {
                        if turn_folding::work_block_visible(b, self.tool_visibility) {
                            filtered_indices.push(start + offset);
                            filtered_blocks.push(b);
                        }
                    }
                    if !filtered_blocks.is_empty() {
                        rendered_blocks.push(
                            self.render_work_group(
                                group_id,
                                &filtered_indices,
                                &filtered_blocks,
                                is_live,
                                loaded_explain_ref,
                                selected_proj_ref,
                                &subagent_by_id,
                                window,
                                cx,
                            )
                            .into_any_element(),
                        );
                    }
                }
            } else {
                let empty_assistant = matches!(
                    &self.blocks[bi],
                    ChatBlock::Assistant {
                        text,
                        guard_notes,
                        ..
                    } if text.trim().is_empty() && guard_notes.is_empty()
                );
                if !empty_assistant {
                    rendered_blocks.push(
                        self.render_block(
                            bi,
                            &self.blocks[bi],
                            last_assistant_idx,
                            &active_find_matches,
                            &turn_edit_summaries,
                            loaded_explain_ref,
                            selected_proj_ref,
                            &subagent_by_id,
                            window,
                            cx,
                        )
                        .into_any_element(),
                    );
                }
                bi += 1;
            }
        }
        _perf_guard.set_counts(
            rendered_blocks.len(),
            rendered_pinned_sessions.len()
                + rendered_active_sessions.len()
                + rendered_working_sessions.len()
                + rendered_snoozed_sessions.len()
                + rendered_archived_sessions.len(),
        );

        let archived_toggle_focus = window
            .use_keyed_state("toggle-archived-focus", cx, |_, cx| cx.focus_handle())
            .read(cx)
            .clone();
        let archived_toggle_focused = archived_toggle_focus.is_focused(window);
        let active_proj_badge = proj.as_ref().map(|pr| {
            let (bg, fg) = project_badge_colors(&pr.id, is_dark);
            (project_monogram(&pr.name), pr.name.clone(), pr.isolation, bg, fg)
        });

        let drop_accent = p.accent;
        let pending_images_snapshot = self.pending_images.clone();
        let filter_proj_badge = self.filter_project.as_deref().and_then(|fid| {
            let pr = self.backend.app.project(fid)?;
            let (bg, fg) = project_badge_colors(&pr.id, is_dark);
            Some((project_monogram(&pr.name), pr.name, bg, fg))
        });

        // Compute right-hand drawers & responsive floating workspace info panel fit.
        let inspected_rec = self
            .inspected_subagent
            .as_deref()
            .and_then(|id| self.subagents.iter().find(|s| s.id == id))
            .cloned();
        let full_sub = self.subagent_full_view && inspected_rec.is_some();
        let viewport_w = window.viewport_size().width.as_f32();
        let show_unified_right_dock = proj.is_some()
            && !full_sub
            && !self.chat_mode.is_desk()
            && self.is_right_dock_visible();
        let split_w = if !full_sub && self.split_thread_pane.is_some() {
            390.0
        } else {
            0.0
        };
        let right_drawers_w = if full_sub {
            viewport_w
        } else if show_unified_right_dock {
            let (min_w, max_w) = self.active_drawer_width_bounds(viewport_w);
            let dock_w = if self.right_dock_expanded {
                max_w
            } else {
                self.diff_drawer_width.clamp(min_w, max_w)
            };
            dock_w + split_w
        } else if self.chat_mode.is_desk() && self.show_desk_drawer {
            let (min_w, max_w) = self.active_drawer_width_bounds(viewport_w);
            self.diff_drawer_width.clamp(min_w, max_w) + split_w
        } else {
            split_w
        };
        let sidebar_w = if self.sidebar_collapsed {
            0.0
        } else {
            self.sidebar_width.clamp(256.0, 420.0)
        };
        let sidebar_active_count = self
            .sessions
            .iter()
            .filter(|s| !self.is_archived(&s.project_id, &s.id) && self.session_is_active_work(s))
            .count();
        let sidebar_attention_count = self
            .sessions
            .iter()
            .filter(|s| !self.is_archived(&s.project_id, &s.id) && self.session_needs_attention(s))
            .count();
        let info_panel_fits = proj.is_some() && !full_sub && !self.chat_mode.is_desk();
        let show_floating_info_panel = show_unified_right_dock
            && self.active_right_dock_tab() == file_viewer::RightDockTab::Workspace;
        self.info_panel_last_rendered
            .set(show_floating_info_panel.then(Instant::now));
        let any_modal_over_preview = self
            .active_modal
            .as_ref()
            .is_some_and(ActiveModal::covers_preview)
            || self.show_context_popover
            || self.show_model_popover
            || self.show_reasoning_popover
            || self.show_memory_panel
            || self.show_skills_panel
            || self.git_panel.is_some()
            || self.pending_handoff.is_some()
            || self.confirm_delete_chat.is_some()
            || self.confirm_git_merge.is_some()
            || self.confirm_git_ship
            || self.confirm_discard_subagent_patch.is_some()
            || self.skill_editor.is_some();
        let preview_webview_active = show_unified_right_dock
            && self.active_right_dock_tab() == file_viewer::RightDockTab::Preview
            && self.preview_target.as_ref().is_some_and(|t| t.is_web())
            && !self.preview_show_source
            && !any_modal_over_preview;
        self.doc_preview_webview_active =
            self.doc_preview_webview_wanted(show_unified_right_dock, any_modal_over_preview);
        if !preview_webview_active
            && !self.doc_preview_webview_active
            && let Ok(mut host) = self.html_preview_host.try_borrow_mut()
        {
            host.hide();
        }

        let root_el = h_flex()
            .id("chat-window-root")
            .relative()
            .size_full()
            .bg(p.bg)
            .text_color(p.text)
            .when(
                self.diff_resizing.is_some() || self.sidebar_resizing.is_some(),
                |d| d.cursor_col_resize(),
            )
            .when(self.terminal_resizing.is_some(), |d| d.cursor_row_resize())
            .on_mouse_move(cx.listener(|this, ev: &gpui_kit::MouseMoveEvent, window, cx| {
                if let Some((start_y, start_h)) = this.terminal_resizing {
                    if ev.pressed_button != Some(MouseButton::Left) {
                        this.terminal_resizing = None;
                        cx.notify();
                        return;
                    }
                    let delta = start_y - ev.position.y.as_f32();
                    let next = (start_h + delta).clamp(140.0, 480.0);
                    if (next - this.terminal_drawer_height).abs() >= 0.5 {
                        this.terminal_drawer_height = next;
                        cx.notify();
                    }
                    return;
                }
                if let Some((start_x, start_w)) = this.sidebar_resizing {
                    if ev.pressed_button != Some(MouseButton::Left) {
                        this.sidebar_resizing = None;
                        cx.notify();
                        return;
                    }
                    let delta = ev.position.x.as_f32() - start_x;
                    let next = (start_w + delta).clamp(256.0, 420.0);
                    if (next - this.sidebar_width).abs() >= 0.5 {
                        this.sidebar_width = next;
                        cx.notify();
                    }
                    return;
                }
                let Some((start_x, start_w)) = this.diff_resizing else {
                    return;
                };
                if ev.pressed_button != Some(MouseButton::Left) {
                    this.diff_resizing = None;
                    cx.notify();
                    return;
                }
                let (min_w, max_w) =
                    this.active_drawer_width_bounds(window.viewport_size().width.as_f32());
                let delta = start_x - ev.position.x.as_f32();
                let next = (start_w + delta).clamp(min_w, max_w);
                if (next - this.diff_drawer_width).abs() >= 0.5 {
                    this.diff_drawer_width = next;
                    cx.notify();
                }
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    let changed = this.diff_resizing.take().is_some()
                        || this.sidebar_resizing.take().is_some()
                        || this.terminal_resizing.take().is_some();
                    if changed {
                        cx.notify();
                    }
                }),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    let changed = this.diff_resizing.take().is_some()
                        || this.sidebar_resizing.take().is_some()
                        || this.terminal_resizing.take().is_some();
                    if changed {
                        cx.notify();
                    }
                }),
            )
            .track_focus(&self.focus_handle)
            .key_context("ChatWindow")
            .can_drop(|value, _, _| {
                value
                    .downcast_ref::<ExternalPaths>()
                    .is_some_and(|paths| path_fallback::accepts_external_drop(paths.paths()))
            })
            .drag_over::<ExternalPaths>(move |style, paths, _, _| {
                if path_fallback::accepts_external_drop(paths.paths()) {
                    style
                        .border_2()
                        .border_color(drop_accent)
                        .bg(drop_accent.opacity(0.06))
                } else {
                    style
                }
            })
            .on_drop(cx.listener(|this, paths: &ExternalPaths, window, cx| {
                this.handle_dropped_external_paths(paths.paths(), window, cx);
            }))
            .on_action(cx.listener(|this, _: &OpenCommandPalette, window, cx| {
                if this.active_presentation.is_some() {
                    return;
                }
                if matches!(this.active_modal, Some(ActiveModal::CommandPalette)) {
                    this.close_command_palette(window, cx);
                } else {
                    this.open_command_palette(window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &NewChat, window, cx| {
                if matches!(this.active_modal, Some(ActiveModal::NewChat)) {
                    this.close_new_chat_modal(window, cx);
                    return;
                }
                if this.has_blocking_modal()
                    && !matches!(this.active_modal, Some(ActiveModal::NewProject { .. }))
                {
                    return;
                }
                this.open_new_chat_modal(window, cx);
            }))
            .on_action(cx.listener(|this, _: &NewChatInCurrentProject, window, cx| {
                if this.has_blocking_modal() {
                    return;
                }
                this.start_quick_new_chat(window, cx);
            }))
            .on_action(cx.listener(|this, _: &ToggleSidebar, _, cx| {
                if this.has_blocking_modal() {
                    return;
                }
                this.sidebar_collapsed = !this.sidebar_collapsed;
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &ToggleInfoPanel, _, cx| {
                if this.has_blocking_modal() {
                    return;
                }
                this.toggle_info_panel_drawer(cx);
            }))
            .on_action(cx.listener(|this, _: &ToggleFilesViewer, window, cx| {
                if this.has_blocking_modal() {
                    return;
                }
                this.toggle_files_viewer(window, cx);
            }))
            .on_action(cx.listener(|this, _: &ToggleTerminal, window, cx| {
                if this.has_blocking_modal() {
                    return;
                }
                this.toggle_terminal_drawer(window, cx);
            }))
            .on_action(cx.listener(|this, _: &ToggleSplitThread, _, cx| {
                if this.has_blocking_modal() {
                    return;
                }
                this.toggle_split_thread_view(cx);
            }))
            .on_action(cx.listener(|this, _: &ToggleDeskDrawer, _, cx| {
                if this.has_blocking_modal() {
                    return;
                }
                if !this.chat_mode.is_desk() {
                    if this.engine == ChatEngine::Builtin {
                        this.set_chat_mode(ChatMode::Desk, cx);
                    }
                    return;
                }
                this.toggle_desk_drawer(cx);
            }))
            .on_action(cx.listener(|this, _: &CopyLastReply, window, cx| {
                if this.has_blocking_modal() {
                    return;
                }
                this.copy_last_assistant_reply(window, cx);
            }))
            .on_action(cx.listener(|this, _: &RenameActiveChat, window, cx| {
                if this.has_blocking_modal() {
                    return;
                }
                if let (Some(pid), Some(sid)) =
                    (this.selected_project.clone(), this.active_session.clone())
                {
                    this.begin_rename_session(pid, sid, window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &AddProject, window, cx| {
                if matches!(this.active_modal, Some(ActiveModal::NewChat)) {
                    let query = this.new_chat_search.read(cx).value().trim().to_string();
                    this.open_new_project_modal_with_initial_name(&query, window, cx);
                    return;
                }
                if matches!(this.active_modal, Some(ActiveModal::NewProject { .. })) {
                    this.choose_existing_project_folder_in_modal(window, cx);
                    return;
                }
                if this.has_blocking_modal() {
                    return;
                }
                this.open_new_project_modal(window, cx);
            }))
            .on_action(cx.listener(|this, _: &AttachImage, window, cx| {
                if this.has_blocking_modal() {
                    return;
                }
                this.choose_images(window, cx);
            }))
            .on_action(cx.listener(|this, _: &ToggleDictation, window, cx| {
                if this.has_blocking_modal() {
                    return;
                }
                this.toggle_composer_dictation(window, cx);
            }))
            .on_action(cx.listener(|this, _: &ConfirmVoiceUtterance, window, cx| {
                if this.has_blocking_modal() {
                    return;
                }
                this.confirm_pending_voice_utterance(window, cx);
            }))
            .on_action(cx.listener(|this, _: &ToggleVoiceLive, window, cx| {
                if this.has_blocking_modal() {
                    return;
                }
                this.toggle_voice_live(window, cx);
            }))
            .on_action(cx.listener(|this, _: &FocusChatSearch, window, cx| {
                if this.has_blocking_modal() {
                    return;
                }
                if this.sidebar_collapsed {
                    this.sidebar_collapsed = false;
                }
                this.sidebar_search_open = true;
                this.sidebar_search.update(cx, |s, cx| s.focus(window, cx));
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &FocusComposer, window, cx| {
                if this.has_blocking_modal() {
                    return;
                }
                this.focus_composer(window, cx);
            }))
            .on_action(cx.listener(|this, _: &PrevChat, window, cx| {
                if this.has_blocking_modal() {
                    return;
                }
                this.switch_adjacent_chat(-1, window, cx);
            }))
            .on_action(cx.listener(|this, _: &NextChat, window, cx| {
                if this.has_blocking_modal() {
                    return;
                }
                this.switch_adjacent_chat(1, window, cx);
            }))
            .on_action(cx.listener(|this, _: &JumpToThread1, window, cx| {
                this.handle_jump_to_thread_action(0, window, cx);
            }))
            .on_action(cx.listener(|this, _: &JumpToThread2, window, cx| {
                this.handle_jump_to_thread_action(1, window, cx);
            }))
            .on_action(cx.listener(|this, _: &JumpToThread3, window, cx| {
                this.handle_jump_to_thread_action(2, window, cx);
            }))
            .on_action(cx.listener(|this, _: &JumpToThread4, window, cx| {
                this.handle_jump_to_thread_action(3, window, cx);
            }))
            .on_action(cx.listener(|this, _: &JumpToThread5, window, cx| {
                this.handle_jump_to_thread_action(4, window, cx);
            }))
            .on_action(cx.listener(|this, _: &JumpToThread6, window, cx| {
                this.handle_jump_to_thread_action(5, window, cx);
            }))
            .on_action(cx.listener(|this, _: &JumpToThread7, window, cx| {
                this.handle_jump_to_thread_action(6, window, cx);
            }))
            .on_action(cx.listener(|this, _: &JumpToThread8, window, cx| {
                this.handle_jump_to_thread_action(7, window, cx);
            }))
            .on_action(cx.listener(|this, _: &JumpToThread9, window, cx| {
                this.handle_jump_to_thread_action(8, window, cx);
            }))
            .on_modifiers_changed(cx.listener(|this, ev: &ModifiersChangedEvent, window, cx| {
                let held = window.is_window_active()
                    && ev.modifiers.platform
                    && !ev.modifiers.shift
                    && !ev.modifiers.alt
                    && !ev.modifiers.control;
                if this.cmd_held != held {
                    this.cmd_held = held;
                    cx.notify();
                }
            }))
            .on_action(cx.listener(|this, _: &FocusProjectPicker, window, cx| {
                if this.active_presentation.is_some() {
                    return;
                }
                if matches!(this.active_modal, Some(ActiveModal::ProjectsPopout)) {
                    this.close_projects_popout(window, cx);
                } else {
                    this.open_projects_popout(window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &FocusModelPicker, _, cx| {
                if this.has_blocking_modal() {
                    return;
                }
                let next = !this.show_model_popover;
                this.close_all_header_popovers();
                this.show_model_popover = next;
                if next {
                    this.refresh_enabled_provider_usage(false, cx);
                }
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &FocusReasoningPicker, _, cx| {
                if this.has_blocking_modal() {
                    return;
                }
                let next = !this.show_reasoning_popover;
                this.close_all_header_popovers();
                this.show_reasoning_popover = next;
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &ArchiveActiveChat, window, cx| {
                if this.has_blocking_modal() {
                    return;
                }
                if let (Some(pid), Some(sid)) =
                    (this.selected_project.clone(), this.active_session.clone())
                {
                    let archived_now = this.is_archived(&pid, &sid);
                    this.archive_chat(pid, sid, !archived_now, window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &ToggleGitCommit, window, cx| {
                if this.has_blocking_modal() {
                    return;
                }
                if this
                    .git_status
                    .as_ref()
                    .is_some_and(|s| s.is_repo && s.dirty_count() > 0)
                    || matches!(this.git_panel, Some(GitPanel::Commit { .. }))
                {
                    this.toggle_commit_panel(window, cx);
                } else {
                    this.refresh_git(true, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &StopGeneration, _, cx| {
                if this.has_blocking_modal() {
                    return;
                }
                if this.busy {
                    this.last_esc_stop_prompt = None;
                    this.stop_current(cx);
                }
            }))
            .on_action(cx.listener(|this, _: &ToggleShortcutsHelp, window, cx| {
                if this.active_presentation.is_some() {
                    return;
                }
                let next = !matches!(this.active_modal, Some(ActiveModal::ShortcutsHelp));
                this.close_all_modals();
                if next {
                    this.active_modal = Some(ActiveModal::ShortcutsHelp);
                } else {
                    this.focus_composer(window, cx);
                }
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &Dismiss, window, cx| {
                this.handle_dismiss(window, cx);
            }))
            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, window, cx| {
                this.handle_key_down(ev, window, cx);
            }))
            // Full-height recessed sidebar rising directly behind the macOS traffic lights
            // (collapsible via ⌘B or the header sidebar toggle).
            .when(!self.sidebar_collapsed, |root| {
                let cur_filter = self.sidebar_filter;
                let filter_pill = |id: &'static str,
                                   label: &'static str,
                                   badge: Option<(usize, bool)>,
                                   target: SidebarFilter| {
                    let active = cur_filter == target;
                    h_flex()
                        .id(id)
                        .flex_1()
                        .h(px(22.0))
                        .px_1p5()
                        .gap_1()
                        .items_center()
                        .justify_center()
                        .rounded(crate::design::radius::XS)
                        .cursor_pointer()
                        .bg(if active {
                            if is_dark { p.surface_subtle } else { p.panel }
                        } else {
                            hsla(0.0, 0.0, 0.0, 0.0)
                        })
                        .when(!active, |el| el.hover(move |d| d.bg(p.hover)))
                        .text_size(px(11.0))
                        .font_weight(if active {
                            gpui_kit::FontWeight::SEMIBOLD
                        } else {
                            gpui_kit::FontWeight::MEDIUM
                        })
                        .text_color(if active { p.text } else { p.muted })
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if this.sidebar_filter != target {
                                this.mark_sidebar_user_action();
                                this.sidebar_filter = target;
                                cx.notify();
                            }
                        }))
                        .child(label)
                        .when_some(badge.filter(|(n, _)| *n > 0), |row, (n, warn_tone)| {
                            row.child(
                                div()
                                    .px_1()
                                    .rounded(crate::design::radius::XS)
                                    .bg(if warn_tone {
                                        p.warn.opacity(0.20)
                                    } else {
                                        p.accent.opacity(0.16)
                                    })
                                    .text_size(px(9.5))
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .text_color(if warn_tone { p.warn } else { p.accent })
                                    .child(n.to_string()),
                            )
                        })
                };
                let sidebar_filter_strip = h_flex()
                    .w_full()
                    .flex_shrink_0()
                    .p(px(2.0))
                    .gap(px(2.0))
                    .items_center()
                    .rounded(crate::design::radius::SM)
                    .bg(p.chip)
                    .border_1()
                    .border_color(p.line.opacity(0.75))
                    .child(filter_pill("sidebar-filter-all", "All", None, SidebarFilter::All))
                    .child(filter_pill(
                        "sidebar-filter-active",
                        "Active",
                        Some((sidebar_active_count, false)),
                        SidebarFilter::Active,
                    ))
                    .child(filter_pill(
                        "sidebar-filter-attention",
                        "Attention",
                        Some((sidebar_attention_count, true)),
                        SidebarFilter::Attention,
                    ));
                root.child(
                v_flex()
                    .w(px(sidebar_w))
                    .flex_shrink_0()
                    .h_full()
                    // Top 44px draggable strip hosting the 5-mode segmented switcher
                    // (Chat / Server / Automations / Settings / Learn), showing only the active
                    // mode's name so all 5 stay accessible without clipping.
                    .child({
                        let tl_pad = crate::design::traffic_light_left_padding(window);
                        let avail_w = (sidebar_w - tl_pad.as_f32() - 10.0).max(0.0);
                        crate::design::window_drag_strip("chat-sidebar-titlebar", window, cx)
                            .w_full()
                            .h(px(crate::main_window::UNIFIED_TOOLBAR_HEIGHT))
                            .flex_shrink_0()
                            .flex()
                            .items_center()
                            .justify_between()
                            .pl(tl_pad)
                            .pr_2()
                            .child(crate::main_window::render_sidebar_mode_switcher(
                                crate::main_window::NavView::Chat,
                                avail_w,
                                p,
                            ))
                    })
                    // Sidebar body: always-accessible Search + Filter + Customize + New thread,
                    // collapsible filters strip, and contextual T3-style thread cards.
                    .child({
                        let filters_active = self.filter_project.is_some()
                            || self.sidebar_filter != SidebarFilter::All;
                        let show_filters_row = self.sidebar_filters_open || filters_active;
                        let grouped = self.sidebar_group_by_project;
                        let cur_theme = crate::theme::current_theme_config();
                        let row_opts = cur_theme.sidebar_rows;
                        let cur_density = cur_theme.sidebar_density;
                        let ent_group = cx.entity().downgrade();
                        v_flex()
                            .flex_1()
                            .min_h_0()
                            .w_full()
                            .px_2p5()
                            .pb_2p5()
                            .pt_1()
                            .gap_1p5()
                            // T3-style top bar: live Search input + Filter + Customize + New thread
                            .child(
                                h_flex()
                                    .w_full()
                                    .flex_shrink_0()
                                    .gap_1()
                                    .items_center()
                                    .child(
                                        h_flex()
                                            .flex_1()
                                            .min_w_0()
                                            .items_center()
                                            .gap_1()
                                            .child(
                                                div()
                                                    .flex_1()
                                                    .min_w_0()
                                                    .child(Input::new(&self.sidebar_search).small()),
                                            )
                                            .when(!search_empty, |row| {
                                                row.child(
                                                    Button::new("sidebar-clear-search")
                                                        .ghost()
                                                        .xsmall()
                                                        .icon(IconName::Close)
                                                        .tooltip("Clear search")
                                                        .on_click(cx.listener(|this, _, window, cx| {
                                                            this.sidebar_search_open = false;
                                                            this.sidebar_search
                                                                .update(cx, |s, cx| s.set_value("", window, cx));
                                                            this.refresh_sidebar_search(cx);
                                                            cx.notify();
                                                        })),
                                                )
                                            }),
                                    )
                                    .child(
                                        h_flex()
                                            .flex_shrink_0()
                                            .gap_0p5()
                                            .items_center()
                                            .child(
                                                div().relative().child(
                                                    Button::new("sidebar-toggle-filters")
                                                        .xsmall()
                                                        .when(show_filters_row, |b| b.primary())
                                                        .when(!show_filters_row, |b| b.ghost())
                                                        .icon(IconName::SlidersHorizontal)
                                                        .tooltip("Filter by project or status")
                                                        .on_click(cx.listener(|this, _, _, cx| {
                                                            this.sidebar_filters_open =
                                                                !this.sidebar_filters_open;
                                                            cx.notify();
                                                        })),
                                                )
                                                .when(
                                                    !show_filters_row && sidebar_attention_count > 0,
                                                    |wrap| {
                                                        wrap.child(
                                                            div()
                                                                .absolute()
                                                                .top(px(2.0))
                                                                .right(px(2.0))
                                                                .size(px(6.0))
                                                                .rounded_full()
                                                                .bg(p.warn),
                                                        )
                                                    },
                                                ),
                                            )
                                            .child(
                                                Popover::new("sidebar-row-customize-popover")
                                                    .anchor(Anchor::TopRight)
                                                    .arrow(false)
                                                    .trigger(
                                                        Button::new("sidebar-row-customize-btn")
                                                            .xsmall()
                                                            .ghost()
                                                            .icon(IconName::Eye)
                                                            .tooltip("Customize sidebar layout & rows"),
                                                    )
                                                    .content(move |_, _, cx| {
                                                        let pop_state = cx.entity().downgrade();
                                                        let ent_grp = ent_group.clone();
                                                        let ent_new_grp = ent_group.clone();
                                                        let toggle_opt = |id: &'static str,
                                                                          label: &'static str,
                                                                          checked: bool,
                                                                          apply: fn(&mut crate::theme::SidebarRowOptions)| {
                                                            h_flex()
                                                                .id(id)
                                                                .w_full()
                                                                .cursor_pointer()
                                                                .px_2()
                                                                .py_1()
                                                                .gap_2()
                                                                .items_center()
                                                                .justify_between()
                                                                .rounded(crate::design::radius::SM)
                                                                .hover(move |d| d.bg(p.hover))
                                                                .on_click(move |_, _, cx| {
                                                                    let mut cfg = crate::theme::current_theme_config();
                                                                    apply(&mut cfg.sidebar_rows);
                                                                    let _ = crate::theme::set_theme_config(cfg, cx);
                                                                })
                                                                .child(div().text_xs().text_color(p.text).child(label))
                                                                .child(
                                                                    Icon::new(IconName::Check)
                                                                        .size(px(12.0))
                                                                        .text_color(if checked {
                                                                            p.accent
                                                                        } else {
                                                                            hsla(0.0, 0.0, 0.0, 0.0)
                                                                        }),
                                                                )
                                                        };
                                                        v_flex()
                                                            .w(px(216.0))
                                                            .gap_1()
                                                            .child(
                                                                div()
                                                                    .px_1p5()
                                                                    .text_size(px(10.0))
                                                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                                    .text_color(p.muted)
                                                                    .child("ROW DENSITY"),
                                                            )
                                                            .child(
                                                                h_flex()
                                                                    .w_full()
                                                                    .p(px(2.0))
                                                                    .gap(px(2.0))
                                                                    .rounded(crate::design::radius::SM)
                                                                    .bg(p.chip)
                                                                    .children(
                                                                        [
                                                                            crate::theme::SidebarDensity::Comfortable,
                                                                            crate::theme::SidebarDensity::Compact,
                                                                        ]
                                                                        .into_iter()
                                                                        .enumerate()
                                                                        .map(|(di, d)| {
                                                                            let active = cur_density == d;
                                                                            h_flex()
                                                                                .id(("sb-dens-opt", di))
                                                                                .flex_1()
                                                                                .py(px(3.0))
                                                                                .justify_center()
                                                                                .items_center()
                                                                                .rounded(crate::design::radius::XS)
                                                                                .cursor_pointer()
                                                                                .bg(if active {
                                                                                    if is_dark { p.surface_subtle } else { p.panel }
                                                                                } else {
                                                                                    hsla(0.0, 0.0, 0.0, 0.0)
                                                                                })
                                                                                .text_xs()
                                                                                .font_weight(if active {
                                                                                    gpui_kit::FontWeight::SEMIBOLD
                                                                                } else {
                                                                                    gpui_kit::FontWeight::NORMAL
                                                                                })
                                                                                .text_color(if active { p.text } else { p.muted })
                                                                                .on_click(move |_, _, cx| {
                                                                                    let mut cfg = crate::theme::current_theme_config();
                                                                                    cfg.sidebar_density = d;
                                                                                    let _ = crate::theme::set_theme_config(cfg, cx);
                                                                                })
                                                                                .child(d.label())
                                                                        }),
                                                                    ),
                                                            )
                                                            .child(
                                                                h_flex()
                                                                    .id("sb-row-group-proj")
                                                                    .w_full()
                                                                    .cursor_pointer()
                                                                    .px_2()
                                                                    .py_1()
                                                                    .gap_2()
                                                                    .items_center()
                                                                    .justify_between()
                                                                    .rounded(crate::design::radius::SM)
                                                                    .hover(move |d| d.bg(p.hover))
                                                                    .on_click(move |_, _, cx| {
                                                                        if let Some(v) = ent_grp.upgrade() {
                                                                            v.update(cx, |this, cx| {
                                                                                this.mark_sidebar_user_action();
                                                                                let next = !this.sidebar_group_by_project;
                                                                                this.sidebar_group_by_project = next;
                                                                                if let Err(e) = this
                                                                                    .backend
                                                                                    .app
                                                                                    .set_sidebar_group_by_project(next)
                                                                                {
                                                                                    tracing::warn!(
                                                                                        "saving sidebar grouping: {e:#}"
                                                                                    );
                                                                                }
                                                                                cx.notify();
                                                                            });
                                                                        }
                                                                    })
                                                                    .child(
                                                                        div()
                                                                            .text_xs()
                                                                            .text_color(p.text)
                                                                            .child("Group by project"),
                                                                    )
                                                                    .child(
                                                                        Icon::new(IconName::Check)
                                                                            .size(px(12.0))
                                                                            .text_color(if grouped {
                                                                                p.accent
                                                                            } else {
                                                                                hsla(0.0, 0.0, 0.0, 0.0)
                                                                            }),
                                                                    ),
                                                            )
                                                            .child(
                                                                div()
                                                                    .w_full()
                                                                    .h(px(1.0))
                                                                    .my_0p5()
                                                                    .bg(p.line.opacity(0.65)),
                                                            )
                                                            .child(
                                                                div()
                                                                    .px_1p5()
                                                                    .text_size(px(10.0))
                                                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                                    .text_color(p.muted)
                                                                    .child("SHOW ON ROWS"),
                                                            )
                                                            .child(toggle_opt(
                                                                "sb-row-time",
                                                                "Relative time",
                                                                row_opts.show_time,
                                                                |o| o.show_time = !o.show_time,
                                                            ))
                                                            .child(toggle_opt(
                                                                "sb-row-wt",
                                                                "Worktree branch",
                                                                row_opts.show_worktree,
                                                                |o| o.show_worktree = !o.show_worktree,
                                                            ))
                                                            .child(toggle_opt(
                                                                "sb-row-pr",
                                                                "PR status",
                                                                row_opts.show_pr,
                                                                |o| o.show_pr = !o.show_pr,
                                                            ))
                                                            .child(toggle_opt(
                                                                "sb-row-model",
                                                                "Model & metadata",
                                                                row_opts.show_model,
                                                                |o| o.show_model = !o.show_model,
                                                            ))
                                                            .child(toggle_opt(
                                                                "sb-row-iso",
                                                                "Isolation badge",
                                                                row_opts.show_isolation,
                                                                |o| o.show_isolation = !o.show_isolation,
                                                            ))
                                                            .child(
                                                                div()
                                                                    .w_full()
                                                                    .h(px(1.0))
                                                                    .my_0p5()
                                                                    .bg(p.line.opacity(0.65)),
                                                            )
                                                            .child(
                                                                h_flex()
                                                                    .id("sb-row-new-group")
                                                                    .w_full()
                                                                    .cursor_pointer()
                                                                    .px_2()
                                                                    .py_1()
                                                                    .gap_1p5()
                                                                    .items_center()
                                                                    .rounded(crate::design::radius::SM)
                                                                    .hover(move |d| d.bg(p.hover))
                                                                    .on_click(move |_, window, cx| {
                                                                        if let Some(pop) = pop_state.upgrade() {
                                                                            pop.update(cx, |s, cx| {
                                                                                s.dismiss(window, cx);
                                                                            });
                                                                        }
                                                                        if let Some(v) = ent_new_grp.upgrade() {
                                                                            v.update(cx, |this, cx| {
                                                                                this.show_new_group_input = true;
                                                                                this.new_group_input
                                                                                    .update(cx, |s, cx| {
                                                                                        s.focus(window, cx)
                                                                                    });
                                                                                cx.notify();
                                                                            });
                                                                        }
                                                                    })
                                                                    .child(
                                                                        Icon::new(IconName::Folder)
                                                                            .size(px(12.0))
                                                                            .text_color(p.muted),
                                                                    )
                                                                    .child(
                                                                        div()
                                                                            .text_xs()
                                                                            .text_color(p.text)
                                                                            .child("New thread group…"),
                                                                    ),
                                                            )
                                                    }),
                                            )
                                            .child(
                                                Button::new("new-chat")
                                                    .xsmall()
                                                    .ghost()
                                                    .icon(IconName::SquarePen)
                                                    .tooltip("New thread (⌘N · ⌘⇧N quick in current project)")
                                                    .on_click(cx.listener(|this, _, window, cx| {
                                                        this.open_new_chat_modal(window, cx);
                                                    })),
                                            ),
                                    ),
                            )
                            // Collapsible Filter block (project picker + All / Active / Attention)
                            .when(show_filters_row, |col| {
                                col.child(
                                    v_flex()
                                        .w_full()
                                        .flex_shrink_0()
                                        .gap_1p5()
                                        .child(
                                            h_flex()
                                                .w_full()
                                                .flex_shrink_0()
                                                .gap_1()
                                                .items_center()
                                                .child(match filter_proj_badge {
                                                    Some((mono, pname, bg, fg)) => h_flex()
                                                        .flex_1()
                                                        .min_w_0()
                                                        .items_center()
                                                        .gap_1()
                                                        .child(
                                                            div()
                                                                .id("project-filter-dropdown")
                                                                .flex_1()
                                                                .min_w_0()
                                                                .cursor_pointer()
                                                                .px_2()
                                                                .py(px(4.0))
                                                                .rounded(crate::design::radius::SM)
                                                                .bg(if is_dark { p.surface_subtle } else { p.panel })
                                                                .border_1()
                                                                .border_color(if matches!(self.active_modal, Some(ActiveModal::ProjectsPopout)) {
                                                                    p.accent
                                                                } else {
                                                                    p.accent.opacity(0.55)
                                                                })
                                                                .hover(|d| d.bg(p.hover))
                                                                .on_click(cx.listener(|this, _, window, cx| {
                                                                    if matches!(this.active_modal, Some(ActiveModal::ProjectsPopout)) {
                                                                        this.close_projects_popout(window, cx);
                                                                    } else {
                                                                        this.open_projects_popout(window, cx);
                                                                    }
                                                                }))
                                                                .child(
                                                                    h_flex()
                                                                        .w_full()
                                                                        .items_center()
                                                                        .justify_between()
                                                                        .gap_1p5()
                                                                        .child(
                                                                            h_flex()
                                                                                .flex_1()
                                                                                .min_w_0()
                                                                                .items_center()
                                                                                .gap_1p5()
                                                                                .child(
                                                                                    h_flex()
                                                                                        .size(px(16.0))
                                                                                        .flex_shrink_0()
                                                                                        .rounded(px(3.0))
                                                                                        .items_center()
                                                                                        .justify_center()
                                                                                        .bg(bg)
                                                                                        .text_color(fg)
                                                                                        .text_size(px(8.5))
                                                                                        .font_weight(
                                                                                            gpui_kit::FontWeight::BOLD,
                                                                                        )
                                                                                        .child(mono),
                                                                                )
                                                                                .child(
                                                                                    div()
                                                                                        .flex_1()
                                                                                        .min_w_0()
                                                                                        .text_xs()
                                                                                        .truncate()
                                                                                        .child(pname),
                                                                                ),
                                                                        )
                                                                        .child(
                                                                            div()
                                                                                .flex_shrink_0()
                                                                                .text_xs()
                                                                                .text_color(p.muted)
                                                                                .child("▾"),
                                                                        ),
                                                                ),
                                                        )
                                                        .child(
                                                            Button::new("clear-project-filter")
                                                                .ghost()
                                                                .xsmall()
                                                                .label("×")
                                                                .tooltip("Show chats from all projects")
                                                                .on_click(cx.listener(|this, _, _, cx| {
                                                                    this.filter_project = None;
                                                                    this.refresh_sidebar_search(cx);
                                                                    cx.notify();
                                                                })),
                                                        )
                                                        .into_any_element(),
                                                    None => div()
                                                        .id("project-filter-dropdown")
                                                        .flex_1()
                                                        .min_w_0()
                                                        .cursor_pointer()
                                                        .px_2()
                                                        .py(px(4.0))
                                                        .rounded(crate::design::radius::SM)
                                                        .bg(if is_dark { p.surface_subtle } else { p.panel })
                                                        .border_1()
                                                        .border_color(if matches!(self.active_modal, Some(ActiveModal::ProjectsPopout)) {
                                                            p.accent
                                                        } else {
                                                            p.line
                                                        })
                                                        .hover(|d| d.bg(p.hover))
                                                        .on_click(cx.listener(|this, _, window, cx| {
                                                            if matches!(this.active_modal, Some(ActiveModal::ProjectsPopout)) {
                                                                this.close_projects_popout(window, cx);
                                                            } else {
                                                                this.open_projects_popout(window, cx);
                                                            }
                                                        }))
                                                        .child(
                                                            h_flex()
                                                                .w_full()
                                                                .items_center()
                                                                .justify_between()
                                                                .gap_1p5()
                                                                .child(
                                                                    div()
                                                                        .flex_1()
                                                                        .min_w_0()
                                                                        .text_xs()
                                                                        .text_color(p.text.opacity(0.9))
                                                                        .truncate()
                                                                        .child("All projects"),
                                                                )
                                                                .child(
                                                                    div()
                                                                        .flex_shrink_0()
                                                                        .text_xs()
                                                                        .text_color(p.muted)
                                                                        .child("▾"),
                                                                ),
                                                        )
                                                        .into_any_element(),
                                                })
                                                .child(
                                                    Button::new("new-chat-pick-project")
                                                        .ghost()
                                                        .xsmall()
                                                        .icon(IconName::Plus)
                                                        .tooltip("New chat — pick project (⌘N)")
                                                        .on_click(cx.listener(|this, _, window, cx| {
                                                            this.open_new_chat_modal(window, cx);
                                                        })),
                                                ),
                                        )
                                        .child(sidebar_filter_strip),
                                )
                            })
                    .child({
                        if let Some(vlist) = virtual_active_list {
                            v_flex()
                                .flex_1()
                                .min_h_0()
                                .w_full()
                                .mt_1()
                                .gap_1()
                                .when(
                                    self.active_session.is_none()
                                        && self.draft_open
                                        && !group_by_project,
                                    |col| {
                                        col.when_some(
                                            active_proj_badge.clone(),
                                            |col, (mono, pname, iso, bg, fg)| {
                                                let draft_model = if self.engine.is_subscription() {
                                                    self.selected_model_name()
                                                } else {
                                                    self.selected_model
                                                        .as_deref()
                                                        .map(|id| self.model_name(id))
                                                };
                                                col.child(
                                                    v_flex()
                                                        .flex_shrink_0()
                                                        .w_full()
                                                        .px_2p5()
                                                        .py_2()
                                                        .gap_1()
                                                        .rounded(crate::design::radius::MD)
                                                        .border_1()
                                                        .border_color(p.accent.opacity(0.55))
                                                        .bg(p.selected)
                                                        .child(
                                                            h_flex()
                                                                .w_full()
                                                                .items_center()
                                                                .justify_between()
                                                                .gap_2()
                                                                .child(
                                                                    h_flex()
                                                                        .flex_1()
                                                                        .min_w_0()
                                                                        .items_center()
                                                                        .gap_1p5()
                                                                        .child(
                                                                            h_flex()
                                                                                .size(px(18.0))
                                                                                .flex_shrink_0()
                                                                                .rounded(px(4.0))
                                                                                .items_center()
                                                                                .justify_center()
                                                                                .bg(bg)
                                                                                .text_color(fg)
                                                                                .text_size(px(9.0))
                                                                                .font_weight(
                                                                                    gpui_kit::FontWeight::BOLD,
                                                                                )
                                                                                .child(mono),
                                                                        )
                                                                        .child(
                                                                            div()
                                                                                .flex_1()
                                                                                .min_w_0()
                                                                                .text_xs()
                                                                                .text_color(p.muted)
                                                                                .truncate()
                                                                                .child(pname),
                                                                        ),
                                                                )
                                                                .child(
                                                                    div()
                                                                        .text_xs()
                                                                        .text_color(p.accent)
                                                                        .child("Draft"),
                                                                ),
                                                        )
                                                        .child(
                                                            div()
                                                                .w_full()
                                                                .text_sm()
                                                                .font_weight(
                                                                    gpui_kit::FontWeight::SEMIBOLD,
                                                                )
                                                                .child("New chat"),
                                                        )
                                                        .child(
                                                            h_flex()
                                                                .items_center()
                                                                .gap_1p5()
                                                                .child(render_isolation_icon(
                                                                    "draft-iso-v",
                                                                    iso,
                                                                    p,
                                                                ))
                                                                .when_some(
                                                                    draft_model,
                                                                    |row, model| {
                                                                        row.child(
                                                                            div()
                                                                                .flex_1()
                                                                                .min_w_0()
                                                                                .text_xs()
                                                                                .text_color(p.muted)
                                                                                .truncate()
                                                                                .child(model),
                                                                        )
                                                                    },
                                                                ),
                                                        ),
                                                )
                                            },
                                        )
                                    },
                                )
                                .child(self.render_thread_groups_sidebar_section(p, cx))
                                .when(!rendered_pinned_sessions.is_empty(), |col| {
                                    col.child(
                                        v_flex()
                                            .flex_shrink_0()
                                            .w_full()
                                            .gap_0p5()
                                            .pb_1p5()
                                            .mb_0p5()
                                            .border_b_1()
                                            .border_color(p.line.opacity(0.6))
                                            .child(
                                                h_flex()
                                                    .px_1p5()
                                                    .py(px(2.0))
                                                    .gap_1()
                                                    .items_center()
                                                    .child(
                                                        Icon::new(IconName::Pin)
                                                            .size(px(10.0))
                                                            .text_color(p.muted.opacity(0.8)),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_size(px(10.0))
                                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                            .text_color(p.muted.opacity(0.85))
                                                            .child("PINNED"),
                                                    ),
                                            )
                                            .child(
                                                div()
                                                    .id("sidebar-pinned-scroll")
                                                    .w_full()
                                                    .max_h(px(200.0))
                                                    .overflow_y_scroll()
                                                    .child(
                                                        v_flex()
                                                            .w_full()
                                                            .gap_0p5()
                                                            .children(rendered_pinned_sessions),
                                                    ),
                                            ),
                                    )
                                })
                                .child(vlist)
                                .when(working_count > 0, |col| {
                                    col.child(
                                        v_flex()
                                            .flex_shrink_0()
                                            .w_full()
                                            .gap_0p5()
                                            .pt_1p5()
                                            .border_t_1()
                                            .border_color(p.line.opacity(0.6))
                                            .child(
                                                h_flex()
                                                    .id("toggle-working-shelf")
                                                    .cursor_pointer()
                                                    .px_1p5()
                                                    .py(px(3.0))
                                                    .gap_1p5()
                                                    .items_center()
                                                    .justify_between()
                                                    .rounded(crate::design::radius::SM)
                                                    .hover(|d| d.bg(p.hover))
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.mark_sidebar_user_action();
                                                        this.show_working_shelf =
                                                            !this.show_working_shelf;
                                                        cx.notify();
                                                    }))
                                                    .child(
                                                        h_flex()
                                                            .gap_1()
                                                            .items_center()
                                                            .child(
                                                                Icon::new(if working_expanded {
                                                                    IconName::ChevronDown
                                                                } else {
                                                                    IconName::ChevronRight
                                                                })
                                                                .size(px(10.5))
                                                                .text_color(p.muted.opacity(0.8)),
                                                            )
                                                            .child(
                                                                div()
                                                                    .size(px(6.0))
                                                                    .rounded_full()
                                                                    .bg(p.accent),
                                                            )
                                                            .child(
                                                                div()
                                                                    .text_size(px(10.0))
                                                                    .font_weight(
                                                                        gpui_kit::FontWeight::SEMIBOLD,
                                                                    )
                                                                    .text_color(p.accent)
                                                                    .child("WORKING"),
                                                            ),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_size(px(10.0))
                                                            .text_color(p.muted)
                                                            .child(format!("{working_count}")),
                                                    ),
                                            )
                                            .when(working_expanded, |shelf| {
                                                shelf.child(
                                                    div()
                                                        .id("working-shelf-scroll")
                                                        .max_h(px(160.0))
                                                        .w_full()
                                                        .overflow_y_scroll()
                                                        .child(
                                                            v_flex()
                                                                .w_full()
                                                                .gap_0p5()
                                                                .children(rendered_working_sessions),
                                                        ),
                                                )
                                            }),
                                    )
                                })
                                .into_any_element()
                        } else {
                            div()
                                .id("chat-list")
                                .flex_1()
                                .min_h_0()
                                .w_full()
                                .overflow_y_scroll()
                                .mt_1()
                                .child(
                                    v_flex()
                                        .w_full()
                                        .gap_1()
                                        // Highlighted draft card when not grouped (grouped mode places it inside its project)
                                        .when(
                                            !group_by_project
                                                && self.active_session.is_none()
                                                && self.draft_open
                                                && search_empty,
                                            |col| {
                                            col.when_some(
                                                active_proj_badge.clone(),
                                                |col, (mono, pname, iso, bg, fg)| {
                                                    let draft_model = if self.engine.is_subscription() {
                                                        self.selected_model_name()
                                                    } else {
                                                        self.selected_model
                                                            .as_deref()
                                                            .map(|id| self.model_name(id))
                                                    };
                                                    col.child(
                                                        v_flex()
                                                            .flex_shrink_0()
                                                            .w_full()
                                                            .px_2p5()
                                                            .py_2()
                                                            .gap_1()
                                                            .rounded(crate::design::radius::MD)
                                                            .border_1()
                                                            .border_color(p.accent.opacity(0.55))
                                                            .bg(p.selected)
                                                            .child(
                                                                h_flex()
                                                                    .w_full()
                                                                    .items_center()
                                                                    .justify_between()
                                                                    .gap_2()
                                                                    .child(
                                                                        h_flex()
                                                                            .flex_1()
                                                                            .min_w_0()
                                                                            .items_center()
                                                                            .gap_1p5()
                                                                            .child(
                                                                                h_flex()
                                                                                    .size(px(18.0))
                                                                                    .flex_shrink_0()
                                                                                    .rounded(px(4.0))
                                                                                    .items_center()
                                                                                    .justify_center()
                                                                                    .bg(bg)
                                                                                    .text_color(fg)
                                                                                    .text_size(px(9.0))
                                                                                    .font_weight(
                                                                                        gpui_kit::FontWeight::BOLD,
                                                                                    )
                                                                                    .child(mono),
                                                                            )
                                                                            .child(
                                                                                div()
                                                                                    .flex_1()
                                                                                    .min_w_0()
                                                                                    .text_xs()
                                                                                    .text_color(p.muted)
                                                                                    .truncate()
                                                                                    .child(pname),
                                                                            ),
                                                                    )
                                                                    .child(
                                                                        div()
                                                                            .text_xs()
                                                                            .text_color(p.accent)
                                                                            .child("Draft"),
                                                                    ),
                                                            )
                                                            .child(
                                                                div()
                                                                    .w_full()
                                                                    .text_sm()
                                                                    .font_weight(
                                                                        gpui_kit::FontWeight::SEMIBOLD,
                                                                    )
                                                                    .child("New chat"),
                                                            )
                                                            .child(
                                                                h_flex()
                                                                    .items_center()
                                                                    .gap_1p5()
                                                                    .child(render_isolation_icon(
                                                                        "draft-iso",
                                                                        iso,
                                                                        p,
                                                                    ))
                                                                    .when_some(
                                                                        draft_model,
                                                                        |row, model| {
                                                                            row.child(
                                                                                div()
                                                                                    .flex_1()
                                                                                    .min_w_0()
                                                                                    .text_xs()
                                                                                    .text_color(p.muted)
                                                                                    .truncate()
                                                                                    .child(model),
                                                                            )
                                                                        },
                                                                    ),
                                                            ),
                                                    )
                                                },
                                            )
                                        })
                                        .child(self.render_thread_groups_sidebar_section(p, cx))
                                        .when(!rendered_pinned_sessions.is_empty(), |col| {
                                            col.child(
                                                v_flex()
                                                    .w_full()
                                                    .gap_0p5()
                                                    .pb_1p5()
                                                    .mb_1()
                                                    .border_b_1()
                                                    .border_color(p.line.opacity(0.6))
                                                    .child(
                                                        h_flex()
                                                            .px_1p5()
                                                            .py(px(2.0))
                                                            .gap_1()
                                                            .items_center()
                                                            .child(
                                                                Icon::new(IconName::Pin)
                                                                    .size(px(10.0))
                                                                    .text_color(p.muted.opacity(0.8)),
                                                            )
                                                            .child(
                                                                div()
                                                                    .text_size(px(10.0))
                                                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                                    .text_color(p.muted.opacity(0.85))
                                                                    .child("PINNED"),
                                                            ),
                                                    )
                                                    .children(rendered_pinned_sessions),
                                            )
                                        })
                                        .children(rendered_active_sessions)
                                        .when(working_count > 0, |col| {
                                            col.child(
                                                v_flex()
                                                    .w_full()
                                                    .gap_0p5()
                                                    .mt_1p5()
                                                    .pt_1p5()
                                                    .border_t_1()
                                                    .border_color(p.line.opacity(0.6))
                                                    .child(
                                                        h_flex()
                                                            .id("toggle-working-shelf")
                                                            .cursor_pointer()
                                                            .px_1p5()
                                                            .py(px(3.0))
                                                            .gap_1p5()
                                                            .items_center()
                                                            .justify_between()
                                                            .rounded(crate::design::radius::SM)
                                                            .hover(|d| d.bg(p.hover))
                                                            .on_click(cx.listener(|this, _, _, cx| {
                                                                this.mark_sidebar_user_action();
                                                                this.show_working_shelf =
                                                                    !this.show_working_shelf;
                                                                cx.notify();
                                                            }))
                                                            .child(
                                                                h_flex()
                                                                    .gap_1()
                                                                    .items_center()
                                                                    .child(
                                                                        Icon::new(if working_expanded {
                                                                            IconName::ChevronDown
                                                                        } else {
                                                                            IconName::ChevronRight
                                                                        })
                                                                        .size(px(10.5))
                                                                        .text_color(p.muted.opacity(0.8)),
                                                                    )
                                                                    .child(
                                                                        div()
                                                                            .size(px(6.0))
                                                                            .rounded_full()
                                                                            .bg(p.accent),
                                                                    )
                                                                    .child(
                                                                        div()
                                                                            .text_size(px(10.0))
                                                                            .font_weight(
                                                                                gpui_kit::FontWeight::SEMIBOLD,
                                                                            )
                                                                            .text_color(p.accent)
                                                                            .child("WORKING"),
                                                                    ),
                                                            )
                                                            .child(
                                                                div()
                                                                    .text_size(px(10.0))
                                                                    .text_color(p.muted)
                                                                    .child(format!("{working_count}")),
                                                            ),
                                                    )
                                                    .when(working_expanded, |shelf| {
                                                        shelf.children(rendered_working_sessions)
                                                    }),
                                            )
                                        })
                                        .when(
                                            active_sessions_empty && self.sidebar_filter != SidebarFilter::All,
                                            |col| {
                                                col.child(
                                                    div()
                                                        .px_2()
                                                        .py_3()
                                                        .text_xs()
                                                        .text_color(p.muted)
                                                        .child(match self.sidebar_filter {
                                                            SidebarFilter::Active => "No active threads right now.",
                                                            SidebarFilter::Attention => "All clear — no threads need attention.",
                                                            SidebarFilter::All => "No chats yet.",
                                                        }),
                                                )
                                            },
                                        )
                                        .when(
                                            active_sessions_empty && !search_empty,
                                            |col| {
                                                col.child(
                                                    div()
                                                        .px_2()
                                                        .py_3()
                                                        .text_xs()
                                                        .text_color(p.muted)
                                                        .child("No matching chats."),
                                                )
                                            },
                                        )
                                        .when(
                                            active_sessions_empty
                                                && search_empty
                                                && !group_by_project
                                                && !self.draft_open,
                                            |col| {
                                                col.child(
                                                    div()
                                                        .px_2()
                                                        .py_3()
                                                        .text_xs()
                                                        .text_color(p.muted)
                                                        .child("No chats yet."),
                                                )
                                            },
                                        ),
                                )
                                .into_any_element()
                        }
                    })
                    .when(snoozed_count > 0, |col| {
                        col.child(
                            v_flex()
                                .flex_shrink_0()
                                .pt_2()
                                .gap_1()
                                .border_t_1()
                                .border_color(p.line.opacity(0.7))
                                .child(
                                    h_flex()
                                        .id("toggle-snoozed")
                                        .cursor_pointer()
                                        .px_2()
                                        .py_1()
                                        .gap_1p5()
                                        .items_center()
                                        .rounded(crate::design::radius::SM)
                                        .hover(|d| d.bg(p.hover))
                                        .text_xs()
                                        .text_color(p.muted)
                                        .child(
                                            Icon::new(if snoozed_expanded {
                                                IconName::ChevronDown
                                            } else {
                                                IconName::ChevronRight
                                            })
                                            .size(px(11.0))
                                            .flex_shrink_0()
                                            .text_color(p.muted.opacity(0.8)),
                                        )
                                        .child(
                                            Icon::new(IconName::Clock)
                                                .size(px(11.0))
                                                .flex_shrink_0()
                                                .text_color(p.warn),
                                        )
                                        .child(format!("Snoozed ({snoozed_count})"))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.show_snoozed = !this.show_snoozed;
                                            cx.notify();
                                        })),
                                )
                                .when(snoozed_expanded, |box_| {
                                    box_.child(
                                        div()
                                            .id("snoozed-list")
                                            .max_h(px(180.0))
                                            .w_full()
                                            .overflow_y_scroll()
                                            .child(
                                                v_flex()
                                                    .w_full()
                                                    .gap_1()
                                                    .children(rendered_snoozed_sessions),
                                            ),
                                    )
                                }),
                        )
                    })
                    .when(archived_count > 0, |col| {
                        col.child(
                            v_flex()
                                .flex_shrink_0()
                                .pt_2()
                                .gap_1()
                                .border_t_1()
                                .border_color(p.line.opacity(0.7))
                                .child(
                                    h_flex()
                                        .id("toggle-archived")
                                        .track_focus(&archived_toggle_focus)
                                        .tab_stop(true)
                                        .tab_index(0)
                                        .cursor_pointer()
                                        .px_2()
                                        .py_1()
                                        .gap_1p5()
                                        .items_center()
                                        .rounded(crate::design::radius::SM)
                                        .border_1()
                                        .border_color(if archived_toggle_focused {
                                            p.accent
                                        } else {
                                            hsla(0.0, 0.0, 0.0, 0.0)
                                        })
                                        .hover(|d| d.bg(p.hover))
                                        .text_xs()
                                        .text_color(p.muted)
                                        .child(
                                            Icon::new(if archived_expanded {
                                                IconName::ChevronDown
                                            } else {
                                                IconName::ChevronRight
                                            })
                                            .size(px(11.0))
                                            .flex_shrink_0()
                                            .text_color(p.muted.opacity(0.8)),
                                        )
                                        .child(format!("Archived ({archived_count})"))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.show_archived = !this.show_archived;
                                            cx.notify();
                                        }))
                                        .on_key_down(cx.listener(
                                            |this, ev: &KeyDownEvent, _, cx| {
                                                let mods = &ev.keystroke.modifiers;
                                                if !mods.platform
                                                    && !mods.control
                                                    && !mods.alt
                                                    && matches!(
                                                        ev.keystroke.key.as_str(),
                                                        "enter" | "space"
                                                    )
                                                {
                                                    cx.stop_propagation();
                                                    this.show_archived = !this.show_archived;
                                                    cx.notify();
                                                }
                                            },
                                        )),
                                )
                                .when(archived_expanded, |box_| {
                                    box_.child(
                                        div()
                                            .id("archived-list")
                                            .max_h(px(180.0))
                                            .w_full()
                                            .overflow_y_scroll()
                                            .child(
                                                v_flex()
                                                    .w_full()
                                                    .gap_1()
                                                    .children(rendered_archived_sessions),
                                            ),
                                    )
                                }),
                        )
                    })
                    .child(
                        h_flex()
                            .w_full()
                            .flex_shrink_0()
                            .pt_2()
                            .items_center()
                            .justify_between()
                            .border_t_1()
                            .border_color(p.line.opacity(0.7))
                            .child(
                                Button::new("toolbar-settings-toggle")
                                    .ghost()
                                    .xsmall()
                                    .icon(IconName::Settings)
                                    .label("Settings")
                                    .tooltip("Settings (⌘,)")
                                    .on_click(|_, _, cx| {
                                        open_settings(None, cx);
                                    }),
                            )
                            .child(
                                h_flex()
                                    .items_center()
                                    .gap_0p5()
                                    .child(
                                        Button::new("toggle-shortcuts-help")
                                            .ghost()
                                            .xsmall()
                                            .icon(IconName::Keyboard)
                                            .tooltip("Keyboard shortcuts (⌘/)")
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                let next = !matches!(
                                                    this.active_modal,
                                                    Some(ActiveModal::ShortcutsHelp)
                                                );
                                                this.close_all_modals();
                                                if next {
                                                    this.close_all_header_popovers();
                                                    this.active_modal =
                                                        Some(ActiveModal::ShortcutsHelp);
                                                }
                                                cx.notify();
                                            })),
                                    )
                                    .child(
                                        Button::new("collapse-sidebar-btn")
                                            .ghost()
                                            .xsmall()
                                            .icon(IconName::PanelLeftClose)
                                            .tooltip("Hide sidebar (⌘B)")
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.sidebar_collapsed = true;
                                                cx.notify();
                                            })),
                                    ),
                            ),
                    )
                    }),
                )
                .child(
                    div()
                        .id("sidebar-resize-handle")
                        .w(px(4.0))
                        .h_full()
                        .flex_shrink_0()
                        .cursor_col_resize()
                        .bg(if self.sidebar_resizing.is_some() {
                            p.accent.opacity(0.45)
                        } else {
                            hsla(0.0, 0.0, 0.0, 0.0)
                        })
                        .hover(move |d| d.bg(p.accent.opacity(0.28)))
                        .tooltip(|w, cx| {
                            Tooltip::new("Drag to resize sidebar (double-click to reset)")
                                .build(w, cx)
                        })
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, ev: &gpui_kit::MouseDownEvent, window, cx| {
                                window.prevent_default();
                                cx.stop_propagation();
                                if ev.click_count >= 2 {
                                    this.sidebar_width = 286.0;
                                    this.sidebar_resizing = None;
                                } else {
                                    this.sidebar_resizing =
                                        Some((ev.position.x.as_f32(), this.sidebar_width));
                                }
                                cx.notify();
                            }),
                        ),
                )
            })
            // Main chat column: elevated paper plane flush to top/right/bottom,
            // casting a single faint left-edge shadow onto the recessed sidebar.
            .child(
                v_flex()
                    .flex_1()
                    .h_full()
                    .min_w_0()
                    .min_h_0()
                    .bg(p.panel)
                    .shadow(crate::design::shadow::plane(is_dark))
                    .can_drop(|value, _, _| value.downcast_ref::<ReferencedThread>().is_some())
                    .drag_over::<ReferencedThread>(move |style, _, _, _| {
                        style
                            .border_2()
                            .border_color(drop_accent)
                            .bg(drop_accent.opacity(0.04))
                    })
                    .on_drop(cx.listener(|this, dragged: &ReferencedThread, _, cx| {
                        cx.stop_propagation();
                        this.attach_referenced_thread(dragged.clone(), cx);
                    }))
                    // Single unified 44px draggable workspace header (replaces stacked TitleBar + subheader)
                    .child({
                        let show_git_in_header = show_header
                            && !show_floating_info_panel
                            && (!centered_empty || self.git_panel.is_some());
                        let show_breadcrumb = show_header && !centered_empty;
                        crate::design::window_drag_strip("chat-workspace-header", window, cx)
                            .flex_shrink_0()
                            .w_full()
                            .h(px(crate::main_window::UNIFIED_TOOLBAR_HEIGHT))
                            .when(self.sidebar_collapsed, |hdr| {
                                hdr.pl(crate::design::traffic_light_left_padding(window))
                                    .pr_4()
                            })
                            .when(!self.sidebar_collapsed, |hdr| hdr.px_4())
                            .gap_3()
                            .flex()
                            .items_center()
                            .justify_between()
                            .bg(p.panel)
                            .when(!centered_empty, |hdr| {
                                hdr.border_b_1().border_color(p.line.opacity(0.6))
                            })
                            .child(
                                h_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .gap_2()
                                    .items_center()
                                    .when(self.sidebar_collapsed, |row| {
                                        row.child(crate::main_window::render_mode_switcher(
                                            crate::main_window::NavView::Chat,
                                            p,
                                        ))
                                        .child(
                                            Button::new("expand-sidebar-btn")
                                                .ghost()
                                                .xsmall()
                                                .icon(IconName::PanelLeftOpen)
                                                .tooltip("Show sidebar (⌘B)")
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.sidebar_collapsed = false;
                                                    cx.notify();
                                                })),
                                        )
                                    })
                                    .when(show_breadcrumb, |row| {
                                        row.when_some(
                                            active_proj_badge.clone(),
                                            |row, (mono, pname, _, bg, fg)| {
                                                row.child(
                                                    h_flex()
                                                        .id("header-proj-monogram")
                                                        .size(px(20.0))
                                                        .flex_shrink_0()
                                                        .rounded(crate::design::radius::XS)
                                                        .items_center()
                                                        .justify_center()
                                                        .bg(bg)
                                                        .text_color(fg)
                                                        .text_size(px(9.5))
                                                        .font_weight(gpui_kit::FontWeight::BOLD)
                                                        .tooltip(move |w, cx| {
                                                            Tooltip::new(pname.clone())
                                                                .build(w, cx)
                                                        })
                                                        .child(mono),
                                                )
                                            },
                                        )
                                        .child(
                                            div()
                                                .min_w_0()
                                                .flex_shrink(1.0)
                                                .text_sm()
                                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                .truncate()
                                                .child(crate::broadcast::shown_string(&active_title)),
                                        )
                                        .when(crate::broadcast::on(), |row| {
                                            row.child(
                                                h_flex()
                                                    .id("broadcast-pill")
                                                    .flex_shrink_0()
                                                    .gap_1()
                                                    .px_2()
                                                    .py(px(1.0))
                                                    .rounded_full()
                                                    .bg(p.warn.opacity(0.16))
                                                    .border_1()
                                                    .border_color(p.warn.opacity(0.5))
                                                    .text_color(p.warn)
                                                    .text_size(px(10.5))
                                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                    .cursor_pointer()
                                                    .child(Icon::new(IconName::EyeOff).size(px(11.0)))
                                                    .child("Broadcasting")
                                                    .tooltip(|w, cx| {
                                                        Tooltip::new("Emails, IP addresses and keys are hidden on screen. Click to turn off.")
                                                            .build(w, cx)
                                                    })
                                                    .on_click(|_, _, cx| crate::broadcast::set(false, cx)),
                                            )
                                        })
                                        .when_some(
                                            self.pending_approvals_by_session.iter().find_map(
                                                |(sid, reqs)| {
                                                    if reqs.is_empty()
                                                        || self.active_session.as_deref()
                                                            == Some(sid.as_str())
                                                    {
                                                        return None;
                                                    }
                                                    self.sessions
                                                        .iter()
                                                        .find(|s| &s.id == sid)
                                                        .map(|s| {
                                                            (
                                                                s.project_id.clone(),
                                                                s.id.clone(),
                                                                s.engine,
                                                                self.display_session_title(s),
                                                            )
                                                        })
                                                },
                                            ),
                                            |row, (bg_pid, bg_sid, bg_eng, bg_title)| {
                                                let tip = format!(
                                                    "Jump to pending tool approval in “{bg_title}”"
                                                );
                                                row.child(
                                                    h_flex()
                                                        .id("header-bg-approval-pill")
                                                        .flex_shrink_0()
                                                        .max_w(px(220.0))
                                                        .overflow_hidden()
                                                        .px_2()
                                                        .py(px(2.0))
                                                        .gap_1()
                                                        .items_center()
                                                        .rounded_full()
                                                        .bg(p.warn.opacity(0.16))
                                                        .border_1()
                                                        .border_color(p.warn.opacity(0.45))
                                                        .cursor_pointer()
                                                        .hover(|d| d.bg(p.warn.opacity(0.24)))
                                                        .tooltip(move |w, cx| {
                                                            Tooltip::new(tip.clone()).build(w, cx)
                                                        })
                                                        .on_click(cx.listener(
                                                            move |this, _, window, cx| {
                                                                this.open_session(
                                                                    bg_pid.clone(),
                                                                    bg_sid.clone(),
                                                                    bg_eng,
                                                                    window,
                                                                    cx,
                                                                );
                                                            },
                                                        ))
                                                        .child(
                                                            div()
                                                                .flex_1()
                                                                .min_w_0()
                                                                .truncate()
                                                                .text_size(px(11.0))
                                                                .font_weight(
                                                                    gpui_kit::FontWeight::MEDIUM,
                                                                )
                                                                .text_color(p.warn)
                                                                .child(format!(
                                                                    "⚠ Approval: {}",
                                                                    thought_preview(&bg_title)
                                                                )),
                                                        ),
                                                )
                                            },
                                        )
                                        .when_some(
                                            self.render_voice_live_privacy_pill(
                                                "header-voice-live-pill",
                                                p,
                                                cx,
                                            ),
                                            |row, pill| row.child(pill),
                                        )
                                        .when_some(self.active_parent_id.clone(), |row, parent_id| {
                                            let parent_title = self
                                                .sessions
                                                .iter()
                                                .find(|s| s.id == parent_id)
                                                .map(|s| self.display_session_title(s))
                                                .unwrap_or_else(|| "parent chat".into());
                                            row.child(
                                                Button::new("header-jump-parent")
                                                    .ghost()
                                                    .xsmall()
                                                    .label("↳ Branch")
                                                    .tooltip(format!(
                                                        "Jump back to parent chat: {parent_title}"
                                                    ))
                                                    .on_click(cx.listener(move |this, _, window, cx| {
                                                        this.show_chat(
                                                            Some(parent_id.clone()),
                                                            window,
                                                            cx,
                                                        );
                                                    })),
                                            )
                                        })
                                        .children(self.render_thread_family_header(cx))
                                        .when(
                                            self.tool_visibility
                                                != turn_folding::ToolCallVisibility::ShowAll,
                                            |row| {
                                                let vis = self.tool_visibility;
                                                row.child(
                                                    Button::new("header-tool-visibility-chip")
                                                        .ghost()
                                                        .xsmall()
                                                        .icon(IconName::Eye)
                                                        .label(vis.label())
                                                        .tooltip(format!(
                                                            "{} — click to cycle",
                                                            vis.description()
                                                        ))
                                                        .on_click(cx.listener(|this, _, _, cx| {
                                                            this.cycle_tool_visibility(cx);
                                                        })),
                                                )
                                            },
                                        )
                                        .when_some(self.engine.subscription(), |row, provider| {
                                            row.child(
                                                Tag::secondary()
                                                    .small()
                                                    .child(provider.supervision_badge()),
                                            )
                                        })
                                        .when_some(
                                            header_project_settings,
                                            |row, (pid, pname, ppath)| {
                                                let folder_path = std::path::PathBuf::from(&ppath);
                                                let core_warn =
                                                    superviser_core::project::core_folder_warning(
                                                        &folder_path,
                                                    );
                                                row.when(!show_floating_info_panel, |row| {
                                                    row.child(
                                                        Button::new("header-open-project-folder")
                                                            .ghost()
                                                            .xsmall()
                                                            .icon(IconName::FolderOpen)
                                                            .tooltip(format!(
                                                                "Open {pname} folder in Finder ({ppath})"
                                                            ))
                                                            .on_click(move |_, _, _| {
                                                                open_folder_in_file_manager(
                                                                    &folder_path,
                                                                );
                                                            }),
                                                    )
                                                })
                                                .when_some(core_warn, |row, warn| {
                                                    let pid_warn = pid.clone();
                                                    row.child(
                                                        Button::new("header-core-folder-warn")
                                                            .ghost()
                                                            .xsmall()
                                                            .icon(IconName::TriangleAlert)
                                                            .tooltip(warn)
                                                            .on_click(move |_, _, cx| {
                                                                open_project_settings(
                                                                    pid_warn.clone(),
                                                                    Some(ProjectEditorTab::Folders),
                                                                    cx,
                                                                );
                                                            }),
                                                    )
                                                })
                                                .when(!show_floating_info_panel, |row| {
                                                    row.child(
                                                        Button::new("header-project-settings")
                                                            .ghost()
                                                            .xsmall()
                                                            .icon(IconName::Settings2)
                                                            .tooltip(format!(
                                                                "Project settings for {pname} ({ppath})"
                                                            ))
                                                            .on_click(move |_, _, cx| {
                                                                open_project_settings(
                                                                    pid.clone(),
                                                                    None,
                                                                    cx,
                                                                );
                                                            }),
                                                    )
                                                })
                                            },
                                        )
                                    }),
                            )
                            // Unified right-side controls: Desk (Record/Meetings) or Git + Context/Unload
                            .child({
                                let toolbar_controls = self.render_toolbar_controls(cx);
                                let in_desk = self.chat_mode.is_desk();
                                let has_git = !in_desk
                                    && show_git_in_header
                                    && (self.git_status.as_ref().is_some_and(|s| s.is_repo)
                                        || proj.is_some());
                                let has_desk = in_desk && proj.is_some();
                                let has_toolbar = toolbar_controls.is_some();
                                h_flex()
                                    .flex_shrink_0()
                                    .gap_1p5()
                                    .items_center()
                                    .when(has_desk, |row| {
                                        row.child(self.render_desk_header_controls(p, cx))
                                            .when(has_toolbar, |r| {
                                                r.child(
                                                    div()
                                                        .w(px(1.0))
                                                        .h(px(16.0))
                                                        .mx_0p5()
                                                        .bg(p.line.opacity(0.7)),
                                                )
                                            })
                                    })
                                    .when(has_git, |row| {
                                        let row = if let Some(st) =
                                            self.git_status.as_ref().filter(|s| s.is_repo)
                                        {
                                            row.child(self.render_git_header_controls(
                                                st, p, window, cx,
                                            ))
                                        } else {
                                            row.child(self.render_git_init_button(p, cx))
                                        };
                                        row.when(has_toolbar, |r| {
                                            r.child(
                                                div()
                                                    .w(px(1.0))
                                                    .h(px(16.0))
                                                    .mx_0p5()
                                                    .bg(p.line.opacity(0.7)),
                                            )
                                        })
                                    })
                                    .when_some(toolbar_controls, |row, controls| {
                                        row.child(controls)
                                    })
                                    .when(
                                        self.selected_project.is_some()
                                            && self.active_session.is_some(),
                                        |row| {
                                            row.child(
                                                h_flex()
                                                    .id("header-popout-thread")
                                                    .size(px(26.0))
                                                    .flex_shrink_0()
                                                    .items_center()
                                                    .justify_center()
                                                    .rounded(crate::design::radius::SM)
                                                    .cursor_pointer()
                                                    .hover(move |d| d.bg(p.hover))
                                                    .tooltip(|w, cx| {
                                                        Tooltip::new("Pop out thread in new window")
                                                            .build(w, cx)
                                                    })
                                                    .on_mouse_down(
                                                        MouseButton::Left,
                                                        |_, window, _| {
                                                            window.prevent_default();
                                                        },
                                                    )
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.pop_out_current_thread(cx);
                                                    }))
                                                    .child(
                                                        Icon::new(IconName::ExternalLink)
                                                            .size(px(13.5))
                                                            .text_color(p.muted),
                                                    ),
                                            )
                                        },
                                    )
                                    .when(info_panel_fits, |row| {
                                        let files_open = show_unified_right_dock
                                            && self.active_right_dock_tab()
                                                == file_viewer::RightDockTab::Files;
                                        let term_open = self.show_terminal_drawer;
                                        let open = show_unified_right_dock;
                                        row.when_some(proj.as_ref(), |r, pr| {
                                            r.child(self.render_scripts_header_popover(pr, p, cx))
                                        })
                                        .child(
                                            h_flex()
                                                .id("header-toggle-terminal")
                                                .size(px(26.0))
                                                .flex_shrink_0()
                                                .items_center()
                                                .justify_center()
                                                .rounded(crate::design::radius::SM)
                                                .cursor_pointer()
                                                .when(term_open, |d| d.bg(p.selected))
                                                .hover(move |d| d.bg(p.hover))
                                                .tooltip(move |w, cx| {
                                                    Tooltip::new(if term_open {
                                                        "Hide Terminal (⌘J)"
                                                    } else {
                                                        "Open Terminal (⌘J)"
                                                    })
                                                    .build(w, cx)
                                                })
                                                .on_mouse_down(
                                                    MouseButton::Left,
                                                    |_, window, _| {
                                                        window.prevent_default();
                                                    },
                                                )
                                                .on_click(cx.listener(|this, _, window, cx| {
                                                    this.toggle_terminal_drawer(window, cx);
                                                }))
                                                .child(
                                                    Icon::new(IconName::Terminal)
                                                        .size(px(13.5))
                                                        .text_color(if term_open {
                                                            p.text
                                                        } else {
                                                            p.muted
                                                        }),
                                                ),
                                        )
                                        .child(
                                            h_flex()
                                                .id("header-toggle-split-thread")
                                                .size(px(26.0))
                                                .flex_shrink_0()
                                                .items_center()
                                                .justify_center()
                                                .rounded(crate::design::radius::SM)
                                                .cursor_pointer()
                                                .when(self.split_thread_pane.is_some(), |d| d.bg(p.selected))
                                                .hover(move |d| d.bg(p.hover))
                                                .tooltip(move |w, cx| {
                                                    Tooltip::new("Toggle Split Thread View (⌘\\)")
                                                        .build(w, cx)
                                                })
                                                .on_mouse_down(
                                                    MouseButton::Left,
                                                    |_, window, _| {
                                                        window.prevent_default();
                                                    },
                                                )
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.toggle_split_thread_view(cx);
                                                }))
                                                .child(
                                                    Icon::new(IconName::PanelLeft)
                                                        .size(px(13.5))
                                                        .text_color(if self.split_thread_pane.is_some() {
                                                            p.text
                                                        } else {
                                                            p.muted
                                                        }),
                                                ),
                                        )
                                        .child(
                                            h_flex()
                                                .id("header-toggle-files-viewer")
                                                .size(px(26.0))
                                                .flex_shrink_0()
                                                .items_center()
                                                .justify_center()
                                                .rounded(crate::design::radius::SM)
                                                .cursor_pointer()
                                                .when(files_open, |d| d.bg(p.selected))
                                                .hover(move |d| d.bg(p.hover))
                                                .tooltip(move |w, cx| {
                                                    Tooltip::new(if files_open {
                                                        "Hide Files Viewer (⌘O)"
                                                    } else {
                                                        "Open Files & Code Viewer (⌘O)"
                                                    })
                                                    .build(w, cx)
                                                })
                                                .on_mouse_down(
                                                    MouseButton::Left,
                                                    |_, window, _| {
                                                        window.prevent_default();
                                                    },
                                                )
                                                .on_click(cx.listener(|this, _, window, cx| {
                                                    this.toggle_files_viewer(window, cx);
                                                }))
                                                .child(
                                                    Icon::new(IconName::FileCode)
                                                        .size(px(13.5))
                                                        .text_color(if files_open {
                                                            p.text
                                                        } else {
                                                            p.muted
                                                        }),
                                                ),
                                        )
                                        .child(
                                            h_flex()
                                                .id("header-toggle-info-panel")
                                                .size(px(26.0))
                                                .flex_shrink_0()
                                                .items_center()
                                                .justify_center()
                                                .rounded(crate::design::radius::SM)
                                                .cursor_pointer()
                                                .when(open, |d| d.bg(p.selected))
                                                .hover(move |d| d.bg(p.hover))
                                                .tooltip(move |w, cx| {
                                                    Tooltip::new(if open {
                                                        "Hide Workspace Dock (⌘I)"
                                                    } else {
                                                        "Show Workspace Dock (⌘I)"
                                                    })
                                                    .build(w, cx)
                                                })
                                                .on_mouse_down(MouseButton::Left, |_, window, _| {
                                                    window.prevent_default();
                                                })
                                                .on_click(cx.listener(move |this, _, window, cx| {
                                                    if open {
                                                        this.close_right_dock(window, cx);
                                                    } else {
                                                        this.select_right_dock_tab(
                                                            file_viewer::RightDockTab::Workspace,
                                                            cx,
                                                        );
                                                    }
                                                }))
                                                .child(
                                                    Icon::new(IconName::PanelRight)
                                                        .size(px(14.0))
                                                        .text_color(if open {
                                                            p.text
                                                        } else {
                                                            p.muted
                                                        }),
                                                ),
                                        )
                                    })
                            })
                    })
                    // External subscription harness sign-in prompt when unauthenticated
                    .when_some(
                        self.engine.subscription().filter(|p| {
                            self.provider_auth_needed.get(p).copied().unwrap_or(false)
                        }),
                        |col, provider| {
                            col.child(
                                h_flex()
                                    .flex_shrink_0()
                                    .px_4()
                                    .py_2()
                                    .gap_3()
                                    .items_center()
                                    .justify_between()
                                    .bg(p.warn.opacity(0.14))
                                    .border_b_1()
                                    .border_color(p.warn)
                                    .child(
                                        v_flex()
                                            .flex_1()
                                            .min_w_0()
                                            .gap_0p5()
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                    .child(format!(
                                                        "Sign in to {} to use your {}",
                                                        provider.label(),
                                                        provider.account_label()
                                                    )),
                                            )
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(p.muted)
                                                    .child(format!(
                                                        "Runs `{}` in Terminal. After signing in, click Retry.",
                                                        provider.login_command_display()
                                                    )),
                                            ),
                                    )
                                    .child(
                                        h_flex()
                                            .gap_1p5()
                                            .items_center()
                                            .child(
                                                Button::new("sub-login-btn")
                                                    .primary()
                                                    .xsmall()
                                                    .label(format!("Log in to {}…", provider.label()))
                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                        this.launch_provider_login(provider, cx);
                                                    })),
                                            )
                                            .child(
                                                Button::new("sub-retry-btn")
                                                    .xsmall()
                                                    .label("Retry")
                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                        this.retry_provider_connection(provider, cx);
                                                    })),
                                            ),
                                    ),
                            )
                        },
                    )
                    .when_some(self.git_panel.as_ref(), |col, panel| {
                        col.child(self.render_git_panel(panel, self.git_status.as_ref(), p, cx))
                    })
                    .children(self.render_memory_alert(p, cx))
                    .when_some(self.git_notice.clone(), |col, notice| {
                        let copy_text = notice.text.clone();
                        let escaped = escape_markdown_literal(&notice.text);
                        col.child(
                            h_flex()
                                .flex_shrink_0()
                                .px_4()
                                .py(px(6.0))
                                .gap_2()
                                .items_center()
                                .justify_between()
                                .bg(if notice.is_error {
                                    p.bad.opacity(0.14)
                                } else {
                                    p.good.opacity(0.14)
                                })
                                .border_b_1()
                                .border_color(if notice.is_error { p.bad } else { p.good })
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .text_xs()
                                        .text_color(if notice.is_error { p.bad } else { p.text })
                                        .child(
                                            TextView::markdown("chat-git-notice-text", escaped)
                                                .selectable(true),
                                        ),
                                )
                                .child(
                                    h_flex()
                                        .gap_1()
                                        .items_center()
                                        .when(notice.is_error, |row| {
                                            let copied_err = self.git_notice_copied;
                                            row.child(
                                                Button::new("git-notice-copy")
                                                    .xsmall()
                                                    .ghost()
                                                    .icon(if copied_err {
                                                        IconName::Check
                                                    } else {
                                                        IconName::Copy
                                                    })
                                                    .label(if copied_err { "Copied" } else { "Copy" })
                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                        cx.write_to_clipboard(
                                                            ClipboardItem::new_string(
                                                                copy_text.clone(),
                                                            ),
                                                        );
                                                        this.git_notice_copied = true;
                                                        cx.notify();
                                                        cx.spawn(async move |weak, cx| {
                                                            cx.background_executor()
                                                                .timer(Duration::from_secs(2))
                                                                .await;
                                                            let _ = weak.update(cx, |this, cx| {
                                                                this.git_notice_copied = false;
                                                                cx.notify();
                                                            });
                                                        })
                                                        .detach();
                                                    })),
                                            )
                                        })
                                        .when_some(notice.thread_link, |row, (pid, sid, eng)| {
                                            let btn_lbl = notice
                                                .thread_link_label
                                                .clone()
                                                .unwrap_or_else(|| "Open Thread →".into());
                                            row.child(
                                                Button::new("git-notice-open-thread")
                                                    .xsmall()
                                                    .label(btn_lbl)
                                                    .on_click(cx.listener(move |this, _, window, cx| {
                                                        this.git_notice = None;
                                                        this.open_session(pid.clone(), sid.clone(), eng, window, cx);
                                                    })),
                                            )
                                        })
                                        .when_some(notice.url, |row, url| {
                                            row.child(
                                                Button::new("git-notice-open-pr")
                                                    .xsmall()
                                                    .primary()
                                                    .label("Open PR ↗")
                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                        if let Err(e) = files::open_url(&url) {
                                                            this.git_notice = Some(GitNotice::new(
                                                                format!("Couldn't open URL: {e}"),
                                                                None,
                                                                true,
                                                            ));
                                                            cx.notify();
                                                        }
                                                    })),
                                            )
                                        })
                                        .child(
                                            Button::new("git-notice-dismiss")
                                                .xsmall()
                                                .ghost()
                                                .label("Dismiss")
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.git_notice = None;
                                                    cx.notify();
                                                })),
                                        ),
                                ),
                        )
                    })
                    // Sub-agent tracking strip (shown only when sub-agents exist)
                    .when(!self.subagents.is_empty(), |col| {
                        col.child(self.render_subagent_strip(p, window, cx))
                    })
                    // In-chat transcript find bar (⌘⌥F)
                    .when(self.show_transcript_find, |col| {
                        col.child(self.render_transcript_find_bar(&active_find_matches, p, cx))
                    })
                    .when_some(self.file_open_error.clone(), |col, err| {
                        col.child(
                            h_flex()
                                .flex_shrink_0()
                                .px_4()
                                .py_1p5()
                                .gap_2()
                                .items_center()
                                .justify_between()
                                .bg(p.bad.opacity(0.14))
                                .border_b_1()
                                .border_color(p.bad)
                                .child(div().flex_1().text_xs().text_color(p.bad).child(err))
                                .child(
                                    Button::new("dismiss-file-open-err")
                                        .xsmall()
                                        .ghost()
                                        .label("Dismiss")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.file_open_error = None;
                                            cx.notify();
                                        })),
                                ),
                        )
                    })
                    // Model loading progress bar banner
                    .when(has_loading_models, |col| {
                        col.child(
                            v_flex()
                                .flex_shrink_0()
                                .px_4()
                                .py_2()
                                .gap_2()
                                .bg(p.panel)
                                .border_b_1()
                                .border_color(p.line)
                                .children(loading_models.into_iter().enumerate().map(
                                    |(i, (mid, name, frac, stage))| {
                                        v_flex()
                                            .gap_1()
                                            .child(
                                                h_flex()
                                                    .justify_between()
                                                    .items_center()
                                                    .gap_2()
                                                    .child(
                                                        div()
                                                            .text_xs()
                                                            .font_weight(gpui_kit::FontWeight::MEDIUM)
                                                            .child(format!(
                                                                "Loading {name} — {stage} ({:.0}%)",
                                                                frac * 100.0
                                                            )),
                                                    )
                                                    .child(
                                                        Button::new(("chat-cancel-load", i))
                                                            .xsmall()
                                                            .label("Cancel")
                                                            .on_click(cx.listener(
                                                                move |this, _, _, _| {
                                                                    this.backend
                                                                        .spawn_unload_model(Some(
                                                                            mid.clone(),
                                                                        ));
                                                                },
                                                            )),
                                                    ),
                                            )
                                            .child(
                                                div()
                                                    .w_full()
                                                    .h(px(5.0))
                                                    .rounded_full()
                                                    .bg(p.chip)
                                                    .overflow_hidden()
                                                    .child(
                                                        div()
                                                            .h_full()
                                                            .w(gpui_kit::relative(frac))
                                                            .bg(p.accent),
                                                    ),
                                            )
                                    },
                                )),
                        )
                    })
                    // Safety judge startup banner (when judge is loading right after chat model)
                    .when(judge_loading && !has_loading_models, |col| {
                        col.child(
                            v_flex()
                                .flex_shrink_0()
                                .px_4()
                                .py_2()
                                .gap_1()
                                .bg(p.panel)
                                .border_b_1()
                                .border_color(p.line)
                                .child(
                                    div()
                                        .text_xs()
                                        .font_weight(gpui_kit::FontWeight::MEDIUM)
                                        .text_color(p.muted)
                                        .child("Starting safety judge…"),
                                )
                                .child(
                                    div()
                                        .w_full()
                                        .h(px(4.0))
                                        .rounded_full()
                                        .bg(p.chip)
                                        .overflow_hidden()
                                        .child(
                                            div()
                                                .h_full()
                                                .w(gpui_kit::relative(0.65))
                                                .bg(p.accent.opacity(0.7)),
                                        ),
                                ),
                        )
                    })
                    // Notice banners (missing model, room confirmation, or >=60% context warning)
                    .when(!has_model, |col| {
                        col.child(
                            h_flex()
                                .flex_shrink_0()
                                .px_4()
                                .py_2()
                                .gap_2()
                                .items_center()
                                .justify_between()
                                .bg(p.chip)
                                .border_b_1()
                                .border_color(p.line)
                                .child(div().text_xs().child("Download a model to chat."))
                                .child(
                                    Button::new("banner-models")
                                        .primary()
                                        .small()
                                        .label("Models…")
                                        .on_click(|_, _, cx| open_settings(Some(SettingsTab::Models), cx)),
                                ),
                        )
                    })
                    // Harness switch confirmation card (shown when switching harness inside an active thread)
                    .when_some(self.pending_harness_switch.clone(), |col, pending| {
                        let from_lbl = pending.from.short_label();
                        let to_lbl = pending.to.short_label();
                        let boundary_changed =
                            pending.from.is_subscription() != pending.to.is_subscription();
                        col.child(
                            v_flex()
                                .flex_shrink_0()
                                .px_4()
                                .py_2p5()
                                .gap_2()
                                .bg(p.warn.opacity(0.14))
                                .border_t_1()
                                .border_b_1()
                                .border_color(p.warn)
                                .child(
                                    v_flex()
                                        .gap_1()
                                        .child(
                                            div()
                                                .text_xs()
                                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                .text_color(p.text)
                                                .child(format!(
                                                    "Switch this thread from {from_lbl} to {to_lbl}? ({} message{})",
                                                    pending.turn_count,
                                                    if pending.turn_count == 1 { "" } else { "s" }
                                                )),
                                        )
                                        .child(
                                            div().text_xs().text_color(p.muted).child(format!(
                                                "• Starts a new {to_lbl} session seeded with a text handoff of this conversation (your original {from_lbl} thread stays saved in the sidebar)."
                                            )),
                                        )
                                        .child(
                                            div().text_xs().text_color(p.muted).child(
                                                "• Prompt/KV cache resets completely; internal thinking traces, raw tool outputs, checkpoints, and earlier images are not transferred verbatim.",
                                            ),
                                        )
                                        .when(boundary_changed, |box_| {
                                            box_.child(
                                                div().text_xs().text_color(p.muted).child(format!(
                                                    "• Security boundary changes: {} → {}.",
                                                    pending.from.security_summary(),
                                                    pending.to.security_summary()
                                                )),
                                            )
                                        }),
                                )
                                .child(
                                    h_flex()
                                        .flex_wrap()
                                        .gap_1p5()
                                        .items_center()
                                        .child(
                                            Button::new("confirm-switch-continue")
                                                .primary()
                                                .small()
                                                .label(format!("Continue with {to_lbl}"))
                                                .on_click(cx.listener(|this, _, window, cx| {
                                                    this.confirm_harness_switch_continue(window, cx);
                                                })),
                                        )
                                        .child(
                                            Button::new("confirm-switch-fresh")
                                                .small()
                                                .label(format!("New {to_lbl} chat"))
                                                .on_click(cx.listener(|this, _, window, cx| {
                                                    this.confirm_harness_switch_fresh(window, cx);
                                                })),
                                        )
                                        .child(
                                            Button::new("cancel-switch-harness")
                                                .ghost()
                                                .small()
                                                .label("Cancel")
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.pending_harness_switch = None;
                                                    cx.notify();
                                                })),
                                        ),
                                ),
                        )
                    })
                    // Warning banner when a user's pinned cloud model version is unavailable/deprecated
                    .when_some(self.stale_pin_warning.clone(), |col, warn| {
                        let upgrade_lbl = match warn.suggested_version_label.as_deref() {
                            Some(ver) if ver != "Default" => {
                                format!("Upgrade to {} {ver} (Latest)", warn.suggested_label)
                            }
                            _ => format!("Upgrade to {} (Latest)", warn.suggested_label),
                        };
                        col.child(
                            h_flex()
                                .flex_shrink_0()
                                .px_4()
                                .py_2()
                                .gap_2()
                                .items_center()
                                .justify_between()
                                .bg(p.warn.opacity(0.14))
                                .border_t_1()
                                .border_b_1()
                                .border_color(p.warn.opacity(0.75))
                                .child(
                                    h_flex()
                                        .flex_1()
                                        .min_w_0()
                                        .gap_1p5()
                                        .items_center()
                                        .child(
                                            Icon::new(IconName::TriangleAlert)
                                                .size(px(13.0))
                                                .flex_shrink_0()
                                                .text_color(p.warn),
                                        )
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w_0()
                                                .text_xs()
                                                .text_color(p.text)
                                                .child(warn.reason),
                                        ),
                                )
                                .child(
                                    h_flex()
                                        .flex_shrink_0()
                                        .gap_1()
                                        .items_center()
                                        .child(
                                            Button::new("auto-upgrade-stale-pin")
                                                .primary()
                                                .xsmall()
                                                .label(upgrade_lbl)
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.auto_upgrade_stale_pin(cx);
                                                })),
                                        )
                                        .child(
                                            Button::new("dismiss-stale-pin")
                                                .ghost()
                                                .xsmall()
                                                .label("×")
                                                .tooltip("Dismiss")
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.stale_pin_warning = None;
                                                    cx.notify();
                                                })),
                                        ),
                                ),
                        )
                    })
                    .children(self.render_child_attention_banner(p, cx))
                    .children(self.render_limit_pause_banner(p, cx))
                    .children(self.render_prompt_link_banner(p, cx))
                    // Non-blocking warning when the user switches models mid-thread within the same harness
                    .when_some(self.mid_thread_model_warning.clone(), |col, warn| {
                        col.child(
                            h_flex()
                                .flex_shrink_0()
                                .px_4()
                                .py_2()
                                .gap_2()
                                .items_center()
                                .justify_between()
                                .bg(p.warn.opacity(0.12))
                                .border_t_1()
                                .border_b_1()
                                .border_color(p.warn.opacity(0.7))
                                .child(
                                    div().flex_1().min_w_0().text_xs().text_color(p.text).child(
                                        format!(
                                            "Switched to {} — the next reply will re-read this chat once.",
                                            warn.to_name
                                        ),
                                    ),
                                )
                                .child(
                                    h_flex()
                                        .flex_shrink_0()
                                        .gap_1()
                                        .items_center()
                                        .child(
                                            Button::new("revert-mid-thread-model")
                                                .xsmall()
                                                .label("Undo")
                                                .tooltip(format!("Switch back to {}", warn.from_name))
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.revert_mid_thread_model_change(cx);
                                                })),
                                        )
                                        .child(
                                            Button::new("dismiss-mid-thread-model")
                                                .ghost()
                                                .xsmall()
                                                .label("×")
                                                .tooltip("Dismiss")
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.mid_thread_model_warning = None;
                                                    cx.notify();
                                                })),
                                        ),
                                ),
                        )
                    })
                    .when_some(self.pending_send.as_ref(), |col, pending| {
                        let names = pending.unload_names.join(" and ");
                        let verb = if pending.unload_ids.len() == 1 {
                            "uses"
                        } else {
                            "use"
                        };
                        col.child(
                            h_flex()
                                .flex_shrink_0()
                                .px_4()
                                .py_2()
                                .gap_2()
                                .items_center()
                                .bg(p.warn.opacity(0.14))
                                .border_b_1()
                                .border_color(p.warn)
                                .child(div().flex_1().text_xs().child(format!(
                                    "Loading {} needs the memory {names} {verb}. Unload {names} and send?",
                                    pending.model_name
                                )))
                                .child(
                                    Button::new("confirm-room-send")
                                        .primary()
                                        .small()
                                        .label("Unload & send")
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            let Some(pending) = this.pending_send.take() else {
                                                return;
                                            };
                                            if pending.from_composer {
                                                this.composer.update(cx, |s, cx| {
                                                    s.set_value("", window, cx);
                                                });
                                                this.pending_images.clear();
                                                this.pending_referenced_threads.clear();
                                                this.pending_pasted_texts.clear();
                                                this.pending_quotes.clear();
                                                this.pending_secrets.clear();
                                                this.clear_voice_drafts_on_send();
                                                this.pre_enhance_draft = None;
                                                this.active_skill = None;
                                                this.attach_notice = None;
                                            }
                                            this.active_dispatch_secrets = pending.secrets;
                                            this.dispatch_send(
                                                pending.raw_text,
                                                pending.display_text,
                                                pending.prompt_text,
                                                pending.images,
                                                pending.referenced_threads,
                                                pending.pasted_texts,
                                                pending.quotes,
                                                pending.model_id,
                                                pending.unload_ids,
                                                window,
                                                cx,
                                            );
                                        })),
                                )
                                .child(
                                    Button::new("cancel-room-send")
                                        .small()
                                        .label("Cancel")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            if let Some(pending) = this.pending_send.take() {
                                                this.restore_pending_send_if_queued(pending);
                                            }
                                            cx.notify();
                                        })),
                                ),
                        )
                    })
                    .when_some(
                        is_long_chat.then(|| self.active_session.clone()).flatten(),
                        |col, sid| {
                            let pct = (usage_ratio.unwrap_or(0.0) * 100.0).round() as u64;
                            let pid = self.selected_project.clone().unwrap_or_default();
                            let can_compact = self.engine == ChatEngine::Builtin && selected_is_running;
                        col.child(
                            h_flex()
                                .flex_shrink_0()
                                .px_4()
                                .py_2()
                                .gap_2()
                                .items_center()
                                .bg(p.chip)
                                .border_b_1()
                                .border_color(p.line)
                                .child(div().flex_1().text_xs().text_color(p.muted).child(format!(
                                    "This chat is {pct}% full. Compact earlier turns to free context, or start a new chat."
                                )))
                                .when(can_compact, |row| {
                                    row.child(
                                        Button::new("compact-long-chat")
                                            .primary()
                                            .small()
                                            .disabled(self.compacting)
                                            .label(if self.compacting {
                                                "Compacting…"
                                            } else {
                                                "Compact chat"
                                            })
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.compact_current_chat(window, cx);
                                            })),
                                    )
                                })
                                .child(
                                    Button::new("archive-long-chat")
                                        .small()
                                        .label("Archive & new chat")
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.archive_chat(
                                                pid.clone(),
                                                sid.clone(),
                                                true,
                                                window,
                                                cx,
                                            );
                                        })),
                                ),
                        )
                    })
                    // Main content area:
                    // - Left flex column: centered empty hero OR message stream + working status
                    //   + docked bottom composer (OR Level 3 Full Sub-Agent Transcript View).
                    // - Optional floating right-side workspace info panel when window is wide enough.
                    // - Optional Split Sub-Agent Inspector / Diff Review Drawer on the far right.
                    .child({
                        let empty_composer_dock = centered_empty.then(|| {
                            v_flex()
                                .w_full()
                                .children(self.render_harness_status(p, cx))
                                .child(self.render_composer_dock(
                                    true,
                                    false,
                                    can_send,
                                    &slash_query,
                                    &pending_images_snapshot,
                                    p,
                                    is_dark,
                                    window,
                                    cx,
                                ))
                        });
                        let docked_composer_dock = (!centered_empty
                            && (has_open_chat || proj.is_some()))
                        .then(|| {
                            v_flex()
                                .w_full()
                                .children(self.render_harness_status(p, cx))
                                .child(self.render_composer_dock(
                                    false,
                                    !show_floating_info_panel,
                                    can_send,
                                    &slash_query,
                                    &pending_images_snapshot,
                                    p,
                                    is_dark,
                                    window,
                                    cx,
                                ))
                        });
                        let centered_project = proj.clone();
                        let centered_git = (!self.chat_mode.is_desk())
                            .then(|| self.git_status.as_ref().filter(|s| s.is_repo).cloned())
                            .flatten();
                        let show_empty_project_starters = centered_empty
                            && !self.chat_mode.is_desk()
                            && self.workspace_files_loaded
                            && self.workspace_files_project == self.selected_project
                            && self.workspace_files.is_empty()
                            && self.composer.read(cx).value().trim().is_empty()
                            && !self.busy;
                        let dock_proj = proj.clone();
                        let dock_git = (!self.chat_mode.is_desk())
                            .then(|| self.git_status.as_ref().filter(|s| s.is_repo).cloned())
                            .flatten();
                        let chat_area_w = (viewport_w - sidebar_w - right_drawers_w).max(320.0);
                        let minimap_elem = (!centered_empty && !is_empty)
                            .then(|| self.render_timeline_minimap(chat_area_w, p, is_dark, cx))
                            .flatten();
                        let show_working_line = self.busy || self.compacting;

                        h_flex()
                            .flex_1()
                            .min_h_0()
                            .min_w_0()
                            .w_full()
                            .child(
                                v_flex()
                                    .flex_1()
                                    .min_h_0()
                                    .min_w_0()
                                    .h_full()
                                    .when(!full_sub, |col| {
                                        col.child(
                                            div()
                                                .relative()
                                                .flex_1()
                                                .min_h_0()
                                                .min_w_0()
                                                .w_full()
                                                .child(if centered_empty {
                                                    div()
                                                        .id("chat-empty-centered")
                                                        .size_full()
                                                        .overflow_y_scroll()
                                                        .child(
                                                            v_flex()
                                                                .w_full()
                                                                .min_h_full()
                                                                .items_center()
                                                                .justify_center()
                                                                .px_6()
                                                                .pt_6()
                                                                .pb_10()
                                                                .child(
                                                                    v_flex()
                                                                        .w_full()
                                                                        .max_w(px(740.0))
                                                                        .items_center()
                                                                        .gap_4()
                                                                        .when_some(
                                                                            centered_project,
                                                                            |hero, pr| {
                                                                                hero
                                                                                    // Hero title with clickable project switcher
                                                                                    .child({
                                                                                        let hero_prompt = match self.chat_mode {
                                                                                            ChatMode::Desk => "What should we work on in",
                                                                                            ChatMode::Plan => "What should we plan in",
                                                                                            ChatMode::Build => "What should we build in",
                                                                                        };
                                                                                        h_flex()
                                                                                            .mb_1()
                                                                                            .flex_wrap()
                                                                                            .justify_center()
                                                                                            .items_center()
                                                                                            .gap_x_1p5()
                                                                                            .gap_y_1()
                                                                                            .child(
                                                                                                div()
                                                                                                    .text_size(px(26.0))
                                                                                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                                                                    .text_color(p.text)
                                                                                                    .child(hero_prompt),
                                                                                            )
                                                                                            .child(
                                                                                                h_flex()
                                                                                                    .items_center()
                                                                                                    .child(
                                                                                                        self.render_hero_project_switcher(
                                                                                                            &pr,
                                                                                                            p,
                                                                                                            is_dark,
                                                                                                            cx,
                                                                                                        ),
                                                                                                    )
                                                                                                    .child(
                                                                                                        div()
                                                                                                            .text_size(px(26.0))
                                                                                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                                                                            .text_color(p.text)
                                                                                                            .child("?"),
                                                                                                    ),
                                                                                            )
                                                                                    })
                                                                                    // Centered composer card
                                                                                    .when_some(
                                                                                        empty_composer_dock,
                                                                                        |hero, dock| {
                                                                                            hero.child(dock)
                                                                                        },
                                                                                    )
                                                                                    // Quiet contextual footer bar directly under composer (with direct popovers)
                                                                                    .child(
                                                                                        self.render_project_footer_bar(
                                                                                            &pr,
                                                                                            centered_git.as_ref(),
                                                                                            "hero-foot",
                                                                                            true,
                                                                                            p,
                                                                                            cx,
                                                                                        ),
                                                                                    )
                                                                                    // Starter creation ideas when the project folder is empty
                                                                                    .when(
                                                                                        show_empty_project_starters,
                                                                                        |hero| {
                                                                                            hero.child(
                                                                                                self.render_empty_project_starters(
                                                                                                    p,
                                                                                                    is_dark,
                                                                                                    cx,
                                                                                                ),
                                                                                            )
                                                                                        },
                                                                                    )
                                                                            },
                                                                        ),
                                                                ),
                                                        )
                                                        .into_any_element()
                                                } else {
                                                    div()
                                                        .id("chat-messages")
                                                        .track_scroll(&self.scroll_handle)
                                                        .size_full()
                                                        .overflow_y_scroll()
                                                        .on_scroll(cx.listener(|this, ev: &gpui_kit::ScrollEvent, window, cx| {
                                                            // Immediately release bottom-following on any upward wheel/trackpad gesture
                                                            // so gentle scroll-ups never fight rapid streaming token output.
                                                            let dy = ev.delta.pixel_delta(px(20.0)).y;
                                                            if dy > px(0.0) && this.auto_scroll {
                                                                this.auto_scroll = false;
                                                                cx.notify();
                                                            }
                                                            let ent = cx.entity().downgrade();
                                                            window.defer(cx, move |_, cx| {
                                                                if let Some(view) = ent.upgrade() {
                                                                    view.update(cx, |this, cx| {
                                                                        let prev = this.auto_scroll;
                                                                        this.sync_scroll_state();
                                                                        let minimap_changed = {
                                                                            let items =
                                                                                this.minimap_items_cached();
                                                                            if items.len()
                                                                                < minimap::MINIMAP_MIN_ITEMS
                                                                            {
                                                                                false
                                                                            } else {
                                                                                let scroll_bounds = this
                                                                                    .scroll_handle
                                                                                    .bounds();
                                                                                let viewport_h =
                                                                                    scroll_bounds
                                                                                        .size
                                                                                        .height
                                                                                        .as_f32()
                                                                                        .max(320.0);
                                                                                let view_top = (-this
                                                                                    .scroll_handle
                                                                                    .offset()
                                                                                    .y
                                                                                    .as_f32())
                                                                                .max(0.0);
                                                                                let view_bottom =
                                                                                    view_top + viewport_h;
                                                                                let content_h = this
                                                                                    .scroll_handle
                                                                                    .max_offset()
                                                                                    .y
                                                                                    .as_f32()
                                                                                    .max(0.0)
                                                                                    + viewport_h;
                                                                                let (window_start, _) =
                                                                                    turn_folding::compute_visible_window_start(
                                                                                        &this.blocks,
                                                                                        this.visible_turn_window,
                                                                                    );
                                                                                let tops = this
                                                                                    .block_content_tops
                                                                                    .borrow();
                                                                                let vis =
                                                                                    minimap::resolve_visible_turns(
                                                                                        &items,
                                                                                        this.blocks.len(),
                                                                                        window_start,
                                                                                        &tops,
                                                                                        view_top,
                                                                                        view_bottom,
                                                                                        content_h,
                                                                                    );
                                                                                drop(tops);
                                                                                let mut prev_vis = this
                                                                                    .minimap_last_visible_turns
                                                                                    .borrow_mut();
                                                                                if *prev_vis != vis {
                                                                                    *prev_vis = vis;
                                                                                    true
                                                                                } else {
                                                                                    false
                                                                                }
                                                                            }
                                                                        };
                                                                        if this.auto_scroll != prev
                                                                            || minimap_changed
                                                                        {
                                                                            cx.notify();
                                                                        }
                                                                    });
                                                                }
                                                            });
                                                        }))
                                                        .child(
                                                            v_flex()
                                                                .w_full()
                                                                .when(is_empty, |box_| {
                                                                    let empty_el: gpui_kit::AnyElement = if self.loading_chat_gen.is_some() {
                                                                        h_flex()
                                                                            .items_center()
                                                                            .gap_2()
                                                                            .text_sm()
                                                                            .text_color(p.muted)
                                                                            .child("Loading conversation…")
                                                                            .into_any_element()
                                                                    } else if self.selected_project.is_some() {
                                                                        div()
                                                                            .text_sm()
                                                                            .text_color(p.muted)
                                                                            .child("No messages yet — type below to get started.")
                                                                            .into_any_element()
                                                                    } else {
                                                                        self.render_empty_state(cx).into_any_element()
                                                                    };
                                                                    box_.min_h_full()
                                                                        .items_center()
                                                                        .justify_center()
                                                                        .px_6()
                                                                        .py_8()
                                                                        .child(empty_el)
                                                                })
                                                                .when(!is_empty, |box_| {
                                                                    box_.max_w(px(780.0))
                                                                        .mx_auto()
                                                                        .px_6()
                                                                        .pt_5()
                                                                        .pb_6()
                                                                        .gap_4()
                                                                        .children(rendered_blocks)
                                                                }),
                                                        )
                                                        .into_any_element()
                                                })
                                                .when(!centered_empty, |wrap| {
                                                    wrap.vertical_scrollbar(&self.scroll_handle)
                                                })
                                                .when_some(minimap_elem, |wrap, rail| {
                                                    wrap.child(rail)
                                                })
                                                .when(!centered_empty && !self.auto_scroll && !is_empty, |wrap| {
                                                    let is_busy_now = self.busy || self.compacting;
                                                    wrap.child(
                                                        div()
                                                            .absolute()
                                                            .bottom(px(14.0))
                                                            .left_0()
                                                            .right_0()
                                                            .flex()
                                                            .justify_center()
                                                            .child(
                                                                h_flex()
                                                                    .id("jump-bottom-floating")
                                                                    .cursor_pointer()
                                                                    .px_3()
                                                                    .py_1p5()
                                                                    .gap_1p5()
                                                                    .items_center()
                                                                    .rounded_full()
                                                                    .bg(p.panel)
                                                                    .shadow(crate::design::shadow::popover(is_dark))
                                                                    .hover(move |d| d.bg(p.surface_subtle))
                                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                                        this.jump_to_bottom();
                                                                        cx.notify();
                                                                    }))
                                                                    .when(is_busy_now, |pill| {
                                                                        pill.child(
                                                                            div()
                                                                                .size(px(6.5))
                                                                                .rounded_full()
                                                                                .bg(p.accent),
                                                                        )
                                                                    })
                                                                    .child(
                                                                        Icon::new(IconName::ArrowDown)
                                                                            .size(px(12.0))
                                                                            .text_color(p.text),
                                                                    )
                                                                    .child(
                                                                        div()
                                                                            .text_xs()
                                                                            .font_weight(gpui_kit::FontWeight::MEDIUM)
                                                                            .text_color(p.text)
                                                                            .child(if is_busy_now {
                                                                                "Follow output"
                                                                            } else {
                                                                                "Jump to bottom"
                                                                            }),
                                                                    ),
                                                            ),
                                                    )
                                                }),
                                        )
                                    })
                                    .when(full_sub, |col| {
                                        col.when_some(inspected_rec.as_ref(), |col, rec| {
                                            col.child(
                                                self.render_subagent_inspector(rec, true, p, window, cx),
                                            )
                                        })
                                    })
                                    // Working status line (+ Jump to bottom when scrolled up)
                                    .when(show_working_line, |col| {
                                        col.child(
                                            h_flex()
                                                .flex_shrink_0()
                                                .w_full()
                                                .max_w(px(780.0))
                                                .mx_auto()
                                                .px_6()
                                                .py_1()
                                                .gap_2()
                                                .items_center()
                                                .justify_between()
                                                .child(
                                                    h_flex()
                                                        .gap_2()
                                                        .items_center()
                                                        .when(self.busy || self.compacting, |row| {
                                                            let is_thinking_now = !waiting_for_user
                                                                && !self.compacting
                                                                && matches!(
                                                                    self.working_phase,
                                                                    WorkingPhase::Thinking
                                                                );
                                                            let is_slot_waiting = !waiting_for_user
                                                                && !self.compacting
                                                                && matches!(
                                                                    self.working_phase,
                                                                    WorkingPhase::ReadingPrompt
                                                                )
                                                                && model_active_calls > 1
                                                                && model_parallel_slots <= 1;
                                                            let dot_color = if waiting_for_user
                                                                || is_slot_waiting
                                                            {
                                                                p.warn
                                                            } else {
                                                                p.accent
                                                            };
                                                            row.when(waiting_for_user, |r| {
                                                                r.child(
                                                                    div()
                                                                        .size(px(8.0))
                                                                        .rounded_full()
                                                                        .bg(p.warn),
                                                                )
                                                            })
                                                            .when(!waiting_for_user, |r| {
                                                                r.child(
                                                                    h_flex()
                                                                        .items_center()
                                                                        .gap(px(3.0))
                                                                        .children(
                                                                            (0..3usize).map(|idx| {
                                                                                let bright = idx
                                                                                    == working_pulse_phase;
                                                                                div()
                                                                                    .size(if bright {
                                                                                        px(6.5)
                                                                                    } else {
                                                                                        px(5.0)
                                                                                    })
                                                                                    .rounded_full()
                                                                                    .bg(dot_color.opacity(
                                                                                        if bright {
                                                                                            0.95
                                                                                        } else {
                                                                                            0.30
                                                                                        },
                                                                                    ))
                                                                            }),
                                                                        ),
                                                                )
                                                            })
                                                            .when(is_thinking_now, |r| {
                                                                r.child(
                                                                    Icon::new(IconName::Brain)
                                                                        .size(px(12.0))
                                                                        .text_color(p.accent),
                                                                )
                                                            })
                                                            .child(
                                                                div()
                                                                    .text_xs()
                                                                    .font_weight(
                                                                        if is_thinking_now
                                                                            || is_slot_waiting
                                                                        {
                                                                            gpui_kit::FontWeight::MEDIUM
                                                                        } else {
                                                                            gpui_kit::FontWeight::NORMAL
                                                                        },
                                                                    )
                                                                    .text_color(if waiting_for_user
                                                                        || is_slot_waiting
                                                                    {
                                                                        p.warn
                                                                    } else if is_thinking_now {
                                                                        p.accent
                                                                    } else {
                                                                        p.muted
                                                                    })
                                                                    .child(working_text),
                                                            )
                                                        }),
                                                ),
                                        )
                                    })
                                    // Docked bottom composer (when thread has messages or a subagent full-view is active)
                                    .when_some(docked_composer_dock, |col, dock| {
                                        col.child(
                                            div()
                                                .w_full()
                                                .flex_shrink_0()
                                                .px_4()
                                                .pt_1p5()
                                                .pb_2p5()
                                                .child(
                                                    v_flex()
                                                        .w_full()
                                                        .max_w(px(780.0))
                                                        .mx_auto()
                                                        .gap_1p5()
                                                        .child(dock)
                                                        .when_some(dock_proj, |stack, pr| {
                                                            stack.child(self.render_project_footer_bar(
                                                                &pr,
                                                                dock_git.as_ref(),
                                                                "dock-foot",
                                                                false,
                                                                p,
                                                                cx,
                                                            ))
                                                        }),
                                                ),
                                        )
                                    })
                                    .when(self.show_terminal_drawer && !full_sub, |col| {
                                        col.child(self.render_terminal_drawer(p, is_dark, cx))
                                    }),
                            )
                            // Optional side-by-side Split Thread View (⌘\)
                            .when_some(
                                (!full_sub)
                                    .then_some(self.split_thread_pane.as_ref())
                                    .flatten(),
                                |row, sp| row.child(self.render_split_thread_pane(sp, p, is_dark, cx)),
                            )
                            // Unified right-hand Workspace Dock (Workspace | Diff | Files | Preview | Side | Agent)
                            .when(show_unified_right_dock, |row| {
                                row.child(self.render_right_workspace_dock(
                                    proj.as_ref(),
                                    inspected_rec.as_ref(),
                                    preview_webview_active,
                                    p,
                                    is_dark,
                                    window,
                                    cx,
                                ))
                            })
                            .when(self.chat_mode.is_desk() && self.show_desk_drawer && !full_sub, |row| {
                                row.child(self.render_desk_drawer(p, window, cx))
                            })
                    }),
            )
            .when_some(
                self.toast
                    .as_ref()
                    .filter(|t| t.created_at.elapsed() < Duration::from_secs(6))
                    .cloned(),
                |root, toast| {
                    let right_drawer_open = show_unified_right_dock
                        || (self.chat_mode.is_desk() && self.show_desk_drawer);
                    root.child(
                        h_flex()
                            .id("chat-toast-pill")
                            .occlude()
                            .absolute()
                            .top(px(54.0))
                            .when(!right_drawer_open, |d| d.right(px(20.0)))
                            .when(right_drawer_open, |d| {
                                d.left(px(if self.sidebar_collapsed {
                                    20.0
                                } else {
                                    sidebar_w + 16.0
                                }))
                            })
                            .px_3()
                            .py_2()
                            .gap_2p5()
                            .items_center()
                            .rounded(crate::design::radius::LG)
                            .bg(p.panel)
                            .shadow(crate::design::shadow::popover(is_dark))
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(p.text)
                                    .child(toast.message.clone()),
                            )
                            .when_some(toast.undo.clone(), |bar, undo| {
                                bar.child(
                                    Button::new("toast-undo-action")
                                        .primary()
                                        .xsmall()
                                        .label("Undo")
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.toast = None;
                                            match undo.clone() {
                                                ToastUndo::Archive(pid, sid) => {
                                                    this.archive_chat(pid, sid, false, window, cx);
                                                }
                                                ToastUndo::ArchiveTree(threads) => {
                                                    for (pid, sid) in threads {
                                                        this.archive_chat(pid, sid, false, window, cx);
                                                    }
                                                }
                                                ToastUndo::Snooze(pid, sid) => {
                                                    this.snooze_chat(pid, sid, None, window, cx);
                                                }
                                            }
                                        })),
                                )
                            })
                            .child(
                                Button::new("toast-dismiss")
                                    .ghost()
                                    .xsmall()
                                    .icon(IconName::Close)
                                    .tooltip("Dismiss")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.toast = None;
                                        cx.notify();
                                    })),
                            ),
                    )
                },
            )
            .when_some(self.active_modal.clone(), |root, modal| match modal {
                ActiveModal::ProjectsPopout => root.child(self.render_projects_popout(p, cx)),
                ActiveModal::NewChat => root.child(self.render_new_chat_modal(p, cx)),
                ActiveModal::NewProject { .. } => root.child(self.render_new_project_modal(p, cx)),
                ActiveModal::SnoozePicker {
                    project_id: pid,
                    session_id: sid,
                    title,
                } => {
                    let now = now_unix_secs();
                    root.child(
                        div()
                            .id("snooze-picker-backdrop")
                            .absolute()
                            .inset_0()
                            .occlude()
                            .on_scroll(|_, _, cx| cx.stop_propagation())
                            .flex()
                            .items_center()
                            .justify_center()
                            .bg(hsla(0.0, 0.0, 0.0, 0.42))
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _, _, cx| {
                                    this.active_modal = None;
                                    cx.notify();
                                }),
                            )
                            .child(
                                v_flex()
                                    .id("snooze-picker-card")
                                    .w(px(340.0))
                                    .p_4()
                                    .gap_3()
                                    .rounded(crate::design::radius::LG)
                                    .bg(p.panel)
                                    .border_1()
                                    .border_color(p.line)
                                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                        cx.stop_propagation();
                                    })
                                    .child(
                                        h_flex()
                                            .items_center()
                                            .justify_between()
                                            .child(
                                                h_flex()
                                                    .gap_1p5()
                                                    .items_center()
                                                    .child(
                                                        Icon::new(IconName::Clock)
                                                            .size(px(14.0))
                                                            .text_color(p.warn),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_sm()
                                                            .font_weight(
                                                                gpui_kit::FontWeight::SEMIBOLD,
                                                            )
                                                            .text_color(p.text)
                                                            .child("Snooze thread"),
                                                    ),
                                            )
                                            .child(
                                                Button::new("snooze-picker-close")
                                                    .ghost()
                                                    .xsmall()
                                                    .icon(IconName::Close)
                                                    .tooltip("Close (Esc)")
                                                    .on_click(cx.listener(|this, _, window, cx| {
                                                        this.active_modal = None;
                                                        this.focus_composer(window, cx);
                                                        cx.notify();
                                                    })),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(p.muted)
                                            .truncate()
                                            .child(format!(
                                                "Hide “{}” from Active until:",
                                                thought_preview(&title)
                                            )),
                                    )
                                    .child(
                                        v_flex().w_full().gap_1().children(
                                            SnoozePreset::ALL.iter().copied().enumerate().map(
                                                |(idx, preset)| {
                                                    let wake_at = preset.wake_at_from(now);
                                                    let preview =
                                                        format_snooze_until(wake_at, now);
                                                    let pid_c = pid.clone();
                                                    let sid_c = sid.clone();
                                                    h_flex()
                                                        .id(("snooze-preset", idx))
                                                        .w_full()
                                                        .px_2p5()
                                                        .py_1p5()
                                                        .items_center()
                                                        .justify_between()
                                                        .rounded(crate::design::radius::MD)
                                                        .cursor_pointer()
                                                        .hover(|d| d.bg(p.hover))
                                                        .on_click(cx.listener(
                                                            move |this, _, window, cx| {
                                                                this.active_modal = None;
                                                                this.snooze_chat(
                                                                    pid_c.clone(),
                                                                    sid_c.clone(),
                                                                    Some(wake_at),
                                                                    window,
                                                                    cx,
                                                                );
                                                            },
                                                        ))
                                                        .child(
                                                            h_flex()
                                                                .gap_2()
                                                                .items_center()
                                                                .child(
                                                                    div()
                                                                        .px_1p5()
                                                                        .py(px(1.0))
                                                                        .rounded(
                                                                            crate::design::radius::SM,
                                                                        )
                                                                        .bg(p.chip)
                                                                        .text_size(px(10.0))
                                                                        .text_color(p.muted)
                                                                        .child(preset.shortcut()),
                                                                )
                                                                .child(
                                                                    div()
                                                                        .text_xs()
                                                                        .text_color(p.text)
                                                                        .child(preset.label()),
                                                                ),
                                                        )
                                                        .child(
                                                            div()
                                                                .text_xs()
                                                                .text_color(p.muted)
                                                                .child(preview),
                                                        )
                                                },
                                            ),
                                        ),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(10.5))
                                            .text_color(p.muted.opacity(0.85))
                                            .child("Press 1–5 to choose or Esc to cancel. Wakes automatically on new messages."),
                                    ),
                            ),
                    )
                }
                ActiveModal::ShortcutsHelp => root.child(self.render_shortcuts_help(p, cx)),
                ActiveModal::CommandPalette => root.child(self.render_command_palette(p, cx)),
                ActiveModal::RecentSwitcher => {
                    root.child(self.render_recent_switcher(p, is_dark, cx))
                }
                ActiveModal::FileViewer(_) => {
                    root.child(self.render_file_modal(p, is_dark, window, cx))
                }
                ActiveModal::ImageInspector(attached) => {
                    root.child(self.render_image_lightbox(&attached, p, window, cx))
                }
                ActiveModal::DocumentPreview(modal) => {
                    root.child(self.render_document_preview_modal(&modal, p, is_dark, cx))
                }
                ActiveModal::StashDrawer => root,
            });
        self.flush_pending_fs_probes(cx);
        root_el
    }
}

/// Builds a wrapped, multi-line tooltip card that stays well within the window bounds.
pub(super) fn build_info_tooltip(
    title: impl Into<SharedString>,
    body: impl Into<SharedString>,
    points: Vec<(SharedString, SharedString)>,
    hint: impl Into<SharedString>,
    w: &mut Window,
    cx: &mut App,
) -> gpui_kit::AnyView {
    let title: SharedString = title.into();
    let body: SharedString = body.into();
    let hint: SharedString = hint.into();
    Tooltip::element(move |_, cx| {
        let fg = cx.theme().popover_foreground;
        let muted = cx.theme().muted_foreground;
        v_flex()
            .w(px(310.0))
            .gap_1p5()
            .py_1()
            .child(
                div()
                    .text_xs()
                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                    .text_color(fg)
                    .child(title.clone()),
            )
            .child(
                div()
                    .text_xs()
                    .line_height(px(16.0))
                    .text_color(fg.opacity(0.9))
                    .child(body.clone()),
            )
            .when(!points.is_empty(), |col| {
                col.child(
                    v_flex()
                        .gap_1()
                        .pt_0p5()
                        .children(points.iter().cloned().map(|(label, desc)| {
                            v_flex()
                                .gap(px(1.0))
                                .child(
                                    div()
                                        .text_size(px(11.0))
                                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                        .text_color(fg)
                                        .child(label),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .line_height(px(15.5))
                                        .text_color(fg.opacity(0.85))
                                        .child(desc),
                                )
                        })),
                )
            })
            .child(
                div()
                    .text_size(px(11.0))
                    .text_color(muted)
                    .child(hint.clone()),
            )
    })
    .build(w, cx)
}

