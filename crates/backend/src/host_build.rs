//! Host-level macOS build trigger (`mac_compiler`) for isolated Linux VM & sandboxed projects.
//!
//! Lets an agent running inside an isolated Linux VM (or macOS Seatbelt sandbox) request a
//! macOS-native compile/test command (`xcodebuild`, `swift build`, `cargo build`, etc.) without
//! weakening the project's container isolation.
//!
//! **Security invariants:**
//! - **Always requires explicit user confirmation**: never auto-approved, even when a project
//!   uses `Approvals::Never` or session auto-allow.
//!   - In the built-in Entropy harness, `MacCompilerToolProvider` displays an interactive
//!     confirmation card in Chat (`Run on macOS host` / `Deny`) and only executes if the user
//!     clicks Run.
//!   - Over the Streamable HTTP MCP endpoint (`/projects/<id>/host-build/mcp`), requires both a
//!     host-issued `McpEndpointKind::HostBuild` capability token AND a single-use explicit user
//!     approval grant recorded when the user approves the ACP permission prompt.
//! - **Workspace-scoped `cwd`**: optional `subdir` is canonicalized and verified to stay strictly
//!   inside `project_root` (no `..` traversal or escaping symlinks).
//! - **Disabled in Office/Desk mode and read-only Plan mode**.
//! - **Full audit trail**: every approved or denied request is logged to the Safety feed.

use std::future::Future;
use std::path::{Component, Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use entropy::{ApprovalPolicy, OutputCallback, ToolProvider, repair_tool_arguments};
use serde::Deserialize;
use serde_json::{Value, json};
use superviser_core::sandbox::seatbelt;
use superviser_guard::Verdict;
use tokio::sync::watch;

use crate::events::{AppEvent, ChatEvent, EventBus, UserQuestionItem};
use crate::mcp_rpc::{
    McpHttpResponse, McpParseOutcome, mcp_err, mcp_ok, mcp_tool_text, negotiate_protocol_version,
    parse_mcp_request, resolve_capability_session_id, verify_project_capability,
};
use crate::state::{App, McpEndpointKind};

pub const TOOL_MAC_COMPILER: &str = "mac_compiler";

const MAX_COMMAND_LEN: usize = 4096;
const MAX_OUTPUT_BYTES: usize = 128 * 1024;
const DEFAULT_TIMEOUT_SECS: u64 = 300;
const MIN_TIMEOUT_SECS: u64 = 5;
const MAX_TIMEOUT_SECS: u64 = 600;

#[derive(Debug, Deserialize)]
struct MacCompilerArgs {
    command: String,
    #[serde(default)]
    reason: Option<String>,
    #[serde(default)]
    subdir: Option<String>,
    #[serde(default)]
    timeout_secs: Option<u64>,
}

/// Result of executing a user-approved macOS host build command.
#[derive(Debug, Clone)]
pub struct HostBuildResult {
    pub exit_code: i32,
    pub output: String,
    pub truncated: bool,
    pub timed_out: bool,
    pub cancelled: bool,
    pub elapsed_ms: u64,
}

/// JSON Schema definition for `mac_compiler` (shared between Entropy built-in and MCP).
pub fn mac_compiler_tool_definition() -> Value {
    json!({
        "type": "function",
        "function": {
            "name": TOOL_MAC_COMPILER,
            "description": "Request the user to run a macOS-native build, compile, or test command (such as `xcodebuild`, `swift build`, `swift test`, or macOS `cargo build`) directly on the macOS host while keeping the agent inside its isolated Linux VM/sandbox. Always prompts the user for explicit approval before executing.",
            "parameters": {
                "type": "object",
                "properties": {
                    "command": {
                        "type": "string",
                        "description": "Exact shell command to request on the macOS host (e.g. `swift build`, `xcodebuild -scheme App build`, `cargo check`)."
                    },
                    "reason": {
                        "type": "string",
                        "description": "Short explanation shown to the user describing why this host compile/test command is needed."
                    },
                    "subdir": {
                        "type": "string",
                        "description": "Optional relative subdirectory inside the project root where the command should run."
                    },
                    "timeout_secs": {
                        "type": "integer",
                        "description": "Optional timeout in seconds (5..=600, default 300)."
                    }
                },
                "required": ["command"]
            }
        }
    })
}

/// Validates and resolves `subdir` strictly beneath `project_root`, rejecting absolute paths,
/// parent traversal (`..`), and escaping symlinks.
pub fn resolve_host_build_cwd(project_root: &Path, subdir: Option<&str>) -> anyhow::Result<PathBuf> {
    let canon_root = std::fs::canonicalize(project_root)
        .with_context(|| format!("project folder {} does not exist", project_root.display()))?;
    let Some(raw) = subdir.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(canon_root);
    };
    let rel = Path::new(raw);
    if rel.is_absolute() {
        bail!("subdir `{raw}` must be relative to the project root");
    }
    for comp in rel.components() {
        match comp {
            Component::Normal(_) | Component::CurDir => {}
            _ => bail!("subdir `{raw}` may not traverse outside the project root"),
        }
    }
    let joined = canon_root.join(rel);
    let canon_sub = std::fs::canonicalize(&joined)
        .with_context(|| format!("subdir `{raw}` does not exist inside project"))?;
    anyhow::ensure!(
        canon_sub.starts_with(&canon_root),
        "subdir `{raw}` resolves outside the project root"
    );
    anyhow::ensure!(canon_sub.is_dir(), "subdir `{raw}` is not a directory");
    Ok(canon_sub)
}

/// Validates raw `mac_compiler` command input.
pub fn validate_host_build_command(command: &str) -> anyhow::Result<String> {
    let trimmed = command.trim();
    anyhow::ensure!(!trimmed.is_empty(), "command must not be empty");
    anyhow::ensure!(
        trimmed.len() <= MAX_COMMAND_LEN,
        "command exceeds maximum length ({MAX_COMMAND_LEN} bytes)"
    );
    anyhow::ensure!(!trimmed.contains('\0'), "command contains NUL byte");
    Ok(trimmed.to_string())
}

/// Executes a user-approved command directly on the macOS host inside `cwd` with the user's
/// login-shell `PATH` (so Xcode, Swift, Cargo, Homebrew, etc. work natively).
pub async fn execute_host_build_command(
    cwd: &Path,
    command: &str,
    timeout_secs: u64,
    mut cancel: Option<watch::Receiver<bool>>,
    on_output: Option<OutputCallback>,
) -> anyhow::Result<HostBuildResult> {
    let started = Instant::now();
    let timeout = Duration::from_secs(timeout_secs.clamp(MIN_TIMEOUT_SECS, MAX_TIMEOUT_SECS));

    let mut std_cmd = std::process::Command::new("/bin/zsh");
    std_cmd
        .args(["-c", command])
        .current_dir(cwd)
        .env("PATH", seatbelt::login_path());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        std_cmd.process_group(0);
    }

    let mut child = tokio::process::Command::from(std_cmd)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .context("failed to spawn macOS host build shell")?;
    let pid = child.id();

    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let buf = Arc::new(Mutex::new((Vec::<u8>::new(), false)));

    let spawn_drain = |pipe: Option<Box<dyn tokio::io::AsyncRead + Send + Unpin>>,
                       buf: Arc<Mutex<(Vec<u8>, bool)>>,
                       cb: Option<OutputCallback>| {
        tokio::spawn(async move {
            use tokio::io::AsyncReadExt;
            let Some(mut r) = pipe else { return };
            let mut chunk = [0u8; 4096];
            loop {
                match r.read(&mut chunk).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        let slice = &chunk[..n];
                        if let Some(ref f) = cb {
                            f(&String::from_utf8_lossy(slice));
                        }
                        let mut guard = buf.lock().unwrap_or_else(|e| e.into_inner());
                        let rem = MAX_OUTPUT_BYTES.saturating_sub(guard.0.len());
                        if rem > 0 {
                            let take = rem.min(n);
                            guard.0.extend_from_slice(&slice[..take]);
                            if take < n {
                                guard.1 = true;
                            }
                        } else {
                            guard.1 = true;
                        }
                    }
                }
            }
        })
    };

    let out_task = spawn_drain(
        stdout.map(|s| Box::new(s) as Box<dyn tokio::io::AsyncRead + Send + Unpin>),
        buf.clone(),
        on_output.clone(),
    );
    let err_task = spawn_drain(
        stderr.map(|s| Box::new(s) as Box<dyn tokio::io::AsyncRead + Send + Unpin>),
        buf.clone(),
        on_output,
    );

    let mut timed_out = false;
    let mut cancelled = false;
    let exit_code = tokio::select! {
        status = child.wait() => {
            match status {
                Ok(s) => s.code().unwrap_or(-1),
                Err(_) => -1,
            }
        }
        _ = tokio::time::sleep(timeout) => {
            timed_out = true;
            kill_process_group(pid);
            let _ = child.start_kill();
            let _ = child.wait().await;
            124
        }
        _ = async {
            if let Some(ref mut rx) = cancel {
                let _ = rx.wait_for(|&c| c).await;
            } else {
                std::future::pending::<()>().await;
            }
        } => {
            cancelled = true;
            kill_process_group(pid);
            let _ = child.start_kill();
            let _ = child.wait().await;
            130
        }
    };

    let _ = tokio::time::timeout(Duration::from_secs(2), out_task).await;
    let _ = tokio::time::timeout(Duration::from_secs(2), err_task).await;

    let (raw, truncated) = {
        let guard = buf.lock().unwrap_or_else(|e| e.into_inner());
        (guard.0.clone(), guard.1)
    };
    Ok(HostBuildResult {
        exit_code,
        output: String::from_utf8_lossy(&raw).into_owned(),
        truncated,
        timed_out,
        cancelled,
        elapsed_ms: started.elapsed().as_millis() as u64,
    })
}

fn kill_process_group(pid: Option<u32>) {
    #[cfg(unix)]
    if let Some(p) = pid
        && p != 0
    {
        let pgid = format!("-{p}");
        let _ = std::process::Command::new("/bin/kill")
            .args(["-TERM", &pgid])
            .status();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(500));
            let _ = std::process::Command::new("/bin/kill")
                .args(["-KILL", &pgid])
                .status();
        });
    }
    #[cfg(not(unix))]
    let _ = pid;
}

fn format_host_build_output(cwd: &Path, command: &str, res: &HostBuildResult) -> String {
    let mut header = format!(
        "macOS host command completed (exit {}, {:.1}s)\nFolder: {}\nCommand: {}\n",
        res.exit_code,
        res.elapsed_ms as f64 / 1000.0,
        cwd.display(),
        command
    );
    if res.timed_out {
        header.push_str("Status: timed out\n");
    } else if res.cancelled {
        header.push_str("Status: cancelled\n");
    }
    if res.truncated {
        header.push_str("(output truncated to 128 KiB)\n");
    }
    header.push('\n');
    header.push_str(&res.output);
    header
}

/// Interactive confirmation callback wired by `agent.rs` onto Chat's `UserQuestion` card so
/// `mac_compiler` ALWAYS prompts the user directly (even under `Approvals::Never` or Session
/// auto-approve).
pub type HostBuildConfirmFn = Arc<
    dyn Fn(
            String,
            Vec<UserQuestionItem>,
            watch::Receiver<bool>,
        ) -> Pin<Box<dyn Future<Output = String> + Send>>
        + Send
        + Sync,
>;

/// Built-in Entropy [`ToolProvider`] exposing `mac_compiler` on macOS Develop projects.
pub struct MacCompilerToolProvider {
    app: Arc<App>,
    project_name: String,
    project_root: PathBuf,
    bus: EventBus,
    chat_id: String,
    confirm: HostBuildConfirmFn,
}

impl MacCompilerToolProvider {
    pub fn new(
        app: Arc<App>,
        project_name: String,
        project_root: PathBuf,
        bus: EventBus,
        chat_id: String,
        confirm: HostBuildConfirmFn,
    ) -> Self {
        Self {
            app,
            project_name,
            project_root,
            bus,
            chat_id,
            confirm,
        }
    }
}

fn user_approved_host_build(answer_json: &str) -> bool {
    let Ok(val) = serde_json::from_str::<Value>(answer_json) else {
        return false;
    };
    if val.get("skipped").and_then(Value::as_bool) == Some(true)
        || val.get("cancelled").and_then(Value::as_bool) == Some(true)
    {
        return false;
    }
    if let Some(answers) = val.get("answers").and_then(Value::as_array) {
        return answers.iter().any(|item| {
            item.get("selected")
                .and_then(Value::as_array)
                .is_some_and(|sel| {
                    sel.iter()
                        .filter_map(Value::as_str)
                        .any(|s| s.eq_ignore_ascii_case("Run on macOS host"))
                })
                || item
                    .as_str()
                    .is_some_and(|s| s.eq_ignore_ascii_case("Run on macOS host"))
        });
    }
    false
}

impl ToolProvider for MacCompilerToolProvider {
    fn definitions(&self) -> Vec<Value> {
        vec![mac_compiler_tool_definition()]
    }

    fn handles(&self, name: &str) -> bool {
        name == TOOL_MAC_COMPILER
    }

    // Confirmation is enforced unconditionally inside `run()` via an explicit interactive Chat
    // card so `Approvals::Never` or Session auto-approve can never bypass user consent.
    fn needs_approval(&self, _name: &str, _policy: ApprovalPolicy) -> bool {
        false
    }

    fn run(
        &self,
        _name: &str,
        arguments: &str,
        cancel: watch::Receiver<bool>,
        on_output: Option<OutputCallback>,
    ) -> Pin<Box<dyn Future<Output = String> + Send + '_>> {
        let raw_args = arguments.to_string();
        Box::pin(async move {
            let repaired = repair_tool_arguments(&raw_args);
            let parsed: MacCompilerArgs = match serde_json::from_str(&repaired) {
                Ok(v) => v,
                Err(e) => return format!("Invalid mac_compiler arguments: {e}"),
            };
            let command = match validate_host_build_command(&parsed.command) {
                Ok(c) => c,
                Err(e) => return format!("Invalid mac_compiler command: {e}"),
            };
            let cwd = match resolve_host_build_cwd(&self.project_root, parsed.subdir.as_deref()) {
                Ok(c) => c,
                Err(e) => return format!("Invalid mac_compiler directory: {e}"),
            };
            let timeout_secs = parsed
                .timeout_secs
                .unwrap_or(DEFAULT_TIMEOUT_SECS)
                .clamp(MIN_TIMEOUT_SECS, MAX_TIMEOUT_SECS);
            let reason_line = parsed
                .reason
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|r| format!("\nReason: {r}"))
                .unwrap_or_default();

            let question = UserQuestionItem {
                question: format!(
                    "Run macOS host build command?\nCommand: {command}\nFolder: {}{reason_line}",
                    cwd.display()
                ),
                options: vec!["Run on macOS host".into(), "Deny".into()],
                multi_select: false,
            };

            let answer = (self.confirm)(
                self.chat_id.clone(),
                vec![question],
                cancel.clone(),
            )
            .await;

            if !user_approved_host_build(&answer) {
                self.app.record_security_alert(
                    Verdict::Blocked,
                    TOOL_MAC_COMPILER,
                    command.clone(),
                    "User declined macOS host build request".into(),
                    Some(self.project_name.clone()),
                    "host-build",
                );
                return "User declined the macOS host build request. Command was not run.".into();
            }

            self.app.record_security_alert(
                Verdict::Passed,
                TOOL_MAC_COMPILER,
                command.clone(),
                format!("User approved macOS host build in {}", cwd.display()),
                Some(self.project_name.clone()),
                "host-build",
            );
            self.bus.emit(AppEvent::Chat(ChatEvent::Notice {
                chat: self.chat_id.clone(),
                text: format!("Running approved macOS host command: `{command}`"),
            }));

            match execute_host_build_command(&cwd, &command, timeout_secs, Some(cancel), on_output)
                .await
            {
                Ok(res) => format_host_build_output(&cwd, &command, &res),
                Err(e) => format!("Failed to run macOS host command: {e:#}"),
            }
        })
    }
}

/// Handles stateless Streamable HTTP MCP JSON-RPC requests for `/projects/<id>/host-build/mcp`.
///
/// Requires BOTH a valid host-issued `McpEndpointKind::HostBuild` capability token AND a
/// single-use explicit user approval grant recorded when the user approves `mac_compiler` in Chat.
pub async fn handle_host_build_mcp_jsonrpc(
    app: &Arc<App>,
    project_id: Option<&str>,
    _path_and_query: &str,
    presented_token: Option<&str>,
    body: &[u8],
) -> McpHttpResponse {
    let (pid, cap) = match verify_project_capability(
        app,
        McpEndpointKind::HostBuild,
        "/host-build/mcp",
        project_id,
        presented_token,
    ) {
        Ok(v) => v,
        Err(resp) => return resp,
    };

    let req = match parse_mcp_request(body, true) {
        McpParseOutcome::Request(r) => r,
        McpParseOutcome::Response(resp) => return resp,
    };

    let Some(project) = app.project(&pid) else {
        return mcp_err(&req.id, -32000, "Project no longer exists.");
    };
    if project.prefers_desk_mode() || !project.allows("commands") {
        return mcp_err(
            &req.id,
            -32000,
            "mac_compiler is unavailable in Office/Desk mode or when commands are disabled.",
        );
    }

    match req.method.as_str() {
        "initialize" => {
            let version = negotiate_protocol_version(&req.params, "2025-03-26");
            mcp_ok(
                &req.id,
                json!({
                    "protocolVersion": version,
                    "capabilities": { "tools": {} },
                    "serverInfo": {
                        "name": "superviser-host-build",
                        "version": env!("CARGO_PKG_VERSION")
                    }
                }),
            )
        }
        "ping" => mcp_ok(&req.id, json!({})),
        "tools/list" => {
            let schema = mac_compiler_tool_definition();
            mcp_ok(
                &req.id,
                json!({
                    "tools": [{
                        "name": TOOL_MAC_COMPILER,
                        "description": schema["function"]["description"],
                        "inputSchema": schema["function"]["parameters"]
                    }]
                }),
            )
        }
        "tools/call" => {
            let tool_name = req
                .params
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("");
            if tool_name != TOOL_MAC_COMPILER {
                return mcp_err(&req.id, -32602, format!("Unknown tool `{tool_name}`"));
            }

            // Require an explicit user approval grant recorded by Chat's ACP permission prompt
            // (never auto-approved, even for trusted host clients or `Approvals::Never`).
            let session_id = resolve_capability_session_id(app, &cap, &pid);
            let approved = app.mcp_caps.consume_approval(
                &pid,
                &session_id,
                TOOL_MAC_COMPILER,
                Some(pid.as_str()),
                true,
            );
            if !approved {
                app.record_security_alert(
                    Verdict::Blocked,
                    TOOL_MAC_COMPILER,
                    "MCP call without explicit user approval".into(),
                    "mac_compiler requires explicit user approval in Chat for every invocation"
                        .into(),
                    Some(project.name.clone()),
                    "host-build-mcp",
                );
                return mcp_tool_text(
                    &req.id,
                    "Blocked: mac_compiler requires explicit user approval in Chat before running on the macOS host.",
                    true,
                );
            }

            let args_val = req.params.get("arguments").cloned().unwrap_or_else(|| json!({}));
            let parsed: MacCompilerArgs = match serde_json::from_value(args_val) {
                Ok(v) => v,
                Err(e) => return mcp_tool_text(&req.id, format!("Invalid arguments: {e}"), true),
            };
            let command = match validate_host_build_command(&parsed.command) {
                Ok(c) => c,
                Err(e) => return mcp_tool_text(&req.id, format!("Invalid command: {e}"), true),
            };
            let root = app
                .chat_worktree(&pid, &session_id)
                .map(|w| w.path)
                .filter(|p| p.is_dir())
                .unwrap_or_else(|| project.main().to_path_buf());
            let cwd = match resolve_host_build_cwd(&root, parsed.subdir.as_deref()) {
                Ok(c) => c,
                Err(e) => return mcp_tool_text(&req.id, format!("Invalid directory: {e}"), true),
            };
            let timeout_secs = parsed
                .timeout_secs
                .unwrap_or(DEFAULT_TIMEOUT_SECS)
                .clamp(MIN_TIMEOUT_SECS, MAX_TIMEOUT_SECS);

            app.record_security_alert(
                Verdict::Passed,
                TOOL_MAC_COMPILER,
                command.clone(),
                format!("User approved macOS host build via MCP in {}", cwd.display()),
                Some(project.name.clone()),
                "host-build-mcp",
            );

            match execute_host_build_command(&cwd, &command, timeout_secs, None, None).await {
                Ok(res) => {
                    let is_err = res.exit_code != 0 || res.timed_out || res.cancelled;
                    mcp_tool_text(
                        &req.id,
                        format_host_build_output(&cwd, &command, &res),
                        is_err,
                    )
                }
                Err(e) => mcp_tool_text(
                    &req.id,
                    format!("Failed to run macOS host command: {e:#}"),
                    true,
                ),
            }
        }
        other => mcp_err(&req.id, -32601, format!("Method not found: {other}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_subdir_strictly_within_project_root() {
        let dir = std::env::temp_dir().join(format!("superviser-host-build-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let root = dir.join("proj");
        let sub = root.join("ios");
        let outside = dir.join("outside");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::create_dir_all(&outside).unwrap();

        assert_eq!(
            resolve_host_build_cwd(&root, None).unwrap(),
            std::fs::canonicalize(&root).unwrap()
        );
        assert_eq!(
            resolve_host_build_cwd(&root, Some("ios")).unwrap(),
            std::fs::canonicalize(&sub).unwrap()
        );
        assert!(resolve_host_build_cwd(&root, Some("../outside")).is_err());
        assert!(resolve_host_build_cwd(&root, Some("/tmp")).is_err());

        #[cfg(unix)]
        {
            let link = root.join("escape");
            std::os::unix::fs::symlink(&outside, &link).unwrap();
            assert!(resolve_host_build_cwd(&root, Some("escape")).is_err());
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parses_user_approval_card_response_strictly() {
        assert!(user_approved_host_build(
            r#"{"answers":[{"selected":["Run on macOS host"]}]}"#
        ));
        assert!(!user_approved_host_build(
            r#"{"answers":[{"selected":["Deny"]}]}"#
        ));
        assert!(!user_approved_host_build(r#"{"skipped":true}"#));
        assert!(!user_approved_host_build(r#"{"cancelled":true}"#));
        assert!(!user_approved_host_build("not json"));
    }

    #[test]
    fn validates_host_build_command_inputs() {
        assert!(validate_host_build_command("   ").is_err());
        assert!(validate_host_build_command("echo \0 bad").is_err());
        assert_eq!(
            validate_host_build_command("  swift build  ").unwrap(),
            "swift build"
        );
    }
}
