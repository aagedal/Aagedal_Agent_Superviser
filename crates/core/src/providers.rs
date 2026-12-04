//! External subscription harnesses (Antigravity, Claude, Codex, OpenCode Go) that bring
//! cloud/API subscription models *into* Agent Superviser Chat under Model 2 supervision.
//!
//! Contrast with [`crate::connect`], which goes in the opposite direction: pointing third-party
//! harnesses at Agent Superviser's local guarded API (`127.0.0.1:8787/v1`) to use local GGUF/MLX
//! models on this Mac.
//!
//! Each subscription provider runs via the Agent Client Protocol (ACP) over stdio while Agent
//! Superviser intercepts every `session/request_permission` tool call and evaluates it through
//! `superviser-guard`, `superviser-scan`, `ProjectRules`, built-in destructive command checks,
//! and the optional `d3-mini` safety judge.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::antigravity;
use crate::connect::{self, AutoSetupHarness};
use crate::opencode;
use crate::paths::{Paths, write_private};
use crate::sandbox::seatbelt;

/// External subscription harnesses supported as cloud/API model providers in Chat Mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SubscriptionProvider {
    Antigravity,
    Claude,
    Codex,
    OpenCodeGo,
}

impl SubscriptionProvider {
    pub const ALL: &'static [Self] = &[
        Self::Antigravity,
        Self::Claude,
        Self::Codex,
        Self::OpenCodeGo,
    ];

    pub fn id(self) -> &'static str {
        match self {
            Self::Antigravity => "antigravity",
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::OpenCodeGo => "opencode-go",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Antigravity => "Antigravity",
            Self::Claude => "Claude",
            Self::Codex => "Codex",
            Self::OpenCodeGo => "OpenCode Go",
        }
    }

    pub fn account_label(self) -> &'static str {
        match self {
            Self::Antigravity => "Google subscription",
            Self::Claude => "Claude Pro / Max",
            Self::Codex => "ChatGPT Plus / Pro",
            Self::OpenCodeGo => "OpenCode Go subscription",
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            Self::Antigravity => {
                "Runs `agy acp --sandbox` with your Google subscription while Agent Superviser supervises every tool call."
            }
            Self::Claude => {
                "Runs Claude Code via ACP (`claude-agent-acp`) with your Anthropic subscription while Agent Superviser supervises every tool call."
            }
            Self::Codex => {
                "Runs OpenAI Codex via ACP (`codex-acp`) with your ChatGPT subscription while Agent Superviser supervises every tool call."
            }
            Self::OpenCodeGo => {
                "Runs `opencode acp` scoped to your OpenCode Go subscription catalog while Agent Superviser supervises every tool call."
            }
        }
    }

    pub fn supervision_badge(self) -> &'static str {
        match self {
            Self::Antigravity => "Supervised · agy --sandbox",
            Self::Claude => "Supervised · claude-acp",
            Self::Codex => "Supervised · codex-acp",
            Self::OpenCodeGo => "Supervised · opencode-go",
        }
    }

    pub fn login_command_display(self) -> &'static str {
        match self {
            Self::Antigravity => "agy acp --login",
            Self::Claude => "claude auth login",
            Self::Codex => "codex login",
            Self::OpenCodeGo => "opencode auth login",
        }
    }

    pub fn install_hint(self) -> &'static str {
        match self {
            Self::Antigravity => {
                "Install the Antigravity CLI (`agy`) on PATH or in ~/.local/bin to use your Google subscription in Chat."
            }
            Self::Claude => {
                "Install Claude Code (`claude`) and Node.js (`npx`) or `claude-agent-acp` to use your Claude subscription in Chat."
            }
            Self::Codex => {
                "Install Codex CLI (`codex`) and Node.js (`npx`) or `codex-acp` to use your ChatGPT subscription in Chat."
            }
            Self::OpenCodeGo => {
                "Install OpenCode (`opencode`) to use your OpenCode Go subscription models in Chat."
            }
        }
    }

    pub fn adapter_missing_hint(self) -> &'static str {
        match self {
            Self::Claude => {
                "Claude CLI is installed, but neither `claude-agent-acp` nor `npx` (Node.js) was found on PATH."
            }
            Self::Codex => {
                "Codex CLI is installed, but neither `codex-acp` nor `npx` (Node.js) was found on PATH."
            }
            Self::Antigravity | Self::OpenCodeGo => self.install_hint(),
        }
    }
}

/// Detected installation & authentication state for an external subscription harness.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum AuthState {
    #[default]
    Unknown,
    NotInstalled,
    AdapterMissing,
    SignedOut,
    SignedIn,
}

/// Resolved command used to spawn a provider's ACP stdio server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcpCommandSpec {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub display: String,
    pub via_npx: bool,
}

/// Discovery and authentication snapshot for one [`SubscriptionProvider`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderProbe {
    pub provider: SubscriptionProvider,
    pub cli_path: Option<PathBuf>,
    pub acp_command: Option<AcpCommandSpec>,
    pub auth: AuthState,
    pub detail: Option<String>,
    /// True when the harness's global config file also points at Agent Superviser's local
    /// Server Mode endpoint (`127.0.0.1`).
    pub local_server_configured: bool,
}

impl ProviderProbe {
    pub fn unknown(provider: SubscriptionProvider) -> Self {
        Self {
            provider,
            cli_path: None,
            acp_command: None,
            auth: AuthState::Unknown,
            detail: None,
            local_server_configured: false,
        }
    }

    pub fn installed(&self) -> bool {
        self.cli_path.is_some() || self.acp_command.is_some()
    }

    pub fn can_launch(&self) -> bool {
        self.acp_command.is_some()
    }

    pub fn is_signed_in(&self) -> bool {
        self.auth == AuthState::SignedIn
    }
}

/// One model discovered from a provider's CLI (used to pre-populate model pickers before the
/// first ACP session starts).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredModel {
    pub id: String,
    pub name: String,
    pub description: Option<String>,
}

const PROBE_TIMEOUT: Duration = Duration::from_secs(10);

fn env_override_file(var: &str) -> Option<PathBuf> {
    let raw = std::env::var_os(var).filter(|v| !v.is_empty())?;
    let path = PathBuf::from(raw);
    path.is_file().then_some(path)
}

/// Locates the primary CLI binary for `provider`.
pub fn cli_binary(provider: SubscriptionProvider) -> Option<PathBuf> {
    match provider {
        SubscriptionProvider::Antigravity => antigravity::binary(),
        SubscriptionProvider::Claude => {
            env_override_file("SUPERVISER_CLAUDE_BIN").or_else(|| seatbelt::find_binary("claude"))
        }
        SubscriptionProvider::Codex => {
            env_override_file("SUPERVISER_CODEX_BIN").or_else(|| seatbelt::find_binary("codex"))
        }
        SubscriptionProvider::OpenCodeGo => opencode::binary(),
    }
}

/// Resolves the stdio ACP command for `provider` (native binary or official ACP npm adapter).
pub fn acp_command(provider: SubscriptionProvider) -> Option<AcpCommandSpec> {
    match provider {
        SubscriptionProvider::Antigravity => {
            let bin = cli_binary(provider)?;
            Some(AcpCommandSpec {
                program: bin,
                args: vec!["acp".into(), "--sandbox".into(), "--stdio".into()],
                display: "agy acp --sandbox --stdio".into(),
                via_npx: false,
            })
        }
        SubscriptionProvider::Claude => {
            if let Some(bin) = env_override_file("SUPERVISER_CLAUDE_ACP_BIN")
                .or_else(|| seatbelt::find_binary("claude-agent-acp"))
                .or_else(|| seatbelt::find_binary("claude-code-acp"))
            {
                let name = bin
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("claude-agent-acp")
                    .to_string();
                return Some(AcpCommandSpec {
                    program: bin,
                    args: Vec::new(),
                    display: name,
                    via_npx: false,
                });
            }
            // Fall back to the official ACP adapter via `npx` when Claude CLI is installed.
            cli_binary(provider)?;
            let npx = seatbelt::find_binary("npx")?;
            Some(AcpCommandSpec {
                program: npx,
                args: vec!["-y".into(), "@agentclientprotocol/claude-agent-acp".into()],
                display: "npx -y @agentclientprotocol/claude-agent-acp".into(),
                via_npx: true,
            })
        }
        SubscriptionProvider::Codex => {
            if let Some(bin) = env_override_file("SUPERVISER_CODEX_ACP_BIN")
                .or_else(|| seatbelt::find_binary("codex-acp"))
            {
                let name = bin
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("codex-acp")
                    .to_string();
                return Some(AcpCommandSpec {
                    program: bin,
                    args: Vec::new(),
                    display: name,
                    via_npx: false,
                });
            }
            // Fall back to the official ACP adapter via `npx` when Codex CLI is installed.
            cli_binary(provider)?;
            let npx = seatbelt::find_binary("npx")?;
            Some(AcpCommandSpec {
                program: npx,
                args: vec!["-y".into(), "@agentclientprotocol/codex-acp".into()],
                display: "npx -y @agentclientprotocol/codex-acp".into(),
                via_npx: true,
            })
        }
        SubscriptionProvider::OpenCodeGo => {
            let bin = cli_binary(provider)?;
            Some(AcpCommandSpec {
                program: bin,
                args: vec!["acp".into()],
                display: "opencode acp".into(),
                via_npx: false,
            })
        }
    }
}

/// Whether `provider`'s global config file currently points at Agent Superviser's local Server Mode.
pub fn is_local_server_configured(provider: SubscriptionProvider) -> bool {
    match provider {
        SubscriptionProvider::Antigravity => false,
        SubscriptionProvider::Claude => connect::is_configured(AutoSetupHarness::ClaudeCode),
        SubscriptionProvider::Codex => connect::is_configured(AutoSetupHarness::Codex),
        SubscriptionProvider::OpenCodeGo => connect::is_configured(AutoSetupHarness::OpenCode),
    }
}

fn is_localhost_url(url: &str) -> bool {
    let lower = url.trim().to_ascii_lowercase();
    lower.starts_with("http://127.0.0.1")
        || lower.starts_with("http://localhost")
        || lower.starts_with("http://[::1]")
        || lower.starts_with("https://127.0.0.1")
        || lower.starts_with("https://localhost")
}

/// Prepares environment variables for running `provider` as a supervised cloud/subscription harness
/// (stripping host IDE isolation vars and any local Superviser Server Mode env overrides).
pub fn sanitize_command_env(provider: SubscriptionProvider, cmd: &mut Command) {
    match provider {
        SubscriptionProvider::Antigravity => {
            antigravity::sanitize_command_env(cmd);
        }
        SubscriptionProvider::Claude => {
            for key in [
                "CLAUDECODE",
                "CLAUDE_CODE_ENTRYPOINT",
                "CLAUDE_CODE_SSE_PORT",
                "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC",
            ] {
                cmd.env_remove(key);
            }
            if std::env::var("ANTHROPIC_BASE_URL")
                .ok()
                .is_some_and(|u| is_localhost_url(&u))
            {
                cmd.env_remove("ANTHROPIC_BASE_URL");
                cmd.env_remove("ANTHROPIC_AUTH_TOKEN");
                cmd.env_remove("ANTHROPIC_API_KEY");
            }
            // Require explicit tool approval so Agent Superviser supervises every tool call.
            cmd.env("ACP_PERMISSION_MODE", "default");
            cmd.env("PATH", seatbelt::login_path());
        }
        SubscriptionProvider::Codex => {
            // Keep Codex inside its workspace-write sandbox and route permissions through ACP.
            cmd.env("INITIAL_AGENT_MODE", "workspace-write");
            // Ensure Codex talks to OpenAI/ChatGPT subscription even if `~/.codex/config.toml`
            // was previously pointed at `model_provider = "superviser"` in Server Mode.
            cmd.env("MODEL_PROVIDER", "openai");
            if let Some(codex) = cli_binary(SubscriptionProvider::Codex) {
                cmd.env("CODEX_PATH", codex);
            }
            cmd.env("PATH", seatbelt::login_path());
        }
        SubscriptionProvider::OpenCodeGo => {
            cmd.env("PATH", seatbelt::login_path());
        }
    }
}

fn run_with_timeout(mut cmd: Command, timeout: Duration) -> Option<std::process::Output> {
    use std::io::Read;
    const MAX_CAPTURE_BYTES: u64 = 2 * 1024 * 1024;

    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let mut child = cmd.spawn().ok()?;
    let pid = child.id();
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    // Drain stdout/stderr concurrently so a child writing >64 KiB never deadlocks on a full pipe.
    let stdout_handle = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(pipe) = stdout_pipe {
            let _ = pipe.take(MAX_CAPTURE_BYTES).read_to_end(&mut buf);
        }
        buf
    });
    let stderr_handle = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(pipe) = stderr_pipe {
            let _ = pipe.take(MAX_CAPTURE_BYTES).read_to_end(&mut buf);
        }
        buf
    });

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    crate::runtime::kill_process_group_sync(Some(pid));
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(_) => {
                crate::runtime::kill_process_group_sync(Some(pid));
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    };
    let stdout = stdout_handle.join().unwrap_or_default();
    let stderr = stderr_handle.join().unwrap_or_default();
    Some(std::process::Output { status, stdout, stderr })
}

fn opencode_auth_file() -> Option<PathBuf> {
    if let Some(xdg) = std::env::var_os("XDG_DATA_HOME").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(xdg).join("opencode").join("auth.json"));
    }
    directories::BaseDirs::new().map(|d| {
        d.home_dir()
            .join(".local")
            .join("share")
            .join("opencode")
            .join("auth.json")
    })
}

fn opencode_go_in_auth_json(text: &str) -> bool {
    let Ok(val) = serde_json::from_str::<Value>(text) else {
        return false;
    };
    let Some(obj) = val.as_object() else {
        return false;
    };
    obj.iter().any(|(k, v)| {
        k.eq_ignore_ascii_case("opencode-go") && !v.is_null()
    })
}

fn classify_claude_auth(success: bool, stdout: &str, stderr: &str) -> (AuthState, Option<String>) {
    let trimmed = stdout.trim();
    if let Ok(val) = serde_json::from_str::<Value>(trimmed) {
        let logged_in = val["loggedIn"]
            .as_bool()
            .or_else(|| val["authenticated"].as_bool());
        if let Some(true) = logged_in {
            let detail = val["subscriptionType"]
                .as_str()
                .or_else(|| val["authMethod"].as_str())
                .or_else(|| val["email"].as_str())
                .map(str::to_string);
            return (AuthState::SignedIn, detail);
        }
        if let Some(false) = logged_in {
            return (AuthState::SignedOut, None);
        }
    }
    let combined = format!("{stdout}\n{stderr}").to_ascii_lowercase();
    if combined.contains("not logged in")
        || combined.contains("logged out")
        || combined.contains("not authenticated")
        || combined.contains("unauthenticated")
        || combined.contains("sign in")
        || combined.contains("login required")
    {
        return (AuthState::SignedOut, None);
    }
    if success {
        (AuthState::SignedIn, None)
    } else {
        (AuthState::SignedOut, None)
    }
}

fn classify_codex_auth(
    success: bool,
    exit_code: Option<i32>,
    stdout: &str,
    stderr: &str,
) -> (AuthState, Option<String>) {
    let combined = format!("{stdout}\n{stderr}");
    let lower = combined.to_ascii_lowercase();
    if lower.contains("not logged in")
        || lower.contains("logged out")
        || lower.contains("no active login")
        || lower.contains("not authenticated")
        || lower.contains("unauthenticated")
        || lower.contains("sign in")
    {
        return (AuthState::SignedOut, None);
    }
    if success {
        let first_line = stdout
            .lines()
            .chain(stderr.lines())
            .map(str::trim)
            .find(|l| !l.is_empty())
            .map(str::to_string);
        return (AuthState::SignedIn, first_line);
    }
    if exit_code == Some(1) {
        (AuthState::SignedOut, None)
    } else {
        (AuthState::Unknown, None)
    }
}

fn classify_opencode_go_auth(success: bool, stdout: &str, stderr: &str) -> AuthState {
    let combined = format!("{stdout}\n{stderr}").to_ascii_lowercase();
    if combined.contains("opencode-go") || combined.contains("opencode go") {
        return AuthState::SignedIn;
    }
    if success {
        AuthState::SignedOut
    } else {
        AuthState::Unknown
    }
}

/// Probes installation, ACP adapter availability, and subscription sign-in status for `provider`.
pub fn probe(provider: SubscriptionProvider) -> ProviderProbe {
    let cli_path = cli_binary(provider);
    let acp_cmd = acp_command(provider);
    let local_server_configured = is_local_server_configured(provider);

    if cli_path.is_none() && acp_cmd.is_none() {
        return ProviderProbe {
            provider,
            cli_path: None,
            acp_command: None,
            auth: AuthState::NotInstalled,
            detail: None,
            local_server_configured,
        };
    }

    if acp_cmd.is_none() {
        return ProviderProbe {
            provider,
            cli_path,
            acp_command: None,
            auth: AuthState::AdapterMissing,
            detail: Some(provider.adapter_missing_hint().into()),
            local_server_configured,
        };
    }

    let (auth, detail) = match provider {
        SubscriptionProvider::Antigravity => {
            let state = match antigravity::probe_auth() {
                antigravity::AuthState::Unknown => AuthState::Unknown,
                antigravity::AuthState::NotInstalled => AuthState::NotInstalled,
                antigravity::AuthState::SignedOut => AuthState::SignedOut,
                antigravity::AuthState::SignedIn => AuthState::SignedIn,
            };
            (state, None)
        }
        SubscriptionProvider::Claude => {
            if let Some(ref bin) = cli_path {
                let mut cmd = Command::new(bin);
                cmd.args(["auth", "status"]);
                sanitize_command_env(provider, &mut cmd);
                match run_with_timeout(cmd, PROBE_TIMEOUT) {
                    Some(out) => classify_claude_auth(
                        out.status.success(),
                        &String::from_utf8_lossy(&out.stdout),
                        &String::from_utf8_lossy(&out.stderr),
                    ),
                    None => (AuthState::Unknown, None),
                }
            } else {
                (AuthState::Unknown, None)
            }
        }
        SubscriptionProvider::Codex => {
            if let Some(ref bin) = cli_path {
                let mut cmd = Command::new(bin);
                cmd.args(["login", "status"]);
                sanitize_command_env(provider, &mut cmd);
                match run_with_timeout(cmd, PROBE_TIMEOUT) {
                    Some(out) => classify_codex_auth(
                        out.status.success(),
                        out.status.code(),
                        &String::from_utf8_lossy(&out.stdout),
                        &String::from_utf8_lossy(&out.stderr),
                    ),
                    None => (AuthState::Unknown, None),
                }
            } else {
                (AuthState::Unknown, None)
            }
        }
        SubscriptionProvider::OpenCodeGo => {
            if std::env::var("OPENCODE_API_KEY")
                .ok()
                .is_some_and(|v| !v.trim().is_empty())
            {
                (AuthState::SignedIn, Some("OPENCODE_API_KEY".into()))
            } else if opencode_auth_file()
                .and_then(|p| std::fs::read_to_string(p).ok())
                .is_some_and(|text| opencode_go_in_auth_json(&text))
            {
                (AuthState::SignedIn, Some("opencode-go".into()))
            } else if let Some(ref bin) = cli_path {
                let mut cmd = Command::new(bin);
                cmd.args(["auth", "list"]);
                sanitize_command_env(provider, &mut cmd);
                match run_with_timeout(cmd, PROBE_TIMEOUT) {
                    Some(out) => (
                        classify_opencode_go_auth(
                            out.status.success(),
                            &String::from_utf8_lossy(&out.stdout),
                            &String::from_utf8_lossy(&out.stderr),
                        ),
                        None,
                    ),
                    None => (AuthState::Unknown, None),
                }
            } else {
                (AuthState::NotInstalled, None)
            }
        }
    };

    ProviderProbe {
        provider,
        cli_path,
        acp_command: acp_cmd,
        auth,
        detail,
        local_server_configured,
    }
}

/// Parses `agy models` stdout (`<id>\t<display name>`).
pub fn parse_antigravity_models_output(stdout: &str) -> Vec<DiscoveredModel> {
    let mut out = Vec::new();
    for line in stdout.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let (id, name) = match trimmed.split_once('\t') {
            Some((id, rest)) => (id.trim(), rest.trim()),
            None => (trimmed, trimmed),
        };
        if id.is_empty() || out.iter().any(|m: &DiscoveredModel| m.id == id) {
            continue;
        }
        out.push(DiscoveredModel {
            id: id.to_string(),
            name: if name.is_empty() { id } else { name }.to_string(),
            description: None,
        });
    }
    out
}

/// Parses `opencode models opencode-go` stdout (`opencode-go/<model-id>`).
pub fn parse_opencode_go_models_output(stdout: &str) -> Vec<DiscoveredModel> {
    let mut out = Vec::new();
    for line in stdout.lines() {
        let token = line.split_whitespace().next().unwrap_or("").trim();
        let Some(model_slug) = token
            .strip_prefix("opencode-go/")
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let full_id = format!("opencode-go/{model_slug}");
        if out.iter().any(|m: &DiscoveredModel| m.id == full_id) {
            continue;
        }
        out.push(DiscoveredModel {
            id: full_id,
            name: model_slug.to_string(),
            description: Some("OpenCode Go".into()),
        });
    }
    out
}

/// Best-effort CLI model discovery for providers that expose a fast `models` subcommand.
pub fn probe_cli_models(provider: SubscriptionProvider) -> Vec<DiscoveredModel> {
    let Some(bin) = cli_binary(provider) else {
        return Vec::new();
    };
    match provider {
        SubscriptionProvider::Antigravity => {
            let mut cmd = Command::new(bin);
            cmd.arg("models");
            sanitize_command_env(provider, &mut cmd);
            let Some(out) = run_with_timeout(cmd, PROBE_TIMEOUT) else {
                return Vec::new();
            };
            if !out.status.success() {
                return Vec::new();
            }
            parse_antigravity_models_output(&String::from_utf8_lossy(&out.stdout))
        }
        SubscriptionProvider::OpenCodeGo => {
            let mut cmd = Command::new(bin);
            cmd.args(["models", "opencode-go"]);
            sanitize_command_env(provider, &mut cmd);
            let Some(out) = run_with_timeout(cmd, PROBE_TIMEOUT) else {
                return Vec::new();
            };
            if !out.status.success() {
                return Vec::new();
            }
            parse_opencode_go_models_output(&String::from_utf8_lossy(&out.stdout))
        }
        SubscriptionProvider::Claude | SubscriptionProvider::Codex => Vec::new(),
    }
}

fn shell_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}

/// Builds the interactive Terminal `.command` script for signing in to `provider`.
pub fn login_script(provider: SubscriptionProvider, binary: &Path) -> String {
    let quoted = shell_quote(&binary.display().to_string());
    match provider {
        SubscriptionProvider::Antigravity => antigravity::login_script(binary),
        SubscriptionProvider::Claude => format!(
            "#!/bin/zsh -l\n\
             # Generated by Agent Superviser: Claude Code subscription sign-in.\n\
             unset CLAUDECODE CLAUDE_CODE_ENTRYPOINT CLAUDE_CODE_SSE_PORT CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC ANTHROPIC_BASE_URL ANTHROPIC_AUTH_TOKEN ANTHROPIC_API_KEY\n\
             printf '\\033]0;Claude Code Login\\007'\n\
             echo 'Signing in to Claude Code (Claude Pro / Max subscription)...'\n\
             echo\n\
             {quoted} auth login\n\
             status=$?\n\
             echo\n\
             if [ $status -eq 0 ]; then\n\
               echo 'Signed in. You can close this window and return to Agent Superviser.'\n\
             else\n\
               echo \"Sign-in exited with code $status.\"\n\
             fi\n"
        ),
        SubscriptionProvider::Codex => format!(
            "#!/bin/zsh -l\n\
             # Generated by Agent Superviser: OpenAI Codex subscription sign-in.\n\
             printf '\\033]0;Codex Login\\007'\n\
             echo 'Signing in to Codex (ChatGPT Plus / Pro subscription)...'\n\
             echo\n\
             {quoted} login\n\
             status=$?\n\
             echo\n\
             if [ $status -eq 0 ]; then\n\
               echo 'Signed in. You can close this window and return to Agent Superviser.'\n\
             else\n\
               echo \"Sign-in exited with code $status.\"\n\
             fi\n"
        ),
        SubscriptionProvider::OpenCodeGo => format!(
            "#!/bin/zsh -l\n\
             # Generated by Agent Superviser: OpenCode Go subscription sign-in.\n\
             printf '\\033]0;OpenCode Go Login\\007'\n\
             echo 'Signing in to OpenCode Go...'\n\
             echo 'Select OpenCode Go (opencode-go) when prompted.'\n\
             echo\n\
             {quoted} auth login\n\
             status=$?\n\
             echo\n\
             if [ $status -eq 0 ]; then\n\
               echo 'Signed in. You can close this window and return to Agent Superviser.'\n\
             else\n\
               echo \"Sign-in exited with code $status.\"\n\
             fi\n"
        ),
    }
}

/// Opens macOS Terminal running the interactive subscription login flow for `provider`.
pub fn launch_login(provider: SubscriptionProvider, paths: &Paths) -> anyhow::Result<()> {
    if provider == SubscriptionProvider::Antigravity {
        return antigravity::launch_login(paths);
    }
    let bin = cli_binary(provider)
        .ok_or_else(|| anyhow::anyhow!("{}", provider.install_hint()))?;
    let script = paths
        .data
        .join("sandbox")
        .join(format!("{}-login.command", provider.id()));
    write_private(&script, login_script(provider, &bin).as_bytes())?;
    #[cfg(unix)]
    std::fs::set_permissions(&script, std::os::unix::fs::PermissionsExt::from_mode(0o700))?;
    let status = Command::new("/usr/bin/open")
        .args(["-a", "Terminal"])
        .arg(&script)
        .status()?;
    anyhow::ensure!(status.success(), "Terminal didn't open");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_claude_auth_json_and_text() {
        assert_eq!(
            classify_claude_auth(
                true,
                r#"{"loggedIn":true,"authMethod":"claude.ai","subscriptionType":"max"}"#,
                ""
            ),
            (AuthState::SignedIn, Some("max".into()))
        );
        assert_eq!(
            classify_claude_auth(false, r#"{"loggedIn":false}"#, ""),
            (AuthState::SignedOut, None)
        );
        assert_eq!(
            classify_claude_auth(false, "", "Not logged in. Run `claude auth login`."),
            (AuthState::SignedOut, None)
        );
    }

    #[test]
    fn classifies_codex_auth_output() {
        assert_eq!(
            classify_codex_auth(true, Some(0), "Logged in using ChatGPT\n", ""),
            (AuthState::SignedIn, Some("Logged in using ChatGPT".into()))
        );
        assert_eq!(
            classify_codex_auth(false, Some(1), "", "Not logged in\n"),
            (AuthState::SignedOut, None)
        );
        assert_eq!(
            classify_codex_auth(false, Some(2), "", "connection reset"),
            (AuthState::Unknown, None)
        );
    }

    #[test]
    fn detects_opencode_go_in_auth_json_and_cli_list() {
        assert!(opencode_go_in_auth_json(
            r#"{"opencode-go":{"type":"api","key":"sk-test"}}"#
        ));
        assert!(!opencode_go_in_auth_json(r#"{"anthropic":{"type":"oauth"}}"#));
        assert_eq!(
            classify_opencode_go_auth(true, "Credentials:\n  opencode-go  api key\n", ""),
            AuthState::SignedIn
        );
        assert_eq!(
            classify_opencode_go_auth(true, "Credentials:\n  anthropic  oauth\n", ""),
            AuthState::SignedOut
        );
    }

    #[test]
    fn parses_cli_model_lists() {
        let agy = parse_antigravity_models_output(
            "gemini-4-neon-high\tGemini 4 Neon (High)\ngemini-4-flash\tGemini 4 Flash\n",
        );
        assert_eq!(agy.len(), 2);
        assert_eq!(agy[0].id, "gemini-4-neon-high");
        assert_eq!(agy[0].name, "Gemini 4 Neon (High)");

        let oc = parse_opencode_go_models_output(
            "opencode-go/kimi-k2.5\nopencode-go/glm-5  context=128k\nanthropic/claude-sonnet\n",
        );
        assert_eq!(oc.len(), 2);
        assert_eq!(oc[0].id, "opencode-go/kimi-k2.5");
        assert_eq!(oc[0].name, "kimi-k2.5");
        assert_eq!(oc[1].id, "opencode-go/glm-5");
    }

    #[test]
    fn login_scripts_quote_paths_and_invoke_expected_commands() {
        let claude = login_script(SubscriptionProvider::Claude, Path::new("/opt/my bin/claude"));
        assert!(claude.contains("unset CLAUDECODE"));
        assert!(claude.contains("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC"));
        assert!(claude.contains("ANTHROPIC_API_KEY"));
        assert!(claude.contains("'/opt/my bin/claude' auth login"));

        let codex = login_script(SubscriptionProvider::Codex, Path::new("/usr/local/bin/codex"));
        assert!(codex.contains("'/usr/local/bin/codex' login"));

        let oc = login_script(SubscriptionProvider::OpenCodeGo, Path::new("/usr/local/bin/opencode"));
        assert!(oc.contains("opencode-go"));
        assert!(oc.contains("'/usr/local/bin/opencode' auth login"));
    }

    #[cfg(unix)]
    #[test]
    fn run_with_timeout_kills_process_group_without_blocking_on_grandchild() {
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", "sleep 30 & wait"]);
        let start = Instant::now();
        let res = run_with_timeout(cmd, Duration::from_millis(150));
        assert!(res.is_none());
        assert!(
            start.elapsed() < Duration::from_secs(3),
            "run_with_timeout hung waiting on grandchild: {:?}",
            start.elapsed()
        );
    }

    #[test]
    fn detects_localhost_urls() {
        assert!(is_localhost_url("http://127.0.0.1:8787"));
        assert!(is_localhost_url("http://localhost:8787/v1"));
        assert!(!is_localhost_url("https://api.anthropic.com"));
    }
}
