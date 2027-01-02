//! Settings & Server window wired end-to-end to `superviser-backend`:
//! - Mode switcher in header (`Chat` | `Server`)
//! - Chat mode tabs: Models, Projects, Safety
//! - Server mode tabs: Models, Connect, Safety (with live server & guard status strip)
//! - Global active download progress bar with ETA and Cancel
//! - Models tab: Suggested picks, full catalog + HF search (Check fit + Download), On this Mac
//!   (Load / Unload / Room-check / Delete / Other apps rescan / Saved conversations), HF token
//! - Projects tab (Chat mode): New project, Chat, Shell, modal Project settings overlay (Folders,
//!   Capabilities, Safety), Delete
//! - Safety tab: real d3-mini judge download & toggle (with fail-closed), image attachment paths (Chat mode),
//!   and live guard call feed
//! - Connect tab (Server mode): guard URL/model/API key + Regenerate, external harness setup guides

use std::collections::{HashMap, HashSet};
mod about_tab;
mod connect_tab;
mod general_tab;
mod kit;
mod knowledge_tab;
mod logs_tab;
mod machines_tab;
mod mcp_tab;
mod memory_tab;
mod models_tab;
mod nav;
mod projects_tab;
mod safety_tab;
mod search;
mod skills_tab;
mod speech_tab;
mod status_tab;
mod storage_section;

use std::sync::Arc;
use std::time::Instant;

use gpui_kit::assets::IconName;
use gpui_kit::component::Icon;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::{Input, InputEvent, InputState, Textarea, TextareaState};
use gpui_kit::component::popover::Popover;
use gpui_kit::component::scroll::ScrollableElement;
use gpui_kit::component::tab::{Tab, TabBar};
use gpui_kit::component::tag::Tag;
use gpui_kit::component::theme::{ActiveTheme, ThemeMode};
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{Disableable, Selectable, Sizable, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    Anchor, App, AppContext, ClipboardItem, Context, Div, Entity, FocusHandle, Focusable, Hsla,
    InteractiveElement, IntoElement, KeyDownEvent, ParentElement, Render, ScrollHandle, SharedString,
    Stateful, StatefulInteractiveElement, Styled, Subscription, Window, div, hsla, px,
};
use superviser_backend::files;
use superviser_backend::{
    AppEvent, AppMode, DownloadEvent, GuardProbeResult, InstalledCompanions, JUDGE_DOWNLOAD,
    JudgeStatus, LoadState,
};
use superviser_core::catalog::{
    Catalog, CatalogModel, ContextEstimate, ContextLimiter, ContextTarget, Fit, KvCachePolicy,
    KvOffloadPolicy, ModelFormat, ModelGroup, Role, format_context, format_context_approx,
};
use superviser_core::connect::{self, AutoSetupHarness};
use superviser_core::entropy_runtime::{self, EntropyRuntimeStatus};
use superviser_core::hub::{SearchFormat, SearchHit};
use superviser_core::installed::{self, Source};
use superviser_core::mlx::{self, MlxRuntimeStatus};
use superviser_core::project::{
    Approvals, Folder, Project, ProjectDefaults, ProjectJudge, ProjectKind,
    SUGGESTED_ALLOWED_COMMANDS, SUGGESTED_HIDDEN_PATHS, SUGGESTED_PROGRAMS,
    SUGGESTED_PROTECTED_PATHS, TOOL_GROUPS,
};
use superviser_core::providers::{self, AuthState as ProviderAuthState, ProviderProbe, SubscriptionProvider};
use superviser_core::sandbox::{self, Isolation, Network, seatbelt};
use superviser_core::basalt::BasaltRuntimeStatus;
use superviser_core::moeshift::{self, MoeshiftRuntimeStatus};
use superviser_core::splash::SplashRuntimeStatus;
use superviser_core::{opencode, runtime, secrets, updates};
use superviser_guard::Verdict;

use crate::backend::{Backend, MutexExt};
use crate::download_meter::DownloadMeter;
use crate::theme::{gib, palette, whole_gib};
use crate::windows::{
    AppGlobals, choose_file, choose_folder, choose_save_path, close_settings_overlay, open_chat,
    open_chat_subscription, open_folder_in_file_manager, open_logs_folder, open_server_connect,
    open_settings, open_setup,
};
use crate::{
    Dismiss, FocusSearch, NextTab, PrevTab, SelectTab1, SelectTab2, SelectTab3, SelectTab4,
    SelectTab5, SelectTab6, SelectTab7, SelectTab8, SelectTab9, ToggleShortcutsHelp,
};

/// Which top-level full-window view is hosting [`SettingsWindow`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsSurface {
    /// Server operational tabs (`Status` | `Connect`).
    Server,
    /// Unified configuration tabs shared by Chat and Server (`Models` | `Projects` | `Knowledge` | `Safety`).
    Settings,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsTab {
    Status,
    General,
    Models,
    Projects,
    Mcp,
    Machines,
    Knowledge,
    Memory,
    Speech,
    Safety,
    Logs,
    About,
    Connect,
}

impl SettingsTab {
    pub fn surface(self) -> SettingsSurface {
        match self {
            Self::Status | Self::Connect => SettingsSurface::Server,
            Self::General
            | Self::Models
            | Self::Projects
            | Self::Mcp
            | Self::Machines
            | Self::Knowledge
            | Self::Memory
            | Self::Speech
            | Self::Safety
            | Self::Logs
            | Self::About => SettingsSurface::Settings,
        }
    }

    pub fn for_surface(surface: SettingsSurface) -> &'static [Self] {
        match surface {
            SettingsSurface::Server => &[Self::Status, Self::Connect],
            SettingsSurface::Settings => &[
                Self::General,
                Self::Models,
                Self::Projects,
                Self::Safety,
                Self::Knowledge,
                Self::Memory,
                Self::Speech,
                Self::Mcp,
                Self::Machines,
                Self::Logs,
                Self::About,
            ],
        }
    }

    /// The sidebar's groups, in order: what most people need first, then the extras that give
    /// the agent more to work with, then help. The first group has no heading.
    pub fn nav_groups() -> &'static [(Option<&'static str>, &'static [Self])] {
        &[
            (None, &[Self::General, Self::Models, Self::Projects, Self::Safety]),
            (
                Some("Agent extras"),
                &[Self::Knowledge, Self::Memory, Self::Speech, Self::Mcp],
            ),
            (Some("Network"), &[Self::Machines]),
            (Some("Help"), &[Self::Logs, Self::About]),
        ]
    }

    pub fn icon(self) -> IconName {
        match self {
            Self::Status => IconName::Activity,
            Self::General => IconName::Settings2,
            Self::Models => IconName::Box,
            Self::Projects => IconName::FolderOpen,
            Self::Mcp => IconName::Plug,
            Self::Machines => IconName::Monitor,
            Self::Knowledge => IconName::BookOpen,
            Self::Memory => IconName::Brain,
            Self::Speech => IconName::Mic,
            Self::Safety => IconName::ShieldCheck,
            Self::Logs => IconName::ScrollText,
            Self::About => IconName::Info,
            Self::Connect => IconName::Cable,
        }
    }

    /// What the page is for, shown as the sidebar item's tooltip.
    pub fn summary(self) -> &'static str {
        match self {
            Self::Status => "Server and guard status",
            Self::General => "Appearance, notifications and startup",
            Self::Models => "Download, load and pick the AI models the agent uses",
            Self::Projects => "Project folders and what the agent may do in them",
            Self::Mcp => "Connect extra tools through MCP servers",
            Self::Machines => "Pair your other machines and use their models",
            Self::Knowledge => "Offline docs, skills and live data the agent can look up",
            Self::Memory => "Notes the agent remembers between chats",
            Self::Speech => "Dictation, read-aloud and voice chat",
            Self::Safety => "The guard that checks every tool call, and its log",
            Self::Logs => "App and model server logs for troubleshooting",
            Self::About => "Version, updates and this machine",
            Self::Connect => "Connect external harnesses to the guarded API",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Status => "Status",
            Self::General => "General",
            Self::Models => "Models",
            Self::Projects => "Projects",
            Self::Mcp => "MCP tools",
            Self::Machines => "Machines",
            Self::Knowledge => "Knowledge",
            Self::Memory => "Memory",
            Self::Speech => "Speech",
            Self::Safety => "Safety",
            Self::Logs => "Logs",
            Self::About => "About",
            Self::Connect => "Connect",
        }
    }

    pub fn coerce_for_surface(self, surface: SettingsSurface) -> Self {
        let tabs = Self::for_surface(surface);
        if tabs.contains(&self) {
            self
        } else {
            match surface {
                SettingsSurface::Server => Self::Status,
                SettingsSurface::Settings => Self::Models,
            }
        }
    }
}

struct PendingLoad {
    model_id: String,
    model_name: String,
    unload_ids: Vec<String>,
    unload_names: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProjectEditorTab {
    Folders,
    Capabilities,
    Memory,
    Safety,
}

impl ProjectEditorTab {
    pub(super) const ALL: &'static [Self] = &[
        Self::Folders,
        Self::Capabilities,
        Self::Memory,
        Self::Safety,
    ];

    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Folders => "Folders",
            Self::Capabilities => "Capabilities",
            Self::Memory => "Memory",
            Self::Safety => "Safety",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ProjectsSelection {
    AllProjects,
    NewProject,
    Project(String),
}

pub(super) struct ProjectEditor {
    pub(super) project: Project,
    pub(super) original: Project,
    pub(super) tab: ProjectEditorTab,
    pub(super) scroll_handle: ScrollHandle,
    pub(super) show_common_dirs_detail: bool,
    pub(super) name_input: Entity<InputState>,
    pub(super) hosts_input: Entity<InputState>,
    pub(super) allowed_commands_input: Entity<InputState>,
    pub(super) programs_input: Entity<InputState>,
    pub(super) hidden_paths_input: Entity<InputState>,
    pub(super) write_protected_paths_input: Entity<InputState>,
    pub(super) done_check_input: Entity<InputState>,
    pub(super) worktree_setup_input: Entity<InputState>,
    pub(super) gh_account_input: Entity<InputState>,
    pub(super) script_name_input: Entity<InputState>,
    pub(super) script_cmd_input: Entity<InputState>,
    pub(super) script_kind: superviser_core::project::ProjectScriptKind,
    pub(super) detected_check_cmd: Option<String>,
    pub(super) custom_prompt_input: Entity<TextareaState>,
    pub(super) memory_notes: Vec<String>,
    pub(super) memory_raw: String,
    pub(super) memory_raw_mode: bool,
    pub(super) memory_add_input: Entity<InputState>,
    pub(super) memory_edit_index: Option<usize>,
    pub(super) memory_edit_input: Entity<InputState>,
    pub(super) memory_raw_input: Entity<TextareaState>,
    pub(super) confirm_clear_memory: bool,
    /// Cached per-project isolation probe (computed off the UI thread).
    pub(super) isolation_choices: Vec<sandbox::Choice>,
    /// Cached OpenCode MCP server names (read off the UI thread).
    pub(super) mcp_servers: Vec<String>,
    pub(super) _subs: Vec<Subscription>,
}

impl ProjectEditor {
    pub(super) fn is_project_fields_dirty(&self, cx: &App) -> bool {
        self.project.folders != self.original.folders
            || self.project.isolation != self.original.isolation
            || self.project.network != self.original.network
            || self.project.tools_off != self.original.tools_off
            || self.project.allow_common_dirs != self.original.allow_common_dirs
            || self.project.judge != self.original.judge
            || self.project.mcp_off != self.original.mcp_off
            || self.project.approvals != self.original.approvals
            || self.project.include_global_memory != self.original.include_global_memory
            || self.project.scripts != self.original.scripts
            || self.name_input.read(cx).value().trim() != self.original.name.trim()
            || split_tokens(&self.hosts_input.read(cx).value())
                != split_tokens(&self.original.allowed_hosts.join(", "))
            || split_comma_list(&self.allowed_commands_input.read(cx).value())
                != split_comma_list(&self.original.allowed_commands.join(", "))
            || split_tokens(&self.programs_input.read(cx).value())
                != split_tokens(&self.original.blocked_programs.join(", "))
            || split_comma_list(&self.hidden_paths_input.read(cx).value())
                != split_comma_list(&self.original.hidden_paths.join(", "))
            || split_comma_list(&self.write_protected_paths_input.read(cx).value())
                != split_comma_list(&self.original.write_protected_paths.join(", "))
            || self.done_check_input.read(cx).value().trim()
                != self.original.done_check_command.trim()
            || self.worktree_setup_input.read(cx).value().trim()
                != self.original.worktree_setup_command.trim()
            || self.gh_account_input.read(cx).value().trim()
                != self.original.gh_account.trim()
            || self.custom_prompt_input.read(cx).value().trim()
                != self.original.custom_system_prompt.trim()
    }

    pub(super) fn is_memory_raw_dirty(&self, cx: &App) -> bool {
        self.memory_raw_mode
            && self.memory_raw_input.read(cx).value().trim() != self.memory_raw.trim()
    }

    pub(super) fn is_dirty(&self, cx: &App) -> bool {
        self.is_project_fields_dirty(cx) || self.is_memory_raw_dirty(cx)
    }
}

/// Cached Connect-tab environment & keychain state so `render()` never spawns
/// subprocesses or hits macOS Keychain on every frame.
#[derive(Clone)]
struct ConnectInfo {
    llama_ver: String,
    api_key: String,
    hf_token_source: Option<secrets::HfTokenSource>,
    hf_keychain_token_set: bool,
    hf_auth_checked: bool,
    harnesses: Vec<(sandbox::ExternalHarness, bool)>,
    configured_harnesses: HashSet<AutoSetupHarness>,
}

impl Default for ConnectInfo {
    fn default() -> Self {
        Self {
            llama_ver: "Checking llama-server…".into(),
            api_key: "(loading…)".into(),
            hf_token_source: None,
            hf_keychain_token_set: false,
            hf_auth_checked: false,
            harnesses: sandbox::ExternalHarness::ALL
                .iter()
                .map(|&h| (h, h == sandbox::ExternalHarness::Shell))
                .collect(),
            configured_harnesses: HashSet::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SafetyFilter {
    All,
    Blocked,
    Warn,
    Passed,
}

impl SafetyFilter {
    fn matches(self, v: Verdict) -> bool {
        match self {
            Self::All => true,
            Self::Blocked => matches!(v, Verdict::Blocked | Verdict::Flagged),
            Self::Warn => matches!(v, Verdict::Suspicious),
            Self::Passed => matches!(v, Verdict::Passed),
        }
    }
}

fn format_event_time(epoch_secs: f64) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64());
    format_event_time_at(epoch_secs, now)
}

fn format_event_time_at(epoch_secs: f64, now_secs: f64) -> String {
    let diff = (now_secs - epoch_secs).max(0.0) as u64;
    if diff < 5 {
        "just now".into()
    } else if diff < 60 {
        format!("{diff}s ago")
    } else if diff < 3600 {
        format!("{}m ago", diff / 60)
    } else if diff < 86_400 {
        format!("{}h ago", diff / 3600)
    } else {
        format!("{}d ago", diff / 86_400)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ModelsView {
    Available,
    Discover,
    Cloud,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SpeechView {
    Available,
    Discover,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum AvailableSelection {
    Local(String),
    Cloud(SubscriptionProvider),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum DiscoverSelection {
    Catalog(String),
    HuggingFace(String),
}

pub struct SettingsWindow {
    backend: Arc<Backend>,
    focus_handle: FocusHandle,
    scroll_handle: ScrollHandle,
    surface: SettingsSurface,
    active_tab: SettingsTab,
    last_server_tab: SettingsTab,
    last_settings_tab: SettingsTab,
    models_view: ModelsView,
    models_selected_available: Option<AvailableSelection>,
    models_selected_discover: Option<DiscoverSelection>,
    models_selected_cloud: Option<SubscriptionProvider>,
    models_show_engine: bool,
    models_list_scroll: ScrollHandle,
    models_detail_scroll: ScrollHandle,
    search_input: Entity<InputState>,
    hf_token_input: Entity<InputState>,
    safety_search_input: Entity<InputState>,
    safety_verdict_filter: SafetyFilter,
    expanded_guard_call: Option<(Option<u64>, u64)>,
    searching: bool,
    search_gen: u64,
    search_format: SearchFormat,
    search_results: Vec<SearchHit>,
    search_error: Option<String>,
    last_hf_query: Option<String>,
    installing_mlx: bool,
    mlx_status: MlxRuntimeStatus,
    splash_status: SplashRuntimeStatus,
    moeshift_status: MoeshiftRuntimeStatus,
    basalt_status: BasaltRuntimeStatus,
    entropy_status: EntropyRuntimeStatus,
    selected_group_variants: HashMap<String, ModelFormat>,
    llama_info: Option<runtime::LlamaRuntimeInfo>,
    update_state: updates::RuntimeUpdateState,
    checking_updates: bool,
    conv_summary: superviser_core::conversations::Summary,
    last_progress_notify: Instant,
    progress_notify_pending: bool,
    initial_probes_started: bool,
    checking_hf: HashSet<String>,
    checked_hf: HashMap<String, Result<(CatalogModel, Option<Fit>), String>>,
    loading_addons: HashSet<String>,
    setting_up_moeshift: HashSet<String>,
    fetched_addons: HashMap<String, Result<superviser_backend::CompanionAddons, String>>,
    installed_companions: HashMap<String, InstalledCompanions>,
    downloads: HashMap<String, (DownloadEvent, DownloadMeter)>,
    cancelling_downloads: HashSet<String>,
    /// Downloads asked to pause whose paused event hasn't arrived yet.
    pausing_downloads: HashSet<String>,
    pending_load: Option<PendingLoad>,
    confirm_delete_model: Option<String>,
    deleting_models: HashSet<String>,
    confirm_remove_addon: Option<String>,
    confirm_delete_project: Option<String>,
    deleting_project: Option<String>,
    confirm_update_all_projects: bool,
    applying_project_defaults: bool,
    linux_vm_unavailable: Option<String>,
    new_project_name_input: Entity<InputState>,
    new_project_kind: ProjectKind,
    show_all_speech_languages: bool,
    speech_view: SpeechView,
    speech_runner_filter: superviser_speech::SpeechRunner,
    speech_family_selection: HashMap<String, String>,
    speech_input_devices: Vec<superviser_speech::InputDeviceInfo>,
    speech_devices_loaded: bool,
    speech_rescanning: bool,
    speech_whisper_server_available: bool,
    speech_refresh_gen: u64,
    confirm_delete_speech_model: Option<String>,
    deleting_speech_models: HashSet<String>,
    speech_vocab_scope: superviser_backend::VocabularyScope,
    speech_vocab_input: Entity<InputState>,
    confirm_clear_speech_vocab: bool,
    speech_vocab_busy: bool,
    pending_core_folder_warning: Option<(std::path::PathBuf, String)>,
    pending_related_core_folder_warning: Option<(std::path::PathBuf, String)>,
    _new_project_name_sub: Subscription,
    confirm_clear_convs: bool,
    confirm_regen_key: bool,
    confirm_stop_server: bool,
    confirm_quit_app: bool,
    judge_saving: bool,
    confirm_clear_guard_feed: bool,
    confirm_reset_stats: bool,
    server_transitioning: bool,
    launch_at_login: bool,
    launch_at_login_saving: bool,
    /// General → "More appearance options" is unfolded.
    general_more_appearance_open: bool,
    /// General → Storage: chat storage size and "Clean up now" progress.
    storage: storage_section::StorageState,
    /// Safety → "Advanced: external harnesses" is unfolded.
    safety_advanced_open: bool,
    /// Models → Engine & roles → "Advanced" is unfolded.
    engine_advanced_open: bool,
    /// Speech → "Advanced: transcription & meetings" is unfolded.
    speech_advanced_open: bool,
    /// Knowledge catalog sections (by heading) showing every archive, not only the featured ones.
    knowledge_expanded_sections: HashSet<&'static str>,
    save_convs_saving: bool,
    projects_selection: ProjectsSelection,
    all_projects_draft: ProjectDefaults,
    projects_list_scroll: ScrollHandle,
    projects_detail_scroll: ScrollHandle,
    editing_project: Option<ProjectEditor>,
    last_esc_discard_project: Option<std::time::Instant>,
    connect_info: ConnectInfo,
    provider_probes: HashMap<SubscriptionProvider, ProviderProbe>,
    provider_models: HashMap<SubscriptionProvider, Vec<superviser_backend::AcpModelOption>>,
    providers_checking: HashSet<SubscriptionProvider>,
    connect_project: Option<String>,
    expanded_guide: Option<&'static str>,
    setting_up_harness: Option<AutoSetupHarness>,
    testing_connection: bool,
    connection_probe: Option<Result<GuardProbeResult, String>>,
    show_request_log: bool,
    show_all_requests: bool,
    usage_period: superviser_backend::UsagePeriod,
    live_stats_ticker: bool,
    local_storage_gen: u64,
    companions_gen: u64,
    connect_info_gen: u64,
    hf_auth_gen: u64,
    notice: Option<(String, bool)>, // (message, is_error)
    notice_gen: u64,
    rescanning: bool,
    reveal_key: bool,
    copied_field: Option<String>,
    copied_field_gen: u64,
    show_shortcuts_help: bool,
    show_memory_reserve_popover: bool,
    live_free_memory_bytes: Option<u64>,
    global_prompt_input: Entity<TextareaState>,
    global_script_name_input: Entity<InputState>,
    global_script_cmd_input: Entity<InputState>,
    global_script_kind: superviser_core::project::ProjectScriptKind,
    worktree_summary: Option<superviser_backend::WorktreeStorageSummary>,
    worktree_summary_loading: bool,
    worktree_cleanup_running: bool,
    worktree_cleanup_notice: Option<String>,
    t3_import_preview: Option<superviser_backend::T3ImportPreview>,
    t3_import_options: superviser_backend::T3ImportOptions,
    t3_import_busy: bool,
    t3_import_notice: Option<(String, bool)>,
    knowledge_search_input: Entity<InputState>,
    weather_location_input: Entity<InputState>,
    custom_feed_name_input: Entity<InputState>,
    custom_feed_url_input: Entity<InputState>,
    knowledge_searching: bool,
    knowledge_search_gen: u64,
    knowledge_search_results: Vec<superviser_core::knowledge::RemoteLibrary>,
    knowledge_search_error: Option<String>,
    last_knowledge_query: Option<String>,
    knowledge_checking_updates: bool,
    knowledge_auto_checked: bool,
    confirm_delete_knowledge: Option<String>,
    confirm_delete_pack: Option<String>,
    confirm_remove_feed: Option<String>,
    confirm_remove_mcp: Option<String>,
    confirm_clean_old_knowledge: Option<String>,
    confirm_delete_knowledge_snapshot: Option<(String, String)>,
    pending_knowledge_swap: Option<knowledge_tab::PendingDeleteFirstUpdate>,
    kiwix_info: Option<superviser_core::knowledge::KiwixRuntimeInfo>,
    kiwix_probed: bool,
    kiwix_installing: bool,
    kiwix_install_error: Option<String>,
    knowledge_sub_tab: knowledge_tab::KnowledgeSubTab,
    global_skills: Vec<superviser_backend::skills::Skill>,
    global_skills_loaded: bool,
    skill_editor_open: bool,
    skill_editor_editing_original: Option<superviser_backend::skills::Skill>,
    skill_name_input: Entity<InputState>,
    skill_desc_input: Entity<InputState>,
    skill_instructions_input: Entity<TextareaState>,
    skill_drafting: bool,
    skill_draft_gen: u64,
    confirm_delete_global_skill: Option<String>,
    skill_import_repo_input: Entity<InputState>,
    skill_import_overwrite: bool,
    skill_importing: bool,
    curated_skill_selection: HashMap<&'static str, HashSet<String>>,
    global_memory_notes: Vec<String>,
    global_memory_raw: String,
    global_memory_loaded: bool,
    global_memory_raw_mode: bool,
    global_memory_add_input: Entity<InputState>,
    global_memory_edit_index: Option<usize>,
    global_memory_edit_input: Entity<InputState>,
    global_memory_raw_input: Entity<TextareaState>,
    confirm_clear_global_memory: bool,
    global_mcp_servers: Vec<superviser_backend::GlobalMcpServerEntry>,
    global_mcp_loaded: bool,
    mcp_add_is_http: bool,
    mcp_add_name_input: Entity<InputState>,
    mcp_add_cmd_input: Entity<InputState>,
    mcp_add_args_input: Entity<InputState>,
    mcp_add_url_input: Entity<InputState>,
    machines_name_input: Entity<InputState>,
    machines_port_input: Entity<InputState>,
    machines_address_input: Entity<InputState>,
    machines_code_input: Entity<InputState>,
    machines_pair_target: Option<machines_tab::PairTarget>,
    machines_pairing_busy: bool,
    machines_pair_models: bool,
    machines_pair_tasks: bool,
    machines_pair_updates: bool,
    machines_updating: bool,
    confirm_forget_machine: Option<String>,
    logs_files: Vec<logs_tab::LogFileEntry>,
    logs_selected: Option<std::path::PathBuf>,
    logs_view: Option<logs_tab::LogFileView>,
    logs_loading: bool,
    logs_loaded: bool,
    logs_refresh_gen: u64,
    logs_search_input: Entity<InputState>,
    /// The sidebar's settings search box, and the highlighted result.
    nav_search_input: Entity<InputState>,
    nav_search_ix: usize,
    logs_list_scroll: ScrollHandle,
    logs_detail_scroll: ScrollHandle,
    about_runtimes: about_tab::AboutRuntimeProbe,
    about_probing: bool,
    /// The About tab's "Copy version" button shows a check for a moment.
    about_version_copied: bool,
    about_probed: bool,
    about_probe_gen: u64,
    about_applying_update: bool,
    _subscriptions: Vec<Subscription>,
}

impl Focusable for SettingsWindow {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl SettingsWindow {
    pub fn new(
        backend: Arc<Backend>,
        initial_surface: SettingsSurface,
        initial_tab: SettingsTab,
        eager_init: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus_handle = cx.focus_handle();
        focus_handle.focus(window, cx);
        let search_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Filter models…")
        });
        let hf_token_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("hf_… (stored in macOS Keychain)")
                .masked(true)
        });
        let safety_search_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Filter by tool, command, reason, or project…")
        });
        let knowledge_search_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("e.g. wikipedia, mdn, python, archlinux…")
        });
        let saved_weather_loc = backend.app.feeds.settings().default_location;
        let weather_location_input = cx.new(|cx| {
            let mut st = InputState::new(window, cx).placeholder("Default city (e.g. Oslo, London, Tokyo)");
            if !saved_weather_loc.is_empty() {
                st.set_value(saved_weather_loc, window, cx);
            }
            st
        });
        let custom_feed_name_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Feed name (e.g. My Blog)")
        });
        let custom_feed_url_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("https://example.org/rss.xml")
        });
        let speech_vocab_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Add terms (comma-separated, e.g. PR, Git, SwiftUI)…")
        });
        let logs_search_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Filter log lines…")
        });

        let sub = cx.subscribe_in(
            &search_input,
            window,
            |this, _, event: &InputEvent, _window, cx| match event {
                InputEvent::Change => {
                    cx.notify();
                }
                InputEvent::PressEnter { .. }
                    if this.active_tab == SettingsTab::Models
                        && this.models_view == ModelsView::Discover =>
                {
                    this.models_show_engine = false;
                    this.run_hf_search(cx);
                }
                _ => {}
            },
        );
        let hf_sub = cx.subscribe_in(
            &hf_token_input,
            window,
            |this, _, event: &InputEvent, window, cx| match event {
                InputEvent::Change => {
                    cx.notify();
                }
                InputEvent::PressEnter { .. } => {
                    this.save_hf_token(window, cx);
                }
                _ => {}
            },
        );
        let safety_sub = cx.subscribe_in(
            &safety_search_input,
            window,
            |_this, _, event: &InputEvent, _window, cx| {
                if matches!(event, InputEvent::Change) {
                    cx.notify();
                }
            },
        );
        let nav_search_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Search settings…")
        });
        let nav_search_sub = cx.subscribe_in(
            &nav_search_input,
            window,
            |this, _, event: &InputEvent, window, cx| match event {
                InputEvent::Change => {
                    this.nav_search_ix = 0;
                    cx.notify();
                }
                InputEvent::PressEnter { .. } => {
                    let results = this.nav_search_results(cx);
                    if let Some(item) = results.get(this.nav_search_ix).or(results.first()) {
                        this.open_search_result(**item, window, cx);
                    }
                }
                _ => {}
            },
        );
        let logs_search_sub = cx.subscribe_in(
            &logs_search_input,
            window,
            |_this, _, event: &InputEvent, _window, cx| {
                if matches!(event, InputEvent::Change) {
                    cx.notify();
                }
            },
        );
        let knowledge_sub = cx.subscribe_in(
            &knowledge_search_input,
            window,
            |this, _, event: &InputEvent, _window, cx| match event {
                InputEvent::Change => {
                    cx.notify();
                }
                InputEvent::PressEnter { .. } => {
                    this.run_knowledge_search(cx);
                }
                _ => {}
            },
        );
        let weather_loc_sub = cx.subscribe_in(
            &weather_location_input,
            window,
            |this, _, event: &InputEvent, window, cx| match event {
                InputEvent::Change => cx.notify(),
                InputEvent::PressEnter { .. } => this.save_weather_location(window, cx),
                _ => {}
            },
        );
        let custom_feed_name_sub = cx.subscribe_in(
            &custom_feed_name_input,
            window,
            |_this, _, event: &InputEvent, _window, cx| {
                if matches!(event, InputEvent::Change) {
                    cx.notify();
                }
            },
        );
        let custom_feed_url_sub = cx.subscribe_in(
            &custom_feed_url_input,
            window,
            |this, _, event: &InputEvent, window, cx| match event {
                InputEvent::Change => cx.notify(),
                InputEvent::PressEnter { .. } => this.add_custom_rss_feed(window, cx),
                _ => {}
            },
        );
        let speech_vocab_sub = cx.subscribe_in(
            &speech_vocab_input,
            window,
            |this, _, event: &InputEvent, window, cx| match event {
                InputEvent::Change => {
                    cx.notify();
                }
                InputEvent::PressEnter { .. } => {
                    this.add_speech_vocab_from_input(window, cx);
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
                    cx.notify();
                }
                InputEvent::PressEnter { .. } => {
                    this.create_developer_project_in_settings(window, cx);
                }
                _ => {}
            },
        );

        let initial_global_prompt = backend.app.custom_system_prompt();
        let global_prompt_input = cx.new(|cx| {
            let mut s = TextareaState::new(window, cx)
                .placeholder("")
                .rows(3)
                .auto_grow(3, 8);
            s.set_value(initial_global_prompt, window, cx);
            s
        });
        let global_prompt_sub = cx.subscribe_in(
            &global_prompt_input,
            window,
            |_this, _, event: &InputEvent, _window, cx| {
                if matches!(event, InputEvent::Change) {
                    cx.notify();
                }
            },
        );

        let global_script_name_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Label (e.g. Git status)")
        });
        let global_script_cmd_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Shell command (e.g. git status -sb)")
        });
        let global_script_name_sub = cx.subscribe_in(
            &global_script_name_input,
            window,
            |_this, _, event: &InputEvent, _window, cx| {
                if matches!(event, InputEvent::Change) {
                    cx.notify();
                }
            },
        );
        let global_script_cmd_sub = cx.subscribe_in(
            &global_script_cmd_input,
            window,
            |this, _, event: &InputEvent, window, cx| match event {
                InputEvent::Change => cx.notify(),
                InputEvent::PressEnter { .. } => this.add_global_script(window, cx),
                _ => {}
            },
        );

        let skill_name_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("e.g. code-review or release-checklist")
        });
        let skill_desc_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Short description shown in the / menu and matched automatically")
        });
        let skill_instructions_input = cx.new(|cx| {
            TextareaState::new(window, cx)
                .placeholder("Step-by-step Markdown instructions saved as SKILL.md…")
                .rows(6)
                .auto_grow(6, 16)
        });
        let skill_import_repo_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("GitHub owner/repo or URL (e.g. t3dotgg/tstack)")
        });
        let global_memory_add_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Add a personal fact or preference (Enter to save)…")
        });
        let global_memory_edit_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("Edit memory note…"));
        let global_memory_raw_input = cx.new(|cx| {
            TextareaState::new(window, cx)
                .placeholder("# Global Memory\n\n- Prefer concise answers…")
                .rows(8)
                .auto_grow(8, 20)
        });

        let skill_name_sub = cx.subscribe_in(
            &skill_name_input,
            window,
            |_this, _, event: &InputEvent, _window, cx| {
                if matches!(event, InputEvent::Change) {
                    cx.notify();
                }
            },
        );
        let skill_desc_sub = cx.subscribe_in(
            &skill_desc_input,
            window,
            |_this, _, event: &InputEvent, _window, cx| {
                if matches!(event, InputEvent::Change) {
                    cx.notify();
                }
            },
        );
        let skill_instructions_sub = cx.subscribe_in(
            &skill_instructions_input,
            window,
            |_this, _, event: &InputEvent, _window, cx| {
                if matches!(event, InputEvent::Change) {
                    cx.notify();
                }
            },
        );
        let skill_import_repo_sub = cx.subscribe_in(
            &skill_import_repo_input,
            window,
            |this, _, event: &InputEvent, _window, cx| match event {
                InputEvent::Change => cx.notify(),
                InputEvent::PressEnter { .. } => {
                    let repo = this
                        .skill_import_repo_input
                        .read(cx)
                        .value()
                        .trim()
                        .to_string();
                    if !repo.is_empty() {
                        let overwrite = this.skill_import_overwrite;
                        this.install_skills_from_github_async(repo, None, overwrite, cx);
                    }
                }
                _ => {}
            },
        );
        let global_memory_add_sub = cx.subscribe_in(
            &global_memory_add_input,
            window,
            |this, _, event: &InputEvent, window, cx| match event {
                InputEvent::Change => cx.notify(),
                InputEvent::PressEnter { .. } => {
                    this.add_global_memory_from_input(window, cx);
                }
                _ => {}
            },
        );
        let global_memory_edit_sub = cx.subscribe_in(
            &global_memory_edit_input,
            window,
            |this, _, event: &InputEvent, window, cx| match event {
                InputEvent::Change => cx.notify(),
                InputEvent::PressEnter { .. } => {
                    this.save_global_memory_edit(window, cx);
                }
                _ => {}
            },
        );
        let global_memory_raw_sub = cx.subscribe_in(
            &global_memory_raw_input,
            window,
            |_this, _, event: &InputEvent, _window, cx| {
                if matches!(event, InputEvent::Change) {
                    cx.notify();
                }
            },
        );
        let mcp_add_name_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("e.g. github, filesystem, linear"));
        let mcp_add_cmd_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("e.g. npx or uvx"));
        let mcp_add_args_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("e.g. -y @modelcontextprotocol/server-github")
        });
        let mcp_add_url_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("https://mcp.example.com/mcp"));
        let peer_settings = backend.app.settings.lock_or_recover().peers.clone();
        let machines_name_input = cx.new(|cx| {
            let mut s = InputState::new(window, cx).placeholder(superviser_core::hardware::local_host_name());
            s.set_value(peer_settings.name.clone(), window, cx);
            s
        });
        let machines_port_input = cx.new(|cx| {
            let mut s = InputState::new(window, cx).placeholder("47821");
            s.set_value(peer_settings.port.to_string(), window, cx);
            s
        });
        let machines_address_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("big-box.local or 192.168.1.20"));
        let machines_code_input = cx.new(|cx| InputState::new(window, cx).placeholder("1234 5678"));
        let mcp_name_sub = cx.subscribe_in(
            &mcp_add_name_input,
            window,
            |this, _, event: &InputEvent, window, cx| match event {
                InputEvent::Change => cx.notify(),
                InputEvent::PressEnter { .. } => this.add_global_mcp_server_from_form(window, cx),
                _ => {}
            },
        );
        let mcp_cmd_sub = cx.subscribe_in(
            &mcp_add_cmd_input,
            window,
            |this, _, event: &InputEvent, window, cx| match event {
                InputEvent::Change => cx.notify(),
                InputEvent::PressEnter { .. } => this.add_global_mcp_server_from_form(window, cx),
                _ => {}
            },
        );
        let mcp_args_sub = cx.subscribe_in(
            &mcp_add_args_input,
            window,
            |this, _, event: &InputEvent, window, cx| match event {
                InputEvent::Change => cx.notify(),
                InputEvent::PressEnter { .. } => this.add_global_mcp_server_from_form(window, cx),
                _ => {}
            },
        );
        let mcp_url_sub = cx.subscribe_in(
            &mcp_add_url_input,
            window,
            |this, _, event: &InputEvent, window, cx| match event {
                InputEvent::Change => cx.notify(),
                InputEvent::PressEnter { .. } => this.add_global_mcp_server_from_form(window, cx),
                _ => {}
            },
        );

        let curated_skill_selection: HashMap<&'static str, HashSet<String>> =
            superviser_backend::skills::CURATED_SKILL_COLLECTIONS
                .iter()
                .map(|c| {
                    (
                        c.key,
                        c.skills.iter().map(|s| s.slug.to_string()).collect(),
                    )
                })
                .collect();

        let initial_launch_at_login = backend.app.settings.lock_or_recover().launch_at_login;
        let mut downloads = HashMap::new();
        for dl in backend.app.active_downloads() {
            let meter = DownloadMeter::new(dl.done);
            downloads.insert(dl.id.clone(), (dl, meter));
        }

        // Live updates from shared backend EventBus (filtered to exclude chat/ACP streaming).
        let mut rx = backend.app.bus.subscribe_filtered(
            superviser_backend::EventMask::DOWNLOAD
                | superviser_backend::EventMask::LOAD_PROGRESS
                | superviser_backend::EventMask::PROXY_STATS
                | superviser_backend::EventMask::MODE
                | superviser_backend::EventMask::STATUS
                | superviser_backend::EventMask::DISCOVERY
                | superviser_backend::EventMask::PROJECTS
                | superviser_backend::EventMask::GUARD
                | superviser_backend::EventMask::PROVIDERS
                | superviser_backend::EventMask::JUDGE
                | superviser_backend::EventMask::REASONING
                | superviser_backend::EventMask::KNOWLEDGE
                | superviser_backend::EventMask::SPEECH
                | superviser_backend::EventMask::APP_UPDATE
                | superviser_backend::EventMask::PEERS,
        );
        cx.spawn_in(window, async move |this, cx| {
            while let Some(event) = rx.recv().await {
                if this
                    .update_in(cx, |this, window, cx| match event.as_ref() {
                    AppEvent::Download(dl) => {
                        let dl = dl.clone();
                        let terminal = dl.finished || dl.error.is_some();
                        if dl.paused || terminal {
                            this.pausing_downloads.remove(&dl.id);
                        }
                        if terminal {
                            this.downloads.remove(&dl.id);
                            this.cancelling_downloads.remove(&dl.id);
                            this.cancelling_downloads
                                .retain(|id| this.downloads.contains_key(id));
                            if let Some(err) = dl.error {
                                this.set_notice(format!("{}: {err}", dl.name), true, cx);
                            } else {
                                this.set_notice(format!("Downloaded {}.", dl.name), false, cx);
                                this.refresh_installed_companions(cx);
                            }
                            this.last_progress_notify = Instant::now();
                            cx.notify();
                        } else {
                            let mut meter = this
                                .downloads
                                .remove(&dl.id)
                                .map(|(_, m)| m)
                                .unwrap_or_else(|| DownloadMeter::new(dl.done));
                            meter.record(dl.done);
                            this.downloads.insert(dl.id.clone(), (dl, meter));
                            this.schedule_progress_notify(cx);
                        }
                    }
                    AppEvent::LoadProgress { .. } => {
                        this.schedule_progress_notify(cx);
                    }
                    AppEvent::ProxyStats => {
                        this.ensure_live_stats_ticker(cx);
                        this.schedule_progress_notify(cx);
                    }
                    AppEvent::Mode(mode) => {
                        this.on_mode_changed(*mode, cx);
                    }
                    AppEvent::Status(_) | AppEvent::Discovery => {
                        if this.initial_probes_started {
                            this.refresh_local_storage_info(cx);
                            if this.connect_info.api_key.is_empty()
                                || this.connect_info.api_key.starts_with('(')
                            {
                                this.refresh_connect_info(cx);
                            }
                        }
                        cx.notify();
                    }
                    AppEvent::Projects => {
                        this.sync_projects_editor(window, cx);
                        if this.global_mcp_loaded {
                            this.refresh_global_mcp_servers(cx);
                        }
                        cx.notify();
                    }
                    AppEvent::GuardCall(_)
                    | AppEvent::Providers
                    | AppEvent::Judge
                    | AppEvent::Reasoning
                    | AppEvent::Knowledge
                    | AppEvent::Speech
                    | AppEvent::AppUpdate => {
                        cx.notify();
                    }
                    AppEvent::Acp(_)
                    | AppEvent::Chat(_)
                    | AppEvent::Subagent(_)
                    | AppEvent::PrWatch(_)
                    | AppEvent::Docs
                    | AppEvent::ProjectApp(_)
                    | AppEvent::Thread(_)
                    | AppEvent::VoiceAssistant(_)
                    | AppEvent::LimitPause(_)
                    | AppEvent::Automations => {}
                    AppEvent::Peers => cx.notify(),
                })
                .is_err()
                {
                    break;
                }
            }
        })
        .detach();

        let initial_project_defaults = backend.app.project_defaults();
        let initial_projects_selection = backend
            .app
            .settings
            .lock_or_recover()
            .projects
            .first()
            .map(|p| ProjectsSelection::Project(p.id.clone()))
            .unwrap_or(ProjectsSelection::AllProjects);
        let initial_models_view = if backend.app.installed().is_empty()
            && backend.app.enabled_subscription_providers().is_empty()
        {
            ModelsView::Discover
        } else {
            ModelsView::Available
        };
        let active_tab = initial_tab.coerce_for_surface(initial_surface);
        let last_server_tab = match initial_surface {
            SettingsSurface::Server => active_tab,
            SettingsSurface::Settings => SettingsTab::Status,
        };
        let last_settings_tab = match initial_surface {
            SettingsSurface::Settings => active_tab,
            SettingsSurface::Server => SettingsTab::Models,
        };
        let mut this = Self {
            backend,
            focus_handle,
            scroll_handle: ScrollHandle::new(),
            surface: initial_surface,
            active_tab,
            last_server_tab,
            last_settings_tab,
            models_view: initial_models_view,
            models_selected_available: None,
            models_selected_discover: None,
            models_selected_cloud: None,
            models_show_engine: false,
            models_list_scroll: ScrollHandle::new(),
            models_detail_scroll: ScrollHandle::new(),
            search_input,
            hf_token_input,
            safety_search_input,
            safety_verdict_filter: SafetyFilter::All,
            expanded_guard_call: None,
            searching: false,
            search_gen: 0,
            search_format: SearchFormat::All,
            search_results: Vec::new(),
            search_error: None,
            last_hf_query: None,
            installing_mlx: false,
            mlx_status: if mlx::is_supported_platform() {
                MlxRuntimeStatus::NotInstalled { has_uv: false, has_python: false }
            } else {
                MlxRuntimeStatus::UnsupportedPlatform
            },
            splash_status: SplashRuntimeStatus::NotInstalled,
            moeshift_status: MoeshiftRuntimeStatus::NotInstalled,
            basalt_status: BasaltRuntimeStatus::NotInstalled,
            entropy_status: EntropyRuntimeStatus::Embedded {
                version: entropy_runtime::EMBEDDED_VERSION.to_string(),
            },
            selected_group_variants: HashMap::new(),
            llama_info: None,
            update_state: updates::RuntimeUpdateState::default(),
            checking_updates: false,
            conv_summary: superviser_core::conversations::Summary { count: 0, bytes: 0, limit: 0 },
            last_progress_notify: Instant::now(),
            progress_notify_pending: false,
            initial_probes_started: false,
            checking_hf: HashSet::new(),
            checked_hf: HashMap::new(),
            loading_addons: HashSet::new(),
            setting_up_moeshift: HashSet::new(),
            fetched_addons: HashMap::new(),
            installed_companions: HashMap::new(),
            downloads,
            cancelling_downloads: HashSet::new(),
            pausing_downloads: HashSet::new(),
            pending_load: None,
            confirm_delete_model: None,
            deleting_models: HashSet::new(),
            confirm_remove_addon: None,
            confirm_delete_project: None,
            deleting_project: None,
            confirm_update_all_projects: false,
            applying_project_defaults: false,
            linux_vm_unavailable: None,
            new_project_name_input,
            new_project_kind: ProjectKind::Develop,
            show_all_speech_languages: false,
            speech_view: SpeechView::Available,
            speech_runner_filter: superviser_speech::SpeechRunner::All,
            speech_family_selection: HashMap::new(),
            speech_input_devices: Vec::new(),
            speech_devices_loaded: false,
            speech_rescanning: false,
            speech_whisper_server_available: true,
            speech_refresh_gen: 0,
            confirm_delete_speech_model: None,
            deleting_speech_models: HashSet::new(),
            speech_vocab_scope: superviser_backend::VocabularyScope::Shared,
            speech_vocab_input,
            confirm_clear_speech_vocab: false,
            speech_vocab_busy: false,
            pending_core_folder_warning: None,
            pending_related_core_folder_warning: None,
            _new_project_name_sub: new_project_name_sub,
            confirm_clear_convs: false,
            confirm_regen_key: false,
            confirm_stop_server: false,
            confirm_quit_app: false,
            judge_saving: false,
            confirm_clear_guard_feed: false,
            confirm_reset_stats: false,
            server_transitioning: false,
            launch_at_login: initial_launch_at_login,
            launch_at_login_saving: false,
            general_more_appearance_open: false,
            storage: Default::default(),
            safety_advanced_open: false,
            speech_advanced_open: false,
            engine_advanced_open: false,
            knowledge_expanded_sections: HashSet::new(),
            save_convs_saving: false,
            projects_selection: initial_projects_selection,
            all_projects_draft: initial_project_defaults,
            projects_list_scroll: ScrollHandle::new(),
            projects_detail_scroll: ScrollHandle::new(),
            editing_project: None,
            last_esc_discard_project: None,
            connect_info: ConnectInfo::default(),
            provider_probes: SubscriptionProvider::ALL
                .iter()
                .map(|&p| (p, ProviderProbe::unknown(p)))
                .collect(),
            provider_models: HashMap::new(),
            providers_checking: HashSet::new(),
            connect_project: None,
            expanded_guide: None,
            setting_up_harness: None,
            testing_connection: false,
            connection_probe: None,
            show_request_log: true,
            show_all_requests: false,
            usage_period: superviser_backend::UsagePeriod::AllTime,
            live_stats_ticker: false,
            local_storage_gen: 0,
            companions_gen: 0,
            connect_info_gen: 0,
            hf_auth_gen: 0,
            notice: None,
            notice_gen: 0,
            rescanning: false,
            reveal_key: false,
            copied_field: None,
            copied_field_gen: 0,
            show_shortcuts_help: false,
            show_memory_reserve_popover: false,
            live_free_memory_bytes: None,
            global_prompt_input,
            global_script_name_input,
            global_script_cmd_input,
            global_script_kind: superviser_core::project::ProjectScriptKind::Custom,
            worktree_summary: None,
            worktree_summary_loading: false,
            worktree_cleanup_running: false,
            worktree_cleanup_notice: None,
            t3_import_preview: None,
            t3_import_options: superviser_backend::T3ImportOptions::default(),
            t3_import_busy: false,
            t3_import_notice: None,
            knowledge_search_input,
            weather_location_input,
            custom_feed_name_input,
            custom_feed_url_input,
            knowledge_searching: false,
            knowledge_search_gen: 0,
            knowledge_search_results: Vec::new(),
            knowledge_search_error: None,
            last_knowledge_query: None,
            knowledge_checking_updates: false,
            knowledge_auto_checked: false,
            confirm_delete_knowledge: None,
            confirm_delete_pack: None,
            confirm_remove_feed: None,
            confirm_remove_mcp: None,
            confirm_clean_old_knowledge: None,
            confirm_delete_knowledge_snapshot: None,
            pending_knowledge_swap: None,
            kiwix_info: None,
            kiwix_probed: false,
            kiwix_installing: false,
            kiwix_install_error: None,
            knowledge_sub_tab: knowledge_tab::KnowledgeSubTab::default(),
            global_skills: Vec::new(),
            global_skills_loaded: false,
            skill_editor_open: false,
            skill_editor_editing_original: None,
            skill_name_input,
            skill_desc_input,
            skill_instructions_input,
            skill_drafting: false,
            skill_draft_gen: 0,
            confirm_delete_global_skill: None,
            skill_import_repo_input,
            skill_import_overwrite: false,
            skill_importing: false,
            curated_skill_selection,
            global_memory_notes: Vec::new(),
            global_memory_raw: String::new(),
            global_memory_loaded: false,
            global_memory_raw_mode: false,
            global_memory_add_input,
            global_memory_edit_index: None,
            global_memory_edit_input,
            global_memory_raw_input,
            confirm_clear_global_memory: false,
            global_mcp_servers: Vec::new(),
            global_mcp_loaded: false,
            mcp_add_is_http: false,
            mcp_add_name_input,
            mcp_add_cmd_input,
            mcp_add_args_input,
            mcp_add_url_input,
            machines_name_input,
            machines_port_input,
            machines_address_input,
            machines_code_input,
            machines_pair_target: None,
            machines_pairing_busy: false,
            machines_pair_models: true,
            machines_pair_tasks: false,
            machines_pair_updates: false,
            machines_updating: false,
            confirm_forget_machine: None,
            logs_files: Vec::new(),
            logs_selected: None,
            logs_view: None,
            logs_loading: false,
            logs_loaded: false,
            logs_refresh_gen: 0,
            logs_search_input,
            nav_search_input,
            nav_search_ix: 0,
            logs_list_scroll: ScrollHandle::new(),
            logs_detail_scroll: ScrollHandle::new(),
            about_runtimes: about_tab::AboutRuntimeProbe::default(),
            about_probing: false,
            about_version_copied: false,
            about_probed: false,
            about_probe_gen: 0,
            about_applying_update: false,
            _subscriptions: vec![
                sub,
                hf_sub,
                safety_sub,
                logs_search_sub,
                nav_search_sub,
                knowledge_sub,
                weather_loc_sub,
                custom_feed_name_sub,
                custom_feed_url_sub,
                speech_vocab_sub,
                global_prompt_sub,
                global_script_name_sub,
                global_script_cmd_sub,
                skill_name_sub,
                skill_desc_sub,
                skill_instructions_sub,
                skill_import_repo_sub,
                global_memory_add_sub,
                global_memory_edit_sub,
                global_memory_raw_sub,
                mcp_name_sub,
                mcp_cmd_sub,
                mcp_args_sub,
                mcp_url_sub,
            ],
        };
        if eager_init {
            this.ensure_initialized(cx);
        }
        this.sync_projects_editor(window, cx);
        this
    }

    /// Synchronizes the split Projects master-detail selection and inline `editing_project`
    /// state with persisted projects (kept out of `Render::render` for render purity).
    pub(super) fn sync_projects_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.active_tab.coerce_for_surface(self.surface) != SettingsTab::Projects {
            return;
        }
        let projects = self.backend.app.settings.lock_or_recover().projects.clone();
        match &self.projects_selection {
            ProjectsSelection::Project(pid) => {
                if let Some(proj) = projects.iter().find(|pr| pr.id == *pid).cloned() {
                    let reload_tab = match self.editing_project.as_ref() {
                        None => Some(ProjectEditorTab::Folders),
                        Some(ed) if ed.project.id != proj.id => Some(ProjectEditorTab::Folders),
                        Some(ed) if ed.original != proj && !ed.is_dirty(cx) => Some(ed.tab),
                        _ => None,
                    };
                    if let Some(tab) = reload_tab {
                        self.start_editing_project(proj, tab, window, cx);
                    }
                } else if let Some(first) = projects.first().cloned() {
                    self.projects_selection = ProjectsSelection::Project(first.id.clone());
                    self.start_editing_project(first, ProjectEditorTab::Folders, window, cx);
                } else {
                    self.projects_selection = ProjectsSelection::NewProject;
                    self.editing_project = None;
                }
            }
            ProjectsSelection::AllProjects => {
                if projects.is_empty() {
                    self.projects_selection = ProjectsSelection::NewProject;
                    self.editing_project = None;
                }
            }
            ProjectsSelection::NewProject => {}
        }
    }

    /// Runs initial Connect, storage, subscription-provider, and knowledge probes once when
    /// Settings is first shown. Returns `true` on the first initialization call.
    pub fn ensure_initialized(&mut self, cx: &mut Context<Self>) -> bool {
        if self.initial_probes_started {
            return false;
        }
        self.initial_probes_started = true;
        self.refresh_connect_info(cx);
        self.refresh_local_storage_info(cx);
        self.refresh_subscription_providers(cx);
        self.ensure_live_stats_ticker(cx);
        if self.active_tab == SettingsTab::Speech && !self.speech_devices_loaded {
            self.refresh_speech_tab_data(false, cx);
        }
        if self.active_tab == SettingsTab::Logs && !self.logs_loaded {
            self.refresh_logs_tab(None, cx);
        }
        if self.active_tab == SettingsTab::About && !self.about_probed && !self.about_probing {
            self.refresh_about_probe(cx);
        }
        if !self.global_memory_loaded {
            self.refresh_global_memory(cx);
        }
        if !self.global_skills_loaded {
            self.refresh_global_skills(cx);
        }
        if !self.global_mcp_loaded {
            self.refresh_global_mcp_servers(cx);
        }
        if self.backend.app.knowledge.settings().auto_check_updates
            && (!self.backend.app.knowledge.libraries().is_empty()
                || !self.backend.app.knowledge.packs().is_empty())
        {
            self.knowledge_auto_checked = true;
            self.run_knowledge_update_check(true, cx);
        }
        true
    }

    /// Trailing-edge coalesced repaint for high-frequency `Download`/`LoadProgress`/`ProxyStats`
    /// events so fast (<100ms) request completions are never dropped.
    fn schedule_progress_notify(&mut self, cx: &mut Context<Self>) {
        if self.last_progress_notify.elapsed().as_millis() >= 100 {
            self.last_progress_notify = Instant::now();
            self.progress_notify_pending = false;
            cx.notify();
        } else if !self.progress_notify_pending {
            self.progress_notify_pending = true;
            let (tx, rx) = tokio::sync::oneshot::channel();
            self.backend.tokio.spawn(async move {
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                let _ = tx.send(());
            });
            cx.spawn(async move |this, cx| {
                if rx.await.is_ok() {
                    let _ = this.update(cx, |this, cx| {
                        this.last_progress_notify = Instant::now();
                        this.progress_notify_pending = false;
                        cx.notify();
                    });
                }
            })
            .detach();
        }
    }

    fn refresh_local_storage_info(&mut self, cx: &mut Context<Self>) {
        self.local_storage_gen = self.local_storage_gen.wrapping_add(1);
        let req_gen = self.local_storage_gen;
        let app = self.backend.app.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let res = tokio::task::spawn_blocking(move || {
                let companions: HashMap<String, InstalledCompanions> = app
                    .installed()
                    .iter()
                    .map(|m| (m.id.clone(), app.installed_companions(m)))
                    .collect();
                (
                    app.mlx_runtime_status(),
                    app.splash_runtime_status(),
                    app.moeshift_runtime_status(),
                    app.basalt_runtime_status(),
                    app.entropy_runtime_status(),
                    app.llama_runtime_info(),
                    app.runtime_update_state(),
                    app.conversations.summary(),
                    superviser_core::knowledge::resolve_kiwix_serve_with_paths(Some(&app.paths)),
                    companions,
                    app.launch_at_login_enabled(),
                    sandbox::backend(Isolation::LinuxVm).available().err(),
                )
            })
            .await;
            if let Ok(info) = res {
                let _ = tx.send(info);
            }
        });
        cx.spawn(async move |this, cx| {
            if let Ok((
                mlx_status,
                splash_status,
                moeshift_status,
                basalt_status,
                entropy_status,
                llama_info,
                update_state,
                conv_summary,
                kiwix_info,
                installed_companions,
                launch_at_login,
                linux_vm_unavailable,
            )) = rx.await
            {
                let _ = this.update(cx, |this, cx| {
                    // Discard stale completions from superseded refreshes.
                    if this.local_storage_gen != req_gen {
                        return;
                    }
                    this.mlx_status = mlx_status;
                    this.splash_status = splash_status;
                    this.moeshift_status = moeshift_status;
                    this.basalt_status = basalt_status;
                    this.entropy_status = entropy_status;
                    this.llama_info = llama_info;
                    this.update_state = update_state;
                    this.conv_summary = conv_summary;
                    this.kiwix_info = kiwix_info;
                    this.kiwix_probed = true;
                    this.installed_companions = installed_companions;
                    this.linux_vm_unavailable = linux_vm_unavailable;
                    if !this.launch_at_login_saving {
                        this.launch_at_login = launch_at_login;
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn refresh_installed_companions(&mut self, cx: &mut Context<Self>) {
        self.companions_gen = self.companions_gen.wrapping_add(1);
        let req_gen = self.companions_gen;
        let app = self.backend.app.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let res = tokio::task::spawn_blocking(move || {
                app.installed()
                    .iter()
                    .map(|m| (m.id.clone(), app.installed_companions(m)))
                    .collect::<HashMap<String, InstalledCompanions>>()
            })
            .await;
            if let Ok(companions) = res {
                let _ = tx.send(companions);
            }
        });
        cx.spawn(async move |this, cx| {
            if let Ok(installed_companions) = rx.await {
                let _ = this.update(cx, |this, cx| {
                    if this.companions_gen != req_gen {
                        return;
                    }
                    this.installed_companions = installed_companions;
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn refresh_connect_info(&mut self, cx: &mut Context<Self>) {
        self.connect_info_gen = self.connect_info_gen.wrapping_add(1);
        let req_gen = self.connect_info_gen;
        let auth_gen = self.hf_auth_gen;
        let paths = self.backend.app.paths.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let info = tokio::task::spawn_blocking(move || {
                let hf_token_source = secrets::hf_token_source();
                let hf_keychain_token_set =
                    hf_token_source == Some(secrets::HfTokenSource::Keychain);
                ConnectInfo {
                    llama_ver: runtime::resolve_llama_server(Some(&paths))
                        .map(|info| match info.version {
                            Some(v) => format!("llama-server {v} ({}) at {}", info.source, info.path.display()),
                            None => format!("llama-server ({}) at {}", info.source, info.path.display()),
                        })
                        .unwrap_or_else(|| "llama-server not found on PATH.".into()),
                    api_key: secrets::local_api_key(&paths)
                        .unwrap_or_else(|_| "(not generated yet)".into()),
                    hf_token_source,
                    hf_keychain_token_set,
                    hf_auth_checked: true,
                    harnesses: sandbox::ExternalHarness::ALL
                        .iter()
                        .map(|&h| (h, h.installed()))
                        .collect(),
                    configured_harnesses: AutoSetupHarness::ALL
                        .iter()
                        .copied()
                        .filter(|&h| connect::is_configured(h))
                        .collect(),
                }
            })
            .await;
            if let Ok(info) = info {
                let _ = tx.send(info);
            }
        });
        cx.spawn(async move |this, cx| {
            if let Ok(mut info) = rx.await {
                let _ = this.update(cx, |this, cx| {
                    if this.connect_info_gen != req_gen {
                        return;
                    }
                    if this.hf_auth_gen != auth_gen {
                        info.hf_token_source = this.connect_info.hf_token_source;
                        info.hf_keychain_token_set = this.connect_info.hf_keychain_token_set;
                        info.hf_auth_checked = this.connect_info.hf_auth_checked;
                    }
                    this.connect_info = info;
                    cx.notify();
                });
            }
        })
        .detach();
    }

    pub fn open_subscriptions_tab(&mut self, cx: &mut Context<Self>) {
        self.surface = SettingsSurface::Settings;
        self.active_tab = SettingsTab::Models;
        self.last_settings_tab = SettingsTab::Models;
        self.models_view = ModelsView::Cloud;
        self.models_show_engine = false;
        if !self.ensure_initialized(cx) {
            self.refresh_subscription_providers(cx);
        }
        cx.notify();
    }

    pub fn refresh_subscription_providers(&mut self, cx: &mut Context<Self>) {
        for &provider in SubscriptionProvider::ALL {
            self.refresh_subscription_provider(provider, cx);
        }
    }

    pub(super) fn refresh_subscription_provider(
        &mut self,
        provider: SubscriptionProvider,
        cx: &mut Context<Self>,
    ) {
        if self.providers_checking.contains(&provider) {
            return;
        }
        let backend = superviser_backend::AcpBackend::from_subscription_provider(provider);
        let (cached_models, _) = self.backend.app.engines.cached_models(backend, None);
        let has_live_models = !cached_models.is_empty();
        if has_live_models {
            self.provider_models.insert(provider, cached_models.clone());
        }

        self.providers_checking.insert(provider);
        cx.notify();

        let app = self.backend.app.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let (mut probe, cli_models) = tokio::task::spawn_blocking(move || {
                let probe = providers::probe(provider);
                let cli_models: Vec<superviser_backend::AcpModelOption> =
                    if probe.is_signed_in() || has_live_models {
                        providers::probe_cli_models(provider)
                            .into_iter()
                            .map(|m| superviser_backend::AcpModelOption {
                                id: m.id,
                                name: m.name,
                                description: m.description,
                            })
                            .collect()
                    } else {
                        Vec::new()
                    };
                (probe, cli_models)
            })
            .await
            .unwrap_or_else(|_| (ProviderProbe::unknown(provider), Vec::new()));
            if has_live_models && probe.can_launch() {
                probe.auth = ProviderAuthState::SignedIn;
            }
            if provider == SubscriptionProvider::Antigravity && probe.can_launch() {
                // Backward-compatible upgrade seed: if `agy` is installed and the user has
                // never customized subscription providers, keep Antigravity enabled in Chat.
                app.seed_default_subscription_providers(&[SubscriptionProvider::Antigravity]);
            }
            let merged_models = if !cached_models.is_empty() {
                let mut merged = cached_models;
                for m in cli_models {
                    if !merged.iter().any(|e| e.id == m.id) {
                        merged.push(m);
                    }
                }
                merged
            } else {
                cli_models
            };
            let _ = tx.send((probe, merged_models));
        });
        cx.spawn(async move |this, cx| {
            let res = rx.await;
            let _ = this.update(cx, |this, cx| {
                this.providers_checking.remove(&provider);
                if let Ok((probe, models)) = res {
                    this.provider_probes.insert(provider, probe);
                    if !models.is_empty() {
                        this.provider_models.insert(provider, models);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn toggle_subscription_provider(
        &mut self,
        provider: SubscriptionProvider,
        enabled: bool,
        cx: &mut Context<Self>,
    ) {
        match self
            .backend
            .app
            .set_subscription_provider_enabled(provider, enabled)
        {
            Ok(()) => {
                if enabled
                    && self
                        .provider_models
                        .get(&provider)
                        .is_none_or(Vec::is_empty)
                {
                    self.refresh_subscription_provider(provider, cx);
                }
                let msg = if enabled {
                    format!(
                        "Added {} ({}) to Chat Mode.",
                        provider.label(),
                        provider.account_label()
                    )
                } else {
                    format!("Removed {} from Chat Mode.", provider.label())
                };
                self.set_notice(msg, false, cx);
            }
            Err(e) => {
                self.set_notice(format!("{e:#}"), true, cx);
            }
        }
    }

    fn launch_project_harness(
        &mut self,
        project_id: String,
        harness: sandbox::ExternalHarness,
        cx: &mut Context<Self>,
    ) {
        let app = self.backend.app.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let res = tokio::task::spawn_blocking(move || {
                app.open_project_with(&project_id, harness)
                    .map(|_| harness.label())
                    .map_err(|e| format!("{e:#}"))
            })
            .await
            .unwrap_or_else(|e| Err(format!("launch task failed: {e}")));
            let _ = tx.send(res);
        });
        cx.spawn(async move |this, cx| {
            if let Ok(res) = rx.await {
                let _ = this.update(cx, |this, cx| match res {
                    Ok(label) => {
                        this.set_notice(format!("Opened {label} in a sandboxed Terminal window."), false, cx);
                    }
                    Err(e) => {
                        this.set_notice(e, true, cx);
                    }
                });
            }
        })
        .detach();
    }

    fn auto_setup_harness(&mut self, harness: AutoSetupHarness, cx: &mut Context<Self>) {
        if self.setting_up_harness.is_some() {
            return;
        }
        self.setting_up_harness = Some(harness);
        self.notice = None;
        cx.notify();

        let app = self.backend.app.clone();
        let project_id = self.connect_project.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let res = tokio::task::spawn_blocking(move || {
                app.auto_setup_harness(harness, project_id.as_deref())
                    .map(|r| r.summary)
                    .map_err(|e| format!("{e:#}"))
            })
            .await
            .unwrap_or_else(|e| Err(format!("auto-setup task failed: {e}")));
            let _ = tx.send(res);
        });

        cx.spawn(async move |this, cx| {
            let res = rx.await;
            let _ = this.update(cx, |this, cx| {
                this.setting_up_harness = None;
                match res {
                    Ok(Ok(summary)) => {
                        this.connect_info.configured_harnesses.insert(harness);
                        this.set_notice(summary, false, cx);
                        this.refresh_connect_info(cx);
                    }
                    Ok(Err(err)) => {
                        this.set_notice(err, true, cx);
                    }
                    Err(_) => {
                        this.set_notice("Auto-setup task was interrupted.", true, cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn test_guard_connection(&mut self, cx: &mut Context<Self>) {
        if self.testing_connection {
            return;
        }
        self.testing_connection = true;
        self.connection_probe = None;
        cx.notify();

        let app = self.backend.app.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let res = app.probe_guard_health(None).await;
            let _ = tx.send(res);
        });
        cx.spawn(async move |this, cx| {
            let res = rx.await;
            let _ = this.update(cx, |this, cx| {
                this.testing_connection = false;
                this.connection_probe = Some(match res {
                    Ok(probe) => probe,
                    Err(_) => Err("Connection test was cancelled.".into()),
                });
                cx.notify();
            });
        })
        .detach();
    }

    fn ensure_live_stats_ticker(&mut self, cx: &mut Context<Self>) {
        if self.live_stats_ticker || self.surface != SettingsSurface::Server {
            return;
        }
        let has_active = self
            .backend
            .app
            .proxy_stats()
            .is_some_and(|s| !s.active_requests.is_empty());
        if !has_active {
            return;
        }
        self.live_stats_ticker = true;
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(std::time::Duration::from_secs(1))
                    .await;
                let keep_going = this
                    .update(cx, |this, cx| {
                        let visible_server = this.surface == SettingsSurface::Server;
                        let active = visible_server
                            && this
                                .backend
                                .app
                                .proxy_stats()
                                .is_some_and(|s| !s.active_requests.is_empty());
                        if !active {
                            this.live_stats_ticker = false;
                        }
                        if visible_server {
                            cx.notify();
                        }
                        active
                    })
                    .unwrap_or(false);
                if !keep_going {
                    break;
                }
            }
        })
        .detach();
    }

    pub fn set_surface(
        &mut self,
        surface: SettingsSurface,
        tab: Option<SettingsTab>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.surface = surface;
        let target = tab
            .map(|t| t.coerce_for_surface(surface))
            .unwrap_or_else(|| match surface {
                SettingsSurface::Server => self.last_server_tab.coerce_for_surface(surface),
                SettingsSurface::Settings => self.last_settings_tab.coerce_for_surface(surface),
            });
        self.set_tab(target, window, cx);
    }

    pub fn set_tab(&mut self, tab: SettingsTab, window: &mut Window, cx: &mut Context<Self>) {
        let next = tab.coerce_for_surface(self.surface);
        let tab_changed = next != self.active_tab;
        let switched_to_status = next == SettingsTab::Status && self.active_tab != SettingsTab::Status;
        let switched_to_connect = next == SettingsTab::Connect && self.active_tab != SettingsTab::Connect;
        let switched_to_knowledge =
            next == SettingsTab::Knowledge && self.active_tab != SettingsTab::Knowledge;
        let switched_to_speech =
            next == SettingsTab::Speech && self.active_tab != SettingsTab::Speech;
        if tab_changed {
            self.scroll_handle
                .set_offset(gpui_kit::point(px(0.0), px(0.0)));
            self.show_memory_reserve_popover = false;
            if self.active_tab == SettingsTab::Connect {
                self.reveal_key = false;
            }
        }
        if self.notice.as_ref().is_some_and(|(_, is_err)| !*is_err) {
            self.notice = None;
        }
        self.active_tab = next;
        match self.surface {
            SettingsSurface::Server => self.last_server_tab = next,
            SettingsSurface::Settings => self.last_settings_tab = next,
        }
        if next == SettingsTab::Projects {
            self.sync_projects_editor(window, cx);
            self.refresh_project_editor_memory_in(window, cx);
            self.refresh_worktree_summary(cx);
        }
        if switched_to_status || switched_to_connect {
            self.refresh_connect_info(cx);
            self.ensure_live_stats_ticker(cx);
        }
        if switched_to_speech || (next == SettingsTab::Speech && !self.speech_devices_loaded) {
            self.refresh_speech_tab_data(false, cx);
        }
        if next == SettingsTab::Memory {
            self.refresh_global_memory_in(window, cx);
        }
        if next == SettingsTab::Mcp {
            self.refresh_global_mcp_servers(cx);
        }
        if next == SettingsTab::Logs {
            self.refresh_logs_tab(None, cx);
        }
        if next == SettingsTab::About && !self.about_probed && !self.about_probing {
            self.refresh_about_probe(cx);
        }
        if next == SettingsTab::Knowledge
            && (!self.global_skills_loaded
                || self.knowledge_sub_tab == knowledge_tab::KnowledgeSubTab::Skills)
        {
            self.refresh_global_skills(cx);
        }
        if switched_to_knowledge
            && !self.knowledge_auto_checked
            && self.backend.app.knowledge.settings().auto_check_updates
            && (!self.backend.app.knowledge.libraries().is_empty()
                || !self.backend.app.knowledge.packs().is_empty())
        {
            self.knowledge_auto_checked = true;
            self.run_knowledge_update_check(true, cx);
        }
        cx.notify();
    }

    fn select_tab_index(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let tabs = SettingsTab::for_surface(self.surface);
        if let Some(&tab) = tabs.get(ix) {
            self.set_tab(tab, window, cx);
        }
    }

    fn cycle_tab(&mut self, delta: isize, window: &mut Window, cx: &mut Context<Self>) {
        let tabs = SettingsTab::for_surface(self.surface);
        let cur_ix = tabs
            .iter()
            .position(|&t| t == self.active_tab)
            .unwrap_or(0) as isize;
        let len = tabs.len() as isize;
        let next_ix = ((cur_ix + delta).rem_euclid(len)) as usize;
        self.set_tab(tabs[next_ix], window, cx);
    }

    pub fn on_mode_changed(&mut self, mode: AppMode, cx: &mut Context<Self>) {
        if mode == AppMode::Server {
            if self.models_view == ModelsView::Cloud {
                self.models_view = ModelsView::Available;
            }
            if !self.ensure_initialized(cx) {
                self.refresh_connect_info(cx);
            }
            self.ensure_live_stats_ticker(cx);
        }
        cx.notify();
    }

    pub fn open_project_settings(
        &mut self,
        project_id: &str,
        tab: Option<ProjectEditorTab>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.ensure_initialized(cx);
        self.surface = SettingsSurface::Settings;
        self.active_tab = SettingsTab::Projects;
        self.last_settings_tab = SettingsTab::Projects;
        self.confirm_delete_project = None;
        if let Some(proj) = self.backend.app.project(project_id) {
            self.projects_selection = ProjectsSelection::Project(proj.id.clone());
            self.start_editing_project(proj, tab.unwrap_or(ProjectEditorTab::Folders), window, cx);
        } else {
            self.projects_selection = ProjectsSelection::AllProjects;
            self.editing_project = None;
            cx.notify();
        }
    }

    pub(super) fn save_all_projects_defaults(&mut self, cx: &mut Context<Self>) {
        self.confirm_update_all_projects = false;
        match self.backend.app.set_project_defaults(self.all_projects_draft) {
            Ok(()) => {
                self.set_notice(
                    "Saved as default for new projects (existing projects unchanged).",
                    false,
                    cx,
                );
            }
            Err(e) => {
                self.set_notice(format!("{e:#}"), true, cx);
            }
        }
    }

    pub(super) fn apply_all_projects_defaults(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.applying_project_defaults {
            return;
        }
        self.confirm_update_all_projects = false;
        let defaults = self.all_projects_draft;
        let project_ids: Vec<String> = self
            .backend
            .app
            .settings
            .lock_or_recover()
            .projects
            .iter()
            .map(|p| p.id.clone())
            .collect();
        if project_ids.is_empty() {
            return;
        }
        self.applying_project_defaults = true;
        cx.notify();
        let app = self.backend.app.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let app_bg = app.clone();
            let outcome = tokio::task::spawn_blocking(move || {
                let mut updated = 0usize;
                let mut first_err: Option<String> = None;
                for pid in &project_ids {
                    match app_bg.update_project(pid, |pr| defaults.apply_to(pr)) {
                        Ok(_) => updated += 1,
                        Err(e) if first_err.is_none() => first_err = Some(format!("{e:#}")),
                        Err(_) => {}
                    }
                }
                (updated, first_err)
            })
            .await;
            app.sync_judge().await;
            if let Ok(res) = outcome {
                let _ = tx.send(res);
            }
        });
        let win_handle = window.window_handle();
        cx.spawn(async move |this, cx| {
            let res = rx.await;
            let _ = win_handle.update(cx, |_, window, cx| {
                let _ = this.update(cx, |this, cx| {
                    this.applying_project_defaults = false;
                    let Ok((updated, first_err)) = res else {
                        this.set_notice("Updating project defaults was cancelled.", true, cx);
                        return;
                    };
                    if let Some(ed) = this.editing_project.as_ref()
                        && !ed.is_dirty(cx)
                    {
                        let pid = ed.project.id.clone();
                        let tab = ed.tab;
                        if let Some(fresh) = this.backend.app.project(&pid) {
                            this.start_editing_project(fresh, tab, window, cx);
                        }
                    }
                    if let Some(err) = first_err {
                        this.set_notice(format!("Updated {updated} project(s); error: {err}"), true, cx);
                    } else {
                        this.set_notice(
                            format!(
                                "Updated all {updated} existing project{}.",
                                if updated == 1 { "" } else { "s" }
                            ),
                            false,
                            cx,
                        );
                    }
                });
            });
        })
        .detach();
    }

    pub(super) fn delete_model_async(&mut self, model_id: String, cx: &mut Context<Self>) {
        if !self.deleting_models.insert(model_id.clone()) {
            return;
        }
        self.confirm_delete_model = None;
        cx.notify();
        let app = self.backend.app.clone();
        let mid_done = model_id.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let res = tokio::task::spawn_blocking(move || {
                app.delete_model(&model_id).map_err(|e| format!("{e:#}"))
            })
            .await
            .unwrap_or_else(|e| Err(format!("Model delete task failed: {e}")));
            let _ = tx.send(res);
        });
        cx.spawn(async move |this, cx| {
            let res = rx.await;
            let _ = this.update(cx, |this, cx| {
                this.deleting_models.remove(&mid_done);
                match res {
                    Ok(Ok(())) => {
                        this.refresh_local_storage_info(cx);
                        this.set_notice("Deleted model.", false, cx);
                    }
                    Ok(Err(e)) => this.set_notice(e, true, cx),
                    Err(_) => this.set_notice("Model delete was cancelled.", true, cx),
                }
            });
        })
        .detach();
    }

    pub(super) fn delete_project_async(
        &mut self,
        project_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.deleting_project.is_some() {
            return;
        }
        self.confirm_delete_project = None;
        self.deleting_project = Some(project_id.clone());
        let deleted_id = project_id.clone();
        cx.notify();
        let app = self.backend.app.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let res = tokio::task::spawn_blocking(move || {
                app.delete_project(&project_id).map_err(|e| format!("{e:#}"))
            })
            .await
            .unwrap_or_else(|e| Err(format!("Project delete task failed: {e}")));
            let _ = tx.send(res);
        });
        cx.spawn_in(window, async move |this, cx| {
            let res = rx.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.deleting_project = None;
                match res {
                    Ok(Ok(())) => {
                        if this.connect_project.as_deref() == Some(deleted_id.as_str()) {
                            this.connect_project = None;
                        }
                        this.editing_project = None;
                        this.projects_selection = ProjectsSelection::AllProjects;
                        this.sync_projects_editor(window, cx);
                        let app = this.backend.app.clone();
                        this.backend.tokio.spawn(async move {
                            app.sync_judge().await;
                        });
                        cx.notify();
                    }
                    Ok(Err(e)) => this.set_notice(e, true, cx),
                    Err(_) => this.set_notice("Project delete was cancelled.", true, cx),
                }
            });
        })
        .detach();
    }

    pub(super) fn create_developer_project_in_settings(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let name = self.new_project_name_input.read(cx).value().trim().to_string();
        if name.is_empty() {
            self.set_notice("Enter a project name first.", true, cx);
            return;
        }
        match self
            .backend
            .app
            .create_project_for_kind(self.new_project_kind, &name)
        {
            Ok(project) => {
                cx.global::<AppGlobals>().refresh_tray();
                self.pending_core_folder_warning = None;
                self.new_project_name_input
                    .update(cx, |s, cx| s.set_value("", window, cx));
                let pid = project.id.clone();
                let pname = project.name.clone();
                let ppath = project.main().display().to_string();
                self.projects_selection = ProjectsSelection::Project(pid);
                self.start_editing_project(project, ProjectEditorTab::Folders, window, cx);
                self.set_notice(format!("Created project {pname} in {ppath}."), false, cx);
            }
            Err(e) => {
                self.set_notice(format!("Couldn't create project folder: {e:#}"), true, cx);
            }
        }
    }

    pub(super) fn choose_existing_folder_in_settings(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let entity = cx.entity().downgrade();
        let window_handle = window.window_handle();
        choose_folder(
            "Choose an existing project folder",
            move |folder, cx| {
                if let Some(warning) = superviser_core::project::core_folder_warning(&folder) {
                    let _ = entity.update(cx, |this, cx| {
                        this.pending_core_folder_warning = Some((folder, warning));
                        cx.notify();
                    });
                    return;
                }
                let _ = window_handle.update(cx, |_, window, cx| {
                    let _ = entity.update(cx, |this, cx| {
                        this.confirm_project_folder_in_settings(folder, window, cx);
                    });
                });
            },
            cx,
        );
    }

    pub(super) fn confirm_project_folder_in_settings(
        &mut self,
        folder: std::path::PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // An existing folder's location and contents decide its kind before the new-folder toggle.
        let kind = superviser_core::project::suggested_kind_for_folder(&folder)
            .unwrap_or(self.new_project_kind);
        match self.backend.app.project_for_folder_with_kind(&folder, kind) {
            Ok(project) => {
                cx.global::<AppGlobals>().refresh_tray();
                self.pending_core_folder_warning = None;
                let pname = project.name.clone();
                let ppath = project.main().display().to_string();
                self.projects_selection = ProjectsSelection::Project(project.id.clone());
                self.start_editing_project(project, ProjectEditorTab::Folders, window, cx);
                self.set_notice(format!("Added project {pname} ({ppath})."), false, cx);
            }
            Err(e) => {
                self.set_notice(format!("Couldn't add folder: {e:#}"), true, cx);
            }
        }
    }

    /// Guards navigating away from a dirty project editor on the Projects rail (double-click
    /// within 4 seconds confirms discarding unsaved edits, matching Escape behavior).
    pub(super) fn confirm_discard_project_navigation(&mut self, cx: &mut Context<Self>) -> bool {
        let dirty = self
            .editing_project
            .as_ref()
            .is_some_and(|ed| ed.is_dirty(cx));
        if !dirty {
            self.last_esc_discard_project = None;
            return true;
        }
        let confirmed = self
            .last_esc_discard_project
            .is_some_and(|t| t.elapsed() < std::time::Duration::from_secs(4));
        if !confirmed {
            self.last_esc_discard_project = Some(std::time::Instant::now());
            self.set_notice(
                "Unsaved project changes — save first, or click again to discard.",
                false,
                cx,
            );
            return false;
        }
        self.last_esc_discard_project = None;
        true
    }

    pub(super) fn set_launch_at_login_async(&mut self, next: bool, cx: &mut Context<Self>) {
        if self.launch_at_login_saving {
            return;
        }
        self.launch_at_login_saving = true;
        self.launch_at_login = next;
        cx.notify();
        let app = self.backend.app.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let res = tokio::task::spawn_blocking(move || {
                let outcome = app.set_launch_at_login(next).map_err(|e| format!("{e:#}"));
                let live = app.launch_at_login_enabled();
                (outcome, live)
            })
            .await;
            let _ = tx.send(res);
        });
        cx.spawn(async move |this, cx| {
            let res = rx.await;
            let _ = this.update(cx, |this, cx| {
                this.launch_at_login_saving = false;
                match res {
                    Ok(Ok((Ok(()), live))) => {
                        this.launch_at_login = live;
                        if live == next {
                            this.set_notice(
                                if next {
                                    "Agent Superviser will now launch in the menu bar when your Mac starts."
                                } else {
                                    "Removed Agent Superviser from macOS login items."
                                },
                                false,
                                cx,
                            );
                        } else {
                            this.set_notice(
                                "macOS login item setting did not take effect — check System Settings → Login Items.",
                                true,
                                cx,
                            );
                        }
                    }
                    Ok(Ok((Err(err), live))) => {
                        this.launch_at_login = live;
                        this.set_notice(
                            format!("Could not update launch at login: {err}"),
                            true,
                            cx,
                        );
                    }
                    _ => {
                        this.set_notice("Could not update launch at login.", true, cx);
                    }
                }
            });
        })
        .detach();
    }

    pub(super) fn set_save_conversations_async(&mut self, enabled: bool, cx: &mut Context<Self>) {
        if self.save_convs_saving {
            return;
        }
        self.save_convs_saving = true;
        cx.notify();
        let app = self.backend.app.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let res = tokio::task::spawn_blocking(move || {
                app.set_save_conversations(enabled).map_err(|e| format!("{e:#}"))
            })
            .await;
            let _ = tx.send(res);
        });
        cx.spawn(async move |this, cx| {
            let res = rx.await;
            let _ = this.update(cx, |this, cx| {
                this.save_convs_saving = false;
                match res {
                    Ok(Ok(Ok(()))) => {
                        this.refresh_local_storage_info(cx);
                        cx.notify();
                    }
                    Ok(Ok(Err(err))) => {
                        this.set_notice(err, true, cx);
                    }
                    _ => {
                        this.set_notice("Could not update conversation storage setting.", true, cx);
                    }
                }
            });
        })
        .detach();
    }

    pub(super) fn clear_conversations_async(&mut self, cx: &mut Context<Self>) {
        self.confirm_clear_convs = false;
        cx.notify();
        let app = self.backend.app.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let _ = tokio::task::spawn_blocking(move || {
                app.clear_conversation_caches();
            })
            .await;
            let _ = tx.send(());
        });
        cx.spawn(async move |this, cx| {
            if rx.await.is_ok() {
                let _ = this.update(cx, |this, cx| {
                    this.refresh_local_storage_info(cx);
                    this.set_notice("Cleared saved model conversations.", false, cx);
                });
            }
        })
        .detach();
    }

    pub(super) fn regenerate_api_key_async(&mut self, cx: &mut Context<Self>) {
        self.confirm_regen_key = false;
        self.connection_probe = None;
        cx.notify();
        let app = self.backend.app.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let res = tokio::task::spawn_blocking(move || {
                app.regenerate_api_key().map_err(|e| format!("{e:#}"))
            })
            .await
            .unwrap_or_else(|e| Err(format!("API key regeneration task failed: {e}")));
            let _ = tx.send(res);
        });
        cx.spawn(async move |this, cx| {
            if let Ok(res) = rx.await {
                let _ = this.update(cx, |this, cx| match res {
                    Ok(new_key) => {
                        this.connect_info.api_key = new_key;
                        this.set_notice(
                            "Generated a new local API key. OpenCode updates automatically; re-run Auto-setup for Pi, Codex CLI, or Claude Code if configured.",
                            false,
                            cx,
                        );
                    }
                    Err(e) => this.set_notice(e, true, cx),
                });
            }
        })
        .detach();
    }

    fn save_hf_token(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let val = self.hf_token_input.read(cx).value().trim().to_string();
        if val.is_empty() {
            return;
        }
        self.hf_auth_gen = self.hf_auth_gen.wrapping_add(1);
        let auth_gen = self.hf_auth_gen;
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let res = tokio::task::spawn_blocking(move || {
                secrets::set_hf_token(Some(&val)).map_err(|e| format!("{e:#}"))
            })
            .await
            .unwrap_or_else(|e| Err(format!("Keychain task failed: {e}")));
            let _ = tx.send(res);
        });
        cx.spawn_in(window, async move |this, cx| {
            if let Ok(res) = rx.await {
                let _ = this.update_in(cx, |this, window, cx| match res {
                    Ok(()) => {
                        this.hf_token_input.update(cx, |s, cx| {
                            s.set_value("", window, cx);
                        });
                        if this.hf_auth_gen == auth_gen {
                            this.connect_info.hf_token_source =
                                Some(secrets::HfTokenSource::Keychain);
                            this.connect_info.hf_keychain_token_set = true;
                            this.connect_info.hf_auth_checked = true;
                        }
                        this.set_notice("Saved Hugging Face token to Keychain.", false, cx);
                    }
                    Err(e) => this.set_notice(e, true, cx),
                });
            }
        })
        .detach();
    }

    pub(super) fn clear_hf_token(&mut self, cx: &mut Context<Self>) {
        self.hf_auth_gen = self.hf_auth_gen.wrapping_add(1);
        let auth_gen = self.hf_auth_gen;
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let res = tokio::task::spawn_blocking(|| {
                secrets::set_hf_token(None)
                    .map(|()| secrets::hf_token_source())
                    .map_err(|e| format!("{e:#}"))
            })
            .await
            .unwrap_or_else(|e| Err(format!("Keychain task failed: {e}")));
            let _ = tx.send(res);
        });
        cx.spawn(async move |this, cx| {
            if let Ok(res) = rx.await {
                let _ = this.update(cx, |this, cx| match res {
                    Ok(fallback_source) => {
                        if this.hf_auth_gen == auth_gen {
                            this.connect_info.hf_token_source = fallback_source;
                            this.connect_info.hf_keychain_token_set = false;
                            this.connect_info.hf_auth_checked = true;
                        }
                        this.set_notice("Removed Hugging Face Keychain token.", false, cx);
                    }
                    Err(e) => this.set_notice(e, true, cx),
                });
            }
        })
        .detach();
    }

    pub(super) fn launch_hf_cli_login(&mut self, cx: &mut Context<Self>) {
        let paths = self.backend.app.paths.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let res = tokio::task::spawn_blocking(move || {
                superviser_core::hub::launch_hf_cli_login(&paths)
            })
            .await
            .unwrap_or_else(|e| Err(anyhow::anyhow!("Hugging Face login task failed: {e}")))
            .map_err(|e| format!("{e:#}"));
            let _ = tx.send(res);
        });
        cx.spawn(async move |this, cx| {
            if let Ok(res) = rx.await {
                let _ = this.update(cx, |this, cx| match res {
                    Ok(cmd) => {
                        this.set_notice(
                            format!(
                                "Opened Terminal for Hugging Face CLI sign-in (`{cmd}`). Click Check again once signed in."
                            ),
                            false,
                            cx,
                        );
                    }
                    Err(e) => this.set_notice(e, true, cx),
                });
            }
        })
        .detach();
    }

    pub(super) fn refresh_hf_auth_status(&mut self, cx: &mut Context<Self>) {
        self.hf_auth_gen = self.hf_auth_gen.wrapping_add(1);
        let auth_gen = self.hf_auth_gen;
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let res = tokio::task::spawn_blocking(|| {
                let source = secrets::hf_token_source();
                let keychain_set = source == Some(secrets::HfTokenSource::Keychain);
                (source, keychain_set)
            })
            .await;
            if let Ok(pair) = res {
                let _ = tx.send(pair);
            }
        });
        cx.spawn(async move |this, cx| {
            if let Ok((source, keychain_set)) = rx.await {
                let _ = this.update(cx, |this, cx| {
                    if this.hf_auth_gen != auth_gen {
                        return;
                    }
                    this.connect_info.hf_token_source = source;
                    this.connect_info.hf_keychain_token_set = keychain_set;
                    this.connect_info.hf_auth_checked = true;
                    match source {
                        Some(src) => {
                            this.set_notice(
                                format!(
                                    "Hugging Face connected ({}). Model downloads will use your account.",
                                    src.label()
                                ),
                                false,
                                cx,
                            );
                        }
                        None => {
                            this.set_notice(
                                "No Hugging Face sign-in detected yet. Finish signing in in Terminal, then click Check again.",
                                false,
                                cx,
                            );
                        }
                    }
                });
            }
        })
        .detach();
    }

    fn is_text_input_focused(&self, window: &Window, cx: &App) -> bool {
        if self.search_input.read(cx).focus_handle(cx).is_focused(window)
            || self
                .hf_token_input
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
            || self
                .safety_search_input
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
            || self
                .knowledge_search_input
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
            || self
                .weather_location_input
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
            || self
                .custom_feed_name_input
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
            || self
                .custom_feed_url_input
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
            || self
                .speech_vocab_input
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
            || self
                .global_prompt_input
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
            || self
                .global_script_name_input
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
            || self
                .global_script_cmd_input
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
            || self
                .new_project_name_input
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
            || self
                .skill_name_input
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
            || self
                .skill_desc_input
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
            || self
                .skill_instructions_input
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
            || self
                .skill_import_repo_input
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
            || self
                .global_memory_add_input
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
            || self
                .global_memory_edit_input
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
            || self
                .global_memory_raw_input
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
            || self
                .logs_search_input
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
        {
            return true;
        }
        if let Some(ed) = &self.editing_project {
            return ed.name_input.read(cx).focus_handle(cx).is_focused(window)
                || ed.hosts_input.read(cx).focus_handle(cx).is_focused(window)
                || ed
                    .allowed_commands_input
                    .read(cx)
                    .focus_handle(cx)
                    .is_focused(window)
                || ed
                    .programs_input
                    .read(cx)
                    .focus_handle(cx)
                    .is_focused(window)
                || ed
                    .custom_prompt_input
                    .read(cx)
                    .focus_handle(cx)
                    .is_focused(window)
                || ed
                    .done_check_input
                    .read(cx)
                    .focus_handle(cx)
                    .is_focused(window)
                || ed
                    .worktree_setup_input
                    .read(cx)
                    .focus_handle(cx)
                    .is_focused(window)
                || ed
                    .script_name_input
                    .read(cx)
                    .focus_handle(cx)
                    .is_focused(window)
                || ed
                    .script_cmd_input
                    .read(cx)
                    .focus_handle(cx)
                    .is_focused(window)
                || ed
                    .memory_add_input
                    .read(cx)
                    .focus_handle(cx)
                    .is_focused(window)
                || ed
                    .memory_edit_input
                    .read(cx)
                    .focus_handle(cx)
                    .is_focused(window)
                || ed
                    .memory_raw_input
                    .read(cx)
                    .focus_handle(cx)
                    .is_focused(window);
        }
        false
    }

    pub(super) fn launch_provider_login(
        &mut self,
        provider: SubscriptionProvider,
        cx: &mut Context<Self>,
    ) {
        let paths = self.backend.app.paths.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let res = tokio::task::spawn_blocking(move || providers::launch_login(provider, &paths))
                .await
                .unwrap_or_else(|e| Err(anyhow::anyhow!("login task failed: {e}")))
                .map_err(|e| format!("{e:#}"));
            let _ = tx.send(res);
        });
        cx.spawn(async move |this, cx| {
            if let Ok(res) = rx.await {
                let _ = this.update(cx, |this, cx| match res {
                    Ok(()) => {
                        this.backend.app.engines.stop_backend(
                            superviser_backend::AcpBackend::from_subscription_provider(provider),
                        );
                        this.set_notice(
                            format!(
                                "Opened Terminal for {} sign-in (`{}`). Click Check again once signed in.",
                                provider.label(),
                                provider.login_command_display()
                            ),
                            false,
                            cx,
                        );
                    }
                    Err(e) => {
                        this.set_notice(e, true, cx);
                    }
                });
            }
        })
        .detach();
    }

    fn scroll_by_pages(&self, delta_pages: f32) {
        let handle = match self.active_tab {
            SettingsTab::Models => &self.models_detail_scroll,
            SettingsTab::Projects => self
                .editing_project
                .as_ref()
                .map_or(&self.projects_detail_scroll, |ed| &ed.scroll_handle),
            SettingsTab::Logs => &self.logs_detail_scroll,
            _ => &self.scroll_handle,
        };
        let bounds = handle.bounds();
        let step = (bounds.size.height * 0.8).max(px(160.0)) * delta_pages;
        let cur = handle.offset();
        let max = handle.max_offset();
        let next_y = (cur.y - step).clamp(-max.y, px(0.0));
        handle.set_offset(gpui_kit::point(cur.x, next_y));
    }

    fn handle_capture_key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = event.keystroke.key.as_str();
        let mods = &event.keystroke.modifiers;
        if (mods.platform || mods.control)
            && (key == "s" || key == "enter")
            && self.active_tab == SettingsTab::Projects
            && self.editing_project.is_some()
        {
            cx.stop_propagation();
            self.save_editing_project_with_memory(window, cx);
        }
    }

    pub fn focus(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.focus_handle.focus(window, cx);
    }

    pub fn focus_models_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.surface = SettingsSurface::Settings;
        self.active_tab = SettingsTab::Models;
        self.last_settings_tab = SettingsTab::Models;
        if self.models_view == ModelsView::Cloud {
            self.models_view = ModelsView::Discover;
        }
        self.search_input.update(cx, |s, cx| s.focus(window, cx));
        cx.notify();
    }

    /// Settings search results for what's typed in the sidebar, best first.
    fn nav_search_results(&self, cx: &App) -> Vec<&'static search::SearchItem> {
        search::search(
            &self.nav_search_input.read(cx).value(),
            self.backend.app.mode() == AppMode::Chat,
            superviser_core::autostart::is_supported(),
        )
    }

    /// Opens a search result's page, unfolds the group it sits in, and clears the search.
    fn open_search_result(
        &mut self,
        item: search::SearchItem,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.set_tab(item.tab, window, cx);
        match item.reveal {
            search::Reveal::None => {}
            search::Reveal::GeneralMoreAppearance => self.general_more_appearance_open = true,
            search::Reveal::SafetyAdvanced => self.safety_advanced_open = true,
            search::Reveal::SpeechAdvanced => {
                self.speech_view = SpeechView::Available;
                self.speech_advanced_open = true;
            }
            search::Reveal::Engine | search::Reveal::EngineAdvanced => {
                self.models_show_engine = true;
                self.models_detail_scroll
                    .set_offset(gpui_kit::point(px(0.0), px(0.0)));
                if item.reveal == search::Reveal::EngineAdvanced {
                    self.engine_advanced_open = true;
                }
            }
        }
        self.nav_search_ix = 0;
        self.nav_search_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.focus_handle.focus(window, cx);
        cx.notify();
    }

    fn handle_dismiss(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Esc in the settings search clears it before anything else.
        if !self.nav_search_input.read(cx).value().is_empty() {
            self.nav_search_ix = 0;
            self.nav_search_input
                .update(cx, |s, cx| s.set_value("", window, cx));
            cx.notify();
            return;
        }
        // Cancel active inline memory edits / clear confirmations before double-Esc project discard.
        if self.active_tab == SettingsTab::Projects
            && self.editing_project.as_mut().is_some_and(|ed| {
                ed.memory_edit_index.take().is_some()
                    || std::mem::take(&mut ed.confirm_clear_memory)
            })
        {
            self.focus_handle.focus(window, cx);
            cx.notify();
            return;
        }
        let project_dirty = self.active_tab == SettingsTab::Projects
            && self
                .editing_project
                .as_ref()
                .is_some_and(|ed| ed.is_dirty(cx));
        if project_dirty
            && self
                .last_esc_discard_project
                .is_some_and(|t| t.elapsed() < std::time::Duration::from_secs(4))
        {
            self.last_esc_discard_project = None;
            self.notice = None;
            if let Some(ed) = self.editing_project.as_ref() {
                let pid = ed.project.id.clone();
                let tab = ed.tab;
                if let Some(fresh) = self.backend.app.project(&pid) {
                    self.start_editing_project(fresh, tab, window, cx);
                }
            }
            self.focus_handle.focus(window, cx);
            cx.notify();
            return;
        }
        let dismissed_tab_local = match self.active_tab {
            SettingsTab::Memory => {
                std::mem::take(&mut self.confirm_clear_global_memory)
                    || self.global_memory_edit_index.take().is_some()
            }
            SettingsTab::Knowledge
                if self.knowledge_sub_tab == knowledge_tab::KnowledgeSubTab::Skills =>
            {
                let closed_editor = std::mem::take(&mut self.skill_editor_open);
                if closed_editor {
                    self.skill_draft_gen = self.skill_draft_gen.wrapping_add(1);
                    self.skill_drafting = false;
                    self.skill_editor_editing_original = None;
                }
                closed_editor || self.confirm_delete_global_skill.take().is_some()
            }
            SettingsTab::Models => std::mem::take(&mut self.show_memory_reserve_popover),
            _ => false,
        };
        if self.show_shortcuts_help {
            self.show_shortcuts_help = false;
            self.focus_handle.focus(window, cx);
            cx.notify();
        } else if dismissed_tab_local
            || self.notice.take().is_some()
            || self.confirm_delete_model.take().is_some()
            || self.confirm_remove_addon.take().is_some()
            || self.confirm_delete_project.take().is_some()
            || std::mem::take(&mut self.confirm_update_all_projects)
            || self.confirm_delete_speech_model.take().is_some()
            || self.confirm_delete_knowledge.take().is_some()
            || self.confirm_delete_pack.take().is_some()
            || self.confirm_remove_feed.take().is_some()
            || self.confirm_remove_mcp.take().is_some()
            || std::mem::take(&mut self.confirm_clear_speech_vocab)
            || self.confirm_clean_old_knowledge.take().is_some()
            || self.confirm_delete_knowledge_snapshot.take().is_some()
            || self.pending_knowledge_swap.take().is_some()
            || self.pending_load.take().is_some()
            || std::mem::take(&mut self.confirm_clear_convs)
            || std::mem::take(&mut self.confirm_regen_key)
            || std::mem::take(&mut self.confirm_stop_server)
            || std::mem::take(&mut self.confirm_quit_app)
            || std::mem::take(&mut self.confirm_clear_guard_feed)
            || std::mem::take(&mut self.confirm_reset_stats)
            || self.pending_core_folder_warning.take().is_some()
            || self.pending_related_core_folder_warning.take().is_some()
        {
            self.focus_handle.focus(window, cx);
            cx.notify();
        } else if project_dirty {
            self.last_esc_discard_project = Some(std::time::Instant::now());
            self.set_notice(
                "Unsaved project changes — press ⌘S to save, or Esc again to discard.",
                false,
                cx,
            );
            self.focus_handle.focus(window, cx);
        } else if self.active_tab == SettingsTab::Models
            && !self.search_input.read(cx).value().trim().is_empty()
        {
            self.search_input
                .update(cx, |s, cx| s.set_value("", window, cx));
            self.focus_handle.focus(window, cx);
            cx.notify();
        } else if self.active_tab == SettingsTab::Safety
            && !self.safety_search_input.read(cx).value().trim().is_empty()
        {
            self.safety_search_input
                .update(cx, |s, cx| s.set_value("", window, cx));
            self.focus_handle.focus(window, cx);
            cx.notify();
        } else if self.active_tab == SettingsTab::Logs
            && !self.logs_search_input.read(cx).value().trim().is_empty()
        {
            self.logs_search_input
                .update(cx, |s, cx| s.set_value("", window, cx));
            self.focus_handle.focus(window, cx);
            cx.notify();
        } else if self.active_tab == SettingsTab::Knowledge
            && self.knowledge_sub_tab == knowledge_tab::KnowledgeSubTab::WikiDocs
            && !self.knowledge_search_input.read(cx).value().trim().is_empty()
        {
            self.knowledge_search_input
                .update(cx, |s, cx| s.set_value("", window, cx));
            self.focus_handle.focus(window, cx);
            cx.notify();
        } else if self.active_tab == SettingsTab::Models && self.models_show_engine {
            self.models_show_engine = false;
            self.models_detail_scroll
                .set_offset(gpui_kit::point(px(0.0), px(0.0)));
            self.focus_handle.focus(window, cx);
            cx.notify();
        } else if self.surface == SettingsSurface::Settings {
            self.reveal_key = false;
            close_settings_overlay(cx);
        }
    }

    fn handle_key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = event.keystroke.key.as_str();
        let mods = &event.keystroke.modifiers;
        if !mods.platform && !mods.control && !mods.alt && !self.is_text_input_focused(window, cx) {
            match key {
                "pageup" => {
                    self.scroll_by_pages(-1.0);
                    cx.stop_propagation();
                }
                "pagedown" => {
                    self.scroll_by_pages(1.0);
                    cx.stop_propagation();
                }
                _ => {}
            }
        }
    }

    fn set_notice(&mut self, msg: impl Into<String>, is_error: bool, cx: &mut Context<Self>) {
        self.notice_gen = self.notice_gen.wrapping_add(1);
        let my_gen = self.notice_gen;
        self.notice = Some((msg.into(), is_error));
        cx.notify();
        if !is_error {
            cx.spawn(async move |this, cx| {
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(4500))
                    .await;
                let _ = this.update(cx, |this, cx| {
                    if this.notice_gen == my_gen
                        && this.notice.as_ref().is_some_and(|(_, err)| !*err)
                    {
                        this.notice = None;
                        cx.notify();
                    }
                });
            })
            .detach();
        }
    }

    fn run_hf_search(&mut self, cx: &mut Context<Self>) {
        let query = self.search_input.read(cx).value().trim().to_string();
        if query.is_empty() {
            return;
        }
        self.search_gen = self.search_gen.wrapping_add(1);
        let my_gen = self.search_gen;
        self.searching = true;
        self.search_error = None;
        cx.notify();

        let query_done = query.clone();
        let rx = self.backend.search_hf(query, self.search_format);
        cx.spawn(async move |this, cx| {
            let result = rx.await.unwrap_or_else(|_| Err("search cancelled".into()));
            let _ = this.update(cx, |this, cx| {
                if this.search_gen != my_gen {
                    return;
                }
                this.searching = false;
                match result {
                    Ok(hits) => {
                        if let Some(first) = hits.first() {
                            this.models_selected_discover =
                                Some(DiscoverSelection::HuggingFace(first.id.clone()));
                        }
                        this.search_results = hits;
                        this.last_hf_query = Some(query_done);
                    }
                    Err(e) => {
                        this.search_results.clear();
                        this.search_error = Some(e);
                        this.last_hf_query = None;
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn install_mlx_runtime(&mut self, cx: &mut Context<Self>) {
        if self.installing_mlx {
            return;
        }
        self.installing_mlx = true;
        self.notice = None;
        cx.notify();
        let rx = self.backend.install_mlx_runtime();
        cx.spawn(async move |this, cx| {
            let result = rx.await.unwrap_or_else(|_| Err("install cancelled".into()));
            let _ = this.update(cx, |this, cx| {
                this.installing_mlx = false;
                match result {
                    Ok(status) => {
                        let msg = match &status {
                            MlxRuntimeStatus::Ready { label, source, version, .. } => {
                                if let Some(v) = version {
                                    format!("MLX runtime ready ({label} {v} via {source}).")
                                } else {
                                    format!("MLX runtime ready ({label} via {source}).")
                                }
                            }
                            _ => "MLX runtime installation finished.".into(),
                        };
                        this.mlx_status = status;
                        this.set_notice(msg, false, cx);
                    }
                    Err(e) => {
                        this.set_notice(format!("MLX runtime install failed: {e}"), true, cx);
                    }
                }
            });
        })
        .detach();
    }

    fn check_runtime_updates(&mut self, cx: &mut Context<Self>) {
        if self.checking_updates {
            return;
        }
        self.checking_updates = true;
        self.notice = None;
        cx.notify();
        let rx = self.backend.check_runtime_updates(true);
        cx.spawn(async move |this, cx| {
            let outcome = rx.await;
            let _ = this.update(cx, |this, cx| {
                this.checking_updates = false;
                this.refresh_local_storage_info(cx);
                this.refresh_connect_info(cx);
                match outcome {
                    Ok(out) => {
                        let mut updated = Vec::new();
                        if let Some(tag) = out.llama_updated {
                            updated.push(format!("llama.cpp {tag}"));
                        }
                        if let Some(ver) = out.mlx_updated {
                            updated.push(format!("mlx-lm {ver}"));
                        }
                        if let Some(ver) = out.splash_updated {
                            updated.push(format!("Splash {ver}"));
                        }
                        if let Some(ver) = out.moeshift_updated {
                            updated.push(format!("MoEShift {ver}"));
                        }
                        if let Some(ver) = out.basalt_updated {
                            updated.push(format!("Basalt {ver}"));
                        }
                        if let Some(ver) = out.entropy_updated {
                            updated.push(format!("Entropy v{ver}"));
                        }
                        if !updated.is_empty() {
                            this.set_notice(
                                format!(
                                    "Updated {} (takes effect on next model load or chat).",
                                    updated.join(" and ")
                                ),
                                false,
                                cx,
                            );
                        } else if out.deferred_mlx_in_use {
                            this.set_notice(
                                "A newer mlx-lm update is ready and will install automatically once the loaded MLX model is unloaded.",
                                false,
                                cx,
                            );
                        } else if !out.errors.is_empty() {
                            this.set_notice(out.errors.join(" · "), true, cx);
                        } else {
                            this.set_notice("Local runtimes are up to date.", false, cx);
                        }
                    }
                    Err(_) => {
                        this.set_notice("Runtime update check cancelled.", true, cx);
                    }
                }
            });
        })
        .detach();
    }

    fn check_hf_repo(&mut self, repo: String, cx: &mut Context<Self>) {
        if !self.checking_hf.insert(repo.clone()) {
            return;
        }
        cx.notify();
        let rx = self.backend.check_model(repo.clone());
        cx.spawn(async move |this, cx| {
            let res = rx.await.unwrap_or_else(|_| Err("check cancelled".into()));
            let _ = this.update(cx, |this, cx| {
                this.checking_hf.remove(&repo);
                this.checked_hf.insert(repo, res);
                cx.notify();
            });
        })
        .detach();
    }

    fn start_download(&mut self, model: CatalogModel, cx: &mut Context<Self>) {
        match self.backend.start_download_model(model) {
            Ok(_) => {
                self.notice = None;
                cx.notify();
            }
            Err(e) => {
                self.set_notice(e, true, cx);
            }
        }
    }

    pub(super) fn enable_moeshift_from_local(
        &mut self,
        target: CatalogModel,
        source_id: String,
        select_in_available: bool,
        cx: &mut Context<Self>,
    ) {
        let setup_key = installed::model_id(&target);
        if !self.setting_up_moeshift.insert(setup_key.clone()) {
            return;
        }
        cx.notify();
        let backend = self.backend.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let res = tokio::task::spawn_blocking(move || {
                backend.enable_moeshift_from_local(target, &source_id)
            })
            .await
            .unwrap_or_else(|e| Err(format!("MoEShift setup task failed: {e}")));
            let _ = tx.send(res);
        });
        cx.spawn(async move |this, cx| {
            if let Ok(res) = rx.await {
                let _ = this.update(cx, |this, cx| {
                    this.setting_up_moeshift.remove(&setup_key);
                    match res {
                        Ok(inst) => {
                            if select_in_available {
                                this.models_selected_available =
                                    Some(AvailableSelection::Local(inst.id.clone()));
                            }
                            this.set_notice(
                                format!(
                                    "MoEShift ready using your existing {} GGUF. Click Load to prepare SSD experts and start.",
                                    inst.model.quant.label
                                ),
                                false,
                                cx,
                            );
                        }
                        Err(e) => {
                            this.set_notice(e, true, cx);
                        }
                    }
                });
            }
        })
        .detach();
    }

    pub(super) fn fetch_model_addons(&mut self, model_id: String, cx: &mut Context<Self>) {
        if self.loading_addons.insert(model_id.clone()) {
            self.fetched_addons.remove(&model_id);
            let rx = self.backend.fetch_companion_addons(model_id.clone());
            cx.spawn(async move |this, cx| {
                let res = rx
                    .await
                    .unwrap_or_else(|_| Err("Could not load add-on list.".into()));
                let _ = this.update(cx, |this, cx| {
                    this.loading_addons.remove(&model_id);
                    this.fetched_addons.insert(model_id, res);
                    cx.notify();
                });
            })
            .detach();
        }
        cx.notify();
    }

    pub(super) fn start_download_companion(
        &mut self,
        model_id: String,
        display_name: String,
        file: superviser_core::hub::RemoteFile,
        cx: &mut Context<Self>,
    ) {
        match self.backend.start_download_companion(&model_id, display_name.clone(), file) {
            Ok(_) => self.set_notice(format!("Downloading {display_name}…"), false, cx),
            Err(e) => self.set_notice(e, true, cx),
        }
    }

    pub(super) fn remove_companion_addon(
        &mut self,
        model_id: String,
        is_engram: bool,
        cx: &mut Context<Self>,
    ) {
        let backend = self.backend.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let res = tokio::task::spawn_blocking(move || {
                if is_engram {
                    backend.remove_companion_engram(&model_id)
                } else {
                    backend.remove_companion_mmproj(&model_id)
                }
            })
            .await
            .unwrap_or_else(|e| Err(format!("{e}")));
            let _ = tx.send(res);
        });
        cx.spawn(async move |this, cx| {
            let Ok(res) = rx.await else { return };
            let _ = this.update(cx, |this, cx| match res {
                Ok(true) => {
                    let what = if is_engram { "Engram table" } else { "vision projector" };
                    this.refresh_installed_companions(cx);
                    this.set_notice(format!("Removed {what}. Reload the model to apply."), false, cx);
                }
                Ok(false) => cx.notify(),
                Err(e) => this.set_notice(e, true, cx),
            });
        })
        .detach();
    }

    fn request_load_model(&mut self, model_id: String, model_name: String, cx: &mut Context<Self>) {
        match self.backend.app.room_for(&model_id) {
            Ok(room) if room.fits => {
                self.dispatch_load(model_id, Vec::new(), cx);
            }
            Ok(room) => {
                let loaded = self.backend.app.models();
                let unload_names: Vec<String> = room
                    .unload
                    .iter()
                    .map(|id| {
                        loaded
                            .iter()
                            .find(|m| &m.id == id)
                            .map(|m| m.name.clone())
                            .unwrap_or_else(|| id.clone())
                    })
                    .collect();
                self.pending_load = Some(PendingLoad {
                    model_id,
                    model_name,
                    unload_ids: room.unload,
                    unload_names,
                });
                cx.notify();
            }
            Err(e) => {
                self.set_notice(format!("{e:#}"), true, cx);
            }
        }
    }

    fn dispatch_load(
        &mut self,
        model_id: String,
        unload_first: Vec<String>,
        cx: &mut Context<Self>,
    ) {
        self.pending_load = None;
        self.notice = None;
        let rx = self.backend.load_model(model_id, unload_first);
        cx.notify();
        cx.spawn(async move |this, cx| {
            if let Ok(Err(err)) = rx.await {
                let _ = this.update(cx, |this, cx| {
                    this.set_notice(err, true, cx);
                });
            }
        })
        .detach();
    }

    fn dispatch_unload(&mut self, model_id: Option<String>, cx: &mut Context<Self>) {
        let rx = self.backend.unload_model(model_id);
        cx.spawn(async move |this, cx| {
            let _ = rx.await;
            let _ = this.update(cx, |_, cx| cx.notify());
        })
        .detach();
    }

    fn trigger_rescan(&mut self, cx: &mut Context<Self>) {
        if self.rescanning {
            return;
        }
        self.rescanning = true;
        cx.notify();
        let app = self.backend.app.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let _ = tokio::task::spawn_blocking(move || app.rescan_and_notify()).await;
            let _ = tx.send(());
        });
        cx.spawn(async move |this, cx| {
            let _ = rx.await;
            let _ = this.update(cx, |this, cx| {
                this.rescanning = false;
                cx.notify();
            });
        })
        .detach();
    }

    fn start_editing_project(
        &mut self,
        project: Project,
        initial_tab: ProjectEditorTab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let name_val = project.name.clone();
        let hosts_val = project.allowed_hosts.join(", ");
        let allowed_cmds_val = project.allowed_commands.join(", ");
        let programs_val = project.blocked_programs.join(", ");
        let hidden_paths_val = project.hidden_paths.join(", ");
        let protected_paths_val = project.write_protected_paths.join(", ");
        let done_check_val = project.done_check_command.clone();
        let worktree_setup_val = project.worktree_setup_command.clone();
        let gh_account_val = project.gh_account.clone();
        let custom_prompt_val = project.custom_system_prompt.clone();

        let name_input = cx.new(|cx| {
            let mut s = InputState::new(window, cx).placeholder("Project name");
            s.set_value(name_val, window, cx);
            s
        });
        let hosts_input = cx.new(|cx| {
            let mut s = InputState::new(window, cx).placeholder("e.g. api.internal.company.com");
            s.set_value(hosts_val, window, cx);
            s
        });
        let allowed_commands_input = cx.new(|cx| {
            let mut s =
                InputState::new(window, cx).placeholder("e.g. npm test, cargo check, pytest");
            s.set_value(allowed_cmds_val, window, cx);
            s
        });
        let programs_input = cx.new(|cx| {
            let mut s = InputState::new(window, cx).placeholder("e.g. ssh, docker, sudo");
            s.set_value(programs_val, window, cx);
            s
        });
        let hidden_paths_input = cx.new(|cx| {
            let mut s = InputState::new(window, cx).placeholder("e.g. .env, .env.*, *.pem, secrets/");
            s.set_value(hidden_paths_val, window, cx);
            s
        });
        let write_protected_paths_input = cx.new(|cx| {
            let mut s = InputState::new(window, cx)
                .placeholder("e.g. tests/, .github/workflows/, CODEOWNERS");
            s.set_value(protected_paths_val, window, cx);
            s
        });
        let done_check_input = cx.new(|cx| {
            let mut s = InputState::new(window, cx)
                .placeholder("Optional command run before finishing (e.g. cargo test, npm test)");
            s.set_value(done_check_val, window, cx);
            s
        });
        let worktree_setup_input = cx.new(|cx| {
            let mut s = InputState::new(window, cx)
                .placeholder("Optional command run when a new thread worktree starts (e.g. pnpm install)");
            s.set_value(worktree_setup_val, window, cx);
            s
        });
        let gh_account_input = cx.new(|cx| {
            let mut s = InputState::new(window, cx)
                .placeholder("Default `gh` account (or username e.g. my-work-handle)");
            s.set_value(gh_account_val, window, cx);
            s
        });
        let script_name_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Label (e.g. Dev server)")
        });
        let script_cmd_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Shell command (e.g. pnpm dev)")
        });
        let custom_prompt_input = cx.new(|cx| {
            let mut s = TextareaState::new(window, cx)
                .placeholder("")
                .rows(3)
                .auto_grow(3, 8);
            s.set_value(custom_prompt_val, window, cx);
            s
        });
        let proj_mem_raw = String::new();
        let proj_mem_notes = Vec::new();
        let memory_add_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Add a durable fact about this project (Enter to save)…")
        });
        let memory_edit_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("Edit project memory note…"));
        let memory_raw_input = cx.new(|cx| {
            TextareaState::new(window, cx)
                .placeholder("# Project Memory\n\n- Build command: …")
                .rows(8)
                .auto_grow(8, 20)
        });

        let name_sub = cx.subscribe_in(
            &name_input,
            window,
            |this, _, event: &InputEvent, window, cx| {
                match event {
                    InputEvent::Change => cx.notify(),
                    InputEvent::PressEnter { .. } => this.save_editing_project(window, cx),
                    _ => {}
                }
            },
        );
        let hosts_sub = cx.subscribe_in(
            &hosts_input,
            window,
            |this, _, event: &InputEvent, window, cx| match event {
                InputEvent::Change => cx.notify(),
                InputEvent::PressEnter { .. } => this.save_editing_project(window, cx),
                _ => {}
            },
        );
        let allowed_cmds_sub = cx.subscribe_in(
            &allowed_commands_input,
            window,
            |this, _, event: &InputEvent, window, cx| match event {
                InputEvent::Change => cx.notify(),
                InputEvent::PressEnter { .. } => this.save_editing_project(window, cx),
                _ => {}
            },
        );
        let programs_sub = cx.subscribe_in(
            &programs_input,
            window,
            |this, _, event: &InputEvent, window, cx| match event {
                InputEvent::Change => cx.notify(),
                InputEvent::PressEnter { .. } => this.save_editing_project(window, cx),
                _ => {}
            },
        );
        let hidden_paths_sub = cx.subscribe_in(
            &hidden_paths_input,
            window,
            |this, _, event: &InputEvent, window, cx| match event {
                InputEvent::Change => cx.notify(),
                InputEvent::PressEnter { .. } => this.save_editing_project(window, cx),
                _ => {}
            },
        );
        let protected_paths_sub = cx.subscribe_in(
            &write_protected_paths_input,
            window,
            |this, _, event: &InputEvent, window, cx| match event {
                InputEvent::Change => cx.notify(),
                InputEvent::PressEnter { .. } => this.save_editing_project(window, cx),
                _ => {}
            },
        );
        let done_check_sub = cx.subscribe_in(
            &done_check_input,
            window,
            |this, _, event: &InputEvent, window, cx| match event {
                InputEvent::Change => cx.notify(),
                InputEvent::PressEnter { .. } => this.save_editing_project(window, cx),
                _ => {}
            },
        );
        let worktree_setup_sub = cx.subscribe_in(
            &worktree_setup_input,
            window,
            |this, _, event: &InputEvent, window, cx| match event {
                InputEvent::Change => cx.notify(),
                InputEvent::PressEnter { .. } => this.save_editing_project(window, cx),
                _ => {}
            },
        );
        let gh_account_sub = cx.subscribe_in(
            &gh_account_input,
            window,
            |this, _, event: &InputEvent, window, cx| match event {
                InputEvent::Change => cx.notify(),
                InputEvent::PressEnter { .. } => this.save_editing_project(window, cx),
                _ => {}
            },
        );
        let script_name_sub = cx.subscribe_in(
            &script_name_input,
            window,
            |_this, _, event: &InputEvent, _window, cx| {
                if matches!(event, InputEvent::Change) {
                    cx.notify();
                }
            },
        );
        let script_cmd_sub = cx.subscribe_in(
            &script_cmd_input,
            window,
            |this, _, event: &InputEvent, window, cx| match event {
                InputEvent::Change => cx.notify(),
                InputEvent::PressEnter { .. } => this.add_project_editor_script(window, cx),
                _ => {}
            },
        );
        let custom_prompt_sub = cx.subscribe_in(
            &custom_prompt_input,
            window,
            |_this, _, event: &InputEvent, _window, cx| {
                if matches!(event, InputEvent::Change) {
                    cx.notify();
                }
            },
        );
        let memory_add_sub = cx.subscribe_in(
            &memory_add_input,
            window,
            |this, _, event: &InputEvent, window, cx| match event {
                InputEvent::Change => cx.notify(),
                InputEvent::PressEnter { .. } => {
                    this.add_project_editor_memory_note(window, cx);
                }
                _ => {}
            },
        );
        let memory_edit_sub = cx.subscribe_in(
            &memory_edit_input,
            window,
            |this, _, event: &InputEvent, window, cx| match event {
                InputEvent::Change => cx.notify(),
                InputEvent::PressEnter { .. } => {
                    this.save_project_editor_memory_edit(window, cx);
                }
                _ => {}
            },
        );
        let memory_raw_sub = cx.subscribe_in(
            &memory_raw_input,
            window,
            |_this, _, event: &InputEvent, _window, cx| {
                if matches!(event, InputEvent::Change) {
                    cx.notify();
                }
            },
        );

        let project_id = project.id.clone();
        let main_dir = project.main().to_path_buf();
        let initial_choices = vec![
            sandbox::Choice {
                isolation: Isolation::MacosSandbox,
                label: "macOS sandbox",
                unavailable: None,
                setup: None,
            },
            sandbox::Choice {
                isolation: Isolation::LinuxVm,
                label: "Linux VM",
                unavailable: (project.isolation != Isolation::LinuxVm)
                    .then(|| "Checking availability…".to_string()),
                setup: None,
            },
        ];

        let original = project.clone();
        self.editing_project = Some(ProjectEditor {
            project,
            original,
            tab: initial_tab,
            scroll_handle: ScrollHandle::new(),
            show_common_dirs_detail: false,
            name_input,
            hosts_input,
            allowed_commands_input,
            programs_input,
            hidden_paths_input,
            write_protected_paths_input,
            done_check_input,
            worktree_setup_input,
            gh_account_input,
            script_name_input,
            script_cmd_input,
            script_kind: superviser_core::project::ProjectScriptKind::Custom,
            detected_check_cmd: None,
            custom_prompt_input,
            memory_notes: proj_mem_notes,
            memory_raw: proj_mem_raw,
            memory_raw_mode: false,
            memory_add_input,
            memory_edit_index: None,
            memory_edit_input,
            memory_raw_input,
            confirm_clear_memory: false,
            isolation_choices: initial_choices,
            mcp_servers: Vec::new(),
            _subs: vec![
                name_sub,
                hosts_sub,
                allowed_cmds_sub,
                programs_sub,
                hidden_paths_sub,
                protected_paths_sub,
                done_check_sub,
                worktree_setup_sub,
                gh_account_sub,
                script_name_sub,
                script_cmd_sub,
                custom_prompt_sub,
                memory_add_sub,
                memory_edit_sub,
                memory_raw_sub,
            ],
        });
        self.confirm_delete_project = None;
        self.pending_related_core_folder_warning = None;
        cx.notify();

        // Probe sandbox choices, OpenCode MCP servers, auto-detected check command, and project
        // MEMORY.md off the UI thread.
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let res = tokio::task::spawn_blocking(move || {
                let choices = sandbox::choices(&main_dir);
                let mut mcp_servers: Vec<String> = opencode::mcp_servers()
                    .into_iter()
                    .map(|s| s.name)
                    .collect();
                let entropy_cfg =
                    superviser_backend::agent::load_project_entropy_config(&main_dir).config;
                for name in entropy_cfg.mcp.keys() {
                    if !mcp_servers.iter().any(|existing| existing == name) {
                        mcp_servers.push(name.clone());
                    }
                }
                let detected_check = superviser_backend::agent::detected_post_edit_check(&main_dir);
                let mem_path = superviser_backend::memory::project_memory_path(&main_dir);
                let mem_raw =
                    superviser_backend::memory::load_memory_file(&mem_path).unwrap_or_default();
                let mem_notes = superviser_backend::memory::parse_memory_notes(&mem_raw);
                (choices, mcp_servers, detected_check, mem_raw, mem_notes)
            })
            .await;
            if let Ok(res) = res {
                let _ = tx.send(res);
            }
        });
        cx.spawn_in(window, async move |this, cx| {
            if let Ok((choices, mcp_servers, detected_check, mem_raw, mem_notes)) = rx.await {
                let _ = this.update_in(cx, |this, window, cx| {
                    if let Some(ed) = &mut this.editing_project
                        && ed.project.id == project_id
                    {
                        ed.isolation_choices = choices;
                        ed.mcp_servers = mcp_servers;
                        ed.detected_check_cmd = detected_check;
                        let was_clean = !ed.memory_raw_mode
                            || ed.memory_raw_input.read(cx).value().trim() == ed.memory_raw.trim();
                        ed.memory_raw = mem_raw.clone();
                        ed.memory_notes = mem_notes;
                        if was_clean {
                            ed.memory_raw_input.update(cx, |s, cx| {
                                s.set_value(mem_raw, window, cx);
                            });
                        }
                        cx.notify();
                    }
                });
            }
        })
        .detach();
    }

    pub(super) fn save_editing_project_with_memory(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(ed) = self.editing_project.as_ref() else {
            return;
        };
        let save_raw_mem = ed.is_memory_raw_dirty(cx);
        let save_project_fields = ed.is_project_fields_dirty(cx);
        if save_raw_mem {
            self.save_project_editor_memory_raw(window, cx);
        }
        if save_project_fields || !save_raw_mem {
            self.save_editing_project(window, cx);
        }
    }

    pub(super) fn add_project_editor_script(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(ed) = self.editing_project.as_mut() else {
            return;
        };
        let command = ed.script_cmd_input.read(cx).value().trim().to_string();
        if command.is_empty() {
            return;
        }
        let raw_name = ed.script_name_input.read(cx).value().trim().to_string();
        let name = if raw_name.is_empty() {
            command.clone()
        } else {
            raw_name
        };
        let kind = ed.script_kind;
        ed.project.scripts.push(superviser_core::project::ProjectScript {
            name,
            command,
            kind,
        });
        superviser_core::project::normalize_project_scripts(&mut ed.project.scripts);
        ed.script_name_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        ed.script_cmd_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        cx.notify();
    }

    pub(super) fn add_global_script(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let command = self
            .global_script_cmd_input
            .read(cx)
            .value()
            .trim()
            .to_string();
        if command.is_empty() {
            return;
        }
        let raw_name = self
            .global_script_name_input
            .read(cx)
            .value()
            .trim()
            .to_string();
        let name = if raw_name.is_empty() {
            command.clone()
        } else {
            raw_name
        };
        let kind = self.global_script_kind;
        let mut scripts = self.backend.app.global_scripts();
        scripts.push(superviser_core::project::ProjectScript {
            name,
            command,
            kind,
        });
        match self.backend.app.set_global_scripts(scripts) {
            Ok(_) => {
                self.global_script_name_input
                    .update(cx, |s, cx| s.set_value("", window, cx));
                self.global_script_cmd_input
                    .update(cx, |s, cx| s.set_value("", window, cx));
                self.set_notice("Added global run command.", false, cx);
            }
            Err(e) => self.set_notice(format!("{e:#}"), true, cx),
        }
    }

    pub(super) fn remove_global_script(&mut self, idx: usize, cx: &mut Context<Self>) {
        let mut scripts = self.backend.app.global_scripts();
        if idx >= scripts.len() {
            return;
        }
        scripts.remove(idx);
        match self.backend.app.set_global_scripts(scripts) {
            Ok(_) => self.set_notice("Removed global run command.", false, cx),
            Err(e) => self.set_notice(format!("{e:#}"), true, cx),
        }
    }

    pub(super) fn cycle_global_script_kind(&mut self, idx: usize, cx: &mut Context<Self>) {
        let mut scripts = self.backend.app.global_scripts();
        let Some(script) = scripts.get_mut(idx) else {
            return;
        };
        script.kind = script.kind.next();
        if let Err(e) = self.backend.app.set_global_scripts(scripts) {
            self.set_notice(format!("{e:#}"), true, cx);
        } else {
            cx.notify();
        }
    }

    pub(super) fn refresh_worktree_summary(&mut self, cx: &mut Context<Self>) {
        if self.worktree_summary_loading {
            return;
        }
        self.worktree_summary_loading = true;
        let app = self.backend.app.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn_blocking(move || {
            let _ = tx.send(app.worktree_storage_summary());
        });
        cx.spawn(async move |this, cx| {
            if let Ok(summary) = rx.await {
                let _ = this.update(cx, |this, cx| {
                    this.worktree_summary = Some(summary);
                    this.worktree_summary_loading = false;
                    cx.notify();
                });
            }
        })
        .detach();
    }

    pub(super) fn set_worktree_auto_cleanup_days(
        &mut self,
        days: Option<u32>,
        cx: &mut Context<Self>,
    ) {
        if let Err(e) = self.backend.app.set_worktree_auto_cleanup_days(days) {
            self.set_notice(format!("{e:#}"), true, cx);
            return;
        }
        self.worktree_summary = None;
        self.refresh_worktree_summary(cx);
        cx.notify();
    }

    pub(super) fn set_worktree_cleanup_skip_dirty(
        &mut self,
        skip_dirty: bool,
        cx: &mut Context<Self>,
    ) {
        if let Err(e) = self.backend.app.set_worktree_cleanup_skip_dirty(skip_dirty) {
            self.set_notice(format!("{e:#}"), true, cx);
            return;
        }
        cx.notify();
    }

    pub(super) fn run_worktree_cleanup_now(&mut self, cx: &mut Context<Self>) {
        if self.worktree_cleanup_running {
            return;
        }
        self.worktree_cleanup_running = true;
        self.worktree_cleanup_notice = None;
        cx.notify();
        let app = self.backend.app.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let report = app.cleanup_archived_worktrees(true, false).await;
            let _ = tx.send(report);
        });
        cx.spawn(async move |this, cx| {
            let report = rx.await.ok();
            let _ = this.update(cx, |this, cx| {
                this.worktree_cleanup_running = false;
                if let Some(r) = report {
                    let total_removed = r.removed_worktrees + r.removed_orphans;
                    let mut msg = if total_removed > 0 {
                        format!(
                            "Removed {total_removed} worktree{} (freed {}).",
                            if total_removed == 1 { "" } else { "s" },
                            crate::format::format_bytes_compact(r.reclaimed_bytes)
                        )
                    } else {
                        "No archived worktrees were eligible for cleanup.".to_string()
                    };
                    if r.skipped_dirty > 0 {
                        msg.push_str(&format!(
                            " Skipped {} with uncommitted/unpushed changes.",
                            r.skipped_dirty
                        ));
                    }
                    if r.skipped_active > 0 {
                        msg.push_str(&format!(" Skipped {} active.", r.skipped_active));
                    }
                    if !r.errors.is_empty() {
                        msg.push_str(&format!(" ({} error(s))", r.errors.len()));
                    }
                    this.worktree_cleanup_notice = Some(msg);
                }
                this.worktree_summary = None;
                this.refresh_worktree_summary(cx);
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn scan_t3_code_userdata(&mut self, cx: &mut Context<Self>) {
        if self.t3_import_busy {
            return;
        }
        let Some(dir) = superviser_backend::default_t3_userdata_dir() else {
            self.t3_import_notice = Some((
                "Could not determine home directory for ~/.t3/userdata.".to_string(),
                true,
            ));
            cx.notify();
            return;
        };
        self.t3_import_busy = true;
        self.t3_import_notice = None;
        cx.notify();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn_blocking(move || {
            let res = superviser_backend::inspect_t3_userdata(&dir).map_err(|e| format!("{e:#}"));
            let _ = tx.send(res);
        });
        cx.spawn(async move |this, cx| {
            let res = rx
                .await
                .unwrap_or_else(|_| Err("T3 Code scan cancelled.".to_string()));
            let _ = this.update(cx, |this, cx| {
                this.t3_import_busy = false;
                match res {
                    Ok(preview) => {
                        this.t3_import_preview = Some(preview);
                        this.t3_import_notice = None;
                    }
                    Err(e) => {
                        this.t3_import_preview = None;
                        this.t3_import_notice = Some((e, true));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn run_t3_code_import(&mut self, cx: &mut Context<Self>) {
        if self.t3_import_busy {
            return;
        }
        let Some(dir) = self
            .t3_import_preview
            .as_ref()
            .map(|p| p.userdata_dir.clone())
            .or_else(superviser_backend::default_t3_userdata_dir)
        else {
            self.t3_import_notice = Some((
                "T3 Code userdata folder not found.".to_string(),
                true,
            ));
            cx.notify();
            return;
        };
        let options = self.t3_import_options;
        let app = self.backend.app.clone();
        self.t3_import_busy = true;
        self.t3_import_notice = None;
        cx.notify();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn_blocking(move || {
            let res = superviser_backend::import_from_t3_code(&app, &dir, options)
                .map_err(|e| format!("{e:#}"));
            let _ = tx.send(res);
        });
        cx.spawn(async move |this, cx| {
            let res = rx
                .await
                .unwrap_or_else(|_| Err("T3 Code import cancelled.".to_string()));
            let _ = this.update(cx, |this, cx| {
                this.t3_import_busy = false;
                match res {
                    Ok(r) => {
                        let mut parts = Vec::new();
                        if r.usage_buckets_imported > 0 {
                            parts.push(format!("{} usage bucket(s)", r.usage_buckets_imported));
                        }
                        if r.projects_added > 0 {
                            parts.push(format!("{} new project(s)", r.projects_added));
                        }
                        if r.threads_imported > 0 || r.threads_updated > 0 {
                            parts.push(format!(
                                "{} thread(s) ({} new, {} updated, {} msgs)",
                                r.threads_imported + r.threads_updated,
                                r.threads_imported,
                                r.threads_updated,
                                r.messages_imported
                            ));
                        }
                        if !r.settings_applied.is_empty() {
                            parts.push(r.settings_applied.join(", "));
                        }
                        let msg = if parts.is_empty() {
                            "Import finished — nothing new to import.".to_string()
                        } else {
                            format!("Imported from T3 Code: {}.", parts.join(" · "))
                        };
                        this.t3_import_notice = Some((msg, false));
                    }
                    Err(e) => {
                        this.t3_import_notice = Some((format!("Import failed: {e}"), true));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn save_editing_project(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(editor) = self.editing_project.as_ref() else {
            return;
        };
        let mut project = editor.project.clone();
        project.name = editor.name_input.read(cx).value().trim().to_string();
        project.allowed_hosts = split_tokens(&editor.hosts_input.read(cx).value());
        project.allowed_commands = split_comma_list(&editor.allowed_commands_input.read(cx).value());
        project.blocked_programs = split_tokens(&editor.programs_input.read(cx).value());
        project.hidden_paths = split_comma_list(&editor.hidden_paths_input.read(cx).value());
        project.write_protected_paths =
            split_comma_list(&editor.write_protected_paths_input.read(cx).value());
        project.done_check_command = editor.done_check_input.read(cx).value().trim().to_string();
        project.worktree_setup_command =
            editor.worktree_setup_input.read(cx).value().trim().to_string();
        project.gh_account = editor
            .gh_account_input
            .read(cx)
            .value()
            .trim()
            .trim_start_matches('@')
            .to_string();
        project.custom_system_prompt = editor.custom_prompt_input.read(cx).value().trim().to_string();

        let app = self.backend.app.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let app_save = app.clone();
            let res = tokio::task::spawn_blocking(move || app_save.save_project(project))
                .await
                .map_err(|e| anyhow::anyhow!("saving project failed: {e}"))
                .and_then(|r| r);
            if res.is_ok() {
                app.sync_judge().await;
            }
            let _ = tx.send(res.map_err(|e| format!("{e:#}")));
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(res) = rx.await else {
                return;
            };
            let _ = this.update_in(cx, |this, window, cx| {
                match res {
                    Ok(saved) => {
                        if let Some(ed) = this.editing_project.as_mut()
                            && ed.project.id == saved.id
                        {
                            ed.project = saved.clone();
                            ed.original = saved.clone();
                            let name_val = saved.name.clone();
                            let hosts_val = saved.allowed_hosts.join(", ");
                            let allowed_cmds_val = saved.allowed_commands.join(", ");
                            let programs_val = saved.blocked_programs.join(", ");
                            let hidden_paths_val = saved.hidden_paths.join(", ");
                            let protected_paths_val = saved.write_protected_paths.join(", ");
                            let done_check_val = saved.done_check_command.clone();
                            let wt_setup_val = saved.worktree_setup_command.clone();
                            let custom_prompt_val = saved.custom_system_prompt.clone();
                            ed.name_input
                                .update(cx, |s, cx| s.set_value(name_val, window, cx));
                            ed.hosts_input
                                .update(cx, |s, cx| s.set_value(hosts_val, window, cx));
                            ed.allowed_commands_input
                                .update(cx, |s, cx| s.set_value(allowed_cmds_val, window, cx));
                            ed.programs_input
                                .update(cx, |s, cx| s.set_value(programs_val, window, cx));
                            ed.hidden_paths_input
                                .update(cx, |s, cx| s.set_value(hidden_paths_val, window, cx));
                            ed.write_protected_paths_input
                                .update(cx, |s, cx| s.set_value(protected_paths_val, window, cx));
                            ed.done_check_input
                                .update(cx, |s, cx| s.set_value(done_check_val, window, cx));
                            ed.worktree_setup_input
                                .update(cx, |s, cx| s.set_value(wt_setup_val, window, cx));
                            ed.custom_prompt_input
                                .update(cx, |s, cx| s.set_value(custom_prompt_val, window, cx));
                        }
                        this.pending_related_core_folder_warning = None;
                        this.set_notice(format!("Saved {}.", saved.name), false, cx);
                    }
                    Err(msg) => {
                        this.set_notice(msg, true, cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub fn show_notice(&mut self, msg: String, is_error: bool, cx: &mut Context<Self>) {
        self.set_notice(msg, is_error, cx);
    }

    fn copy_text(&mut self, field: impl Into<String>, text: String, cx: &mut Context<Self>) {
        let field = field.into();
        self.copied_field_gen = self.copied_field_gen.wrapping_add(1);
        let copy_gen = self.copied_field_gen;
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        self.copied_field = Some(field);
        cx.notify();
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(std::time::Duration::from_secs(2))
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.copied_field_gen == copy_gen {
                    this.copied_field = None;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn refresh_live_free_memory(&mut self, cx: &mut Context<Self>) {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let free = tokio::task::spawn_blocking(|| {
                superviser_core::hardware::SystemMemorySnapshot::detect()
                    .map(|s| s.reclaimable_free())
            })
            .await
            .ok()
            .flatten();
            let _ = tx.send(free);
        });
        cx.spawn(async move |this, cx| {
            if let Ok(free) = rx.await {
                let _ = this.update(cx, |this, cx| {
                    this.live_free_memory_bytes = free;
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn render_memory_reserve_popover(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let is_dark = cx.theme().mode == ThemeMode::Dark;
        let p = palette(is_dark);
        let hw = self.backend.app.hardware.clone();
        let eff_hw = self.backend.app.effective_hardware();
        let model_hw = self.backend.app.model_hardware();
        let reserve_gb = self.backend.app.effective_reserved_ram_gb();
        let custom_reserve = self.backend.app.reserved_ram_gb().is_some();
        let options = hw.reserve_options();
        let free_mem = self.live_free_memory_bytes;

        let installed = self.backend.app.installed();
        let loaded = self.backend.app.models();
        let running_models: Vec<(String, String, u64, Option<Fit>)> = loaded
            .iter()
            .filter_map(|m| {
                let LoadState::Running { context } = m.state else {
                    return None;
                };
                let inst = installed.iter().find(|i| i.id == m.id);
                let fit = inst.and_then(|i| self.backend.app.fit(&i.model));
                Some((m.id.clone(), m.name.clone(), context, fit))
            })
            .collect();

        let over_budget_model = running_models
            .iter()
            .find(|(_, _, _, fit)| fit.is_none())
            .cloned();
        let context_shift_model = running_models
            .iter()
            .find_map(|(id, name, running_ctx, fit)| {
                let f = fit.as_ref()?;
                (f.context != *running_ctx).then(|| (id.clone(), name.clone(), *running_ctx, f.context))
            });

        let trigger_label: SharedString = if let Some(vram) = hw.vram_total {
            format!(
                "Reserve {} GB · {} VRAM",
                reserve_gb,
                whole_gib(vram)
            )
            .into()
        } else {
            format!("Reserve {} GB · {} AI", reserve_gb, gib(model_hw.model_budget)).into()
        };

        let dot_color = if over_budget_model.is_some() {
            p.warn
        } else if custom_reserve || context_shift_model.is_some() {
            p.accent
        } else {
            p.good
        };

        let judge_bytes = eff_hw
            .model_budget
            .saturating_sub(model_hw.model_budget);
        let ai_bytes = model_hw.model_budget;
        let reserved_bytes = hw
            .total_memory
            .saturating_sub(ai_bytes.saturating_add(judge_bytes));
        let total_f = hw.total_memory.max(1) as f32;
        let ai_share = (ai_bytes as f32 / total_f).clamp(0.0, 1.0);
        let judge_share = (judge_bytes as f32 / total_f).clamp(0.0, 1.0);
        let reserved_share = (1.0 - ai_share - judge_share).max(0.0);

        // Live catalog fit count + token context window estimates so users immediately see how
        // this knob filters Discover and sizes context windows.
        // Only compute when the popover is open so background/download repaints stay cheap.
        let context_target = self.backend.app.context_target();
        let (fitting_count, total_catalog_count, focus_model, preset_contexts, context_preview_rows) =
            if self.show_memory_reserve_popover {
                let offers = self.backend.app.catalog_offers();
                let fitting = Catalog::group_offers(&offers).len();
                let names: HashSet<String> = self
                    .backend
                    .app
                    .catalog
                    .models
                    .iter()
                    .filter(|m| match m.format {
                        ModelFormat::Gguf => true,
                        ModelFormat::Mlx => mlx::is_supported_platform(),
                        ModelFormat::Splash => hw.splash_supported,
                        ModelFormat::Moeshift => moeshift::is_supported_platform(),
                        ModelFormat::Basalt => hw.basalt_supported,
                    })
                    .map(|m| m.name.to_ascii_lowercase())
                    .collect();

                let running_ctx_map: HashMap<String, u64> = running_models
                    .iter()
                    .map(|(id, _, ctx, _)| (id.clone(), *ctx))
                    .collect();

                // Pick the single focus model shown inside each preset tile (selected local →
                // selected Discover catalog → running → first installed → top catalog offer).
                let selected_local = match &self.models_selected_available {
                    Some(AvailableSelection::Local(id)) if self.models_view == ModelsView::Available => {
                        installed.iter().find(|i| i.id == *id)
                    }
                    _ => None,
                };
                let selected_catalog = match &self.models_selected_discover {
                    Some(DiscoverSelection::Catalog(key)) if self.models_view == ModelsView::Discover => {
                        offers
                            .iter()
                            .find(|o| o.model.name.eq_ignore_ascii_case(key))
                            .map(|o| o.model.clone())
                            .or_else(|| {
                                self.backend
                                    .app
                                    .catalog
                                    .models
                                    .iter()
                                    .find(|m| {
                                        m.name.eq_ignore_ascii_case(key)
                                            && match m.format {
                                                ModelFormat::Gguf => true,
                                                ModelFormat::Mlx => mlx::is_supported_platform(),
                                                ModelFormat::Splash => hw.splash_supported,
                                                ModelFormat::Moeshift => moeshift::is_supported_platform(),
                                                ModelFormat::Basalt => hw.basalt_supported,
                                            }
                                    })
                                    .cloned()
                            })
                    }
                    _ => None,
                };
                let first_running = running_models
                    .first()
                    .and_then(|(id, _, _, _)| installed.iter().find(|i| i.id == *id));

                let focus: Option<(String, CatalogModel)> = selected_local
                    .map(|i| (i.model.name.clone(), i.model.clone()))
                    .or_else(|| selected_catalog.clone().map(|m| (m.name.clone(), m)))
                    .or_else(|| first_running.map(|i| (i.model.name.clone(), i.model.clone())))
                    .or_else(|| {
                        installed
                            .first()
                            .map(|i| (i.model.name.clone(), i.model.clone()))
                    })
                    .or_else(|| {
                        offers
                            .first()
                            .map(|o| (o.model.name.clone(), o.model.clone()))
                    });

                let per_preset: Vec<Option<ContextEstimate>> = options
                    .iter()
                    .map(|opt| {
                        let target_val = (!opt.is_system_min).then_some(opt.reserve_gb);
                        focus.as_ref().map(|(_, m)| {
                            self.backend
                                .app
                                .estimate_context_for_reserve(m, target_val)
                        })
                    })
                    .collect();

                // Build up to 4 preview rows: running models first, then selected model, then
                // other installed models (or top catalog offers if none installed).
                let mut rows: Vec<(String, ContextEstimate, Option<u64>, bool, bool)> = Vec::new();
                let mut seen_names: HashSet<String> = HashSet::new();
                let focus_name_lc = focus.as_ref().map(|(n, _)| n.to_ascii_lowercase());

                let mut push_model =
                    |name: &str, model: &CatalogModel, running_ctx: Option<u64>| -> usize {
                        if rows.len() >= 4 {
                            return rows.len();
                        }
                        let key = name.to_ascii_lowercase();
                        if !seen_names.insert(key.clone()) {
                            return rows.len();
                        }
                        let est = self.backend.app.estimate_context(model);
                        let is_focus = focus_name_lc.as_deref() == Some(key.as_str());
                        rows.push((
                            name.to_string(),
                            est,
                            running_ctx,
                            running_ctx.is_some(),
                            is_focus,
                        ));
                        rows.len()
                    };

                let mut count = 0usize;
                for (id, _, ctx, _) in &running_models {
                    if let Some(inst) = installed.iter().find(|i| i.id == *id) {
                        count = push_model(&inst.model.name, &inst.model, Some(*ctx));
                    }
                }
                if let Some(inst) = selected_local {
                    count = push_model(
                        &inst.model.name,
                        &inst.model,
                        running_ctx_map.get(&inst.id).copied(),
                    );
                } else if let Some(ref cat) = selected_catalog {
                    count = push_model(&cat.name, cat, None);
                }
                for inst in &installed {
                    count = push_model(
                        &inst.model.name,
                        &inst.model,
                        running_ctx_map.get(&inst.id).copied(),
                    );
                }
                if count == 0 {
                    for offer in &offers {
                        if push_model(&offer.model.name, &offer.model, None) >= 3 {
                            break;
                        }
                    }
                }

                (fitting, names.len(), focus, per_preset, rows)
            } else {
                (0, 0, None, Vec::new(), Vec::new())
            };

        let active_summary = options
            .iter()
            .min_by_key(|o| o.reserve_gb.abs_diff(reserve_gb))
            .map(|o| o.summary)
            .unwrap_or("Controls how much memory stays free for other apps.");

        let view = cx.entity().downgrade();
        let view_open = view.clone();
        let backend = self.backend.clone();

        Popover::new("settings-memory-reserve-popover")
            .anchor(Anchor::TopRight)
            .arrow(true)
            .open(self.show_memory_reserve_popover)
            .on_open_change(move |open, _window, cx| {
                let open = *open;
                if let Some(v) = view_open.upgrade() {
                    v.update(cx, |this, cx| {
                        this.show_memory_reserve_popover = open;
                        if open {
                            this.refresh_live_free_memory(cx);
                        }
                        cx.notify();
                    });
                }
            })
            .trigger(MemoryReserveTrigger {
                label: trigger_label,
                dot_color,
                text_color: if over_budget_model.is_some() {
                    p.warn
                } else {
                    p.text
                },
                muted_color: p.muted,
                bg_color: p.panel,
                border_color: if over_budget_model.is_some() {
                    p.warn.opacity(0.6)
                } else if custom_reserve {
                    p.accent.opacity(0.45)
                } else {
                    p.line
                },
                hover_bg: p.chip,
                tooltip: "Reserve RAM for other apps — controls Discover model fit and maximizes context automatically".into(),
                selected: self.show_memory_reserve_popover,
            })
            .content(move |_state, _window, cx| {
                let pop_state = cx.entity().downgrade();
                let view_inner = view.clone();
                let backend_inner = backend.clone();
                let options_inner = options.clone();
                let over_budget = over_budget_model.clone();
                let ctx_shift = context_shift_model.clone();
                let focus_name_inner = focus_model.as_ref().map(|(n, _)| n.clone());
                let preset_contexts_inner = preset_contexts.clone();
                let context_rows_inner = context_preview_rows.clone();
                let has_discrete = hw.has_discrete_gpu();

                v_flex()
                    .w(px(384.0))
                    .gap_3()
                    .child(
                        h_flex()
                            .justify_between()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .text_color(p.text)
                                    .child("Reserve for other apps"),
                            )
                            .child(
                                div()
                                    .text_size(px(11.0))
                                    .text_color(p.muted)
                                    .child(match free_mem {
                                        Some(free) => format!(
                                            "{} total · {} free",
                                            whole_gib(hw.total_memory),
                                            gib(free)
                                        ),
                                        None => format!("{} total", whole_gib(hw.total_memory)),
                                    }),
                            ),
                    )
                    // Proportional memory allocation bar
                    .when(!has_discrete, |col| {
                        col.child(
                            v_flex()
                                .gap_1()
                                .child(
                                    h_flex()
                                        .w_full()
                                        .h(px(8.0))
                                        .rounded_full()
                                        .overflow_hidden()
                                        .bg(p.chip)
                                        .gap(px(1.5))
                                        .when(ai_share > 0.0, |bar| {
                                            bar.child(
                                                div()
                                                    .h_full()
                                                    .w(gpui_kit::relative(ai_share))
                                                    .bg(p.accent),
                                            )
                                        })
                                        .when(judge_share > 0.0, |bar| {
                                            bar.child(
                                                div()
                                                    .h_full()
                                                    .w(gpui_kit::relative(judge_share))
                                                    .bg(p.warn),
                                            )
                                        })
                                        .when(reserved_share > 0.0, |bar| {
                                            bar.child(
                                                div()
                                                    .h_full()
                                                    .w(gpui_kit::relative(reserved_share))
                                                    .bg(p.muted.opacity(0.32)),
                                            )
                                        }),
                                )
                                .child(
                                    h_flex()
                                        .justify_between()
                                        .text_size(px(10.5))
                                        .text_color(p.muted)
                                        .child(
                                            h_flex()
                                                .gap_2()
                                                .items_center()
                                                .child(
                                                    h_flex()
                                                        .gap_1()
                                                        .items_center()
                                                        .child(
                                                            div()
                                                                .size(px(6.0))
                                                                .rounded_full()
                                                                .bg(p.accent),
                                                        )
                                                        .child(format!("{} AI", gib(ai_bytes))),
                                                )
                                                .when(judge_bytes > 0, |row| {
                                                    row.child(
                                                        h_flex()
                                                            .gap_1()
                                                            .items_center()
                                                            .child(
                                                                div()
                                                                    .size(px(6.0))
                                                                    .rounded_full()
                                                                    .bg(p.warn),
                                                            )
                                                            .child(format!(
                                                                "{} Judge",
                                                                gib(judge_bytes)
                                                            )),
                                                    )
                                                }),
                                        )
                                        .child(format!("{} reserved", gib(reserved_bytes))),
                                ),
                        )
                    })
                    // Stepped notched preset selector
                    .when(!options_inner.is_empty(), |col| {
                        col.child(
                            h_flex().w_full().gap_1().children(
                                options_inner.iter().enumerate().map(|(ix, opt)| {
                                    let is_selected = if opt.is_system_min {
                                        !custom_reserve || reserve_gb <= opt.reserve_gb
                                    } else {
                                        reserve_gb == opt.reserve_gb
                                    };
                                    let target_val = (!opt.is_system_min).then_some(opt.reserve_gb);
                                    let preset_est = preset_contexts_inner
                                        .get(ix)
                                        .copied()
                                        .flatten();
                                    let ctx_chip = preset_est.map(|est| {
                                        est.effective_tokens
                                            .map(format_context)
                                            .unwrap_or_else(|| "Won't fit".to_string())
                                    });
                                    let ctx_tip_suffix = match (&focus_name_inner, preset_est) {
                                        (Some(name), Some(est)) => match (est.effective_tokens, est.model_max_tokens, est.limiter) {
                                            (Some(eff), Some(max), ContextLimiter::Memory) => format!(
                                                " · {name}: {} of {} (KV cache fits ~{} tokens)",
                                                format_context(eff),
                                                format_context(max),
                                                format_context_approx(est.memory_max_tokens)
                                            ),
                                            (Some(eff), _, ContextLimiter::ModelCapability) => format!(
                                                " · {name}: {} (full model max; KV fits ~{})",
                                                format_context(eff),
                                                format_context_approx(est.memory_max_tokens)
                                            ),
                                            (Some(eff), Some(max), ContextLimiter::UserCap) => format!(
                                                " · {name}: {} of {} (capped by context limit; KV fits ~{})",
                                                format_context(eff),
                                                format_context(max),
                                                format_context_approx(est.memory_max_tokens)
                                            ),
                                            (Some(eff), _, _) => format!(
                                                " · {name}: ~{} tokens",
                                                format_context(eff)
                                            ),
                                            (None, _, _) if est.memory_max_tokens > 0 => format!(
                                                " · {name}: won't fit (only ~{} KV left; needs ≥32k)",
                                                format_context_approx(est.memory_max_tokens)
                                            ),
                                            (None, _, _) => format!(" · {name}: won't fit"),
                                        },
                                        _ => String::new(),
                                    };
                                    let tip = if has_discrete {
                                        format!(
                                            "{} — reserves {} GB host RAM ({} for KV offload & cache{ctx_tip_suffix})",
                                            opt.summary,
                                            opt.reserve_gb,
                                            gib(opt.ram_budget)
                                        )
                                    } else {
                                        let effective_ai =
                                            opt.ai_budget.saturating_sub(judge_bytes);
                                        format!(
                                            "{} — reserves {} GB ({} AI budget{ctx_tip_suffix})",
                                            opt.summary,
                                            opt.reserve_gb,
                                            gib(effective_ai)
                                        )
                                    };
                                    let b = backend_inner.clone();
                                    let v = view_inner.clone();
                                    let label = opt.label;
                                    let gb_label = format!("{} GB", opt.reserve_gb);
                                    let hover_bg = p.chip;

                                    v_flex()
                                        .id(("mem-reserve-step", ix))
                                        .flex_1()
                                        .px_2()
                                        .py_1p5()
                                        .gap_0p5()
                                        .items_center()
                                        .rounded(px(7.0))
                                        .cursor_pointer()
                                        .bg(if is_selected {
                                            p.accent
                                        } else {
                                            p.surface_subtle
                                        })
                                        .border_1()
                                        .border_color(if is_selected {
                                            p.accent
                                        } else {
                                            p.line
                                        })
                                        .when(!is_selected, |el| el.hover(move |s| s.bg(hover_bg)))
                                        .tooltip(move |w, cx| Tooltip::new(tip.clone()).build(w, cx))
                                        .on_click(move |_, _, cx| {
                                            let res = b.app.set_reserved_ram_gb(target_val);
                                            if let Some(view) = v.upgrade() {
                                                view.update(cx, |this, cx| {
                                                    if let Err(e) = res {
                                                        this.set_notice(
                                                            format!("{e:#}"),
                                                            true,
                                                            cx,
                                                        );
                                                    } else {
                                                        cx.notify();
                                                    }
                                                });
                                            }
                                        })
                                        .child(
                                            div()
                                                .text_size(px(11.0))
                                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                .text_color(if is_selected {
                                                    p.accent_text
                                                } else {
                                                    p.text
                                                })
                                                .child(label),
                                        )
                                        .child(
                                            div()
                                                .text_size(px(10.0))
                                                .text_color(if is_selected {
                                                    p.accent_text.opacity(0.85)
                                                } else {
                                                    p.muted
                                                })
                                                .child(gb_label),
                                        )
                                        .when_some(ctx_chip, |tile, ctx_lbl| {
                                            let limiter = preset_est
                                                .map(|e| e.limiter)
                                                .unwrap_or(ContextLimiter::DoesNotFit);
                                            tile.child(
                                                div()
                                                    .text_size(px(9.5))
                                                    .font_family(crate::design::font::MONO)
                                                    .text_color(if is_selected {
                                                        p.accent_text.opacity(0.95)
                                                    } else {
                                                        match limiter {
                                                            ContextLimiter::ModelCapability => p.good,
                                                            ContextLimiter::Memory
                                                            | ContextLimiter::UserCap => {
                                                                p.text.opacity(0.8)
                                                            }
                                                            ContextLimiter::DoesNotFit => {
                                                                p.warn.opacity(0.9)
                                                            }
                                                        }
                                                    })
                                                    .child(ctx_lbl),
                                            )
                                        })
                                }),
                            ),
                        )
                    })
                    // Estimated token context window preview (memory KV capacity vs model capability)
                    .when(!context_rows_inner.is_empty(), |col| {
                        let cap_text = match context_target {
                            ContextTarget::MaxNative => "Auto (Max)".to_string(),
                            other => format!("Cap: {}", other.short_label()),
                        };
                        col.child(
                            v_flex()
                                .p_2p5()
                                .gap_2()
                                .rounded(px(8.0))
                                .bg(p.bg.opacity(0.6))
                                .border_1()
                                .border_color(p.line)
                                .child(
                                    h_flex()
                                        .justify_between()
                                        .items_center()
                                        .gap_2()
                                        .child(
                                            div()
                                                .text_size(px(10.5))
                                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                .text_color(p.muted)
                                                .child("Estimated context (memory vs model max)"),
                                        )
                                        .child(
                                            div()
                                                .text_size(px(10.0))
                                                .text_color(p.muted)
                                                .child(cap_text),
                                        ),
                                )
                                .children(context_rows_inner.into_iter().map(
                                    |(name, est, running_ctx, is_running, is_focus)| {
                                        let (ctx_label, ctx_color) =
                                            match (running_ctx, est.effective_tokens) {
                                                (Some(cur), Some(next)) if cur != next => (
                                                    format!(
                                                        "{} → {}",
                                                        format_context(cur),
                                                        format_context(next)
                                                    ),
                                                    p.accent,
                                                ),
                                                (_, Some(eff)) => {
                                                    let lbl = match est.model_max_tokens {
                                                        Some(max) => format!(
                                                            "{} / {}",
                                                            format_context(eff),
                                                            format_context(max)
                                                        ),
                                                        None => {
                                                            format!("~{}", format_context(eff))
                                                        }
                                                    };
                                                    let col = match est.limiter {
                                                        ContextLimiter::ModelCapability => p.good,
                                                        ContextLimiter::Memory => p.warn,
                                                        ContextLimiter::UserCap => p.accent,
                                                        ContextLimiter::DoesNotFit => p.warn,
                                                    };
                                                    (lbl, col)
                                                }
                                                (_, None) => ("Won't fit".to_string(), p.warn),
                                            };

                                        let detail_line = match est.limiter {
                                            ContextLimiter::Memory => {
                                                let max_part = est
                                                    .model_max_tokens
                                                    .map(|m| {
                                                        format!(
                                                            " · model supports {}",
                                                            format_context(m)
                                                        )
                                                    })
                                                    .unwrap_or_default();
                                                format!(
                                                    "KV memory fits ~{} tokens{max_part}",
                                                    format_context_approx(est.memory_max_tokens)
                                                )
                                            }
                                            ContextLimiter::ModelCapability => format!(
                                                "Full model max · KV memory holds ~{} tokens",
                                                format_context_approx(est.memory_max_tokens)
                                            ),
                                            ContextLimiter::UserCap => format!(
                                                "Limited by {} cap · KV fits ~{} tokens",
                                                context_target.short_label(),
                                                format_context_approx(est.memory_max_tokens)
                                            ),
                                            ContextLimiter::DoesNotFit => {
                                                if est.memory_max_tokens > 0 {
                                                    format!(
                                                        "Only ~{} KV memory left (needs ≥32k)",
                                                        format_context_approx(est.memory_max_tokens)
                                                    )
                                                } else {
                                                    "Weights exceed AI memory budget".to_string()
                                                }
                                            }
                                        };

                                        let fill = est.capability_fill_ratio();
                                        let bar_color = match est.limiter {
                                            ContextLimiter::ModelCapability => p.good,
                                            ContextLimiter::Memory => p.warn,
                                            ContextLimiter::UserCap => p.accent,
                                            ContextLimiter::DoesNotFit => p.bad,
                                        };
                                        let dot = if is_running {
                                            p.good
                                        } else if is_focus {
                                            p.accent
                                        } else {
                                            p.muted.opacity(0.45)
                                        };

                                        v_flex()
                                            .gap_0p5()
                                            .child(
                                                h_flex()
                                                    .gap_2()
                                                    .items_center()
                                                    .justify_between()
                                                    .child(
                                                        h_flex()
                                                            .flex_1()
                                                            .min_w_0()
                                                            .gap_1p5()
                                                            .items_center()
                                                            .child(
                                                                div()
                                                                    .size(px(5.5))
                                                                    .flex_shrink_0()
                                                                    .rounded_full()
                                                                    .bg(dot),
                                                            )
                                                            .child(
                                                                div()
                                                                    .flex_1()
                                                                    .min_w_0()
                                                                    .truncate()
                                                                    .text_size(px(11.0))
                                                                    .text_color(
                                                                        if is_focus || is_running {
                                                                            p.text
                                                                        } else {
                                                                            p.muted
                                                                        },
                                                                    )
                                                                    .child(name),
                                                            ),
                                                    )
                                                    .child(
                                                        div()
                                                            .flex_shrink_0()
                                                            .text_size(px(10.5))
                                                            .font_family(crate::design::font::MONO)
                                                            .text_color(ctx_color)
                                                            .child(ctx_label),
                                                    ),
                                            )
                                            .child(
                                                div()
                                                    .w_full()
                                                    .h(px(3.0))
                                                    .rounded_full()
                                                    .overflow_hidden()
                                                    .bg(p.chip)
                                                    .when(fill > 0.0, |bar| {
                                                        bar.child(
                                                            div()
                                                                .h_full()
                                                                .w(gpui_kit::relative(
                                                                    fill.max(0.03),
                                                                ))
                                                                .bg(bar_color),
                                                        )
                                                    }),
                                            )
                                            .child(
                                                div()
                                                    .text_size(px(9.5))
                                                    .text_color(p.muted)
                                                    .child(detail_line),
                                            )
                                    },
                                )),
                        )
                    })
                    // Active preset explanation + live Discover impact
                    .child(
                        v_flex()
                            .gap_1()
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(p.muted)
                                    .child(active_summary),
                            )
                            .child(
                                div()
                                    .text_size(px(11.0))
                                    .text_color(p.muted)
                                    .child(format!(
                                        "Models auto-maximize context within the remaining budget · {fitting_count} of {total_catalog_count} catalog models fit."
                                    )),
                            ),
                    )
                    // Warning when a running model exceeds the chosen reserve
                    .when_some(over_budget, |col, (mid, mname, _, _)| {
                        let v_unload = view_inner.clone();
                        let v_browse = view_inner.clone();
                        let pop_browse = pop_state.clone();
                        let mid_u = mid.clone();
                        col.child(
                            v_flex()
                                .p_2p5()
                                .gap_2()
                                .rounded(px(8.0))
                                .bg(p.warn.opacity(0.12))
                                .border_1()
                                .border_color(p.warn.opacity(0.45))
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(p.text)
                                        .child(format!(
                                            "{mname} exceeds the {} AI budget. Switch to a smaller model or lower the reserve.",
                                            gib(ai_bytes)
                                        )),
                                )
                                .child(
                                    h_flex()
                                        .gap_1p5()
                                        .child(
                                            Button::new("mem-pop-unload-over")
                                                .small()
                                                .label("Unload")
                                                .on_click(move |_, _, cx| {
                                                    if let Some(v) = v_unload.upgrade() {
                                                        v.update(cx, |this, cx| {
                                                            this.dispatch_unload(
                                                                Some(mid_u.clone()),
                                                                cx,
                                                            );
                                                        });
                                                    }
                                                }),
                                        )
                                        .child(
                                            Button::new("mem-pop-browse-smaller")
                                                .primary()
                                                .small()
                                                .label("Browse smaller models")
                                                .on_click(move |_, window, cx| {
                                                    if let Some(pop) = pop_browse.upgrade() {
                                                        pop.update(cx, |s, cx| {
                                                            s.dismiss(window, cx)
                                                        });
                                                    }
                                                    if let Some(v) = v_browse.upgrade() {
                                                        v.update(cx, |this, cx| {
                                                            this.show_memory_reserve_popover = false;
                                                            this.models_view = ModelsView::Discover;
                                                            cx.notify();
                                                        });
                                                    }
                                                }),
                                        ),
                                ),
                        )
                    })
                    // Offer one-click reload when a running model can use a larger/smaller context
                    .when_some(ctx_shift, |col, (mid, mname, cur_ctx, next_ctx)| {
                        let v_reload = view_inner.clone();
                        let pop_reload = pop_state.clone();
                        let mid_r = mid.clone();
                        let cur_lbl = format_context(cur_ctx);
                        let next_lbl = format_context(next_ctx);
                        col.child(
                            h_flex()
                                .p_2p5()
                                .gap_2()
                                .items_center()
                                .justify_between()
                                .rounded(px(8.0))
                                .bg(p.accent.opacity(0.10))
                                .border_1()
                                .border_color(p.accent.opacity(0.35))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .text_xs()
                                        .text_color(p.text)
                                        .child(format!(
                                            "{mname} is running at {cur_lbl} — reload at {next_lbl}."
                                        )),
                                )
                                .child(
                                    Button::new("mem-pop-reload-ctx")
                                        .primary()
                                        .xsmall()
                                        .label(format!("Reload ({next_lbl})"))
                                        .on_click(move |_, window, cx| {
                                            if let Some(pop) = pop_reload.upgrade() {
                                                pop.update(cx, |s, cx| s.dismiss(window, cx));
                                            }
                                            if let Some(v) = v_reload.upgrade() {
                                                v.update(cx, |this, cx| {
                                                    this.show_memory_reserve_popover = false;
                                                    this.dispatch_load(
                                                        mid_r.clone(),
                                                        vec![mid_r.clone()],
                                                        cx,
                                                    );
                                                });
                                            }
                                        }),
                                ),
                        )
                    })
            })
    }

    fn render_notice_overlay(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let (msg, is_error) = self.notice.clone()?;
        let is_dark = cx.theme().mode == ThemeMode::Dark;
        let p = palette(is_dark);

        let card = if is_error {
            let (primary_text, log_path) = split_notice_log_path(&msg);
            let copy_msg = msg.clone();
            let copied = self.copied_field.as_deref() == Some("notice");
            let has_log = log_path.is_some();
            let log_path_for_btn = log_path.clone();

            v_flex()
                .id("settings-notice-overlay")
                .occlude()
                .w_full()
                .min_w_0()
                .max_w(px(560.0))
                .rounded(crate::design::radius::LG)
                .bg(p.panel)
                .shadow(crate::design::shadow::notice(p.bad, is_dark))
                .overflow_hidden()
                .on_scroll(|_, _, cx| {
                    cx.stop_propagation();
                })
                .child(
                    h_flex()
                        .px_3()
                        .py_2()
                        .gap_2()
                        .items_center()
                        .justify_between()
                        .bg(p.bad.opacity(0.14))
                        .border_b_1()
                        .border_color(p.bad.opacity(0.28))
                        .child(
                            h_flex()
                                .gap_1p5()
                                .items_center()
                                .child(div().size(px(7.0)).rounded_full().bg(p.bad))
                                .child(
                                    div()
                                        .text_xs()
                                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                        .text_color(p.bad)
                                        .child("Error"),
                                ),
                        )
                        .child(
                            h_flex()
                                .flex_shrink_0()
                                .gap_1()
                                .items_center()
                                .when(has_log, |row| {
                                    row.child(
                                        Button::new("open-notice-logs")
                                            .ghost()
                                            .xsmall()
                                            .icon(IconName::FileText)
                                            .label("View logs")
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                this.notice = None;
                                                this.open_logs_tab_for(
                                                    log_path_for_btn.clone(),
                                                    window,
                                                    cx,
                                                );
                                            })),
                                    )
                                })
                                .child(
                                    Button::new("copy-notice")
                                        .ghost()
                                        .xsmall()
                                        .icon(IconName::Copy)
                                        .label(if copied { "Copied" } else { "Copy" })
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.copy_text("notice", copy_msg.clone(), cx);
                                        })),
                                )
                                .child(
                                    Button::new("dismiss-notice")
                                        .ghost()
                                        .xsmall()
                                        .label("Dismiss")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.notice = None;
                                            cx.notify();
                                        })),
                                ),
                        ),
                )
                .child(
                    div()
                        .id("settings-notice-body")
                        .w_full()
                        .min_w_0()
                        .max_h(px(220.0))
                        .overflow_y_scrollbar()
                        .child(
                            v_flex()
                                .w_full()
                                .min_w_0()
                                .p_3()
                                .gap_2()
                                .child(
                                    div()
                                        .w_full()
                                        .min_w_0()
                                        .text_xs()
                                        .text_color(p.text)
                                        .child(soft_break_long_tokens(&primary_text)),
                                )
                                .when_some(log_path, |col, path| {
                                    col.child(
                                        div()
                                            .w_full()
                                            .min_w_0()
                                            .px_2()
                                            .py_1p5()
                                            .rounded(px(6.0))
                                            .bg(p.bg)
                                            .border_1()
                                            .border_color(p.line)
                                            .text_size(px(11.0))
                                            .font_family(crate::design::font::MONO)
                                            .text_color(p.muted)
                                            .child(format!("Log: {}", soft_break_long_tokens(&path))),
                                    )
                                }),
                        ),
                )
                .into_any_element()
        } else {
            h_flex()
                .id("settings-notice-overlay")
                .occlude()
                .min_w_0()
                .max_w(px(520.0))
                .px_3()
                .py_2()
                .gap_2()
                .items_center()
                .justify_between()
                .rounded(crate::design::radius::LG)
                .bg(p.panel)
                .shadow(crate::design::shadow::notice(p.good, is_dark))
                .child(
                    h_flex()
                        .flex_1()
                        .min_w_0()
                        .gap_2()
                        .items_center()
                        .child(div().size(px(7.0)).flex_shrink_0().rounded_full().bg(p.good))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_xs()
                                .text_color(p.text)
                                .child(soft_break_long_tokens(&msg)),
                        ),
                )
                .child(
                    div().flex_shrink_0().child(
                        Button::new("dismiss-notice")
                            .ghost()
                            .xsmall()
                            .label("Dismiss")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.notice = None;
                                cx.notify();
                            })),
                    ),
                )
                .into_any_element()
        };

        Some(
            h_flex()
                .absolute()
                .bottom_4()
                .left_4()
                .right_4()
                .justify_end()
                .child(card),
        )
    }

    fn render_download_bar(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        if self.downloads.is_empty() {
            return None;
        }
        let is_dark = cx.theme().mode == ThemeMode::Dark;
        let p = palette(is_dark);
        let mut active: Vec<(DownloadEvent, DownloadMeter)> =
            self.downloads.values().cloned().collect();
        active.sort_by(|a, b| a.0.name.cmp(&b.0.name));

        Some(
            v_flex()
                .flex_shrink_0()
                .px_5()
                .py_2()
                .gap_2()
                .bg(p.panel)
                .border_b_1()
                .border_color(p.line)
                .children(active.into_iter().enumerate().map(|(i, (dl, meter))| {
                    let pct = if dl.total > 0 {
                        ((dl.done as f64 / dl.total as f64) * 100.0).clamp(0.0, 100.0)
                    } else {
                        0.0
                    };
                    let eta = meter.summary(dl.done, dl.total);
                    let dl_id = dl.id.clone();
                    let pause_id = dl.id.clone();
                    let cancelling = self.cancelling_downloads.contains(&dl.id);
                    let pausing = self.pausing_downloads.contains(&dl.id);
                    let can_pause = dl.paused || self.backend.app.can_pause_download(&dl.id);
                    let status_text = if dl.paused {
                        crate::download_meter::paused_status(&dl.name, dl.done, dl.total)
                    } else if dl.total == 0 {
                        if dl.done > 0 {
                            format!(
                                "Downloading {} — {}…",
                                dl.name,
                                crate::format::format_bytes_compact(dl.done)
                            )
                        } else {
                            format!("Starting download — {}…", dl.name)
                        }
                    } else {
                        format!(
                            "Downloading {} — {} / {} ({:.0}%){eta}",
                            dl.name,
                            crate::format::format_bytes_compact(dl.done),
                            crate::format::format_bytes_compact(dl.total),
                            pct
                        )
                    };
                    v_flex()
                        .gap_1()
                        .child(
                            h_flex()
                                .justify_between()
                                .items_center()
                                .gap_2()
                                .child(
                                    div()
                                        .id(("dl-status", i))
                                        .flex_1()
                                        .min_w_0()
                                        .truncate()
                                        .text_xs()
                                        .font_weight(gpui_kit::FontWeight::MEDIUM)
                                        .child(status_text)
                                        .when_some(meter.rate_tooltip(), |el, tip| {
                                            el.tooltip(move |w, cx| Tooltip::new(tip.clone()).build(w, cx))
                                        }),
                                )
                                .when(can_pause, |row| {
                                    row.child(
                                        Button::new(("pause-dl", i))
                                            .small()
                                            .flex_shrink_0()
                                            .disabled(cancelling || pausing)
                                            .label(if dl.paused {
                                                "Resume"
                                            } else if pausing {
                                                "Pausing…"
                                            } else {
                                                "Pause"
                                            })
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                if dl.paused {
                                                    if let Err(e) =
                                                        this.backend.resume_download(&pause_id)
                                                    {
                                                        this.set_notice(format!("{e:#}"), true, cx);
                                                    }
                                                } else {
                                                    this.pausing_downloads.insert(pause_id.clone());
                                                    this.backend.app.pause_download(&pause_id);
                                                }
                                                cx.notify();
                                            })),
                                    )
                                })
                                .child(
                                    div().flex_shrink_0().child(
                                        Button::new(("cancel-dl", i))
                                            .small()
                                            .disabled(cancelling)
                                            .label(if cancelling {
                                                "Cancelling…"
                                            } else {
                                                "Cancel"
                                            })
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.cancelling_downloads.insert(dl_id.clone());
                                                this.backend.app.cancel_download(&dl_id);
                                                cx.notify();
                                            })),
                                    ),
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
                                        .w(gpui_kit::relative((pct / 100.0) as f32))
                                        .bg(p.accent),
                                ),
                        )
                })),
        )
    }

    fn render_loading_bar(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let loading: Vec<(String, String, f32, String)> = self
            .backend
            .app
            .models()
            .into_iter()
            .filter_map(|m| match m.state {
                LoadState::Loading { progress, stage } => Some((
                    m.id,
                    m.name,
                    progress.filter(|v| v.is_finite()).unwrap_or(0.04).clamp(0.02, 0.99),
                    stage.unwrap_or_else(|| "Loading model…".into()),
                )),
                _ => None,
            })
            .collect();
        if loading.is_empty() {
            return None;
        }
        let is_dark = cx.theme().mode == ThemeMode::Dark;
        let p = palette(is_dark);
        Some(
            v_flex()
                .flex_shrink_0()
                .px_5()
                .py_2()
                .gap_2()
                .bg(p.panel)
                .border_b_1()
                .border_color(p.line)
                .children(loading.into_iter().enumerate().map(|(i, (mid, name, frac, stage))| {
                    v_flex()
                        .gap_1()
                        .child(
                            h_flex()
                                .justify_between()
                                .items_center()
                                .gap_2()
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .truncate()
                                        .text_xs()
                                        .font_weight(gpui_kit::FontWeight::MEDIUM)
                                        .child(format!(
                                            "Loading {name} — {stage} ({:.0}%)",
                                            frac * 100.0
                                        )),
                                )
                                .child(
                                    div().flex_shrink_0().child(
                                        Button::new(("cancel-load", i))
                                            .small()
                                            .label("Cancel")
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.dispatch_unload(Some(mid.clone()), cx);
                                            })),
                                    ),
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
                })),
        )
    }

    fn render_model_action(
        &self,
        key_prefix: &'static str,
        idx: usize,
        catalog_model: &CatalogModel,
        installed: &[installed::InstalledModel],
        loaded: &[superviser_backend::LoadedModel],
        cx: &mut Context<Self>,
    ) -> gpui_kit::AnyElement {
        let catalog_id = installed::model_id(catalog_model);
        let local_match = installed.iter().find(|m| {
            m.id == catalog_id
                || (m.model.format == catalog_model.format
                    && (m.model.repo.eq_ignore_ascii_case(&catalog_model.repo)
                        || (catalog_model.format.is_moeshift()
                            && !catalog_model.arch.is_empty()
                            && m.model.arch.eq_ignore_ascii_case(&catalog_model.arch)
                            && installed::normalized_model_name(&m.model.name)
                                == installed::normalized_model_name(&catalog_model.name))))
        });
        let is_downloading = self.downloads.contains_key(&catalog_id);

        if let Some(local) = local_match {
            let loaded_entry = loaded.iter().find(|l| l.id == local.id);
            let lid = local.id.clone();
            let lname = local.model.name.clone();
            let removable = local.source == Source::App;
            let confirming_del = self.confirm_delete_model.as_deref() == Some(local.id.as_str());
            match loaded_entry.map(|l| &l.state) {
                Some(LoadState::Running { context }) => h_flex()
                    .gap_2()
                    .items_center()
                    .child(Tag::success().small().child(format!(
                        "Running ({}{})",
                        format_context(*context),
                        if loaded_entry.is_some_and(|l| l.kv_in_ram) {
                            " · KV in RAM"
                        } else {
                            ""
                        }
                    )))
                    .child(
                        Button::new((key_prefix, idx))
                            .small()
                            .label("Unload")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.dispatch_unload(Some(lid.clone()), cx);
                            })),
                    )
                    .when(removable, |row| {
                        row.child(
                            Button::new(gpui_kit::SharedString::from(format!("{key_prefix}-del-dis-{idx}")))
                                .ghost()
                                .small()
                                .disabled(true)
                                .icon(IconName::Trash)
                                .tooltip("Unload the model first to delete it"),
                        )
                    })
                    .into_any_element(),
                Some(LoadState::Loading { progress, .. }) => {
                    let label = match progress {
                        Some(f) => format!("Loading… {:.0}%", f * 100.0),
                        None => "Loading…".into(),
                    };
                    h_flex()
                        .gap_2()
                        .items_center()
                        .child(Tag::secondary().small().child(label))
                        .child(
                            Button::new((key_prefix, idx))
                                .small()
                                .label("Cancel")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.dispatch_unload(Some(lid.clone()), cx);
                                })),
                        )
                        .into_any_element()
                }
                _ if removable && confirming_del => {
                    let lid_del = lid.clone();
                    h_flex()
                        .gap_1p5()
                        .items_center()
                        .child(
                            Button::new(gpui_kit::SharedString::from(format!("{key_prefix}-del-yes-{idx}")))
                                .danger()
                                .small()
                                .label("Delete")
                                .tooltip(format!("Delete {lname} from disk"))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.delete_model_async(lid_del.clone(), cx);
                                })),
                        )
                        .child(
                            Button::new(gpui_kit::SharedString::from(format!("{key_prefix}-del-no-{idx}")))
                                .small()
                                .label("Cancel")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.confirm_delete_model = None;
                                    cx.notify();
                                })),
                        )
                        .into_any_element()
                }
                _ => {
                    let lid_del = lid.clone();
                    h_flex()
                        .gap_1p5()
                        .items_center()
                        .child(
                            Button::new((key_prefix, idx))
                                .primary()
                                .small()
                                .label("Load")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.request_load_model(lid.clone(), lname.clone(), cx);
                                })),
                        )
                        .when(removable, |row| {
                            row.child(
                                Button::new(gpui_kit::SharedString::from(format!("{key_prefix}-del-{idx}")))
                                    .ghost()
                                    .small()
                                    .icon(IconName::Trash)
                                    .tooltip("Delete downloaded model from disk")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.confirm_delete_model = Some(lid_del.clone());
                                        cx.notify();
                                    })),
                            )
                        })
                        .into_any_element()
                }
            }
        } else if is_downloading {
            Tag::secondary()
                .small()
                .child("Downloading…")
                .into_any_element()
        } else {
            let reuse = if catalog_model.format.is_moeshift() || catalog_model.format.is_splash() {
                installed::find_reusable_local_gguf(catalog_model, installed)
            } else {
                None
            };
            if let Some(ref reuse) = reuse
                && catalog_model.format.is_moeshift()
            {
                let model_clone = catalog_model.clone();
                let source_id = reuse.source().id.clone();
                let source_quant = reuse.source().model.quant.label.clone();
                let setting_up = self
                    .setting_up_moeshift
                    .contains(&installed::model_id(catalog_model));
                Button::new((key_prefix, idx))
                    .primary()
                    .small()
                    .disabled(setting_up)
                    .label(if setting_up {
                        "Setting up…"
                    } else {
                        "Use existing GGUF"
                    })
                    .tooltip(format!(
                        "Reuse your downloaded {source_quant} GGUF with MoEShift (no model download; prepares SSD experts on first load)"
                    ))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.enable_moeshift_from_local(
                            model_clone.clone(),
                            source_id.clone(),
                            false,
                            cx,
                        );
                    }))
                    .into_any_element()
            } else if let Some(reuse) = reuse
                && catalog_model.format.is_splash()
                && reuse.is_exact()
            {
                let model_clone = catalog_model.clone();
                let draft_size = catalog_model.splash_draft_bytes();
                Button::new((key_prefix, idx))
                    .primary()
                    .small()
                    .label(format!(
                        "Download draft ({})",
                        crate::format::format_bytes_compact(draft_size)
                    ))
                    .tooltip("Reuses your downloaded GGUF and downloads only the DFlash 2 draft")
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.start_download(model_clone.clone(), cx);
                    }))
                    .into_any_element()
            } else {
                let model_clone = catalog_model.clone();
                Button::new((key_prefix, idx))
                    .primary()
                    .small()
                    .label(format!(
                        "Download ({})",
                        crate::format::format_bytes_compact(catalog_model.total_download_size())
                    ))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.start_download(model_clone.clone(), cx);
                    }))
                    .into_any_element()
            }
        }
    }

}

impl Render for SettingsWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let is_dark = cx.theme().mode == ThemeMode::Dark;
        let p = palette(is_dark);
        let surface = self.surface;
        let tabs = SettingsTab::for_surface(surface);
        let active_tab = self.active_tab.coerce_for_surface(surface);
        let selected_ix = tabs.iter().position(|&t| t == active_tab).unwrap_or(0);

        let mut tab_bar = TabBar::new("settings-tabs")
            .underline()
            .selected_index(selected_ix)
            .on_click(cx.listener(|this, ix, window, cx| {
                this.select_tab_index(*ix, window, cx);
            }));
        let stale_knowledge = self.backend.app.knowledge.stale_update_count();
        let has_app_update = self.backend.app.available_app_update().is_some();
        for tab in tabs {
            let label = if *tab == SettingsTab::Knowledge && stale_knowledge > 0 {
                format!("{} ({stale_knowledge})", tab.label())
            } else if *tab == SettingsTab::About && has_app_update {
                format!("{} •", tab.label())
            } else {
                tab.label().to_string()
            };
            tab_bar = tab_bar.child(Tab::new().label(label));
        }

        v_flex()
            .relative()
            .size_full()
            .bg(p.bg)
            .text_color(p.text)
            .track_focus(&self.focus_handle)
            .key_context("SettingsWindow")
            .on_action(cx.listener(|this, _: &SelectTab1, window, cx| {
                this.select_tab_index(0, window, cx);
            }))
            .on_action(cx.listener(|this, _: &SelectTab2, window, cx| {
                this.select_tab_index(1, window, cx);
            }))
            .on_action(cx.listener(|this, _: &SelectTab3, window, cx| {
                this.select_tab_index(2, window, cx);
            }))
            .on_action(cx.listener(|this, _: &SelectTab4, window, cx| {
                this.select_tab_index(3, window, cx);
            }))
            .on_action(cx.listener(|this, _: &SelectTab5, window, cx| {
                this.select_tab_index(4, window, cx);
            }))
            .on_action(cx.listener(|this, _: &SelectTab6, window, cx| {
                this.select_tab_index(5, window, cx);
            }))
            .on_action(cx.listener(|this, _: &SelectTab7, window, cx| {
                this.select_tab_index(6, window, cx);
            }))
            .on_action(cx.listener(|this, _: &SelectTab8, window, cx| {
                this.select_tab_index(7, window, cx);
            }))
            .on_action(cx.listener(|this, _: &SelectTab9, window, cx| {
                this.select_tab_index(8, window, cx);
            }))
            .on_action(cx.listener(|this, _: &PrevTab, window, cx| {
                this.cycle_tab(-1, window, cx);
            }))
            .on_action(cx.listener(|this, _: &NextTab, window, cx| {
                this.cycle_tab(1, window, cx);
            }))
            .on_action(cx.listener(|this, _: &FocusSearch, window, cx| {
                if this.surface == SettingsSurface::Server {
                    // Route through `windows::open_settings_models_search` so `MainWindow.secondary_nav`
                    // transitions to `Settings` and `Escape` cleanly returns to Server mode.
                    crate::windows::open_settings_models_search(cx);
                    return;
                }
                match this.active_tab {
                    SettingsTab::Models => {
                        this.focus_models_search(window, cx);
                        return;
                    }
                    SettingsTab::Knowledge => match this.knowledge_sub_tab {
                        knowledge_tab::KnowledgeSubTab::WikiDocs => {
                            let max = this.scroll_handle.max_offset();
                            this.scroll_handle
                                .set_offset(gpui_kit::point(px(0.0), -max.y));
                            this.knowledge_search_input
                                .update(cx, |s, cx| s.focus(window, cx));
                        }
                        knowledge_tab::KnowledgeSubTab::Skills => {
                            this.skill_import_repo_input
                                .update(cx, |s, cx| s.focus(window, cx));
                        }
                        knowledge_tab::KnowledgeSubTab::LiveData => {
                            this.weather_location_input
                                .update(cx, |s, cx| s.focus(window, cx));
                        }
                    },
                    SettingsTab::Safety => {
                        let total_count = this.backend.app.events.lock_or_recover().len();
                        if total_count > 0 {
                            this.safety_search_input
                                .update(cx, |s, cx| s.focus(window, cx));
                        }
                    }
                    SettingsTab::Logs => {
                        this.logs_search_input
                            .update(cx, |s, cx| s.focus(window, cx));
                    }
                    // Pages without a search of their own search the settings instead.
                    SettingsTab::General
                    | SettingsTab::Projects
                    | SettingsTab::Mcp
                    | SettingsTab::Machines
                    | SettingsTab::Memory
                    | SettingsTab::Speech
                    | SettingsTab::About => {
                        this.nav_search_input
                            .update(cx, |s, cx| s.focus(window, cx));
                    }
                    SettingsTab::Status | SettingsTab::Connect => {
                        return;
                    }
                }
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &ToggleShortcutsHelp, _, cx| {
                this.show_shortcuts_help = !this.show_shortcuts_help;
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &Dismiss, window, cx| {
                this.handle_dismiss(window, cx);
            }))
            .capture_key_down(cx.listener(|this, ev: &KeyDownEvent, window, cx| {
                this.handle_capture_key_down(ev, window, cx);
            }))
            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, window, cx| {
                this.handle_key_down(ev, window, cx);
            }))
            // Server mode keeps its two tabs (`Status` | `Connect`) in an underline strip flush
            // below the native TitleBar; Settings uses the sidebar beside the content instead.
            .when(surface == SettingsSurface::Server, |col| {
                col.child(
                h_flex()
                    .flex_shrink_0()
                    .px_4()
                    .pt(px(2.0))
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .bg(p.bg)
                    .border_b_1()
                    .border_color(p.line.opacity(0.75))
                    .child(tab_bar)
                    .child(
                        h_flex()
                            .flex_shrink_0()
                            .gap_2()
                            .pb_1()
                            .items_center()
                            .when(self.backend.app.needs_setup(), |row| {
                                row.child(
                                    Button::new("nav-setup")
                                        .ghost()
                                        .small()
                                        .label("Setup guide")
                                        .on_click(|_, _, cx| open_setup(cx)),
                                )
                            }),
                    ),
                )
            })
            .when_some(self.render_download_bar(cx), |col, bar| col.child(bar))
            .when_some(self.render_loading_bar(cx), |col, bar| col.child(bar))
            .when_some(self.pending_load.as_ref(), |col, pending| {
                let mid = pending.model_id.clone();
                let unload_ids = pending.unload_ids.clone();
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
                        .gap_3()
                        .items_center()
                        .bg(p.warn.opacity(0.14))
                        .border_b_1()
                        .border_color(p.warn)
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_xs()
                                .child(format!(
                                    "Loading {} needs the memory {names} {verb}. Unload {names} to make room?",
                                    pending.model_name
                                )),
                        )
                        .child(
                            Button::new("confirm-room-load")
                                .primary()
                                .small()
                                .label("Unload & load")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.dispatch_load(
                                        mid.clone(),
                                        unload_ids.clone(),
                                        cx,
                                    );
                                })),
                        )
                        .child(
                            Button::new("cancel-room-load")
                                .small()
                                .label("Cancel")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.pending_load = None;
                                    cx.notify();
                                })),
                        ),
                )
            })
            .when(self.show_shortcuts_help, |col| {
                let shortcuts_text = match surface {
                    SettingsSurface::Settings => {
                        "Shortcuts: ⌘1–9 switch tabs · ⌃Tab / ⌘⇧[ ] cycle tabs · ⌘F search active tab · ⌘S / ⌘↵ save project · PgUp/PgDn scroll · ⌘/ shortcuts · Esc back/return"
                    }
                    SettingsSurface::Server => {
                        "Shortcuts: ⌘1–2 switch tabs · ⌃Tab / ⌘⇧[ ] cycle tabs · ⌘, Settings · ⌘F search models · PgUp/PgDn scroll · ⌘/ shortcuts"
                    }
                };
                col.child(
                    h_flex()
                        .flex_shrink_0()
                        .px_5()
                        .py_2()
                        .gap_3()
                        .flex_wrap()
                        .items_center()
                        .justify_between()
                        .bg(p.panel)
                        .border_b_1()
                        .border_color(p.accent)
                        .text_xs()
                        .child(div().text_color(p.muted).child(shortcuts_text))
                        .child(
                            Button::new("close-settings-shortcuts")
                                .ghost()
                                .xsmall()
                                .label("Close")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.show_shortcuts_help = false;
                                    cx.notify();
                                })),
                        ),
                )
            })
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .items_start()
                    .when(surface == SettingsSurface::Settings, |row| {
                        row.child(self.render_settings_nav(active_tab, window, cx))
                    })
                    .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .child(if active_tab == SettingsTab::Projects {
                        self.render_projects_tab(cx).into_any_element()
                    } else if active_tab == SettingsTab::Models {
                        self.render_models_tab(cx).into_any_element()
                    } else if active_tab == SettingsTab::Logs {
                        self.render_logs_tab(cx).into_any_element()
                    } else {
                        div()
                            .id("settings-scroll")
                            .track_scroll(&self.scroll_handle)
                            .size_full()
                            .overflow_y_scrollbar()
                            .child(
                                v_flex()
                                    .w_full()
                                    .max_w(px(960.0))
                                    .mx_auto()
                                    .p_5()
                                    .gap_4()
                                    .child(match active_tab {
                                        SettingsTab::Status => {
                                            self.render_status_tab(cx).into_any_element()
                                        }
                                        SettingsTab::Models
                                        | SettingsTab::Projects
                                        | SettingsTab::Logs => {
                                            unreachable!("handled by split layout branch")
                                        }
                                        SettingsTab::General => {
                                            self.render_general_tab(cx).into_any_element()
                                        }
                                        SettingsTab::Knowledge => {
                                            self.render_knowledge_tab(cx).into_any_element()
                                        }
                                        SettingsTab::Machines => {
                                            self.render_machines_tab(cx).into_any_element()
                                        }
                                        SettingsTab::Mcp => {
                                            self.render_mcp_tab(cx).into_any_element()
                                        }
                                        SettingsTab::Memory => {
                                            self.render_memory_tab(cx).into_any_element()
                                        }
                                        SettingsTab::Speech => {
                                            self.render_speech_tab(cx).into_any_element()
                                        }
                                        SettingsTab::Safety => {
                                            self.render_safety_tab(cx).into_any_element()
                                        }
                                        SettingsTab::About => {
                                            self.render_about_tab(cx).into_any_element()
                                        }
                                        SettingsTab::Connect => {
                                            self.render_connect_tab(cx).into_any_element()
                                        }
                                    }),
                            )
                            .into_any_element()
                    }),
                    ),
            )
            .when_some(self.render_notice_overlay(cx), |root, overlay| {
                root.child(overlay)
            })
    }
}

struct MemoryReserveTrigger {
    label: SharedString,
    dot_color: Hsla,
    text_color: Hsla,
    muted_color: Hsla,
    bg_color: Hsla,
    border_color: Hsla,
    hover_bg: Hsla,
    tooltip: SharedString,
    selected: bool,
}

impl Selectable for MemoryReserveTrigger {
    fn selected(mut self, selected: bool) -> Self {
        self.selected = selected;
        self
    }

    fn is_selected(&self) -> bool {
        self.selected
    }
}

impl IntoElement for MemoryReserveTrigger {
    type Element = Stateful<Div>;

    fn into_element(self) -> Self::Element {
        let hover_bg = self.hover_bg;
        let tip = self.tooltip;
        div()
            .id("settings-header-mem-budget")
            .px_2p5()
            .py_1()
            .flex()
            .items_center()
            .gap_1p5()
            .rounded(px(6.0))
            .cursor_pointer()
            .bg(if self.selected { hover_bg } else { self.bg_color })
            .border_1()
            .border_color(self.border_color)
            .hover(move |d| d.bg(hover_bg))
            .tooltip(move |w, cx| Tooltip::new(tip.clone()).build(w, cx))
            .child(
                div()
                    .size(px(6.5))
                    .flex_shrink_0()
                    .rounded_full()
                    .bg(self.dot_color),
            )
            .child(
                div()
                    .text_size(px(11.0))
                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                    .text_color(self.text_color)
                    .child(self.label),
            )
            .child(
                Icon::new(IconName::ChevronDown)
                    .size(px(11.0))
                    .text_color(self.muted_color),
            )
    }
}

/// Splits an error message that starts with or ends with `see <path.log>` into
/// `(human_readable_message, Some(log_path))` so the actual failure reason is shown first.
fn split_notice_log_path(msg: &str) -> (String, Option<String>) {
    let trimmed = msg.trim();
    if let Some(rest) = trimmed.strip_prefix("see ")
        && let Some(idx) = rest.find(".log: ")
    {
        let path_end = idx + 4;
        let path = rest[..path_end].trim();
        let detail = rest[path_end + 2..].trim();
        if !path.is_empty() && !detail.is_empty() {
            return (detail.to_string(), Some(path.to_string()));
        }
    }
    if let Some(start) = trimmed.rfind("(see ")
        && trimmed.ends_with(')')
    {
        let path = trimmed[start + 5..trimmed.len() - 1].trim();
        let detail = trimmed[..start].trim();
        if path.ends_with(".log") && !detail.is_empty() {
            return (detail.to_string(), Some(path.to_string()));
        }
    }
    (trimmed.to_string(), None)
}

/// Inserts zero-width break opportunities after `/` and `_` inside long path-like tokens
/// so GPUI text wrapping never overflows narrow overlays or containers.
fn soft_break_long_tokens(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 16);
    for ch in text.chars() {
        out.push(ch);
        if matches!(ch, '/' | '_' | '\\') {
            out.push('\u{200B}');
        }
    }
    out
}

fn split_tokens(input: &str) -> Vec<String> {
    input
        .split([',', '\n', ' '])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

fn split_comma_list(input: &str) -> Vec<String> {
    let mut out = Vec::new();
    for part in input.split([',', '\n']) {
        let normalized = part.split_whitespace().collect::<Vec<_>>().join(" ");
        if !normalized.is_empty() && !out.contains(&normalized) {
            out.push(normalized);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_tabs_match_surface() {
        assert_eq!(
            SettingsTab::for_surface(SettingsSurface::Settings),
            &[
                SettingsTab::General,
                SettingsTab::Models,
                SettingsTab::Projects,
                SettingsTab::Safety,
                SettingsTab::Knowledge,
                SettingsTab::Memory,
                SettingsTab::Speech,
                SettingsTab::Mcp,
                SettingsTab::Machines,
                SettingsTab::Logs,
                SettingsTab::About,
            ]
        );
        assert_eq!(
            SettingsTab::for_surface(SettingsSurface::Server),
            &[SettingsTab::Status, SettingsTab::Connect]
        );
    }

    #[test]
    fn nav_groups_list_every_settings_tab_once_in_order() {
        let grouped: Vec<SettingsTab> = SettingsTab::nav_groups()
            .iter()
            .flat_map(|(_, tabs)| tabs.iter().copied())
            .collect();
        assert_eq!(grouped, SettingsTab::for_surface(SettingsSurface::Settings));
    }

    #[test]
    fn settings_tab_coercion_across_surfaces() {
        assert_eq!(
            SettingsTab::Status.coerce_for_surface(SettingsSurface::Settings),
            SettingsTab::Models
        );
        assert_eq!(
            SettingsTab::Connect.coerce_for_surface(SettingsSurface::Settings),
            SettingsTab::Models
        );
        assert_eq!(
            SettingsTab::Projects.coerce_for_surface(SettingsSurface::Server),
            SettingsTab::Status
        );
        assert_eq!(
            SettingsTab::Safety.coerce_for_surface(SettingsSurface::Settings),
            SettingsTab::Safety
        );
        assert_eq!(
            SettingsTab::Safety.coerce_for_surface(SettingsSurface::Server),
            SettingsTab::Status
        );
        assert_eq!(SettingsTab::Status.surface(), SettingsSurface::Server);
        assert_eq!(SettingsTab::Connect.surface(), SettingsSurface::Server);
        assert_eq!(SettingsTab::General.surface(), SettingsSurface::Settings);
        assert_eq!(SettingsTab::Models.surface(), SettingsSurface::Settings);
        assert_eq!(SettingsTab::Projects.surface(), SettingsSurface::Settings);
        assert_eq!(SettingsTab::Mcp.surface(), SettingsSurface::Settings);
        assert_eq!(SettingsTab::Knowledge.surface(), SettingsSurface::Settings);
        assert_eq!(SettingsTab::Memory.surface(), SettingsSurface::Settings);
        assert_eq!(SettingsTab::Speech.surface(), SettingsSurface::Settings);
        assert_eq!(SettingsTab::Safety.surface(), SettingsSurface::Settings);
        assert_eq!(SettingsTab::Logs.surface(), SettingsSurface::Settings);
        assert_eq!(SettingsTab::About.surface(), SettingsSurface::Settings);
    }

    #[test]
    fn safety_filter_matches_expected_verdicts() {
        assert!(SafetyFilter::All.matches(Verdict::Passed));
        assert!(SafetyFilter::All.matches(Verdict::Blocked));
        assert!(SafetyFilter::Blocked.matches(Verdict::Blocked));
        assert!(SafetyFilter::Blocked.matches(Verdict::Flagged));
        assert!(!SafetyFilter::Blocked.matches(Verdict::Suspicious));
        assert!(SafetyFilter::Warn.matches(Verdict::Suspicious));
        assert!(!SafetyFilter::Warn.matches(Verdict::Passed));
        assert!(SafetyFilter::Passed.matches(Verdict::Passed));
        assert!(!SafetyFilter::Passed.matches(Verdict::Blocked));
    }

    #[test]
    fn formats_relative_event_timestamps() {
        let now = 100_000.0;
        assert_eq!(format_event_time_at(now - 2.0, now), "just now");
        assert_eq!(format_event_time_at(now - 42.0, now), "42s ago");
        assert_eq!(format_event_time_at(now - 180.0, now), "3m ago");
        assert_eq!(format_event_time_at(now - 7200.0, now), "2h ago");
        assert_eq!(format_event_time_at(now - 90_000.0, now), "1d ago");
    }

    #[test]
    fn splits_comma_separated_command_prefixes() {
        assert_eq!(
            split_comma_list(" npm   test , cargo check,\npytest , npm test "),
            vec!["npm test", "cargo check", "pytest"]
        );
        assert!(split_comma_list("  ,  \n ").is_empty());
    }

    #[test]
    fn splits_leading_and_trailing_log_paths_from_error_notices() {
        let leading = "see /Users/me/Library/Application Support/logs/mlx-server-foo.log: MLX runtime (mlx-lm) does not support model";
        let (msg, log) = split_notice_log_path(leading);
        assert_eq!(msg, "MLX runtime (mlx-lm) does not support model");
        assert_eq!(
            log.as_deref(),
            Some("/Users/me/Library/Application Support/logs/mlx-server-foo.log")
        );

        let trailing = "Qwen stopped unexpectedly (see /tmp/llama-server.log)";
        let (msg2, log2) = split_notice_log_path(trailing);
        assert_eq!(msg2, "Qwen stopped unexpectedly");
        assert_eq!(log2.as_deref(), Some("/tmp/llama-server.log"));

        let plain = "Already downloading.";
        assert_eq!(split_notice_log_path(plain), (plain.to_string(), None));

        assert!(soft_break_long_tokens("/a/b_c").contains("/\u{200B}a/\u{200B}b_\u{200B}c"));
    }
}
