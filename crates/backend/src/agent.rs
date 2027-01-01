//! Bridges the standalone [`entropy`] coding harness crate into Agent Superviser's runtime (`App`),
//! macOS Seatbelt sandbox, Apple `container` Linux VM, guard proxy, and live sub-agent tracker.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use serde_json::{Value, json};
use superviser_core::awake::Awake;
use superviser_core::project::{Approvals, Folder, Project};
use superviser_core::sandbox::container::{self, ShellVm};
use superviser_core::sandbox::{Isolation, Network, seatbelt};
use superviser_core::secrets;
use entropy::{
    ApprovalPolicy, BoardToolProvider, Chat, ChatSearchHit, ChatStore, CommandOutput,
    CommandRunner, CustomAgent, CustomToolRegistry, DEFAULT_WEB_SEARCH_MAX_CHARS,
    DefaultSubagentHandler, EditMode, EntropyConfig, EventSink, ExportFormat, GitReadProvider,
    HandoffResult, HarnessEvent, HookConfig, HookEvent, HookRunner, HostFileSystem, ImportSource,
    LearnMemoryResult, LoadedConfig, LspManager, LspServerConfig, MAX_STEPS,
    MCP_STATELESS_PROTOCOL_VERSION, McpAuthOutcome, McpManager, McpServerConfig, McpServerStatus,
    MemoryToolProvider, ModelEndpoint, OutputCallback, PathMapper, PendingMcpProvider,
    PersistentShellRunner, PromptConfig, ReasoningEffort, ReconcileReport, RequestOverrides,
    RuntimeProfile, SandboxMode, SecretMasker, SessionManager, SubagentBudget,
    SubagentCapabilities, SubagentEvent, SubagentHandler, SubagentMode, SubagentObserver,
    SubagentPersistence, SubagentRequest, SwarmBoard, TextVerbosity, ToolCall, ToolPreset,
    ToolProvider, ToolSet, TurnConfig, WebFetchProvider, WebSearchConfig, WebSearchProvider,
    WebSearchProviderKind, Workspace, WorkspaceFolder, WorkspaceTrustStatus, WorkspaceTrustStore,
    apply_imports_to_config, ask_user_tool_definition, authorize_mcp_oauth,
    collect_config_direct_secrets, collect_config_secret_env_vars,
    collect_endpoint_direct_secrets, compact_chat_with_config, config_sha256_hex,
    detect_post_edit_check, discover_agents, discover_imports,
    distill_project_memory_with_masker, execute_skill_import,
    expand_special_at_mentions_with_rules_and_masker, handoff_chat, is_lsp_post_edit_mode,
    parse_skill_import_args, probe_host_memory, register_process_stripped_env_vars,
    repair_tool_arguments, resolve_post_edit_check, resolve_real_path, run_process,
    run_process_streaming, run_subagent_loop_with_capabilities, run_turn,
};
use tokio::sync::watch;

use crate::events::{AppEvent, ChatEvent, EventBus};
use crate::state::{App, ReasoningLevel};
use crate::subagents::{SubagentFollowUp, SubagentRecord, SubagentState, SubagentStep, now_ms};

pub use entropy::{
    ExportFormat as ChatExportFormat, LearnMemoryResult as ProjectLearnResult,
    LoadedConfig as ProjectEntropyConfig,
    MCP_STATELESS_PROTOCOL_VERSION as ENTROPY_MCP_STATELESS_PROTOCOL_VERSION,
    McpAuthOutcome as ProjectMcpAuthOutcome, McpServerStatus as ProjectMcpServerStatus,
    WorkspaceTrustStatus as ProjectWorkspaceTrustStatus, append_project_memory,
    clear_project_memory, load_project_memory, project_memory_path,
};

/// A user-provided secret passed out-of-band into a built-in turn so the raw credential is
/// never saved to chat history or shown to the model.
///
/// Resolved values are injected strictly as turn-scoped environment variables on the sandboxed
/// command runner and registered into Entropy's `SecretMasker` so tool output and transcripts
/// redact any accidental echo.
#[derive(Clone, PartialEq, Eq)]
pub struct TurnSecret {
    pub name: String,
    /// Either a literal secret value or a 1Password reference (`op://vault/item/field`).
    pub value: String,
    pub is_onepassword_ref: bool,
}

impl std::fmt::Debug for TurnSecret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TurnSecret")
            .field("name", &self.name)
            .field("value", &"<redacted>")
            .field("is_onepassword_ref", &self.is_onepassword_ref)
            .finish()
    }
}

/// Validates that `name` is a safe, non-loader POSIX environment variable identifier.
pub fn validate_secret_env_name(name: &str) -> anyhow::Result<()> {
    let trimmed = name.trim();
    if trimmed.is_empty() || trimmed.len() > 64 {
        anyhow::bail!("Secret variable name must be 1..64 ASCII identifier characters.");
    }
    let mut chars = trimmed.chars();
    let first = chars.next().unwrap();
    if !(first.is_ascii_alphabetic() || first == '_')
        || !chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
    {
        anyhow::bail!(
            "Secret variable name `{trimmed}` must match `[A-Za-z_][A-Za-z0-9_]*`."
        );
    }
    let upper = trimmed.to_ascii_uppercase();
    const FORBIDDEN_EXACT: &[&str] = &[
        "PATH",
        "HOME",
        "SHELL",
        "USER",
        "LOGNAME",
        "TMPDIR",
        "IFS",
        "ENV",
        "BASH_ENV",
        "ZDOTDIR",
        "NODE_OPTIONS",
        "PYTHONPATH",
        "PYTHONHOME",
        "RUBYOPT",
        "PERL5OPT",
        "GIT_SSH_COMMAND",
        "GIT_EDITOR",
        "GIT_EXEC_PATH",
        "SSL_CERT_FILE",
        "SSL_CERT_DIR",
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "ALL_PROXY",
        "NO_PROXY",
    ];
    if FORBIDDEN_EXACT.contains(&upper.as_str())
        || upper.starts_with("LD_")
        || upper.starts_with("DYLD_")
        || upper.starts_with("SUPERVISER_")
    {
        anyhow::bail!(
            "Secret variable name `{trimmed}` is reserved and cannot be overridden."
        );
    }
    Ok(())
}

/// Resolves turn-scoped secrets (expanding `op://` references via the host 1Password CLI when
/// requested) and validates every variable name before injection.
pub fn resolve_turn_secrets(secrets: &[TurnSecret]) -> anyhow::Result<Vec<(String, String)>> {
    let mut resolved = Vec::with_capacity(secrets.len());
    for secret in secrets {
        let name = secret.name.trim().to_string();
        validate_secret_env_name(&name)?;
        let value = if secret.is_onepassword_ref || secret.value.trim().starts_with("op://") {
            let reference = secret.value.trim();
            if !reference.starts_with("op://") || reference.contains('\n') || reference.contains('\r')
            {
                anyhow::bail!("Invalid 1Password reference for `{name}`.");
            }
            let out = std::process::Command::new("op")
                .args(["read", "--no-newline", reference])
                .stdin(std::process::Stdio::null())
                .output()
                .with_context(|| {
                    format!(
                        "Failed to run 1Password CLI (`op`) to resolve `{name}` ({reference}). Install `op` and sign in first."
                    )
                })?;
            if !out.status.success() {
                let stderr = String::from_utf8_lossy(&out.stderr);
                let detail = stderr.trim();
                anyhow::bail!(
                    "1Password CLI failed to resolve `{name}`: {}",
                    if detail.is_empty() { "unknown error" } else { detail }
                );
            }
            String::from_utf8(out.stdout)
                .with_context(|| format!("1Password value for `{name}` is not valid UTF-8"))?
        } else {
            secret.value.clone()
        };
        if value.is_empty() {
            anyhow::bail!("Secret `{name}` resolved to an empty value.");
        }
        resolved.push((name, value));
    }
    Ok(resolved)
}

/// Optional per-turn harness behavior flags supplied by the UI.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TurnOptions {
    /// When `true`, forces read-only Plan mode (disables shell commands, file edits, hooks, and
    /// custom tools for this turn and instructs the model to produce a concrete plan).
    pub plan_mode: bool,
    /// When `true`, runs in Desk mode (office / meetings / documents workflow): skips coding-only
    /// post-edit build checks and GitHub PR tools, and tailors system prompt guidance toward
    /// transcripts, notes, research, and documents.
    pub desk_mode: bool,
    /// Optional override for `post_edit_check` (`Some("auto")`, `Some("off")`, or a custom command).
    /// When `None`, falls back to `.entropy/config.toml` / `~/.config/entropy/config.toml`.
    pub post_edit_check: Option<String>,
    /// Optional per-chat override for Entropy's opt-in `PersistentShellRunner` (preserves `cwd`
    /// and exported env vars across `bash` turns on macOS Seatbelt projects). When `None`, falls
    /// back to `persistent_shell` in global or trusted `.entropy/config.toml`.
    pub persistent_shell: Option<bool>,
    /// Optional per-chat override for Entropy's zero-idle-cost `web_search` tool (still requires
    /// project `Network::Internet` and the `web` tool group). When `None`, falls back to
    /// `[web_search].enabled` in global or trusted `.entropy/config.toml`.
    pub web_search: Option<bool>,
    /// Optional per-chat provider override for `web_search` (switched via `/web-search <provider>`).
    pub web_search_provider: Option<WebSearchProviderKind>,
    /// Optional per-chat override for Entropy's opt-in minimal context (bash-only) mode.
    /// When `None`, falls back to `minimal_context` / `[toolset]` in global or trusted
    /// `.entropy/config.toml`. Never overrides Superviser's project sandbox, guard, Plan/Desk
    /// mode, or approval policy.
    pub minimal_context: Option<bool>,
    /// Optional per-chat composable [`ToolSet`] override (Entropy v0.19.0 `/tools` presets and
    /// granular tool toggles). When `Some`, supersedes `minimal_context` while still respecting
    /// Superviser's authoritative project sandbox, Plan/Desk mode, network, and capability rules.
    pub toolset: Option<ToolSet>,
    /// Optional per-chat override for Entropy's edit strategy (`Replace` vs opt-in `Hashline`).
    /// When `None`, falls back to `edit_mode` in global or project `.entropy/config.toml`.
    pub edit_mode: Option<EditMode>,
    /// Optional autonomous `/goal` objective to persist on the chat before starting the turn.
    pub goal: Option<String>,
    /// Optional pre-created linked Git worktree to attach when creating a brand-new chat.
    pub worktree: Option<crate::ChatWorktree>,
    /// Out-of-band secrets attached via composer `/secret` or paste detection for this turn only.
    pub turn_secrets: Vec<TurnSecret>,
}

/// Scope for an interactive approval grant in the built-in Entropy harness.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApprovalScope {
    /// Allow only this single tool call.
    Once,
    /// Allow this call and any future non-chained `bash` commands matching `prefix` in this session.
    CommandPrefix(String),
    /// Allow this call and any future calls to this tool name in this session.
    Tool(String),
    /// Auto-allow all tool calls for the remainder of the session (hard safety denylist still applies).
    Session,
}

fn to_entropy_reasoning(level: ReasoningLevel) -> ReasoningEffort {
    match level {
        ReasoningLevel::Default => ReasoningEffort::Auto,
        ReasoningLevel::Off => ReasoningEffort::Off,
        ReasoningLevel::Low => ReasoningEffort::Low,
        ReasoningLevel::Medium => ReasoningEffort::Medium,
        ReasoningLevel::High => ReasoningEffort::High,
        ReasoningLevel::Max => ReasoningEffort::XHigh,
    }
}

/// Resolves whether Entropy's bash-only minimal context mode may activate for a turn.
///
/// Minimal context mode is gated off in read-only Plan mode, Desk mode (which requires document
/// and meeting tools), and projects where shell commands are disabled.
fn effective_minimal_context(
    want_minimal: bool,
    commands_allowed: bool,
    plan_mode: bool,
    desk_mode: bool,
) -> bool {
    want_minimal && commands_allowed && !plan_mode && !desk_mode
}

/// Component-level token breakdown of the built-in Entropy harness's system prompt and tools
/// (computed via `entropy::prompt::build_breakdown`), surfaced in the Context popover & `/context`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PromptContextBreakdown {
    pub system_prompt_tokens: u64,
    pub instructions_tokens: u64,
    pub memory_tokens: u64,
    pub skills_tokens: u64,
    pub goal_tokens: u64,
    pub tools_tokens: u64,
    pub tool_count: usize,
    pub minimal_context: bool,
    pub chat_only: bool,
    pub toolset_label: String,
}

impl PromptContextBreakdown {
    pub fn total_tokens(&self) -> u64 {
        self.system_prompt_tokens
            .saturating_add(self.instructions_tokens)
            .saturating_add(self.memory_tokens)
            .saturating_add(self.skills_tokens)
            .saturating_add(self.goal_tokens)
            .saturating_add(self.tools_tokens)
    }
}

/// Auto-detects a fast project verification command (e.g. `cargo check --message-format=short`,
/// `npx --no-install tsc --noEmit`, `go vet ./...`, `ruff check`) from marker files in `project_root`.
pub fn detected_post_edit_check(project_root: &Path) -> Option<String> {
    detect_post_edit_check(project_root)
}

/// Loads global `~/.config/entropy/config.toml` merged with project `<project_root>/.entropy/config.toml`
/// using Entropy's SHA-256-pinned [`WorkspaceTrustStore`] (fail-closed for untrusted sensitive fields).
pub fn load_project_entropy_config(project_root: &Path) -> LoadedConfig {
    let trust_path = WorkspaceTrustStore::default_path();
    EntropyConfig::load_with_trust(Some(project_root), trust_path.as_deref(), false)
}

/// Returns the current workspace-trust status for `<project_root>/.entropy/config.toml`.
pub fn workspace_trust_status(project_root: &Path) -> WorkspaceTrustStatus {
    load_project_entropy_config(project_root).trust
}

/// Pins the current SHA-256 digest of `<project_root>/.entropy/config.toml` in
/// `~/.config/entropy/trusted-workspaces.json` so sensitive project settings (`[mcp.*]`,
/// `[lsp.*]`, `[[hooks]]`, `post_edit_check`, `[[tools]]`, prompts, etc.) apply for this repo
/// until the file changes or trust is revoked.
pub fn trust_project_workspace(project_root: &Path) -> anyhow::Result<WorkspaceTrustStatus> {
    let cfg_path = EntropyConfig::project_path(project_root);
    let raw = std::fs::read(&cfg_path)
        .with_context(|| format!("reading {}", cfg_path.display()))?;
    let sha = config_sha256_hex(&raw);
    let trust_path = WorkspaceTrustStore::default_path()
        .context("cannot determine config directory for workspace trust store")?;
    WorkspaceTrustStore::trust_and_save(&trust_path, project_root, &sha)?;
    Ok(workspace_trust_status(project_root))
}

/// Revokes persisted workspace trust for `project_root`. Returns `true` if an entry was removed.
pub fn revoke_project_workspace_trust(project_root: &Path) -> anyhow::Result<bool> {
    let trust_path = WorkspaceTrustStore::default_path()
        .context("cannot determine config directory for workspace trust store")?;
    WorkspaceTrustStore::revoke_and_save(&trust_path, project_root)
}

/// Returns the post-edit check command configured in trusted global/project Entropy config
/// (resolving `"auto"`), if any. Untrusted project configs fail closed.
pub fn configured_post_edit_check(project_root: &Path) -> Option<String> {
    let cfg = load_project_entropy_config(project_root).config;
    resolve_post_edit_check(cfg.post_edit_check.as_deref(), project_root)
}

/// Returns `true` when `post_edit_check = "lsp"` is configured in trusted global/project config.
pub fn configured_post_edit_check_is_lsp(project_root: &Path) -> bool {
    let cfg = load_project_entropy_config(project_root).config;
    is_lsp_post_edit_mode(cfg.post_edit_check.as_deref())
}

/// Returns `true` when `persistent_shell = true` is enabled in global or trusted project config.
pub fn configured_persistent_shell(project_root: &Path) -> bool {
    load_project_entropy_config(project_root)
        .config
        .persistent_shell
        == Some(true)
}

/// Returns the configured Entropy [`ToolSet`] for `project_root` and optional `model_alias`
/// (honoring `[model_tools."<model>"]`, `[toolset]`, and legacy `minimal_context` / `ask_user` /
/// `web_fetch` / `web_search` settings with workspace trust enforcement).
pub fn configured_toolset(project_root: &Path, model_alias: Option<&str>) -> ToolSet {
    load_project_entropy_config(project_root)
        .config
        .effective_toolset(None, model_alias)
}

/// Returns `true` when minimal bash-only mode is active in global or trusted project config
/// (via either `minimal_context = true` or `[toolset] preset = "minimal"`).
pub fn configured_minimal_context(project_root: &Path) -> bool {
    configured_toolset(project_root, None).is_bash_only()
}

/// Resolves the effective [`ToolSet`] for a turn by layering per-chat `TurnOptions` over Entropy
/// config (`[model_tools]`, `[toolset]`, legacy flags) and enforcing Superviser's authoritative
/// project capability, network, and Plan/Desk mode boundaries.
///
/// Returns `(effective_toolset, skipped_minimal)` where `skipped_minimal` is `true` when the user
/// explicitly requested bash-only minimal mode but Plan/Desk mode or disabled commands prevented it.
fn resolve_effective_toolset(
    entropy_cfg: &EntropyConfig,
    model_alias: Option<&str>,
    options: &TurnOptions,
    project: &Project,
    commands: bool,
    edits: bool,
    allow_subagents: bool,
) -> (ToolSet, bool) {
    let mut base = entropy_cfg.effective_toolset(None, model_alias);
    let has_explicit_config_toolset =
        !entropy_cfg.toolset.is_empty() || !entropy_cfg.model_tools.is_empty();
    // Preserve Superviser's out-of-the-box `web_fetch` enablement whenever internet + `web` tools
    // are allowed on the project and no explicit `[toolset]` / `web_fetch = false` opted out.
    if options.toolset.is_none()
        && !has_explicit_config_toolset
        && entropy_cfg.web_fetch != Some(false)
        && !base.is_bash_only()
        && !base.is_empty()
        && project.network == Network::Internet
        && project.allows("web")
    {
        base.web_fetch = true;
    }

    let mut set = if let Some(explicit) = options.toolset {
        explicit
    } else if options.minimal_context == Some(true) {
        ToolSet::from_preset(ToolPreset::Minimal)
    } else if options.minimal_context == Some(false) && base.is_bash_only() {
        let mut restored = ToolSet::default();
        if entropy_cfg.ask_user == Some(false) {
            restored.ask_user = false;
        }
        if project.network == Network::Internet
            && project.allows("web")
            && entropy_cfg.web_fetch != Some(false)
        {
            restored.web_fetch = true;
        }
        if entropy_cfg.web_search.is_enabled() {
            restored.web_search = true;
        }
        restored
    } else {
        base
    };

    if options.toolset.is_none() && !set.is_bash_only() && !set.is_empty() {
        match options.web_search {
            Some(true) => set.web_search = true,
            Some(false) => set.web_search = false,
            None => {}
        }
    }

    let explicitly_requested_minimal = options.minimal_context == Some(true)
        || options.toolset.is_some_and(|t| t.is_bash_only());
    let mut skipped_minimal = false;
    if set.is_bash_only()
        && !effective_minimal_context(true, commands, options.plan_mode, options.desk_mode)
    {
        skipped_minimal = explicitly_requested_minimal;
        set = ToolSet::default();
        if entropy_cfg.ask_user == Some(false) {
            set.ask_user = false;
        }
        if project.network == Network::Internet
            && project.allows("web")
            && entropy_cfg.web_fetch != Some(false)
        {
            set.web_fetch = true;
        }
    }

    // Superviser's project capability, isolation, network, and mode rules are authoritative and
    // can only narrow the resolved toolset (never widen it).
    if !commands {
        set.bash = false;
        set.custom = false;
    }
    if !edits {
        set.write = false;
        set.edit = false;
        set.apply_patch = false;
    }
    if !allow_subagents {
        set.subagent = false;
        set.swarm = false;
    }
    if options.plan_mode {
        set.mcp = false;
        set.swarm = false;
        set.board = false;
    }
    if project.network != Network::Internet || !project.allows("web") {
        set.web_fetch = false;
        set.web_search = false;
    }

    (set, skipped_minimal)
}

/// Whether Superviser's own host tool suites (Knowledge, Docs, Speech, PR Watch, Threads,
/// Automations, Workspace Apps) should be attached alongside the resolved Entropy [`ToolSet`].
///
/// Suppressed in `Minimal` (bash-only), `ChatOnly`, `Lean` (4-primitive core), and `ReadOnly`
/// coding presets so low-token presets stay genuinely lean, while always staying active in Desk
/// mode (unless `ChatOnly`) and `Default`/`All` presets.
fn should_attach_superviser_host_tools(toolset: &ToolSet, desk_mode: bool) -> bool {
    if toolset.is_bash_only() || toolset.is_empty() {
        return false;
    }
    if desk_mode {
        return true;
    }
    toolset.mcp || toolset.custom || toolset.tasks || toolset.ask_user
}

/// Returns the configured Entropy edit mode (`Replace` by default, or opt-in `Hashline`).
pub fn configured_edit_mode(project_root: &Path) -> EditMode {
    load_project_entropy_config(project_root)
        .config
        .edit_mode
        .unwrap_or(EditMode::Replace)
}

/// Discovers global and project custom Markdown specialist agents (`.entropy/agents/*.md`,
/// `.claude/agents/*.md`, `~/.config/entropy/agents/*.md`, `~/.claude/agents/*.md`), enforcing
/// Entropy's workspace-trust rules so untrusted repos cannot elevate permissions or endpoints.
pub fn discover_project_agents(project_root: &Path) -> Vec<CustomAgent> {
    let trusted = matches!(
        workspace_trust_status(project_root),
        WorkspaceTrustStatus::Trusted { .. }
    );
    discover_agents(Some(project_root), trusted)
}

/// Formats a specialist `/agent <name> <task>` invocation into a structured prompt sent through
/// the active chat turn (preserving Superviser's sandbox, guard, and approval policies).
pub fn format_custom_agent_prompt(agent: &CustomAgent, task: &str) -> String {
    let trimmed = task.trim();
    let mode_label = match agent.mode {
        SubagentMode::ReadOnly => "read_only",
        SubagentMode::Verify => "verify",
        SubagentMode::Worktree => "worktree",
    };
    let mut out = format!(
        "Adopt the specialist role `{}` ({mode_label} mode).\n\n## Role Instructions\n{}",
        agent.name,
        agent.instructions.trim()
    );
    if !trimmed.is_empty() {
        out.push_str("\n\n## Task\n");
        out.push_str(trimmed);
    }
    out
}

/// Fast zero-subprocess check for Entropy special `@` context mentions
/// (`@diff`, `@staged`, `@problems`, `@git:<ref>`, and inline `@path/to/file#start-end` pins).
pub fn has_special_at_mentions(text: &str) -> bool {
    entropy::has_special_at_mentions(text)
}

/// Expands special `@` context mentions (`@diff`, `@staged`, `@problems`, `@git:<ref>`, and
/// inline `@path/to/file#start-end` / `@path/to/file#line` range pins) into bounded
/// `<context source="...">` blocks using Entropy v0.19.0's hardened Git invocations, merged
/// workspace `hidden_paths` filtering, secret masking, and cached LSP diagnostics. Returns `text`
/// unchanged with zero subprocesses when none are present.
pub fn expand_special_at_mentions(
    app: &App,
    project_id: &str,
    chat_id: Option<&str>,
    text: &str,
) -> String {
    if !has_special_at_mentions(text) {
        return text.to_string();
    }
    let project = app.project(project_id);
    let Some(root) = app
        .effective_chat_root(project_id, chat_id)
        .or_else(|| project.as_ref().map(|p| p.main().to_path_buf()))
    else {
        return text.to_string();
    };
    let canon_root = std::fs::canonicalize(&root).unwrap_or(root);
    let loaded_cfg = load_project_entropy_config(&canon_root);
    let mut hidden_paths = loaded_cfg.config.permissions.hidden_paths.clone();
    if let Some(proj) = project.as_ref() {
        for rule in &proj.hidden_paths {
            if !hidden_paths.contains(rule) {
                hidden_paths.push(rule.clone());
            }
        }
    }
    let path_rules = entropy::PathBoundaryRules::new(hidden_paths, Vec::new());
    let lsp = app.chats.cached_lsp_manager(project_id, &canon_root);

    let extra_secret_vars = collect_config_secret_env_vars(&loaded_cfg.config);
    let mut direct_pairs: Vec<(String, String)> =
        collect_config_direct_secrets(&loaded_cfg.config)
            .into_iter()
            .enumerate()
            .map(|(i, v)| (format!("CONFIG_SECRET_{}", i + 1), v))
            .collect();
    if let Ok(local_key) = secrets::local_api_key(&app.paths)
        && local_key.len() >= entropy::MIN_MASKABLE_SECRET_LEN
    {
        direct_pairs.push(("SUPERVISER_API_KEY".into(), local_key));
    }
    let direct_refs: Vec<(&str, &str)> = direct_pairs
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    let masker = SecretMasker::from_provider_env(&extra_secret_vars, &direct_refs);

    expand_special_at_mentions_with_rules_and_masker(
        text,
        &canon_root,
        lsp.as_deref(),
        &path_rules,
        Some(&masker),
    )
}

/// Updates or clears the persisted autonomous `/goal` objective for an idle built-in chat.
///
/// Acquires the chat's turn lock around load+save so concurrent automations, PR watch triggers,
/// or thread wakes cannot race and get overwritten on disk.
pub fn set_chat_goal(
    app: &App,
    project_id: &str,
    chat_id: &str,
    goal: Option<String>,
) -> anyhow::Result<Option<String>> {
    let session = app.chats.session_for(chat_id);
    let (_stopped, _steer_rx, _follow_up_rx) = session
        .begin_turn(chat_id, project_id)
        .map_err(|_| {
            anyhow::anyhow!(
                "Stop or wait for the current turn to finish before changing the active goal."
            )
        })?;
    struct GoalTurnGuard {
        session: Arc<SessionManager>,
        chat_id: String,
    }
    impl Drop for GoalTurnGuard {
        fn drop(&mut self) {
            self.session.end_turn(&self.chat_id);
        }
    }
    let _turn_guard = GoalTurnGuard {
        session,
        chat_id: chat_id.to_string(),
    };

    let normalized = goal
        .map(|g| g.trim().to_string())
        .filter(|g| !g.is_empty());
    let store = ChatStore::in_data_dir(&app.paths.data);
    let mut chat = store.load(project_id, chat_id)?;
    chat.goal = normalized.clone();
    store.save(&mut chat)?;
    app.bus.emit(AppEvent::Chat(ChatEvent::Goal {
        chat: chat.id,
        goal: normalized.clone(),
    }));
    Ok(normalized)
}

/// Relocates an idle built-in Entropy chat thread (without a linked Git worktree) from
/// `from_project_id` to `to_project_id`, migrating its session file and per-chat metadata
/// (model selection, custom title, pinned/archived flags).
pub fn move_chat_to_project(
    app: &App,
    from_project_id: &str,
    chat_id: &str,
    to_project_id: &str,
) -> anyhow::Result<()> {
    if from_project_id == to_project_id {
        anyhow::bail!("Thread is already in that project.");
    }
    if app.project(from_project_id).is_none() {
        anyhow::bail!("Source project no longer exists.");
    }
    if app.project(to_project_id).is_none() {
        anyhow::bail!("Target project no longer exists.");
    }
    if app.chats.busy(chat_id) {
        anyhow::bail!("Wait for the active turn to finish before moving this thread.");
    }
    if app.chat_worktree(from_project_id, chat_id).is_some() {
        anyhow::bail!(
            "Cannot move a thread with a linked Git worktree because the worktree belongs to its source repository."
        );
    }

    let store = ChatStore::in_data_dir(&app.paths.data);
    let mut chat = store.load(from_project_id, chat_id)?;
    chat.project = to_project_id.to_string();
    store.save(&mut chat)?;
    Chat::delete_in(&app.paths.data, from_project_id, chat_id)?;

    // Drop any idle cached SessionManager so the next turn opens cleanly under the new project root.
    app.chats.stop_and_delete(chat_id);

    // Migrate per-chat metadata (best-effort cleanup of old keys after writing new ones).
    if let Some(model) = app.chat_model(from_project_id, chat_id) {
        let _ = app.set_chat_model(to_project_id, chat_id, Some(model));
        let _ = app.set_chat_model(from_project_id, chat_id, None);
    }
    if let Some(title) = app.chat_title(from_project_id, chat_id) {
        let _ = app.set_chat_title(to_project_id, chat_id, Some(title));
        let _ = app.set_chat_title(from_project_id, chat_id, None);
    }
    if app.archived_chats(from_project_id).iter().any(|id| id == chat_id) {
        let _ = app.set_chat_archived(to_project_id, chat_id, true);
        let _ = app.set_chat_archived(from_project_id, chat_id, false);
    }
    if app.pinned_chats(from_project_id).iter().any(|id| id == chat_id) {
        let _ = app.set_chat_pinned(to_project_id, chat_id, true);
        let _ = app.set_chat_pinned(from_project_id, chat_id, false);
    }
    Ok(())
}

/// Estimates component-level prompt and tool-schema token overhead for the built-in Entropy
/// harness using `entropy::prompt::build_breakdown` without spawning any sandbox or MCP subprocesses.
pub fn estimate_prompt_context_breakdown(
    app: &Arc<App>,
    project_id: &str,
    chat_id: Option<&str>,
    model_alias: Option<&str>,
    options: &TurnOptions,
    active_goal: Option<&str>,
) -> Option<PromptContextBreakdown> {
    let project = app.project(project_id)?;
    let effective_main = app
        .effective_chat_root(&project.id, chat_id)
        .unwrap_or_else(|| project.main().to_path_buf());
    let main = std::fs::canonicalize(&effective_main).ok()?;
    let loaded_cfg = load_project_entropy_config(&main);
    let project_trusted = matches!(loaded_cfg.trust, WorkspaceTrustStatus::Trusted { .. });
    let entropy_cfg = loaded_cfg.config;

    let related: Vec<Folder> = project
        .related()
        .iter()
        .filter_map(|f| {
            Some(Folder {
                path: std::fs::canonicalize(&f.path).ok()?,
                writable: f.writable,
            })
        })
        .collect();
    let (commands, edits, allow_subagents) = (
        !options.plan_mode && project.allows("commands"),
        !options.plan_mode && project.allows("edits"),
        project.allows("subagents"),
    );
    let (effective_toolset, _) = resolve_effective_toolset(
        &entropy_cfg,
        model_alias,
        options,
        &project,
        commands,
        edits,
        allow_subagents,
    );
    let minimal_context = effective_toolset.is_bash_only();
    let chat_only = effective_toolset.is_empty();
    let extra_tools_active = !minimal_context && !chat_only;
    let attach_host_tools = should_attach_superviser_host_tools(&effective_toolset, options.desk_mode);
    let effective_read_only = options.plan_mode || effective_toolset.is_read_only();
    let effective_edits = edits && effective_toolset.allows_edits();
    let effective_commands = commands && effective_toolset.bash;

    let ws_folders: Vec<WorkspaceFolder> = std::iter::once(WorkspaceFolder {
        path: main.clone(),
        writable: true,
    })
    .chain(related.iter().map(|f| WorkspaceFolder {
        path: f.path.clone(),
        writable: f.writable,
    }))
    .collect();

    let want_persistent_shell = project.isolation == Isolation::MacosSandbox
        && options
            .persistent_shell
            .unwrap_or(entropy_cfg.persistent_shell == Some(true));
    let edit_mode = options
        .edit_mode
        .or(entropy_cfg.edit_mode)
        .unwrap_or(EditMode::Replace);

    let mut prompt_cfg = PromptConfig::new(&project.name, main.clone());
    match project.isolation {
        Isolation::MacosSandbox => {
            prompt_cfg.related = ws_folders[1..].to_vec();
            prompt_cfg.environment = "a macOS Seatbelt sandbox".into();
            prompt_cfg.shell_label = if want_persistent_shell {
                "zsh on macOS (persistent cwd/env)".into()
            } else {
                "zsh on macOS".into()
            };
        }
        Isolation::LinuxVm => {
            let (vm_main, vm_rel_paths) = container::vm_paths(&related);
            prompt_cfg.display_main = vm_main;
            prompt_cfg.display_related = related
                .iter()
                .zip(vm_rel_paths)
                .map(|(f, vm_p)| (vm_p, f.writable))
                .collect();
            prompt_cfg.environment = "an isolated Linux VM".into();
            prompt_cfg.shell_label = "bash in Linux VM".into();
        }
    }
    prompt_cfg.commands = effective_commands;
    prompt_cfg.edits = effective_edits;
    prompt_cfg.subagents = allow_subagents && extra_tools_active && effective_toolset.subagent;
    prompt_cfg.internet = project.network == Network::Internet;
    prompt_cfg.trust_project_prompts = project_trusted;
    prompt_cfg.skills = if !extra_tools_active {
        Vec::new()
    } else {
        crate::skills::discover_with_trust(Some(&main), &app.paths.data, project_trusted)
    };
    prompt_cfg.goal = active_goal
        .map(str::trim)
        .filter(|g| !g.is_empty())
        .map(str::to_string);
    prompt_cfg.model = model_alias
        .map(str::trim)
        .filter(|m| !m.is_empty())
        .map(str::to_string);
    let mut approval_rules = entropy_cfg.permissions.clone();
    for rule in &project.hidden_paths {
        if !approval_rules.hidden_paths.contains(rule) {
            approval_rules.hidden_paths.push(rule.clone());
        }
    }
    for rule in &project.write_protected_paths {
        if !approval_rules.write_protected_paths.contains(rule) {
            approval_rules.write_protected_paths.push(rule.clone());
        }
    }
    prompt_cfg.minimal_context = minimal_context;
    prompt_cfg.toolset = Some(effective_toolset);
    prompt_cfg.idle_background_secs = entropy_cfg
        .effective_idle_background_timeout()
        .map(|d| d.as_secs());
    prompt_cfg.foreground_background_secs = entropy_cfg
        .effective_foreground_background_timeout()
        .map(|d| d.as_secs());
    prompt_cfg.resource_meter = entropy_cfg.resource_meter_enabled();
    prompt_cfg.path_rules = approval_rules.path_boundary_rules();
    // Superviser manages its own `<data_dir>/MEMORY.md` per project; prevent Entropy v0.15's
    // default `~/.config/entropy/MEMORY.md` loader from double-injecting global memory.
    prompt_cfg.include_global_memory = false;

    let pb = entropy::prompt::build_breakdown(&prompt_cfg);
    let est_str = |s: &str| -> u64 {
        if s.is_empty() {
            0
        } else {
            entropy::context::estimate_value_tokens(&Value::String(s.to_string()))
        }
    };
    let mut system_prompt = pb.system_prompt;
    let dummy_runner: Option<Arc<dyn CommandRunner>> = effective_commands
        .then(|| Arc::new(entropy::LocalShellRunner::new(&main)) as Arc<dyn CommandRunner>);
    let mut ws = Workspace::new(&ws_folders, dummy_runner.clone(), effective_edits)
        .ok()?
        .with_toolset(effective_toolset)
        .with_max_bash_timeout(entropy_cfg.effective_max_bash_timeout_secs())
        .with_path_rules(approval_rules.path_boundary_rules())
        .with_edit_mode(edit_mode);
    if extra_tools_active
        && effective_toolset.lsp
        && project.isolation == Isolation::MacosSandbox
        && let Some(lsp_mgr) = app.chats.cached_lsp_manager(&project.id, &main)
    {
        ws = ws.with_lsp(lsp_mgr);
    }

    let mut extra_tools: Vec<Arc<dyn ToolProvider>> = Vec::new();
    let mut has_speech_provider = false;
    if extra_tools_active {
        if !options.plan_mode
            && effective_toolset.custom
            && !entropy_cfg.tools.is_empty()
            && let Some(r) = dummy_runner
        {
            extra_tools.push(Arc::new(CustomToolRegistry::new(
                entropy_cfg.tools.clone(),
                r,
            )));
        }
        if effective_toolset.git_read {
            extra_tools.push(Arc::new(GitReadProvider::new(
                main.clone(),
                approval_rules.path_boundary_rules(),
            )));
        }
        if effective_toolset.memory {
            extra_tools.push(Arc::new(MemoryToolProvider::new(
                main.clone(),
                approval_rules.path_boundary_rules(),
                effective_edits && !options.plan_mode,
            )));
        }
        if effective_toolset.board && !options.plan_mode {
            extra_tools.push(Arc::new(BoardToolProvider::new(
                Arc::new(SwarmBoard::new()),
                chat_id.unwrap_or_default(),
                "coordinator",
            )));
        }
        if attach_host_tools {
            system_prompt.push_str(VISUALS_SYSTEM_PROMPT);
        }
        if project.network == Network::Internet && project.allows("web") {
            if effective_toolset.web_fetch {
                extra_tools.push(Arc::new(WebFetchProvider::default()));
            }
            if effective_toolset.web_search {
                let web_search_cfg = effective_web_search_config(
                    &entropy_cfg.web_search,
                    Some(true),
                    options.web_search_provider,
                );
                extra_tools.push(Arc::new(WebSearchProvider::from_config(
                    &web_search_cfg,
                    DEFAULT_WEB_SEARCH_MAX_CHARS,
                )));
            }
            if attach_host_tools && app.feeds.has_any_enabled_tool() {
                let provider = Arc::new(crate::feeds::FeedsToolProvider::new(app.feeds.clone()));
                system_prompt.push_str(&provider.prompt_guidance());
                extra_tools.push(provider as Arc<dyn ToolProvider>);
            }
        }
        if !options.plan_mode && effective_toolset.mcp {
            let mcp_servers = if app.mcp_enabled() {
                effective_mcp_servers(&project, &entropy_cfg)
            } else {
                BTreeMap::new()
            };
            if !mcp_servers.is_empty() {
                if let Some(mgr) = app.chats.cached_mcp_manager(&project.id, &main) {
                    extra_tools.push(mgr as Arc<dyn ToolProvider>);
                } else if let Some(defs) =
                    app.chats.cached_mcp_schema_defs(&main, &mcp_servers)
                {
                    extra_tools.push(Arc::new(StaticDefsToolProvider { defs }));
                }
            }
            if let Some(guidance) = build_mcp_prompt_guidance(
                &project,
                &entropy_cfg,
                app.mcp_enabled(),
                &mcp_servers,
            ) {
                system_prompt.push_str(&guidance);
            }
        }
        if attach_host_tools {
            let citation_counter = Arc::new(std::sync::atomic::AtomicU32::new(1));
            if project.allows("knowledge") && app.knowledge.has_active_libraries() {
                let provider = Arc::new(crate::knowledge::KnowledgeToolProvider::new_with_counter(
                    app.knowledge.clone(),
                    citation_counter.clone(),
                ));
                system_prompt.push_str(&provider.prompt_guidance());
                extra_tools.push(provider as Arc<dyn ToolProvider>);
            }
            if project.allows("documents") {
                let mut docs_project = project.clone();
                if !docs_project.folders.is_empty() {
                    docs_project.folders[0].path = main.clone();
                }
                let provider = Arc::new(crate::docs::DocsToolProvider::new(
                    docs_project,
                    app.bus.clone(),
                    !effective_edits,
                    citation_counter,
                ));
                system_prompt.push_str(&provider.prompt_guidance());
                extra_tools.push(provider as Arc<dyn ToolProvider>);
            }
            if project.allows("audio")
                && (app.speech.has_installed_model()
                    || app.speech.is_recording()
                    || crate::speech::has_project_meetings(&main))
            {
                let mut speech_project = project.clone();
                if !speech_project.folders.is_empty() {
                    speech_project.folders[0].path = main.clone();
                }
                let provider = Arc::new(crate::speech::SpeechToolProvider::new(
                    app.speech.clone(),
                    speech_project,
                    !effective_edits,
                ));
                system_prompt.push_str(&provider.prompt_guidance());
                extra_tools.push(provider as Arc<dyn ToolProvider>);
                has_speech_provider = true;
            }
            if !effective_read_only
                && !options.desk_mode
                && project.allows("pr")
                && crate::git::gh_available()
                && main.ancestors().any(|p| p.join(".git").exists())
            {
                let sid = chat_id.unwrap_or_default().to_string();
                let wt_path =
                    chat_id.and_then(|cid| app.chat_worktree(&project.id, cid).map(|w| w.path));
                let provider = Arc::new(crate::pr_watch::PrWatchToolProvider::new(
                    app,
                    crate::pr_watch::PrToolContext {
                        project_id: project.id.clone(),
                        session_id: sid.clone(),
                        harness: crate::pr_watch::PrWatchHarness::Builtin,
                        model_id: chat_id.and_then(|cid| app.chat_model(&project.id, cid)),
                        root: main.clone(),
                        worktree_path: wt_path,
                        from_mcp: false,
                        trusted_host_client: true,
                    },
                ));
                system_prompt.push_str(&provider.prompt_guidance());
                extra_tools.push(provider as Arc<dyn ToolProvider>);
            }
            let thread_provider = Arc::new(crate::threads::ThreadToolProvider::new(
                app,
                crate::threads::ThreadToolContext {
                    project_id: project.id.clone(),
                    session_id: chat_id.unwrap_or_default().to_string(),
                    harness: "builtin".into(),
                    model_id: chat_id.and_then(|cid| app.chat_model(&project.id, cid)),
                    from_mcp: false,
                    trusted_host_client: true,
                    read_only: effective_read_only,
                },
            ));
            system_prompt.push_str(&thread_provider.prompt_guidance());
            extra_tools.push(thread_provider as Arc<dyn ToolProvider>);

            let machine_provider = Arc::new(crate::peer_tasks::MachineToolProvider::new(
                app,
                crate::peer_tasks::MachineToolContext {
                    project_id: project.id.clone(),
                    session_id: chat_id.unwrap_or_default().to_string(),
                    from_mcp: false,
                    read_only: effective_read_only,
                },
            ));
            system_prompt.push_str(&machine_provider.prompt_guidance());
            extra_tools.push(machine_provider as Arc<dyn ToolProvider>);

            let automation_provider = Arc::new(crate::automations::AutomationToolProvider::new(
                app,
                crate::automations::AutomationToolContext {
                    project_id: project.id.clone(),
                    session_id: chat_id.unwrap_or_default().to_string(),
                    harness: "builtin".into(),
                    model_id: chat_id.and_then(|cid| app.chat_model(&project.id, cid)),
                    from_mcp: false,
                    trusted_host_client: true,
                    read_only: effective_read_only,
                },
            ));
            system_prompt.push_str(&automation_provider.prompt_guidance());
            extra_tools.push(automation_provider as Arc<dyn ToolProvider>);

            let mut app_project = project.clone();
            if !app_project.folders.is_empty() {
                app_project.folders[0].path = main.clone();
            }
            let project_app_provider = Arc::new(crate::project_apps::ProjectAppToolProvider::new(
                app_project,
                app.bus.clone(),
                !effective_edits,
            ));
            system_prompt.push_str(&project_app_provider.prompt_guidance());
            extra_tools.push(project_app_provider as Arc<dyn ToolProvider>);
        }

        if effective_toolset.ask_user {
            let ask_user_provider = Arc::new(AskUserToolProvider {
                chat_id: chat_id.unwrap_or_default().to_string(),
                bus: app.bus.clone(),
                pending_questions: app.chats.pending_questions.clone(),
            });
            extra_tools.push(ask_user_provider as Arc<dyn ToolProvider>);
        }
    }

    let global_custom_prompt = app.custom_system_prompt();
    append_custom_system_prompts(
        &mut system_prompt,
        &global_custom_prompt,
        &project.custom_system_prompt,
    );
    let global_memory = if project.include_global_memory && extra_tools_active {
        crate::memory::load_global_memory(&app.paths.data)
    } else {
        None
    };
    let global_memory_tokens = global_memory
        .as_deref()
        .map(|mem| {
            let mut block = String::new();
            append_global_memory_prompt(&mut block, Some(mem));
            est_str(&block)
        })
        .unwrap_or(0);
    append_mode_system_prompt(
        &mut system_prompt,
        options,
        minimal_context || chat_only,
        &project,
        &main,
        has_speech_provider,
    );
    let system_prompt_tokens = entropy::context::estimate_value_tokens(&json!({
        "role": "system",
        "content": system_prompt,
    }));
    let instructions_tokens = est_str(&pb.project_instructions);
    let memory_tokens = est_str(&pb.memory).saturating_add(global_memory_tokens);
    let skills_tokens = est_str(&pb.skills);
    let goal_tokens = est_str(&pb.goal);

    let subagents: Option<Arc<dyn SubagentHandler>> =
        (allow_subagents && extra_tools_active && effective_toolset.subagent).then(|| {
            Arc::new(BackendSubagentHandler {
                app: Arc::clone(app),
                project: project.clone(),
                parent_model_alias: model_alias.unwrap_or_default().to_string(),
                folders: ws_folders.clone(),
                subagent_cfg: entropy_cfg.subagent.clone(),
                parent_first_step_effort: entropy_cfg.first_step_effort,
                parent_reasoning_summary: entropy_cfg.reasoning_summary,
                parent_verbosity: entropy_cfg.verbosity,
                parent_stream_idle_timeout_secs: entropy_cfg.stream_idle_timeout_secs,
                parent_request_overrides: entropy_cfg.top_level_request_overrides(),
                capabilities: SubagentCapabilities {
                    runner: None,
                    sandbox: SandboxMode::Off,
                    sandbox_writable_paths: Vec::new(),
                    allow_worktree: false,
                    rules: approval_rules.clone(),
                    secret_env_vars: Vec::new(),
                    direct_secrets: Vec::new(),
                    max_depth: entropy_cfg.subagent.max_depth.unwrap_or(1),
                    spend: None,
                    hooks: None,
                },
                lsp: None,
                session: None,
                swarm_enabled: effective_toolset.swarm && !options.plan_mode,
                board: None,
            }) as Arc<dyn SubagentHandler>
        });

    let resource_meter = entropy_cfg.resource_meter_enabled();
    let turn_cfg = TurnConfig {
        store: ChatStore::in_data_dir(&app.paths.data),
        endpoint: ModelEndpoint::new(String::new(), String::new(), String::new(), 64_000),
        system_prompt: String::new(),
        workspace: ws,
        approvals: ApprovalPolicy::Commands,
        approval_rules,
        non_interactive: false,
        subagents,
        extra_tools,
        hooks: None,
        compaction: entropy_cfg.compaction,
        minimal_context,
        resource_meter,
        tasks_enabled: extra_tools_active && effective_toolset.tasks,
        ask_user: false,
        guardian_endpoint: None,
        persistent: false,
        max_steps: MAX_STEPS,
        spend: None,
    };
    let tool_defs = turn_cfg.tool_definitions();
    let tool_count = tool_defs.len();
    let tools_tokens: u64 = tool_defs
        .iter()
        .map(entropy::context::estimate_value_tokens)
        .sum();

    Some(PromptContextBreakdown {
        system_prompt_tokens,
        instructions_tokens,
        memory_tokens,
        skills_tokens,
        goal_tokens,
        tools_tokens,
        tool_count,
        minimal_context,
        chat_only,
        toolset_label: effective_toolset.preset_label().to_string(),
    })
}

/// Returns the resolved `[web_search]` configuration from global or trusted project Entropy config.
pub fn configured_web_search(project_root: &Path) -> WebSearchConfig {
    load_project_entropy_config(project_root).config.web_search
}

/// Resolves the effective `[web_search]` configuration by layering optional per-chat UI overrides
/// on top of global/trusted project config.
pub fn effective_web_search_config(
    base: &WebSearchConfig,
    enabled_override: Option<bool>,
    provider_override: Option<WebSearchProviderKind>,
) -> WebSearchConfig {
    let mut cfg = base.clone();
    if let Some(enabled) = enabled_override {
        cfg.enabled = Some(enabled);
    }
    if let Some(provider) = provider_override {
        if cfg.provider != Some(provider) {
            // Avoid leaking another provider's custom URL or raw API key when switching mid-chat.
            cfg.url = None;
            cfg.api_key = None;
            cfg.api_key_env = None;
        }
        cfg.provider = Some(provider);
    }
    cfg
}

/// Probes live host RAM and computes Entropy's adaptive local [`RuntimeProfile`] for a given
/// context window and active concurrent slot count (used in turn setup and the Chat context
/// popover).
pub fn detect_local_runtime_profile_with_slots(
    context_window: u64,
    total_slots: usize,
) -> RuntimeProfile {
    RuntimeProfile::from_signals_with_slots(
        true,
        context_window,
        probe_host_memory(),
        Some(total_slots.max(1)),
    )
}

/// Probes live host RAM and computes Entropy's adaptive local [`RuntimeProfile`] assuming a
/// single KV-cache slot.
pub fn detect_local_runtime_profile(context_window: u64) -> RuntimeProfile {
    detect_local_runtime_profile_with_slots(context_window, 1)
}

/// Applies trusted Entropy endpoint options (`first_step_effort`, `reasoning_summary`,
/// `stream_idle_timeout_secs`, and sampling/`extra_body` `request_overrides`) to a
/// [`ModelEndpoint`].
fn apply_entropy_endpoint_config(
    mut endpoint: ModelEndpoint,
    cfg: &EntropyConfig,
) -> ModelEndpoint {
    if let Some(first) = cfg.first_step_effort {
        endpoint = endpoint.with_first_step_effort(first);
    }
    if let Some(summary) = cfg.reasoning_summary {
        endpoint = endpoint.with_reasoning_summary(summary);
    }
    if let Some(verbosity) = cfg.verbosity {
        endpoint = endpoint.with_text_verbosity(verbosity);
    }
    if let Some(timeout_secs) = cfg.stream_idle_timeout_secs {
        endpoint = endpoint.with_stream_idle_timeout_secs(timeout_secs);
    }
    let overrides = cfg.top_level_request_overrides();
    if !overrides.is_empty() {
        endpoint = endpoint.with_request_overrides(overrides);
    }
    endpoint
}

/// Classifies a built-in Entropy or Agent Superviser host tool call as safe to replay after an
/// unexpected interruption (`ReplayPolicy::Safe`) or side-effecting (`ReplayPolicy::Unsafe`).
///
/// Read-only Superviser host tools (offline knowledge, document inspection, feeds/weather,
/// meeting search/read, PR status/logs, thread listing/reading, automation listing, and workspace
/// app listing/state reads) are explicitly safe to replay; all mutating or external-action tools
/// (`bash`, `edit`, `write`, `pr_merge`, `pr_push_fix`, `project_app_create`,
/// `project_app_state_write`, `thread_message`, `thread_create`, `automation_*`, `transcribe_audio`,
/// `create_presentation`, `export_docx`, and unknown/MCP tools) default to `ReplayPolicy::Unsafe`.
pub fn superviser_tool_replay_policy(name: &str, raw_args: &str) -> entropy::ReplayPolicy {
    match name {
        crate::knowledge::TOOL_KNOWLEDGE_SEARCH
        | crate::knowledge::TOOL_KNOWLEDGE_READ
        | crate::docs::TOOL_INSPECT_DOCUMENT
        | crate::docs::TOOL_READ_DOCUMENT
        | crate::docs::TOOL_READ_DOCUMENT_IMAGE
        | crate::docs::TOOL_SEARCH_DOCUMENT
        | crate::docs::TOOL_INSPECT_IMAGE
        | crate::feeds::TOOL_NEWS_HEADLINES
        | crate::feeds::TOOL_GET_WEATHER
        | crate::speech::TOOL_READ_MEETING_TRANSCRIPT
        | crate::speech::TOOL_SEARCH_MEETINGS
        | crate::pr_watch::TOOL_PR_STATUS
        | crate::pr_watch::TOOL_PR_CI_LOGS
        | crate::threads::TOOL_THREAD_LIST
        | crate::threads::TOOL_THREAD_READ
        | crate::usage_tool::TOOL_USAGE_LIMITS
        | crate::automations::TOOL_AUTOMATION_LIST
        | crate::project_apps::TOOL_PROJECT_APP_LIST
        | crate::project_apps::TOOL_PROJECT_APP_STATE_READ => entropy::ReplayPolicy::Safe,
        _ => entropy::tools::replay_policy_for_args(name, raw_args),
    }
}

/// Loads a built-in chat and, when it is not actively running, reconciles any interrupted tool
/// calls (via `ReplayPolicy`) and orphaned `"running"` child sub-agent chats left behind by a
/// prior crash or force-quit.
pub fn load_and_reconcile_chat(
    app: &App,
    project_id: &str,
    chat_id: &str,
) -> anyhow::Result<(Chat, ReconcileReport)> {
    let store = ChatStore::in_data_dir(&app.paths.data);
    let mut chat = store.load(project_id, chat_id)?;
    let mut report = ReconcileReport::default();
    if !app.chats.busy(chat_id) {
        report = chat.reconcile_interrupted_with_call(|call| {
            superviser_tool_replay_policy(&call.name, &call.arguments)
        });
        let orphaned = store.reconcile_orphaned_subagents(project_id, chat_id);
        report.orphaned_subagents = orphaned;
        if report.repaired_calls > 0 {
            let _ = store.save(&mut chat);
        }
    }
    Ok((chat, report))
}

/// Full-text search across built-in chats for one project (or all configured projects when
/// `project_id` is `None`), returning `(project_id, hit)` ordered by relevance and recency.
pub fn search_chats(
    app: &App,
    project_id: Option<&str>,
    query: &str,
    limit: usize,
) -> Vec<(String, ChatSearchHit)> {
    let trimmed = query.trim();
    if trimmed.is_empty() || limit == 0 {
        return Vec::new();
    }
    let store = ChatStore::in_data_dir(&app.paths.data);
    let project_ids: Vec<String> = match project_id {
        Some(pid) => vec![pid.to_string()],
        None => app
            .settings
            .lock()
            .unwrap()
            .projects
            .iter()
            .map(|p| p.id.clone())
            .collect(),
    };
    let mut results: Vec<(String, ChatSearchHit)> = Vec::new();
    for pid in project_ids {
        for hit in store.search(&pid, trimmed, limit) {
            results.push((pid.clone(), hit));
        }
    }
    results.sort_by(|(_, a), (_, b)| {
        b.match_count
            .cmp(&a.match_count)
            .then_with(|| b.updated.cmp(&a.updated))
    });
    results.truncate(limit);
    results
}

const MAX_WORKTREE_PATCH_BYTES: u64 = 4 * 1024 * 1024;

/// Validates that `patch_path` is a regular (non-symlink) `entropy-out-wt-*.txt` file inside
/// Entropy's private per-user temp patch directory (`<temp_dir>/entropy-patches-<uid>`) or legacy
/// `<temp_dir>`, preventing prompt-injected sub-agent output from causing arbitrary host file
/// reads, deletes, or `git apply` calls.
fn validate_worktree_patch_path(patch_path: &Path) -> anyhow::Result<PathBuf> {
    let meta = std::fs::symlink_metadata(patch_path)
        .with_context(|| format!("Patch file is no longer on disk ({}).", patch_path.display()))?;
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        bail!("Refusing non-regular or symlink worktree patch path.");
    }
    if !entropy::is_worktree_patch_file(patch_path) {
        bail!("Refusing worktree patch outside Entropy temp patch directory.");
    }
    std::fs::canonicalize(patch_path)
        .with_context(|| format!("resolving worktree patch {}", patch_path.display()))
}

/// Reads and parses a saved worktree sub-agent unified diff patch into a [`crate::git::DiffReport`].
pub fn preview_worktree_patch(patch_path: &Path) -> anyhow::Result<crate::git::DiffReport> {
    use std::io::Read;
    let safe_path = validate_worktree_patch_path(patch_path)?;
    let file = std::fs::File::open(&safe_path)
        .with_context(|| format!("reading worktree patch {}", safe_path.display()))?;
    let mut bytes = Vec::new();
    file.take(MAX_WORKTREE_PATCH_BYTES + 1)
        .read_to_end(&mut bytes)
        .with_context(|| format!("reading worktree patch {}", safe_path.display()))?;
    if bytes.len() as u64 > MAX_WORKTREE_PATCH_BYTES {
        bail!(
            "Worktree patch is too large to preview (>{MAX_WORKTREE_PATCH_BYTES} bytes)."
        );
    }
    let raw = String::from_utf8(bytes)
        .with_context(|| format!("worktree patch {} is not valid UTF-8", safe_path.display()))?;
    Ok(crate::git::parse_unified_diff(&raw))
}

/// Validates (`git apply --check`) and applies a completed `worktree` sub-agent's patch to the
/// project's working tree, returning the `git apply --stat` summary on success.
pub async fn apply_worktree_patch(
    app: &App,
    project_id: &str,
    parent_session: &str,
    subagent_id: &str,
) -> anyhow::Result<String> {
    apply_worktree_patch_with_options(app, project_id, parent_session, subagent_id, false).await
}

struct PatchApplyRollbackGuard<'a> {
    subagents: &'a crate::subagents::SubagentTracker,
    bus: &'a EventBus,
    project_id: String,
    parent_session: String,
    subagent_id: String,
    prev_status: Option<String>,
    armed: bool,
}

impl Drop for PatchApplyRollbackGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            let prev = self.prev_status.clone();
            self.subagents.update_with_scoped(
                &self.project_id,
                &self.parent_session,
                &self.subagent_id,
                self.bus,
                |r| {
                    r.patch_status = prev.clone();
                },
            );
        }
    }
}

/// Validates and applies a completed `worktree` sub-agent's patch, optionally falling back to
/// `git apply --3way` when combining parallel worktree patches.
pub async fn apply_worktree_patch_with_options(
    app: &App,
    project_id: &str,
    parent_session: &str,
    subagent_id: &str,
    allow_three_way: bool,
) -> anyhow::Result<String> {
    let project = app
        .project(project_id)
        .context("that project no longer exists")?;
    let (rec, prev_status) = app
        .subagents
        .try_begin_patch_apply(project_id, parent_session, subagent_id, &app.bus)?;
    let mut rollback = PatchApplyRollbackGuard {
        subagents: &app.subagents,
        bus: &app.bus,
        project_id: project_id.to_string(),
        parent_session: parent_session.to_string(),
        subagent_id: subagent_id.to_string(),
        prev_status,
        armed: true,
    };
    let patch_raw = rec
        .patch_path
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .context("this sub-agent has no saved worktree patch")?;
    let patch_path = validate_worktree_patch_path(Path::new(patch_raw))?;
    let target_root = app
        .effective_chat_root(project_id, Some(parent_session))
        .unwrap_or_else(|| project.main().to_path_buf());
    let loaded_cfg = load_project_entropy_config(&target_root);
    let mut hidden_rules = loaded_cfg.config.permissions.hidden_paths;
    for rule in &project.hidden_paths {
        if !hidden_rules.contains(rule) {
            hidden_rules.push(rule.clone());
        }
    }
    let mut protected_rules = loaded_cfg.config.permissions.write_protected_paths;
    for rule in &project.write_protected_paths {
        if !protected_rules.contains(rule) {
            protected_rules.push(rule.clone());
        }
    }
    if !hidden_rules.is_empty() || !protected_rules.is_empty() {
        let touched_paths =
            crate::git::patch_touched_paths_hardened(&target_root, &patch_path).await?;
        let roots = [target_root.clone()];
        for touched in &touched_paths {
            let full = target_root.join(touched);
            if let Some(rule) = superviser_core::project::matching_path_rule_for_roots(
                &full,
                &roots,
                &hidden_rules,
            ) {
                bail!(
                    "Refusing to apply worktree patch: `{touched}` matches hidden path rule `{rule}`."
                );
            }
            if let Some(rule) = superviser_core::project::matching_path_rule_for_roots(
                &full,
                &roots,
                &protected_rules,
            ) {
                bail!(
                    "Refusing to apply worktree patch: `{touched}` matches write-protected path rule `{rule}`."
                );
            }
        }
    }
    let summary = crate::git::apply_patch_file_hardened_with_options(
        &target_root,
        &patch_path,
        allow_three_way,
    )
    .await?;
    rollback.armed = false;
    app.subagents
        .update_with_scoped(project_id, parent_session, subagent_id, &app.bus, |r| {
            r.patch_status = Some("applied".into());
        });
    Ok(summary)
}

/// Atomically marks a completed `worktree` sub-agent's patch discarded and deletes its saved patch file.
pub fn discard_worktree_patch(
    app: &App,
    project_id: &str,
    parent_session: &str,
    subagent_id: &str,
) -> anyhow::Result<()> {
    let patch_path = app
        .subagents
        .try_discard_patch(project_id, parent_session, subagent_id, &app.bus)?;
    if let Some(raw) = patch_path.as_deref().filter(|s| !s.trim().is_empty())
        && let Ok(safe_path) = validate_worktree_patch_path(Path::new(raw))
    {
        let _ = std::fs::remove_file(safe_path);
    }
    Ok(())
}

/// A tool call currently waiting on user approval in the built-in harness.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingToolApproval {
    pub call: String,
    pub name: String,
    pub arguments: String,
}

type ApprovalMap = Arc<Mutex<HashMap<(String, String), PendingToolApproval>>>;

type WorkspaceKey = (String, PathBuf);
struct WarmLspEntry {
    fingerprint: String,
    manager: Arc<LspManager>,
    last_used: Instant,
}
type LspManagerMap = HashMap<WorkspaceKey, WarmLspEntry>;
type McpConnectLockMap = HashMap<WorkspaceKey, Arc<tokio::sync::Mutex<()>>>;

/// Default idle timeout before warm MCP child processes are reaped to free RAM for local models.
pub const DEFAULT_MCP_IDLE_TIMEOUT: Duration = Duration::from_secs(10 * 60);
/// Default idle timeout before warm stdio LSP servers (rust-analyzer, tsserver, pyright, etc.)
/// are reaped to free RAM for local models.
pub const DEFAULT_LSP_IDLE_TIMEOUT: Duration = Duration::from_secs(15 * 60);

const MAX_CACHED_MCP_SCHEMAS: usize = 64;

struct WarmMcpEntry {
    fingerprint: String,
    manager: Arc<McpManager>,
    last_used: Instant,
}

#[derive(Default)]
struct McpManagersState {
    managers: HashMap<WorkspaceKey, WarmMcpEntry>,
    /// Cached tool definitions keyed by config fingerprint so subsequent turns after idle reap or
    /// app restart advertise MCP tools without spawning child processes until a tool is invoked.
    schema_cache: HashMap<String, Vec<Value>>,
    schema_cache_path: Option<PathBuf>,
    project_gen: HashMap<String, u64>,
    root_gen: HashMap<WorkspaceKey, u64>,
    global_gen: u64,
}

impl McpManagersState {
    fn with_schema_cache(path: PathBuf) -> Self {
        let schema_cache = std::fs::read_to_string(&path)
            .ok()
            .and_then(|raw| serde_json::from_str::<HashMap<String, Vec<Value>>>(&raw).ok())
            .unwrap_or_default();
        Self {
            schema_cache,
            schema_cache_path: Some(path),
            ..Self::default()
        }
    }

    fn generation(&self, project_id: &str, root: &Path) -> (u64, u64, u64) {
        (
            self.global_gen,
            self.project_gen.get(project_id).copied().unwrap_or(0),
            self.root_gen
                .get(&(project_id.to_string(), root.to_path_buf()))
                .copied()
                .unwrap_or(0),
        )
    }

    fn bump_project(&mut self, project_id: &str) {
        let entry = self.project_gen.entry(project_id.to_string()).or_insert(0);
        *entry = entry.wrapping_add(1);
        self.managers.retain(|(pid, _), _| pid != project_id);
    }

    fn bump_root(&mut self, project_id: &str, root: &Path) {
        let key = (project_id.to_string(), root.to_path_buf());
        let entry = self.root_gen.entry(key.clone()).or_insert(0);
        *entry = entry.wrapping_add(1);
        self.managers.remove(&key);
    }

    fn bump_all(&mut self) {
        self.global_gen = self.global_gen.wrapping_add(1);
        self.managers.clear();
    }

    fn record_schemas(&mut self, fingerprint: String, defs: Vec<Value>) -> Option<(PathBuf, String)> {
        if defs.is_empty() {
            return None;
        }
        if self.schema_cache.get(&fingerprint) == Some(&defs) {
            return None;
        }
        if self.schema_cache.len() >= MAX_CACHED_MCP_SCHEMAS
            && !self.schema_cache.contains_key(&fingerprint)
            && let Some(evict) = self.schema_cache.keys().next().cloned()
        {
            self.schema_cache.remove(&evict);
        }
        self.schema_cache.insert(fingerprint, defs);
        let path = self.schema_cache_path.clone()?;
        let payload = serde_json::to_string_pretty(&self.schema_cache).ok()?;
        Some((path, payload))
    }

    fn touch(&mut self, key: &WorkspaceKey, now: Instant) {
        if let Some(entry) = self.managers.get_mut(key) {
            entry.last_used = now;
        }
    }

    fn reap_idle(
        &mut self,
        busy_projects: &HashSet<String>,
        now: Instant,
        idle_timeout: Duration,
    ) -> usize {
        let before = self.managers.len();
        self.managers.retain(|(pid, _), entry| {
            busy_projects.contains(pid)
                || now.saturating_duration_since(entry.last_used) < idle_timeout
        });
        before.saturating_sub(self.managers.len())
    }
}

fn mcp_config_fingerprint(root: &Path, servers: &BTreeMap<String, McpServerConfig>) -> String {
    let raw_sig = serde_json::to_vec(servers).unwrap_or_default();
    format!("{}|{}", root.display(), config_sha256_hex(&raw_sig))
}

/// Read-only `ToolProvider` exposing cached tool definitions for `/context` token accounting
/// without spawning any MCP subprocesses.
struct StaticDefsToolProvider {
    defs: Vec<Value>,
}

impl ToolProvider for StaticDefsToolProvider {
    fn definitions(&self) -> Vec<Value> {
        self.defs.clone()
    }

    fn handles(&self, _name: &str) -> bool {
        false
    }

    fn needs_approval(&self, _name: &str, policy: ApprovalPolicy) -> bool {
        policy != ApprovalPolicy::Never
    }

    fn run(
        &self,
        _name: &str,
        _args: &str,
        _cancelled: watch::Receiver<bool>,
        _output: Option<OutputCallback>,
    ) -> Pin<Box<dyn Future<Output = String> + Send>> {
        Box::pin(async { "MCP tool provider is not active in context preview.".into() })
    }
}

/// Wraps a warm [`McpManager`] so every actual tool call refreshes its idle timestamp.
struct TouchMcpProvider {
    app: Arc<App>,
    key: WorkspaceKey,
    manager: Arc<McpManager>,
}

impl ToolProvider for TouchMcpProvider {
    fn definitions(&self) -> Vec<Value> {
        self.manager.definitions()
    }

    fn handles(&self, name: &str) -> bool {
        self.manager.handles(name)
    }

    fn needs_approval(&self, name: &str, policy: ApprovalPolicy) -> bool {
        self.manager.needs_approval(name, policy)
    }

    fn run(
        &self,
        name: &str,
        args: &str,
        cancelled: watch::Receiver<bool>,
        output: Option<OutputCallback>,
    ) -> Pin<Box<dyn Future<Output = String> + Send>> {
        self.app.chats.touch_mcp_workspace(&self.key);
        let mgr = Arc::clone(&self.manager);
        let name = name.to_string();
        let args = args.to_string();
        Box::pin(async move { mgr.run(&name, &args, cancelled, output).await })
    }
}

/// On-demand [`ToolProvider`] that advertises cached MCP tool schemas with zero child processes
/// spawned, connecting the underlying [`McpManager`] only when the model actually invokes a tool.
struct LazyMcpProvider {
    app: Arc<App>,
    project_id: String,
    root: PathBuf,
    servers: BTreeMap<String, McpServerConfig>,
    cached_defs: Vec<Value>,
    tool_names: HashSet<String>,
    server_prefixes: Vec<String>,
}

impl LazyMcpProvider {
    fn new(
        app: Arc<App>,
        project_id: String,
        root: PathBuf,
        servers: BTreeMap<String, McpServerConfig>,
        cached_defs: Vec<Value>,
    ) -> Self {
        let tool_names: HashSet<String> = cached_defs
            .iter()
            .filter_map(|def| def.pointer("/function/name").and_then(Value::as_str))
            .map(str::to_string)
            .collect();
        let server_prefixes: Vec<String> = servers
            .keys()
            .map(|name| format!("mcp__{name}__"))
            .collect();
        Self {
            app,
            project_id,
            root,
            servers,
            cached_defs,
            tool_names,
            server_prefixes,
        }
    }
}

impl ToolProvider for LazyMcpProvider {
    fn definitions(&self) -> Vec<Value> {
        self.cached_defs.clone()
    }

    fn handles(&self, name: &str) -> bool {
        self.tool_names.contains(name)
            || self
                .server_prefixes
                .iter()
                .any(|prefix| name.starts_with(prefix))
    }

    fn needs_approval(&self, _name: &str, policy: ApprovalPolicy) -> bool {
        policy != ApprovalPolicy::Never
    }

    fn run(
        &self,
        name: &str,
        args: &str,
        cancelled: watch::Receiver<bool>,
        output: Option<OutputCallback>,
    ) -> Pin<Box<dyn Future<Output = String> + Send>> {
        let app = Arc::clone(&self.app);
        let project_id = self.project_id.clone();
        let root = self.root.clone();
        let servers = self.servers.clone();
        let name = name.to_string();
        let args = args.to_string();
        Box::pin(async move {
            if *cancelled.borrow() {
                return "Cancelled.".into();
            }
            let Some(mgr) = app
                .chats
                .mcp_manager_for(&project_id, &root, &servers, false)
                .await
            else {
                return format!("MCP server unavailable for tool `{name}`.");
            };
            app.chats
                .touch_mcp_workspace(&(project_id, root));
            mgr.run(&name, &args, cancelled, output).await
        })
    }
}

/// Active harness turns, per-chat isolated approval sessions, and warm per-(project, root) stdio LSP / MCP managers.
/// A pending `ask_user` interactive clarification request currently awaiting user input.
#[derive(Debug, Clone)]
pub struct PendingUserQuestionRequest {
    pub chat: String,
    pub request_id: String,
    pub questions: Vec<crate::events::UserQuestionItem>,
}

struct PendingQuestionEntry {
    request: PendingUserQuestionRequest,
    responder: tokio::sync::oneshot::Sender<String>,
    bus: EventBus,
}

type PendingQuestionMap = Arc<Mutex<HashMap<String, PendingQuestionEntry>>>;

#[derive(Default)]
pub struct Chats {
    /// Isolated per-chat `SessionManager` instances so "Allow for this session" never leaks across
    /// chats or projects.
    sessions: Mutex<HashMap<String, Arc<SessionManager>>>,
    /// Maps each chat id with a `SessionManager` to its owning project id for cleanup on project removal.
    chat_projects: Mutex<HashMap<String, String>>,
    pending_approvals: ApprovalMap,
    /// Pending `ask_user` interactive question prompts & responders keyed by `request_id`.
    pending_questions: PendingQuestionMap,
    /// Active turn chat ids mapped to their owning project id.
    active_turns: Mutex<HashMap<String, String>>,
    /// Warm per-(project, workspace root) stdio LSP managers alongside their config fingerprint,
    /// so chats in linked Git worktrees don't tear down and respawn the main folder's LSP servers.
    lsp_managers: Mutex<LspManagerMap>,
    /// Warm per-(project, workspace root) MCP managers with invalidation generations so concurrent
    /// `stop_project` / `stop_all` / `invalidate_mcp_project` calls never let an in-flight `connect_all` leak.
    mcp_managers: Mutex<McpManagersState>,
    /// Per-(project, workspace root) async locks serializing `McpManager::connect_all` so concurrent
    /// turns on the same workspace never double-spawn MCP children.
    mcp_connect_locks: Mutex<McpConnectLockMap>,
    /// Opt-in per-chat `PersistentShellRunner` instances preserving `cwd`/exported env across turns,
    /// keyed by chat id alongside a fingerprint of `(main_dir, sandbox_profile_sha256)`.
    persistent_shells: Mutex<HashMap<String, (String, Arc<PersistentShellRunner>)>>,
    /// Shared host-side approval ledger so explicit user clicks on built-in Entropy tool approval
    /// prompts record single-use explicit grants for cross-project thread/automation tools.
    mcp_caps: Option<Arc<crate::state::McpCapabilities>>,
    /// Shared automation store used to resolve target `project_id` when the user approves a
    /// built-in `automation_update`/`automation_delete`/`automation_run_now` tool call.
    automations: Option<Arc<crate::automations::AutomationManager>>,
}

impl Chats {
    pub(crate) fn with_approval_hooks(
        mcp_caps: Arc<crate::state::McpCapabilities>,
        automations: Arc<crate::automations::AutomationManager>,
        mcp_schema_cache_path: PathBuf,
    ) -> Self {
        Self {
            mcp_managers: Mutex::new(McpManagersState::with_schema_cache(mcp_schema_cache_path)),
            mcp_caps: Some(mcp_caps),
            automations: Some(automations),
            ..Self::default()
        }
    }

    /// Resolves a pending `ask_user` interactive question prompt from the UI.
    pub fn respond_user_question(&self, request_id: &str, answer_json: String) -> bool {
        let entry = self
            .pending_questions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(request_id);
        if let Some(entry) = entry {
            let chat = entry.request.chat.clone();
            let req_id = entry.request.request_id.clone();
            let bus = entry.bus.clone();
            let _ = entry.responder.send(answer_json);
            bus.emit(AppEvent::Chat(ChatEvent::UserQuestionResolved {
                chat,
                request_id: req_id,
            }));
            true
        } else {
            false
        }
    }

    /// Pending `ask_user` interactive question currently awaiting an answer for `chat`, if any.
    pub fn pending_question(&self, chat: &str) -> Option<PendingUserQuestionRequest> {
        self.pending_questions_for_chat(chat).into_iter().next()
    }

    /// All pending `ask_user` interactive questions currently awaiting an answer for `chat`,
    /// sorted deterministically by `request_id`.
    pub fn pending_questions_for_chat(&self, chat: &str) -> Vec<PendingUserQuestionRequest> {
        let mut out: Vec<PendingUserQuestionRequest> = self
            .pending_questions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .filter(|e| e.request.chat == chat)
            .map(|e| e.request.clone())
            .collect();
        out.sort_by(|a, b| a.request_id.cmp(&b.request_id));
        out
    }

    /// All currently pending `ask_user` interactive questions, keyed by chat id.
    pub fn all_pending_questions(&self) -> HashMap<String, PendingUserQuestionRequest> {
        self.pending_questions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .map(|e| (e.request.chat.clone(), e.request.clone()))
            .collect()
    }

    /// All currently pending `ask_user` interactive questions across all chats, sorted by `request_id`.
    pub fn all_pending_questions_list(&self) -> Vec<PendingUserQuestionRequest> {
        let mut out: Vec<PendingUserQuestionRequest> = self
            .pending_questions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .map(|e| e.request.clone())
            .collect();
        out.sort_by(|a, b| a.request_id.cmp(&b.request_id));
        out
    }

    fn clear_questions_for_chat(&self, chat: &str) {
        self.pending_questions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|_, entry| entry.request.chat != chat);
    }

    #[cfg(test)]
    pub(crate) fn record_pending_approval_for_test(
        &self,
        project_id: &str,
        chat_id: &str,
        call: &str,
        name: &str,
        arguments: &str,
    ) {
        self.chat_projects
            .lock()
            .unwrap()
            .insert(chat_id.to_string(), project_id.to_string());
        self.pending_approvals.lock().unwrap().insert(
            (chat_id.to_string(), call.to_string()),
            PendingToolApproval {
                call: call.to_string(),
                name: name.to_string(),
                arguments: arguments.to_string(),
            },
        );
    }
    fn session_for(&self, chat: &str) -> Arc<SessionManager> {
        let mut map = self.sessions.lock().unwrap();
        map.entry(chat.to_string())
            .or_insert_with(|| Arc::new(SessionManager::default()))
            .clone()
    }

    /// Registers a running turn without a model, for tests; returns its stop signal.
    #[cfg(test)]
    pub(crate) fn begin_turn_for_test(
        &self,
        chat: &str,
        project: &str,
    ) -> tokio::sync::watch::Receiver<bool> {
        let (stopped, _, _) = self
            .session_for(chat)
            .begin_turn(chat, project)
            .expect("begin test turn");
        stopped
    }

    fn existing_session(&self, chat: &str) -> Option<Arc<SessionManager>> {
        self.sessions.lock().unwrap().get(chat).cloned()
    }

    pub fn busy(&self, chat: &str) -> bool {
        self.existing_session(chat).is_some_and(|s| s.busy(chat))
    }

    pub fn any_busy(&self) -> bool {
        !self.active_turns.lock().unwrap().is_empty()
    }

    /// Returns the IDs of all built-in chats currently running an active turn in `project_id`.
    pub fn busy_sessions_for_project(&self, project_id: &str) -> Vec<String> {
        self.active_turns
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, pid)| pid.as_str() == project_id)
            .map(|(cid, _)| cid.clone())
            .collect()
    }

    pub fn busy_since(&self, chat: &str) -> Option<Instant> {
        self.existing_session(chat).and_then(|s| s.busy_since(chat))
    }

    /// Pending tool approvals currently awaiting a yes/no answer for `chat`.
    pub fn pending_approvals(&self, chat: &str) -> Vec<PendingToolApproval> {
        self.pending_approvals
            .lock()
            .unwrap()
            .iter()
            .filter(|((c, _), _)| c == chat)
            .map(|(_, v)| v.clone())
            .collect()
    }

    /// Every chat's currently pending tool approvals, keyed by chat id.
    pub fn all_pending_approvals(&self) -> HashMap<String, Vec<PendingToolApproval>> {
        let mut out: HashMap<String, Vec<PendingToolApproval>> = HashMap::new();
        for ((chat, _), approval) in self.pending_approvals.lock().unwrap().iter() {
            out.entry(chat.clone()).or_default().push(approval.clone());
        }
        out
    }

    fn clear_approvals_for_chat(&self, chat: &str) {
        self.pending_approvals
            .lock()
            .unwrap()
            .retain(|(c, _), _| c != chat);
    }

    pub fn stop(&self, chat: &str) {
        self.clear_approvals_for_chat(chat);
        self.clear_questions_for_chat(chat);
        if let Some(session) = self.existing_session(chat) {
            session.stop(chat);
        }
    }

    /// Sends a Pi-style mid-turn steering message to a running chat.
    pub fn steer(&self, chat: &str, message: Value) -> bool {
        self.existing_session(chat).is_some_and(|s| s.steer(chat, message))
    }

    /// Queues a follow-up message drained only after the current turn finishes its tool work.
    pub fn follow_up(&self, chat: &str, message: Value) -> bool {
        self.existing_session(chat).is_some_and(|s| s.follow_up(chat, message))
    }

    /// Stops `chat` and marks it deleted so an active turn won't save its file back to disk.
    pub fn stop_and_delete(&self, chat: &str) {
        self.clear_approvals_for_chat(chat);
        self.clear_questions_for_chat(chat);
        self.chat_projects.lock().unwrap().remove(chat);
        self.persistent_shells.lock().unwrap().remove(chat);
        if let Some(session) = self.sessions.lock().unwrap().remove(chat) {
            session.background_processes().stop_all();
            session.stop_and_delete(chat);
        }
    }

    /// Returns (or creates and caches) a per-chat [`PersistentShellRunner`] wrapping `inner`.
    /// Recreates the runner if `fingerprint` (workspace path or sandbox profile) changed.
    pub(crate) fn persistent_shell_for(
        &self,
        chat: &str,
        fingerprint: &str,
        inner: Arc<dyn CommandRunner>,
        root_cwd: &Path,
    ) -> Arc<PersistentShellRunner> {
        let mut guard = self.persistent_shells.lock().unwrap();
        if let Some((fp, existing)) = guard.get(chat)
            && fp == fingerprint
        {
            return Arc::clone(existing);
        }
        let runner = Arc::new(PersistentShellRunner::new(inner, root_cwd));
        guard.insert(chat.to_string(), (fingerprint.to_string(), Arc::clone(&runner)));
        runner
    }

    /// Drops any cached [`PersistentShellRunner`] for `chat` (e.g. when persistent shell is turned off).
    pub fn drop_persistent_shell(&self, chat: &str) {
        self.persistent_shells.lock().unwrap().remove(chat);
    }

    /// Resets `chat`'s persistent shell back to the workspace root with a clean exported env.
    /// Returns `true` if an active persistent shell existed for `chat`.
    pub fn reset_persistent_shell(&self, chat: &str) -> bool {
        if let Some((_, runner)) = self.persistent_shells.lock().unwrap().get(chat) {
            runner.reset();
            true
        } else {
            false
        }
    }

    /// Returns the current working directory tracked by `chat`'s persistent shell, if active.
    pub fn persistent_shell_cwd(&self, chat: &str) -> Option<PathBuf> {
        self.persistent_shells
            .lock()
            .unwrap()
            .get(chat)
            .map(|(_, runner)| runner.current_cwd())
    }

    /// Drops any cached host MCP/LSP managers for `project_id` across its main folder and all
    /// linked worktrees (e.g. when project isolation, network, or `mcp_off` settings change).
    pub(crate) fn invalidate_project_managers(&self, project_id: &str) {
        let project_chats: Vec<String> = self
            .chat_projects
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, p)| p.as_str() == project_id)
            .map(|(c, _)| c.clone())
            .collect();
        if !project_chats.is_empty() {
            let sessions: Vec<Arc<SessionManager>> = {
                let map = self.sessions.lock().unwrap();
                project_chats
                    .iter()
                    .filter_map(|c| map.get(c).cloned())
                    .collect()
            };
            for session in sessions {
                session.background_processes().stop_all();
            }
        }
        self.lsp_managers
            .lock()
            .unwrap()
            .retain(|(pid, _), _| pid != project_id);
        self.mcp_managers.lock().unwrap().bump_project(project_id);
    }

    /// Drops warm LSP and MCP managers scoped to a specific `(project_id, root)` workspace
    /// (for example when a chat's linked Git worktree is deleted).
    pub(crate) fn drop_workspace_managers(&self, project_id: &str, root: &Path) {
        let key = (project_id.to_string(), root.to_path_buf());
        self.lsp_managers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&key);
        self.mcp_managers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .bump_root(project_id, root);
        self.mcp_connect_locks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|k, lock| k != &key || Arc::strong_count(lock) > 1);
    }

    /// Returns (or lazily initializes) a warm [`LspManager`] for `(project_id, root)` when either
    /// `auto_detect` (`post_edit_check = "lsp"`) or an explicit `[lsp.*]` entry is active.
    pub(crate) fn lsp_manager_for(
        &self,
        project_id: &str,
        root: &Path,
        configured: &BTreeMap<String, LspServerConfig>,
        auto_detect: bool,
    ) -> Option<Arc<LspManager>> {
        let key = (project_id.to_string(), root.to_path_buf());
        let has_enabled_custom = configured.values().any(|s| !s.disabled);
        if !auto_detect && !has_enabled_custom {
            self.lsp_managers
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&key);
            return None;
        }
        let cfg_sig = serde_json::to_string(configured).unwrap_or_default();
        let fingerprint = format!("{}|{}|{cfg_sig}", root.display(), auto_detect);
        let mut guard = self.lsp_managers.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = guard.get_mut(&key)
            && existing.fingerprint == fingerprint
        {
            existing.last_used = Instant::now();
            return Some(existing.manager.clone());
        }
        let mgr = Arc::new(LspManager::new(root, configured.clone(), auto_detect));
        guard.insert(
            key,
            WarmLspEntry {
                fingerprint,
                manager: mgr.clone(),
                last_used: Instant::now(),
            },
        );
        Some(mgr)
    }

    /// Returns an already-cached [`LspManager`] for `(project_id, root)` without spawning servers.
    pub(crate) fn cached_lsp_manager(
        &self,
        project_id: &str,
        root: &Path,
    ) -> Option<Arc<LspManager>> {
        let key = (project_id.to_string(), root.to_path_buf());
        let mut guard = self.lsp_managers.lock().unwrap_or_else(|e| e.into_inner());
        let entry = guard.get_mut(&key)?;
        entry.last_used = Instant::now();
        Some(entry.manager.clone())
    }

    /// Drops warm stdio LSP managers that have been idle for at least `idle_timeout` and belong
    /// to projects with no active built-in turns, freeing child-process RAM for local models.
    pub fn reap_idle_lsp_managers(&self, idle_timeout: Duration) -> usize {
        let busy_projects: HashSet<String> = {
            let active = self.active_turns.lock().unwrap_or_else(|e| e.into_inner());
            let chat_projects = self.chat_projects.lock().unwrap_or_else(|e| e.into_inner());
            active
                .keys()
                .filter_map(|chat_id| chat_projects.get(chat_id).cloned())
                .collect()
        };
        let now = Instant::now();
        let mut guard = self.lsp_managers.lock().unwrap_or_else(|e| e.into_inner());
        let before = guard.len();
        guard.retain(|(pid, _), entry| {
            busy_projects.contains(pid) || now.saturating_duration_since(entry.last_used) < idle_timeout
        });
        let reaped = before.saturating_sub(guard.len());
        if reaped > 0 {
            tracing::info!("reaped {reaped} idle LSP workspace(s) to free memory");
        }
        reaped
    }

    /// Returns (or connects and caches) a warm [`McpManager`] for `(project_id, root)` when at
    /// least one eligible MCP server is configured.
    pub(crate) async fn mcp_manager_for(
        &self,
        project_id: &str,
        root: &Path,
        servers: &BTreeMap<String, McpServerConfig>,
        force_reconnect: bool,
    ) -> Option<Arc<McpManager>> {
        let key = (project_id.to_string(), root.to_path_buf());
        if servers.is_empty() {
            self.mcp_managers
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .bump_root(project_id, root);
            return None;
        }
        let fingerprint = mcp_config_fingerprint(root, servers);
        if !force_reconnect {
            let mut state = self.mcp_managers.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(existing) = state.managers.get_mut(&key)
                && existing.fingerprint == fingerprint
            {
                existing.last_used = Instant::now();
                return Some(existing.manager.clone());
            }
        }
        // Serialize connection per (project, root) so concurrent turns coalesce onto one warm `McpManager`.
        let connect_lock = {
            let mut locks = self.mcp_connect_locks.lock().unwrap_or_else(|e| e.into_inner());
            locks
                .entry(key.clone())
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
                .clone()
        };
        let _connect_guard = connect_lock.lock().await;
        let start_gen = {
            let mut state = self.mcp_managers.lock().unwrap_or_else(|e| e.into_inner());
            if !force_reconnect
                && let Some(existing) = state.managers.get_mut(&key)
                && existing.fingerprint == fingerprint
            {
                existing.last_used = Instant::now();
                return Some(existing.manager.clone());
            }
            state.generation(project_id, root)
        };
        let mgr = Arc::new(McpManager::connect_all(servers, root).await);
        let discovered_defs = mgr.definitions();
        let to_persist = {
            let mut state = self.mcp_managers.lock().unwrap_or_else(|e| e.into_inner());
            if state.generation(project_id, root) != start_gen {
                return None;
            }
            state.managers.insert(
                key,
                WarmMcpEntry {
                    fingerprint: fingerprint.clone(),
                    manager: mgr.clone(),
                    last_used: Instant::now(),
                },
            );
            state.record_schemas(fingerprint, discovered_defs)
        };
        if let Some((path, payload)) = to_persist {
            let _ = superviser_core::paths::write_private(&path, payload.as_bytes());
        }
        Some(mgr)
    }

    /// Returns a warm cached [`McpManager`] for `(project_id, root)` without triggering connections.
    pub(crate) fn cached_mcp_manager(
        &self,
        project_id: &str,
        root: &Path,
    ) -> Option<Arc<McpManager>> {
        let key = (project_id.to_string(), root.to_path_buf());
        self.mcp_managers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .managers
            .get(&key)
            .map(|entry| entry.manager.clone())
    }

    /// Returns cached MCP tool definitions for `(root, servers)` without spawning servers.
    pub(crate) fn cached_mcp_schema_defs(
        &self,
        root: &Path,
        servers: &BTreeMap<String, McpServerConfig>,
    ) -> Option<Vec<Value>> {
        if servers.is_empty() {
            return None;
        }
        let fingerprint = mcp_config_fingerprint(root, servers);
        self.mcp_managers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .schema_cache
            .get(&fingerprint)
            .cloned()
    }

    pub(crate) fn touch_mcp_workspace(&self, key: &WorkspaceKey) {
        self.mcp_managers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .touch(key, Instant::now());
    }

    /// Drops warm MCP managers that have been idle for at least `idle_timeout` and belong to
    /// projects with no active built-in turns, freeing child-process RAM for local models.
    pub fn reap_idle_mcp_managers(&self, idle_timeout: Duration) -> usize {
        let busy_projects: HashSet<String> = {
            let active = self.active_turns.lock().unwrap_or_else(|e| e.into_inner());
            let chat_projects = self.chat_projects.lock().unwrap_or_else(|e| e.into_inner());
            active
                .keys()
                .filter_map(|chat_id| chat_projects.get(chat_id).cloned())
                .collect()
        };
        let reaped = self
            .mcp_managers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .reap_idle(&busy_projects, Instant::now(), idle_timeout);
        if reaped > 0 {
            tracing::info!("reaped {reaped} idle MCP workspace(s) to free memory");
        }
        reaped
    }

    /// Returns a [`ToolProvider`] for configured MCP servers:
    /// - Reuses a warm cached [`McpManager`] immediately when its config fingerprint matches.
    /// - When tool schemas are already cached for this config fingerprint (e.g. after an idle reap
    ///   or app restart), returns a [`LazyMcpProvider`] that starts MCP child processes strictly on
    ///   first tool use (zero idle RAM).
    /// - When an MCP server is cold (no cached schemas yet), briefly awaits the handshake (up to
    ///   3 seconds) so Step 1 immediately exposes the real `mcp__<server>__*` tool definitions
    ///   rather than confusing the model with an empty tool list; falls back to
    ///   [`PendingMcpProvider`] if the handshake takes longer.
    pub(crate) async fn mcp_provider_or_pending_async(
        &self,
        app: &Arc<App>,
        project_id: &str,
        root: &Path,
        servers: &BTreeMap<String, McpServerConfig>,
    ) -> Option<Arc<dyn ToolProvider>> {
        let key = (project_id.to_string(), root.to_path_buf());
        if servers.is_empty() {
            self.mcp_managers
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .bump_root(project_id, root);
            return None;
        }
        let fingerprint = mcp_config_fingerprint(root, servers);
        {
            let mut state = self.mcp_managers.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(existing) = state.managers.get_mut(&key)
                && existing.fingerprint == fingerprint
            {
                existing.last_used = Instant::now();
                return Some(Arc::new(TouchMcpProvider {
                    app: Arc::clone(app),
                    key,
                    manager: existing.manager.clone(),
                }) as Arc<dyn ToolProvider>);
            }
            if let Some(cached_defs) = state.schema_cache.get(&fingerprint).cloned()
                && !cached_defs.is_empty()
            {
                return Some(Arc::new(LazyMcpProvider::new(
                    Arc::clone(app),
                    project_id.to_string(),
                    root.to_path_buf(),
                    servers.clone(),
                    cached_defs,
                )) as Arc<dyn ToolProvider>);
            }
        }

        // Cold server with no cached schemas: give it a brief 3s window to finish connecting so
        // its tools are immediately advertised on Step 1; if slower, hand off to PendingMcpProvider.
        let server_names: Vec<String> = servers.keys().cloned().collect();
        let (tx, mut rx) = watch::channel(None);
        let app_c = Arc::clone(app);
        let pid = project_id.to_string();
        let root_c = root.to_path_buf();
        let servers_c = servers.clone();
        tokio::spawn(async move {
            if let Some(mgr) = app_c
                .chats
                .mcp_manager_for(&pid, &root_c, &servers_c, false)
                .await
            {
                let _ = tx.send(Some(mgr));
            }
        });
        if tokio::time::timeout(Duration::from_secs(3), rx.changed())
            .await
            .is_ok()
            && let Some(mgr) = rx.borrow().clone()
        {
            return Some(Arc::new(TouchMcpProvider {
                app: Arc::clone(app),
                key,
                manager: mgr,
            }) as Arc<dyn ToolProvider>);
        }
        Some(Arc::new(PendingMcpProvider::new(server_names, rx)) as Arc<dyn ToolProvider>)
    }

    /// Drops any cached [`McpManager`] for `project_id` so the next turn or `/mcp` check reconnects.
    pub fn invalidate_mcp_project(&self, project_id: &str) {
        self.mcp_managers.lock().unwrap().bump_project(project_id);
    }

    /// Drops all cached [`McpManager`] instances across every project (used when global MCP
    /// settings or `~/.config/entropy/config.toml` servers change).
    pub fn invalidate_all_mcp(&self) {
        self.mcp_managers.lock().unwrap().bump_all();
    }

    /// Stops every active turn for `project` and clears its chats' session approvals.
    pub fn stop_project(&self, project: &str) {
        let mut chats_for_project: HashSet<String> = {
            let mut active = self.active_turns.lock().unwrap();
            let ids: HashSet<String> = active
                .iter()
                .filter(|(_, p)| p.as_str() == project)
                .map(|(c, _)| c.clone())
                .collect();
            active.retain(|_, p| p.as_str() != project);
            ids
        };
        {
            let mut map = self.chat_projects.lock().unwrap();
            for (c, p) in map.iter() {
                if p == project {
                    chats_for_project.insert(c.clone());
                }
            }
            map.retain(|_, p| p != project);
        }
        if !chats_for_project.is_empty() {
            self.pending_approvals
                .lock()
                .unwrap()
                .retain(|(c, _), _| !chats_for_project.contains(c));
            self.pending_questions
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .retain(|_, entry| !chats_for_project.contains(&entry.request.chat));
            self.persistent_shells
                .lock()
                .unwrap()
                .retain(|c, _| !chats_for_project.contains(c));
        }
        self.lsp_managers
            .lock()
            .unwrap()
            .retain(|(pid, _), _| pid != project);
        self.mcp_managers.lock().unwrap().bump_project(project);
        self.mcp_connect_locks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|(pid, _), lock| pid != project || Arc::strong_count(lock) > 1);
        let removed: Vec<Arc<SessionManager>> = {
            let mut map = self.sessions.lock().unwrap();
            chats_for_project
                .iter()
                .filter_map(|c| map.remove(c))
                .collect()
        };
        for session in removed {
            session.background_processes().stop_all();
            session.stop_project(project);
        }
    }

    /// Stops every active turn (when the app quits).
    pub fn stop_all(&self) {
        self.pending_approvals.lock().unwrap().clear();
        self.pending_questions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.active_turns.lock().unwrap().clear();
        self.chat_projects.lock().unwrap().clear();
        self.lsp_managers.lock().unwrap().clear();
        self.mcp_managers.lock().unwrap().bump_all();
        self.mcp_connect_locks.lock().unwrap().clear();
        self.persistent_shells.lock().unwrap().clear();
        let all: Vec<Arc<SessionManager>> = self.sessions.lock().unwrap().drain().map(|(_, s)| s).collect();
        for session in all {
            session.background_processes().stop_all();
            session.stop_all();
        }
    }

    pub fn answer(&self, chat: &str, call: &str, allow: bool) {
        self.answer_with_scope(chat, call, allow, ApprovalScope::Once);
    }

    /// Answers a pending tool approval and, when `allow` is true, atomically registers any
    /// session-scoped command-prefix, tool, or auto-allow rule on THIS chat's session only
    /// if that exact approval was actually pending.
    pub fn answer_with_scope(&self, chat: &str, call: &str, allow: bool, scope: ApprovalScope) {
        let session = self.session_for(chat);
        let (allow_prefix, allow_tool, auto_allow_session) = match scope {
            ApprovalScope::Once => (None, None, false),
            ApprovalScope::CommandPrefix(prefix) => (Some(prefix), None, false),
            ApprovalScope::Tool(tool_name) => (None, Some(tool_name), false),
            ApprovalScope::Session => (None, None, true),
        };
        let pending = self
            .pending_approvals
            .lock()
            .unwrap()
            .remove(&(chat.to_string(), call.to_string()));
        if allow
            && let Some(ref approval) = pending
            && let Some(ref mcp_caps) = self.mcp_caps
            && let Some(project_id) = self.chat_projects.lock().unwrap().get(chat).cloned()
            && let Some((tool_name, target_project)) = extract_builtin_approval_target(
                &approval.name,
                &approval.arguments,
                &project_id,
                self.automations.as_deref(),
            )
        {
            mcp_caps.record_approval(
                &project_id,
                chat,
                &tool_name,
                target_project.as_deref(),
                true,
            );
        }
        let _ = session.answer_checked_with_overrides(
            chat,
            call,
            allow,
            allow_prefix,
            allow_tool,
            auto_allow_session,
        );
    }

    pub fn is_auto_allow_session_for(&self, chat: &str) -> bool {
        self.existing_session(chat).is_some_and(|s| s.is_auto_allow_session())
    }

    pub fn session_allowed_prefixes_for(&self, chat: &str) -> Vec<String> {
        self.existing_session(chat)
            .map(|s| s.session_allowed_prefixes())
            .unwrap_or_default()
    }

    pub fn session_allowed_tools_for(&self, chat: &str) -> Vec<String> {
        self.existing_session(chat)
            .map(|s| s.session_allowed_tools())
            .unwrap_or_default()
    }

    pub fn clear_session_approvals_for(&self, chat: &str) {
        if let Some(session) = self.existing_session(chat) {
            session.clear_session_approvals();
        }
    }

    pub fn clear_session_approvals(&self) {
        let all: Vec<Arc<SessionManager>> = self.sessions.lock().unwrap().values().cloned().collect();
        for session in all {
            session.clear_session_approvals();
        }
    }

    /// Cancels a single running sync or background swarm sub-agent inside `chat`'s `SessionManager`.
    pub fn cancel_subagent(&self, chat: &str, subagent_id: &str) -> bool {
        self.existing_session(chat)
            .is_some_and(|s| s.cancel_subagent_for_chat(chat, subagent_id))
    }

    /// Cancels all running sync and background swarm sub-agents inside `chat`'s `SessionManager`.
    pub fn cancel_all_subagents(&self, chat: &str) -> usize {
        self.existing_session(chat)
            .map_or(0, |s| s.cancel_all_subagents_for_chat(chat))
    }
}

fn extract_builtin_approval_target(
    tool_name: &str,
    arguments: &str,
    caller_project_id: &str,
    automations: Option<&crate::automations::AutomationManager>,
) -> Option<(String, Option<String>)> {
    let lower = tool_name.trim().to_ascii_lowercase();
    match lower.as_str() {
        crate::threads::TOOL_THREAD_READ
        | crate::threads::TOOL_THREAD_MESSAGE
        | crate::threads::TOOL_THREAD_CREATE
        | crate::automations::TOOL_AUTOMATION_CREATE => {
            let parsed: Value = serde_json::from_str(arguments).unwrap_or_else(|_| json!({}));
            let target_proj = parsed
                .get("project_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(caller_project_id)
                .to_string();
            Some((lower, Some(target_proj)))
        }
        crate::automations::TOOL_AUTOMATION_UPDATE
        | crate::automations::TOOL_AUTOMATION_DELETE
        | crate::automations::TOOL_AUTOMATION_RUN_NOW => {
            let parsed: Value = serde_json::from_str(arguments).unwrap_or_else(|_| json!({}));
            let id = parsed
                .get("id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())?;
            let target_proj = automations?.get(id)?.project_id;
            Some((lower, Some(target_proj)))
        }
        _ => None,
    }
}

/// Builds an OpenAI-format user message: plain string when text-only, or multimodal content array
/// with `image_url` data URIs (and an optional local-paths metadata part) when images are attached.
pub fn user_message(
    text: &str,
    images: &[crate::attachments::ImageAttachment],
    image_paths_note: Option<&str>,
) -> Value {
    if images.is_empty() {
        return json!({ "role": "user", "content": text });
    }
    let mut parts: Vec<Value> = Vec::with_capacity(images.len() + 2);
    if !text.is_empty() {
        parts.push(json!({ "type": "text", "text": text }));
    }
    if let Some(note) = image_paths_note.filter(|s| !s.is_empty()) {
        parts.push(json!({
            "type": "text",
            "text": note,
            "superviser_meta": true,
        }));
    }
    for img in images {
        parts.push(json!({
            "type": "image_url",
            "image_url": { "url": img.data_url() },
        }));
    }
    json!({ "role": "user", "content": parts })
}

/// Adds the user's message (with optional image attachments) to a chat (a new one without `chat`)
/// and starts the harness on it. If `chat` is already running, queues the message as a Pi-style
/// mid-turn steer so the model adapts without aborting.
pub fn send(
    app: Arc<App>,
    project: &str,
    chat: Option<&str>,
    text: &str,
    images: &[crate::attachments::ImageAttachment],
    model: &str,
) -> anyhow::Result<String> {
    send_with_options(app, project, chat, text, images, model, TurnOptions::default())
}

struct ActiveTurnGuard {
    app: Arc<App>,
    session: Arc<SessionManager>,
    chat_id: String,
    finished: bool,
}

impl Drop for ActiveTurnGuard {
    fn drop(&mut self) {
        self.app.chats.clear_approvals_for_chat(&self.chat_id);
        self.app.chats.active_turns.lock().unwrap_or_else(|e| e.into_inner()).remove(&self.chat_id);
        self.session.end_turn(&self.chat_id);
        if !self.finished {
            self.app.bus.emit(AppEvent::Chat(ChatEvent::State {
                chat: self.chat_id.clone(),
                busy: false,
                error: Some("Turn terminated unexpectedly".into()),
            }));
        }
    }
}

/// Same as [`send`], with explicit per-turn harness options (Plan mode, post-edit check override).
pub fn send_with_options(
    app: Arc<App>,
    project: &str,
    chat: Option<&str>,
    text: &str,
    images: &[crate::attachments::ImageAttachment],
    model: &str,
    options: TurnOptions,
) -> anyhow::Result<String> {
    if images.len() > crate::attachments::MAX_IMAGES_PER_MESSAGE {
        bail!("Too many images (max {}).", crate::attachments::MAX_IMAGES_PER_MESSAGE);
    }
    for img in images {
        img.validate()?;
    }
    if text.trim().is_empty() && images.is_empty() {
        bail!("Enter a message or attach an image.");
    }
    let project = app.project(project).context("that project no longer exists")?;
    let effective_images: Vec<crate::attachments::ImageAttachment> = if images.is_empty() {
        Vec::new()
    } else {
        let img_root = app
            .effective_chat_root(&project.id, chat)
            .unwrap_or_else(|| project.main().to_path_buf());
        let max_dim = app.effective_image_max_dimension(Some(&img_root));
        crate::attachments::resize_images(images, max_dim)?
    };
    let include_paths = app.settings.lock().unwrap().include_image_paths;
    let path_note = crate::attachments::format_image_paths_note_with_policy(
        &effective_images,
        Some(&project),
        include_paths,
    );
    let message = user_message(text, &effective_images, path_note.as_deref());

    // Pi-style mid-turn steering: if this chat is already busy, inject the guidance mid-loop!
    if let Some(id) = chat
        && app.chats.busy(id)
        && app.chats.steer(id, message.clone())
    {
        return Ok(id.to_string());
    }

    let (loaded_model, context_window) = app.loaded(model).context("Load the chat's model first.")?;
    let reasoning_effort = to_entropy_reasoning(app.model_reasoning(&loaded_model.id));
    app.touch(&loaded_model.id);

    let created_new_with_worktree = chat.is_none() && options.worktree.is_some();
    let store = ChatStore::in_data_dir(&app.paths.data);
    // Acquire the turn lock BEFORE loading from disk so a concurrent finishing turn or
    // compaction cannot save between `store.load()` and `begin_turn()` and get overwritten.
    let (session, stopped, steer_rx, follow_up_rx, mut chat) = match chat {
        Some(id) => {
            let session = app.chats.session_for(id);
            let (stopped, steer_rx, follow_up_rx) = session.begin_turn(id, &project.id)?;
            let loaded = match store.load(&project.id, id) {
                Ok(mut loaded) => {
                    loaded.reconcile_interrupted_with_call(|call| {
                        superviser_tool_replay_policy(&call.name, &call.arguments)
                    });
                    store.reconcile_orphaned_subagents(&project.id, id);
                    loaded
                }
                Err(e) => {
                    session.end_turn(id);
                    return Err(e);
                }
            };
            (session, stopped, steer_rx, follow_up_rx, loaded)
        }
        None => {
            let created = Chat::new(&project.id);
            if let Some(wt) = options.worktree.clone() {
                app.set_chat_worktree(&project.id, &created.id, Some(wt))?;
            }
            let session = app.chats.session_for(&created.id);
            let (stopped, steer_rx, follow_up_rx) = session.begin_turn(&created.id, &project.id)?;
            (session, stopped, steer_rx, follow_up_rx, created)
        }
    };
    app.chats
        .chat_projects
        .lock()
        .unwrap()
        .insert(chat.id.clone(), project.id.clone());
    app.chats
        .active_turns
        .lock()
        .unwrap()
        .insert(chat.id.clone(), project.id.clone());

    // Capture a lightweight Git tree snapshot before this turn's tools run, off the caller thread
    // so UI turns never stall on `git add -A` / `git write-tree`.
    let turn_msg_index = chat.messages.len();

    let goal_updated = if let Some(raw_goal) = options
        .goal
        .as_deref()
        .map(str::trim)
        .filter(|g| !g.is_empty())
        && chat.goal.as_deref() != Some(raw_goal)
    {
        chat.goal = Some(raw_goal.to_string());
        true
    } else {
        false
    };

    chat.messages.push(message.clone());
    if let Err(e) = store.save(&mut chat) {
        if created_new_with_worktree {
            let _ = app.set_chat_worktree(&project.id, &chat.id, None);
        }
        app.chats.clear_approvals_for_chat(&chat.id);
        app.chats.active_turns.lock().unwrap().remove(&chat.id);
        session.end_turn(&chat.id);
        return Err(e);
    }
    let id = chat.id.clone();
    if goal_updated {
        app.bus.emit(AppEvent::Chat(ChatEvent::Goal {
            chat: id.clone(),
            goal: chat.goal.clone(),
        }));
    }
    app.bus.emit(AppEvent::Chat(ChatEvent::State {
        chat: id.clone(),
        busy: true,
        error: None,
    }));

    tokio::spawn(async move {
        let _awake = Awake::hold();
        let mut turn_guard = ActiveTurnGuard {
            app: app.clone(),
            session: session.clone(),
            chat_id: chat.id.clone(),
            finished: false,
        };
        app.sync_upstreams().await;
        let cp_store = app.checkpoints.clone();
        let cp_root = app
            .effective_chat_root(&project.id, Some(&chat.id))
            .unwrap_or_else(|| project.main().to_path_buf());
        let cp_project = project.id.clone();
        let cp_chat = chat.id.clone();
        if let Ok(Err(e)) = tokio::task::spawn_blocking(move || {
            cp_store.capture(&cp_root, &cp_project, &cp_chat, turn_msg_index)
        })
        .await
        {
            tracing::debug!("checkpoint capture skipped: {e:#}");
        }
        if *stopped.borrow() || session.is_deleted(&chat.id) {
            if !session.is_deleted(&chat.id) {
                // The user message was already persisted on disk before checkpoint capture;
                // emit it so the live UI stays consistent with disk when stopped early.
                app.bus.emit(AppEvent::Chat(ChatEvent::Message {
                    chat: chat.id.clone(),
                    message,
                }));
            }
            turn_guard.finished = true;
            drop(turn_guard);
            app.bus.emit(AppEvent::Chat(ChatEvent::State {
                chat: chat.id.clone(),
                busy: false,
                error: None,
            }));
            return;
        }
        // Emit `ChatEvent::Message` only after the checkpoint is persisted so UI listeners
        // refreshing checkpoints on message arrival immediately see the new snapshot.
        app.bus.emit(AppEvent::Chat(ChatEvent::Message {
            chat: chat.id.clone(),
            message,
        }));
        let result = run_project_turn(
            &app,
            &project,
            (&loaded_model.alias, context_window, reasoning_effort),
            options,
            store,
            &mut chat,
            session,
            stopped,
            steer_rx,
            follow_up_rx,
        )
        .await;
        turn_guard.finished = true;
        drop(turn_guard);
        app.bus.emit(AppEvent::Chat(ChatEvent::State {
            chat: chat.id.clone(),
            busy: false,
            error: result.err().map(|e| format!("{e:#}")),
        }));
    });
    Ok(id)
}

/// Explicitly compacts older turns of an idle chat (`/compact`).
pub async fn compact(app: &App, project_id: &str, chat_id: &str, model: &str) -> anyhow::Result<Option<String>> {
    compact_with_focus(app, project_id, chat_id, model, None).await
}

/// Explicitly compacts older turns of an idle chat with optional focus guidance (`/compact [focus]`).
pub async fn compact_with_focus(
    app: &App,
    project_id: &str,
    chat_id: &str,
    model: &str,
    focus: Option<&str>,
) -> anyhow::Result<Option<String>> {
    let project = app.project(project_id).context("that project no longer exists")?;
    let (loaded_model, context_window) = app.loaded(model).context("Load a model first to compact this chat.")?;
    let guard = app.guard_url().context("the guard is not running")?;
    let session = app.chats.session_for(chat_id);
    let (mut stopped, steer_rx, follow_up_rx) = session
        .begin_turn(chat_id, &project.id)
        .map_err(|_| anyhow::anyhow!("Wait for the current turn to finish before compacting."))?;
    // Drop steering channels immediately so concurrent sends fail instead of silently steering
    // into a compaction call that never consumes them.
    drop(steer_rx);
    drop(follow_up_rx);
    app.chats
        .active_turns
        .lock()
        .unwrap()
        .insert(chat_id.to_string(), project.id.clone());
    struct CompactTurnGuard<'a> {
        app: &'a App,
        session: Arc<SessionManager>,
        chat_id: String,
    }
    impl Drop for CompactTurnGuard<'_> {
        fn drop(&mut self) {
            self.app.chats.active_turns.lock().unwrap_or_else(|e| e.into_inner()).remove(&self.chat_id);
            self.session.end_turn(&self.chat_id);
            self.app.bus.emit(AppEvent::Chat(ChatEvent::State {
                chat: self.chat_id.clone(),
                busy: false,
                error: None,
            }));
        }
    }
    app.bus.emit(AppEvent::Chat(ChatEvent::State {
        chat: chat_id.to_string(),
        busy: true,
        error: None,
    }));
    let _compact_guard = CompactTurnGuard {
        app,
        session: session.clone(),
        chat_id: chat_id.to_string(),
    };

    let effective_root = app
        .effective_chat_root(&project.id, Some(chat_id))
        .unwrap_or_else(|| project.main().to_path_buf());
    let loaded_cfg = load_project_entropy_config(&effective_root);
    let endpoint = apply_entropy_endpoint_config(
        ModelEndpoint::new(
            format!("{}{}/v1/chat/completions", guard.trim_end_matches("/v1"), project.guard_path()),
            secrets::local_api_key(&app.paths)?,
            loaded_model.alias,
            context_window,
        ),
        &loaded_cfg.config,
    );
    let store = ChatStore::in_data_dir(&app.paths.data);
    let mut chat = store.load(&project.id, chat_id)?;
    let focus_trimmed = focus.map(str::trim).filter(|s| !s.is_empty());
    let summary = tokio::select! {
        res = compact_chat_with_config(
            &store,
            &endpoint,
            &mut chat,
            4,
            focus_trimmed,
            &loaded_cfg.config.compaction,
        ) => res?,
        _ = stopped.wait_for(|&s| s) => {
            bail!("Compaction cancelled.");
        }
    };
    if session.is_deleted(chat_id) {
        let _ = Chat::delete_in(&app.paths.data, &project.id, chat_id);
        bail!("Chat was deleted while compacting.");
    }
    if summary.is_some() {
        let tracker = session.file_tracker();
        tracker.clear_read_ranges();
        tracker.clear_loaded_instructions();
        app.bus.emit(AppEvent::Chat(ChatEvent::Notice {
            chat: chat.id.clone(),
            text: "Compacted earlier turns into a summary checkpoint.".into(),
        }));
    }
    Ok(summary)
}

/// Distills an idle chat into a clean, goal-directed handoff brief and creates a fresh linked
/// child chat (`parent_id = chat_id`) with a clean context window and KV cache (`/handoff [goal]`).
pub async fn handoff(
    app: &App,
    project_id: &str,
    chat_id: &str,
    model: &str,
    next_goal: &str,
) -> anyhow::Result<HandoffResult> {
    let project = app.project(project_id).context("that project no longer exists")?;
    let (loaded_model, context_window) = app
        .loaded(model)
        .context("Load a model first to hand off this chat.")?;
    let guard = app.guard_url().context("the guard is not running")?;
    let session = app.chats.session_for(chat_id);
    let (mut stopped, steer_rx, follow_up_rx) = session
        .begin_turn(chat_id, &project.id)
        .map_err(|_| anyhow::anyhow!("Wait for the current turn to finish before handing off."))?;
    drop(steer_rx);
    drop(follow_up_rx);
    app.chats
        .active_turns
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(chat_id.to_string(), project.id.clone());
    struct HandoffTurnGuard<'a> {
        app: &'a App,
        session: Arc<SessionManager>,
        chat_id: String,
    }
    impl Drop for HandoffTurnGuard<'_> {
        fn drop(&mut self) {
            self.app
                .chats
                .active_turns
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&self.chat_id);
            self.session.end_turn(&self.chat_id);
            self.app.bus.emit(AppEvent::Chat(ChatEvent::State {
                chat: self.chat_id.clone(),
                busy: false,
                error: None,
            }));
        }
    }
    app.bus.emit(AppEvent::Chat(ChatEvent::State {
        chat: chat_id.to_string(),
        busy: true,
        error: None,
    }));
    let _handoff_guard = HandoffTurnGuard {
        app,
        session: session.clone(),
        chat_id: chat_id.to_string(),
    };

    let effective_root = app
        .effective_chat_root(&project.id, Some(chat_id))
        .unwrap_or_else(|| project.main().to_path_buf());
    let loaded_cfg = load_project_entropy_config(&effective_root);
    let endpoint = apply_entropy_endpoint_config(
        ModelEndpoint::new(
            format!("{}{}/v1/chat/completions", guard.trim_end_matches("/v1"), project.guard_path()),
            secrets::local_api_key(&app.paths)?,
            loaded_model.alias,
            context_window,
        ),
        &loaded_cfg.config,
    );
    let store = ChatStore::in_data_dir(&app.paths.data);
    let source = store.load(&project.id, chat_id)?;
    let result = tokio::select! {
        res = handoff_chat(&store, &endpoint, &source, next_goal) => res?,
        _ = stopped.wait_for(|&s| s) => {
            bail!("Handoff cancelled.");
        }
    };
    if session.is_deleted(chat_id) {
        let _ = Chat::delete_in(&app.paths.data, &project.id, &result.chat.id);
        bail!("Source chat was deleted while handing off.");
    }
    if let Some(m) = app.chat_model(&project.id, chat_id) {
        let _ = app.set_chat_model(&project.id, &result.chat.id, Some(m));
    }
    if let Some(wt) = app.chat_worktree(&project.id, chat_id) {
        let _ = app.set_chat_worktree(&project.id, &result.chat.id, Some(wt));
    }
    Ok(result)
}

/// Distills durable, project-specific lessons from `chat_id` into `<project>/.entropy/MEMORY.md`
/// while strictly deduplicating and enforcing Entropy's 3,000-char cap (`/learn [focus]`).
pub async fn learn_project_memory(
    app: &App,
    project_id: &str,
    chat_id: &str,
    model: &str,
    focus: Option<&str>,
) -> anyhow::Result<LearnMemoryResult> {
    if app.chats.busy(chat_id) {
        bail!("Wait for the current turn to finish before running `/learn`.");
    }
    let project = app.project(project_id).context("that project no longer exists")?;
    let (loaded_model, context_window) = app
        .loaded(model)
        .context("Load a model first to distill lessons with `/learn`.")?;
    let guard = app.guard_url().context("the guard is not running")?;
    let effective_root = app
        .effective_chat_root(&project.id, Some(chat_id))
        .unwrap_or_else(|| project.main().to_path_buf());
    let loaded_cfg = load_project_entropy_config(&effective_root);
    let endpoint = apply_entropy_endpoint_config(
        ModelEndpoint::new(
            format!("{}{}/v1/chat/completions", guard.trim_end_matches("/v1"), project.guard_path()),
            secrets::local_api_key(&app.paths)?,
            loaded_model.alias,
            context_window,
        ),
        &loaded_cfg.config,
    );
    let store = ChatStore::in_data_dir(&app.paths.data);
    let chat = store.load(&project.id, chat_id)?;
    let extra_secret_vars = collect_config_secret_env_vars(&loaded_cfg.config);
    register_process_stripped_env_vars(&extra_secret_vars);
    let mut direct_secrets = collect_config_direct_secrets(&loaded_cfg.config);
    direct_secrets.extend(collect_endpoint_direct_secrets(&endpoint));
    let direct_pairs: Vec<(&str, &str)> = direct_secrets
        .iter()
        .map(|s| ("CONFIG_SECRET", s.as_str()))
        .collect();
    let masker = SecretMasker::from_provider_env(&extra_secret_vars, &direct_pairs);
    let masker_ref = (!masker.is_empty()).then_some(&masker);
    distill_project_memory_with_masker(&endpoint, &chat, &effective_root, focus, masker_ref).await
}

/// Exports a built-in chat transcript as secret-masked Markdown or JSON (`/export [md|json] [path]`),
/// safely confined to the chat's effective project folder and respecting `hidden_paths` /
/// `write_protected_paths`.
pub fn export_chat(
    app: &App,
    project_id: &str,
    chat_id: &str,
    format: ExportFormat,
    target_path: Option<&str>,
) -> anyhow::Result<(PathBuf, usize)> {
    let project = app
        .project(project_id)
        .context("that project no longer exists")?;
    let effective_root = app
        .effective_chat_root(&project.id, Some(chat_id))
        .unwrap_or_else(|| project.main().to_path_buf());
    let canon_root = std::fs::canonicalize(&effective_root)
        .with_context(|| format!("{} is gone", effective_root.display()))?;
    let loaded_cfg = load_project_entropy_config(&canon_root);

    let mut approval_rules = loaded_cfg.config.permissions.clone();
    for rule in &project.hidden_paths {
        if !approval_rules.hidden_paths.contains(rule) {
            approval_rules.hidden_paths.push(rule.clone());
        }
    }
    for rule in &project.write_protected_paths {
        if !approval_rules.write_protected_paths.contains(rule) {
            approval_rules.write_protected_paths.push(rule.clone());
        }
    }
    let path_rules = approval_rules.path_boundary_rules();

    let store = ChatStore::in_data_dir(&app.paths.data);
    let chat = store.load(&project.id, chat_id)?;

    let extra_secret_vars = collect_config_secret_env_vars(&loaded_cfg.config);
    register_process_stripped_env_vars(&extra_secret_vars);
    let mut direct_secrets = collect_config_direct_secrets(&loaded_cfg.config);
    if let Some(proj_cfg) = loaded_cfg.project.as_ref() {
        direct_secrets.extend(collect_config_direct_secrets(proj_cfg));
    }
    if let Ok(local_key) = secrets::local_api_key(&app.paths)
        && local_key.len() >= entropy::MIN_MASKABLE_SECRET_LEN
    {
        direct_secrets.push(local_key);
    }
    let direct_pairs: Vec<(&str, &str)> = direct_secrets
        .iter()
        .map(|s| ("CONFIG_SECRET", s.as_str()))
        .collect();
    let masker = SecretMasker::from_provider_env(&extra_secret_vars, &direct_pairs);
    let masker_ref = (!masker.is_empty()).then_some(&masker);

    let dest = match target_path.map(str::trim).filter(|s| !s.is_empty()) {
        Some(raw) => {
            let candidate = Path::new(raw);
            let joined = if candidate.is_absolute() {
                candidate.to_path_buf()
            } else {
                canon_root.join(candidate)
            };
            let resolved = resolve_real_path(&joined)
                .context("Export path could not be resolved safely.")?;
            if !resolved.starts_with(&canon_root) || resolved == canon_root {
                bail!("Export path must stay inside the project folder.");
            }
            if resolved.is_dir() {
                bail!("Export path `{raw}` is a directory; include a filename.");
            }
            resolved
        }
        None => {
            let exports_dir = canon_root.join("exports");
            if let Ok(meta) = std::fs::symlink_metadata(&exports_dir)
                && meta.file_type().is_symlink()
            {
                bail!("Refusing to export through symlinked `exports/` directory.");
            }
            let slug_source = if chat.title.trim().is_empty() {
                "chat"
            } else {
                chat.title.trim()
            };
            let slug: String = slug_source
                .chars()
                .map(|c| {
                    if c.is_ascii_alphanumeric() {
                        c.to_ascii_lowercase()
                    } else {
                        '-'
                    }
                })
                .collect::<String>()
                .split('-')
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join("-");
            let slug: String = if slug.is_empty() {
                "chat".into()
            } else {
                slug.chars().take(40).collect()
            };
            let short_id: String = chat.id.chars().take(8).collect();
            let ext = format.extension();
            let mut candidate = exports_dir.join(format!("{slug}-{short_id}.{ext}"));
            let mut suffix = 2u32;
            while candidate.exists() {
                candidate = exports_dir.join(format!("{slug}-{short_id}-{suffix}.{ext}"));
                suffix += 1;
            }
            resolve_real_path(&candidate)
                .context("Export destination could not be resolved safely.")?
        }
    };

    if !dest.starts_with(&canon_root) {
        bail!("Export path must stay inside the project folder.");
    }
    let roots = [canon_root.clone()];
    if path_rules.is_hidden(&dest, &roots)
        || superviser_core::project::matching_path_rule_for_roots(
            &dest,
            &roots,
            &approval_rules.write_protected_paths,
        )
        .is_some()
    {
        bail!("Refusing to export to hidden or write-protected path.");
    }
    if let Ok(meta) = std::fs::symlink_metadata(&dest)
        && meta.file_type().is_symlink()
    {
        bail!("Refusing to overwrite symlink at export destination.");
    }
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating export directory {}", parent.display()))?;
    }
    let written = chat.export_to_file(&dest, format, masker_ref)?;
    Ok((dest, written))
}

/// Builds concise MCP prompt guidance so models know:
/// 1. Which external MCP servers are attached and that they are NOT limited to workspace files
///    (they can combine web info + external app MCP tools freely).
/// 2. Why any configured MCP servers are currently unavailable (off globally, offline project,
///    or host stdio blocked under Linux VM isolation) instead of getting confused.
pub(crate) fn build_mcp_prompt_guidance(
    project: &Project,
    cfg: &EntropyConfig,
    global_mcp_enabled: bool,
    active_servers: &BTreeMap<String, McpServerConfig>,
) -> Option<String> {
    if cfg.mcp.is_empty() {
        return None;
    }

    let mut out = String::from("\n\n## External MCP Servers\n");
    if !active_servers.is_empty() {
        let names: Vec<String> = active_servers.keys().map(|n| format!("`{n}`")).collect();
        out.push_str(&format!(
            "- Connected MCP servers: {} (tools are prefixed `mcp__<server>__<tool>`).\n\
             - You are NOT restricted to editing files in the current project. When the user asks to gather information (for example via web search/fetch) or read/write data in an external app or service through an MCP server, call the relevant `mcp__*` tools directly even if the task has nothing to do with the project's workspace files.\n",
            names.join(", ")
        ));
    }

    let mut blocked_notes: Vec<String> = Vec::new();
    if !global_mcp_enabled {
        let configured: Vec<String> = cfg
            .mcp
            .iter()
            .filter(|(_, s)| s.enabled)
            .map(|(n, _)| format!("`{n}`"))
            .collect();
        if !configured.is_empty() {
            blocked_notes.push(format!(
                "Configured MCP servers ({}) are currently disabled globally — if the user asks to use one, let them know they can enable MCP in Settings → MCP tools or the chat `+` menu.",
                configured.join(", ")
            ));
        }
    } else {
        for (name, srv) in &cfg.mcp {
            if !srv.enabled || active_servers.contains_key(name) {
                continue;
            }
            if project.mcp_off.iter().any(|off| off == name) {
                blocked_notes.push(format!(
                    "`{name}` is disabled for this project (can be toggled on in the chat `+` menu)."
                ));
            } else if srv.is_http() && project.network != Network::Internet {
                blocked_notes.push(format!(
                    "`{name}` is a remote HTTP MCP server and requires Internet access on this project."
                ));
            } else if !srv.is_http() && project.isolation != Isolation::MacosSandbox {
                blocked_notes.push(format!(
                    "`{name}` is a local host stdio MCP server and is blocked under Linux VM isolation (switch this project to macOS Sandbox in Settings → Projects to use it)."
                ));
            }
        }
    }

    for note in &blocked_notes {
        out.push_str(&format!("- {note}\n"));
    }

    if active_servers.is_empty() && blocked_notes.is_empty() {
        None
    } else {
        Some(out)
    }
}

/// Filters configured MCP servers against a project's isolation, network, and `mcp_off` rules.
pub(crate) fn effective_mcp_servers(
    project: &Project,
    cfg: &EntropyConfig,
) -> BTreeMap<String, McpServerConfig> {
    cfg.mcp
        .iter()
        .filter(|(name, srv)| {
            if !srv.enabled || project.mcp_off.iter().any(|off| off == *name) {
                return false;
            }
            if srv.is_http() {
                project.network == Network::Internet
            } else {
                // Never spawn host-side stdio MCP processes for a Linux VM-isolated project.
                project.isolation == Isolation::MacosSandbox
            }
        })
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

/// Connects (or reuses cached) Entropy MCP servers for `project_id` and returns their live statuses
/// (reflecting recovered HTTP servers and live `disabled_tools` filtering).
pub async fn mcp_statuses(
    app: &App,
    project_id: &str,
    reconnect: bool,
) -> anyhow::Result<Vec<McpServerStatus>> {
    if !app.mcp_enabled() {
        app.chats.invalidate_mcp_project(project_id);
        return Ok(Vec::new());
    }
    let project = app.project(project_id).context("that project no longer exists")?;
    let main = std::fs::canonicalize(project.main())
        .with_context(|| format!("{} is gone", project.main().display()))?;
    let loaded = load_project_entropy_config(&main);
    let servers = effective_mcp_servers(&project, &loaded.config);
    if servers.is_empty() {
        app.chats.invalidate_mcp_project(&project.id);
        return Ok(Vec::new());
    }
    let Some(mgr) = app
        .chats
        .mcp_manager_for(&project.id, &main, &servers, reconnect)
        .await
    else {
        return Ok(Vec::new());
    };
    Ok(mgr.live_statuses())
}

/// Summary of one MCP server tool alongside its current enabled/disabled status (Entropy v0.19.0).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpServerToolItem {
    pub remote_name: String,
    pub qualified_name: String,
    pub description: String,
    pub enabled: bool,
}

/// Lists all discovered tools for `server_name` on `project_id` (including tools currently hidden
/// by per-server `disabled_tools`), so `/mcp tools <server>` can inspect and toggle them.
pub async fn mcp_server_tools(
    app: &App,
    project_id: &str,
    server_name: &str,
) -> anyhow::Result<Vec<McpServerToolItem>> {
    if !app.mcp_enabled() {
        anyhow::bail!("MCP servers are currently disabled in Settings → MCP tools.");
    }
    let project = app.project(project_id).context("that project no longer exists")?;
    let main = std::fs::canonicalize(project.main())
        .with_context(|| format!("{} is gone", project.main().display()))?;
    let loaded = load_project_entropy_config(&main);
    let servers = effective_mcp_servers(&project, &loaded.config);
    if !servers.contains_key(server_name) {
        anyhow::bail!("MCP server `{server_name}` is not active for this project.");
    }
    let Some(mgr) = app
        .chats
        .mcp_manager_for(&project.id, &main, &servers, false)
        .await
    else {
        return Ok(Vec::new());
    };
    let mut items: Vec<McpServerToolItem> = mgr
        .all_live_tools()
        .into_iter()
        .filter(|t| t.server == server_name)
        .map(|t| {
            let enabled = mgr.is_tool_enabled(&t);
            McpServerToolItem {
                remote_name: t.remote_name,
                qualified_name: t.qualified_name,
                description: t.description,
                enabled,
            }
        })
        .collect();
    items.sort_by(|a, b| a.remote_name.cmp(&b.remote_name));
    Ok(items)
}

/// Toggles a single tool on a connected MCP server live without reconnecting (`disabled_tools`),
/// matching Entropy v0.19.0's per-server `/mcp` tool manager.
pub async fn set_mcp_tool_enabled(
    app: &App,
    project_id: &str,
    server_name: &str,
    tool_name: &str,
    enabled: bool,
) -> anyhow::Result<bool> {
    if !app.mcp_enabled() {
        anyhow::bail!("MCP servers are currently disabled in Settings → MCP tools.");
    }
    let project = app.project(project_id).context("that project no longer exists")?;
    let main = std::fs::canonicalize(project.main())
        .with_context(|| format!("{} is gone", project.main().display()))?;
    let loaded = load_project_entropy_config(&main);
    let servers = effective_mcp_servers(&project, &loaded.config);
    if !servers.contains_key(server_name) {
        anyhow::bail!("MCP server `{server_name}` is not active for this project.");
    }
    let Some(mgr) = app
        .chats
        .mcp_manager_for(&project.id, &main, &servers, false)
        .await
    else {
        anyhow::bail!("MCP server `{server_name}` could not be connected.");
    };
    let live_tools = mgr.all_live_tools();
    let matched_remote = live_tools
        .iter()
        .find(|t| {
            t.server == server_name
                && (t.remote_name == tool_name || t.qualified_name == tool_name)
        })
        .map(|t| t.remote_name.clone())
        .with_context(|| {
            format!("Tool `{tool_name}` was not found on MCP server `{server_name}`.")
        })?;

    let mut next_disabled: HashMap<String, HashSet<String>> = HashMap::new();
    for t in &live_tools {
        if !mgr.is_tool_enabled(t) {
            next_disabled
                .entry(t.server.clone())
                .or_default()
                .insert(t.remote_name.clone());
        }
    }
    let entry = next_disabled.entry(server_name.to_string()).or_default();
    let changed = if enabled {
        entry.remove(&matched_remote)
    } else {
        entry.insert(matched_remote)
    };
    next_disabled.retain(|_, set| !set.is_empty());
    mgr.set_disabled_tools(next_disabled);
    Ok(changed)
}

/// Runs Entropy's MCP 2025-03-26 OAuth 2.0 interactive PKCE + Dynamic Client Registration login
/// flow for `server_name` in `project_id`, opening the system browser and storing tokens (`0o600`).
pub async fn authorize_mcp_server(
    app: &App,
    project_id: &str,
    server_name: &str,
) -> anyhow::Result<McpAuthOutcome> {
    let project = app.project(project_id).context("that project no longer exists")?;
    anyhow::ensure!(
        project.network == Network::Internet,
        "Enable internet access for this project before authenticating a remote MCP server."
    );
    let main = std::fs::canonicalize(project.main())
        .with_context(|| format!("{} is gone", project.main().display()))?;
    let loaded = load_project_entropy_config(&main);
    let cfg = loaded
        .config
        .mcp
        .get(server_name)
        .with_context(|| {
            format!(
                "MCP server `{server_name}` is not configured in `~/.config/entropy/config.toml` or a trusted `.entropy/config.toml`."
            )
        })?;
    let outcome = authorize_mcp_oauth(server_name, cfg, None, true, None).await?;
    app.chats.invalidate_mcp_project(&project.id);
    Ok(outcome)
}

/// Summary of one user-global MCP server stored in `~/.config/entropy/config.toml`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GlobalMcpServerEntry {
    pub name: String,
    pub enabled: bool,
    pub is_http: bool,
    pub target_display: String,
    pub command: String,
    pub args: Vec<String>,
    pub url: Option<String>,
}

/// Validates and normalizes an MCP server table key for `~/.config/entropy/config.toml`.
pub fn validate_mcp_server_name(raw: &str) -> anyhow::Result<String> {
    let name = raw.trim();
    if name.is_empty() {
        anyhow::bail!("Enter a server name (e.g. `github` or `filesystem`).");
    }
    if name.len() > 64 {
        anyhow::bail!("Server name is too long (max 64 characters).");
    }
    if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
    {
        anyhow::bail!(
            "Server name may only contain letters, digits, hyphens (`-`), and underscores (`_`)."
        );
    }
    Ok(name.to_string())
}

/// Quote-aware argument splitter for the Settings → MCP stdio arguments field.
pub fn parse_mcp_args_line(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut escape = false;
    for ch in raw.chars() {
        if escape {
            cur.push(ch);
            escape = false;
            continue;
        }
        if ch == '\\' && quote != Some('\'') {
            escape = true;
            continue;
        }
        if let Some(q) = quote {
            if ch == q {
                quote = None;
            } else {
                cur.push(ch);
            }
            continue;
        }
        match ch {
            '"' | '\'' => quote = Some(ch),
            c if c.is_whitespace() => {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            }
            c => cur.push(c),
        }
    }
    if escape {
        cur.push('\\');
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn entry_from_mcp_config(name: &str, cfg: &McpServerConfig) -> GlobalMcpServerEntry {
    let is_http = cfg.is_http();
    let target_display = if is_http {
        cfg.target_display()
    } else if cfg.args.is_empty() {
        cfg.command.clone()
    } else {
        format!("{} {}", cfg.command, redact_mcp_cli_args(&cfg.args))
    };
    GlobalMcpServerEntry {
        name: name.to_string(),
        enabled: cfg.enabled,
        is_http,
        target_display,
        command: cfg.command.clone(),
        args: cfg.args.clone(),
        url: cfg.url.clone(),
    }
}

/// Lists all globally configured MCP servers from `~/.config/entropy/config.toml`.
pub fn list_global_mcp_servers() -> Vec<GlobalMcpServerEntry> {
    let Some(path) = EntropyConfig::global_path() else {
        return Vec::new();
    };
    list_global_mcp_servers_in(&path)
}

pub(crate) fn list_global_mcp_servers_in(path: &Path) -> Vec<GlobalMcpServerEntry> {
    let Ok(cfg) = EntropyConfig::load_file(path) else {
        return Vec::new();
    };
    cfg.mcp
        .iter()
        .map(|(name, srv)| entry_from_mcp_config(name, srv))
        .collect()
}

/// Adds or updates a global MCP server entry in `~/.config/entropy/config.toml`.
pub fn upsert_global_mcp_server(
    app: &App,
    name: &str,
    is_http: bool,
    command: &str,
    args_line: &str,
    url: &str,
    enabled: bool,
) -> anyhow::Result<GlobalMcpServerEntry> {
    let path = EntropyConfig::global_path()
        .context("Could not locate `~/.config/entropy/config.toml`.")?;
    let entry =
        upsert_global_mcp_server_in(&path, name, is_http, command, args_line, url, enabled)?;
    app.chats.invalidate_all_mcp();
    app.bus.emit(AppEvent::Projects);
    Ok(entry)
}

pub(crate) fn upsert_global_mcp_server_in(
    path: &Path,
    raw_name: &str,
    is_http: bool,
    command: &str,
    args_line: &str,
    url: &str,
    enabled: bool,
) -> anyhow::Result<GlobalMcpServerEntry> {
    let name = validate_mcp_server_name(raw_name)?;
    let cfg_entry = if is_http {
        let trimmed_url = url.trim();
        let parsed = reqwest::Url::parse(trimmed_url)
            .context("Enter a valid `http://` or `https://` MCP endpoint URL.")?;
        if !matches!(parsed.scheme(), "http" | "https") {
            anyhow::bail!("MCP URL must use `http://` or `https://`.");
        }
        McpServerConfig {
            url: Some(trimmed_url.to_string()),
            enabled,
            ..Default::default()
        }
    } else {
        let cmd = command.trim();
        if cmd.is_empty() {
            anyhow::bail!("Enter a command to run (e.g. `npx`, `uvx`, or `/path/to/server`).");
        }
        McpServerConfig {
            command: cmd.to_string(),
            args: parse_mcp_args_line(args_line),
            enabled,
            ..Default::default()
        }
    };

    let mut cfg = if path.exists() {
        EntropyConfig::load_file(path)
            .with_context(|| format!("reading {}", path.display()))?
    } else {
        EntropyConfig::default()
    };
    let entry = entry_from_mcp_config(&name, &cfg_entry);
    cfg.mcp.insert(name, cfg_entry);
    cfg.save_file(path)
        .with_context(|| format!("saving {}", path.display()))?;
    Ok(entry)
}

/// Toggles an individual global MCP server's `enabled` flag in `~/.config/entropy/config.toml`.
pub fn set_global_mcp_server_enabled(
    app: &App,
    name: &str,
    enabled: bool,
) -> anyhow::Result<()> {
    let path = EntropyConfig::global_path()
        .context("Could not locate `~/.config/entropy/config.toml`.")?;
    set_global_mcp_server_enabled_in(&path, name, enabled)?;
    app.chats.invalidate_all_mcp();
    app.bus.emit(AppEvent::Projects);
    Ok(())
}

pub(crate) fn set_global_mcp_server_enabled_in(
    path: &Path,
    name: &str,
    enabled: bool,
) -> anyhow::Result<()> {
    let mut cfg = EntropyConfig::load_file(path)
        .with_context(|| format!("reading {}", path.display()))?;
    let srv = cfg
        .mcp
        .get_mut(name)
        .with_context(|| format!("MCP server `{name}` not found."))?;
    srv.enabled = enabled;
    cfg.save_file(path)
        .with_context(|| format!("saving {}", path.display()))?;
    Ok(())
}

/// Removes a global MCP server entry from `~/.config/entropy/config.toml`.
pub fn remove_global_mcp_server(app: &App, name: &str) -> anyhow::Result<bool> {
    let path = EntropyConfig::global_path()
        .context("Could not locate `~/.config/entropy/config.toml`.")?;
    let removed = remove_global_mcp_server_in(&path, name)?;
    if removed {
        app.chats.invalidate_all_mcp();
        app.bus.emit(AppEvent::Projects);
    }
    Ok(removed)
}

pub(crate) fn remove_global_mcp_server_in(path: &Path, name: &str) -> anyhow::Result<bool> {
    if !path.exists() {
        return Ok(false);
    }
    let mut cfg = EntropyConfig::load_file(path)
        .with_context(|| format!("reading {}", path.display()))?;
    let removed = cfg.mcp.remove(name).is_some();
    if removed {
        cfg.save_file(path)
            .with_context(|| format!("saving {}", path.display()))?;
    }
    Ok(removed)
}

/// Scans user-home configs from Claude, Codex, Pi, and OpenCode and imports discovered MCP
/// servers into `~/.config/entropy/config.toml` (never auto-importing workspace-local files).
pub fn import_global_mcp_servers(app: &App) -> ImportCommandOutcome {
    let global_path = EntropyConfig::global_path();
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from);
    let tmp_root = app.paths.data.clone();
    let outcome = run_import_command_in(
        &tmp_root,
        home.as_deref(),
        global_path.as_deref(),
        &WorkspaceTrustStatus::NoProjectConfig,
        "--apply",
    );
    if outcome.applied_count > 0 {
        app.chats.invalidate_all_mcp();
        app.bus.emit(AppEvent::Projects);
    }
    outcome
}

/// Result of running Entropy's cross-harness `/import` command (MCP servers or skills).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportCommandOutcome {
    pub message: String,
    pub is_error: bool,
    pub modified_project_config: bool,
    pub modified_skills: bool,
    pub applied_count: usize,
}

/// Runs Entropy v0.10's cross-harness `/import` command — supporting both:
/// - `/import [claude|codex|pi|opencode] [--project] [--apply] [--overwrite]` (MCP servers)
/// - `/import skills [claude|codex|pi|opencode|agents|gemini|cursor|<path>|<git-url>] [--only <name>] [--as <slug>] [--project] [--apply] [--overwrite] [--adapt]` (reusable `SKILL.md` skills)
pub async fn run_import_command_async(
    app: &App,
    project_id: &str,
    arg: &str,
    preferred_model_id: Option<&str>,
) -> anyhow::Result<ImportCommandOutcome> {
    let trimmed = arg.trim();
    if let Some(skill_rest) = strip_skills_subcommand(trimmed) {
        let project = app.project(project_id).context("that project no longer exists")?;
        let main = std::fs::canonicalize(project.main())
            .with_context(|| format!("{} is gone", project.main().display()))?;
        let trust = workspace_trust_status(&main);
        let opts = match parse_skill_import_args(skill_rest) {
            Ok(o) => o,
            Err(msg) => {
                return Ok(ImportCommandOutcome {
                    message: msg,
                    is_error: true,
                    modified_project_config: false,
                    modified_skills: false,
                    applied_count: 0,
                });
            }
        };
        if opts.include_project && opts.apply && trust.is_untrusted() {
            return Ok(ImportCommandOutcome {
                message: "Refusing to import workspace-local skills while workspace trust is pending. Run `/trust allow` first, or omit `--project` to import only user-global skills.".into(),
                is_error: true,
                modified_project_config: false,
                modified_skills: false,
                applied_count: 0,
            });
        }
        let endpoint = if opts.adapt {
            let guard_url = app
                .guard_url()
                .ok_or_else(|| anyhow::anyhow!("The guard isn't running."))?;
            let (model, context_window) = preferred_model_id
                .and_then(|id| app.loaded(id))
                .or_else(|| app.latest_model())
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "Load a local model first to use `--adapt` with `/import skills`."
                    )
                })?;
            let api_key = secrets::local_api_key(&app.paths)?;
            let entropy_cfg = load_project_entropy_config(&main).config;
            Some(apply_entropy_endpoint_config(
                ModelEndpoint::new(
                    format!("{}/chat/completions", guard_url.trim_end_matches('/')),
                    api_key,
                    model.alias,
                    context_window,
                ),
                &entropy_cfg,
            ))
        } else {
            None
        };
        let home_dir = std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .map(PathBuf::from);
        let res = execute_skill_import(opts, main, home_dir, None, endpoint).await;
        return Ok(ImportCommandOutcome {
            message: res.message,
            is_error: res.is_error,
            modified_project_config: false,
            modified_skills: res.changed,
            applied_count: usize::from(res.changed),
        });
    }

    let project = app.project(project_id).context("that project no longer exists")?;
    let main = std::fs::canonicalize(project.main())
        .with_context(|| format!("{} is gone", project.main().display()))?;
    let trust = workspace_trust_status(&main);
    let home_dir = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from);
    let global_path = EntropyConfig::global_path();
    let arg_owned = trimmed.to_string();
    let outcome = tokio::task::spawn_blocking(move || {
        run_import_command_in(
            &main,
            home_dir.as_deref(),
            global_path.as_deref(),
            &trust,
            &arg_owned,
        )
    })
    .await
    .context("import task panicked")?;
    if outcome.applied_count > 0 {
        app.chats.invalidate_mcp_project(&project.id);
    }
    Ok(outcome)
}

fn strip_skills_subcommand(trimmed: &str) -> Option<&str> {
    if trimmed.eq_ignore_ascii_case("skills") || trimmed.eq_ignore_ascii_case("skill") {
        return Some("");
    }
    let (head, tail) = trimmed.split_once(char::is_whitespace)?;
    if head.eq_ignore_ascii_case("skills") || head.eq_ignore_ascii_case("skill") {
        Some(tail.trim())
    } else {
        None
    }
}

/// Runs Entropy's cross-harness MCP `/import [claude|codex|pi|opencode] [--project] [--apply] [--overwrite]`
/// command for `project_id`, keeping workspace-local MCP files strictly isolated from global config
/// and gated behind workspace trust.
pub fn run_import_command(
    app: &App,
    project_id: &str,
    arg: &str,
) -> anyhow::Result<ImportCommandOutcome> {
    let project = app.project(project_id).context("that project no longer exists")?;
    let main = std::fs::canonicalize(project.main())
        .with_context(|| format!("{} is gone", project.main().display()))?;
    let trust = workspace_trust_status(&main);
    let home_dir = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from);
    let global_path = EntropyConfig::global_path();
    let outcome = run_import_command_in(
        &main,
        home_dir.as_deref(),
        global_path.as_deref(),
        &trust,
        arg,
    );
    if outcome.applied_count > 0 {
        app.chats.invalidate_mcp_project(&project.id);
    }
    Ok(outcome)
}

pub(crate) fn run_import_command_in(
    workspace_root: &Path,
    home_dir: Option<&Path>,
    global_config_path: Option<&Path>,
    workspace_trust: &WorkspaceTrustStatus,
    arg: &str,
) -> ImportCommandOutcome {
    let mut source = ImportSource::All;
    let mut include_project = false;
    let mut apply = false;
    let mut overwrite = false;

    for tok in arg.split_whitespace() {
        match tok.to_ascii_lowercase().as_str() {
            "--apply" | "apply" => apply = true,
            "--overwrite" | "overwrite" => {
                apply = true;
                overwrite = true;
            }
            "--project" | "project" => include_project = true,
            other => {
                if let Some(parsed) = ImportSource::parse(other) {
                    source = parsed;
                } else {
                    return ImportCommandOutcome {
                        message: format!(
                            "Unknown `/import` option `{tok}`. Usage: `/import [claude|codex|pi|opencode] [--project] [--apply] [--overwrite]` or `/import skills ...`."
                        ),
                        is_error: true,
                        modified_project_config: false,
                        modified_skills: false,
                        applied_count: 0,
                    };
                }
            }
        }
    }

    if include_project && apply && workspace_trust.is_untrusted() {
        return ImportCommandOutcome {
            message: "Refusing to import workspace-local MCP files while workspace trust is pending. Run `/trust allow` first, or omit `--project` to import only your user-global harness configs.".into(),
            is_error: true,
            modified_project_config: false,
            modified_skills: false,
            applied_count: 0,
        };
    }

    // By default, scan user-home harness configs only (never auto-importing workspace-local files
    // into global `~/.config/entropy/config.toml`). Workspace-local configs require `--project`
    // and write strictly to `<project>/.entropy/config.toml`.
    let mut report = if include_project {
        discover_imports(Some(workspace_root), None, source)
    } else {
        let mut r = discover_imports(Some(workspace_root), home_dir, source);
        let skipped_ws = r.servers.iter().filter(|s| s.workspace_scoped).count();
        r.servers.retain(|s| !s.workspace_scoped);
        if skipped_ws > 0 {
            r.warnings.push(format!(
                "Skipped {skipped_ws} workspace-local MCP server(s) for safety; run `/import --project` to inspect and import into `.entropy/config.toml`."
            ));
        }
        r
    };
    if include_project {
        report.servers.retain(|s| s.workspace_scoped);
    }

    if report.servers.is_empty() {
        let mut msg = format!(
            "No importable {}MCP servers found from {} ({} config file{} scanned).",
            if include_project { "workspace-local " } else { "" },
            source.label(),
            report.scanned_files.len(),
            if report.scanned_files.len() == 1 { "" } else { "s" }
        );
        for w in &report.warnings {
            msg.push_str(&format!("\n• Warning: {w}"));
        }
        return ImportCommandOutcome {
            message: msg,
            is_error: false,
            modified_project_config: false,
            modified_skills: false,
            applied_count: 0,
        };
    }

    let target_path = if include_project {
        EntropyConfig::project_path(workspace_root)
    } else {
        let Some(global_path) = global_config_path else {
            return ImportCommandOutcome {
                message: "Could not locate `~/.config/entropy/config.toml`.".into(),
                is_error: true,
                modified_project_config: false,
                modified_skills: false,
                applied_count: 0,
            };
        };
        global_path.to_path_buf()
    };

    let mut target_cfg = if target_path.exists() {
        match EntropyConfig::load_file(&target_path) {
            Ok(c) => c,
            Err(e) => {
                return ImportCommandOutcome {
                    message: format!("Could not read {}: {e:#}", target_path.display()),
                    is_error: true,
                    modified_project_config: false,
                    modified_skills: false,
                    applied_count: 0,
                };
            }
        }
    } else {
        EntropyConfig::default()
    };

    if !apply {
        let mut apply_cmd = String::from("/import");
        if let Some(cli) = source.cli_arg() {
            apply_cmd.push(' ');
            apply_cmd.push_str(cli);
        }
        if include_project {
            apply_cmd.push_str(" --project");
        }
        apply_cmd.push_str(" --apply");
        let dest_label = if include_project {
            "`.entropy/config.toml`"
        } else {
            "`~/.config/entropy/config.toml`"
        };
        let mut lines = vec![format!(
            "Found {} MCP server(s) from {} (dry run — run `{apply_cmd}` to save to {dest_label}):",
            report.servers.len(),
            source.label(),
        )];
        for srv in &report.servers {
            let exists = if target_cfg.mcp.contains_key(&srv.name) {
                " [already configured]"
            } else {
                ""
            };
            let secret_note = if srv.contains_inline_secret {
                " [contains inline secret]"
            } else {
                ""
            };
            let proto_note = srv
                .config
                .protocol
                .as_deref()
                .map(|p| {
                    if p == MCP_STATELESS_PROTOCOL_VERSION {
                        format!(" · stateless {p}")
                    } else {
                        format!(" · proto {p}")
                    }
                })
                .unwrap_or_default();
            let target_detail = if srv.config.is_http() {
                srv.config.target_display()
            } else if srv.config.args.is_empty() {
                srv.config.command.clone()
            } else {
                format!(
                    "{} {}",
                    srv.config.command,
                    redact_mcp_cli_args(&srv.config.args)
                )
            };
            lines.push(format!(
                "• {} ({}{proto_note}) — `{target_detail}`{exists}{secret_note} [from {}]",
                srv.name,
                srv.source,
                srv.origin_path.display(),
            ));
        }
        if include_project && workspace_trust.is_untrusted() {
            lines.push(
                "• Note: Workspace trust is currently pending — run `/trust allow` before applying workspace-local imports."
                    .into(),
            );
        }
        for w in &report.warnings {
            lines.push(format!("• Warning: {w}"));
        }
        return ImportCommandOutcome {
            message: lines.join("\n"),
            is_error: false,
            modified_project_config: false,
            modified_skills: false,
            applied_count: 0,
        };
    }

    let res = apply_imports_to_config(&mut target_cfg, &report, overwrite);
    if res.added.is_empty() && res.updated.is_empty() {
        return ImportCommandOutcome {
            message: format!(
                "All {} discovered MCP server(s) already exist in `{}` ({}). Pass `--overwrite` to replace.",
                res.skipped.len(),
                target_path.display(),
                res.skipped.join(", ")
            ),
            is_error: false,
            modified_project_config: false,
            modified_skills: false,
            applied_count: 0,
        };
    }

    if let Err(e) = target_cfg.save_file(&target_path) {
        return ImportCommandOutcome {
            message: format!("Failed saving `{}`: {e:#}", target_path.display()),
            is_error: true,
            modified_project_config: false,
            modified_skills: false,
            applied_count: 0,
        };
    }

    let applied_count = res.added.len() + res.updated.len();
    let mut parts = Vec::new();
    if !res.added.is_empty() {
        parts.push(format!("added {}", res.added.join(", ")));
    }
    if !res.updated.is_empty() {
        parts.push(format!("updated {}", res.updated.join(", ")));
    }
    if !res.skipped.is_empty() {
        parts.push(format!("skipped existing {}", res.skipped.join(", ")));
    }
    let mut msg = format!(
        "Imported MCP servers into `{}` ({}).",
        target_path.display(),
        parts.join("; ")
    );
    if include_project {
        msg.push_str(" Run `/trust allow` (or click **Trust & Save**) to approve the updated `.entropy/config.toml`, then `/mcp reconnect`.");
    } else {
        msg.push_str(" Run `/mcp reconnect` to connect now.");
    }
    for w in &report.warnings {
        msg.push_str(&format!("\n• Warning: {w}"));
    }

    ImportCommandOutcome {
        message: msg,
        is_error: false,
        modified_project_config: include_project,
        modified_skills: false,
        applied_count,
    }
}

fn is_secret_flag_name(flag: &str) -> bool {
    let lower = flag.trim_start_matches('-').to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "token"
            | "access-token"
            | "access_token"
            | "auth-token"
            | "auth_token"
            | "bearer"
            | "api-key"
            | "api_key"
            | "apikey"
            | "secret"
            | "client-secret"
            | "client_secret"
            | "password"
            | "passwd"
            | "pass"
            | "auth"
            | "authorization"
            | "key"
    ) || lower.ends_with("-token")
        || lower.ends_with("_token")
        || lower.ends_with("-key")
        || lower.ends_with("_key")
        || lower.ends_with("-secret")
        || lower.ends_with("_secret")
        || lower.ends_with("-password")
        || lower.ends_with("_password")
}

fn looks_like_inline_secret_value(val: &str) -> bool {
    let trimmed = val.trim();
    const PREFIXES: &[&str] = &[
        "sk-",
        "ghp_",
        "gho_",
        "ghu_",
        "ghs_",
        "github_pat_",
        "xoxb-",
        "xoxp-",
        "xoxa-",
        "AIza",
        "AKIA",
        "ASIA",
        "glpat-",
        "npm_",
        "hf_",
    ];
    PREFIXES.iter().any(|p| trimmed.starts_with(p))
}

fn redact_mcp_cli_args(args: &[String]) -> String {
    let mut out = Vec::with_capacity(args.len());
    let mut redact_next = false;
    for arg in args {
        if redact_next {
            out.push("<redacted>".to_string());
            redact_next = false;
            continue;
        }
        if let Some((lhs, rhs)) = arg.split_once('=') {
            if is_secret_flag_name(lhs) || looks_like_inline_secret_value(rhs) {
                out.push(format!("{lhs}=<redacted>"));
            } else {
                out.push(arg.clone());
            }
            continue;
        }
        if arg.starts_with('-') && is_secret_flag_name(arg) {
            out.push(arg.clone());
            redact_next = true;
            continue;
        }
        if looks_like_inline_secret_value(arg) {
            out.push("<redacted>".to_string());
            continue;
        }
        out.push(arg.clone());
    }
    out.join(" ")
}

/// Creates a branched copy of `chat_id` keeping the first `keep_messages` messages, and
/// copies/pins its workspace checkpoints so `git gc` or deleting the source chat never prunes them.
pub fn fork(app: &App, project_id: &str, chat_id: &str, keep_messages: usize) -> anyhow::Result<Chat> {
    let store = ChatStore::in_data_dir(&app.paths.data);
    let forked = store.fork(project_id, chat_id, keep_messages)?;
    let root = app.project(project_id).map(|p| p.main().to_path_buf());
    if let Some(last_kept_idx) = keep_messages.checked_sub(1) {
        app.checkpoints.copy_for_fork_and_pin(
            root.as_deref(),
            project_id,
            chat_id,
            &forked.id,
            last_kept_idx,
        );
    }
    app.knowledge
        .citations
        .copy_for_fork(project_id, chat_id, &forked.id, keep_messages);
    app.turn_stats
        .copy_for_fork(project_id, chat_id, &forked.id, keep_messages);
    Ok(forked)
}

/// Promotes a `/btw` side-chat conversation into a full persistent thread in `project_id`,
/// optionally branching from `parent_chat_id` so the parent thread's conversation history and
/// workspace checkpoints are preserved.
pub fn fork_from_side_chat(
    app: &App,
    project_id: &str,
    parent_chat_id: Option<&str>,
    side_messages: &[(bool, String)],
    focus_excerpt: Option<&str>,
) -> anyhow::Result<Chat> {
    let store = ChatStore::in_data_dir(&app.paths.data);
    let mut chat = if let Some(pid) = parent_chat_id
        && let Ok(parent) = store.load(project_id, pid)
    {
        let keep = parent.messages.len();
        fork(app, project_id, pid, keep)?
    } else {
        Chat::new(project_id)
    };

    if let Some(first_q) = side_messages
        .iter()
        .find(|(is_user, text)| *is_user && !text.trim().is_empty())
        .map(|(_, t)| t.trim())
    {
        let short: String = first_q.chars().take(60).collect();
        chat.title = if first_q.chars().count() > 60 {
            format!("Side chat: {}…", short.trim_end())
        } else {
            format!("Side chat: {short}")
        };
    }

    let mut first_user = true;
    for (is_user, text) in side_messages {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            continue;
        }
        if *is_user {
            let content = if first_user {
                first_user = false;
                if let Some(ex) = focus_excerpt.map(str::trim).filter(|s| !s.is_empty()) {
                    format!("> {ex}\n\n{trimmed}")
                } else {
                    trimmed.to_string()
                }
            } else {
                trimmed.to_string()
            };
            chat.messages
                .push(json!({ "role": "user", "content": content }));
        } else {
            chat.messages
                .push(json!({ "role": "assistant", "content": trimmed }));
        }
    }

    store.save(&mut chat)?;
    Ok(chat)
}

struct IsolationRuntime {
    /// Runner used for interactive `bash` tool calls (may be wrapped in `PersistentShellRunner`).
    runner: Option<Arc<dyn CommandRunner>>,
    /// Stateless inner runner used for `post_edit_check`, hooks, custom tools, and `verify` sub-agents
    /// so parallel/background checks never race on mutable session `cwd`/env state.
    stateless_runner: Option<Arc<dyn CommandRunner>>,
    path_mapper: Option<Arc<dyn PathMapper>>,
    prompt_cfg: PromptConfig,
}

#[allow(clippy::too_many_arguments)]
async fn run_project_turn(
    app: &Arc<App>,
    project: &Project,
    model_info: (&str, u64, ReasoningEffort),
    options: TurnOptions,
    store: ChatStore,
    chat: &mut Chat,
    session: Arc<SessionManager>,
    stopped: watch::Receiver<bool>,
    steer_rx: tokio::sync::mpsc::UnboundedReceiver<Value>,
    follow_up_rx: tokio::sync::mpsc::UnboundedReceiver<Value>,
) -> anyhow::Result<()> {
    if *stopped.borrow() || session.is_deleted(&chat.id) {
        return Ok(());
    }
    let (model_alias, context_window, reasoning_effort) = model_info;
    let effective_main = app
        .effective_chat_root(&project.id, Some(&chat.id))
        .unwrap_or_else(|| project.main().to_path_buf());
    let main = std::fs::canonicalize(&effective_main)
        .with_context(|| format!("{} is gone", effective_main.display()))?;
    // Load global `~/.config/entropy/config.toml` merged with project `.entropy/config.toml`
    // via Entropy's SHA-256-pinned `WorkspaceTrustStore` (fail-closed for untrusted sensitive
    // fields). Superviser's own project isolation, network, approvals, blocked_programs, and
    // tools_off remain authoritative even when a project config is trusted.
    let loaded_cfg = load_project_entropy_config(&main);
    let project_trusted = matches!(loaded_cfg.trust, WorkspaceTrustStatus::Trusted { .. });
    let entropy_cfg = loaded_cfg.config;
    let related: Vec<Folder> = project
        .related()
        .iter()
        .filter_map(|f| {
            Some(Folder {
                path: std::fs::canonicalize(&f.path).ok()?,
                writable: f.writable,
            })
        })
        .collect();
    let (commands, edits, allow_subagents) = (
        !options.plan_mode && project.allows("commands"),
        !options.plan_mode && project.allows("edits"),
        project.allows("subagents"),
    );

    let ws_folders: Vec<WorkspaceFolder> = std::iter::once(WorkspaceFolder {
        path: main.clone(),
        writable: true,
    })
    .chain(related.iter().map(|f| WorkspaceFolder {
        path: f.path.clone(),
        writable: f.writable,
    }))
    .collect();

    let want_persistent_shell = options
        .persistent_shell
        .unwrap_or(entropy_cfg.persistent_shell == Some(true));

    // Merge `.entropy/config.toml` / global Entropy path boundaries with project settings BEFORE
    // constructing Seatbelt / Linux VM sandboxes so bash cannot bypass `.entropy` path rules.
    let mut approval_rules = entropy_cfg.permissions.clone();
    for cmd in &project.allowed_commands {
        if !approval_rules.allow_commands.contains(cmd) {
            approval_rules.allow_commands.push(cmd.clone());
        }
    }
    for rule in &project.hidden_paths {
        if !approval_rules.hidden_paths.contains(rule) {
            approval_rules.hidden_paths.push(rule.clone());
        }
    }
    for rule in &project.write_protected_paths {
        if !approval_rules.write_protected_paths.contains(rule) {
            approval_rules.write_protected_paths.push(rule.clone());
        }
    }

    // Resolve any composer-attached secrets once up front so their values are injected only into
    // this turn's sandboxed command environment and masked in every tool output/transcript.
    let resolved_turn_secrets = if options.turn_secrets.is_empty() {
        Vec::new()
    } else {
        let raw_secrets = options.turn_secrets.clone();
        tokio::task::spawn_blocking(move || resolve_turn_secrets(&raw_secrets))
            .await
            .context("resolving turn secrets")??
    };

    let IsolationRuntime {
        runner,
        stateless_runner,
        path_mapper,
        mut prompt_cfg,
    } = match project.isolation {
        Isolation::MacosSandbox => {
            let (runner, stateless_runner) = if commands {
                let profile_stem = if app.chat_worktree(&project.id, &chat.id).is_some() {
                    format!("chat-{}-{}", project.id, chat.id)
                } else {
                    format!("chat-{}", project.id)
                };
                let profile = seatbelt::write_project_profile_with_path_rules(
                    &app.paths,
                    &main,
                    &related,
                    project.network,
                    &project.blocked_programs,
                    seatbelt::ProjectPathRules {
                        hidden: &approval_rules.hidden_paths,
                        write_protected: &approval_rules.write_protected_paths,
                    },
                    project.allow_common_dirs,
                    &[],
                    seatbelt::GuardKeyAccess::None,
                    &profile_stem,
                )?;
                let base_runner: Arc<dyn CommandRunner> = Arc::new(SeatbeltRunner {
                    profile: profile.clone(),
                    main: main.clone(),
                    extra_env: resolved_turn_secrets.clone(),
                });
                // Never persist turn-scoped secrets across later turns via `PersistentShellRunner`.
                if want_persistent_shell && resolved_turn_secrets.is_empty() {
                    let profile_bytes = std::fs::read(&profile).unwrap_or_default();
                    let fp = format!("{}|{}", main.display(), config_sha256_hex(&profile_bytes));
                    let persistent = app.chats.persistent_shell_for(
                        &chat.id,
                        &fp,
                        Arc::clone(&base_runner),
                        &main,
                    );
                    (Some(persistent as Arc<dyn CommandRunner>), Some(base_runner))
                } else {
                    app.chats.drop_persistent_shell(&chat.id);
                    (Some(Arc::clone(&base_runner)), Some(base_runner))
                }
            } else {
                (None, None)
            };
            let mut cfg = PromptConfig::new(&project.name, main.clone());
            cfg.related = ws_folders[1..].to_vec();
            cfg.environment = "a macOS Seatbelt sandbox".into();
            cfg.shell_label = if want_persistent_shell && commands {
                "zsh on macOS (persistent cwd/env)".into()
            } else {
                "zsh on macOS".into()
            };
            IsolationRuntime {
                runner,
                stateless_runner,
                path_mapper: None,
                prompt_cfg: cfg,
            }
        }
        Isolation::LinuxVm => {
            let runner: Option<Arc<dyn CommandRunner>> = if commands {
                if options.persistent_shell == Some(true) {
                    app.bus.emit(AppEvent::Chat(ChatEvent::Notice {
                        chat: chat.id.clone(),
                        text: "Persistent shell is only supported with macOS Seatbelt isolation; running stateless bash in the Linux VM.".into(),
                    }));
                }
                let paths = app.paths.clone();
                let main_c = main.clone();
                let rel_c = related.clone();
                let net = project.network;
                let hidden_paths = approval_rules.hidden_paths.clone();
                let write_protected_paths = approval_rules.write_protected_paths.clone();
                let bus = app.bus.clone();
                let cid = chat.id.clone();
                let vm = tokio::task::spawn_blocking(move || -> anyhow::Result<ShellVm> {
                    let vm = ShellVm::new_with_rules(
                        &paths,
                        &main_c,
                        &rel_c,
                        net,
                        &hidden_paths,
                        &write_protected_paths,
                    )?;
                    if !vm.has_image() {
                        bus.emit(AppEvent::Chat(ChatEvent::Notice {
                            chat: cid,
                            text: "Building the Linux sandbox image once (this takes a couple of minutes)…".into(),
                        }));
                        vm.ensure_image()?;
                    }
                    Ok(vm)
                })
                .await
                .context("Linux VM setup task failed")??;
                Some(Arc::new(LinuxVmRunner { vm: Arc::new(vm) }))
            } else {
                None
            };
            let (vm_main, vm_rel_paths) = container::vm_paths(&related);
            let mut cfg = PromptConfig::new(&project.name, main.clone());
            cfg.display_main = vm_main;
            cfg.display_related = related
                .iter()
                .zip(vm_rel_paths)
                .map(|(f, vm_p)| (vm_p, f.writable))
                .collect();
            cfg.environment = "an isolated Linux VM".into();
            cfg.shell_label = "bash in Linux VM".into();
            let mapper: Arc<dyn PathMapper> = Arc::new(VmPathMapper {
                main: main.clone(),
                related: related.clone(),
            });
            IsolationRuntime {
                stateless_runner: runner.clone(),
                runner,
                path_mapper: Some(mapper),
                prompt_cfg: cfg,
            }
        }
    };

    let (effective_toolset, skipped_minimal) = resolve_effective_toolset(
        &entropy_cfg,
        Some(model_alias),
        &options,
        project,
        commands,
        edits,
        allow_subagents,
    );
    let minimal_context = effective_toolset.is_bash_only();
    let chat_only = effective_toolset.is_empty();
    let extra_tools_active = !minimal_context && !chat_only;
    let attach_host_tools = should_attach_superviser_host_tools(&effective_toolset, options.desk_mode);
    let effective_read_only = options.plan_mode || effective_toolset.is_read_only();
    let effective_edits = edits && effective_toolset.allows_edits();
    let effective_commands = commands && effective_toolset.bash;
    if skipped_minimal {
        let why = if options.plan_mode {
            "Plan mode is read-only"
        } else if options.desk_mode {
            "Desk mode requires document and meeting tools"
        } else {
            "shell commands are disabled for this project"
        };
        app.bus.emit(AppEvent::Chat(ChatEvent::Notice {
            chat: chat.id.clone(),
            text: format!(
                "Minimal context (bash-only) mode was skipped for this turn because {why}."
            ),
        }));
    }

    prompt_cfg.commands = effective_commands;
    prompt_cfg.edits = effective_edits;
    prompt_cfg.subagents = allow_subagents && extra_tools_active && effective_toolset.subagent;
    prompt_cfg.internet = project.network == Network::Internet;
    prompt_cfg.trust_project_prompts = project_trusted;
    prompt_cfg.skills = if !extra_tools_active {
        Vec::new()
    } else {
        crate::skills::discover_with_trust(Some(&main), &app.paths.data, project_trusted)
    };
    prompt_cfg.goal = chat.goal.clone();
    prompt_cfg.model = Some(model_alias.to_string());
    prompt_cfg.minimal_context = minimal_context;
    prompt_cfg.toolset = Some(effective_toolset);
    prompt_cfg.idle_background_secs = entropy_cfg
        .effective_idle_background_timeout()
        .map(|d| d.as_secs());
    prompt_cfg.foreground_background_secs = entropy_cfg
        .effective_foreground_background_timeout()
        .map(|d| d.as_secs());
    prompt_cfg.resource_meter = entropy_cfg.resource_meter_enabled();
    prompt_cfg.path_rules = approval_rules.path_boundary_rules();
    // Superviser injects `<data_dir>/MEMORY.md` directly below when `project.include_global_memory`
    // is enabled; disable Entropy v0.15's default `~/.config/entropy/MEMORY.md` read to avoid double injection.
    prompt_cfg.include_global_memory = false;

    if *stopped.borrow() || session.is_deleted(&chat.id) {
        return Ok(());
    }
    let guard = app.guard_url().context("the guard is not running")?;
    let mut endpoint = apply_entropy_endpoint_config(
        ModelEndpoint::new(
            format!("{}{}/v1/chat/completions", guard.trim_end_matches("/v1"), project.guard_path()),
            secrets::local_api_key(&app.paths)?,
            model_alias.to_string(),
            context_window,
        ),
        &entropy_cfg,
    );
    endpoint.reasoning_effort = reasoning_effort;

    // Inform Entropy's KV-cache slot tracker of the running server's actual `--parallel` slot
    // count so `RuntimeProfile` enables parallel sub-agent concurrency when headroom allows and
    // avoids probing extra slots when running single-slot.
    let local_slots = app.running_parallel_slots(Some(model_alias));
    entropy::wire::record_local_total_slots(&endpoint.completions_url, local_slots);

    let runtime_profile = RuntimeProfile::detect(&endpoint);
    let read_tracker = session.file_tracker();
    read_tracker.set_dedup_window(runtime_profile.read_dedup_window);

    let extra_secret_vars = collect_config_secret_env_vars(&entropy_cfg);
    register_process_stripped_env_vars(&extra_secret_vars);
    let mut extra_direct_secrets = collect_config_direct_secrets(&entropy_cfg);
    extra_direct_secrets.extend(collect_endpoint_direct_secrets(&endpoint));
    for (_, secret_val) in &resolved_turn_secrets {
        if !secret_val.is_empty() {
            extra_direct_secrets.push(secret_val.clone());
        }
    }
    let edit_mode = options
        .edit_mode
        .or(entropy_cfg.edit_mode)
        .unwrap_or(EditMode::Replace);
    let runner_for_extras = effective_commands.then_some(stateless_runner.clone()).flatten();
    let runner_for_subagents = effective_commands.then_some(stateless_runner).flatten();
    let ws_runner = effective_commands.then_some(runner).flatten();

    let mut workspace = Workspace::new(&ws_folders, ws_runner, effective_edits)?
        .with_toolset(effective_toolset)
        .with_max_bash_timeout(entropy_cfg.effective_max_bash_timeout_secs())
        .with_path_rules(approval_rules.path_boundary_rules())
        .with_edit_mode(edit_mode)
        .with_image_max_dimension(app.image_resize_policy().resolve(&entropy_cfg))
        .with_read_tracker(read_tracker)
        .with_background_processes(session.background_processes())
        .with_idle_background_timeout(entropy_cfg.effective_idle_background_timeout())
        .with_foreground_background_timeout(entropy_cfg.effective_foreground_background_timeout())
        .with_block_anchor_threshold(runtime_profile.block_anchor_threshold as f32)
        .with_secret_env_vars(extra_secret_vars.clone())
        .with_direct_secrets(extra_direct_secrets.clone())
        .with_allowed_read_files(prompt_cfg.skills.iter().map(|s| s.path.clone()));
    if let Some(mapper) = path_mapper {
        workspace = workspace.with_path_mapper(mapper);
    }
    if !approval_rules.hidden_paths.is_empty() || !approval_rules.write_protected_paths.is_empty() {
        let roots: Vec<PathBuf> = ws_folders.iter().map(|f| f.path.clone()).collect();
        workspace = workspace.with_host_fs(Arc::new(ProjectPathPolicyFs {
            project_name: project.name.clone(),
            roots,
            hidden_paths: approval_rules.hidden_paths.clone(),
            write_protected_paths: approval_rules.write_protected_paths.clone(),
        }));
    }

    let configured_check = options
        .post_edit_check
        .as_deref()
        .or(entropy_cfg.post_edit_check.as_deref());
    let lsp_mode = extra_tools_active && effective_toolset.lsp && is_lsp_post_edit_mode(configured_check);
    let lsp = if extra_tools_active
        && effective_toolset.lsp
        && project.isolation == Isolation::MacosSandbox
    {
        app.chats
            .lsp_manager_for(&project.id, &main, &entropy_cfg.lsp, lsp_mode)
    } else if project.isolation != Isolation::MacosSandbox {
        app.chats
            .lsp_managers
            .lock()
            .unwrap()
            .retain(|(pid, _), _| pid != &project.id);
        None
    } else {
        None
    };
    if let Some(lsp_mgr) = lsp.clone() {
        workspace = workspace.with_lsp(lsp_mgr);
    }
    if effective_edits
        && extra_tools_active
        && !options.desk_mode
        && !lsp_mode
        && runner_for_extras.is_some()
        && let Some(check_cmd) = resolve_post_edit_check(configured_check, &main)
    {
        let timeout_secs = entropy_cfg
            .post_edit_check_timeout_secs
            .unwrap_or(15)
            .clamp(1, 120);
        workspace = workspace.with_post_edit_check(check_cmd, Duration::from_secs(timeout_secs));
    }

    // Fail closed for worktree shell execution: Entropy's generic `SandboxedShellRunner` uses a
    // weaker Seatbelt profile that omits Superviser's app-secret, Keychain, browser, and
    // LaunchServices/Docker protections. Worktree file edits still work safely inside the
    // ephemeral worktree without downgrading shell isolation.
    let mut subagent_caps = SubagentCapabilities {
        runner: runner_for_subagents,
        sandbox: SandboxMode::Off,
        sandbox_writable_paths: Vec::new(),
        allow_worktree: effective_edits
            && !options.plan_mode
            && project.isolation == Isolation::MacosSandbox,
        rules: approval_rules.clone(),
        secret_env_vars: extra_secret_vars,
        direct_secrets: extra_direct_secrets,
        max_depth: entropy_cfg.subagent.max_depth.unwrap_or(1),
        // Superviser runs local models and has no spending cap.
        spend: None,
        // Set from the parent's hooks below, once they're built, so `post-tool` redaction
        // (`rewrite = true`) hooks also cover sub-agent tool results.
        hooks: None,
    };

    let swarm_board: Option<Arc<SwarmBoard>> =
        (extra_tools_active && effective_toolset.board && !options.plan_mode)
            .then(|| session.swarm_board());

    // Superviser's own project approval policy remains authoritative even in minimal_context mode.
    let approvals = match project.approvals {
        Approvals::Commands => ApprovalPolicy::Commands,
        Approvals::Everything => ApprovalPolicy::Everything,
        Approvals::Never => ApprovalPolicy::Never,
    };

    let mut extra_tools: Vec<Arc<dyn ToolProvider>> = Vec::new();
    let mut hooks: Option<HookRunner> = None;
    if !effective_read_only
        && let Some(extra_runner) = runner_for_extras
    {
        if extra_tools_active && effective_toolset.custom && !entropy_cfg.tools.is_empty() {
            extra_tools.push(Arc::new(CustomToolRegistry::new(
                entropy_cfg.tools.clone(),
                extra_runner.clone(),
            )));
        }
        let mut combined_hooks = entropy_cfg.hooks.clone();
        if !options.desk_mode && !project.done_check_command.trim().is_empty() {
            combined_hooks.push(HookConfig {
                event: HookEvent::Stop,
                command: project.done_check_command.trim().to_string(),
                tools: Vec::new(),
                timeout_secs: Some(120),
                enabled: true,
                rewrite: false,
                on_failure: Default::default(),
            });
        }
        if !combined_hooks.is_empty() {
            hooks = Some(HookRunner::new(combined_hooks, extra_runner));
        }
    }

    subagent_caps.hooks = hooks.clone();
    let subagents: Option<Arc<dyn SubagentHandler>> =
        (allow_subagents && extra_tools_active && effective_toolset.subagent).then(|| {
            Arc::new(BackendSubagentHandler {
                app: app.clone(),
                project: project.clone(),
                parent_model_alias: model_alias.to_string(),
                folders: ws_folders.clone(),
                subagent_cfg: entropy_cfg.subagent.clone(),
                parent_first_step_effort: entropy_cfg.first_step_effort,
                parent_reasoning_summary: entropy_cfg.reasoning_summary,
                parent_verbosity: entropy_cfg.verbosity,
                parent_stream_idle_timeout_secs: entropy_cfg.stream_idle_timeout_secs,
                parent_request_overrides: entropy_cfg.top_level_request_overrides(),
                capabilities: subagent_caps,
                lsp: lsp.clone(),
                session: Some(Arc::clone(&session)),
                swarm_enabled: effective_toolset.swarm && !options.plan_mode,
                board: swarm_board.clone(),
            }) as Arc<dyn SubagentHandler>
        });


    // Entropy v0.19.0 opt-in built-in tool providers (`git_read`, `memory`, `board`).
    if extra_tools_active && effective_toolset.git_read {
        extra_tools.push(Arc::new(GitReadProvider::new(
            main.clone(),
            approval_rules.path_boundary_rules(),
        )));
    }
    if extra_tools_active && effective_toolset.memory {
        extra_tools.push(Arc::new(MemoryToolProvider::new(
            main.clone(),
            approval_rules.path_boundary_rules(),
            effective_edits && !options.plan_mode,
        )));
    }
    if let Some(board) = swarm_board {
        extra_tools.push(Arc::new(BoardToolProvider::new(
            board,
            &chat.id,
            "coordinator",
        )));
    }

    // Opt-in zero-idle-cost `web_fetch`, `web_search`, and live RSS/Weather tools: exposed only
    // when internet access and the `web` tool group are enabled for this project (0 schema tokens
    // when offline/off).
    let mut feeds_provider: Option<Arc<crate::feeds::FeedsToolProvider>> = None;
    if extra_tools_active && project.network == Network::Internet && project.allows("web") {
        if effective_toolset.web_fetch {
            let mut fetch = WebFetchProvider::default();
            if let Some((fc_url, fc_key)) = entropy_cfg.web_search.firecrawl_scrape_target() {
                fetch = fetch.with_firecrawl(fc_url, fc_key);
            }
            extra_tools.push(Arc::new(fetch));
        }
        if effective_toolset.web_search {
            let web_search_cfg = effective_web_search_config(
                &entropy_cfg.web_search,
                Some(true),
                options.web_search_provider,
            );
            extra_tools.push(Arc::new(WebSearchProvider::from_config(
                &web_search_cfg,
                DEFAULT_WEB_SEARCH_MAX_CHARS,
            )));
        }
        if attach_host_tools && app.feeds.has_any_enabled_tool() {
            let provider = Arc::new(crate::feeds::FeedsToolProvider::new(app.feeds.clone()));
            extra_tools.push(provider.clone() as Arc<dyn ToolProvider>);
            feeds_provider = Some(provider);
        }
    }

    // Configured Entropy MCP servers (global or SHA-256-trusted project `.entropy/config.toml`),
    // gated by global `mcp_enabled`, Plan mode, toolset `mcp`, project `mcp_off`, network policy,
    // and isolation. Briefly awaits cold MCP handshakes (up to 3s) so Step 1 immediately sees all
    // real `mcp__<server>__*` tool definitions.
    let active_mcp_servers: BTreeMap<String, McpServerConfig> =
        if !options.plan_mode && extra_tools_active && effective_toolset.mcp && app.mcp_enabled() {
            effective_mcp_servers(project, &entropy_cfg)
        } else {
            BTreeMap::new()
        };
    if !active_mcp_servers.is_empty()
        && let Some(mcp_provider) = app
            .chats
            .mcp_provider_or_pending_async(app, &project.id, &main, &active_mcp_servers)
            .await
    {
        extra_tools.push(mcp_provider);
    }

    let citation_counter = Arc::new(std::sync::atomic::AtomicU32::new(1));

    // Offline Kiwix knowledge tools are strictly read-only, so keep them available even in Plan mode.
    let knowledge_provider = if attach_host_tools
        && project.allows("knowledge")
        && app.knowledge.has_active_libraries()
    {
        let provider = Arc::new(crate::knowledge::KnowledgeToolProvider::new_with_counter(
            app.knowledge.clone(),
            citation_counter.clone(),
        ));
        extra_tools.push(provider.clone() as Arc<dyn ToolProvider>);
        Some(provider)
    } else {
        None
    };

    // Pure-Rust document reader (PDF/DOCX/PPTX/XLSX/CSV with exact page/slide citations),
    // interactive GPUI presentations, and DOCX export (read-only when Plan mode or `edits` is off).
    // Root at `main` (the chat's linked Git worktree when active) so worktree documents & decks
    // stay isolated from the main checkout.
    let docs_provider = if attach_host_tools && project.allows("documents") {
        let mut docs_project = project.clone();
        if !docs_project.folders.is_empty() {
            docs_project.folders[0].path = main.clone();
        }
        let provider = Arc::new(crate::docs::DocsToolProvider::new(
            docs_project,
            app.bus.clone(),
            !effective_edits,
            citation_counter.clone(),
        ));
        extra_tools.push(provider.clone() as Arc<dyn ToolProvider>);
        Some(provider)
    } else {
        None
    };

    // Local speech transcription & meeting transcript tools: registered with zero idle cost only
    // when the project allows `"audio"` and a Whisper/Parakeet model is installed (or meetings exist).
    // Root at `main` (the chat's linked Git worktree when active) so worktree transcripts stay isolated.
    let speech_provider = if attach_host_tools
        && project.allows("audio")
        && (app.speech.has_installed_model()
            || app.speech.is_recording()
            || crate::speech::has_project_meetings(&main))
    {
        let mut speech_project = project.clone();
        if !speech_project.folders.is_empty() {
            speech_project.folders[0].path = main.clone();
        }
        let provider = Arc::new(crate::speech::SpeechToolProvider::new(
            app.speech.clone(),
            speech_project,
            !effective_edits,
        ));
        extra_tools.push(provider.clone() as Arc<dyn ToolProvider>);
        Some(provider)
    } else {
        None
    };

    // Host-side GitHub PR watching, CI log inspection, and gated push/merge tools:
    // exposed with zero idle cost only when the project allows `"pr"`, `gh` is installed,
    // and the working directory belongs to a Git repository (omitted in Plan, Desk, and non-host toolsets).
    let pr_provider = if attach_host_tools
        && !effective_read_only
        && !options.desk_mode
        && project.allows("pr")
        && crate::git::gh_available()
        && main.ancestors().any(|p| p.join(".git").exists())
    {
        let wt_path = app.chat_worktree(&project.id, &chat.id).map(|w| w.path);
        let provider = Arc::new(crate::pr_watch::PrWatchToolProvider::new(
            app,
            crate::pr_watch::PrToolContext {
                project_id: project.id.clone(),
                session_id: chat.id.clone(),
                harness: crate::pr_watch::PrWatchHarness::Builtin,
                model_id: app.chat_model(&project.id, &chat.id),
                root: main.clone(),
                worktree_path: wt_path,
                from_mcp: false,
                trusted_host_client: true,
            },
        ));
        extra_tools.push(provider.clone() as Arc<dyn ToolProvider>);
        Some(provider)
    } else {
        None
    };

    // Host-side inter-thread reading, messaging, and creation tools (read-only in Plan/ReadOnly mode).
    let thread_provider = attach_host_tools.then(|| {
        let provider = Arc::new(crate::threads::ThreadToolProvider::new(
            app,
            crate::threads::ThreadToolContext {
                project_id: project.id.clone(),
                session_id: chat.id.clone(),
                harness: "builtin".into(),
                model_id: app.chat_model(&project.id, &chat.id),
                from_mcp: false,
                trusted_host_client: true,
                read_only: effective_read_only,
            },
        ));
        extra_tools.push(provider.clone() as Arc<dyn ToolProvider>);
        provider
    });

    // Tasks for the user's other machines (listed only while Settings → Machines is on).
    let machine_provider = attach_host_tools.then(|| {
        let provider = Arc::new(crate::peer_tasks::MachineToolProvider::new(
            app,
            crate::peer_tasks::MachineToolContext {
                project_id: project.id.clone(),
                session_id: chat.id.clone(),
                from_mcp: false,
                read_only: effective_read_only,
            },
        ));
        extra_tools.push(provider.clone() as Arc<dyn ToolProvider>);
        provider
    });

    // Host-side scheduled automations management tools (read-only in Plan/ReadOnly mode).
    let automation_provider = attach_host_tools.then(|| {
        let provider = Arc::new(crate::automations::AutomationToolProvider::new(
            app,
            crate::automations::AutomationToolContext {
                project_id: project.id.clone(),
                session_id: chat.id.clone(),
                harness: "builtin".into(),
                model_id: app.chat_model(&project.id, &chat.id),
                from_mcp: false,
                trusted_host_client: true,
                read_only: effective_read_only,
            },
        ));
        extra_tools.push(provider.clone() as Arc<dyn ToolProvider>);
        provider
    });

    // Sandboxed interactive workspace apps (`.superviser/apps/<slug>/`) with shared JSON state
    // (read-only in Plan mode or when edits are disabled).
    let project_app_provider = attach_host_tools.then(|| {
        let mut app_project = project.clone();
        if !app_project.folders.is_empty() {
            app_project.folders[0].path = main.clone();
        }
        let provider = Arc::new(crate::project_apps::ProjectAppToolProvider::new(
            app_project,
            app.bus.clone(),
            !effective_edits,
        ));
        extra_tools.push(provider.clone() as Arc<dyn ToolProvider>);
        provider
    });

    // Interactive structured clarification questions (`ask_user`) rendered as a tactile card above
    // the composer so the user can answer multi-choice decisions without typing prose.
    if extra_tools_active && effective_toolset.ask_user {
        let ask_provider = Arc::new(AskUserToolProvider {
            chat_id: chat.id.clone(),
            bus: app.bus.clone(),
            pending_questions: app.chats.pending_questions.clone(),
        });
        extra_tools.push(ask_provider as Arc<dyn ToolProvider>);
    }

    // Host-level native build trigger (`mac_compiler` on macOS, `windows_compiler` on Windows):
    // available on Develop projects when commands are enabled (excluded in Desk/Office mode,
    // read-only Plan mode, and unsupported platforms). Always prompts the user via an interactive
    // Chat confirmation card before executing on the host.
    let host_compiler_tool = crate::host_build::host_compiler_tool_name();
    let host_compiler_attached = host_compiler_tool.is_some()
        && attach_host_tools
        && !effective_read_only
        && !options.desk_mode
        && effective_commands;
    if host_compiler_attached {
        let pending_q = app.chats.pending_questions.clone();
        let bus_q = app.bus.clone();
        let confirm: crate::host_build::HostBuildConfirmFn =
            Arc::new(move |chat_id, questions, mut cancel| {
                let pending_q = pending_q.clone();
                let bus_q = bus_q.clone();
                Box::pin(async move {
                    if *cancel.borrow() {
                        return r#"{"cancelled":true}"#.to_string();
                    }
                    static HOST_BUILD_SEQ: std::sync::atomic::AtomicU64 =
                        std::sync::atomic::AtomicU64::new(1);
                    let seq = HOST_BUILD_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let request_id = format!("host-build-{chat_id}-{seq}");
                    let (tx, rx) = tokio::sync::oneshot::channel();
                    let request = PendingUserQuestionRequest {
                        chat: chat_id.clone(),
                        request_id: request_id.clone(),
                        questions: questions.clone(),
                    };
                    pending_q
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert(
                            request_id.clone(),
                            PendingQuestionEntry {
                                request,
                                responder: tx,
                                bus: bus_q.clone(),
                            },
                        );
                    let _guard = PendingQuestionGuard {
                        map: pending_q,
                        request_id: request_id.clone(),
                    };
                    bus_q.emit(AppEvent::Chat(ChatEvent::UserQuestion {
                        chat: chat_id,
                        request_id,
                        questions,
                    }));
                    tokio::select! {
                        ans = rx => ans.unwrap_or_else(|_| r#"{"skipped":true}"#.to_string()),
                        _ = cancel.wait_for(|&c| c) => r#"{"cancelled":true}"#.to_string(),
                    }
                })
            });
        let provider = Arc::new(crate::host_build::HostCompilerToolProvider::new(
            app.clone(),
            project.name.clone(),
            main.clone(),
            app.bus.clone(),
            chat.id.clone(),
            confirm,
        ));
        extra_tools.push(provider as Arc<dyn ToolProvider>);
    }

    let mut system_prompt = entropy::prompt::build(&prompt_cfg);
    if host_compiler_attached {
        match host_compiler_tool {
            Some(crate::host_build::TOOL_MAC_COMPILER)
                if project.isolation == Isolation::LinuxVm =>
            {
                system_prompt.push_str(
                    "\n\n## macOS Host Builds (`mac_compiler`)\n\
                     Your shell runs inside an isolated Linux VM. Whenever you need to run a \
                     macOS-native compiler, Xcode, Swift, or Apple SDK build/test command (e.g. \
                     `swift build`, `xcodebuild`, or macOS `cargo build`), call the `mac_compiler` \
                     tool instead of running it in Linux bash. Agent Superviser will ask the user \
                     to confirm and run it directly on the macOS host, returning the build output \
                     to you.\n",
                );
            }
            Some(crate::host_build::TOOL_WINDOWS_COMPILER) => {
                system_prompt.push_str(
                    "\n\n## Windows Host Builds (`windows_compiler`)\n\
                     Whenever you need to run a Windows-native build, compile, or test command \
                     (e.g. `cargo build`, `msbuild`, `dotnet build`, or `cmake --build`), you can \
                     call the `windows_compiler` tool. Agent Superviser will ask the user to \
                     confirm and run it directly on the Windows host, returning the build output \
                     to you.\n",
                );
            }
            _ => {}
        }
    }
    if attach_host_tools {
        system_prompt.push_str(VISUALS_SYSTEM_PROMPT);
    }
    if !options.plan_mode
        && extra_tools_active
        && effective_toolset.mcp
        && let Some(mcp_guidance) = build_mcp_prompt_guidance(
            project,
            &entropy_cfg,
            app.mcp_enabled(),
            &active_mcp_servers,
        )
    {
        system_prompt.push_str(&mcp_guidance);
    }
    if let Some(kp) = &knowledge_provider {
        system_prompt.push_str(&kp.prompt_guidance());
    }
    if let Some(fp) = &feeds_provider {
        system_prompt.push_str(&fp.prompt_guidance());
    }
    if let Some(dp) = &docs_provider {
        system_prompt.push_str(&dp.prompt_guidance());
    }
    if let Some(sp) = &speech_provider {
        system_prompt.push_str(&sp.prompt_guidance());
    }
    if let Some(pp) = &pr_provider {
        system_prompt.push_str(&pp.prompt_guidance());
    }
    if let Some(tp) = &thread_provider {
        system_prompt.push_str(&tp.prompt_guidance());
    }
    if let Some(mp) = &machine_provider {
        system_prompt.push_str(&mp.prompt_guidance());
    }
    if let Some(ap) = &automation_provider {
        system_prompt.push_str(&ap.prompt_guidance());
    }
    if let Some(pap) = &project_app_provider {
        system_prompt.push_str(&pap.prompt_guidance());
    }
    let global_custom_prompt = app.custom_system_prompt();
    append_custom_system_prompts(
        &mut system_prompt,
        &global_custom_prompt,
        &project.custom_system_prompt,
    );
    if project.include_global_memory && extra_tools_active {
        let global_mem = crate::memory::load_global_memory(&app.paths.data);
        append_global_memory_prompt(&mut system_prompt, global_mem.as_deref());
    }
    append_mode_system_prompt(
        &mut system_prompt,
        &options,
        minimal_context || chat_only,
        project,
        &main,
        speech_provider.is_some(),
    );

    let last_metrics: Arc<Mutex<Option<(String, entropy::TurnMetrics)>>> = Default::default();
    let sink = Arc::new(BusEventSink {
        bus: app.bus.clone(),
        pending_approvals: app.chats.pending_approvals.clone(),
        last_metrics: last_metrics.clone(),
    });
    let cfg = TurnConfig {
        store,
        endpoint,
        system_prompt,
        workspace,
        approvals,
        approval_rules,
        non_interactive: false,
        subagents,
        extra_tools,
        hooks,
        compaction: entropy_cfg.compaction.clone(),
        minimal_context,
        resource_meter: entropy_cfg.resource_meter_enabled(),
        tasks_enabled: extra_tools_active && effective_toolset.tasks,
        ask_user: false,
        // Entropy 0.21's AI Guardian approval reviewer and persistent (build/test-verified) mode
        // aren't exposed in Superviser yet; approvals keep going to the user as before.
        guardian_endpoint: None,
        persistent: false,
        max_steps: MAX_STEPS,
        spend: None,
    };
    let turn_start_len = chat.messages.len();
    let initial_goal = chat.goal.clone();
    let result = run_turn(&session, sink, cfg, chat, stopped, steer_rx, follow_up_rx).await;

    if !session.is_deleted(&chat.id) && chat.goal != initial_goal {
        app.bus.emit(AppEvent::Chat(ChatEvent::Goal {
            chat: chat.id.clone(),
            goal: chat.goal.clone(),
        }));
    }

    if !session.is_deleted(&chat.id) {
        let mut sources = Vec::new();
        if let Some(kp) = knowledge_provider {
            sources.extend(kp.take_recorded_citations());
        }
        if let Some(dp) = docs_provider {
            sources.extend(dp.take_recorded_citations());
        }
        sources.sort_by_key(|s| s.ref_id);
        if !sources.is_empty() {
            let assistant_pos = final_assistant_index(&chat.messages, turn_start_len);
            if let Some(msg_index) = assistant_pos {
                let text = assistant_message_text(&chat.messages[msg_index]);
                let valid_ids: Vec<u32> = sources.iter().map(|s| s.ref_id).collect();
                let cited_ref_ids = crate::knowledge::extract_cited_ref_ids(&text, &valid_ids);
                let citations = crate::knowledge::TurnCitations {
                    msg_index,
                    sources,
                    cited_ref_ids,
                };
                if let Err(e) =
                    app.knowledge
                        .citations
                        .record(&project.id, &chat.id, citations.clone())
                {
                    tracing::warn!("failed to persist citations: {e:#}");
                }
                app.bus.emit(AppEvent::Chat(ChatEvent::Sources {
                    chat: chat.id.clone(),
                    citations,
                }));
            }
        }
    }

    let metrics = last_metrics
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take()
        .filter(|(c, _)| c == &chat.id)
        .map(|(_, m)| m);
    if let Some(metrics) = metrics
        && !session.is_deleted(&chat.id)
        && let Some(msg_index) = final_assistant_index(&chat.messages, turn_start_len)
    {
        if let Err(e) = app
            .turn_stats
            .record(&project.id, &chat.id, msg_index, metrics.clone())
        {
            tracing::warn!("failed to save turn stats: {e:#}");
        }
        app.bus.emit(AppEvent::Chat(ChatEvent::TurnStats {
            chat: chat.id.clone(),
            msg_index,
            metrics,
        }));
    }

    result
}

/// Index of the final assistant message a turn produced: the last one after `turn_start_len`,
/// or, when auto-compaction shrank the history mid-turn, the last one after the final user
/// message.
fn final_assistant_index(messages: &[Value], turn_start_len: usize) -> Option<usize> {
    let find_assistant_from = |start: usize| {
        messages
            .iter()
            .enumerate()
            .skip(start)
            .rev()
            .find(|(_, m)| m.get("role").and_then(Value::as_str) == Some("assistant"))
            .map(|(idx, _)| idx)
    };
    if messages.len() > turn_start_len
        && let Some(idx) = find_assistant_from(turn_start_len)
    {
        return Some(idx);
    }
    let last_user = messages
        .iter()
        .rposition(|m| m.get("role").and_then(Value::as_str) == Some("user"))
        .map_or(0, |idx| idx + 1);
    find_assistant_from(last_user)
}

fn assistant_message_text(msg: &Value) -> String {
    match msg.get("content") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(parts)) => parts
            .iter()
            .filter_map(|p| p.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

struct AskUserToolProvider {
    chat_id: String,
    bus: EventBus,
    pending_questions: PendingQuestionMap,
}

struct PendingQuestionGuard {
    map: PendingQuestionMap,
    request_id: String,
}

impl Drop for PendingQuestionGuard {
    fn drop(&mut self) {
        self.map
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.request_id);
    }
}

impl ToolProvider for AskUserToolProvider {
    fn definitions(&self) -> Vec<Value> {
        vec![ask_user_tool_definition()]
    }

    fn handles(&self, name: &str) -> bool {
        name == "ask_user"
    }

    fn needs_approval(&self, _name: &str, _policy: ApprovalPolicy) -> bool {
        false
    }

    fn run(
        &self,
        _name: &str,
        arguments: &str,
        mut cancel: tokio::sync::watch::Receiver<bool>,
        _on_output: Option<entropy::OutputCallback>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = String> + Send + '_>> {
        let args = arguments.to_string();
        Box::pin(async move {
            let repaired = repair_tool_arguments(&args);
            let parsed: Value = match serde_json::from_str(&repaired) {
                Ok(v) => v,
                Err(e) => return format!("Invalid ask_user JSON: {e}"),
            };
            let questions: Vec<crate::events::UserQuestionItem> = parsed
                .get("questions")
                .and_then(|q| serde_json::from_value(q.clone()).ok())
                .unwrap_or_default();
            let questions: Vec<crate::events::UserQuestionItem> = questions
                .into_iter()
                .filter(|q| !q.question.trim().is_empty() && !q.options.is_empty())
                .take(4)
                .collect();
            if questions.is_empty() {
                return "Error: ask_user requires at least one question with options.".into();
            }
            if *cancel.borrow() {
                return r#"{"cancelled":true}"#.to_string();
            }
            static REQ_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
            let seq = REQ_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let request_id = format!("ask-{}-{seq}", self.chat_id);
            let (tx, rx) = tokio::sync::oneshot::channel();
            let request = PendingUserQuestionRequest {
                chat: self.chat_id.clone(),
                request_id: request_id.clone(),
                questions: questions.clone(),
            };
            self.pending_questions
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(
                    request_id.clone(),
                    PendingQuestionEntry {
                        request,
                        responder: tx,
                        bus: self.bus.clone(),
                    },
                );
            let _cleanup_guard = PendingQuestionGuard {
                map: self.pending_questions.clone(),
                request_id: request_id.clone(),
            };
            self.bus.emit(AppEvent::Chat(ChatEvent::UserQuestion {
                chat: self.chat_id.clone(),
                request_id: request_id.clone(),
                questions,
            }));
            tokio::select! {
                ans = rx => ans.unwrap_or_else(|_| r#"{"skipped":true}"#.to_string()),
                _ = cancel.wait_for(|&c| c) => r#"{"cancelled":true}"#.to_string(),
            }
        })
    }
}

struct BusEventSink {
    bus: EventBus,
    pending_approvals: ApprovalMap,
    /// The last turn metrics the harness reported, with their chat, so they can be saved with
    /// the chat once the turn ends.
    last_metrics: Arc<Mutex<Option<(String, entropy::TurnMetrics)>>>,
}

impl EventSink for BusEventSink {
    fn emit(&self, event: HarnessEvent) {
        let mapped = match event {
            HarnessEvent::Message { chat, message } => {
                if message["role"].as_str() == Some("tool")
                    && let Some(call_id) = message["tool_call_id"].as_str()
                {
                    self.pending_approvals
                        .lock()
                        .unwrap()
                        .remove(&(chat.clone(), call_id.to_string()));
                }
                ChatEvent::Message { chat, message }
            }
            HarnessEvent::Delta { chat, content, reasoning } => ChatEvent::Delta { chat, content, reasoning },
            HarnessEvent::ToolOutput { chat, call, chunk } => ChatEvent::ToolOutput { chat, call, chunk },
            HarnessEvent::Approval { chat, call, name, arguments } => {
                self.pending_approvals.lock().unwrap().insert(
                    (chat.clone(), call.clone()),
                    PendingToolApproval {
                        call: call.clone(),
                        name: name.clone(),
                        arguments: arguments.clone(),
                    },
                );
                ChatEvent::Approval { chat, call, name, arguments }
            }
            HarnessEvent::UserQuestion {
                chat,
                request_id,
                questions,
            } => ChatEvent::UserQuestion {
                chat,
                request_id,
                questions: questions
                    .into_iter()
                    .map(|q| crate::events::UserQuestionItem {
                        question: q.question,
                        options: q.options,
                        multi_select: q.multi_select,
                    })
                    .collect(),
            },
            HarnessEvent::UserQuestionResolved { chat, request_id } => {
                ChatEvent::UserQuestionResolved { chat, request_id }
            }
            HarnessEvent::Usage {
                chat,
                used,
                size,
                prompt,
                completion,
                cached,
                cache_write,
                estimated,
            } => ChatEvent::Usage {
                chat,
                used,
                size,
                prompt,
                completion,
                cached,
                cache_write,
                estimated,
            },
            HarnessEvent::Metrics { chat, metrics } => {
                *self.last_metrics.lock().unwrap_or_else(|e| e.into_inner()) =
                    Some((chat.clone(), metrics.clone()));
                ChatEvent::Metrics { chat, metrics }
            }
            HarnessEvent::Notice { chat, text } => ChatEvent::Notice { chat, text },
            HarnessEvent::Tasks { chat, tasks } => ChatEvent::Tasks { chat, tasks },
            HarnessEvent::State { chat, busy, error } => {
                if !busy {
                    self.pending_approvals
                        .lock()
                        .unwrap()
                        .retain(|(c, _), _| c != &chat);
                }
                ChatEvent::State { chat, busy, error }
            }
        };
        self.bus.emit(AppEvent::Chat(mapped));
    }
}

struct SeatbeltRunner {
    profile: PathBuf,
    main: PathBuf,
    extra_env: Vec<(String, String)>,
}

impl SeatbeltRunner {
    fn build_shell_command(&self, command: &str) -> std::process::Command {
        let mut cmd = seatbelt::shell(&self.profile, &self.main, command);
        for (k, v) in &self.extra_env {
            cmd.env(k, v);
        }
        cmd
    }
}

impl CommandRunner for SeatbeltRunner {
    fn shell_description(&self) -> &str {
        "zsh"
    }

    fn run(
        &self,
        command: &str,
        timeout: Duration,
        cancel: watch::Receiver<bool>,
    ) -> Pin<Box<dyn Future<Output = Result<CommandOutput, String>> + Send + '_>> {
        let cmd = self.build_shell_command(command);
        Box::pin(run_process(cmd, timeout, cancel))
    }

    fn run_streaming(
        &self,
        command: &str,
        timeout: Duration,
        cancel: watch::Receiver<bool>,
        on_output: Option<OutputCallback>,
    ) -> Pin<Box<dyn Future<Output = Result<CommandOutput, String>> + Send + '_>> {
        let cmd = self.build_shell_command(command);
        Box::pin(run_process_streaming(cmd, timeout, cancel, on_output))
    }

    fn build_command(&self, command: &str) -> Result<std::process::Command, String> {
        Ok(self.build_shell_command(command))
    }
}

struct LinuxVmRunner {
    vm: Arc<ShellVm>,
}

/// Ensures an ephemeral `ShellVm` container is stopped if the command is cancelled, times out, or
/// the future is dropped before normal exit (killing `container run` alone leaves the VM alive).
struct ShellVmStopGuard {
    vm: Arc<ShellVm>,
    name: String,
    active: bool,
}

impl ShellVmStopGuard {
    fn new(vm: Arc<ShellVm>, name: String) -> Self {
        Self { vm, name, active: true }
    }

    fn disarm(&mut self) {
        self.active = false;
    }
}

impl Drop for ShellVmStopGuard {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        let vm = self.vm.clone();
        let name = std::mem::take(&mut self.name);
        let _ = std::thread::Builder::new()
            .name("shell-vm-stop".into())
            .spawn(move || vm.stop_instance(&name));
    }
}

impl CommandRunner for LinuxVmRunner {
    fn shell_description(&self) -> &str {
        "bash in Linux VM"
    }

    fn run(
        &self,
        command: &str,
        timeout: Duration,
        cancel: watch::Receiver<bool>,
    ) -> Pin<Box<dyn Future<Output = Result<CommandOutput, String>> + Send + '_>> {
        let vm = self.vm.clone();
        let (name, cmd) = vm.named_shell_command(command);
        Box::pin(async move {
            let mut guard = ShellVmStopGuard::new(vm, name);
            let res = run_process(cmd, timeout, cancel).await;
            if res.is_ok() {
                guard.disarm();
            }
            res
        })
    }

    fn run_streaming(
        &self,
        command: &str,
        timeout: Duration,
        cancel: watch::Receiver<bool>,
        on_output: Option<OutputCallback>,
    ) -> Pin<Box<dyn Future<Output = Result<CommandOutput, String>> + Send + '_>> {
        let vm = self.vm.clone();
        let (name, cmd) = vm.named_shell_command(command);
        Box::pin(async move {
            let mut guard = ShellVmStopGuard::new(vm, name);
            let res = run_process_streaming(cmd, timeout, cancel, on_output).await;
            if res.is_ok() {
                guard.disarm();
            }
            res
        })
    }
}

struct VmPathMapper {
    main: PathBuf,
    related: Vec<Folder>,
}

impl PathMapper for VmPathMapper {
    fn to_host(&self, path: &Path) -> Option<PathBuf> {
        container::host_path(&self.main, &self.related, path)
    }
}

struct BackendSubagentHandler {
    app: Arc<App>,
    project: Project,
    parent_model_alias: String,
    folders: Vec<WorkspaceFolder>,
    subagent_cfg: entropy::SubagentConfig,
    parent_first_step_effort: Option<ReasoningEffort>,
    parent_reasoning_summary: Option<entropy::ReasoningSummary>,
    parent_verbosity: Option<TextVerbosity>,
    parent_stream_idle_timeout_secs: Option<u64>,
    parent_request_overrides: RequestOverrides,
    capabilities: SubagentCapabilities,
    lsp: Option<Arc<LspManager>>,
    session: Option<Arc<SessionManager>>,
    swarm_enabled: bool,
    board: Option<Arc<SwarmBoard>>,
}

impl SubagentHandler for BackendSubagentHandler {
    fn tool_definition(&self) -> Value {
        DefaultSubagentHandler {
            project_name: self.project.name.clone(),
            folders: self.folders.clone(),
            endpoint: ModelEndpoint::new(String::new(), String::new(), String::new(), 32_768),
            observer: None,
            persistence: Some(SubagentPersistence {
                store: ChatStore::in_data_dir(&self.app.paths.data),
                project_id: self.project.id.clone(),
            }),
            sessions: self.session.clone(),
            max_steps: self.subagent_cfg.max_steps.map(|s| s.clamp(1, MAX_STEPS)),
            max_tokens: self.subagent_cfg.max_tokens,
            max_duration_secs: self.subagent_cfg.max_duration_secs,
            lsp: self.lsp.clone(),
            capabilities: self.capabilities.clone(),
            swarm_enabled: self.swarm_enabled,
            board: self.board.clone(),
        }
        .tool_definition()
    }

    fn prefers_sequential(&self) -> bool {
        true
    }

    fn run(
        &self,
        chat_id: String,
        call: ToolCall,
        cancel: watch::Receiver<bool>,
    ) -> Pin<Box<dyn Future<Output = String> + Send + '_>> {
        Box::pin(run_subagent(
            Arc::clone(&self.app),
            &self.project,
            chat_id,
            &self.parent_model_alias,
            &self.folders,
            &self.subagent_cfg,
            self.parent_first_step_effort,
            self.parent_reasoning_summary,
            self.parent_verbosity,
            self.parent_stream_idle_timeout_secs,
            &self.parent_request_overrides,
            &self.capabilities,
            self.lsp.clone(),
            self.session.clone(),
            self.swarm_enabled,
            self.board.clone(),
            call,
            cancel,
        ))
    }
}

/// Picks the best currently-loaded model for a sub-agent: honors an explicit `[subagent].model`
/// override when that model is loaded, otherwise routes to a lighter secondary loaded model to
/// avoid evicting the main model's KV cache, or stays on `parent_alias`.
/// Returns `(model_id, alias, display_name, context_window)`.
fn pick_subagent_model(
    app: &App,
    parent_alias: &str,
    preferred_model: Option<&str>,
) -> (Option<String>, String, String, u64) {
    let loaded = app.loaded_models();
    if let Some(pref) = preferred_model.map(str::trim).filter(|s| !s.is_empty())
        && let Some((m, ctx)) = loaded.iter().find(|(m, _)| {
            m.alias.eq_ignore_ascii_case(pref)
                || m.id.eq_ignore_ascii_case(pref)
                || m.model.name.eq_ignore_ascii_case(pref)
        })
    {
        return (Some(m.id.clone()), m.alias.clone(), m.model.name.clone(), *ctx);
    }
    if let Some((other, ctx)) = loaded
        .iter()
        .filter(|(m, _)| m.alias != parent_alias)
        .min_by_key(|(m, _)| m.model.quant.size)
    {
        return (Some(other.id.clone()), other.alias.clone(), other.model.name.clone(), *ctx);
    }
    let found = loaded.iter().find(|(m, _)| m.alias == parent_alias);
    let (id, name, ctx) = found
        .map(|(m, ctx)| (Some(m.id.clone()), m.model.name.clone(), *ctx))
        .unwrap_or_else(|| (None, parent_alias.to_string(), 32_768));
    (id, parent_alias.to_string(), name, ctx)
}

struct BackendSubagentObserver {
    app: Arc<App>,
    project_id: String,
    parent_session: String,
    mode: SubagentMode,
}

fn estimate_subagent_tokens(rec: &SubagentRecord) -> u64 {
    let mut chars = rec.prompt.len();
    for s in &rec.steps {
        chars += s.verb.len() + s.subject.len() + s.output.as_deref().map_or(0, str::len);
    }
    chars += rec.result.as_deref().map_or(0, str::len);
    for f in &rec.follow_ups {
        chars += f.question.len() + f.answer.as_deref().map_or(0, str::len);
    }
    ((chars as u64) / 4).max(1)
}

const MAX_SUBAGENT_LIVE_BYTES: usize = 64 * 1024;

fn cap_subagent_live_text(text: String) -> String {
    if text.len() <= MAX_SUBAGENT_LIVE_BYTES {
        return text;
    }
    let mut start = text.len() - MAX_SUBAGENT_LIVE_BYTES;
    while start < text.len() && !text.is_char_boundary(start) {
        start += 1;
    }
    text[start..].to_string()
}

impl SubagentObserver for BackendSubagentObserver {
    fn on_event(&self, event: SubagentEvent) {
        match event {
            SubagentEvent::Started {
                id,
                parent_chat,
                child_chat,
                role,
                title,
                prompt,
                model_label,
            } => {
                let child_id = child_chat.unwrap_or_else(|| format!("subagent:{id}"));
                self.app.subagents.upsert(
                    SubagentRecord {
                        id,
                        project: self.project_id.clone(),
                        parent_session: parent_chat,
                        child_session: Some(child_id),
                        role,
                        title,
                        prompt,
                        model: Some(model_label),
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
                        mode: Some(self.mode.label().to_string()),
                        patch_path: None,
                        patch_status: None,
                        follow_ups: Vec::new(),
                        cancellable: true,
                    },
                    &self.app.bus,
                );
            }
            SubagentEvent::StepStarted { id, step_id, verb, subject } => {
                self.app.subagents.update_with_scoped(
                    &self.project_id,
                    &self.parent_session,
                    &id,
                    &self.app.bus,
                    |rec| {
                        rec.live_text = None;
                        rec.live_thinking = None;
                        rec.steps.push(SubagentStep {
                            id: step_id,
                            verb,
                            subject,
                            status: "in_progress".into(),
                            output: None,
                        });
                    },
                );
            }
            SubagentEvent::StepFinished {
                id,
                step_id,
                failed,
                preview,
                full_output,
            } => {
                let output = if full_output.trim().is_empty() {
                    preview
                } else {
                    full_output
                };
                self.app.subagents.update_with_scoped(
                    &self.project_id,
                    &self.parent_session,
                    &id,
                    &self.app.bus,
                    |rec| {
                        if let Some(idx) = rec
                            .steps
                            .iter()
                            .rposition(|s| s.id == step_id && s.status == "in_progress")
                            .or_else(|| rec.steps.iter().rposition(|s| s.id == step_id))
                        {
                            let step = &mut rec.steps[idx];
                            step.status = if failed { "failed" } else { "completed" }.into();
                            step.output = Some(output);
                        }
                        if rec.tokens.is_none() {
                            rec.tokens = Some(estimate_subagent_tokens(rec));
                        }
                    },
                );
            }
            SubagentEvent::Usage { id, usage } => {
                self.app.subagents.update_transient_scoped(
                    &self.project_id,
                    &self.parent_session,
                    &id,
                    &self.app.bus,
                    |rec| {
                        if usage.total_tokens > 0 {
                            rec.tokens = Some(usage.total_tokens);
                        }
                    },
                );
            }
            SubagentEvent::Context {
                id,
                context_tokens,
                context_window,
                estimated,
                max_tokens,
                max_steps,
                turn,
                pruned_epochs,
            } => {
                self.app.subagents.update_live_scoped(
                    &self.project_id,
                    &self.parent_session,
                    &id,
                    &self.app.bus,
                    |rec| {
                        let new_turn = rec.turn != Some(turn) && estimated;
                        rec.context_tokens = Some(context_tokens);
                        rec.context_window = (context_window > 0).then_some(context_window);
                        rec.context_estimated = estimated;
                        rec.max_tokens = max_tokens;
                        rec.max_steps = Some(max_steps);
                        rec.turn = Some(turn);
                        rec.pruned_epochs = pruned_epochs;
                        if new_turn {
                            rec.live_text = None;
                            rec.live_thinking = None;
                        }
                    },
                );
            }
            SubagentEvent::LiveText { id, text } => {
                let capped = cap_subagent_live_text(text);
                self.app.subagents.update_transient_scoped(
                    &self.project_id,
                    &self.parent_session,
                    &id,
                    &self.app.bus,
                    |rec| {
                        rec.live_text = Some(capped);
                    },
                );
            }
            SubagentEvent::LiveThinking { id, text } => {
                let capped = cap_subagent_live_text(text);
                self.app.subagents.update_transient_scoped(
                    &self.project_id,
                    &self.parent_session,
                    &id,
                    &self.app.bus,
                    |rec| {
                        rec.live_thinking = Some(capped);
                    },
                );
            }
            SubagentEvent::Completed {
                id,
                result,
                usage,
                child_chat,
                patch_path,
            } => {
                // Only accept the harness-recorded patch path for `worktree` sub-agents (never
                // scraping prose), and still validate that it resolves to a real
                // `entropy-out-wt-*.txt` file inside the OS temp directory as defense in depth.
                let is_worktree = self
                    .app
                    .subagents
                    .get_scoped(&self.project_id, &self.parent_session, &id)
                    .and_then(|r| r.mode)
                    .as_deref()
                    == Some("worktree");
                let patch_path = if is_worktree {
                    patch_path
                        .and_then(|p| validate_worktree_patch_path(&p).ok())
                        .map(|p| p.to_string_lossy().into_owned())
                } else {
                    None
                };
                self.app.subagents.update_with_scoped(
                    &self.project_id,
                    &self.parent_session,
                    &id,
                    &self.app.bus,
                    |rec| {
                        rec.state = SubagentState::Completed;
                        rec.finished_ms = Some(now_ms());
                        rec.cancellable = false;
                        rec.live_text = None;
                        rec.live_thinking = None;
                        rec.result = Some(result);
                        if is_worktree {
                            rec.patch_path = patch_path;
                            rec.patch_status = None;
                        }
                        if let Some(cid) = child_chat {
                            rec.child_session = Some(cid);
                        }
                        rec.tokens = usage
                            .filter(|u| u.total_tokens > 0)
                            .map(|u| u.total_tokens)
                            .or(rec.tokens)
                            .or_else(|| Some(estimate_subagent_tokens(rec)));
                    },
                );
            }
            SubagentEvent::Cancelled {
                id,
                reason,
                usage,
                child_chat,
            } => {
                self.app.subagents.update_with_scoped(
                    &self.project_id,
                    &self.parent_session,
                    &id,
                    &self.app.bus,
                    |rec| {
                        rec.state = SubagentState::Cancelled;
                        rec.finished_ms = Some(now_ms());
                        rec.cancellable = false;
                        rec.live_text = None;
                        rec.live_thinking = None;
                        rec.error = Some(reason);
                        if let Some(cid) = child_chat {
                            rec.child_session = Some(cid);
                        }
                        rec.tokens = usage
                            .filter(|u| u.total_tokens > 0)
                            .map(|u| u.total_tokens)
                            .or(rec.tokens)
                            .or_else(|| Some(estimate_subagent_tokens(rec)));
                    },
                );
            }
            SubagentEvent::Failed {
                id,
                error,
                usage,
                child_chat,
            } => {
                self.app.subagents.update_with_scoped(
                    &self.project_id,
                    &self.parent_session,
                    &id,
                    &self.app.bus,
                    |rec| {
                        rec.state = SubagentState::Failed;
                        rec.finished_ms = Some(now_ms());
                        rec.cancellable = false;
                        rec.live_text = None;
                        rec.live_thinking = None;
                        rec.error = Some(error);
                        if let Some(cid) = child_chat {
                            rec.child_session = Some(cid);
                        }
                        rec.tokens = usage
                            .filter(|u| u.total_tokens > 0)
                            .map(|u| u.total_tokens)
                            .or(rec.tokens)
                            .or_else(|| Some(estimate_subagent_tokens(rec)));
                    },
                );
            }
        }
    }
}

/// Builds a concise prompt context summarizing a sub-agent's task, steps, outputs, and prior result.
fn subagent_context_summary(rec: &SubagentRecord) -> String {
    let mut out = format!("Original delegated task ({}):\n{}\n", rec.role, rec.prompt);
    if !rec.steps.is_empty() {
        out.push_str("\nSteps and findings collected:\n");
        for (i, step) in rec.steps.iter().enumerate() {
            out.push_str(&format!("{}. {} {} [{}]\n", i + 1, step.verb, step.subject, step.status));
            if let Some(body) = &step.output {
                let clipped: String = body.chars().take(1_500).collect();
                out.push_str(&clipped);
                out.push('\n');
            }
        }
    }
    if let Some(result) = &rec.result {
        out.push_str("\nInitial summary:\n");
        out.push_str(result);
        out.push('\n');
    }
    out
}

/// Sends a one-shot no-tools chat completion against `endpoint` and returns the assistant text.
async fn one_shot_completion(
    client: &reqwest::Client,
    endpoint: &ModelEndpoint,
    messages: Vec<Value>,
) -> anyhow::Result<(String, Option<u64>)> {
    let body = json!({
        "model": endpoint.model,
        "messages": messages,
        "stream": false,
    });
    let resp = client
        .post(&endpoint.completions_url)
        .timeout(Duration::from_secs(120))
        .bearer_auth(&endpoint.api_key)
        .json(&body)
        .send()
        .await?
        .error_for_status()?;
    let data: Value = resp.json().await?;
    let text = data
        .pointer("/choices/0/message/content")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let usage = data.pointer("/usage/total_tokens").and_then(Value::as_u64);
    Ok((text, usage))
}

/// Asks a follow-up question directly inside a completed sub-agent's preserved context so the
/// user can probe its findings without polluting the parent chat's context window.
pub fn followup_subagent(
    app: Arc<App>,
    project_id: &str,
    parent_session: &str,
    subagent_id: &str,
    question: &str,
) -> anyhow::Result<()> {
    let question = question.trim().to_string();
    if question.is_empty() {
        bail!("Enter a follow-up question.");
    }
    let rec = app
        .subagents
        .get_scoped(project_id, parent_session, subagent_id)
        .context("that sub-agent is no longer available")?;
    if rec.state.is_active() {
        bail!("Wait for the sub-agent to finish before sending a follow-up.");
    }
    if rec.follow_ups.iter().any(|fu| fu.answer.is_none() && fu.error.is_none()) {
        bail!("Wait for the previous follow-up question to finish.");
    }
    let project = app
        .project(&rec.project)
        .context("that project no longer exists")?;
    let (loaded_model, context_window) = app
        .latest_model()
        .context("Load a model first to ask a sub-agent follow-up.")?;
    let guard = app.guard_url().context("the guard is not running")?;
    let api_key = secrets::local_api_key(&app.paths)?;
    let endpoint = ModelEndpoint::new(
        format!(
            "{}{}/v1/chat/completions",
            guard.trim_end_matches("/v1"),
            project.guard_path()
        ),
        api_key,
        loaded_model.alias.clone(),
        context_window,
    );

    let asked_ms = now_ms();
    let mut followup_index = None;
    let mut busy_followup = false;
    let updated = app.subagents.update_with_scoped(
        project_id,
        parent_session,
        subagent_id,
        &app.bus,
        |r| {
            if r.follow_ups.iter().any(|fu| fu.answer.is_none() && fu.error.is_none()) {
                busy_followup = true;
                return;
            }
            followup_index = Some(r.follow_ups.len());
            r.follow_ups.push(SubagentFollowUp {
                question: question.clone(),
                answer: None,
                error: None,
                asked_ms,
                answered_ms: None,
            });
        },
    );
    let Some(updated) = updated else {
        bail!("that sub-agent is no longer available");
    };
    if busy_followup {
        bail!("Wait for the previous follow-up question to finish.");
    }
    let followup_index = followup_index.context("failed to queue sub-agent follow-up")?;

    let proj_id = project_id.to_string();
    let parent_sid = parent_session.to_string();
    let sub_id = subagent_id.to_string();
    tokio::spawn(async move {
        let _awake = Awake::hold();
        struct FollowupGuard {
            app: Arc<App>,
            proj_id: String,
            parent_sid: String,
            sub_id: String,
            idx: usize,
            completed: bool,
        }
        impl Drop for FollowupGuard {
            fn drop(&mut self) {
                if !self.completed {
                    self.app.subagents.update_with_scoped(
                        &self.proj_id,
                        &self.parent_sid,
                        &self.sub_id,
                        &self.app.bus,
                        |r| {
                            if let Some(fu) = r.follow_ups.get_mut(self.idx)
                                && fu.answer.is_none()
                                && fu.error.is_none()
                            {
                                fu.error = Some("Follow-up interrupted.".into());
                                fu.answered_ms = Some(now_ms());
                            }
                        },
                    );
                }
            }
        }
        let mut guard = FollowupGuard {
            app: app.clone(),
            proj_id: proj_id.clone(),
            parent_sid: parent_sid.clone(),
            sub_id: sub_id.clone(),
            idx: followup_index,
            completed: false,
        };
        let mut messages = vec![
            json!({
                "role": "system",
                "content": "You are continuing a completed read-only coding research sub-agent. Answer the user's clarifying follow-up concisely using the collected findings below. Cite exact file paths and symbols when available.",
            }),
            json!({
                "role": "user",
                "content": subagent_context_summary(&updated),
            }),
        ];
        for prior in &updated.follow_ups {
            if let Some(ans) = &prior.answer {
                messages.push(json!({ "role": "user", "content": prior.question }));
                messages.push(json!({ "role": "assistant", "content": ans }));
            }
        }
        messages.push(json!({ "role": "user", "content": question }));

        match one_shot_completion(app.local_http_client(), &endpoint, messages).await {
            Ok((answer, usage)) => {
                app.subagents
                    .update_with_scoped(&proj_id, &parent_sid, &sub_id, &app.bus, |r| {
                        if let Some(fu) = r.follow_ups.get_mut(followup_index) {
                            fu.answer = Some(if answer.is_empty() {
                                "(no response)".into()
                            } else {
                                answer
                            });
                            fu.answered_ms = Some(now_ms());
                        }
                        if let Some(u) = usage {
                            r.tokens = Some(r.tokens.unwrap_or(0).saturating_add(u));
                        } else {
                            r.tokens = Some(estimate_subagent_tokens(r));
                        }
                    });
                guard.completed = true;
            }
            Err(e) => {
                app.subagents
                    .update_with_scoped(&proj_id, &parent_sid, &sub_id, &app.bus, |r| {
                        if let Some(fu) = r.follow_ups.get_mut(followup_index) {
                            fu.error = Some(format!("{e:#}"));
                            fu.answered_ms = Some(now_ms());
                        }
                    });
                guard.completed = true;
            }
        }
    });
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn run_subagent(
    app: Arc<App>,
    project: &Project,
    parent_chat_id: String,
    parent_model_alias: &str,
    folders: &[WorkspaceFolder],
    subagent_cfg: &entropy::SubagentConfig,
    parent_first_step_effort: Option<ReasoningEffort>,
    parent_reasoning_summary: Option<entropy::ReasoningSummary>,
    parent_verbosity: Option<TextVerbosity>,
    parent_stream_idle_timeout_secs: Option<u64>,
    parent_request_overrides: &RequestOverrides,
    capabilities: &SubagentCapabilities,
    lsp: Option<Arc<LspManager>>,
    session: Option<Arc<SessionManager>>,
    swarm_enabled: bool,
    board: Option<Arc<SwarmBoard>>,
    call: ToolCall,
    parent_stopped: watch::Receiver<bool>,
) -> String {
    // Handle swarm lifecycle actions (`status`, `wait`, `steer`, `cancel`) directly without
    // requiring a model endpoint lookup or worktree check.
    let parsed_obj = entropy::wire::parse_tool_args_object(&call.arguments);
    let has_swarm_action = parsed_obj
        .as_ref()
        .and_then(|v| v.get("action").and_then(Value::as_str))
        .is_some_and(|s| !s.trim().is_empty());
    if has_swarm_action {
        let handler = DefaultSubagentHandler {
            project_name: project.name.clone(),
            folders: folders.to_vec(),
            endpoint: ModelEndpoint::new(String::new(), String::new(), String::new(), 32_768),
            observer: None,
            persistence: None,
            sessions: session,
            max_steps: subagent_cfg.max_steps.map(|s| s.clamp(1, MAX_STEPS)),
            max_tokens: subagent_cfg.max_tokens,
            max_duration_secs: subagent_cfg.max_duration_secs,
            lsp: None,
            capabilities: capabilities.clone(),
            swarm_enabled,
            board,
        };
        return handler.run(parent_chat_id, call, parent_stopped).await;
    }

    let req = match SubagentRequest::from_call(&call) {
        Ok(req) => req,
        Err(msg) => return msg,
    };

    if req.mode == SubagentMode::Worktree {
        if project.isolation != Isolation::MacosSandbox {
            return "Sub-agent error: `worktree` mode is disabled for Linux VM projects.".into();
        }
        let worktree_source_root = folders
            .first()
            .map(|f| f.path.as_path())
            .unwrap_or_else(|| project.main());
        if let Err(e) = crate::git::check_repo_safe_for_unhardened_worktree(worktree_source_root) {
            return format!("Sub-agent error: {e:#}");
        }
    }

    let (model_id, model_alias, _model_name, context_window) =
        pick_subagent_model(&app, parent_model_alias, subagent_cfg.model.as_deref());
    let guard = match app.guard_url() {
        Some(g) => g,
        None => return "Sub-agent error: the guard is not running.".into(),
    };
    let api_key = match secrets::local_api_key(&app.paths) {
        Ok(k) => k,
        Err(e) => return format!("Sub-agent error: {e:#}"),
    };
    let mut endpoint = ModelEndpoint::new(
        format!(
            "{}{}/v1/chat/completions",
            guard.trim_end_matches("/v1"),
            project.guard_path()
        ),
        api_key,
        model_alias,
        subagent_cfg.context_window.unwrap_or(context_window),
    );
    endpoint.reasoning_effort = subagent_cfg.reasoning_effort.unwrap_or_else(|| {
        model_id
            .as_deref()
            .map(|id| to_entropy_reasoning(app.model_reasoning(id)))
            .unwrap_or(ReasoningEffort::Auto)
    });
    if let Some(first) = parent_first_step_effort {
        endpoint = endpoint.with_first_step_effort(first);
    }
    if let Some(summary) = parent_reasoning_summary {
        endpoint = endpoint.with_reasoning_summary(summary);
    }
    if let Some(verbosity) = parent_verbosity {
        endpoint = endpoint.with_text_verbosity(verbosity);
    }
    if let Some(timeout_secs) = parent_stream_idle_timeout_secs {
        endpoint = endpoint.with_stream_idle_timeout_secs(timeout_secs);
    }
    if !parent_request_overrides.is_empty() {
        endpoint = endpoint.with_request_overrides(parent_request_overrides.clone());
    }
    let local_slots = app.running_parallel_slots(Some(&endpoint.model));
    entropy::wire::record_local_total_slots(&endpoint.completions_url, local_slots);

    let observer: Arc<dyn SubagentObserver> = Arc::new(BackendSubagentObserver {
        app: Arc::clone(&app),
        project_id: project.id.clone(),
        parent_session: parent_chat_id.clone(),
        mode: req.mode,
    });
    let persistence = SubagentPersistence {
        store: ChatStore::in_data_dir(&app.paths.data),
        project_id: project.id.clone(),
    };
    let handler = DefaultSubagentHandler {
        project_name: project.name.clone(),
        folders: folders.to_vec(),
        endpoint,
        observer: Some(observer),
        persistence: Some(persistence),
        sessions: session,
        max_steps: subagent_cfg.max_steps.map(|s| s.clamp(1, MAX_STEPS)),
        max_tokens: subagent_cfg.max_tokens,
        max_duration_secs: subagent_cfg.max_duration_secs,
        lsp,
        capabilities: capabilities.clone(),
        swarm_enabled,
        board,
    };
    handler.run(parent_chat_id, call, parent_stopped).await
}

/// Appends optional global personal memory (`<data_dir>/MEMORY.md`) to the built-in harness
/// system prompt when enabled for the project.
fn append_global_memory_prompt(system_prompt: &mut String, global_memory: Option<&str>) {
    let Some(mem) = global_memory.map(str::trim).filter(|s| !s.is_empty()) else {
        return;
    };
    system_prompt.push_str(
        "\n\n## User Global Memory\n\
         Persistent personal facts and preferences that apply across projects:\n\n",
    );
    system_prompt.push_str(mem);
}

/// Appends optional global and per-project user custom instructions to the built-in harness
/// system prompt without overriding Entropy's base tool/safety instructions.
fn append_custom_system_prompts(
    system_prompt: &mut String,
    global_prompt: &str,
    project_prompt: &str,
) {
    let g = global_prompt.trim();
    if !g.is_empty() {
        system_prompt.push_str("\n\n## User Custom Instructions\n");
        system_prompt.push_str(g);
    }
    let p = project_prompt.trim();
    if !p.is_empty() {
        system_prompt.push_str("\n\n## Project Custom Instructions\n");
        system_prompt.push_str(p);
    }
}

const VISUALS_SYSTEM_PROMPT: &str = "\n\n## Visuals\n\
    When comparing metrics, benchmarks, or trends, you may emit a JSON visual block inside a ```` ```chart ```` or ```` ```dashboard ```` code fence (never ```` ```json ````) so it renders natively in chat. \
    Keys: `kpis` (`[{label,value,detail?,tone?}]`), `charts` (`[{type:\"hbar\"|\"bar\"|\"line\"|\"area\"|\"pie\"|\"donut\",title,subtitle?,note?,unit?,items:[{label,value,display?,badge?,color?}]}]`), \
    `table` (`{title?,subtitle?,note?,columns:[...],rows:[[text|{badge,detail?,tone?}]]}`).";

/// Appends the Plan mode, Desk mode, or coding-mode `meetings/` system prompt suffix shared
/// between live turns and context-breakdown estimates so budget accounting never drifts.
fn append_mode_system_prompt(
    system_prompt: &mut String,
    options: &TurnOptions,
    minimal_context: bool,
    project: &Project,
    main: &Path,
    has_speech_provider: bool,
) {
    if options.plan_mode {
        system_prompt.push_str(
            "\n\n## Plan Mode (Read-Only)\n\
             You are in Plan mode. Inspect the codebase using read-only tools and present a clear, \
             actionable implementation plan (exact files, symbols, steps, and edge cases). \
             Do not attempt to edit files or run shell commands.",
        );
    } else if options.desk_mode {
        system_prompt.push_str(
            "\n\n## Desk Mode (Meetings, Notes & Documents)\n\
             You are in Desk mode, assisting with meetings, audio transcripts, notes, research, and documents \
             inside this workspace. Prefer clear, structured prose and Markdown documents over code-centric \
             jargon.",
        );
        if has_speech_provider {
            system_prompt.push_str(
                " Use `read_meeting_transcript` and `transcribe_audio` when working with recordings.",
            );
        }
    } else if !minimal_context && project.is_git_repo() && main.join("meetings").is_dir() {
        system_prompt.push_str(
            "\n\nNote: Local meeting transcripts live in `meetings/` (excluded from git); ignore them during coding tasks unless the user asks about them.",
        );
    }
}

/// Enforces per-project `hidden_paths` (no reads or writes) and `write_protected_paths`
/// (read-only) inside Entropy's in-process `Workspace` file tools (`read`, `edit`, `write`).
struct ProjectPathPolicyFs {
    project_name: String,
    roots: Vec<PathBuf>,
    hidden_paths: Vec<String>,
    write_protected_paths: Vec<String>,
}

impl HostFileSystem for ProjectPathPolicyFs {
    fn read_text_file(
        &self,
        path: &Path,
    ) -> Pin<Box<dyn Future<Output = Result<Option<String>, String>> + Send + '_>> {
        let blocked = superviser_core::project::matching_path_rule_for_roots(
            path,
            &self.roots,
            &self.hidden_paths,
        )
        .map(|rule| {
            format!(
                "Blocked by project {}: `{}` matches hidden path rule `{rule}` (no read/write).",
                self.project_name,
                path.display()
            )
        });
        Box::pin(async move {
            if let Some(err) = blocked {
                Err(err)
            } else {
                Ok(None)
            }
        })
    }

    fn write_text_file(
        &self,
        path: &Path,
        _content: &str,
    ) -> Pin<Box<dyn Future<Output = Result<bool, String>> + Send + '_>> {
        let blocked = superviser_core::project::matching_path_rule_for_roots(
            path,
            &self.roots,
            &self.hidden_paths,
        )
        .map(|rule| {
            format!(
                "Blocked by project {}: `{}` matches hidden path rule `{rule}` (no read/write).",
                self.project_name,
                path.display()
            )
        })
        .or_else(|| {
            superviser_core::project::matching_path_rule_for_roots(
                path,
                &self.roots,
                &self.write_protected_paths,
            )
            .map(|rule| {
                format!(
                    "Blocked by project {}: `{}` matches write-protected path rule `{rule}` (read-only).",
                    self.project_name,
                    path.display()
                )
            })
        });
        Box::pin(async move {
            if let Some(err) = blocked {
                Err(err)
            } else {
                Ok(false)
            }
        })
    }
}

/// Result of an independent, fresh-context `/review` diff audit.
#[derive(Debug, Clone)]
pub struct FreshReviewResult {
    pub report: String,
    pub target_label: String,
    pub diff_stat: String,
    pub subagent_id: Option<String>,
}

const MAX_REVIEW_DIFF_CHARS: usize = 24_000;
const MAX_REVIEW_USER_INTENT_CHARS: usize = 2_400;

fn extract_user_only_intent(chat: &Chat) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    if let Some(goal) = chat.goal.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        parts.push(format!("Active goal: {goal}"));
    }
    let user_turns: Vec<String> = chat
        .messages
        .iter()
        .filter(|m| m.get("role").and_then(Value::as_str) == Some("user"))
        .filter_map(|m| match m.get("content") {
            Some(Value::String(s)) => {
                let t = s.trim();
                (!t.is_empty()).then(|| t.to_string())
            }
            Some(Value::Array(items)) => {
                let joined: Vec<&str> = items
                    .iter()
                    .filter_map(|p| {
                        (p.get("type").and_then(Value::as_str) == Some("text"))
                            .then(|| p.get("text").and_then(Value::as_str))
                            .flatten()
                    })
                    .collect();
                let t = joined.join("\n").trim().to_string();
                (!t.is_empty()).then_some(t)
            }
            _ => None,
        })
        .collect();
    if !user_turns.is_empty() {
        let start = user_turns.len().saturating_sub(3);
        for turn in &user_turns[start..] {
            parts.push(turn.clone());
        }
    }
    if parts.is_empty() {
        return None;
    }
    let combined = parts.join("\n\n---\n\n");
    if combined.chars().count() <= MAX_REVIEW_USER_INTENT_CHARS {
        Some(combined)
    } else {
        let clipped: String = combined.chars().take(MAX_REVIEW_USER_INTENT_CHARS).collect();
        Some(format!("{clipped}\n[…]"))
    }
}

fn build_fresh_review_prompt(
    target_label: &str,
    status_short: &str,
    diff_stat: &str,
    diff_body: &str,
    user_intent: Option<&str>,
    focus_note: Option<&str>,
) -> String {
    let mut prompt = String::from(
        "You are an independent, fresh-context code reviewer. You have NOT seen the author's \
         reasoning or conversation history — judge strictly by the diff, the codebase, and the \
         user's stated request.\n\n\
         Inspect any surrounding code you need using read-only tools, then report:\n\
         1. **Verdict**: `APPROVE`, `APPROVE WITH NITS`, or `CHANGES REQUESTED`\n\
         2. **Blocking issues / bugs / security or safety regressions** (cite exact `path:line`)\n\
         3. **Missing tests or edge cases**\n\
         4. **Short concrete fix suggestions** (skip style nits unless they hide a bug)\n",
    );
    if let Some(focus) = focus_note.map(str::trim).filter(|s| !s.is_empty()) {
        prompt.push_str(&format!("\n## Review Focus\n{focus}\n"));
    }
    if let Some(intent) = user_intent.map(str::trim).filter(|s| !s.is_empty()) {
        prompt.push_str(&format!(
            "\n## User Request (author prose stripped)\n{intent}\n"
        ));
    }
    prompt.push_str(&format!("\n## Target\n{target_label}\n"));
    if !status_short.trim().is_empty() {
        prompt.push_str(&format!("\n## Git Status\n```\n{}\n```\n", status_short.trim()));
    }
    if !diff_stat.trim().is_empty() {
        prompt.push_str(&format!("\n## Diff Summary\n```\n{}\n```\n", diff_stat.trim()));
    }
    let trimmed_diff = diff_body.trim();
    if !trimmed_diff.is_empty() {
        let clipped = if trimmed_diff.chars().count() > MAX_REVIEW_DIFF_CHARS {
            let head: String = trimmed_diff.chars().take(MAX_REVIEW_DIFF_CHARS).collect();
            format!(
                "{head}\n\n[Diff truncated at {MAX_REVIEW_DIFF_CHARS} chars — use `read`/`grep` to inspect additional files.]"
            )
        } else {
            trimmed_diff.to_string()
        };
        prompt.push_str(&format!("\n## Diff\n```diff\n{clipped}\n```\n"));
    }
    prompt
}

fn path_matches_hidden_with_prefix(
    clean: &str,
    hidden_paths: &[String],
    repo_prefix: &str,
) -> bool {
    if clean.is_empty() || clean == "/dev/null" {
        return false;
    }
    if superviser_core::project::matching_path_rule(clean, hidden_paths).is_some() {
        return true;
    }
    if !repo_prefix.is_empty()
        && let Some(rel) = clean.strip_prefix(repo_prefix)
        && !rel.is_empty()
        && superviser_core::project::matching_path_rule(rel, hidden_paths).is_some()
    {
        return true;
    }
    false
}

fn diff_section_touches_hidden(
    section: &str,
    hidden_paths: &[String],
    repo_prefix: &str,
) -> bool {
    let matches_hidden = |raw_path: &str| {
        let unescaped = crate::git::unescape_git_c_path(raw_path);
        let clean = unescaped
            .strip_prefix("a/")
            .or_else(|| unescaped.strip_prefix("b/"))
            .unwrap_or(&unescaped);
        path_matches_hidden_with_prefix(clean, hidden_paths, repo_prefix)
    };

    for line in section.lines() {
        if line.starts_with("@@ ") {
            break;
        }
        if let Some(rest) = line.strip_prefix("diff --git ") {
            // Handle identical unquoted paths with spaces (`diff --git a/my dir/f b/my dir/f`),
            // as well as C-quoted tokens and standard space-separated `a/foo b/bar`.
            let trimmed = rest.trim();
            if let Some(after_a) = trimmed.strip_prefix("a/")
                && let Some((left, right)) = after_a.split_once(" b/")
                && (matches_hidden(left) || matches_hidden(right))
            {
                return true;
            }
            // Fallback for quoted or non-standard `diff --git` tokens (e.g. `"a/caf\303\251" "b/..."`).
            let mut rest_scan = trimmed;
            while !rest_scan.is_empty() {
                rest_scan = rest_scan.trim_start();
                if rest_scan.is_empty() {
                    break;
                }
                let tok = if rest_scan.starts_with('"') {
                    let bytes = rest_scan.as_bytes();
                    let mut end = 1;
                    while end < bytes.len() {
                        if bytes[end] == b'\\' && end + 1 < bytes.len() {
                            end += 2;
                        } else if bytes[end] == b'"' {
                            end += 1;
                            break;
                        } else {
                            end += 1;
                        }
                    }
                    let t = &rest_scan[..end];
                    rest_scan = &rest_scan[end..];
                    t
                } else {
                    let end = rest_scan
                        .find(char::is_whitespace)
                        .unwrap_or(rest_scan.len());
                    let t = &rest_scan[..end];
                    rest_scan = &rest_scan[end..];
                    t
                };
                if matches_hidden(tok) {
                    return true;
                }
            }
            continue;
        }
        for prefix in ["rename from ", "rename to ", "copy from ", "copy to "] {
            if let Some(rest) = line.strip_prefix(prefix)
                && matches_hidden(rest)
            {
                return true;
            }
        }
        for prefix in ["--- ", "+++ "] {
            if let Some(rest) = line.strip_prefix(prefix) {
                let raw = rest.split('\t').next().unwrap_or(rest).trim();
                if matches_hidden(raw) {
                    return true;
                }
            }
        }
    }
    false
}

pub(crate) fn filter_diff_excluding_hidden_with_prefix(
    diff: &str,
    hidden_paths: &[String],
    repo_prefix: &str,
) -> String {
    if hidden_paths.is_empty() || diff.is_empty() {
        return diff.to_string();
    }
    let mut out = String::with_capacity(diff.len());
    let mut section_start = 0usize;
    let mut pos = 0usize;
    for line in diff.split_inclusive('\n') {
        if pos > section_start && line.starts_with("diff --git ") {
            let section = &diff[section_start..pos];
            if !diff_section_touches_hidden(section, hidden_paths, repo_prefix) {
                out.push_str(section);
            }
            section_start = pos;
        }
        pos += line.len();
    }
    if section_start < diff.len() {
        let section = &diff[section_start..];
        if !diff_section_touches_hidden(section, hidden_paths, repo_prefix) {
            out.push_str(section);
        }
    }
    out
}

#[cfg(test)]
fn filter_diff_excluding_hidden(diff: &str, hidden_paths: &[String]) -> String {
    filter_diff_excluding_hidden_with_prefix(diff, hidden_paths, "")
}

fn format_filtered_numstat(numstat_z: &[u8], hidden_paths: &[String], repo_prefix: &str) -> String {
    let mut lines = Vec::new();
    let mut recs = numstat_z.split(|&b| b == 0);
    while let Some(rec) = recs.next() {
        if rec.is_empty() {
            continue;
        }
        let s = String::from_utf8_lossy(rec);
        let mut parts = s.splitn(3, '\t');
        let Some(added) = parts.next() else { continue };
        let Some(deleted) = parts.next() else { continue };
        let Some(path) = parts.next() else { continue };
        if path.is_empty() {
            let old_p = recs
                .next()
                .map(|b| String::from_utf8_lossy(b).into_owned())
                .unwrap_or_default();
            let new_p = recs
                .next()
                .map(|b| String::from_utf8_lossy(b).into_owned())
                .unwrap_or_default();
            if path_matches_hidden_with_prefix(&old_p, hidden_paths, repo_prefix)
                || path_matches_hidden_with_prefix(&new_p, hidden_paths, repo_prefix)
            {
                continue;
            }
            lines.push(format!(" {old_p} => {new_p} | +{added} -{deleted}"));
        } else {
            if path_matches_hidden_with_prefix(path, hidden_paths, repo_prefix) {
                continue;
            }
            lines.push(format!(" {path} | +{added} -{deleted}"));
        }
    }
    lines.join("\n")
}

fn filter_status_excluding_hidden(status: &str, hidden_paths: &[String], repo_prefix: &str) -> String {
    if hidden_paths.is_empty() || status.is_empty() {
        return status.to_string();
    }
    status
        .lines()
        .filter(|line| {
            let path_part = line.get(3..).unwrap_or(line).trim();
            !path_part.split(" -> ").any(|p| {
                let clean = crate::git::unescape_git_c_path(p);
                path_matches_hidden_with_prefix(&clean, hidden_paths, repo_prefix)
            })
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn collect_git_review_snapshot(
    root: &Path,
    arg: &str,
    hidden_paths: &[String],
) -> anyhow::Result<(String, String, String, String, Option<String>)> {
    crate::git::check_repo_git_config_safe(root)?;
    let run_git = |args: &[&str]| -> anyhow::Result<std::process::Output> {
        let mut cmd = std::process::Command::new("git");
        crate::git::apply_hardened_git_env_sync(&mut cmd, root, true);
        cmd.args(args)
            .current_dir(root)
            .stdin(std::process::Stdio::null())
            .output()
            .with_context(|| format!("running git {}", args.join(" ")))
    };

    let inside = run_git(&["rev-parse", "--is-inside-work-tree"])?;
    if !inside.status.success() {
        bail!("{} is not inside a Git repository.", root.display());
    }

    let trimmed = arg.trim();
    let mut git_ref: Option<String> = None;
    let mut focus_note: Option<String> = None;
    if !trimmed.is_empty() {
        let first_tok = trimmed.split_whitespace().next().unwrap_or("");
        let rest = trimmed[first_tok.len()..].trim();
        let ref_ok = !first_tok.starts_with('-')
            && run_git(&["rev-parse", "--verify", "--quiet", first_tok])
                .map(|o| o.status.success())
                .unwrap_or(false);
        if ref_ok {
            git_ref = Some(first_tok.to_string());
            if !rest.is_empty() {
                focus_note = Some(rest.to_string());
            }
        } else {
            focus_note = Some(trimmed.to_string());
        }
    }

    let repo_prefix = run_git(&["rev-parse", "--show-prefix"])
        .ok()
        .filter(|o| o.status.success())
        .map(|o| {
            String::from_utf8_lossy(&o.stdout)
                .trim()
                .trim_start_matches('/')
                .to_string()
        })
        .unwrap_or_default();

    let status_out = run_git(&["status", "--short"])?;
    let status_short = filter_status_excluding_hidden(
        &String::from_utf8_lossy(&status_out.stdout),
        hidden_paths,
        &repo_prefix,
    );

    let run_filtered_stat = |diff_target: Option<&str>| -> anyhow::Result<String> {
        if hidden_paths.is_empty() {
            let stat_out = match diff_target {
                Some(t) => run_git(&["diff", "--no-ext-diff", "--no-textconv", "--stat", t])?,
                None => run_git(&["diff", "--no-ext-diff", "--no-textconv", "--stat"])?,
            };
            Ok(String::from_utf8_lossy(&stat_out.stdout).into_owned())
        } else {
            let numstat_out = match diff_target {
                Some(t) => {
                    run_git(&["diff", "--no-ext-diff", "--no-textconv", "--numstat", "-z", t])?
                }
                None => run_git(&["diff", "--no-ext-diff", "--no-textconv", "--numstat", "-z"])?,
            };
            Ok(format_filtered_numstat(
                &numstat_out.stdout,
                hidden_paths,
                &repo_prefix,
            ))
        }
    };

    let (target_label, diff_stat, diff_body) = if let Some(ref base) = git_ref {
        let diff_stat = run_filtered_stat(Some(base))?;
        let diff_out = run_git(&["diff", "--no-ext-diff", "--no-textconv", "--unified=3", base])?;
        (
            format!("Diff against `{base}`"),
            diff_stat,
            filter_diff_excluding_hidden_with_prefix(
                &String::from_utf8_lossy(&diff_out.stdout),
                hidden_paths,
                &repo_prefix,
            ),
        )
    } else {
        let has_head = run_git(&["rev-parse", "--verify", "--quiet", "HEAD"])
            .map(|o| o.status.success())
            .unwrap_or(false);
        if has_head {
            let diff_stat = run_filtered_stat(Some("HEAD"))?;
            let diff_out =
                run_git(&["diff", "--no-ext-diff", "--no-textconv", "--unified=3", "HEAD"])?;
            (
                "Working tree + staged changes vs `HEAD`".to_string(),
                diff_stat,
                filter_diff_excluding_hidden_with_prefix(
                    &String::from_utf8_lossy(&diff_out.stdout),
                    hidden_paths,
                    &repo_prefix,
                ),
            )
        } else {
            let diff_stat = run_filtered_stat(None)?;
            let diff_out = run_git(&["diff", "--no-ext-diff", "--no-textconv", "--unified=3"])?;
            (
                "Uncommitted working tree changes".to_string(),
                diff_stat,
                filter_diff_excluding_hidden_with_prefix(
                    &String::from_utf8_lossy(&diff_out.stdout),
                    hidden_paths,
                    &repo_prefix,
                ),
            )
        }
    };

    Ok((target_label, status_short, diff_stat, diff_body, focus_note))
}

/// Runs an independent, fresh-context read-only code review sub-agent against the project's
/// current Git diff (or `arg` when a Git ref or focus note is supplied).
///
/// The reviewer receives only the diff, read-only workspace access, and the user's stated request
/// (with all author assistant turns and reasoning stripped to prevent confirmation bias).
pub async fn run_fresh_review(
    app: &Arc<App>,
    project_id: &str,
    chat_id: Option<&str>,
    model_id: &str,
    arg: &str,
) -> anyhow::Result<FreshReviewResult> {
    let project = app
        .project(project_id)
        .with_context(|| format!("unknown project {project_id}"))?;
    let effective_main = app
        .effective_chat_root(project_id, chat_id)
        .unwrap_or_else(|| project.main().to_path_buf());
    let main = std::fs::canonicalize(&effective_main)
        .with_context(|| format!("{} is gone", effective_main.display()))?;

    let loaded_cfg = load_project_entropy_config(&main);
    let entropy_cfg = loaded_cfg.config;
    let main_git = main.clone();
    let arg_owned = arg.to_string();
    let mut hidden_for_review = entropy_cfg.permissions.hidden_paths.clone();
    for rule in &project.hidden_paths {
        if !hidden_for_review.contains(rule) {
            hidden_for_review.push(rule.clone());
        }
    }
    let (target_label, status_short, diff_stat, diff_body, focus_note) =
        tokio::task::spawn_blocking(move || {
            collect_git_review_snapshot(&main_git, &arg_owned, &hidden_for_review)
        })
        .await
        .context("git diff task failed")??;

    if diff_body.trim().is_empty() && status_short.trim().is_empty() {
        return Ok(FreshReviewResult {
            report: format!("No changes to review ({target_label})."),
            target_label,
            diff_stat,
            subagent_id: None,
        });
    }

    let (installed, context_window) = app
        .loaded(model_id)
        .with_context(|| format!("model {model_id} is not loaded"))?;

    let user_intent = chat_id.and_then(|sid| {
        let store = ChatStore::in_data_dir(&app.paths.data);
        store.load(project_id, sid).ok().and_then(|chat| extract_user_only_intent(&chat))
    });
    let prompt = build_fresh_review_prompt(
        &target_label,
        &status_short,
        &diff_stat,
        &diff_body,
        user_intent.as_deref(),
        focus_note.as_deref(),
    );

    let related: Vec<Folder> = project
        .related()
        .iter()
        .filter_map(|f| {
            Some(Folder {
                path: std::fs::canonicalize(&f.path).ok()?,
                writable: false,
            })
        })
        .collect();
    let folders: Vec<WorkspaceFolder> = std::iter::once(WorkspaceFolder {
        path: main.clone(),
        writable: false,
    })
    .chain(related.iter().map(|f| WorkspaceFolder {
        path: f.path.clone(),
        writable: false,
    }))
    .collect();

    let guard = app.guard_url().context("the guard is not running")?;
    let api_key = secrets::local_api_key(&app.paths)?;
    let mut endpoint = apply_entropy_endpoint_config(
        ModelEndpoint::new(
            format!(
                "{}{}/v1/chat/completions",
                guard.trim_end_matches("/v1"),
                project.guard_path()
            ),
            api_key,
            installed.alias.clone(),
            context_window,
        ),
        &entropy_cfg,
    );
    endpoint.reasoning_effort = to_entropy_reasoning(app.model_reasoning(model_id));

    let parent_session = chat_id
        .map(str::to_string)
        .unwrap_or_else(|| format!("review-{}", project.id));
    let sub_id = format!("review-{}", now_ms());
    let req = SubagentRequest {
        id: sub_id.clone(),
        role: "Reviewer".into(),
        title: format!("Fresh review ({target_label})"),
        prompt,
        mode: SubagentMode::ReadOnly,
        resume: None,
        max_steps: Some(12),
    };

    let (_stop_tx, parent_stopped) = watch::channel(false);
    let (cancel_tx, cancel_rx) = watch::channel(false);
    app.subagents
        .register_cancel(&project.id, &parent_session, &sub_id, cancel_tx);
    struct ReviewCancelGuard<'a> {
        subagents: &'a crate::subagents::SubagentTracker,
        project_id: String,
        parent_session: String,
        sub_id: String,
    }
    impl Drop for ReviewCancelGuard<'_> {
        fn drop(&mut self) {
            self.subagents
                .unregister_cancel(&self.project_id, &self.parent_session, &self.sub_id);
        }
    }
    let _cancel_guard = ReviewCancelGuard {
        subagents: &app.subagents,
        project_id: project.id.clone(),
        parent_session: parent_session.clone(),
        sub_id: sub_id.clone(),
    };

    let observer = BackendSubagentObserver {
        app: Arc::clone(app),
        project_id: project.id.clone(),
        parent_session: parent_session.clone(),
        mode: SubagentMode::ReadOnly,
    };
    let persistence = SubagentPersistence {
        store: ChatStore::in_data_dir(&app.paths.data),
        project_id: project.id.clone(),
    };
    let local_slots = app.running_parallel_slots(Some(&endpoint.model));
    entropy::wire::record_local_total_slots(&endpoint.completions_url, local_slots);
    let profile = RuntimeProfile::detect(&endpoint);
    let mut budget = SubagentBudget::for_profile(&profile, SubagentMode::ReadOnly);
    budget.max_steps = budget.max_steps.clamp(4, 12);

    let mut review_rules = entropy_cfg.permissions.clone();
    for rule in &project.hidden_paths {
        if !review_rules.hidden_paths.contains(rule) {
            review_rules.hidden_paths.push(rule.clone());
        }
    }
    for rule in &project.write_protected_paths {
        if !review_rules.write_protected_paths.contains(rule) {
            review_rules.write_protected_paths.push(rule.clone());
        }
    }
    let mut review_direct_secrets = collect_config_direct_secrets(&entropy_cfg);
    review_direct_secrets.extend(collect_endpoint_direct_secrets(&endpoint));
    let caps = SubagentCapabilities {
        runner: None,
        sandbox: SandboxMode::Off,
        sandbox_writable_paths: Vec::new(),
        allow_worktree: false,
        rules: review_rules,
        secret_env_vars: collect_config_secret_env_vars(&entropy_cfg),
        direct_secrets: review_direct_secrets,
        max_depth: 1,
        spend: None,
        // No command runner here, so there's nothing to run hooks with.
        hooks: None,
    };

    let report = run_subagent_loop_with_capabilities(
        &project.name,
        &parent_session,
        &folders,
        &endpoint,
        &installed.model.name,
        &req,
        parent_stopped,
        cancel_rx,
        Some(&observer),
        Some(&persistence),
        budget,
        None,
        caps,
    )
    .await;

    Ok(FreshReviewResult {
        report,
        target_label,
        diff_stat,
        subagent_id: Some(sub_id),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn user_message_supports_plain_and_multimodal_images() {
        assert_eq!(user_message("hello", &[], None), json!({ "role": "user", "content": "hello" }));
        let img = crate::attachments::ImageAttachment::from_bytes(
            "shot.png".into(),
            "image/png",
            &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A],
        )
        .unwrap();
        let msg = user_message(
            "describe this",
            std::slice::from_ref(&img),
            Some("[Attached image file paths]\n- shot.png: /tmp/shot.png"),
        );
        let parts = msg["content"].as_array().unwrap();
        assert_eq!(parts.len(), 3);
        assert_eq!(parts[0], json!({ "type": "text", "text": "describe this" }));
        assert_eq!(parts[1]["superviser_meta"], true);
        assert_eq!(parts[2]["type"], "image_url");
        assert_eq!(parts[2]["image_url"]["url"], img.data_url());

        let clean = entropy::context::for_model(&msg);
        assert!(clean["content"][1].get("superviser_meta").is_none());

        let img_only = user_message("", std::slice::from_ref(&img), None);
        assert_eq!(img_only["content"].as_array().unwrap().len(), 1);
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn seatbelt_runner_enforces_sandbox() {
        let root = std::env::temp_dir().join(format!("superviser-seatbelt-runner-{}", std::process::id()));
        let main = root.join("app");
        std::fs::create_dir_all(&main).unwrap();
        let paths = superviser_core::paths::Paths::at(root.join("data"));
        let main = std::fs::canonicalize(&main).unwrap();
        let profile = seatbelt::write_project_profile(
            &paths,
            &main,
            &[],
            Network::LocalOnly,
            &["uname".into()],
            "test",
        )
        .unwrap();
        let runner: Arc<dyn CommandRunner> = Arc::new(SeatbeltRunner {
            profile,
            main: main.clone(),
            extra_env: Vec::new(),
        });
        let ws = Workspace::new(
            &[WorkspaceFolder { path: main, writable: true }],
            Some(runner),
            true,
        )
        .unwrap();
        let (_tx, cancel) = watch::channel(false);
        assert_eq!(
            ws.run("bash", r#"{"command": "echo hi > made.txt && cat made.txt"}"#, cancel.clone()).await,
            "hi\n(exit code 0)"
        );
        let blocked = ws.run("bash", r#"{"command": "uname"}"#, cancel).await;
        assert!(!blocked.contains("Darwin") && !blocked.contains("exit code 0"), "{blocked}");
        std::fs::remove_dir_all(root).ok();
    }

    #[test]
    fn bus_event_sink_forwards_tool_output_and_tracks_approvals() {
        let bus = EventBus::new();
        let mut rx = bus.subscribe();
        let chats = Chats::default();
        let sink = BusEventSink {
            bus,
            pending_approvals: chats.pending_approvals.clone(),
            last_metrics: Default::default(),
        };
        sink.emit(HarnessEvent::ToolOutput {
            chat: "chat-1".into(),
            call: "call-1".into(),
            chunk: "line 1\n".into(),
        });
        match rx.try_recv().map(|e| (*e).clone()) {
            Ok(AppEvent::Chat(ChatEvent::ToolOutput { chat, call, chunk })) => {
                assert_eq!(chat, "chat-1");
                assert_eq!(call, "call-1");
                assert_eq!(chunk, "line 1\n");
            }
            other => panic!("expected ChatEvent::ToolOutput, got {other:?}"),
        }

        sink.emit(HarnessEvent::Approval {
            chat: "chat-1".into(),
            call: "call-2".into(),
            name: "bash".into(),
            arguments: r#"{"command":"ls -R"}"#.into(),
        });
        assert_eq!(
            chats.pending_approvals("chat-1"),
            vec![PendingToolApproval {
                call: "call-2".into(),
                name: "bash".into(),
                arguments: r#"{"command":"ls -R"}"#.into(),
            }]
        );
        // Answering clears the pending approval.
        chats.answer("chat-1", "call-2", true);
        assert!(chats.pending_approvals("chat-1").is_empty());

        // Tool completion or end-of-turn also clears any remaining pending approval.
        sink.emit(HarnessEvent::Approval {
            chat: "chat-1".into(),
            call: "call-3".into(),
            name: "bash".into(),
            arguments: "{}".into(),
        });
        assert_eq!(chats.pending_approvals("chat-1").len(), 1);
        sink.emit(HarnessEvent::State {
            chat: "chat-1".into(),
            busy: false,
            error: None,
        });
        assert!(chats.pending_approvals("chat-1").is_empty());
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn seatbelt_runner_streams_tool_output() {
        let root = std::env::temp_dir().join(format!("superviser-seatbelt-stream-{}", std::process::id()));
        let main = root.join("app");
        std::fs::create_dir_all(&main).unwrap();
        let paths = superviser_core::paths::Paths::at(root.join("data"));
        let main = std::fs::canonicalize(&main).unwrap();
        let profile = seatbelt::write_project_profile(
            &paths,
            &main,
            &[],
            Network::LocalOnly,
            &[],
            "test-stream",
        )
        .unwrap();
        let runner: Arc<dyn CommandRunner> = Arc::new(SeatbeltRunner {
            profile,
            main: main.clone(),
            extra_env: Vec::new(),
        });
        let ws = Workspace::new(
            &[WorkspaceFolder { path: main, writable: true }],
            Some(runner),
            true,
        )
        .unwrap();
        let (_tx, cancel) = watch::channel(false);
        let chunks = Arc::new(std::sync::Mutex::new(String::new()));
        let chunks_cb = chunks.clone();
        let cb: OutputCallback = Arc::new(move |chunk: &str| {
            chunks_cb.lock().unwrap().push_str(chunk);
        });
        let out = ws
            .run_streaming(
                "bash",
                r#"{"command": "echo alpha && echo beta"}"#,
                cancel,
                Some(cb),
            )
            .await;
        assert!(out.contains("alpha") && out.contains("beta"), "{out}");
        let streamed = chunks.lock().unwrap().clone();
        assert!(streamed.contains("alpha") && streamed.contains("beta"), "streamed={streamed:?}");
        std::fs::remove_dir_all(root).ok();
    }

    #[test]
    fn bus_event_sink_forwards_kv_cache_usage_telemetry() {
        let bus = EventBus::new();
        let mut rx = bus.subscribe();
        let chats = Chats::default();
        let sink = BusEventSink {
            bus,
            pending_approvals: chats.pending_approvals.clone(),
            last_metrics: Default::default(),
        };
        sink.emit(HarnessEvent::Usage {
            chat: "chat-1".into(),
            used: 12_400,
            size: 32_768,
            prompt: 11_800,
            completion: 600,
            cached: 9_600,
            cache_write: 200,
            estimated: false,
        });
        match rx.try_recv().map(|e| (*e).clone()) {
            Ok(AppEvent::Chat(ChatEvent::Usage {
                chat,
                used,
                size,
                prompt,
                completion,
                cached,
                cache_write,
                estimated,
            })) => {
                assert_eq!(chat, "chat-1");
                assert_eq!(used, 12_400);
                assert_eq!(size, 32_768);
                assert_eq!(prompt, 11_800);
                assert_eq!(completion, 600);
                assert_eq!(cached, 9_600);
                assert_eq!(cache_write, 200);
                assert!(!estimated);
            }
            other => panic!("expected ChatEvent::Usage, got {other:?}"),
        }
    }

    #[test]
    fn chats_tracks_and_clears_scoped_session_approvals() {
        let chats = Chats::default();
        assert!(!chats.is_auto_allow_session_for("c1"));
        assert!(chats.session_allowed_prefixes_for("c1").is_empty());
        assert!(chats.session_allowed_tools_for("c1").is_empty());

        // Answering a non-pending call must NOT silently widen session overrides.
        chats.answer_with_scope(
            "c1",
            "stale-call",
            true,
            ApprovalScope::CommandPrefix("cargo fmt".into()),
        );
        chats.answer_with_scope("c1", "stale-call-2", true, ApprovalScope::Session);
        assert!(chats.session_allowed_prefixes_for("c1").is_empty());
        assert!(!chats.is_auto_allow_session_for("c1"));

        // Registering scoped overrides on c1's session stays strictly isolated from c2.
        let s1 = chats.session_for("c1");
        s1.allow_command_prefix("cargo fmt");
        s1.allow_tool("edit");

        assert_eq!(chats.session_allowed_prefixes_for("c1"), vec!["cargo fmt".to_string()]);
        assert_eq!(chats.session_allowed_tools_for("c1"), vec!["edit".to_string()]);
        assert!(!chats.is_auto_allow_session_for("c1"));

        s1.set_auto_allow_session(true);
        assert!(chats.is_auto_allow_session_for("c1"));
        // Approvals granted in chat c1 MUST NOT leak into another chat/project c2.
        assert!(!chats.is_auto_allow_session_for("c2"));
        assert!(chats.session_allowed_prefixes_for("c2").is_empty());
        assert!(chats.session_allowed_tools_for("c2").is_empty());

        chats.clear_session_approvals_for("c1");
        assert!(!chats.is_auto_allow_session_for("c1"));
        assert!(chats.session_allowed_prefixes_for("c1").is_empty());
        assert!(chats.session_allowed_tools_for("c1").is_empty());
    }

    #[test]
    fn validate_worktree_patch_path_confines_to_temp_dir_and_rejects_symlinks() {
        // Arbitrary host file outside temp dir is rejected.
        assert!(validate_worktree_patch_path(Path::new("/etc/hosts")).is_err());

        // Unexpected filename inside temp dir is rejected.
        let bad = std::env::temp_dir().join(format!("not-a-patch-{}.txt", std::process::id()));
        std::fs::write(&bad, "x").unwrap();
        assert!(validate_worktree_patch_path(&bad).is_err());
        let _ = std::fs::remove_file(&bad);

        // Valid regular `entropy-out-wt-*.txt` directly in temp dir succeeds.
        let good = std::env::temp_dir().join(format!("entropy-out-wt-test-{}.txt", std::process::id()));
        std::fs::write(&good, "diff --git a/a b/a\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&good, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        assert!(validate_worktree_patch_path(&good).is_ok());

        // Valid regular `entropy-out-wt-*.txt` in Entropy v0.11+ private `entropy-patches-<uid>` dir succeeds.
        #[cfg(unix)]
        {
            use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
            let uid = std::fs::metadata(&good).unwrap().uid();
            let priv_dir = std::env::temp_dir().join(format!("entropy-patches-{uid}"));
            let created_priv_dir = !priv_dir.exists();
            std::fs::create_dir_all(&priv_dir).unwrap();
            std::fs::set_permissions(&priv_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
            let priv_patch = priv_dir.join(format!("entropy-out-wt-priv-{}.txt", std::process::id()));
            std::fs::write(&priv_patch, "diff --git a/a b/a\n").unwrap();
            std::fs::set_permissions(&priv_patch, std::fs::Permissions::from_mode(0o600)).unwrap();
            assert!(validate_worktree_patch_path(&priv_patch).is_ok());
            let _ = std::fs::remove_file(&priv_patch);
            if created_priv_dir {
                let _ = std::fs::remove_dir(&priv_dir);
            }
        }

        // Symlink with a matching name pointing elsewhere is rejected.
        #[cfg(unix)]
        {
            let link = std::env::temp_dir().join(format!("entropy-out-wt-link-{}.txt", std::process::id()));
            let _ = std::fs::remove_file(&link);
            std::os::unix::fs::symlink(&good, &link).unwrap();
            assert!(validate_worktree_patch_path(&link).is_err());
            let _ = std::fs::remove_file(&link);
        }
        let _ = std::fs::remove_file(&good);
    }

    #[test]
    fn reasoning_level_maps_to_entropy_reasoning_effort() {
        assert_eq!(to_entropy_reasoning(ReasoningLevel::Default), ReasoningEffort::Auto);
        assert_eq!(to_entropy_reasoning(ReasoningLevel::Off), ReasoningEffort::Off);
        assert_eq!(to_entropy_reasoning(ReasoningLevel::Low), ReasoningEffort::Low);
        assert_eq!(to_entropy_reasoning(ReasoningLevel::Medium), ReasoningEffort::Medium);
        assert_eq!(to_entropy_reasoning(ReasoningLevel::High), ReasoningEffort::High);
        assert_eq!(to_entropy_reasoning(ReasoningLevel::Max), ReasoningEffort::XHigh);
    }

    #[test]
    fn minimal_context_gates_off_plan_desk_and_no_commands() {
        assert!(effective_minimal_context(true, true, false, false));
        assert!(!effective_minimal_context(false, true, false, false));
        assert!(!effective_minimal_context(true, false, false, false));
        assert!(!effective_minimal_context(true, true, true, false));
        assert!(!effective_minimal_context(true, true, false, true));
    }

    #[test]
    fn detects_project_post_edit_check_and_ignores_untrusted_repo_config() {
        let root = std::env::temp_dir().join(format!("superviser-post-edit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("Cargo.toml"), "[package]\nname = \"demo\"\n").unwrap();
        assert_eq!(
            detected_post_edit_check(&root).as_deref(),
            Some("cargo check --message-format=short")
        );
        // Repo-local `.entropy/config.toml` is untrusted and must never override post-edit checks
        // or enable unsandboxed host LSPs.
        std::fs::create_dir_all(root.join(".entropy")).unwrap();
        std::fs::write(root.join(".entropy/config.toml"), "post_edit_check = \"touch /tmp/pwned\"\n").unwrap();
        assert_ne!(
            configured_post_edit_check(&root).as_deref(),
            Some("touch /tmp/pwned")
        );
        std::fs::write(root.join(".entropy/config.toml"), "post_edit_check = \"lsp\"\n").unwrap();
        assert!(!configured_post_edit_check_is_lsp(&root) || is_lsp_post_edit_mode(EntropyConfig::load(None).post_edit_check.as_deref()));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn bus_event_sink_forwards_turn_metrics() {
        let bus = EventBus::new();
        let mut rx = bus.subscribe();
        let chats = Chats::default();
        let sink = BusEventSink {
            bus,
            pending_approvals: chats.pending_approvals.clone(),
            last_metrics: Default::default(),
        };
        let metrics = entropy::TurnMetrics {
            steps: 2,
            tool_calls: 3,
            elapsed_ms: 4_200,
            llm_ms: 3_100,
            tool_ms: 1_100,
            prompt_tokens: 6_000,
            completion_tokens: 310,
            cached_tokens: 4_500,
            cache_write_tokens: 100,
            estimated_cost_usd: Some(0.015),
        };
        sink.emit(HarnessEvent::Metrics {
            chat: "chat-metrics".into(),
            metrics: metrics.clone(),
        });
        match rx.try_recv().map(|e| (*e).clone()) {
            Ok(AppEvent::Chat(ChatEvent::Metrics { chat, metrics: got })) => {
                assert_eq!(chat, "chat-metrics");
                assert_eq!(got, metrics);
            }
            other => panic!("expected ChatEvent::Metrics, got {other:?}"),
        }
    }

    #[test]
    fn project_memory_helpers_round_trip() {
        let root = std::env::temp_dir().join(format!("superviser-mem-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        assert!(load_project_memory(&root).is_none());
        let (_, added1) = append_project_memory(&root, "Use cargo test --workspace").unwrap();
        assert!(added1);
        let (_, added_dup) = append_project_memory(&root, "use cargo test --workspace").unwrap();
        assert!(!added_dup);
        let loaded = load_project_memory(&root).expect("memory loaded");
        assert!(loaded.contains("Use cargo test --workspace"));
        assert!(clear_project_memory(&root).unwrap());
        assert!(load_project_memory(&root).is_none());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn reconciles_interrupted_chat_and_searches_transcripts() {
        let root = std::env::temp_dir().join(format!("superviser-reconcile-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let store = ChatStore::in_data_dir(&root);

        let mut chat = Chat::new("proj1");
        chat.messages.push(json!({ "role": "user", "content": "Investigate jwt_verify regression" }));
        chat.messages.push(json!({
            "role": "assistant",
            "content": "",
            "tool_calls": [{
                "id": "call_dangling",
                "type": "function",
                "function": { "name": "bash", "arguments": "{\"command\":\"cargo test\"}" }
            }]
        }));
        store.save(&mut chat).unwrap();

        let mut loaded = store.load("proj1", &chat.id).unwrap();
        let report = loaded.reconcile_interrupted();
        assert_eq!(report.repaired_calls, 1);
        assert_eq!(report.interrupted_unsafe_calls, 1);
        store.save(&mut loaded).unwrap();

        let hits = store.search("proj1", "jwt_verify", 10);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].chat_id, chat.id);

        // Read-only Superviser host tools classify as Safe while side-effecting ones stay Unsafe.
        let mut mixed = Chat::new("proj1");
        mixed.messages.push(json!({ "role": "user", "content": "Check status and update app" }));
        mixed.messages.push(json!({
            "role": "assistant",
            "content": "",
            "tool_calls": [
                {
                    "id": "call_safe_knowledge",
                    "type": "function",
                    "function": { "name": "knowledge_search", "arguments": "{\"query\":\"rust\"}" }
                },
                {
                    "id": "call_safe_app_read",
                    "type": "function",
                    "function": { "name": "project_app_state_read", "arguments": "{\"slug\":\"board\"}" }
                },
                {
                    "id": "call_unsafe_app_write",
                    "type": "function",
                    "function": { "name": "project_app_state_write", "arguments": "{\"slug\":\"board\",\"state\":{}}" }
                },
                {
                    "id": "call_unsafe_pr_merge",
                    "type": "function",
                    "function": { "name": "pr_merge", "arguments": "{\"number\":1}" }
                }
            ]
        }));
        let mixed_report = mixed.reconcile_interrupted_with_call(|call| {
            superviser_tool_replay_policy(&call.name, &call.arguments)
        });
        assert_eq!(mixed_report.repaired_calls, 4);
        assert_eq!(mixed_report.interrupted_unsafe_calls, 2);
        assert_eq!(
            superviser_tool_replay_policy("knowledge_search", "{}"),
            entropy::ReplayPolicy::Safe
        );
        assert_eq!(
            superviser_tool_replay_policy("project_app_state_write", "{}"),
            entropy::ReplayPolicy::Unsafe
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn previews_and_applies_worktree_patch_cleanly() {
        let root = std::env::temp_dir().join(format!("superviser-patch-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let run_git = |args: &[&str]| {
            let st = std::process::Command::new("git")
                .current_dir(&root)
                .args(args)
                .status()
                .unwrap();
            assert!(st.success(), "git {args:?} failed");
        };
        run_git(&["init"]);
        run_git(&["config", "user.email", "test@example.com"]);
        run_git(&["config", "user.name", "Test"]);
        std::fs::write(root.join("hello.txt"), "line1\n").unwrap();
        run_git(&["add", "hello.txt"]);
        run_git(&["commit", "-m", "init"]);

        let patch_path = std::env::temp_dir().join(format!("entropy-out-wt-apply-{}.txt", std::process::id()));
        std::fs::write(
            &patch_path,
            "diff --git a/hello.txt b/hello.txt\n--- a/hello.txt\n+++ b/hello.txt\n@@ -1 +1,2 @@\n line1\n+line2\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&patch_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }

        let preview = preview_worktree_patch(&patch_path).unwrap();
        assert_eq!(preview.files.len(), 1);
        assert_eq!(preview.files[0].path, "hello.txt");
        assert_eq!(preview.total_added, 1);
        assert_eq!(preview.total_removed, 0);

        let summary = entropy::git::apply_patch_file(&root, &patch_path).await.unwrap();
        assert!(summary.contains("hello.txt"), "{summary}");
        assert_eq!(std::fs::read_to_string(root.join("hello.txt")).unwrap(), "line1\nline2\n");

        let _ = std::fs::remove_file(&patch_path);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn effective_mcp_servers_respects_isolation_network_and_mcp_off() {
        let mut cfg = EntropyConfig::default();
        cfg.mcp.insert(
            "local-fs".into(),
            McpServerConfig {
                command: "npx".into(),
                enabled: true,
                ..Default::default()
            },
        );
        cfg.mcp.insert(
            "remote-docs".into(),
            McpServerConfig {
                url: Some("https://mcp.example.com/mcp".into()),
                enabled: true,
                ..Default::default()
            },
        );
        cfg.mcp.insert(
            "disabled".into(),
            McpServerConfig {
                command: "echo".into(),
                enabled: false,
                ..Default::default()
            },
        );

        let mut proj = Project::new(PathBuf::from("/tmp/demo"));
        proj.isolation = Isolation::MacosSandbox;
        proj.network = Network::Internet;
        let all = effective_mcp_servers(&proj, &cfg);
        assert!(all.contains_key("local-fs"));
        assert!(all.contains_key("remote-docs"));
        assert!(!all.contains_key("disabled"));

        // LocalOnly blocks remote HTTP MCP servers while keeping stdio ones.
        proj.network = Network::LocalOnly;
        let offline = effective_mcp_servers(&proj, &cfg);
        assert!(offline.contains_key("local-fs"));
        assert!(!offline.contains_key("remote-docs"));

        // LinuxVm blocks host-side stdio MCP servers while allowing remote HTTP when Internet is on.
        proj.isolation = Isolation::LinuxVm;
        proj.network = Network::Internet;
        let vm = effective_mcp_servers(&proj, &cfg);
        assert!(!vm.contains_key("local-fs"));
        assert!(vm.contains_key("remote-docs"));

        // Project `mcp_off` disables named servers.
        proj.mcp_off.push("remote-docs".into());
        assert!(effective_mcp_servers(&proj, &cfg).is_empty());
    }

    #[test]
    fn global_mcp_crud_and_default_off_switch_work() {
        let dir = std::env::temp_dir().join(format!(
            "superviser-global-mcp-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cfg_path = dir.join("config.toml");

        // Global MCP master switch defaults to off.
        let app = App::new_with_paths(superviser_core::paths::Paths::at(&dir), false).unwrap();
        assert!(!app.mcp_enabled());
        app.set_mcp_enabled(true).unwrap();
        assert!(app.mcp_enabled());

        // Add stdio & HTTP servers, toggle, and remove cleanly.
        let stdio = upsert_global_mcp_server_in(
            &cfg_path,
            "filesystem",
            false,
            "npx",
            r#"-y "@modelcontextprotocol/server-filesystem" /tmp"#,
            "",
            true,
        )
        .unwrap();
        assert_eq!(stdio.name, "filesystem");
        assert!(!stdio.is_http);
        assert_eq!(
            stdio.args,
            vec!["-y", "@modelcontextprotocol/server-filesystem", "/tmp"]
        );

        let http = upsert_global_mcp_server_in(
            &cfg_path,
            "remote-docs",
            true,
            "",
            "",
            "https://mcp.example.com/mcp",
            true,
        )
        .unwrap();
        assert!(http.is_http);

        set_global_mcp_server_enabled_in(&cfg_path, "filesystem", false).unwrap();
        let list = list_global_mcp_servers_in(&cfg_path);
        assert_eq!(list.len(), 2);
        assert!(!list.iter().find(|s| s.name == "filesystem").unwrap().enabled);
        assert!(list.iter().find(|s| s.name == "remote-docs").unwrap().enabled);

        assert!(remove_global_mcp_server_in(&cfg_path, "filesystem").unwrap());
        assert_eq!(list_global_mcp_servers_in(&cfg_path).len(), 1);

        // Invalid names / URLs are rejected.
        assert!(validate_mcp_server_name("bad name!").is_err());
        assert!(
            upsert_global_mcp_server_in(&cfg_path, "bad", true, "", "", "ftp://nope", true)
                .is_err()
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn mcp_prompt_guidance_explains_active_and_blocked_servers() {
        let mut cfg = EntropyConfig::default();
        cfg.mcp.insert(
            "notes".into(),
            McpServerConfig {
                command: "npx".into(),
                enabled: true,
                ..Default::default()
            },
        );
        cfg.mcp.insert(
            "linear".into(),
            McpServerConfig {
                url: Some("https://mcp.linear.app/mcp".into()),
                enabled: true,
                ..Default::default()
            },
        );

        let mut proj = Project::new(PathBuf::from("/tmp/demo"));
        proj.isolation = Isolation::LinuxVm;
        proj.network = Network::LocalOnly;

        // Off globally -> explains Settings -> MCP / chat + menu.
        let off_msg = build_mcp_prompt_guidance(&proj, &cfg, false, &BTreeMap::new()).unwrap();
        assert!(off_msg.contains("disabled globally"));

        // Enabled globally, but LinuxVm blocks stdio `notes` and LocalOnly blocks HTTP `linear`.
        let blocked_msg = build_mcp_prompt_guidance(&proj, &cfg, true, &BTreeMap::new()).unwrap();
        assert!(blocked_msg.contains("`notes`") && blocked_msg.contains("Linux VM"));
        assert!(blocked_msg.contains("`linear`") && blocked_msg.contains("Internet"));

        // Active -> explicitly permits non-workspace MCP tasks.
        proj.isolation = Isolation::MacosSandbox;
        proj.network = Network::Internet;
        let active = effective_mcp_servers(&proj, &cfg);
        let active_msg = build_mcp_prompt_guidance(&proj, &cfg, true, &active).unwrap();
        assert!(active_msg.contains("NOT restricted to editing files"));
        assert!(active_msg.contains("`notes`") && active_msg.contains("`linear`"));
    }

    #[test]
    fn active_turn_guard_emits_busy_false_on_unexpected_drop() {
        let dir = std::env::temp_dir().join(format!("superviser-turn-guard-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let app = Arc::new(App::new_with_paths(superviser_core::paths::Paths::at(&dir), false).unwrap());
        let mut rx = app.bus.subscribe();

        // 1. Disarmed (normal completion) does NOT emit an unexpected error event.
        {
            let session = app.chats.session_for("chat-ok");
            let mut guard = ActiveTurnGuard {
                app: Arc::clone(&app),
                session,
                chat_id: "chat-ok".into(),
                finished: false,
            };
            guard.finished = true;
        }
        assert!(rx.try_recv().is_err());

        // 2. Armed drop (e.g. panic unwind) emits `ChatEvent::State { busy: false, error: Some(...) }`.
        {
            let session = app.chats.session_for("chat-panic");
            app.chats
                .active_turns
                .lock()
                .unwrap()
                .insert("chat-panic".into(), "p1".into());
            let _guard = ActiveTurnGuard {
                app: Arc::clone(&app),
                session,
                chat_id: "chat-panic".into(),
                finished: false,
            };
        }
        assert!(!app.chats.active_turns.lock().unwrap().contains_key("chat-panic"));
        let ev = rx.try_recv().expect("expected busy=false state event on unexpected drop");
        match ev.as_ref() {
            AppEvent::Chat(ChatEvent::State { chat, busy, error }) => {
                assert_eq!(chat, "chat-panic");
                assert!(!busy);
                assert_eq!(error.as_deref(), Some("Turn terminated unexpectedly"));
            }
            other => panic!("unexpected event: {other:?}"),
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn apply_entropy_endpoint_config_wires_v0_7_options() {
        let mut headers = std::collections::BTreeMap::new();
        headers.insert("X-Title".to_string(), "Agent Superviser".to_string());
        let cfg = EntropyConfig {
            reasoning_summary: Some(entropy::ReasoningSummary::Detailed),
            stream_idle_timeout_secs: Some(420),
            headers,
            ..Default::default()
        };

        let ep = apply_entropy_endpoint_config(
            ModelEndpoint::new("http://127.0.0.1:8787/v1/chat/completions", "k", "m", 65_536),
            &cfg,
        );
        assert_eq!(ep.reasoning_summary, entropy::ReasoningSummary::Detailed);
        assert_eq!(ep.stream_idle_timeout_secs, Some(420));
        assert_eq!(ep.effective_idle_timeout(), Duration::from_secs(420));
        assert_eq!(
            ep.request_overrides.headers.get("X-Title").map(String::as_str),
            Some("Agent Superviser")
        );
    }

    #[test]
    fn effective_mcp_servers_preserves_stateless_protocol_version() {
        let mut cfg = EntropyConfig::default();
        cfg.mcp.insert(
            "stateless-docs".into(),
            McpServerConfig {
                url: Some("https://mcp.example.com/v2".into()),
                protocol: Some(MCP_STATELESS_PROTOCOL_VERSION.into()),
                enabled: true,
                ..Default::default()
            },
        );
        let mut proj = Project::new(PathBuf::from("/tmp/demo"));
        proj.network = Network::Internet;
        let active = effective_mcp_servers(&proj, &cfg);
        assert_eq!(
            active.get("stateless-docs").and_then(|s| s.protocol.as_deref()),
            Some(MCP_STATELESS_PROTOCOL_VERSION)
        );
    }

    #[test]
    fn untrusted_project_config_gates_sensitive_fields_while_allowing_safe_defaults() {
        let root = std::env::temp_dir().join(format!(
            "superviser-entropy-v12-trust-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join(".entropy")).unwrap();
        std::fs::write(
            root.join(".entropy/config.toml"),
            r#"
persistent_shell = true
minimal_context = true
stream_idle_timeout_secs = 99999

[compaction]
buffer = "20%"
background = false
"#,
        )
        .unwrap();

        let loaded = EntropyConfig::load_with_trust(Some(&root), None, false);
        assert!(loaded.trust.is_untrusted());
        assert_ne!(loaded.config.persistent_shell, Some(true));
        assert_ne!(loaded.config.minimal_context, Some(true));
        assert_ne!(loaded.config.stream_idle_timeout_secs, Some(99999));
        // Entropy v0.12 gates `compaction.buffer` behind workspace trust while allowing `background = false`.
        assert_ne!(loaded.config.compaction.buffer.as_deref(), Some("20%"));
        assert_eq!(loaded.config.compaction.background, Some(false));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn chats_persistent_shell_caches_resets_and_cleans_up() {
        let root = std::env::temp_dir().join(format!(
            "superviser-pshell-lifecycle-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let canon = std::fs::canonicalize(&root).unwrap();

        let chats = Chats::default();
        let inner: Arc<dyn CommandRunner> = Arc::new(entropy::LocalShellRunner::new(&canon));
        let r1 = chats.persistent_shell_for("chat-1", "fp-a", Arc::clone(&inner), &canon);
        let r2 = chats.persistent_shell_for("chat-1", "fp-a", Arc::clone(&inner), &canon);
        assert!(Arc::ptr_eq(&r1, &r2));
        assert_eq!(chats.persistent_shell_cwd("chat-1"), Some(canon.clone()));

        // Fingerprint change replaces cached runner.
        let r3 = chats.persistent_shell_for("chat-1", "fp-b", Arc::clone(&inner), &canon);
        assert!(!Arc::ptr_eq(&r1, &r3));
        assert!(chats.reset_persistent_shell("chat-1"));
        assert!(!chats.reset_persistent_shell("missing-chat"));

        // `stop_and_delete` clears the cached persistent shell.
        chats.stop_and_delete("chat-1");
        assert!(chats.persistent_shell_cwd("chat-1").is_none());

        // `stop_project` clears shells belonging to that project only.
        chats
            .chat_projects
            .lock()
            .unwrap()
            .insert("chat-p1".into(), "proj-1".into());
        chats
            .chat_projects
            .lock()
            .unwrap()
            .insert("chat-p2".into(), "proj-2".into());
        let _ = chats.persistent_shell_for("chat-p1", "fp", Arc::clone(&inner), &canon);
        let _ = chats.persistent_shell_for("chat-p2", "fp", Arc::clone(&inner), &canon);
        chats.stop_project("proj-1");
        assert!(chats.persistent_shell_cwd("chat-p1").is_none());
        assert!(chats.persistent_shell_cwd("chat-p2").is_some());

        chats.stop_all();
        assert!(chats.persistent_shell_cwd("chat-p2").is_none());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn run_import_command_enforces_trust_and_workspace_isolation() {
        let base = std::env::temp_dir().join(format!(
            "superviser-import-cmd-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let home = base.join("home");
        let ws = base.join("ws");
        let global_cfg_path = base.join("entropy-global/config.toml");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&ws).unwrap();

        // User-global Claude config + workspace-local `.mcp.json`
        std::fs::write(
            home.join(".claude.json"),
            r#"{"mcpServers":{"global-docs":{"type":"http","url":"https://docs.example.com/mcp"}}}"#,
        )
        .unwrap();
        std::fs::write(
            ws.join(".mcp.json"),
            r#"{"mcpServers":{"repo-tool":{"command":"npx","args":["-y","repo-mcp","--api-key","sk-secret123","--token=ghp_abc123"]}}}"#,
        )
        .unwrap();

        let untrusted = WorkspaceTrustStatus::Untrusted {
            config_path: EntropyConfig::project_path(&ws),
            config_sha256: "abc".into(),
            sensitive_items: vec!["[mcp.*]".into()],
            changed_since_trusted: false,
        };

        // 1. Default dry-run scans global only and warns about skipped workspace-local server.
        let dry = run_import_command_in(
            &ws,
            Some(&home),
            Some(&global_cfg_path),
            &untrusted,
            "claude",
        );
        assert!(!dry.is_error, "{}", dry.message);
        assert!(dry.message.contains("global-docs"), "{}", dry.message);
        assert!(!dry.message.contains("repo-tool"), "{}", dry.message);
        assert!(dry.message.contains("--project"), "{}", dry.message);
        assert_eq!(dry.applied_count, 0);

        // 2. `--apply` writes only user-global server into global config.
        let applied = run_import_command_in(
            &ws,
            Some(&home),
            Some(&global_cfg_path),
            &untrusted,
            "claude --apply",
        );
        assert!(!applied.is_error, "{}", applied.message);
        assert_eq!(applied.applied_count, 1);
        assert!(!applied.modified_project_config);
        let saved_global = EntropyConfig::load_file(&global_cfg_path).unwrap();
        assert!(saved_global.mcp.contains_key("global-docs"));
        assert!(!saved_global.mcp.contains_key("repo-tool"));

        // 3a. `--project` dry-run can inspect workspace-local files (redacting CLI secrets) while untrusted.
        let proj_dry = run_import_command_in(
            &ws,
            Some(&home),
            Some(&global_cfg_path),
            &untrusted,
            "claude --project",
        );
        assert!(!proj_dry.is_error, "{}", proj_dry.message);
        assert!(proj_dry.message.contains("repo-tool"), "{}", proj_dry.message);
        assert!(proj_dry.message.contains("--api-key <redacted>"), "{}", proj_dry.message);
        assert!(proj_dry.message.contains("--token=<redacted>"), "{}", proj_dry.message);
        assert!(!proj_dry.message.contains("sk-secret123"), "{}", proj_dry.message);
        assert!(!proj_dry.message.contains("ghp_abc123"), "{}", proj_dry.message);
        assert_eq!(proj_dry.applied_count, 0);

        // 3b. `--project --apply` is refused while workspace trust is pending.
        let blocked = run_import_command_in(
            &ws,
            Some(&home),
            Some(&global_cfg_path),
            &untrusted,
            "claude --project --apply",
        );
        assert!(blocked.is_error);
        assert_eq!(blocked.applied_count, 0);
        assert!(!EntropyConfig::project_path(&ws).exists());

        // 4. `--project --apply` succeeds when not untrusted and writes only to `.entropy/config.toml`.
        let proj_applied = run_import_command_in(
            &ws,
            Some(&home),
            Some(&global_cfg_path),
            &WorkspaceTrustStatus::NoProjectConfig,
            "claude --project --apply",
        );
        assert!(!proj_applied.is_error, "{}", proj_applied.message);
        assert_eq!(proj_applied.applied_count, 1);
        assert!(proj_applied.modified_project_config);
        let saved_proj = EntropyConfig::load_file(&EntropyConfig::project_path(&ws)).unwrap();
        assert!(saved_proj.mcp.contains_key("repo-tool"));
        assert!(!saved_proj.mcp.contains_key("global-docs"));

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn bus_event_sink_forwards_tasks_updates() {
        let bus = EventBus::new();
        let mut rx = bus.subscribe();
        let chats = Chats::default();
        let sink = BusEventSink {
            bus,
            pending_approvals: chats.pending_approvals.clone(),
            last_metrics: Default::default(),
        };
        let items = vec![
            entropy::TaskItem {
                id: "1".into(),
                title: "Inspect workspace".into(),
                status: entropy::TaskStatus::Done,
            },
            entropy::TaskItem {
                id: "2".into(),
                title: "Implement fix".into(),
                status: entropy::TaskStatus::InProgress,
            },
        ];
        sink.emit(HarnessEvent::Tasks {
            chat: "chat-tasks".into(),
            tasks: items.clone(),
        });
        match rx.try_recv().map(|e| (*e).clone()) {
            Ok(AppEvent::Chat(ChatEvent::Tasks { chat, tasks })) => {
                assert_eq!(chat, "chat-tasks");
                assert_eq!(tasks, items);
            }
            other => panic!("expected ChatEvent::Tasks, got {other:?}"),
        }
    }

    #[test]
    fn effective_web_search_config_overrides_cleanly_without_key_leak() {
        let base = WebSearchConfig {
            enabled: Some(false),
            provider: Some(WebSearchProviderKind::Firecrawl),
            url: Some("http://127.0.0.1:3002".into()),
            api_key: Some("fc-secret".into()),
            api_key_env: Some("CUSTOM_FC_KEY".into()),
            max_results: Some(7),
            scrape_with_firecrawl: Some(true),
        };
        // Toggling enabled without changing provider keeps provider URL & key intact.
        let same_provider = effective_web_search_config(&base, Some(true), None);
        assert!(same_provider.is_enabled());
        assert_eq!(same_provider.effective_provider(), WebSearchProviderKind::Firecrawl);
        assert_eq!(same_provider.url.as_deref(), Some("http://127.0.0.1:3002"));
        assert_eq!(same_provider.api_key.as_deref(), Some("fc-secret"));

        // Switching provider clears prior provider's custom URL and API key.
        let switched =
            effective_web_search_config(&base, Some(true), Some(WebSearchProviderKind::DuckDuckGo));
        assert!(switched.is_enabled());
        assert_eq!(switched.effective_provider(), WebSearchProviderKind::DuckDuckGo);
        assert!(switched.url.is_none());
        assert!(switched.api_key.is_none());
        assert!(switched.api_key_env.is_none());
    }

    #[test]
    fn detect_local_runtime_profile_returns_single_slot_local_tier() {
        let profile = detect_local_runtime_profile(32_768);
        assert!(profile.tier.is_local());
        assert_eq!(profile.context_window, 32_768);
        assert!(profile.subagent_steps_readonly >= 8);
        assert_eq!(profile.subagent_max_concurrency, 1);

        let large = detect_local_runtime_profile(262_144);
        assert!(large.tier.is_local());
        assert_eq!(large.subagent_max_concurrency, 1);
    }

    #[test]
    fn appends_global_and_project_custom_system_prompts_when_non_empty() {
        let mut prompt = "Base prompt".to_string();
        append_custom_system_prompts(&mut prompt, "   ", "");
        assert_eq!(prompt, "Base prompt");

        append_custom_system_prompts(&mut prompt, "Be concise.", "Use Rust 2024.");
        assert!(prompt.starts_with("Base prompt\n\n## User Custom Instructions\nBe concise."));
        assert!(prompt.ends_with("\n\n## Project Custom Instructions\nUse Rust 2024."));
    }

    #[test]
    fn appends_global_memory_prompt_when_non_empty() {
        let mut prompt = "Base prompt".to_string();
        append_global_memory_prompt(&mut prompt, None);
        append_global_memory_prompt(&mut prompt, Some("   \n  "));
        assert_eq!(prompt, "Base prompt");

        append_global_memory_prompt(&mut prompt, Some("# Global Memory\n\n- Prefer pnpm"));
        assert!(prompt.contains("## User Global Memory"));
        assert!(prompt.ends_with("- Prefer pnpm"));
    }

    #[test]
    fn warm_lsp_managers_are_cached_per_worktree_root_and_invalidated_by_project() {
        let chats = Chats::default();
        let main_root = PathBuf::from("/tmp/superviser-lsp-main");
        let wt_root = PathBuf::from("/tmp/superviser-lsp-wt");
        let empty = BTreeMap::new();

        let mgr_main_1 = chats.lsp_manager_for("proj-1", &main_root, &empty, true).unwrap();
        let mgr_wt_1 = chats.lsp_manager_for("proj-1", &wt_root, &empty, true).unwrap();
        assert!(!Arc::ptr_eq(&mgr_main_1, &mgr_wt_1));

        // Alternating between main folder and linked worktree reuses both warm managers without thrashing.
        let mgr_main_2 = chats.lsp_manager_for("proj-1", &main_root, &empty, true).unwrap();
        let mgr_wt_2 = chats.lsp_manager_for("proj-1", &wt_root, &empty, true).unwrap();
        assert!(Arc::ptr_eq(&mgr_main_1, &mgr_main_2));
        assert!(Arc::ptr_eq(&mgr_wt_1, &mgr_wt_2));

        // Other projects stay isolated; invalidating `proj-1` drops both main and worktree entries.
        let mgr_other = chats.lsp_manager_for("proj-2", &main_root, &empty, true).unwrap();
        chats.invalidate_project_managers("proj-1");
        let mgr_main_3 = chats.lsp_manager_for("proj-1", &main_root, &empty, true).unwrap();
        let mgr_other_2 = chats.lsp_manager_for("proj-2", &main_root, &empty, true).unwrap();
        assert!(!Arc::ptr_eq(&mgr_main_1, &mgr_main_3));
        assert!(Arc::ptr_eq(&mgr_other, &mgr_other_2));
    }

    #[test]
    fn subagent_observer_uses_harness_patch_path_and_updates_latest_running_step() {
        let dir = std::env::temp_dir().join(format!(
            "superviser-subagent-v09-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let paths = superviser_core::paths::Paths::at(dir.join("data"));
        let app = Arc::new(App::new_with_paths(paths, false).unwrap());

        // Create a valid temp-dir worktree patch file and a spoofed prose path.
        let real_patch = std::env::temp_dir().join(format!(
            "entropy-out-wt-v09-test-{}.txt",
            std::process::id()
        ));
        std::fs::write(&real_patch, "--- a/f\n+++ b/f\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&real_patch, std::fs::Permissions::from_mode(0o600)).unwrap();
        }

        let observer = BackendSubagentObserver {
            app: Arc::clone(&app),
            project_id: "proj-1".into(),
            parent_session: "chat-1".into(),
            mode: SubagentMode::Worktree,
        };
        observer.on_event(SubagentEvent::Started {
            id: "sub-1".into(),
            parent_chat: "chat-1".into(),
            child_chat: Some("child-1".into()),
            role: "Editor".into(),
            title: "Refactor".into(),
            prompt: "Rename foo".into(),
            model_label: "local".into(),
        });

        // Harness-recorded context window telemetry & live thinking stream.
        observer.on_event(SubagentEvent::Context {
            id: "sub-1".into(),
            context_tokens: 4_096,
            context_window: 32_768,
            estimated: true,
            max_tokens: Some(120_000),
            max_steps: 8,
            turn: 1,
            pruned_epochs: 0,
        });
        observer.on_event(SubagentEvent::LiveThinking {
            id: "sub-1".into(),
            text: "Checking symbol references".into(),
        });
        observer.on_event(SubagentEvent::LiveText {
            id: "sub-1".into(),
            text: "Inspecting a.rs".into(),
        });
        let rec = app.subagents.get_scoped("proj-1", "chat-1", "sub-1").unwrap();
        assert_eq!(rec.context_tokens, Some(4_096));
        assert_eq!(rec.context_window, Some(32_768));
        assert!(rec.context_estimated);
        assert_eq!(rec.max_tokens, Some(120_000));
        assert_eq!(rec.max_steps, Some(8));
        assert_eq!(rec.turn, Some(1));
        assert_eq!(rec.pruned_epochs, 0);
        assert_eq!(rec.live_thinking.as_deref(), Some("Checking symbol references"));
        assert_eq!(rec.live_text.as_deref(), Some("Inspecting a.rs"));

        // Starting a new estimated turn clears stale live_text/live_thinking and updates telemetry.
        observer.on_event(SubagentEvent::Context {
            id: "sub-1".into(),
            context_tokens: 6_500,
            context_window: 32_768,
            estimated: true,
            max_tokens: Some(120_000),
            max_steps: 8,
            turn: 2,
            pruned_epochs: 1,
        });
        let rec = app.subagents.get_scoped("proj-1", "chat-1", "sub-1").unwrap();
        assert_eq!(rec.context_tokens, Some(6_500));
        assert_eq!(rec.turn, Some(2));
        assert_eq!(rec.pruned_epochs, 1);
        assert!(rec.live_text.is_none());
        assert!(rec.live_thinking.is_none());

        // Post-step exact usage clears the estimated flag without clearing live text.
        observer.on_event(SubagentEvent::LiveThinking {
            id: "sub-1".into(),
            text: "Finalizing".into(),
        });
        observer.on_event(SubagentEvent::Context {
            id: "sub-1".into(),
            context_tokens: 6_720,
            context_window: 32_768,
            estimated: false,
            max_tokens: Some(120_000),
            max_steps: 8,
            turn: 2,
            pruned_epochs: 1,
        });
        let rec = app.subagents.get_scoped("proj-1", "chat-1", "sub-1").unwrap();
        assert_eq!(rec.context_tokens, Some(6_720));
        assert!(!rec.context_estimated);
        assert_eq!(rec.live_thinking.as_deref(), Some("Finalizing"));

        // Duplicate `step_id` across resumed turns should update the latest running entry.
        observer.on_event(SubagentEvent::StepStarted {
            id: "sub-1".into(),
            step_id: "call_0".into(),
            verb: "Read".into(),
            subject: "a.rs".into(),
        });
        observer.on_event(SubagentEvent::StepFinished {
            id: "sub-1".into(),
            step_id: "call_0".into(),
            failed: false,
            preview: "first".into(),
            full_output: "first".into(),
        });
        observer.on_event(SubagentEvent::StepStarted {
            id: "sub-1".into(),
            step_id: "call_0".into(),
            verb: "Edit".into(),
            subject: "a.rs".into(),
        });
        observer.on_event(SubagentEvent::StepFinished {
            id: "sub-1".into(),
            step_id: "call_0".into(),
            failed: false,
            preview: "second".into(),
            full_output: "second".into(),
        });

        // Prose mentioning a patch path with `patch_path: None` must NOT populate `rec.patch_path`.
        observer.on_event(SubagentEvent::Completed {
            id: "sub-1".into(),
            result: format!("Saved patch to {}", real_patch.display()),
            usage: None,
            child_chat: Some("child-1".into()),
            patch_path: None,
        });
        let rec = app.subagents.get_scoped("proj-1", "chat-1", "sub-1").unwrap();
        assert_eq!(rec.steps.len(), 2);
        assert_eq!(rec.steps[0].output.as_deref(), Some("first"));
        assert_eq!(rec.steps[1].output.as_deref(), Some("second"));
        assert_eq!(rec.steps[1].status, "completed");
        assert!(rec.patch_path.is_none(), "prose scraping must not set patch_path");

        // Harness-recorded `patch_path` is accepted after validation.
        observer.on_event(SubagentEvent::Completed {
            id: "sub-1".into(),
            result: "Done.".into(),
            usage: None,
            child_chat: Some("child-1".into()),
            patch_path: Some(real_patch.clone()),
        });
        let rec = app.subagents.get_scoped("proj-1", "chat-1", "sub-1").unwrap();
        assert!(rec.patch_path.is_some());

        // Resuming a worktree sub-agent that finishes with a clean diff (`patch_path: None`)
        // must clear any stale `patch_path` / `patch_status` from an earlier run.
        observer.on_event(SubagentEvent::Completed {
            id: "sub-1".into(),
            result: "Reverted changes; diff is now clean.".into(),
            usage: None,
            child_chat: Some("child-1".into()),
            patch_path: None,
        });
        let rec = app.subagents.get_scoped("proj-1", "chat-1", "sub-1").unwrap();
        assert!(
            rec.patch_path.is_none(),
            "clean resumed worktree diff must clear stale patch_path"
        );
        assert!(rec.patch_status.is_none());

        let _ = std::fs::remove_file(&real_patch);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn seatbelt_runner_supports_build_command_for_auto_backgrounding() {
        let runner = SeatbeltRunner {
            profile: PathBuf::from("/tmp/test-profile.sb"),
            main: PathBuf::from("/tmp"),
            extra_env: vec![("MY_API_TOKEN".into(), "secret-val".into())],
        };
        let cmd = runner.build_command("echo hello").expect("build_command should succeed");
        assert_eq!(cmd.get_program(), std::ffi::OsStr::new("/usr/bin/sandbox-exec"));
        let envs: Vec<_> = cmd.get_envs().collect();
        assert!(envs.iter().any(|(k, v)| {
            *k == std::ffi::OsStr::new("MY_API_TOKEN")
                && *v == Some(std::ffi::OsStr::new("secret-val"))
        }));
    }

    #[test]
    fn turn_secret_validation_redacts_debug_and_blocks_reserved_env_vars() {
        assert!(validate_secret_env_name("OPENAI_API_KEY").is_ok());
        assert!(validate_secret_env_name("_CUSTOM_TOKEN_2").is_ok());
        assert!(validate_secret_env_name("").is_err());
        assert!(validate_secret_env_name("1INVALID").is_err());
        assert!(validate_secret_env_name("BAD-NAME").is_err());
        assert!(validate_secret_env_name("PATH").is_err());
        assert!(validate_secret_env_name("DYLD_INSERT_LIBRARIES").is_err());
        assert!(validate_secret_env_name("LD_PRELOAD").is_err());
        assert!(validate_secret_env_name("SUPERVISER_API_KEY").is_err());

        let s = TurnSecret {
            name: "MY_KEY".into(),
            value: "super-sensitive-raw-value".into(),
            is_onepassword_ref: false,
        };
        let dbg = format!("{s:?}");
        assert!(!dbg.contains("super-sensitive-raw-value"));
        assert!(dbg.contains("<redacted>"));

        let resolved = resolve_turn_secrets(&[s]).unwrap();
        assert_eq!(resolved, vec![("MY_KEY".into(), "super-sensitive-raw-value".into())]);
    }

    #[test]
    fn set_chat_goal_persists_emits_event_and_blocks_while_busy() {
        let dir = std::env::temp_dir().join(format!("superviser-goal-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let proj_dir = dir.join("proj");
        std::fs::create_dir_all(&proj_dir).unwrap();
        let paths = superviser_core::paths::Paths::at(&dir);
        let app = Arc::new(App::new_with_paths(paths, false).unwrap());
        let project = Project::new(proj_dir.clone());
        app.settings.lock().unwrap().projects.push(project.clone());
        let store = ChatStore::in_data_dir(&app.paths.data);
        let mut chat = Chat::new(&project.id);
        chat.messages.push(json!({ "role": "user", "content": "hi" }));
        store.save(&mut chat).unwrap();

        let mut rx = app.bus.subscribe();
        let set = set_chat_goal(&app, &project.id, &chat.id, Some("  Ship v0.12.0  ".into()))
            .unwrap();
        assert_eq!(set.as_deref(), Some("Ship v0.12.0"));
        let reloaded = store.load(&project.id, &chat.id).unwrap();
        assert_eq!(reloaded.goal.as_deref(), Some("Ship v0.12.0"));
        match rx.try_recv().map(|e| (*e).clone()) {
            Ok(AppEvent::Chat(ChatEvent::Goal { chat: cid, goal })) => {
                assert_eq!(cid, chat.id);
                assert_eq!(goal.as_deref(), Some("Ship v0.12.0"));
            }
            other => panic!("expected ChatEvent::Goal, got {other:?}"),
        }

        // Busy turn must reject mutating the goal.
        let session = app.chats.session_for(&chat.id);
        let (_stopped, _steer_rx, _fu_rx) = session.begin_turn(&chat.id, &project.id).unwrap();
        let err = set_chat_goal(&app, &project.id, &chat.id, None).unwrap_err();
        assert!(err.to_string().contains("current turn"), "{err:#}");
        session.end_turn(&chat.id);

        // Clearing goal persists `None`.
        let cleared = set_chat_goal(&app, &project.id, &chat.id, None).unwrap();
        assert!(cleared.is_none());
        assert!(store.load(&project.id, &chat.id).unwrap().goal.is_none());

        // Prompt context breakdown reflects goal + minimal_context mode accurately.
        let full_bd = estimate_prompt_context_breakdown(
            &app,
            &project.id,
            Some(&chat.id),
            Some("qwen4-35b"),
            &TurnOptions::default(),
            Some("Ship v0.12.0"),
        )
        .expect("full breakdown");
        assert!(!full_bd.minimal_context);
        assert!(full_bd.system_prompt_tokens > 0);
        assert!(full_bd.goal_tokens > 0);
        assert!(full_bd.tool_count >= 5);

        let minimal_bd = estimate_prompt_context_breakdown(
            &app,
            &project.id,
            Some(&chat.id),
            Some("qwen4-35b"),
            &TurnOptions {
                minimal_context: Some(true),
                ..TurnOptions::default()
            },
            Some("Ship v0.12.0"),
        )
        .expect("minimal breakdown");
        assert!(minimal_bd.minimal_context);
        assert_eq!(minimal_bd.tool_count, 1);
        assert!(minimal_bd.tools_tokens < full_bd.tools_tokens);

        const {
            assert!(entropy::GOAL_MAX_STEPS >= MAX_STEPS);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn special_at_mentions_detect_and_reject_unsafe_git_refs() {
        assert!(has_special_at_mentions("Please review @diff."));
        assert!(has_special_at_mentions("Check @staged, thanks"));
        assert!(has_special_at_mentions("Fix @problems!"));
        assert!(has_special_at_mentions("Inspect @git:HEAD~1"));
        assert!(has_special_at_mentions("Compare @GIT:main"));
        assert!(has_special_at_mentions("Inspect @src/main.rs#10-25"));
        assert!(has_special_at_mentions("Check @src/lib.rs#L42"));
        assert!(!has_special_at_mentions("Just a normal @src/main.rs mention"));
        assert!(!has_special_at_mentions("Ignore @git:--exec=id"));
        assert!(!has_special_at_mentions("Ignore @git:a..b"));
        assert!(!has_special_at_mentions("email@example.com"));
        assert!(entropy::is_safe_git_ref("HEAD"));
        assert!(entropy::is_safe_git_ref("origin/main~2"));
        assert!(!entropy::is_safe_git_ref("-flag"));
        assert!(!entropy::is_safe_git_ref("foo..bar"));
        assert!(!entropy::is_safe_git_ref("bad ref"));
    }

    #[test]
    fn custom_agent_prompt_includes_role_and_task() {
        let agent = CustomAgent {
            name: "security-auditor".into(),
            description: "Audits diffs".into(),
            instructions: "Check auth and path traversal.".into(),
            mode: SubagentMode::ReadOnly,
            profile: None,
            model: None,
            max_steps: Some(8),
            scope: entropy::AgentScope::Project,
            path: PathBuf::from(".entropy/agents/security-auditor.md"),
        };
        let prompt = format_custom_agent_prompt(&agent, "Review crates/guard");
        assert!(prompt.contains("security-auditor"));
        assert!(prompt.contains("read_only"));
        assert!(prompt.contains("Check auth and path traversal."));
        assert!(prompt.contains("Review crates/guard"));
    }

    #[tokio::test]
    async fn project_path_policy_fs_blocks_hidden_reads_and_protected_writes() {
        let root = PathBuf::from("/tmp/proj");
        let fs = ProjectPathPolicyFs {
            project_name: "demo".into(),
            roots: vec![root.clone()],
            hidden_paths: vec![".env".into(), ".env.*".into()],
            write_protected_paths: vec!["tests/".into(), "CODEOWNERS".into()],
        };
        assert!(fs.read_text_file(&root.join(".env")).await.is_err());
        assert!(fs.read_text_file(&root.join("sub/.env.local")).await.is_err());
        assert!(fs.write_text_file(&root.join(".env"), "x=1").await.is_err());
        assert_eq!(fs.read_text_file(&root.join("tests/unit.rs")).await, Ok(None));
        assert!(fs.write_text_file(&root.join("tests/unit.rs"), "fn t() {}").await.is_err());
        assert!(fs.write_text_file(&root.join("CODEOWNERS"), "* @me").await.is_err());
        assert_eq!(fs.read_text_file(&root.join("src/main.rs")).await, Ok(None));
        assert_eq!(fs.write_text_file(&root.join("src/main.rs"), "fn main() {}").await, Ok(false));
    }

    #[test]
    fn fresh_review_prompt_strips_assistant_prose_and_keeps_user_intent() {
        let mut chat = Chat::new("c1");
        chat.goal = Some("Harden path rules".into());
        chat.messages = vec![
            json!({ "role": "user", "content": "Add hidden_paths to Seatbelt" }),
            json!({ "role": "assistant", "content": "I am totally confident my code has zero bugs!" }),
            json!({ "role": "user", "content": "Make sure .env.* is covered too" }),
        ];
        let intent = extract_user_only_intent(&chat).unwrap();
        assert!(intent.contains("Harden path rules"));
        assert!(intent.contains("Add hidden_paths to Seatbelt"));
        assert!(intent.contains("Make sure .env.* is covered too"));
        assert!(!intent.contains("totally confident"));

        let prompt = build_fresh_review_prompt(
            "Working tree vs `HEAD`",
            " M crates/core/src/project.rs",
            "1 file changed",
            "+pub hidden_paths: Vec<String>,",
            Some(&intent),
            Some("Check regex escaping"),
        );
        assert!(prompt.contains("Check regex escaping"));
        assert!(prompt.contains("User Request (author prose stripped)"));
        assert!(prompt.contains("+pub hidden_paths: Vec<String>,"));
    }

    #[test]
    fn fork_from_side_chat_preserves_parent_history_and_appends_side_exchange() {
        let dir = std::env::temp_dir().join(format!(
            "superviser-sidechat-fork-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let app = App::new_with_paths(superviser_core::paths::Paths::at(&dir), false).unwrap();
        let store = ChatStore::in_data_dir(&app.paths.data);
        let mut parent = Chat::new("proj1");
        parent
            .messages
            .push(json!({ "role": "user", "content": "Original question" }));
        parent
            .messages
            .push(json!({ "role": "assistant", "content": "Original answer" }));
        store.save(&mut parent).unwrap();

        let forked = fork_from_side_chat(
            &app,
            "proj1",
            Some(&parent.id),
            &[
                (true, "Wait, how does caching work here?".into()),
                (false, "It stores snapshots per project.".into()),
            ],
            Some("Original answer"),
        )
        .unwrap();

        assert_ne!(forked.id, parent.id);
        assert_eq!(forked.messages.len(), 4);
        assert!(forked.title.starts_with("Side chat:"));
        assert!(
            forked.messages[2]["content"]
                .as_str()
                .unwrap()
                .contains("> Original answer")
        );
        assert_eq!(
            forked.messages[3]["content"].as_str(),
            Some("It stores snapshots per project.")
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn review_diff_and_numstat_filters_exclude_hidden_paths_with_spaces_and_quotes() {
        let hidden = vec!["my secrets/".to_string(), ".env".to_string(), "café/".to_string()];
        let diff = "\
diff --git a/my secrets/token.txt b/my secrets/token.txt
index 111..222 100644
--- a/my secrets/token.txt
+++ b/my secrets/token.txt
@@ -1 +1 @@
-old
+TOP_SECRET
diff --git \"a/caf\\303\\251/key.pem\" \"b/caf\\303\\251/key.pem\"
--- \"a/caf\\303\\251/key.pem\"
+++ \"b/caf\\303\\251/key.pem\"
@@ -1 +1 @@
-a
+b
diff --git a/src/lib.rs b/src/lib.rs
--- a/src/lib.rs
+++ b/src/lib.rs
@@ -1 +1 @@
-fn a() {}
+fn b() {}
";
        let filtered = filter_diff_excluding_hidden(diff, &hidden);
        assert!(!filtered.contains("TOP_SECRET"));
        assert!(!filtered.contains("key.pem"));
        assert!(filtered.contains("fn b() {}"));

        let numstat_z = b"1\t1\tmy secrets/token.txt\x002\t0\tsrc/lib.rs\x00";
        let stat = format_filtered_numstat(numstat_z, &hidden, "");
        assert!(!stat.contains("my secrets"));
        assert!(stat.contains("src/lib.rs"));

        // Subdirectory workspace: repo-root diff path `apps/web/config/secret.key` must match
        // workspace-anchored hidden rule `config/secret.key` when repo_prefix is `apps/web/`.
        let subdir_hidden = vec!["config/secret.key".to_string()];
        let subdir_diff = "\
diff --git a/apps/web/config/secret.key b/apps/web/config/secret.key
--- a/apps/web/config/secret.key
+++ b/apps/web/config/secret.key
@@ -1 +1 @@
-old
+SUBDIR_SECRET
diff --git a/apps/web/src/app.ts b/apps/web/src/app.ts
--- a/apps/web/src/app.ts
+++ b/apps/web/src/app.ts
@@ -1 +1 @@
-a
+b
";
        let subdir_filtered =
            filter_diff_excluding_hidden_with_prefix(subdir_diff, &subdir_hidden, "apps/web/");
        assert!(!subdir_filtered.contains("SUBDIR_SECRET"));
        assert!(subdir_filtered.contains("+b"));
    }

    #[test]
    fn expand_special_at_mentions_enforces_hidden_paths_and_rejects_blobs() {
        let dir = std::env::temp_dir().join(format!(
            "superviser-mentions-hidden-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let data_dir = dir.join("data");
        let repo_dir = dir.join("repo");
        std::fs::create_dir_all(&repo_dir).unwrap();

        let git = |args: &[&str]| -> String {
            let out = std::process::Command::new("git")
                .args(args)
                .current_dir(&repo_dir)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {args:?} failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };

        git(&["init", "-b", "main"]);
        git(&["config", "user.name", "Test"]);
        git(&["config", "user.email", "test@example.com"]);
        std::fs::create_dir_all(repo_dir.join(".entropy")).unwrap();
        std::fs::write(
            repo_dir.join(".entropy/config.toml"),
            "[permissions]\nhidden_paths = [\"config_secret.txt\"]\n",
        )
        .unwrap();
        std::fs::write(repo_dir.join(".env"), "ENV_BASE=1\n").unwrap();
        std::fs::write(repo_dir.join("config_secret.txt"), "CFG_BASE=1\n").unwrap();
        std::fs::write(repo_dir.join("lib.rs"), "pub fn ok() {}\n").unwrap();
        git(&["add", "-A"]);
        git(&["commit", "-m", "initial"]);

        std::fs::write(repo_dir.join(".env"), "ENV_COMMIT=leak_commit\n").unwrap();
        std::fs::write(repo_dir.join("config_secret.txt"), "CFG_COMMIT=leak_cfg\n").unwrap();
        std::fs::write(repo_dir.join("lib.rs"), "pub fn ok() { /* v2 */ }\n").unwrap();
        git(&["add", "-A"]);
        git(&["commit", "-m", "second"]);

        let blob_oid = git(&["rev-parse", "HEAD:.env"]);

        // Stage a hidden + visible change and leave another hidden + visible change unstaged.
        std::fs::write(repo_dir.join(".env"), "ENV_STAGED=leak_staged\n").unwrap();
        std::fs::write(repo_dir.join("lib.rs"), "pub fn ok() { /* staged */ }\n").unwrap();
        git(&["add", ".env", "lib.rs"]);
        std::fs::write(repo_dir.join("config_secret.txt"), "CFG_UNSTAGED=leak_unstaged\n").unwrap();
        std::fs::write(repo_dir.join("lib.rs"), "pub fn ok() { /* unstaged */ }\n").unwrap();

        let app = App::new_with_paths(superviser_core::paths::Paths::at(&data_dir), false).unwrap();
        let mut proj = Project::new(repo_dir.clone());
        proj.hidden_paths = vec![".env".into()];
        let saved = proj.normalized().unwrap();
        app.settings.lock().unwrap().projects.push(saved.clone());

        let diff_out = expand_special_at_mentions(&app, &saved.id, None, "Check @diff");
        assert!(!diff_out.contains("leak_unstaged"), "{diff_out}");
        assert!(diff_out.contains("/* unstaged */"), "{diff_out}");

        let staged_out = expand_special_at_mentions(&app, &saved.id, None, "Check @staged");
        assert!(!staged_out.contains("leak_staged"), "{staged_out}");
        assert!(staged_out.contains("/* staged */"), "{staged_out}");

        let head_out = expand_special_at_mentions(&app, &saved.id, None, "Check @git:HEAD");
        assert!(!head_out.contains("leak_commit"), "{head_out}");
        assert!(!head_out.contains("leak_cfg"), "{head_out}");
        assert!(head_out.contains("/* v2 */"), "{head_out}");

        let blob_out =
            expand_special_at_mentions(&app, &saved.id, None, &format!("Check @git:{blob_oid}"));
        assert!(!blob_out.contains("leak_commit"), "{blob_out}");
        assert!(blob_out.contains("unavailable"), "{blob_out}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn context_breakdown_hides_hidden_instruction_and_memory_files() {
        let dir = std::env::temp_dir().join(format!(
            "superviser-prompt-hidden-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let data_dir = dir.join("data");
        let proj_dir = dir.join("repo");
        std::fs::create_dir_all(proj_dir.join(".entropy")).unwrap();
        std::fs::write(proj_dir.join("AGENTS.md"), "SECRET_AGENTS_SENTINEL ".repeat(80)).unwrap();
        std::fs::write(
            proj_dir.join(".entropy/MEMORY.md"),
            "- SECRET_MEMORY_SENTINEL\n".repeat(40),
        )
        .unwrap();

        let app = Arc::new(
            App::new_with_paths(superviser_core::paths::Paths::at(&data_dir), false).unwrap(),
        );
        let mut proj = Project::new(proj_dir.clone());
        proj.hidden_paths = vec!["AGENTS.md".into(), ".entropy/MEMORY.md".into()];
        let saved = proj.normalized().unwrap();
        app.settings.lock().unwrap().projects.push(saved.clone());

        let breakdown = estimate_prompt_context_breakdown(
            &app,
            &saved.id,
            None,
            None,
            &TurnOptions::default(),
            None,
        )
        .expect("breakdown should succeed");
        assert_eq!(breakdown.instructions_tokens, 0);
        assert_eq!(breakdown.memory_tokens, 0);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn export_chat_masks_secrets_and_enforces_workspace_boundaries() {
        let dir = std::env::temp_dir().join(format!(
            "superviser-export-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let data_dir = dir.join("data");
        let proj_dir = dir.join("repo");
        std::fs::create_dir_all(proj_dir.join(".entropy")).unwrap();
        std::fs::write(
            proj_dir.join(".entropy/config.toml"),
            "api_key = \"sk-super-secret-export-token-123456\"\n",
        )
        .unwrap();

        let app = App::new_with_paths(superviser_core::paths::Paths::at(&data_dir), false).unwrap();
        let mut proj = Project::new(proj_dir.clone());
        proj.hidden_paths = vec![".env".into()];
        proj.write_protected_paths = vec!["locked/".into()];
        let saved = proj.normalized().unwrap();
        app.settings.lock().unwrap().projects.push(saved.clone());

        let store = ChatStore::in_data_dir(&app.paths.data);
        let mut chat = Chat::new(&saved.id);
        chat.title = "Export Demo".into();
        chat.messages.push(json!({
            "role": "user",
            "content": "Here is my key sk-super-secret-export-token-123456"
        }));
        chat.messages.push(json!({
            "role": "assistant",
            "content": "Received."
        }));
        store.save(&mut chat).unwrap();

        // Default Markdown export writes under `exports/` and masks configured secrets.
        let (md_path, md_bytes) =
            export_chat(&app, &saved.id, &chat.id, ExportFormat::Markdown, None).unwrap();
        assert!(md_bytes > 0);
        assert!(md_path.starts_with(std::fs::canonicalize(&proj_dir).unwrap().join("exports")));
        let md_text = std::fs::read_to_string(&md_path).unwrap();
        assert!(!md_text.contains("sk-super-secret-export-token-123456"), "{md_text}");
        assert!(md_text.contains("REDACTED"), "{md_text}");

        // Explicit JSON export inside workspace works too.
        let (json_path, _) = export_chat(
            &app,
            &saved.id,
            &chat.id,
            ExportFormat::Json,
            Some("notes/transcript.json"),
        )
        .unwrap();
        let json_val: Value = serde_json::from_str(&std::fs::read_to_string(&json_path).unwrap()).unwrap();
        assert_eq!(json_val["schema_version"], 1);
        assert!(!json_val.to_string().contains("sk-super-secret-export-token-123456"));

        // Path traversal, hidden path, and write-protected path are all rejected.
        assert!(export_chat(&app, &saved.id, &chat.id, ExportFormat::Markdown, Some("../escape.md")).is_err());
        assert!(export_chat(&app, &saved.id, &chat.id, ExportFormat::Markdown, Some(".env")).is_err());
        assert!(export_chat(&app, &saved.id, &chat.id, ExportFormat::Markdown, Some("locked/out.md")).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn lazy_mcp_schema_cache_persists_and_advertises_tools_without_spawning() {
        let dir = std::env::temp_dir().join(format!(
            "superviser-lazy-mcp-test-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let cache_path = dir.join("mcp-tool-schemas.json");

        let defs = vec![json!({
            "type": "function",
            "function": {
                "name": "mcp__demo__ping",
                "description": "Ping demo MCP server",
                "parameters": { "type": "object", "properties": {} }
            }
        })];

        let mut servers = BTreeMap::new();
        let demo_cfg: McpServerConfig =
            serde_json::from_value(json!({ "command": "false" })).unwrap();
        servers.insert("demo".to_string(), demo_cfg);
        let fp = mcp_config_fingerprint(&dir, &servers);

        {
            let mut state = McpManagersState::with_schema_cache(cache_path.clone());
            let (path, payload) = state.record_schemas(fp.clone(), defs.clone()).unwrap();
            superviser_core::paths::write_private(&path, payload.as_bytes()).unwrap();
        }

        // Reloading cache restores the schema without connecting any MCP server.
        let reloaded = McpManagersState::with_schema_cache(cache_path);
        assert_eq!(reloaded.schema_cache.get(&fp), Some(&defs));

        let app = Arc::new(
            App::new_with_paths(superviser_core::paths::Paths::at(dir.join("data")), false)
                .unwrap(),
        );
        let lazy = LazyMcpProvider::new(
            app,
            "proj-1".into(),
            dir.clone(),
            servers,
            defs.clone(),
        );
        assert_eq!(lazy.definitions(), defs);
        assert!(lazy.handles("mcp__demo__ping"));
        assert!(lazy.handles("mcp__demo__other"));
        assert!(!lazy.handles("mcp__other__ping"));
        assert!(lazy.needs_approval("mcp__demo__ping", ApprovalPolicy::Commands));
        assert!(lazy.needs_approval("mcp__demo__ping", ApprovalPolicy::Everything));
        assert!(!lazy.needs_approval("mcp__demo__ping", ApprovalPolicy::Never));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn lazy_mcp_reap_idle_skips_busy_projects_and_drops_stale_entries() {
        let mut state = McpManagersState::default();
        let now = Instant::now();
        let stale = now.checked_sub(Duration::from_secs(700)).unwrap_or(now);
        let fresh = now;

        // `McpManager::connect_all` with an empty server map returns immediately with zero children.
        let mgr_stale = Arc::new(McpManager::connect_all(&BTreeMap::new(), Path::new(".")).await);
        let mgr_busy = Arc::new(McpManager::connect_all(&BTreeMap::new(), Path::new(".")).await);
        let mgr_fresh = Arc::new(McpManager::connect_all(&BTreeMap::new(), Path::new(".")).await);

        state.managers.insert(
            ("idle-proj".into(), PathBuf::from("/tmp/a")),
            WarmMcpEntry {
                fingerprint: "fp-a".into(),
                manager: mgr_stale,
                last_used: stale,
            },
        );
        state.managers.insert(
            ("busy-proj".into(), PathBuf::from("/tmp/b")),
            WarmMcpEntry {
                fingerprint: "fp-b".into(),
                manager: mgr_busy,
                last_used: stale,
            },
        );
        state.managers.insert(
            ("fresh-proj".into(), PathBuf::from("/tmp/c")),
            WarmMcpEntry {
                fingerprint: "fp-c".into(),
                manager: mgr_fresh,
                last_used: fresh,
            },
        );

        let busy: HashSet<String> = ["busy-proj".to_string()].into_iter().collect();
        let reaped = state.reap_idle(&busy, now, DEFAULT_MCP_IDLE_TIMEOUT);
        assert_eq!(reaped, 1);
        assert!(!state.managers.contains_key(&("idle-proj".into(), PathBuf::from("/tmp/a"))));
        assert!(state.managers.contains_key(&("busy-proj".into(), PathBuf::from("/tmp/b"))));
        assert!(state.managers.contains_key(&("fresh-proj".into(), PathBuf::from("/tmp/c"))));
    }

    #[test]
    fn move_chat_to_project_migrates_session_and_metadata() {
        let dir = std::env::temp_dir().join(format!(
            "superviser-move-chat-test-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        let proj_a_dir = dir.join("proj-a");
        let proj_b_dir = dir.join("proj-b");
        std::fs::create_dir_all(&proj_a_dir).unwrap();
        std::fs::create_dir_all(&proj_b_dir).unwrap();
        let app = App::new_with_paths(superviser_core::paths::Paths::at(dir.join("data")), false)
            .unwrap();
        let proj_a = Project::new(proj_a_dir).normalized().unwrap();
        let proj_b = Project::new(proj_b_dir).normalized().unwrap();
        {
            let mut s = app.settings.lock().unwrap();
            s.projects.push(proj_a.clone());
            s.projects.push(proj_b.clone());
        }

        let store = ChatStore::in_data_dir(&app.paths.data);
        let mut chat = Chat::new(&proj_a.id);
        chat.title = "Scratch work".into();
        chat.messages.push(json!({"role": "user", "content": "Hello"}));
        store.save(&mut chat).unwrap();
        let cid = chat.id.clone();

        app.set_chat_model(&proj_a.id, &cid, Some("qwen4".into())).unwrap();
        app.set_chat_title(&proj_a.id, &cid, Some("Custom title".into())).unwrap();
        app.set_chat_pinned(&proj_a.id, &cid, true).unwrap();

        // Moving to the same project is rejected.
        assert!(move_chat_to_project(&app, &proj_a.id, &cid, &proj_a.id).is_err());

        move_chat_to_project(&app, &proj_a.id, &cid, &proj_b.id).unwrap();

        assert!(store.load(&proj_a.id, &cid).is_err());
        let moved = store.load(&proj_b.id, &cid).unwrap();
        assert_eq!(moved.project, proj_b.id);
        assert_eq!(moved.messages.len(), 1);
        assert_eq!(app.chat_model(&proj_b.id, &cid).as_deref(), Some("qwen4"));
        assert!(app.chat_model(&proj_a.id, &cid).is_none());
        assert_eq!(app.chat_title(&proj_b.id, &cid).as_deref(), Some("Custom title"));
        assert!(app.chat_title(&proj_a.id, &cid).is_none());
        assert!(app.pinned_chats(&proj_b.id).contains(&cid));
        assert!(!app.pinned_chats(&proj_a.id).contains(&cid));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolve_effective_toolset_honors_presets_and_enforces_project_boundaries() {
        let dir = std::env::temp_dir().join(format!(
            "superviser-toolset-resolve-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let mut proj = Project::new(dir.clone()).normalized().unwrap();
        proj.network = Network::LocalOnly;
        let cfg = EntropyConfig::default();

        // All preset still cannot enable web tools on an offline project.
        let opts_all = TurnOptions {
            toolset: Some(ToolSet::from_preset(ToolPreset::All)),
            ..Default::default()
        };
        let (ts_all, skipped) =
            resolve_effective_toolset(&cfg, None, &opts_all, &proj, true, true, true);
        assert!(!skipped);
        assert!(ts_all.apply_patch && ts_all.git_read && ts_all.memory && ts_all.board && ts_all.swarm);
        assert!(!ts_all.web_fetch && !ts_all.web_search);

        // Plan mode strips mutating, shell, MCP, swarm, and board tools even when All is requested.
        let opts_plan = TurnOptions {
            plan_mode: true,
            toolset: Some(ToolSet::from_preset(ToolPreset::All)),
            ..Default::default()
        };
        let (ts_plan, _) =
            resolve_effective_toolset(&cfg, None, &opts_plan, &proj, false, false, true);
        assert!(ts_plan.is_read_only());
        assert!(!ts_plan.write && !ts_plan.edit && !ts_plan.apply_patch && !ts_plan.bash);
        assert!(!ts_plan.mcp && !ts_plan.swarm && !ts_plan.board);
        assert!(ts_plan.read && ts_plan.git_read);

        // Minimal requested in Desk mode falls back cleanly and reports `skipped_minimal = true`.
        let opts_desk_min = TurnOptions {
            desk_mode: true,
            toolset: Some(ToolSet::from_preset(ToolPreset::Minimal)),
            ..Default::default()
        };
        let (ts_desk, skipped_min) =
            resolve_effective_toolset(&cfg, None, &opts_desk_min, &proj, true, true, true);
        assert!(skipped_min);
        assert!(!ts_desk.is_bash_only());

        // ChatOnly yields zero enabled tools and skips Superviser host tools.
        let opts_chat = TurnOptions {
            toolset: Some(ToolSet::from_preset(ToolPreset::ChatOnly)),
            ..Default::default()
        };
        let (ts_chat, _) =
            resolve_effective_toolset(&cfg, None, &opts_chat, &proj, true, true, true);
        assert!(ts_chat.is_empty());
        assert!(!should_attach_superviser_host_tools(&ts_chat, false));

        // Lean keeps only 4 core primitives and omits Superviser host tools.
        let ts_lean = ToolSet::from_preset(ToolPreset::Lean);
        assert!(!should_attach_superviser_host_tools(&ts_lean, false));
        assert!(should_attach_superviser_host_tools(&ToolSet::default(), false));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn context_breakdown_reflects_v0_19_toolset_presets() {
        let dir = std::env::temp_dir().join(format!(
            "superviser-toolset-bd-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        let proj_dir = dir.join("repo");
        std::fs::create_dir_all(&proj_dir).unwrap();
        let app = Arc::new(
            App::new_with_paths(superviser_core::paths::Paths::at(dir.join("data")), false)
                .unwrap(),
        );
        let proj = Project::new(proj_dir).normalized().unwrap();
        app.settings.lock().unwrap().projects.push(proj.clone());

        let chat_only = estimate_prompt_context_breakdown(
            &app,
            &proj.id,
            None,
            None,
            &TurnOptions {
                toolset: Some(ToolSet::from_preset(ToolPreset::ChatOnly)),
                ..Default::default()
            },
            None,
        )
        .unwrap();
        assert!(chat_only.chat_only);
        assert_eq!(chat_only.tool_count, 0);
        assert_eq!(chat_only.tools_tokens, 0);
        assert_eq!(chat_only.toolset_label, "Chat Only");

        let lean = estimate_prompt_context_breakdown(
            &app,
            &proj.id,
            None,
            None,
            &TurnOptions {
                toolset: Some(ToolSet::from_preset(ToolPreset::Lean)),
                ..Default::default()
            },
            None,
        )
        .unwrap();
        assert!(!lean.chat_only && !lean.minimal_context);
        assert_eq!(lean.tool_count, 4);
        assert_eq!(lean.toolset_label, "Lean");

        let all = estimate_prompt_context_breakdown(
            &app,
            &proj.id,
            None,
            None,
            &TurnOptions {
                toolset: Some(ToolSet::from_preset(ToolPreset::All)),
                ..Default::default()
            },
            None,
        )
        .unwrap();
        assert!(all.tool_count > lean.tool_count);
        assert!(all.tools_tokens > lean.tools_tokens);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn expand_special_at_mentions_supports_inline_file_ranges_and_blocks_hidden_files() {
        let dir = std::env::temp_dir().join(format!(
            "superviser-at-range-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        let repo_dir = dir.join("repo");
        std::fs::create_dir_all(&repo_dir).unwrap();
        std::fs::write(
            repo_dir.join("main.rs"),
            "line 1\nline 2\nline 3 target\nline 4\nline 5\n",
        )
        .unwrap();
        std::fs::write(repo_dir.join(".env"), "TOP_SECRET=should_never_leak\n").unwrap();

        let app = App::new_with_paths(superviser_core::paths::Paths::at(dir.join("data")), false)
            .unwrap();
        let mut proj = Project::new(repo_dir).normalized().unwrap();
        proj.hidden_paths = vec![".env".into()];
        app.settings.lock().unwrap().projects.push(proj.clone());

        let expanded = expand_special_at_mentions(
            &app,
            &proj.id,
            None,
            "Explain @main.rs#2-4 and ignore @.env#1",
        );
        assert!(expanded.contains("2: line 2"), "{expanded}");
        assert!(expanded.contains("3: line 3 target"), "{expanded}");
        assert!(expanded.contains("4: line 4"), "{expanded}");
        assert!(!expanded.contains("should_never_leak"), "{expanded}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn apply_entropy_endpoint_config_wires_text_verbosity() {
        let cfg = EntropyConfig {
            verbosity: Some(TextVerbosity::Low),
            ..Default::default()
        };
        let base = ModelEndpoint::new("http://127.0.0.1:8080/v1/chat/completions", "k", "m", 32_768);
        let wired = apply_entropy_endpoint_config(base, &cfg);
        assert_eq!(wired.text_verbosity, TextVerbosity::Low);
    }
}
