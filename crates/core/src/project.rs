//! A project: the folders an agent works on, how it is isolated, and what it may do there.
//!
//! The rules are enforced twice. OpenCode is told (its tools and MCP servers, through
//! `OPENCODE_CONFIG_CONTENT`, which beats a project's own `opencode.json`), and the guard
//! blocks whatever gets past that: OpenCode talks to it at `/projects/<id>/v1`.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::opencode::{self, McpServer};
use crate::sandbox::{Isolation, Network};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Folder {
    pub path: PathBuf,
    /// The agent may change it; otherwise it only reads it.
    pub writable: bool,
}

/// A kind of OpenCode tool that can be turned off per project.
#[derive(Debug, Clone, Copy, Serialize)]
pub struct ToolGroup {
    pub key: &'static str,
    pub label: &'static str,
    /// OpenCode's permission keys for it.
    #[serde(skip)]
    pub permissions: &'static [&'static str],
    /// Tool names the guard blocks when it's off: OpenCode's, and other harnesses' for the same thing.
    #[serde(skip)]
    pub names: &'static [&'static str],
}

pub const TOOL_GROUPS: &[ToolGroup] = &[
    ToolGroup { key: "commands", label: "Run commands in a shell", permissions: &["bash"], names: &["bash", "shell"] },
    ToolGroup { key: "edits", label: "Change files", permissions: &["edit"], names: &["edit", "write", "patch", "apply_patch", "multiedit", "project_app_create", "project_app_state_write"] },
    ToolGroup { key: "web", label: "Fetch web pages, search, RSS news, and weather", permissions: &["webfetch", "websearch"], names: &["webfetch", "websearch", "web_fetch", "web_search", "news_headlines", "get_weather"] },
    ToolGroup { key: "knowledge", label: "Search offline knowledge libraries", permissions: &[], names: &["knowledge_search", "knowledge_read"] },
    ToolGroup { key: "audio", label: "Transcribe audio files and read meeting transcripts", permissions: &[], names: &["transcribe_audio", "read_meeting_transcript"] },
    ToolGroup { key: "documents", label: "Read documents (PDF, Word, PPTX, Excel), inspect images, and create presentations", permissions: &[], names: &["inspect_document", "read_document", "read_document_image", "search_document", "inspect_image", "create_presentation", "export_docx"] },
    ToolGroup { key: "pr", label: "Watch and manage GitHub pull requests", permissions: &[], names: &["pr_status", "pr_ci_logs", "watch_pull_request", "unwatch_pull_request", "pr_push_fix", "pr_merge"] },
    ToolGroup { key: "subagents", label: "Hand work to sub-agents", permissions: &["task"], names: &["task", "subagent"] },
];

/// When the built-in agent asks before acting. The guard and sandbox check every call either way.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Approvals {
    /// Before shell commands; file changes go ahead.
    #[default]
    Commands,
    /// Before commands and file changes.
    Everything,
    Never,
}

/// Programs worth suggesting for a block list: they reach other machines, accounts or
/// containers, or act as another user.
pub const SUGGESTED_PROGRAMS: &[&str] = &["ssh", "scp", "rsync", "sudo", "docker", "kubectl", "terraform", "aws", "gcloud", "gh", "rex"];

/// Common build/test/dev command prefixes worth suggesting for a project's allowlist.
pub const SUGGESTED_ALLOWED_COMMANDS: &[&str] = &[
    "npm test",
    "npm run build",
    "pnpm test",
    "cargo check",
    "cargo test",
    "pytest",
    "go test",
    "make",
];

/// Sensitive workspace-relative paths/globs worth suggesting for a project's hidden (no read/write) list.
pub const SUGGESTED_HIDDEN_PATHS: &[&str] = &[
    ".env",
    ".env.*",
    "*.pem",
    "*.key",
    "secrets/",
];

/// Workspace-relative paths/globs worth suggesting for a project's write-protected (read-only) list
/// so autonomous agents cannot weaken tests, CI workflows, or lockfiles.
pub const SUGGESTED_PROTECTED_PATHS: &[&str] = &[
    "tests/",
    "test/",
    ".github/workflows/",
    "CODEOWNERS",
    "Cargo.lock",
    "package-lock.json",
];

/// Per-project override for the local decision judge (`d3-mini`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProjectJudge {
    /// Follow the global Safety setting.
    #[default]
    Default,
    /// Always check suspicious (WARN) calls with the decision judge for this project.
    On,
    /// Skip the decision judge for this project even if globally enabled.
    Off,
}

impl ProjectJudge {
    /// Maps to `Option<bool>` for the guard (`None` = global default, `Some(true)` = on, `Some(false)` = off).
    pub fn as_override(self) -> Option<bool> {
        match self {
            Self::Default => None,
            Self::On => Some(true),
            Self::Off => Some(false),
        }
    }
}

fn default_true() -> bool {
    true
}

fn deserialize_non_empty_folders<'de, D>(deserializer: D) -> Result<Vec<Folder>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let folders = Vec::<Folder>::deserialize(deserializer)?;
    if folders.is_empty() {
        return Err(serde::de::Error::custom("project folders must not be empty"));
    }
    Ok(folders)
}

/// Organizational kind of a project: code repository (`~/Developer/`) vs general office/docs (`~/Documents/`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectKind {
    /// Code & engineering projects (defaults to `~/Developer/` and `Build` chat mode).
    #[default]
    Develop,
    /// Meetings, notes, research, and documents (defaults to `~/Documents/` and `Desk` chat mode).
    Office,
}

impl ProjectKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Develop => "Develop",
            Self::Office => "Office",
        }
    }

    pub fn default_root_display(self) -> &'static str {
        match self {
            Self::Develop => "~/Developer",
            Self::Office => "~/Documents",
        }
    }
}

/// Category for a user-facing quick-run project script (e.g. `Dev`, `Test`, `Build`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectScriptKind {
    Dev,
    Test,
    Build,
    Lint,
    Setup,
    #[default]
    Custom,
}

impl ProjectScriptKind {
    pub const ALL: &'static [Self] = &[
        Self::Dev,
        Self::Test,
        Self::Build,
        Self::Lint,
        Self::Setup,
        Self::Custom,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Dev => "Dev",
            Self::Test => "Test",
            Self::Build => "Build",
            Self::Lint => "Lint",
            Self::Setup => "Setup",
            Self::Custom => "Script",
        }
    }

    pub fn next(self) -> Self {
        let ix = Self::ALL.iter().position(|&k| k == self).unwrap_or(0);
        Self::ALL[(ix + 1) % Self::ALL.len()]
    }
}

/// Trims, fills blank names from commands, drops empty commands, and deduplicates quick-run scripts.
pub fn normalize_project_scripts(scripts: &mut Vec<ProjectScript>) {
    let mut seen_scripts = std::collections::HashSet::new();
    scripts.retain_mut(|s| {
        s.name = s.name.trim().to_string();
        s.command = s.command.trim().to_string();
        if s.command.is_empty() {
            return false;
        }
        if s.name.is_empty() {
            s.name = s.command.clone();
        }
        seen_scripts.insert((s.name.to_ascii_lowercase(), s.command.clone()))
    });
}

/// A named shell script configured on (or auto-discovered for) a project, runnable in 1 click
/// inside Agent Superviser's integrated Terminal drawer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectScript {
    pub name: String,
    pub command: String,
    #[serde(default)]
    pub kind: ProjectScriptKind,
}

/// Auto-discovers common runnable scripts (`dev`, `test`, `build`, `lint`) from workspace
/// manifests (`package.json`, `Cargo.toml`, `pyproject.toml`, `go.mod`, `Makefile`).
pub fn discover_project_scripts(root: &Path) -> Vec<ProjectScript> {
    let mut out: Vec<ProjectScript> = Vec::new();
    let mut push_unique = |name: String, command: String, kind: ProjectScriptKind| {
        if !out.iter().any(|s| s.command == command || s.name.eq_ignore_ascii_case(&name)) {
            out.push(ProjectScript { name, command, kind });
        }
    };

    const MAX_MANIFEST_BYTES: u64 = 256 * 1024;
    let read_capped = |p: &Path| -> Option<String> {
        let f = std::fs::File::open(p).ok()?;
        let mut buf = String::new();
        use std::io::Read;
        f.take(MAX_MANIFEST_BYTES).read_to_string(&mut buf).ok()?;
        Some(buf)
    };

    // Node / JS / TS projects via package.json
    let pkg_path = root.join("package.json");
    if let Some(raw) = read_capped(&pkg_path)
        && let Ok(val) = serde_json::from_str::<Value>(&raw)
        && let Some(scripts) = val.get("scripts").and_then(|s| s.as_object())
    {
        let runner = if root.join("pnpm-lock.yaml").exists() {
            "pnpm"
        } else if root.join("bun.lockb").exists() || root.join("bun.lock").exists() {
            "bun"
        } else if root.join("yarn.lock").exists() {
            "yarn"
        } else {
            "npm"
        };
        let preferred = [
            ("dev", "Dev server", ProjectScriptKind::Dev),
            ("start", "Start", ProjectScriptKind::Dev),
            ("test", "Test", ProjectScriptKind::Test),
            ("build", "Build", ProjectScriptKind::Build),
            ("lint", "Lint", ProjectScriptKind::Lint),
            ("typecheck", "Typecheck", ProjectScriptKind::Lint),
        ];
        for (key, label, kind) in preferred {
            if scripts.contains_key(key) {
                let cmd = if runner == "npm" && key != "test" && key != "start" {
                    format!("npm run {key}")
                } else if runner == "npm" {
                    format!("npm {key}")
                } else if runner == "bun" && key == "test" {
                    // `bun test` runs Bun's built-in test runner instead of the package.json script.
                    "bun run test".to_string()
                } else {
                    format!("{runner} {key}")
                };
                push_unique(label.to_string(), cmd, kind);
            }
        }
    }

    // Rust projects via Cargo.toml
    if root.join("Cargo.toml").exists() {
        push_unique("Cargo check".into(), "cargo check".into(), ProjectScriptKind::Build);
        push_unique("Cargo test".into(), "cargo test".into(), ProjectScriptKind::Test);
        push_unique("Cargo build".into(), "cargo build".into(), ProjectScriptKind::Build);
        push_unique("Cargo clippy".into(), "cargo clippy".into(), ProjectScriptKind::Lint);
    }

    // Python projects
    if root.join("pyproject.toml").exists() || root.join("pytest.ini").exists() {
        push_unique("Pytest".into(), "pytest".into(), ProjectScriptKind::Test);
    }

    // Go projects
    if root.join("go.mod").exists() {
        push_unique("Go test".into(), "go test ./...".into(), ProjectScriptKind::Test);
        push_unique("Go build".into(), "go build ./...".into(), ProjectScriptKind::Build);
    }

    // Makefile common targets
    if let Some(raw) = read_capped(&root.join("Makefile")) {
        for (target, label, kind) in [
            ("dev", "Make dev", ProjectScriptKind::Dev),
            ("test", "Make test", ProjectScriptKind::Test),
            ("build", "Make build", ProjectScriptKind::Build),
            ("lint", "Make lint", ProjectScriptKind::Lint),
        ] {
            let prefix = format!("{target}:");
            if raw.lines().any(|l| {
                l.strip_prefix(&prefix)
                    .is_some_and(|rest| !rest.starts_with('='))
            }) {
                push_unique(label.into(), format!("make {target}"), kind);
            }
        }
    }

    out
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Project {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub kind: ProjectKind,
    /// The first is the main folder, where OpenCode starts; it is always writable.
    #[serde(deserialize_with = "deserialize_non_empty_folders")]
    pub folders: Vec<Folder>,
    #[serde(default)]
    pub isolation: Isolation,
    #[serde(default)]
    pub network: Network,
    /// Sites its calls may reach even when the conversation doesn't mention them.
    #[serde(default)]
    pub allowed_hosts: Vec<String>,
    /// Keys of the [`TOOL_GROUPS`] turned off.
    #[serde(default)]
    pub tools_off: Vec<String>,
    /// Programs its commands may not run, by name.
    #[serde(default)]
    pub blocked_programs: Vec<String>,
    /// Command prefixes auto-approved for the built-in agent (simple, non-chained commands).
    #[serde(default)]
    pub allowed_commands: Vec<String>,
    /// Workspace-relative paths or globs hidden from both reads and writes inside the project
    /// (e.g. `.env`, `.env.*`, `*.pem`, `secrets/`). Enforced in Seatbelt, the guard, and Entropy.
    #[serde(default)]
    pub hidden_paths: Vec<String>,
    /// Workspace-relative paths or globs kept read-only inside the project (e.g. `tests/`,
    /// `.github/workflows/`, `CODEOWNERS`) so autonomous agents cannot modify tests or CI.
    #[serde(default)]
    pub write_protected_paths: Vec<String>,
    /// Optional deterministic verification command run as a blocking `Stop` hook before a built-in
    /// agent turn may finish (e.g. `cargo test` or `npm test`).
    #[serde(default)]
    pub done_check_command: String,
    /// Optional GitHub CLI (`gh`) username override for this project (resolved via
    /// `gh auth token --user <account>` when opening, viewing, or merging PRs).
    #[serde(default)]
    pub gh_account: String,
    /// Allow writing to common package-manager caches and non-secret tool config directories
    /// (`~/.npm`, `~/.cargo`, `~/.cache`, `~/.config`, etc.) inside the macOS sandbox.
    #[serde(default = "default_true")]
    pub allow_common_dirs: bool,
    /// Per-project override for the `d3-mini` decision judge.
    #[serde(default)]
    pub judge: ProjectJudge,
    /// Global OpenCode MCP servers turned off for it.
    #[serde(default)]
    pub mcp_off: Vec<String>,
    /// When the built-in agent asks first.
    #[serde(default)]
    pub approvals: Approvals,
    /// Optional per-project custom instructions appended to the built-in agent's system prompt.
    #[serde(default)]
    pub custom_system_prompt: String,
    /// Whether this project inherits global personal memory (`<data_dir>/MEMORY.md`).
    #[serde(default = "default_true")]
    pub include_global_memory: bool,
    /// Optional user-defined quick-run scripts (Dev, Test, Build, Lint) shown in the header Run menu.
    #[serde(default)]
    pub scripts: Vec<ProjectScript>,
    /// Optional shell command automatically run when a new thread worktree is created
    /// (e.g. `cp ../.env .env && pnpm install`).
    #[serde(default)]
    pub worktree_setup_command: String,
}

/// Default rules applied to newly created projects (and optionally pushed to existing ones).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectDefaults {
    #[serde(default)]
    pub isolation: Isolation,
    #[serde(default)]
    pub network: Network,
    #[serde(default)]
    pub approvals: Approvals,
    #[serde(default)]
    pub judge: ProjectJudge,
    #[serde(default = "default_true")]
    pub allow_common_dirs: bool,
}

impl Default for ProjectDefaults {
    fn default() -> Self {
        Self {
            isolation: Isolation::default(),
            network: Network::default(),
            approvals: Approvals::default(),
            judge: ProjectJudge::default(),
            allow_common_dirs: true,
        }
    }
}

impl ProjectDefaults {
    /// Applies these settings onto `project`, preserving its folders, name, allow/block lists, and prompt.
    pub fn apply_to(&self, project: &mut Project) {
        project.isolation = self.isolation;
        project.network = self.network;
        project.approvals = self.approvals;
        project.judge = self.judge;
        project.allow_common_dirs = self.allow_common_dirs;
    }

    /// Whether `project` matches every setting in `self`.
    pub fn matches(&self, project: &Project) -> bool {
        project.isolation == self.isolation
            && project.network == self.network
            && project.approvals == self.approvals
            && project.judge == self.judge
            && project.allow_common_dirs == self.allow_common_dirs
    }
}

impl Project {
    /// A project for `folder`, named after it, with the default rules.
    pub fn new(folder: PathBuf) -> Self {
        Self::new_with_defaults(folder, ProjectDefaults::default())
    }

    /// A project for `folder`, named after it, initialized with `defaults`.
    pub fn new_with_defaults(folder: PathBuf, defaults: ProjectDefaults) -> Self {
        Self::new_with_kind(folder, ProjectKind::Develop, defaults)
    }

    /// A project for `folder` with an explicit [`ProjectKind`] (`Develop` or `Office`).
    pub fn new_with_kind(folder: PathBuf, kind: ProjectKind, defaults: ProjectDefaults) -> Self {
        let name = folder.file_name().map_or_else(|| folder.display().to_string(), |n| n.to_string_lossy().into_owned());
        let mut id = [0u8; 6];
        getrandom::fill(&mut id).expect("system randomness");
        Self {
            id: hex::encode(id),
            name,
            kind,
            folders: vec![Folder { path: folder, writable: true }],
            isolation: defaults.isolation,
            network: defaults.network,
            allowed_hosts: Vec::new(),
            tools_off: Vec::new(),
            blocked_programs: Vec::new(),
            allowed_commands: Vec::new(),
            hidden_paths: Vec::new(),
            write_protected_paths: Vec::new(),
            done_check_command: String::new(),
            gh_account: String::new(),
            allow_common_dirs: defaults.allow_common_dirs,
            judge: defaults.judge,
            mcp_off: Vec::new(),
            approvals: defaults.approvals,
            custom_system_prompt: String::new(),
            include_global_memory: true,
            scripts: Vec::new(),
            worktree_setup_command: String::new(),
        }
    }

    /// Returns `true` when the project's main folder lives inside a Git repository.
    pub fn is_git_repo(&self) -> bool {
        resolve_git_dir(self.main()).is_some()
    }

    /// Returns `true` when this project should default to `Desk` mode (`Office` projects).
    /// `Develop` projects default to `Build` mode even before Git is initialized.
    pub fn prefers_desk_mode(&self) -> bool {
        self.kind == ProjectKind::Office
    }

    /// Whether a group of [`TOOL_GROUPS`] is on.
    pub fn allows(&self, group: &str) -> bool {
        !self.tools_off.iter().any(|k| k == group)
    }

    pub fn main(&self) -> &Path {
        &self.folders[0].path
    }

    /// The folders besides the main one.
    pub fn related(&self) -> &[Folder] {
        self.folders.get(1..).unwrap_or(&[])
    }

    /// Tidies what the user typed and checks the rest: a main folder, the main one writable,
    /// hosts as bare lowercase names, programs as bare names, ids that are ours.
    pub fn normalized(mut self) -> anyhow::Result<Self> {
        anyhow::ensure!(!self.folders.is_empty(), "a project needs a folder");
        anyhow::ensure!(!self.id.is_empty() && self.id.bytes().all(|b| b.is_ascii_alphanumeric()), "bad project id");
        self.name = self.name.trim().to_string();
        if self.name.is_empty() {
            self.name = Project::new(self.main().to_path_buf()).name;
        }
        self.folders[0].writable = true;
        let mut seen = std::collections::HashSet::new();
        self.folders.retain(|f| seen.insert(f.path.clone()));
        self.allowed_hosts = tidy(self.allowed_hosts.iter().map(|h| host(h)));
        self.blocked_programs = tidy(self.blocked_programs.iter().map(|p| p.trim().rsplit('/').next().unwrap_or("").to_string()));
        self.allowed_commands = tidy(self.allowed_commands.iter().map(|c| c.split_whitespace().collect::<Vec<_>>().join(" ")));
        self.hidden_paths = tidy(self.hidden_paths.iter().filter_map(|p| normalize_path_rule(p)));
        self.write_protected_paths = tidy(
            self.write_protected_paths
                .iter()
                .filter_map(|p| normalize_path_rule(p)),
        );
        self.done_check_command = self
            .done_check_command
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        self.gh_account = self.gh_account.trim().trim_start_matches('@').to_string();
        self.tools_off.retain(|k| TOOL_GROUPS.iter().any(|g| g.key == k));
        self.mcp_off = tidy(self.mcp_off.iter().cloned());
        self.custom_system_prompt = self.custom_system_prompt.trim().to_string();
        self.worktree_setup_command = self
            .worktree_setup_command
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .collect::<Vec<_>>()
            .join("\n");
        normalize_project_scripts(&mut self.scripts);
        Ok(self)
    }

    /// An existing file or folder of the project, by a path relative to the main folder or
    /// absolute (as the Linux VM sees it, for a project there), with symlinks resolved; `None`
    /// outside its folders.
    pub fn find(&self, path: &str) -> Option<PathBuf> {
        let path = Path::new(path.trim());
        let vm_path = (self.isolation == Isolation::LinuxVm).then(|| crate::sandbox::container::host_path(self.main(), self.related(), path)).flatten();
        let path = vm_path.unwrap_or_else(|| if path.is_absolute() { path.to_path_buf() } else { self.main().join(path) });
        let found = std::fs::canonicalize(path).ok()?;
        self.folders.iter().filter_map(|f| std::fs::canonicalize(&f.path).ok()).any(|f| found.starts_with(f)).then_some(found)
    }

    /// Tool names the guard blocks for it.
    pub fn blocked_tools(&self) -> Vec<String> {
        self.off_groups().flat_map(|g| g.names.iter().map(|n| n.to_string())).collect()
    }

    fn off_groups(&self) -> impl Iterator<Item = &'static ToolGroup> + '_ {
        TOOL_GROUPS.iter().filter(|g| self.tools_off.iter().any(|k| k == g.key))
    }

    /// Where OpenCode reaches the guard for it, after the guard's address.
    pub fn guard_path(&self) -> String {
        format!("/projects/{}", self.id)
    }

    /// OpenCode config for this project (for `OPENCODE_CONFIG_CONTENT`): when it asks first,
    /// its turned-off tools denied and MCP servers off. `servers` are the global ones.
    pub fn opencode_config(&self, servers: &[McpServer]) -> Value {
        let mut config = json!({});
        let (commands, edits) = match self.approvals {
            Approvals::Commands => ("ask", "allow"),
            Approvals::Everything => ("ask", "ask"),
            Approvals::Never => ("allow", "allow"),
        };
        let mut permission = serde_json::Map::from_iter([("bash".to_string(), json!(commands)), ("edit".to_string(), json!(edits))]);
        permission.extend(self.off_groups().flat_map(|g| g.permissions.iter().map(|p| (p.to_string(), json!("deny")))));
        config["permission"] = Value::Object(permission);
        let off: Vec<&McpServer> = servers.iter().filter(|s| self.mcp_off.contains(&s.name)).collect();
        if !off.is_empty() {
            config["mcp"] = opencode::mcp_off(off);
        }
        config
    }
}

/// `https://Docs.Example.com:443/path` → `docs.example.com`.
fn host(text: &str) -> String {
    let text = text.trim();
    let text = text.split_once("://").map_or(text, |(_, rest)| rest);
    let text = text.split(['/', '?', '#']).next().unwrap_or("");
    let text = text.rsplit('@').next().unwrap_or("");
    let text = text.split(':').next().unwrap_or("");
    text.trim_start_matches("*.").trim_end_matches('.').to_ascii_lowercase()
}

/// Normalizes a workspace-relative path or glob rule (e.g. `.env.*`, `tests/`, `.github/workflows/`).
/// Rejects empty rules, control characters, and parent-directory (`..`) traversal segments.
pub fn normalize_path_rule(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
        return None;
    }
    let normalized = trimmed.replace('\\', "/");
    let had_trailing_slash = normalized.ends_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for seg in normalized.split('/') {
        match seg {
            "" | "." => continue,
            ".." => return None,
            other => parts.push(other),
        }
    }
    if parts.is_empty() {
        return None;
    }
    let mut out = parts.join("/");
    if had_trailing_slash && !out.ends_with('/') {
        out.push('/');
    }
    Some(out)
}

const MAX_GLOB_PATTERN_CHARS: usize = 512;
const MAX_GLOB_TEXT_CHARS: usize = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GlobToken {
    Literal(char),
    AnyChar,
    Star,
    DoubleStar,
    DoubleStarSlash,
}

fn tokenize_glob(pattern: &[char]) -> Vec<GlobToken> {
    let mut tokens = Vec::with_capacity(pattern.len());
    let mut i = 0;
    while i < pattern.len() {
        match pattern[i] {
            '*' => {
                if i + 1 < pattern.len() && pattern[i + 1] == '*' {
                    i += 2;
                    while i < pattern.len() && pattern[i] == '*' {
                        i += 1;
                    }
                    if i < pattern.len() && pattern[i] == '/' {
                        tokens.push(GlobToken::DoubleStarSlash);
                        i += 1;
                    } else {
                        tokens.push(GlobToken::DoubleStar);
                    }
                } else {
                    tokens.push(GlobToken::Star);
                    i += 1;
                }
            }
            '?' => {
                tokens.push(GlobToken::AnyChar);
                i += 1;
            }
            c => {
                tokens.push(GlobToken::Literal(c));
                i += 1;
            }
        }
    }
    tokens
}

/// Case-insensitive glob matcher where `*` matches any non-`/` characters, `**` matches across
/// directory separators, and `?` matches a single non-`/` character.
fn glob_match_ci(pattern: &str, text: &str) -> bool {
    let mut p = Vec::new();
    for ch in pattern.chars() {
        if p.len() == MAX_GLOB_PATTERN_CHARS {
            return false;
        }
        p.push(ch.to_ascii_lowercase());
    }
    let mut t = Vec::new();
    for ch in text.chars() {
        if t.len() == MAX_GLOB_TEXT_CHARS {
            return false;
        }
        t.push(ch.to_ascii_lowercase());
    }

    let tokens = tokenize_glob(&p);
    let tlen = t.len();
    let mut dp = vec![false; tlen + 1];
    let mut next = vec![false; tlen + 1];
    dp[0] = true;

    for token in tokens {
        next.fill(false);
        match token {
            GlobToken::Literal(c) => {
                for j in 0..tlen {
                    if dp[j] && t[j] == c {
                        next[j + 1] = true;
                    }
                }
            }
            GlobToken::AnyChar => {
                for j in 0..tlen {
                    if dp[j] && t[j] != '/' {
                        next[j + 1] = true;
                    }
                }
            }
            GlobToken::Star => {
                let mut active = false;
                for j in 0..=tlen {
                    if dp[j] {
                        active = true;
                    }
                    if active {
                        next[j] = true;
                    }
                    if j < tlen && t[j] == '/' {
                        active = false;
                    }
                }
            }
            GlobToken::DoubleStar => {
                let mut active = false;
                for j in 0..=tlen {
                    if dp[j] {
                        active = true;
                    }
                    if active {
                        next[j] = true;
                    }
                }
            }
            GlobToken::DoubleStarSlash => {
                let mut active = false;
                for j in 0..=tlen {
                    if dp[j] {
                        active = true;
                        next[j] = true;
                    }
                    if active && j < tlen && t[j] == '/' {
                        next[j + 1] = true;
                    }
                }
            }
        }
        std::mem::swap(&mut dp, &mut next);
        if !dp.iter().any(|&v| v) {
            return false;
        }
    }

    dp[tlen]
}

/// Returns `true` when workspace-relative `rel_path` matches a normalized `hidden_paths` or
/// `write_protected_paths` rule.
///
/// Semantics (matching `.gitignore`-style expectations):
/// - Single-segment rules without internal `/` (e.g. `.env`, `.env.*`, `*.pem`, `CODEOWNERS`)
///   match at the workspace root or in any nested subdirectory.
/// - Single-segment directory rules ending in `/` (e.g. `tests/`, `secrets/`) match that
///   directory and all descendants at the workspace root or in any nested subdirectory.
/// - Multi-segment rules (e.g. `.github/workflows/`, `src/generated/*.rs`) are anchored to the
///   workspace root (unless prefixed with `**/`).
pub fn path_matches_rule(rel_path: &str, rule: &str) -> bool {
    let Some(rule) = normalize_path_rule(rule) else {
        return false;
    };
    let Some(rel) = normalize_path_rule(rel_path) else {
        return false;
    };
    let rel = rel.trim_end_matches('/');
    if rel.is_empty() {
        return false;
    }
    let dir_only = rule.ends_with('/');
    let core = rule.trim_end_matches('/');
    let has_internal_slash = core.contains('/');

    let matches_exact_or_child = |pat: &str, candidate: &str| -> bool {
        if glob_match_ci(pat, candidate) {
            return true;
        }
        if dir_only {
            // Match any file/folder beneath the matched directory.
            return glob_match_ci(&format!("{pat}/**"), candidate);
        }
        // Also match descendants if the rule names a concrete directory without trailing slash.
        !pat.contains('*') && !pat.contains('?') && glob_match_ci(&format!("{pat}/**"), candidate)
    };

    if has_internal_slash {
        matches_exact_or_child(core, rel)
    } else {
        // Match at root or at any nested directory boundary.
        if matches_exact_or_child(core, rel) {
            return true;
        }
        if dir_only || (!core.contains('*') && !core.contains('?')) {
            glob_match_ci(&format!("**/{core}"), rel)
                || glob_match_ci(&format!("**/{core}/**"), rel)
        } else {
            glob_match_ci(&format!("**/{core}"), rel)
        }
    }
}

/// Returns the first rule in `rules` matching `rel_path`, if any.
pub fn matching_path_rule<'a>(rel_path: &str, rules: &'a [String]) -> Option<&'a str> {
    rules
        .iter()
        .find(|rule| path_matches_rule(rel_path, rule))
        .map(String::as_str)
}

/// Canonicalizes `path`, or its nearest existing ancestor plus any non-existent tail components,
/// following intermediate and dangling symlinks (so `symlink/../target` and dangling symlinks into
/// protected directories resolve to their true workspace-relative path).
fn canonicalize_best_effort(path: &Path) -> Option<PathBuf> {
    canonicalize_best_effort_depth(path, 0)
}

fn canonicalize_best_effort_depth(path: &Path, depth: usize) -> Option<PathBuf> {
    const MAX_SYMLINK_DEPTH: usize = 40;
    if depth > MAX_SYMLINK_DEPTH {
        return None;
    }
    if let Ok(canon) = std::fs::canonicalize(path) {
        return Some(canon);
    }
    let mut cur = PathBuf::new();
    let mut comps = path.components();
    let mut any_resolved = false;
    while let Some(comp) = comps.next() {
        match comp {
            std::path::Component::Prefix(p) => cur.push(p.as_os_str()),
            std::path::Component::RootDir => cur.push(comp.as_os_str()),
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                if let Ok(canon) = std::fs::canonicalize(&cur) {
                    cur = canon;
                    any_resolved = true;
                }
                cur.pop();
            }
            std::path::Component::Normal(part) => {
                cur.push(part);
                if let Ok(meta) = std::fs::symlink_metadata(&cur) {
                    if meta.file_type().is_symlink() {
                        if let Ok(target) = std::fs::read_link(&cur) {
                            let base = cur.parent().unwrap_or_else(|| Path::new(""));
                            let mut redirected = if target.is_absolute() {
                                target
                            } else {
                                base.join(target)
                            };
                            for rest in comps {
                                redirected.push(rest.as_os_str());
                            }
                            return canonicalize_best_effort_depth(&redirected, depth + 1);
                        }
                    } else if let Ok(canon) = std::fs::canonicalize(&cur) {
                        cur = canon;
                        any_resolved = true;
                    }
                }
            }
        }
    }
    if any_resolved { Some(cur) } else { None }
}

/// Checks whether an absolute or relative filesystem `path` matches any rule under any of `roots`.
pub fn matching_path_rule_for_roots<'a>(
    path: &Path,
    roots: &[PathBuf],
    rules: &'a [String],
) -> Option<&'a str> {
    if rules.is_empty() {
        return None;
    }
    let norm_path = normalize_lexical(path);
    // Resolve symlinks on the raw path BEFORE lexical `..` collapsing so `symlink/../secret`
    // follows the symlink target rather than collapsing `symlink/..` away.
    let canon_path = canonicalize_best_effort(path);
    for root in roots {
        let norm_root = normalize_lexical(root);
        if let Ok(rel) = norm_path.strip_prefix(&norm_root) {
            let rel_str = rel.to_string_lossy();
            if let Some(matched) = matching_path_rule(&rel_str, rules) {
                return Some(matched);
            }
        }
        // Also try canonicalized comparison when symlinks (e.g. /var -> /private/var) or
        // symlinked subdirectories are present (including for non-existent target files).
        if let (Ok(canon_root), Some(canon_p)) = (std::fs::canonicalize(root), canon_path.as_deref())
            && let Ok(rel) = canon_p.strip_prefix(&canon_root)
        {
            let rel_str = rel.to_string_lossy();
            if let Some(matched) = matching_path_rule(&rel_str, rules) {
                return Some(matched);
            }
        }
    }
    if !path.is_absolute() {
        let rel_str = path.to_string_lossy();
        if let Some(matched) = matching_path_rule(&rel_str, rules) {
            return Some(matched);
        }
    }
    None
}

/// Returns case-insensitive POSIX ERE regexes matching every ancestor directory of a
/// multi-segment path/glob rule beneath `root` (e.g. `.github` for `.github/workflows/`,
/// `apps/[^/]+` for `apps/*/secrets/`). Used by macOS Seatbelt so renaming an ancestor
/// directory cannot bypass descendant read/write denies.
pub fn path_rule_ancestor_seatbelt_regexes(root: &Path, rule: &str) -> Vec<String> {
    let Some(rule) = normalize_path_rule(rule) else {
        return Vec::new();
    };
    let core = rule.trim_end_matches('/');
    if !core.contains('/') {
        return Vec::new();
    }
    let base = root.display().to_string();
    let base = base.trim_end_matches('/');
    let mut escaped_base = String::with_capacity(base.len() + 8);
    for ch in base.chars() {
        if matches!(
            ch,
            '\\' | '.' | '^' | '$' | '|' | '(' | ')' | '[' | ']' | '{' | '}' | '*' | '+' | '?'
        ) {
            escaped_base.push('\\');
        }
        escaped_base.push(ch);
    }

    let mut out = Vec::new();
    let segments: Vec<&str> = core.split('/').collect();
    // Emit one anchored exact-path regex per proper ancestor prefix (`segments[..k]`).
    for k in 1..segments.len() {
        // Skip prefixes whose final segment contains `**` (e.g. `**`, `***`, `src/**`), because
        // compiling a trailing globstar into Seatbelt `file-write*` denies all writes across the
        // entire workspace or subtree.
        if segments[k - 1].contains("**") {
            continue;
        }
        let prefix = segments[..k].join("/");
        let mut re = String::with_capacity(escaped_base.len() + prefix.len() * 4 + 16);
        re.push('^');
        re.push_str(&escaped_base);
        re.push('/');
        let chars: Vec<char> = prefix.chars().collect();
        let mut i = 0;
        while i < chars.len() {
            if chars[i] == '*' {
                if i + 1 < chars.len() && chars[i + 1] == '*' {
                    while i < chars.len() && chars[i] == '*' {
                        i += 1;
                    }
                    if i < chars.len() && chars[i] == '/' {
                        re.push_str("(.*/)?");
                        i += 1;
                    } else {
                        re.push_str(".*");
                    }
                } else {
                    re.push_str("[^/]*");
                    i += 1;
                }
            } else if chars[i] == '?' {
                re.push_str("[^/]");
                i += 1;
            } else {
                let ch = chars[i];
                if ch.is_ascii_alphabetic() {
                    re.push('[');
                    re.push(ch.to_ascii_lowercase());
                    re.push(ch.to_ascii_uppercase());
                    re.push(']');
                } else if matches!(
                    ch,
                    '\\' | '.' | '^' | '$' | '|' | '(' | ')' | '[' | ']' | '{' | '}' | '+'
                ) {
                    re.push('\\');
                    re.push(ch);
                } else {
                    re.push(ch);
                }
                i += 1;
            }
        }
        re.push('$');
        if !out.contains(&re) {
            out.push(re);
        }
    }
    out
}

/// Converts a normalized workspace path/glob rule into a case-insensitive POSIX ERE regex
/// anchored at `root` for macOS Seatbelt `(regex #"...")` rules.
pub fn path_rule_to_seatbelt_regex(root: &Path, rule: &str) -> Option<String> {
    let rule = normalize_path_rule(rule)?;
    let dir_only = rule.ends_with('/');
    let core = rule.trim_end_matches('/');
    let has_internal_slash = core.contains('/');

    let base = root.display().to_string();
    let base = base.trim_end_matches('/');
    let mut out = String::with_capacity(base.len() + core.len() * 4 + 32);
    out.push('^');
    for ch in base.chars() {
        if matches!(ch, '\\' | '.' | '^' | '$' | '|' | '(' | ')' | '[' | ']' | '{' | '}' | '*' | '+' | '?') {
            out.push('\\');
        }
        out.push(ch);
    }
    if has_internal_slash {
        out.push('/');
    } else {
        out.push_str("/(.*/)?");
    }

    let chars: Vec<char> = core.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        match chars[i] {
            '*' => {
                if i + 1 < chars.len() && chars[i + 1] == '*' {
                    while i < chars.len() && chars[i] == '*' {
                        i += 1;
                    }
                    if i < chars.len() && chars[i] == '/' {
                        out.push_str("(.*/)?");
                        i += 1;
                    } else {
                        out.push_str(".*");
                    }
                } else {
                    out.push_str("[^/]*");
                    i += 1;
                }
            }
            '?' => {
                out.push_str("[^/]");
                i += 1;
            }
            ch if ch.is_ascii_alphabetic() => {
                out.push('[');
                out.push(ch.to_ascii_uppercase());
                out.push(ch.to_ascii_lowercase());
                out.push(']');
                i += 1;
            }
            ch if matches!(ch, '\\' | '.' | '^' | '$' | '|' | '(' | ')' | '[' | ']' | '{' | '}' | '+') => {
                out.push('\\');
                out.push(ch);
                i += 1;
            }
            ch => {
                out.push(ch);
                i += 1;
            }
        }
    }
    if dir_only || (!core.contains('*') && !core.contains('?')) {
        out.push_str("(/.*)?$");
    } else {
        out.push('$');
    }
    Some(out)
}

/// Default parent directory for newly created `Develop` project folders (`~/Developer`).
/// On macOS, Finder automatically displays `~/Developer` with Apple's Hammer folder icon.
pub fn default_projects_root() -> Option<PathBuf> {
    user_home_dir().map(|h| h.join("Developer"))
}

/// Default parent directory for newly created `Office` project folders (`~/Documents`).
pub fn default_office_projects_root() -> Option<PathBuf> {
    user_home_dir().map(|h| h.join("Documents"))
}

/// Files whose presence marks a folder as a code project, whatever folder it lives in.
const CODE_PROJECT_MARKERS: &[&str] = &[
    ".git",
    "Cargo.toml",
    "package.json",
    "pyproject.toml",
    "setup.py",
    "requirements.txt",
    "go.mod",
    "Package.swift",
    "Gemfile",
    "pom.xml",
    "build.gradle",
    "build.gradle.kts",
    "CMakeLists.txt",
    "Makefile",
    "composer.json",
    "deno.json",
];

/// The [`ProjectKind`] an existing folder most likely is, or `None` when nothing points either way.
///
/// A git repository or build manifest means `Develop` wherever it lives (plenty of people keep
/// repositories under `~/Documents`). Otherwise a folder under `~/Developer` is `Develop`, and one
/// under `~/Documents`, `~/Desktop`, iCloud Drive or a cloud-storage provider is `Office`.
pub fn suggested_kind_for_folder(folder: &Path) -> Option<ProjectKind> {
    let has_code_marker = CODE_PROJECT_MARKERS.iter().any(|m| folder.join(m).exists())
        || std::fs::read_dir(folder).is_ok_and(|entries| {
            entries.flatten().any(|e| {
                let name = e.file_name();
                let name = name.to_string_lossy();
                name.ends_with(".xcodeproj") || name.ends_with(".xcworkspace") || name.ends_with(".sln")
            })
        });
    suggested_kind_for_folder_in(folder, user_home_dir().as_deref(), has_code_marker)
}

/// Deterministic core of [`suggested_kind_for_folder`] (lexical path checks only).
pub fn suggested_kind_for_folder_in(
    folder: &Path,
    home: Option<&Path>,
    has_code_marker: bool,
) -> Option<ProjectKind> {
    if has_code_marker {
        return Some(ProjectKind::Develop);
    }
    let home = normalize_lexical(home?);
    let folder = normalize_lexical(folder);
    let under = |rel: &str| folder.starts_with(home.join(rel)) && folder != home.join(rel);
    if under("Developer") {
        return Some(ProjectKind::Develop);
    }
    if under("Documents")
        || under("Desktop")
        || under("Library/Mobile Documents")
        || under("Library/CloudStorage")
    {
        return Some(ProjectKind::Office);
    }
    None
}

/// Default parent directory for a newly created project of the given [`ProjectKind`].
pub fn default_projects_root_for_kind(kind: ProjectKind) -> Option<PathBuf> {
    match kind {
        ProjectKind::Develop => default_projects_root(),
        ProjectKind::Office => default_office_projects_root(),
    }
}

/// Resolves `<default root for kind>/<sanitized name>` for a newly created project folder.
pub fn suggest_project_folder_for_kind(kind: ProjectKind, name: &str) -> anyhow::Result<PathBuf> {
    let root = default_projects_root_for_kind(kind).ok_or_else(|| {
        anyhow::anyhow!(
            "Could not determine your Home directory for {}.",
            kind.default_root_display()
        )
    })?;
    suggest_project_folder_in(&root, name)
}

/// Locates the `.git` directory for `project_root` (following linked-worktree `.git` files) and
/// appends `meetings/` to `.git/info/exclude` if it is not already excluded locally.
///
/// Returns `Ok(true)` if an entry was added, `Ok(false)` if `project_root` is not a git repo or
/// already excludes `meetings/`. Never modifies tracked files (`.gitignore` or `AGENTS.md`).
pub fn ensure_git_exclude_meetings(project_root: &Path) -> anyhow::Result<bool> {
    let Some(git_dir) = resolve_git_dir(project_root) else {
        return Ok(false);
    };
    let info_dir = git_dir.join("info");
    if let Ok(meta) = std::fs::symlink_metadata(&info_dir)
        && (meta.file_type().is_symlink() || !meta.is_dir())
    {
        return Ok(false);
    }
    std::fs::create_dir_all(&info_dir)?;
    let exclude_path = info_dir.join("exclude");
    if let Ok(meta) = std::fs::symlink_metadata(&exclude_path)
        && meta.file_type().is_symlink()
    {
        return Ok(false);
    }
    let existing = std::fs::read_to_string(&exclude_path).unwrap_or_default();
    if existing
        .lines()
        .any(|line| matches!(line.trim(), "meetings/" | "meetings" | "/meetings/"))
    {
        return Ok(false);
    }
    let mut updated = existing;
    if !updated.is_empty() && !updated.ends_with('\n') {
        updated.push('\n');
    }
    updated.push_str("# Agent Superviser local meeting recordings & transcripts\nmeetings/\n");
    // Random name + `create_new` so a pre-planted file or symlink at the temp path is never
    // followed or overwritten (`std::fs::write` follows symlinks).
    let mut nonce = [0u8; 8];
    getrandom::fill(&mut nonce).map_err(|e| anyhow::anyhow!("generating temp file name: {e}"))?;
    let tmp = info_dir.join(format!(
        ".exclude.superviser.{}.{}.tmp",
        std::process::id(),
        hex::encode(nonce)
    ));
    let write_tmp = || -> std::io::Result<()> {
        let mut file = std::fs::OpenOptions::new().write(true).create_new(true).open(&tmp)?;
        std::io::Write::write_all(&mut file, updated.as_bytes())
    };
    if let Err(err) = write_tmp() {
        let _ = std::fs::remove_file(&tmp);
        return Err(err.into());
    }
    if let Err(err) = std::fs::rename(&tmp, &exclude_path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(err.into());
    }
    Ok(true)
}

fn is_valid_git_dir(dir: &Path) -> bool {
    let Ok(meta) = std::fs::symlink_metadata(dir) else {
        return false;
    };
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return false;
    }
    let has_head = std::fs::symlink_metadata(dir.join("HEAD"))
        .map(|m| !m.file_type().is_symlink() && m.is_file())
        .unwrap_or(false);
    let has_objects_or_config = std::fs::symlink_metadata(dir.join("objects"))
        .map(|m| !m.file_type().is_symlink() && m.is_dir())
        .unwrap_or(false)
        || std::fs::symlink_metadata(dir.join("config"))
            .map(|m| !m.file_type().is_symlink() && m.is_file())
            .unwrap_or(false);
    has_head && has_objects_or_config
}

fn resolve_git_dir(start: &Path) -> Option<PathBuf> {
    for ancestor in start.ancestors() {
        let dot_git = ancestor.join(".git");
        let Ok(meta) = std::fs::symlink_metadata(&dot_git) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            return Some(dot_git);
        }
        if meta.is_file()
            && let Ok(text) = std::fs::read_to_string(&dot_git)
            && let Some(raw) = text.trim().strip_prefix("gitdir:")
        {
            let p = PathBuf::from(raw.trim());
            let resolved = if p.is_absolute() {
                p
            } else {
                ancestor.join(p)
            };
            let Ok(canon_resolved) = std::fs::canonicalize(&resolved) else {
                return None;
            };
            // Verify `resolved` looks like a real git dir or linked worktree admin dir (`HEAD` +
            // either `gitdir`/`commondir` or `objects`/`config`).
            let has_head = std::fs::symlink_metadata(canon_resolved.join("HEAD"))
                .map(|m| !m.file_type().is_symlink() && m.is_file())
                .unwrap_or(false);
            if !has_head {
                return None;
            }
            // For linked worktrees (`.../worktrees/<name>`), follow `commondir` if present so
            // `info/exclude` is shared across the repo.
            if let Ok(common) = std::fs::read_to_string(canon_resolved.join("commondir")) {
                let common_p = PathBuf::from(common.trim());
                let target = if common_p.is_absolute() {
                    common_p
                } else {
                    canon_resolved.join(common_p)
                };
                let Ok(canon_common) = std::fs::canonicalize(&target) else {
                    return None;
                };
                return is_valid_git_dir(&canon_common).then_some(canon_common);
            }
            return is_valid_git_dir(&canon_resolved).then_some(canon_resolved);
        }
    }
    None
}

fn user_home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| directories::UserDirs::new().map(|d| d.home_dir().to_path_buf()))
}

/// Sanitizes a user-typed project name into a single safe folder name (no path separators,
/// traversal segments, control characters, or leading dots).
pub fn sanitize_project_folder_name(raw: &str) -> anyhow::Result<String> {
    let mut cleaned = String::with_capacity(raw.len());
    let mut last_was_space = false;
    for ch in raw.trim().chars() {
        if ch.is_control() {
            continue;
        }
        let mapped = match ch {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '-',
            c if c.is_whitespace() => ' ',
            c => c,
        };
        if mapped == ' ' {
            if last_was_space {
                continue;
            }
            last_was_space = true;
        } else {
            last_was_space = false;
        }
        cleaned.push(mapped);
    }
    let trimmed = cleaned.trim().trim_start_matches('.').trim_end_matches(['.', ' ']);
    anyhow::ensure!(
        !trimmed.is_empty() && trimmed != "." && trimmed != "..",
        "Enter a valid project folder name."
    );
    Ok(trimmed.to_string())
}

/// Resolves the target path `~/Developer/<name>` for a newly created project folder.
pub fn suggest_project_folder(name: &str) -> anyhow::Result<PathBuf> {
    let root = default_projects_root()
        .ok_or_else(|| anyhow::anyhow!("Could not determine your Home directory for ~/Developer."))?;
    suggest_project_folder_in(&root, name)
}

/// Resolves `<root>/<sanitized name>` for a newly created project folder.
pub fn suggest_project_folder_in(root: &Path, name: &str) -> anyhow::Result<PathBuf> {
    let folder_name = sanitize_project_folder_name(name)?;
    Ok(root.join(folder_name))
}

/// Returns a human-readable safety warning if `path` is a system directory, the user's Home
/// folder (`~`), or a core personal macOS home folder (`~/Desktop`, `~/Documents`, `~/Downloads`,
/// `~/Pictures`, `~/Photos`, `~/Movies`, `~/Music`, `~/Library`, etc.).
pub fn core_folder_warning(path: &Path) -> Option<String> {
    let home = user_home_dir();
    core_folder_warning_for(path, home.as_deref())
}

/// Pure lexical path normalization (resolves `.` and `..` without touching the filesystem, so
/// [`core_folder_warning`] is safe to call from UI render paths with zero disk I/O).
fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Deterministic helper backing [`core_folder_warning`].
pub fn core_folder_warning_for(path: &Path, home: Option<&Path>) -> Option<String> {
    let norm = normalize_lexical(path);
    let norm_home = home.map(normalize_lexical);
    let norm_slash = norm.to_string_lossy().replace('\\', "/");

    let is_system_root = matches!(
        norm_slash.as_str(),
        "/"
            | "/System"
            | "/Library"
            | "/Applications"
            | "/Users"
            | "/Volumes"
            | "/private"
            | "/etc"
            | "/usr"
            | "/var"
            | "/bin"
            | "/sbin"
    );
    if is_system_root {
        return Some(format!(
            "{} is a system directory. Giving an agent write access here could expose sensitive files or affect macOS. Create a dedicated folder in ~/Developer instead.",
            norm.display()
        ));
    }

    if let Some(ref h) = norm_home {
        if norm == *h {
            return Some(
                "This is your entire Home folder (~). Giving an agent access here exposes personal files across your Mac and slows down searches. Create a dedicated folder in ~/Developer instead."
                    .to_string(),
            );
        }
        if let Ok(rel) = norm.strip_prefix(h) {
            let mut comps = rel.components();
            if let Some(std::path::Component::Normal(first)) = comps.next() {
                let first_str = first.to_string_lossy();
                let is_direct_child = comps.next().is_none();
                const CORE_HOME_FOLDERS: &[&str] = &[
                    "Desktop",
                    "Documents",
                    "Downloads",
                    "Pictures",
                    "Photos",
                    "Movies",
                    "Music",
                    "Library",
                    "Public",
                    "Applications",
                ];
                if is_direct_child
                    && CORE_HOME_FOLDERS
                        .iter()
                        .any(|c| c.eq_ignore_ascii_case(&first_str))
                {
                    return Some(format!(
                        "~/{first_str} is a core personal folder. Giving an agent write access here risks modifying personal files or scanning large libraries. Consider creating a dedicated project folder inside ~/Developer instead."
                    ));
                }
                // iCloud Drive root (`~/Library/Mobile Documents`)
                if first_str.eq_ignore_ascii_case("Library")
                    && rel.to_string_lossy().to_ascii_lowercase().starts_with("library/mobile documents")
                {
                    return Some(
                        "This is inside your iCloud Drive / Library folder. Giving an agent write access here risks modifying synced personal files. Consider creating a dedicated folder inside ~/Developer instead."
                            .to_string(),
                    );
                }
            }
        }
    }
    None
}

/// Without empty entries and duplicates, in order.
fn tidy(items: impl Iterator<Item = String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for item in items.map(|i| i.trim().to_string()) {
        if !item.is_empty() && !out.contains(&item) {
            out.push(item);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn suggests_project_kind_from_folder_location_and_contents() {
        let home = Path::new("/Users/a");
        let kind = |p: &str, code: bool| suggested_kind_for_folder_in(Path::new(p), Some(home), code);
        assert_eq!(kind("/Users/a/Documents/AgenticDocuments", false), Some(ProjectKind::Office));
        assert_eq!(kind("/Users/a/Desktop/Notes", false), Some(ProjectKind::Office));
        assert_eq!(
            kind("/Users/a/Library/Mobile Documents/com~apple~CloudDocs/Plans", false),
            Some(ProjectKind::Office)
        );
        assert_eq!(kind("/Users/a/Developer/app", false), Some(ProjectKind::Develop));
        // A repository in Documents is still code.
        assert_eq!(kind("/Users/a/Documents/GitHub/app", true), Some(ProjectKind::Develop));
        assert_eq!(kind("/Users/a/Documents", false), None);
        assert_eq!(kind("/Users/a/Projects/thing", false), None);
        assert_eq!(kind("/Users/a/Documents/../Developer/x", false), Some(ProjectKind::Develop));
    }

    #[test]
    fn new_projects_are_named_after_their_folder() {
        let project = Project::new("/Users/a/code/site".into());
        assert_eq!(project.name, "site");
        assert_eq!(project.id.len(), 12);
        assert_eq!(project.guard_path(), format!("/projects/{}", project.id));
        assert!(project.folders[0].writable && project.related().is_empty());
    }

    #[test]
    fn normalizes_what_was_typed() {
        let mut project = Project::new("/a/site".into());
        project.name = "  ".into();
        project.folders[0].writable = false;
        project.folders.push(Folder { path: "/a/docs".into(), writable: false });
        project.folders.push(Folder { path: "/a/docs".into(), writable: true });
        project.allowed_hosts = vec!["https://Docs.Example.com:443/guide".into(), "*.npmjs.org".into(), "".into(), "docs.example.com".into()];
        project.blocked_programs = vec![" /usr/bin/ssh ".into(), "docker".into(), "ssh".into()];
        project.allowed_commands = vec!["  npm   test ".into(), "cargo test".into(), "npm test".into(), "  ".into()];
        project.tools_off = vec!["web".into(), "nonsense".into()];
        let project = project.normalized().unwrap();
        assert_eq!(project.name, "site");
        assert!(project.folders[0].writable);
        assert_eq!(project.folders.len(), 2);
        assert_eq!(project.allowed_hosts, ["docs.example.com", "npmjs.org"]);
        assert_eq!(project.blocked_programs, ["ssh", "docker"]);
        assert_eq!(project.allowed_commands, ["npm test", "cargo test"]);
        assert_eq!(project.tools_off, ["web"]);
        assert!(Project { folders: vec![], ..project.clone() }.normalized().is_err());
        assert!(Project { id: "../x".into(), ..project }.normalized().is_err());
    }

    #[test]
    fn deserializes_legacy_project_with_safe_defaults() {
        let legacy = json!({
            "id": "abcdef012345",
            "name": "legacy",
            "folders": [{ "path": "/a/legacy", "writable": true }]
        });
        let parsed: Project = serde_json::from_value(legacy).unwrap();
        assert!(parsed.allow_common_dirs);
        assert!(parsed.allowed_commands.is_empty());
        assert_eq!(parsed.judge, ProjectJudge::Default);
        assert_eq!(parsed.judge.as_override(), None);
        assert_eq!(ProjectJudge::On.as_override(), Some(true));
        assert_eq!(ProjectJudge::Off.as_override(), Some(false));
        let empty = json!({
            "id": "abcdef012345",
            "name": "broken",
            "folders": []
        });
        assert!(serde_json::from_value::<Project>(empty).is_err());
    }

    #[test]
    fn finds_only_files_in_its_folders() {
        let root = std::env::temp_dir().join(format!("superviser-find-{}", std::process::id()));
        std::fs::create_dir_all(root.join("site/src")).unwrap();
        std::fs::write(root.join("site/src/app.js"), "").unwrap();
        std::fs::write(root.join("secret.txt"), "").unwrap();
        let project = Project::new(root.join("site"));
        let found = project.find("src/app.js").unwrap();
        assert!(found.ends_with("site/src/app.js"));
        assert_eq!(project.find(&found.display().to_string()), Some(found));
        assert_eq!(project.find("../secret.txt"), None);
        assert_eq!(project.find(&root.join("secret.txt").display().to_string()), None);
        assert_eq!(project.find("missing.js"), None);
        std::fs::remove_dir_all(root).ok();
    }

    #[test]
    fn opencode_config_denies_tools_and_turns_off_servers() {
        let mut project = Project::new("/a/site".into());
        assert_eq!(project.opencode_config(&[]), json!({"permission": {"bash": "ask", "edit": "allow"}}));
        project.approvals = Approvals::Everything;
        assert_eq!(project.opencode_config(&[])["permission"]["edit"], "ask");
        project.tools_off = vec!["commands".into(), "web".into()];
        project.mcp_off = vec!["media".into()];
        let servers = opencode::parse_mcp(r#"{"mcp": {"media": {"type": "local", "command": ["/x"]}, "docs": {"type": "remote", "url": "https://d"}}}"#);
        let config = project.opencode_config(&servers);
        assert_eq!(config["permission"], json!({"bash": "deny", "edit": "ask", "webfetch": "deny", "websearch": "deny"}));
        assert_eq!(config["mcp"], json!({"media": {"type": "local", "command": ["/usr/bin/false"], "enabled": false}}));
        assert_eq!(project.blocked_tools(), ["bash", "shell", "webfetch", "websearch", "web_fetch", "web_search", "news_headlines", "get_weather"]);
        assert!(project.allows("knowledge"));
        project.tools_off.push("knowledge".into());
        assert!(!project.allows("knowledge"));
        assert!(project.blocked_tools().contains(&"knowledge_search".to_string()));
        assert!(project.blocked_tools().contains(&"knowledge_read".to_string()));
        assert!(project.allows("pr"));
        project.tools_off.push("pr".into());
        assert!(!project.allows("pr"));
        assert!(project.blocked_tools().contains(&"watch_pull_request".to_string()));
        assert!(project.blocked_tools().contains(&"pr_merge".to_string()));
    }

    #[test]
    fn sanitizes_developer_project_folder_names() {
        let root = Path::new("/Users/alice/Developer");
        assert_eq!(
            suggest_project_folder_in(root, "  My Cool App  ").unwrap(),
            PathBuf::from("/Users/alice/Developer/My Cool App")
        );
        assert_eq!(
            suggest_project_folder_in(root, "foo/bar:baz").unwrap(),
            PathBuf::from("/Users/alice/Developer/foo-bar-baz")
        );
        assert!(suggest_project_folder_in(root, "   ").is_err());
        assert!(suggest_project_folder_in(root, "..").is_err());
        assert!(suggest_project_folder_in(root, ".hidden").unwrap().ends_with("hidden"));
    }

    #[test]
    fn warns_on_home_system_and_core_personal_folders_but_not_developer_projects() {
        let home = Path::new("/Users/alice");
        assert!(core_folder_warning_for(home, Some(home)).is_some());
        assert!(core_folder_warning_for(Path::new("/"), Some(home)).is_some());
        assert!(core_folder_warning_for(Path::new("/Applications"), Some(home)).is_some());
        for dir in ["Desktop", "Documents", "Downloads", "Pictures", "Photos", "Movies", "Music", "Library"] {
            assert!(
                core_folder_warning_for(&home.join(dir), Some(home)).is_some(),
                "expected warning for ~/{dir}"
            );
        }
        assert_eq!(
            core_folder_warning_for(&home.join("Developer/my-app"), Some(home)),
            None
        );
        assert_eq!(
            core_folder_warning_for(&home.join("Documents/my-code-project"), Some(home)),
            None
        );
    }

    #[test]
    fn excludes_meetings_in_git_info_exclude_without_touching_gitignore() {
        let root = std::env::temp_dir().join(format!("superviser-git-exclude-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join(".git/info")).unwrap();
        assert!(ensure_git_exclude_meetings(&root).unwrap());
        // Idempotent on second call
        assert!(!ensure_git_exclude_meetings(&root).unwrap());
        let exclude = std::fs::read_to_string(root.join(".git/info/exclude")).unwrap();
        assert!(exclude.contains("meetings/"));
        assert!(!root.join(".gitignore").exists());
        assert!(!root.join("AGENTS.md").exists());

        let non_git = root.join("plain");
        std::fs::create_dir_all(&non_git).unwrap();
        // non_git is inside `root` which has `.git`, so test an isolated dir
        let isolated = std::env::temp_dir().join(format!("superviser-nongit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&isolated);
        std::fs::create_dir_all(&isolated).unwrap();
        assert!(!ensure_git_exclude_meetings(&isolated).unwrap());

        let office = Project::new_with_kind(isolated.clone(), ProjectKind::Office, ProjectDefaults::default());
        assert!(office.prefers_desk_mode());
        let dev_non_git = Project::new_with_kind(isolated.clone(), ProjectKind::Develop, ProjectDefaults::default());
        assert!(!dev_non_git.is_git_repo());
        assert!(!dev_non_git.prefers_desk_mode());
        let dev_git = Project::new_with_kind(root.clone(), ProjectKind::Develop, ProjectDefaults::default());
        assert!(dev_git.is_git_repo());
        assert!(!dev_git.prefers_desk_mode());

        std::fs::remove_dir_all(&root).ok();
        std::fs::remove_dir_all(&isolated).ok();
    }

    #[test]
    fn ensure_git_exclude_rejects_forged_gitdir_pointing_to_non_git_folder() {
        let base = std::env::temp_dir().join(format!(
            "superviser-forged-gitdir-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let proj = base.join("untrusted");
        let victim = base.join("victim");
        std::fs::create_dir_all(&proj).unwrap();
        std::fs::create_dir_all(&victim).unwrap();
        std::fs::write(proj.join(".git"), format!("gitdir: {}\n", victim.display())).unwrap();

        assert!(!ensure_git_exclude_meetings(&proj).unwrap());
        assert!(!victim.join("info/exclude").exists());

        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn normalizes_and_matches_hidden_and_protected_path_rules() {
        let mut project = Project::new("/a/site".into());
        project.hidden_paths = vec![
            " ./.env ".into(),
            ".env.*".into(),
            "../escape".into(),
            "secrets\\".into(),
            ".env".into(),
        ];
        project.write_protected_paths = vec![
            "tests/".into(),
            "/.github/workflows/".into(),
            "CODEOWNERS".into(),
        ];
        project.done_check_command = "  cargo test\n --workspace  ".into();
        let project = project.normalized().unwrap();
        assert_eq!(project.hidden_paths, [".env", ".env.*", "secrets/"]);
        assert_eq!(project.write_protected_paths, ["tests/", ".github/workflows/", "CODEOWNERS"]);
        assert_eq!(project.done_check_command, "cargo test --workspace");

        assert!(path_matches_rule(".env", ".env"));
        assert!(path_matches_rule("packages/api/.env", ".env"));
        assert!(path_matches_rule(".env.local", ".env.*"));
        assert!(path_matches_rule("sub/.ENV.production", ".env.*"));
        assert!(!path_matches_rule(".envrc", ".env"));
        assert!(path_matches_rule("tests/unit/auth.rs", "tests/"));
        assert!(path_matches_rule("crates/core/tests/foo.rs", "tests/"));
        assert!(path_matches_rule(".github/workflows/ci.yml", ".github/workflows/"));
        assert!(!path_matches_rule("sub/.github/workflows/ci.yml", ".github/workflows/"));
        assert!(path_matches_rule("certs/prod.pem", "*.pem"));
        assert!(!path_matches_rule("certs/prod.pem.bak", "*.pem"));

        let re_env = path_rule_to_seatbelt_regex(Path::new("/Users/alice/app"), ".env.*").unwrap();
        let compiled = regex::Regex::new(&re_env).unwrap();
        assert!(compiled.is_match("/Users/alice/app/.env.local"));
        assert!(compiled.is_match("/Users/alice/app/api/.ENV.prod"));
        assert!(!compiled.is_match("/Users/alice/app/.env"));

        let re_tests = path_rule_to_seatbelt_regex(Path::new("/Users/alice/app"), "tests/").unwrap();
        let compiled_tests = regex::Regex::new(&re_tests).unwrap();
        assert!(compiled_tests.is_match("/Users/alice/app/tests/a.rs"));
        assert!(compiled_tests.is_match("/Users/alice/app/crates/foo/tests/a.rs"));
        assert!(!compiled_tests.is_match("/Users/alice/app/src/main.rs"));
    }

    #[test]
    fn glob_match_ci_handles_pathological_wildcards_in_polynomial_time() {
        let star_pat = format!("{}b", "*a".repeat(24));
        let long_non_match = "a".repeat(250);
        assert!(!glob_match_ci(&star_pat, &long_non_match));
        assert!(glob_match_ci(&star_pat, &format!("{long_non_match}b")));

        let double_star_pat = format!("{}needle", "**/".repeat(24));
        let deep_non_match = format!("{}miss", "seg/".repeat(80));
        assert!(!glob_match_ci(&double_star_pat, &deep_non_match));
        assert!(glob_match_ci(&double_star_pat, &format!("{}NEEDLE", "seg/".repeat(80))));

        // Exact wildcard semantics preserved.
        assert!(glob_match_ci("a/**/b", "a/b"));
        assert!(glob_match_ci("a/**/b", "a/x/y/b"));
        assert!(!glob_match_ci("a/*/b", "a/x/y/b"));
        assert!(glob_match_ci("?.env", "a.ENV"));
        assert!(!glob_match_ci("?.env", "/.env"));

        // Overly long inputs/patterns are rejected cleanly without excessive work.
        assert!(!glob_match_ci(&"a".repeat(MAX_GLOB_PATTERN_CHARS + 1), "a"));
        assert!(!glob_match_ci("*", &"a".repeat(MAX_GLOB_TEXT_CHARS + 1)));
    }

    #[test]
    fn path_rule_ancestor_regexes_and_nonexistent_symlink_matching() {
        let ancs = path_rule_ancestor_seatbelt_regexes(
            Path::new("/Users/alice/app"),
            ".github/workflows/",
        );
        assert_eq!(ancs.len(), 1);
        let re = regex::Regex::new(&ancs[0]).unwrap();
        assert!(re.is_match("/Users/alice/app/.github"));
        assert!(re.is_match("/Users/alice/app/.GITHUB"));
        assert!(!re.is_match("/Users/alice/app/.github/workflows"));

        // Internal `**` or `***` must NOT emit a trailing-globstar regex that locks a subtree.
        let internal_globstar = path_rule_ancestor_seatbelt_regexes(
            Path::new("/Users/alice/app"),
            "src/**/secrets.env",
        );
        assert_eq!(internal_globstar.len(), 1);
        let src_re = regex::Regex::new(&internal_globstar[0]).unwrap();
        assert!(src_re.is_match("/Users/alice/app/src"));
        assert!(!src_re.is_match("/Users/alice/app/src/main.rs"));

        let triple_star = path_rule_ancestor_seatbelt_regexes(
            Path::new("/Users/alice/app"),
            "***/secrets.env",
        );
        assert!(triple_star.is_empty());

        #[cfg(unix)]
        {
            let dir = std::env::temp_dir().join(format!(
                "superviser-proj-symlink-match-{}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(dir.join("tests/deep")).unwrap();
            std::fs::create_dir_all(dir.join("sub")).unwrap();
            std::os::unix::fs::symlink(dir.join("tests"), dir.join("alias")).unwrap();
            std::os::unix::fs::symlink(dir.join("tests/deep"), dir.join("sub/link")).unwrap();
            std::os::unix::fs::symlink(dir.join("tests/new_secret.rs"), dir.join("dangling"))
                .unwrap();
            let rules = vec!["tests/".to_string()];
            // Non-existent file under symlinked subdirectory must still match `tests/`.
            assert_eq!(
                matching_path_rule_for_roots(
                    &dir.join("alias").join("new_test.rs"),
                    std::slice::from_ref(&dir),
                    &rules
                ),
                Some("tests/")
            );
            // `symlink/../target` must follow the symlink before collapsing `..`.
            assert_eq!(
                matching_path_rule_for_roots(
                    &dir.join("sub/link/../secret.rs"),
                    std::slice::from_ref(&dir),
                    &rules
                ),
                Some("tests/")
            );
            // Dangling symlink pointing into `tests/` must still match `tests/`.
            assert_eq!(
                matching_path_rule_for_roots(
                    &dir.join("dangling"),
                    std::slice::from_ref(&dir),
                    &rules
                ),
                Some("tests/")
            );
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn discovers_project_scripts_from_package_json_and_cargo() {
        let dir = std::env::temp_dir().join(format!(
            "superviser-proj-scripts-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("pnpm-lock.yaml"), "").unwrap();
        std::fs::write(
            dir.join("package.json"),
            r#"{"scripts":{"dev":"vite","test":"vitest","build":"vite build"}}"#,
        )
        .unwrap();
        std::fs::write(dir.join("Cargo.toml"), "[package]\nname=\"demo\"\n").unwrap();

        let scripts = discover_project_scripts(&dir);
        assert!(scripts.iter().any(|s| s.command == "pnpm dev" && s.kind == ProjectScriptKind::Dev));
        assert!(scripts.iter().any(|s| s.command == "pnpm test" && s.kind == ProjectScriptKind::Test));
        assert!(scripts.iter().any(|s| s.command == "cargo test" && s.kind == ProjectScriptKind::Test));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn normalizes_and_deduplicates_project_scripts() {
        let mut scripts = vec![
            ProjectScript {
                name: "  Dev  ".into(),
                command: "  pnpm dev  ".into(),
                kind: ProjectScriptKind::Dev,
            },
            ProjectScript {
                name: "dev".into(),
                command: "pnpm dev".into(),
                kind: ProjectScriptKind::Custom,
            },
            ProjectScript {
                name: "   ".into(),
                command: "git status -sb".into(),
                kind: ProjectScriptKind::Custom,
            },
            ProjectScript {
                name: "Empty".into(),
                command: "   ".into(),
                kind: ProjectScriptKind::Test,
            },
        ];
        normalize_project_scripts(&mut scripts);
        assert_eq!(scripts.len(), 2);
        assert_eq!(scripts[0].name, "Dev");
        assert_eq!(scripts[0].command, "pnpm dev");
        assert_eq!(scripts[0].kind, ProjectScriptKind::Dev);
        assert_eq!(scripts[1].name, "git status -sb");
        assert_eq!(scripts[1].command, "git status -sb");
    }
}
