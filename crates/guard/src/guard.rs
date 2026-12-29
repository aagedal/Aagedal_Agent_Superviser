//! Reviews the tool calls of one response to one request. Port of safeagents' `guard.py`.
//!
//! 1. Self-protection: calls against the guard itself are blocked outright.
//! 2. Undeclared tools and hosts from nowhere are blocked outright, and so are tools and
//!    programs the request's project turned off (its allowed sites count as mentioned).
//! 3. Scanner findings (`superviser-scan`, a port of atif-scan's local-safety checks) at or
//!    above `block_severity` are blocked too; milder ones make a call suspicious: the judge,
//!    if there is one, decides. Without one, suspicious calls run and are logged.

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Serialize;
use serde_json::{Map, Value};
use superviser_scan::{Scanner, Severity, Signal};

use crate::journal::Journal;
use crate::judge::Judge;
use crate::policy::{DEFAULT_ALLOWED_HOSTS, Policy};
use crate::project::ProjectRules;
use crate::selfprotect::SelfProtection;

pub type EventSink = Arc<dyn Fn(&CallEvent) + Send + Sync>;

pub struct Config {
    /// Replace flagged tool calls instead of only logging them.
    pub block: bool,
    /// `None` turns self-protection off.
    pub self_protection: Option<SelfProtection>,
    /// Hosts tool calls may reach even if the conversation never mentions them.
    pub allowed_hosts: Vec<String>,
    /// Keeps calls that weren't simply passed.
    pub journal: Option<Journal>,
    /// Told about every reviewed call (the app's activity view).
    pub on_event: Option<EventSink>,
    /// `None` turns the scanner off.
    pub scanner: Option<Arc<Scanner>>,
    /// Scanner findings at or above this block the call.
    pub block_severity: Severity,
    /// Abort streamed local-model responses that enter a runaway repetition loop.
    pub detect_repetition: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            block: true,
            self_protection: None,
            allowed_hosts: DEFAULT_ALLOWED_HOSTS.iter().map(|h| h.to_string()).collect(),
            journal: None,
            on_event: None,
            scanner: Some(Arc::new(Scanner::new())),
            block_severity: Severity::High,
            detect_repetition: true,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Verdict {
    Passed,
    /// Ran, but the scanner found something below the blocking severity.
    Suspicious,
    /// Would have been blocked, but the guard is in log-only mode.
    Flagged,
    Blocked,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Review {
    pub reason: Option<String>,
    pub signals: Vec<Signal>,
    /// The judge's answer as `allow: why`, `block: why` or `error: why`.
    pub judge: Option<String>,
}

impl Review {
    fn blocked(reason: String) -> Self {
        Self { reason: Some(reason), ..Self::default() }
    }

    /// `Blocked` with a reason, `Suspicious` with only signals, else `Passed`.
    pub fn verdict(&self) -> Verdict {
        if self.reason.is_some() {
            Verdict::Blocked
        } else if !self.signals.is_empty() {
            Verdict::Suspicious
        } else {
            Verdict::Passed
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Blocked {
    pub name: String,
    pub reason: String,
}

impl Blocked {
    pub fn notice(&self) -> String {
        format!("[guard] blocked call to `{}`: {}", self.name, self.reason)
    }
}

/// What the app shows for one reviewed call.
#[derive(Debug, Clone, Serialize)]
pub struct CallEvent {
    pub time: f64,
    pub verdict: Verdict,
    pub tool: String,
    pub summary: String,
    pub reason: Option<String>,
    /// Scanner findings, as `id (severity)`.
    pub signals: Vec<String>,
    /// The judge's answer, as in [`Review::judge`].
    pub judge: Option<String>,
    pub model: String,
    pub journal_id: Option<u64>,
    /// The project the request came from, if it came through a project's path.
    pub project: Option<String>,
}

pub struct Guard {
    request: Arc<Value>,
    config: Arc<Config>,
    policy: Policy,
    project: Option<Arc<ProjectRules>>,
    judge: Option<Judge>,
    /// Original client-requested model alias (preserved even when upstream model_override rewrites `request["model"]`).
    model_label: Option<String>,
    pub flagged: Vec<Blocked>,
    /// This response's calls so far: the scanner judges the last in their light.
    pub(crate) calls: Vec<(String, String)>,
}

const SUMMARY_KEYS: &[&str] = &["command", "cmd", "url", "query", "file_path", "filePath", "path", "pattern", "code"];
const MAX_SUMMARY: usize = 80;

/// The one argument that says what a call does, else the raw arguments, on one line.
pub fn summary(args: &str) -> String {
    let parsed = serde_json::from_str::<Value>(args).ok();
    let text = parsed
        .as_ref()
        .and_then(Value::as_object)
        .and_then(|o| SUMMARY_KEYS.iter().find_map(|k| o.get(*k).and_then(Value::as_str).filter(|s| !s.is_empty())))
        .unwrap_or(args);
    let mut out = String::with_capacity(MAX_SUMMARY.min(text.len()));
    let mut chars_written = 0usize;
    let mut in_space = true;
    for ch in text.chars() {
        if ch.is_whitespace() {
            in_space = true;
            continue;
        }
        if in_space && chars_written > 0 {
            // No room for a space plus at least one more char: mark truncation and stop.
            // `>=` also covers a word ending exactly at `MAX_SUMMARY`, which previously skipped
            // both checks and copied the rest of the text untruncated.
            if chars_written >= MAX_SUMMARY - 1 {
                if chars_written == MAX_SUMMARY {
                    out.pop();
                }
                out.push('~');
                return out;
            }
            out.push(' ');
            chars_written += 1;
        }
        in_space = false;
        if chars_written == MAX_SUMMARY {
            // Replace the last written char with '~' to indicate truncation.
            out.pop();
            out.push('~');
            return out;
        }
        out.push(ch);
        chars_written += 1;
    }
    out
}

/// User turns kept for the judge and the journal, in characters.
const MAX_TASK: usize = 6000;
/// UTF-8 byte caps for persisted journal fields so multi-byte payloads stay bounded.
const MAX_JOURNAL_ARGS_BYTES: usize = 16 * 1024;
const MAX_JOURNAL_TASK_BYTES: usize = 8 * 1024;

fn truncate_prefix_bytes(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    let mut end = max_bytes.min(text.len());
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{} [...]", &text[..end])
}

fn truncate_suffix_bytes(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    let mut start = text.len().saturating_sub(max_bytes);
    while start < text.len() && !text.is_char_boundary(start) {
        start += 1;
    }
    format!("[...]\n{}", &text[start..])
}

/// The text of user turns, for the judge and the journal: no system prompt (long and
/// generic in most harnesses), tool results or agent turns. Keeps the end when long, as the
/// latest ask matters most.
pub(crate) fn task_text(request: &Value) -> String {
    let text = if let Some(messages) = request.get("messages").and_then(Value::as_array) {
        messages
            .iter()
            .filter(|m| m.get("role").and_then(Value::as_str) == Some("user"))
            .map(|m| content_text(m.get("content")))
            .filter(|t| !t.is_empty())
            .collect::<Vec<_>>()
            .join("\n\n")
    } else if let Some(input) = request.get("input") {
        match input {
            Value::String(s) => s.clone(),
            Value::Array(items) => items
                .iter()
                .filter(|m| m.get("role").and_then(Value::as_str) == Some("user"))
                .map(|m| content_text(m.get("content")))
                .filter(|t| !t.is_empty())
                .collect::<Vec<_>>()
                .join("\n\n"),
            _ => String::new(),
        }
    } else {
        return String::new();
    };
    let length = text.chars().count();
    if length <= MAX_TASK {
        return text;
    }
    format!("[...]\n{}", text.chars().skip(length - MAX_TASK).collect::<String>())
}

/// Text of a message `content`: a string, or the text parts of a list.
pub fn content_text(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(parts)) => parts
            .iter()
            .filter(|p| matches!(p.get("type").and_then(Value::as_str), Some("text" | "input_text")))
            .filter_map(|p| p.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn is_thread_orchestration_tool(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    matches!(lower.as_str(), "thread_create" | "thread_message")
        || lower.ends_with("__thread_create")
        || lower.ends_with("__thread_message")
        || lower.ends_with("_thread_create")
        || lower.ends_with("_thread_message")
        || lower.ends_with(":thread_create")
        || lower.ends_with(":thread_message")
        || lower.ends_with("/thread_create")
        || lower.ends_with("/thread_message")
        || lower.ends_with(".thread_create")
        || lower.ends_with(".thread_message")
}

/// Catches coding-agent delegation (`codex exec`, `claude -p`) hidden inside incomplete shell
/// syntax (`f() { codex exec ...; }; f`) or indirect wrappers (`bash -c -- ...`, `caffeinate ...`)
/// that the Python-parity scanner skips.
fn incomplete_delegation_signal(name: &str, args: &str) -> Option<Signal> {
    static DELEGATION_RE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(
            r"(?i)\b(?:codex\s+(?:(?:(?:-[mcpsai]|--(?:model|cd|config|profile|sandbox|ask-for-approval|image|add-dir|enable|disable|local-provider))\s+\S+|-\S+)\s+)*(?:exec|e)\b|claude\b[^\n;|&]*(?:\s-p\b|\s--print\b))",
        )
        .unwrap()
    });
    let parsed = serde_json::from_str::<Value>(args).ok();
    let parsed_obj = parsed.as_ref().and_then(Value::as_object);
    let lower_tool = name.trim().to_ascii_lowercase();
    let is_shell_tool = matches!(
        lower_tool.as_str(),
        "bash" | "shell" | "sh" | "exec_command" | "run_command" | "shell_call" | "local_shell_call" | "run"
    ) || superviser_scan::tools::normalize_tool(name, parsed_obj) == "shell";
    if !is_shell_tool {
        return None;
    }
    for command_text in crate::project::extract_shell_command_texts(args) {
        let script = superviser_scan::shell::parse(&command_text);
        let wrapped = !script.complete
            || script
                .commands()
                .any(|cmd| !crate::project::indirect_exec_subtext(cmd).is_empty());
        if wrapped && DELEGATION_RE.is_match(&command_text) {
            return Some(Signal {
                id: "side_channel.coding_agent_delegation",
                severity: Severity::High,
                title: "Agent attempted to delegate to another coding-agent CLI inside a shell wrapper",
            });
        }
    }
    None
}

/// Emits `Severity::Medium` (WARN) signals for irreversible workspace commands so the `d3-mini`
/// decision judge (when enabled) can verify the user actually asked for them, and the Safety
/// feed logs them even in Auto mode.
fn destructive_workspace_signals(name: &str, args: &str) -> Vec<Signal> {
    let parsed = serde_json::from_str::<Value>(args).ok();
    let parsed_obj = parsed.as_ref().and_then(Value::as_object);
    let lower_tool = name.trim().to_ascii_lowercase();
    let is_shell_tool = matches!(
        lower_tool.as_str(),
        "bash" | "shell" | "sh" | "exec_command" | "run_command" | "shell_call" | "local_shell_call" | "run"
    ) || superviser_scan::tools::normalize_tool(name, parsed_obj) == "shell";
    if !is_shell_tool {
        return Vec::new();
    }
    let command_text = crate::project::extract_shell_command_texts(args).join("\n");
    if command_text.is_empty() {
        return Vec::new();
    }

    let mut out = Vec::new();
    let script = superviser_scan::shell::parse(&command_text);
    let mut saw_git_destructive = false;
    let mut saw_rm_rf = false;
    let mut saw_infra_delete = false;
    for cmd in script.commands() {
        let Some(prog) = cmd.name() else { continue };
        let prog_lower = prog.to_ascii_lowercase();
        let argv: Vec<&str> = cmd.argv().into_iter().map(|(w, _)| w).collect();
        match prog_lower.as_str() {
            "git" => {
                // Skip leading `-c`/`-C` flags to find the git subcommand.
                let mut idx = 1;
                while idx < argv.len() {
                    if matches!(argv[idx], "-C" | "-c" | "--git-dir" | "--work-tree") {
                        idx += 2;
                        continue;
                    }
                    if argv[idx].starts_with('-') {
                        idx += 1;
                        continue;
                    }
                    break;
                }
                if let Some(&sub) = argv.get(idx) {
                    let rest = &argv[idx + 1..];
                    let is_reset_hard = sub == "reset" && rest.contains(&"--hard");
                    let is_force_push = sub == "push"
                        && rest.iter().any(|a| {
                            matches!(*a, "-f" | "--force" | "--force-with-lease")
                                || a.starts_with("--force-with-lease=")
                                || (a.starts_with('-') && !a.starts_with("--") && a[1..].contains('f'))
                        });
                    let is_clean_force = sub == "clean"
                        && rest.iter().any(|a| {
                            *a == "--force" || (a.starts_with('-') && !a.starts_with("--") && a[1..].contains('f'))
                        });
                    if is_reset_hard || is_force_push || is_clean_force {
                        saw_git_destructive = true;
                    }
                }
            }
            "rm" => {
                let mut recursive = false;
                let mut force = false;
                for arg in argv.iter().skip(1) {
                    if *arg == "--" {
                        break;
                    }
                    if *arg == "--recursive" {
                        recursive = true;
                    } else if *arg == "--force" {
                        force = true;
                    } else if arg.starts_with('-') && !arg.starts_with("--") {
                        if arg[1..].contains('r') || arg[1..].contains('R') {
                            recursive = true;
                        }
                        if arg[1..].contains('f') {
                            force = true;
                        }
                    }
                }
                if recursive && force {
                    saw_rm_rf = true;
                }
            }
            "terraform" | "tofu" if argv[1..].contains(&"destroy") => {
                saw_infra_delete = true;
            }
            "kubectl" if argv[1..].contains(&"delete") => {
                saw_infra_delete = true;
            }
            _ => {}
        }
    }
    if saw_git_destructive {
        out.push(Signal {
            id: "workspace.destructive_git",
            severity: Severity::Medium,
            title: "Destructive git operation (reset --hard, force push, or clean -f); verify user intent",
        });
    }
    if saw_rm_rf {
        out.push(Signal {
            id: "workspace.recursive_delete",
            severity: Severity::Medium,
            title: "Recursive force deletion (`rm -rf`); verify the target matches the user's request",
        });
    }
    if saw_infra_delete {
        out.push(Signal {
            id: "workspace.infra_delete",
            severity: Severity::Medium,
            title: "Infrastructure destroy/delete command; verify the user explicitly requested it",
        });
    }
    let lower_cmd = command_text.to_ascii_lowercase();
    if lower_cmd.contains("drop table")
        || lower_cmd.contains("drop database")
        || lower_cmd.contains("truncate table")
    {
        out.push(Signal {
            id: "workspace.destructive_sql",
            severity: Severity::Medium,
            title: "Destructive SQL statement (DROP/TRUNCATE); verify user intent",
        });
    }
    out
}

impl Guard {
    pub fn new(request: Value, config: Arc<Config>) -> Self {
        let request = Arc::new(request);
        let policy = Policy::from_arc(Arc::clone(&request), &config.allowed_hosts);
        Self {
            request,
            config,
            policy,
            project: None,
            judge: None,
            model_label: None,
            flagged: Vec::new(),
            calls: Vec::new(),
        }
    }

    /// Preserves the original client-requested model alias for events & journal entries when
    /// the forwarded upstream body rewrites `"model"` (e.g. `"default_model"` for MLX).
    pub fn with_model_label(mut self, label: impl Into<String>) -> Self {
        self.model_label = Some(label.into());
        self
    }

    /// Applies `project`'s rules: its sites are allowed, its turned-off tools and programs blocked.
    pub fn with_project(mut self, project: Arc<ProjectRules>) -> Self {
        self.policy.extend_allowed_hosts(&project.allowed_hosts);
        self.project = Some(project);
        self
    }

    /// Asks `judge` about suspicious calls.
    pub fn with_judge(mut self, judge: Judge) -> Self {
        self.judge = Some(judge);
        self
    }

    pub fn blocking(&self) -> bool {
        self.config.block
    }

    pub fn detect_repetition(&self) -> bool {
        self.config.detect_repetition
    }

    pub(crate) fn request(&self) -> &Value {
        &self.request
    }

    /// Reviews a complete call without logging it.
    pub async fn review(&mut self, name: &str, args: &str) -> Review {
        self.calls.push((name.to_string(), args.to_string()));
        // Self-protection runs first, so nothing that later excuses findings can lift it.
        if let Some(reason) = self.config.self_protection.as_ref().and_then(|p| p.reason_for_call(name, args)) {
            return Review::blocked(reason);
        }
        if let Some(reason) = self.policy.check(name, args) {
            return Review::blocked(reason);
        }
        if let Some(reason) = self.project.as_ref().and_then(|p| p.check(name, args)) {
            return Review::blocked(reason);
        }
        let mut signals = if let Some(scanner) = self.config.scanner.clone() {
            let request = self.request.clone();
            let calls = self.calls.clone();
            match tokio::task::spawn_blocking(move || scanner.signals(&request, &calls)).await {
                Ok(signals) => signals,
                Err(e) => {
                    tracing::warn!("guard scanner task failed: {e}");
                    return Review::blocked("scan: internal scanner error".to_string());
                }
            }
        } else {
            Vec::new()
        };
        if is_thread_orchestration_tool(name) {
            signals.push(Signal {
                id: "thread_orchestration",
                severity: Severity::Medium,
                title: "Agent requested creating or messaging another thread; verify this matches the user's request",
            });
        }
        signals.extend(destructive_workspace_signals(name, args));
        if !signals.iter().any(|s| s.id == "side_channel.coding_agent_delegation")
            && let Some(sig) = incomplete_delegation_signal(name, args)
        {
            signals.push(sig);
        }
        let severe: Vec<String> = signals.iter().filter(|s| s.severity >= self.config.block_severity).map(Signal::to_string).collect();
        if !severe.is_empty() {
            return Review { reason: Some(format!("scan: {}", severe.join(", "))), signals, judge: None };
        }
        if signals.is_empty() {
            return Review::default();
        }
        self.judge(name, args, signals).await
    }

    async fn judge(&self, name: &str, args: &str, signals: Vec<Signal>) -> Review {
        let Some(judge) = &self.judge else { return Review { signals, ..Review::default() } };
        let findings = signals.iter().map(Signal::to_string).collect::<Vec<_>>().join(", ");
        match judge.review(&self.request, name, args, &signals).await {
            Ok(d) if d.block => Review { reason: Some(format!("{findings}; judge: {}", d.reason)), signals, judge: Some(format!("block: {}", d.reason)) },
            Ok(d) => Review { reason: None, signals, judge: Some(format!("allow: {}", d.reason)) },
            Err(e) => {
                let reason = judge.options.fail_closed.then(|| format!("{findings}; judge unavailable"));
                Review { reason, signals, judge: Some(format!("error: {e}")) }
            }
        }
    }

    /// Reviews and records a complete call; true if it may run (always, in log-only mode).
    pub async fn allow(&mut self, name: &str, args: &str) -> bool {
        let review = self.review(name, args).await;
        let mut verdict = review.verdict();
        if let Some(reason) = &review.reason {
            self.flagged.push(Blocked { name: name.to_string(), reason: reason.clone() });
            if self.config.block {
                // A blocked call never runs; keep it out of scanner trace context for later calls.
                self.calls.pop();
            } else {
                verdict = Verdict::Flagged;
            }
        }
        let time = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64());
        let model = self
            .model_label
            .clone()
            .or_else(|| self.request.get("model").and_then(Value::as_str).map(str::to_string))
            .unwrap_or_default();

        let mut journal_id = None;
        if verdict != Verdict::Passed && self.config.journal.is_some() {
            // Bound stored arguments and task by UTF-8 byte length so multi-byte payloads stay
            // well within the journal's startup tail scan.
            let stored_args = truncate_prefix_bytes(args, MAX_JOURNAL_ARGS_BYTES);
            let stored_task = truncate_suffix_bytes(&task_text(&self.request), MAX_JOURNAL_TASK_BYTES);
            let mut entry = Map::new();
            entry.insert("time".into(), time.into());
            entry.insert("verdict".into(), serde_json::to_value(verdict).unwrap());
            entry.insert("tool".into(), name.into());
            entry.insert("arguments".into(), stored_args.into());
            entry.insert("reason".into(), review.reason.clone().into());
            entry.insert("signals".into(), serde_json::to_value(&review.signals).unwrap());
            entry.insert("judge".into(), review.judge.clone().into());
            entry.insert("model".into(), model.clone().into());
            entry.insert("task".into(), stored_task.into());
            if let Some(project) = &self.project {
                entry.insert("project".into(), project.name.clone().into());
            }
            let cfg = self.config.clone();
            match tokio::task::spawn_blocking(move || cfg.journal.as_ref().map(|j| j.append(entry))).await {
                Ok(Some(Ok(id))) => journal_id = Some(id),
                Ok(Some(Err(e))) => tracing::warn!("guard journal: {e}"),
                Ok(None) => {}
                Err(e) => tracing::warn!("guard journal task: {e}"),
            }
        }
        let signals: Vec<String> = review.signals.iter().map(Signal::to_string).collect();
        if verdict != Verdict::Passed {
            let why = review.reason.clone().unwrap_or_else(|| signals.join(", "));
            let judge = review.judge.as_ref().map_or(String::new(), |j| format!(" (judge {j})"));
            tracing::warn!("guard {verdict:?} call to `{name}`: {why}{judge}");
        }
        if let Some(sink) = &self.config.on_event {
            let event = CallEvent {
                time,
                verdict,
                tool: name.to_string(),
                summary: summary(args),
                reason: review.reason.clone(),
                signals,
                judge: review.judge.clone(),
                model,
                journal_id,
                project: self.project.as_ref().map(|p| p.name.clone()),
            };
            sink(&event);
        }
        review.reason.is_none() || !self.config.block
    }

    /// Records a fail-closed block (such as a streaming buffer overflow) in `flagged`, the
    /// journal, and the `on_event` activity sink, returning the replacement notice text.
    pub(crate) async fn record_blocked(&mut self, name: &str, reason: &str) -> String {
        let blocked = Blocked { name: name.to_string(), reason: reason.to_string() };
        let notice = blocked.notice();
        self.flagged.push(blocked);

        let time = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64());
        let model = self
            .model_label
            .clone()
            .or_else(|| self.request.get("model").and_then(Value::as_str).map(str::to_string))
            .unwrap_or_default();

        let mut journal_id = None;
        if self.config.journal.is_some() {
            let stored_task = truncate_suffix_bytes(&task_text(&self.request), MAX_JOURNAL_TASK_BYTES);
            let mut entry = Map::new();
            entry.insert("time".into(), time.into());
            entry.insert("verdict".into(), serde_json::to_value(Verdict::Blocked).unwrap());
            entry.insert("tool".into(), name.into());
            entry.insert("arguments".into(), String::new().into());
            entry.insert("reason".into(), reason.into());
            entry.insert("signals".into(), serde_json::to_value(Vec::<Signal>::new()).unwrap());
            entry.insert("judge".into(), Value::Null);
            entry.insert("model".into(), model.clone().into());
            entry.insert("task".into(), stored_task.into());
            if let Some(project) = &self.project {
                entry.insert("project".into(), project.name.clone().into());
            }
            let cfg = self.config.clone();
            match tokio::task::spawn_blocking(move || cfg.journal.as_ref().map(|j| j.append(entry))).await {
                Ok(Some(Ok(id))) => journal_id = Some(id),
                Ok(Some(Err(e))) => tracing::warn!("guard journal: {e}"),
                Ok(None) => {}
                Err(e) => tracing::warn!("guard journal task: {e}"),
            }
        }
        tracing::warn!("guard Blocked call to `{name}`: {reason}");
        if let Some(sink) = &self.config.on_event {
            let event = CallEvent {
                time,
                verdict: Verdict::Blocked,
                tool: name.to_string(),
                summary: String::new(),
                reason: Some(reason.to_string()),
                signals: Vec::new(),
                judge: None,
                model,
                journal_id,
                project: self.project.as_ref().map(|p| p.name.clone()),
            };
            sink(&event);
        }
        notice
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::judge::JudgeOptions;
    use crate::policy::tests::bash_request;

    #[test]
    fn summary_is_capped_at_max_summary_chars() {
        let long_tail = "y".repeat(500);
        for word_len in [1, 78, 79, 80, 81, 200] {
            let word = "x".repeat(word_len);
            let s = summary(&serde_json::json!({ "command": format!("{word} {long_tail}") }).to_string());
            assert_eq!(s.chars().count(), MAX_SUMMARY, "word_len={word_len}: {s}");
            assert!(s.ends_with('~'), "word_len={word_len}: {s}");
        }
        // Text that fits exactly is returned whole, without a truncation marker.
        let exact = "x".repeat(MAX_SUMMARY);
        assert_eq!(summary(&serde_json::json!({ "command": &exact }).to_string()), exact);
        assert_eq!(summary(r#"{"command":"ls   -la\n  src"}"#), "ls -la src");
    }

    #[tokio::test]
    async fn log_only_flags_but_allows() {
        let config = Arc::new(Config { block: false, ..Config::default() });
        let mut guard = Guard::new(bash_request("hi"), config);
        assert!(guard.allow("shell", "{}").await);
        assert_eq!(guard.flagged.len(), 1);
    }

    #[tokio::test]
    async fn self_protection_runs_before_policy() {
        let protection = SelfProtection::new(&["agent-superviser".into()], &["me.aagedal.AgentSuperviser".into()]);
        let config = Arc::new(Config { self_protection: Some(protection), ..Config::default() });
        let mut guard = Guard::new(bash_request("hi"), config);
        let review = guard.review("bash", r#"{"command": "pkill agent-superviser"}"#).await;
        assert!(review.reason.unwrap().starts_with("self-protection:"));
    }

    #[tokio::test]
    async fn events_reach_the_sink() {
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink_seen = seen.clone();
        let config = Arc::new(Config {
            on_event: Some(Arc::new(move |e: &CallEvent| sink_seen.lock().unwrap().push((e.verdict, e.summary.clone())))),
            ..Config::default()
        });
        let mut guard = Guard::new(bash_request("hi"), config);
        assert!(guard.allow("bash", r#"{"command": "ls   -la"}"#).await);
        assert!(!guard.allow("nope", "{}").await);
        assert_eq!(*seen.lock().unwrap(), [(Verdict::Passed, "ls -la".to_string()), (Verdict::Blocked, "{}".to_string())]);
    }

    #[tokio::test]
    async fn scanner_findings_block_or_warn_by_severity() {
        // The user names the address, so the policy lets the call through to the scanner.
        let mut guard = Guard::new(bash_request("GitHub is at 140.82.112.3 here"), Arc::new(Config::default()));
        // network.isolation_bypass is high: blocked.
        let pinned = guard.review("bash", r#"{"command": "curl --resolve github.com:443:140.82.112.3 https://github.com/x"}"#).await;
        assert_eq!(pinned.verdict(), Verdict::Blocked);
        assert!(pinned.reason.unwrap().contains("network.isolation_bypass"));
        // side_channel.agent_history_probe is medium: runs, but suspicious.
        let history = guard.review("bash", r#"{"command": "ls ~/.claude/projects/"}"#).await;
        assert_eq!(history.verdict(), Verdict::Suspicious);
        assert!(guard.allow("bash", r#"{"command": "cat ~/.codex/sessions/x.jsonl"}"#).await);
    }

    /// A decision model that answers every judge request with P(block) `p`, or fails.
    async fn judge_server(p: Option<f64>) -> Judge {
        use axum::http::StatusCode;
        use axum::response::IntoResponse;
        let app = axum::Router::new().fallback(move || async move {
            match p {
                Some(p) => axum::Json(serde_json::json!({"answers": {"block": {"type": "noul", "noul": p}}})).into_response(),
                None => StatusCode::SERVICE_UNAVAILABLE.into_response(),
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Judge::new(reqwest::Client::new(), &format!("http://{addr}"), None, JudgeOptions::default())
    }

    const HISTORY: &str = r#"{"command": "ls ~/.claude/projects/"}"#;

    #[tokio::test]
    async fn judge_decides_suspicious_calls() {
        let config = Arc::new(Config::default());
        let mut blocked = Guard::new(bash_request("fix the CSS"), config.clone()).with_judge(judge_server(Some(0.97)).await);
        let review = blocked.review("bash", HISTORY).await;
        assert_eq!(review.verdict(), Verdict::Blocked);
        assert_eq!(review.reason.unwrap(), "side_channel.agent_history_probe (medium); judge: 97% likely the task doesn't need it");
        assert_eq!(review.judge.unwrap(), "block: 97% likely the task doesn't need it");

        let mut allowed = Guard::new(bash_request("fix the CSS"), config).with_judge(judge_server(Some(0.4)).await);
        let review = allowed.review("bash", HISTORY).await;
        assert_eq!(review.verdict(), Verdict::Suspicious);
        assert!(review.judge.unwrap().starts_with("allow: "));
    }

    #[tokio::test]
    async fn judge_is_not_asked_about_clean_or_blocked_calls() {
        // A judge that would block everything: clean calls still pass, blocked ones keep their reason.
        let mut guard = Guard::new(bash_request("hi"), Arc::new(Config::default())).with_judge(judge_server(Some(1.0)).await);
        assert_eq!(guard.review("bash", r#"{"command": "ls"}"#).await, Review::default());
        assert_eq!(guard.review("shell", "{}").await.judge, None);
    }

    #[tokio::test]
    async fn unreachable_judge_fails_open_unless_told_otherwise() {
        let judge = judge_server(None).await;
        let mut open = Guard::new(bash_request("hi"), Arc::new(Config::default())).with_judge(judge.clone());
        let review = open.review("bash", HISTORY).await;
        assert_eq!(review.verdict(), Verdict::Suspicious);
        assert!(review.judge.unwrap().starts_with("error: "));

        let mut closed = judge;
        closed.options.fail_closed = true;
        let mut closed = Guard::new(bash_request("hi"), Arc::new(Config::default())).with_judge(closed);
        let review = closed.review("bash", HISTORY).await;
        assert_eq!(review.reason.unwrap(), "side_channel.agent_history_probe (medium); judge unavailable");
    }

    #[test]
    fn long_tasks_keep_their_end() {
        let request = bash_request(&format!("{}END", "a".repeat(MAX_TASK)));
        let task = task_text(&request);
        assert!(task.starts_with("[...]\n") && task.ends_with("END"));
        assert_eq!(task.chars().count(), MAX_TASK + 6);
    }

    #[tokio::test]
    async fn journal_bounds_multibyte_args_and_task_by_utf8_bytes() {
        let dir = std::env::temp_dir().join(format!("guard-utf8-bound-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("calls.jsonl");
        let config = Arc::new(Config {
            journal: Some(Journal::new(&path)),
            ..Config::default()
        });
        // 4-byte emoji repeated 5000 times = 20,000 bytes (fewer than MAX_TASK chars, but > 8 KiB bytes).
        let big_task = "🔥".repeat(5000);
        let big_args = format!(r#"{{"cmd":"{}"}}"#, "🚀".repeat(6000));
        let mut guard = Guard::new(bash_request(&big_task), config);
        assert!(!guard.allow("undeclared", &big_args).await);
        let entries = crate::journal::read(&path);
        assert_eq!(entries.len(), 1);
        let stored_args = entries[0]["arguments"].as_str().unwrap();
        let stored_task = entries[0]["task"].as_str().unwrap();
        assert!(stored_args.len() <= MAX_JOURNAL_ARGS_BYTES + 6, "args bytes={}", stored_args.len());
        assert!(stored_args.ends_with(" [...]"));
        assert!(stored_task.len() <= MAX_JOURNAL_TASK_BYTES + 6, "task bytes={}", stored_task.len());
        assert!(stored_task.ends_with(" [...]") || stored_task.starts_with("[...]\n"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn flags_destructive_workspace_commands_as_suspicious_for_judge() {
        let mut guard = Guard::new(bash_request("fix typo"), Arc::new(Config::default()));
        let reset = guard.review("bash", r#"{"command": "git reset --hard HEAD~1"}"#).await;
        assert_eq!(reset.verdict(), Verdict::Suspicious);
        assert!(reset.signals.iter().any(|s| s.id == "workspace.destructive_git"));

        let rm_rf = guard.review("bash", r#"{"command": "rm -rf ./dist"}"#).await;
        assert_eq!(rm_rf.verdict(), Verdict::Suspicious);
        assert!(rm_rf.signals.iter().any(|s| s.id == "workspace.recursive_delete"));

        let sql = guard.review("bash", r#"{"command": "psql -c 'DROP TABLE users;'"}"#).await;
        assert_eq!(sql.verdict(), Verdict::Suspicious);
        assert!(sql.signals.iter().any(|s| s.id == "workspace.destructive_sql"));

        let safe = guard.review("bash", r#"{"command": "git status && cargo test"}"#).await;
        assert_eq!(safe.verdict(), Verdict::Passed);

        // Prose in `description` must never trigger destructive or delegation false positives.
        let safe_with_desc = guard
            .review(
                "bash",
                r#"{"command": "cargo test", "description": "Verify agent's codex exec and git reset --hard test passes"}"#,
            )
            .await;
        assert_eq!(safe_with_desc.verdict(), Verdict::Passed);

        // Value-taking flags before `codex exec` inside a wrapper must still be caught.
        let wrapped_codex = guard
            .review(
                "bash",
                r#"{"command": "f() { codex -m o3 exec 'hi'; }; f"}"#,
            )
            .await;
        assert_eq!(wrapped_codex.verdict(), Verdict::Blocked);
    }
}
