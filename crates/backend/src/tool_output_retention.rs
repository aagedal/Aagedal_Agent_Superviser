//! Opt-in deletion of old tool-call output from stored chats ("Delete old tool-call output").
//!
//! Built-in chats are Entropy transcripts saved as plain JSON at `<data>/chats/<project>/<id>.json`
//! (OpenAI-style messages). Old threads mostly hold tool output nobody reads again, so with the
//! setting on, a rare background pass shrinks them:
//!
//! - **Sub-agent transcripts**: after [`SUBAGENT_IDLE_SECS`] without activity, tool output is
//!   replaced by a short marker, tool inputs shrink to a few hundred characters, and reasoning goes.
//!   The parent keeps the sub-agent's prompt and answer (its `subagent` call is never touched).
//! - **Other threads**: the same after [`THREAD_IDLE_SECS`] without activity.
//! - **Compacted threads**: [`COMPACTED_GRACE_SECS`] after a compaction, long tool input and output
//!   from before it is shortened: the call stays with the start and end of a long input, commands
//!   keep the last [`COMMAND_OUTPUT_TAIL_CHARS`] characters of their output.
//!
//! Always kept: user messages, assistant answers, plans and task lists, failed steps, the sub-agent
//! and ask-user calls, inline cards (weather), checkpoint sidecars (`*.checkpoints.json`, used for
//! undo), and any thread a live fork branched from. Messages are only ever edited in place, never
//! removed, so compaction, `/clear`, fork and checkpoint indices stay valid. Project files are
//! never touched.
//!
//! Writes are crash-safe: the new transcript goes to a temp file in the same folder, is synced,
//! and only replaces the original (atomic rename) if the original did not change meanwhile.
//! Chats that are running, have a running sub-agent, or are open in a chat window are skipped.

use std::collections::{HashMap, HashSet};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::state::App;

const DAY_SECS: u64 = 86_400;
/// A sub-agent's answer lives in its parent, so its own steps age out first.
pub const SUBAGENT_IDLE_SECS: u64 = 2 * DAY_SECS;
pub const THREAD_IDLE_SECS: u64 = 30 * DAY_SECS;
/// Agents may still look up output from just before a compaction for a while after it.
pub const COMPACTED_GRACE_SECS: u64 = 2 * DAY_SECS;
/// Command (`bash`) output before a compaction keeps this many trailing characters.
pub const COMMAND_OUTPUT_TAIL_CHARS: usize = 2_000;
/// Other tool output before a compaction keeps its start and end within this many characters.
pub const COMPACTED_OUTPUT_MAX_CHARS: usize = 2_000;
/// Each string inside a tool call's input before a compaction keeps its ends within this size.
pub const COMPACTED_INPUT_MAX_CHARS: usize = 4 * 1024;
/// Each string inside a tool call's input in an idle thread keeps its ends within this size.
pub const IDLE_INPUT_MAX_CHARS: usize = 256;
/// What replaces deleted tool output.
pub const DELETED_OUTPUT_MARKER: &str = "[Tool output deleted to save space]";
/// Room reserved for the "[N characters removed]" marker so capping twice is a no-op.
const REMOVED_MARKER_RESERVE: usize = 64;
const MAX_JSON_DEPTH: usize = 32;
/// How often the background loop checks whether a pass is due.
const LOOP_CHECK_INTERVAL: Duration = Duration::from_secs(10 * 60);
/// Delay before the first check after startup, so launching stays snappy.
const LOOP_STARTUP_DELAY: Duration = Duration::from_secs(90);
/// Minimum time between two automatic passes.
const AUTO_PASS_EVERY_SECS: u64 = DAY_SECS;
const STATUS_FILENAME: &str = "tool-output-cleanup.json";
const TEMP_SUFFIX: &str = ".trim.tmp";

/// Tools whose calls and results are always kept whole: they carry the user's answers, a
/// sub-agent's prompt and answer, plans and checklists, or render as inline cards.
fn is_protected_tool(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "subagent" | "swarm" | "tasks" | "todo" | "ask_user" | "board" | "get_weather" | "task"
    ) || lower.contains("plan")
}

fn is_command_tool(name: &str) -> bool {
    matches!(name, "bash" | "shell")
}

/// What one transcript lost in a pass.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TrimStats {
    pub outputs_deleted: usize,
    pub outputs_shortened: usize,
    pub inputs_shortened: usize,
    pub reasoning_removed: usize,
}

impl TrimStats {
    pub fn changed(&self) -> bool {
        self.outputs_deleted
            + self.outputs_shortened
            + self.inputs_shortened
            + self.reasoning_removed
            > 0
    }
}

/// The rule a transcript falls under right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrimRule {
    /// Idle long enough: drop tool output, shrink inputs, drop reasoning.
    Idle,
    /// Shorten long tool input/output before the compaction boundary (exclusive).
    Compacted {
        before_index: usize,
    },
    None,
}

fn as_u64(v: &Value) -> Option<u64> {
    v.as_u64()
        .or_else(|| v.as_f64().filter(|f| *f >= 0.0).map(|f| f as u64))
}

/// Picks the rule for a chat transcript (raw JSON so fields from newer Entropy versions survive).
pub fn rule_for(chat: &Value, now: u64) -> TrimRule {
    let updated = chat.get("updated").and_then(as_u64).unwrap_or(now);
    let subagent = chat.get("subagent").filter(|v| v.is_object());
    if let Some(meta) = subagent {
        let status = meta.get("status").and_then(Value::as_str).unwrap_or("");
        if matches!(status, "running" | "synthesizing") {
            return TrimRule::None;
        }
    }
    let idle_after = if subagent.is_some() {
        SUBAGENT_IDLE_SECS
    } else {
        THREAD_IDLE_SECS
    };
    if now.saturating_sub(updated) >= idle_after {
        return TrimRule::Idle;
    }
    if let Some(comp) = chat.get("compaction").filter(|v| v.is_object()) {
        let created = comp.get("created").and_then(as_u64).unwrap_or(now);
        let before = comp.get("before_index").and_then(as_u64).unwrap_or(0) as usize;
        if before > 0 && now.saturating_sub(created) >= COMPACTED_GRACE_SECS {
            return TrimRule::Compacted {
                before_index: before,
            };
        }
    }
    TrimRule::None
}

/// Applies the rule [`rule_for`] picks. Returns what changed (nothing when no rule applies).
pub fn trim_chat(chat: &mut Value, now: u64) -> TrimStats {
    let rule = rule_for(chat, now);
    let Some(messages) = chat.get_mut("messages").and_then(Value::as_array_mut) else {
        return TrimStats::default();
    };
    match rule {
        TrimRule::Idle => trim_idle(messages),
        TrimRule::Compacted { before_index } => {
            let end = before_index.min(messages.len());
            trim_compacted(messages, end)
        }
        TrimRule::None => TrimStats::default(),
    }
}

/// `tool_call_id` → tool name, from every assistant message's `tool_calls`.
fn tool_names(messages: &[Value]) -> HashMap<String, String> {
    let mut names = HashMap::new();
    for msg in messages {
        if msg.get("role").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        for call in msg
            .get("tool_calls")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            if let (Some(id), Some(name)) = (
                call.get("id").and_then(Value::as_str),
                call.pointer("/function/name").and_then(Value::as_str),
            ) {
                names.insert(id.to_string(), name.to_string());
            }
        }
    }
    names
}

/// The text a tool message carries (a string, or the first text part of an array).
fn tool_message_text(msg: &Value) -> Option<&str> {
    match msg.get("content")? {
        Value::String(s) => Some(s),
        Value::Array(parts) => parts.iter().find_map(|p| {
            matches!(
                p.get("type").and_then(Value::as_str),
                Some("text" | "input_text")
            )
            .then(|| p.get("text").and_then(Value::as_str))
            .flatten()
        }),
        _ => None,
    }
}

/// Mirrors how the chat window and Entropy mark a step as failed.
pub fn tool_output_failed(tool_name: &str, text: &str) -> bool {
    let t = text.trim_start();
    t.starts_with("Error:")
        || t.starts_with("The user declined")
        || t.starts_with("Not run:")
        || t.starts_with("Interrupted:")
        || (is_command_tool(tool_name) && command_output_has_failure_footer(text))
}

/// `true` when one of the last three non-empty lines is a `(exit code N)` footer with N ≠ 0,
/// `(killed by a signal)` or `(timed out…)`, as Entropy's command runner writes them.
fn command_output_has_failure_footer(output: &str) -> bool {
    for line in output
        .lines()
        .rev()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .take(3)
    {
        let Some(inner) = line.strip_prefix('(').and_then(|l| l.strip_suffix(')')) else {
            continue;
        };
        let inner = inner.trim();
        let status = inner
            .get(.."no output,".len())
            .filter(|p| p.eq_ignore_ascii_case("no output,"))
            .map(|_| inner["no output,".len()..].trim_start())
            .unwrap_or(inner);
        let lower = status.to_ascii_lowercase();
        if let Some(code) = lower.strip_prefix("exit code ") {
            let code = code.trim();
            return !code.is_empty() && code != "0";
        }
        if lower == "killed by a signal" || lower.starts_with("timed out") {
            return true;
        }
    }
    false
}

/// Call ids whose result failed: their call and output stay whole.
fn failed_calls(messages: &[Value], names: &HashMap<String, String>) -> HashSet<String> {
    messages
        .iter()
        .filter(|m| m.get("role").and_then(Value::as_str) == Some("tool"))
        .filter_map(|m| {
            let id = m.get("tool_call_id").and_then(Value::as_str)?;
            let name = names.get(id).map(String::as_str).unwrap_or("");
            let text = tool_message_text(m)?;
            tool_output_failed(name, text).then(|| id.to_string())
        })
        .collect()
}

/// Keeps both ends of `text` within `max` characters. A command's verdict is last, so the end
/// matters as much as the start. The result fits `max`, so capping twice is a no-op.
pub fn keep_ends(text: &str, max: usize) -> String {
    let len = text.chars().count();
    if len <= max {
        return text.to_string();
    }
    let side = max.saturating_sub(REMOVED_MARKER_RESERVE) / 2;
    let head: String = text.chars().take(side).collect();
    let tail: String = text.chars().skip(len - side).collect();
    format!("{head}\n[{} characters removed]\n{tail}", len - 2 * side)
}

/// Keeps the last `keep` characters of `text` behind a short marker. Idempotent: a result of
/// this function is never shortened again.
pub fn keep_tail(text: &str, keep: usize) -> String {
    let len = text.chars().count();
    if len <= keep + REMOVED_MARKER_RESERVE {
        return text.to_string();
    }
    let tail: String = text.chars().skip(len - keep).collect();
    format!("[{} earlier characters removed]\n{tail}", len - keep)
}

/// Caps each string inside a JSON value, keeping its shape. Returns `true` when anything changed.
fn cap_strings(value: &mut Value, max: usize, depth: usize) -> bool {
    if depth > MAX_JSON_DEPTH {
        return false;
    }
    match value {
        Value::String(s) => {
            let capped = keep_ends(s, max);
            if capped.len() != s.len() {
                *s = capped;
                true
            } else {
                false
            }
        }
        Value::Array(items) => {
            let mut changed = false;
            for item in items {
                changed |= cap_strings(item, max, depth + 1);
            }
            changed
        }
        Value::Object(map) => {
            let mut changed = false;
            for (_, v) in map.iter_mut() {
                changed |= cap_strings(v, max, depth + 1);
            }
            changed
        }
        _ => false,
    }
}

/// Shrinks a tool call's `function.arguments` (a JSON string) so each string in it fits `max`.
/// Arguments that are not JSON are capped as plain text.
fn cap_call_arguments(call: &mut Value, max: usize) -> bool {
    let Some(raw) = call.pointer("/function/arguments").and_then(Value::as_str) else {
        return false;
    };
    if raw.chars().count() <= max {
        return false;
    }
    let next = match serde_json::from_str::<Value>(raw) {
        Ok(mut parsed) => {
            if !cap_strings(&mut parsed, max, 0) {
                return false;
            }
            match serde_json::to_string(&parsed) {
                Ok(s) => s,
                Err(_) => return false,
            }
        }
        Err(_) => keep_ends(raw, max),
    };
    if next.len() >= raw.len() {
        return false;
    }
    if let Some(slot) = call.pointer_mut("/function/arguments") {
        *slot = Value::String(next);
        return true;
    }
    false
}

/// Shortens a tool message's content: `bash` keeps its tail, others keep both ends. Images in
/// array content stay whole (half an image is useless).
fn shorten_tool_content(msg: &mut Value, command: bool) -> bool {
    let shorten = |s: &str| {
        if command {
            keep_tail(s, COMMAND_OUTPUT_TAIL_CHARS)
        } else {
            keep_ends(s, COMPACTED_OUTPUT_MAX_CHARS)
        }
    };
    match msg.get_mut("content") {
        Some(Value::String(s)) => {
            let next = shorten(s);
            if next.len() < s.len() {
                *s = next;
                true
            } else {
                false
            }
        }
        Some(Value::Array(parts)) => {
            let mut changed = false;
            for part in parts {
                if !matches!(
                    part.get("type").and_then(Value::as_str),
                    Some("text" | "input_text")
                ) {
                    continue;
                }
                if let Some(Value::String(s)) = part.get_mut("text") {
                    let next = shorten(s);
                    if next.len() < s.len() {
                        *s = next;
                        changed = true;
                    }
                }
            }
            changed
        }
        _ => false,
    }
}

fn content_size(msg: &Value) -> usize {
    match msg.get("content") {
        Some(Value::String(s)) => s.len(),
        Some(other) => other.to_string().len(),
        None => 0,
    }
}

const REASONING_KEYS: &[&str] = &["reasoning", "reasoning_content", "reasoning_details"];

fn trim_idle(messages: &mut [Value]) -> TrimStats {
    let names = tool_names(messages);
    let failed = failed_calls(messages, &names);
    let last_assistant = messages
        .iter()
        .rposition(|m| m.get("role").and_then(Value::as_str) == Some("assistant"));
    let mut stats = TrimStats::default();
    for (idx, msg) in messages.iter_mut().enumerate() {
        match msg.get("role").and_then(Value::as_str) {
            Some("assistant") => {
                // The last answer's reasoning may still be needed to continue the thread.
                if Some(idx) != last_assistant
                    && let Some(obj) = msg.as_object_mut()
                {
                    for key in REASONING_KEYS {
                        if obj.get(*key).is_some_and(|v| !v.is_null()) {
                            obj.remove(*key);
                            stats.reasoning_removed += 1;
                        }
                    }
                }
                let Some(calls) = msg.get_mut("tool_calls").and_then(Value::as_array_mut) else {
                    continue;
                };
                for call in calls {
                    let id = call.get("id").and_then(Value::as_str).unwrap_or("");
                    let name = call
                        .pointer("/function/name")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    if is_protected_tool(name) || failed.contains(id) {
                        continue;
                    }
                    if cap_call_arguments(call, IDLE_INPUT_MAX_CHARS) {
                        stats.inputs_shortened += 1;
                    }
                }
            }
            Some("tool") => {
                let id = msg
                    .get("tool_call_id")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let name = names.get(id).map(String::as_str).unwrap_or("");
                if is_protected_tool(name) || failed.contains(id) {
                    continue;
                }
                if tool_message_text(msg) == Some(DELETED_OUTPUT_MARKER)
                    || content_size(msg) <= DELETED_OUTPUT_MARKER.len()
                {
                    continue;
                }
                if let Some(obj) = msg.as_object_mut() {
                    obj.insert(
                        "content".into(),
                        Value::String(DELETED_OUTPUT_MARKER.into()),
                    );
                    stats.outputs_deleted += 1;
                }
            }
            _ => {}
        }
    }
    stats
}

fn trim_compacted(messages: &mut [Value], end: usize) -> TrimStats {
    let names = tool_names(messages);
    let failed = failed_calls(messages, &names);
    let mut stats = TrimStats::default();
    for msg in messages.iter_mut().take(end) {
        match msg.get("role").and_then(Value::as_str) {
            Some("assistant") => {
                let Some(calls) = msg.get_mut("tool_calls").and_then(Value::as_array_mut) else {
                    continue;
                };
                for call in calls {
                    let id = call.get("id").and_then(Value::as_str).unwrap_or("");
                    let name = call
                        .pointer("/function/name")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    if is_protected_tool(name) || failed.contains(id) {
                        continue;
                    }
                    if cap_call_arguments(call, COMPACTED_INPUT_MAX_CHARS) {
                        stats.inputs_shortened += 1;
                    }
                }
            }
            Some("tool") => {
                let id = msg
                    .get("tool_call_id")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let name = names.get(id).map(String::as_str).unwrap_or("");
                if is_protected_tool(name) || failed.contains(id) {
                    continue;
                }
                if shorten_tool_content(msg, is_command_tool(name)) {
                    stats.outputs_shortened += 1;
                }
            }
            _ => {}
        }
    }
    stats
}

// ---------------------------------------------------------------------------------------------
// Files
// ---------------------------------------------------------------------------------------------

/// Totals for one cleanup pass.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CleanupReport {
    pub chats_scanned: usize,
    pub chats_trimmed: usize,
    pub bytes_freed: u64,
    pub skipped_busy: usize,
    pub skipped_forked: usize,
    pub errors: Vec<String>,
}

impl CleanupReport {
    fn absorb(&mut self, other: CleanupReport) {
        self.chats_scanned += other.chats_scanned;
        self.chats_trimmed += other.chats_trimmed;
        self.bytes_freed = self.bytes_freed.saturating_add(other.bytes_freed);
        self.skipped_busy += other.skipped_busy;
        self.skipped_forked += other.skipped_forked;
        self.errors.extend(other.errors);
    }
}

fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric())
}

/// Same filter Entropy uses: `<alphanumeric id>.json` (skips `*.checkpoints.json` sidecars).
fn chat_id_for_path(path: &Path) -> Option<&str> {
    path.file_name()?
        .to_str()?
        .strip_suffix(".json")
        .filter(|id| valid_id(id))
}

#[derive(Debug, Deserialize)]
struct ChatHeader {
    #[serde(default)]
    id: String,
    #[serde(default)]
    updated: u64,
    #[serde(default)]
    parent_id: Option<String>,
    #[serde(default)]
    subagent: Option<serde::de::IgnoredAny>,
    #[serde(default)]
    archived: bool,
}

/// Threads a live fork (not archived, active within [`THREAD_IDLE_SECS`]) branched from, and
/// every ancestor up its chain. Their history stays whole.
fn forked_from_live(headers: &[ChatHeader], now: u64) -> HashSet<String> {
    let parents: HashMap<&str, &str> = headers
        .iter()
        .filter_map(|h| Some((h.id.as_str(), h.parent_id.as_deref()?)))
        .collect();
    let mut protected = HashSet::new();
    for h in headers {
        let live =
            h.subagent.is_none() && !h.archived && now.saturating_sub(h.updated) < THREAD_IDLE_SECS;
        if !live {
            continue;
        }
        let mut cursor = h.parent_id.as_deref();
        while let Some(parent) = cursor {
            if !protected.insert(parent.to_string()) {
                break;
            }
            cursor = parents.get(parent).copied();
        }
    }
    protected
}

fn file_stamp(meta: &std::fs::Metadata) -> (u64, Option<SystemTime>) {
    (meta.len(), meta.modified().ok())
}

/// Writes `bytes` next to `path` and renames it over `path`, but only if `path` still has the
/// size and modification time it had when it was read. Returns `Ok(false)` when it changed.
fn replace_if_unchanged(
    path: &Path,
    expected: (u64, Option<SystemTime>),
    bytes: &[u8],
) -> std::io::Result<bool> {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("chat");
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp = path.with_file_name(format!(
        ".{name}.{}.{nanos}{TEMP_SUFFIX}",
        std::process::id()
    ));
    let result = (|| -> std::io::Result<bool> {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut file = options.open(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        let now_meta = std::fs::metadata(path)?;
        if file_stamp(&now_meta) != expected {
            return Ok(false);
        }
        std::fs::rename(&tmp, path)?;
        Ok(true)
    })();
    if !matches!(result, Ok(true)) {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

/// Removes temp files a crash left behind (older than an hour, so a running pass is never hit).
fn remove_stale_temp_files(dir: &Path) {
    let cutoff = SystemTime::now() - Duration::from_secs(60 * 60);
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        let stale = path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with('.') && n.ends_with(TEMP_SUFFIX))
            && entry
                .metadata()
                .and_then(|m| m.modified())
                .is_ok_and(|t| t < cutoff);
        if stale {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Trims one transcript file. `Ok(Some(freed))` when it was rewritten.
fn trim_chat_file(path: &Path, now: u64) -> anyhow::Result<Option<u64>> {
    let meta = std::fs::metadata(path)?;
    let stamp = file_stamp(&meta);
    let raw = std::fs::read(path)?;
    let mut chat: Value = serde_json::from_slice(&raw)?;
    if !trim_chat(&mut chat, now).changed() {
        return Ok(None);
    }
    let bytes = serde_json::to_vec(&chat)?;
    if bytes.len() >= raw.len() {
        return Ok(None);
    }
    if !replace_if_unchanged(path, stamp, &bytes)? {
        return Ok(None);
    }
    Ok(Some((raw.len() - bytes.len()) as u64))
}

/// One pass over `<chats_root>/<project>/*.json`. `skip(chat_id)` names chats in use.
pub fn clean_chats_dir(chats_root: &Path, now: u64, skip: &dyn Fn(&str) -> bool) -> CleanupReport {
    let mut report = CleanupReport::default();
    let Ok(projects) = std::fs::read_dir(chats_root) else {
        return report;
    };
    for project in projects.flatten() {
        let dir = project.path();
        if !dir.is_dir() {
            continue;
        }
        remove_stale_temp_files(&dir);
        let files: Vec<PathBuf> = std::fs::read_dir(&dir)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .filter(|p| chat_id_for_path(p).is_some())
            .collect();
        let headers: Vec<ChatHeader> = files
            .iter()
            .filter_map(|p| {
                let f = std::fs::File::open(p).ok()?;
                serde_json::from_reader(std::io::BufReader::new(f)).ok()
            })
            .collect();
        let forked = forked_from_live(&headers, now);
        drop(headers);
        for path in files {
            let Some(id) = chat_id_for_path(&path) else {
                continue;
            };
            report.chats_scanned += 1;
            if skip(id) {
                report.skipped_busy += 1;
                continue;
            }
            if forked.contains(id) {
                report.skipped_forked += 1;
                continue;
            }
            match trim_chat_file(&path, now) {
                Ok(Some(freed)) => {
                    report.chats_trimmed += 1;
                    report.bytes_freed = report.bytes_freed.saturating_add(freed);
                }
                Ok(None) => {}
                Err(e) => report.errors.push(format!("{}: {e:#}", path.display())),
            }
        }
    }
    report
}

/// Bytes every file under `dir` takes (recursively).
pub fn dir_size_bytes(dir: &Path) -> u64 {
    let mut total = 0u64;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for entry in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            let Ok(ft) = entry.file_type() else { continue };
            if ft.is_dir() {
                stack.push(entry.path());
            } else if ft.is_file() {
                total = total.saturating_add(entry.metadata().map(|m| m.len()).unwrap_or(0));
            }
        }
    }
    total
}

// ---------------------------------------------------------------------------------------------
// Status, open chats, and the App glue
// ---------------------------------------------------------------------------------------------

/// What the last pass did, kept in `<data>/tool-output-cleanup.json`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CleanupStatus {
    /// Unix seconds of the last finished pass.
    #[serde(default)]
    pub last_run: Option<u64>,
    #[serde(default)]
    pub last_freed_bytes: u64,
    #[serde(default)]
    pub last_chats_trimmed: usize,
    /// Everything freed since the setting was first used.
    #[serde(default)]
    pub total_freed_bytes: u64,
}

impl CleanupStatus {
    fn load(data_dir: &Path) -> Self {
        std::fs::read(data_dir.join(STATUS_FILENAME))
            .ok()
            .and_then(|raw| serde_json::from_slice(&raw).ok())
            .unwrap_or_default()
    }

    fn save(&self, data_dir: &Path) {
        if let Ok(json) = serde_json::to_vec_pretty(self) {
            let _ = superviser_core::paths::write_private(&data_dir.join(STATUS_FILENAME), &json);
        }
    }

    /// Whether an automatic pass is due at `now`.
    pub fn auto_pass_due(&self, now: u64) -> bool {
        self.last_run
            .is_none_or(|last| now.saturating_sub(last) >= AUTO_PASS_EVERY_SECS)
    }
}

/// Chats open in a chat window, by window, so a pass never rewrites what someone is looking at.
fn open_chats() -> &'static Mutex<HashMap<u64, String>> {
    static OPEN: OnceLock<Mutex<HashMap<u64, String>>> = OnceLock::new();
    OPEN.get_or_init(Default::default)
}

/// Records which chat (if any) the window `window_key` shows. Cheap enough to call on render.
pub fn note_open_chat(window_key: u64, chat_id: Option<&str>) {
    let mut open = open_chats().lock().unwrap_or_else(|e| e.into_inner());
    match chat_id {
        Some(id) => {
            if open.get(&window_key).map(String::as_str) != Some(id) {
                open.insert(window_key, id.to_string());
            }
        }
        None => {
            open.remove(&window_key);
        }
    }
}

static PASS_RUNNING: AtomicBool = AtomicBool::new(false);

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

impl App {
    /// Whether "Delete old tool-call output" is on (off by default).
    pub fn delete_old_tool_output(&self) -> bool {
        self.settings
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .delete_old_tool_output
    }

    pub fn set_delete_old_tool_output(&self, on: bool) -> anyhow::Result<()> {
        self.settings
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .delete_old_tool_output = on;
        self.save_settings()
    }

    /// What the last pass did.
    pub fn tool_output_cleanup_status(&self) -> CleanupStatus {
        CleanupStatus::load(&self.paths.data)
    }

    /// Disk space stored chats and sub-agent steps take. Walks folders: call off the UI thread.
    pub fn chat_storage_bytes(&self) -> u64 {
        dir_size_bytes(&self.paths.data.join("chats"))
            .saturating_add(dir_size_bytes(&self.paths.subagents_dir()))
    }

    /// Chat ids that are running a turn (built-in or ACP), have a running sub-agent, or are
    /// open in a chat window.
    fn chats_in_use(&self) -> HashSet<String> {
        let mut busy: HashSet<String> = open_chats()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .cloned()
            .collect();
        let project_ids: Vec<String> = self
            .settings
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .projects
            .iter()
            .map(|p| p.id.clone())
            .collect();
        for pid in &project_ids {
            busy.extend(self.chats.busy_sessions_for_project(pid));
            for backend in crate::acp::AcpBackend::ALL {
                busy.extend(self.engines.busy_for(*backend, pid).into_keys());
            }
        }
        // A parent with a running sub-agent; the sub-agent's own transcript says "running".
        busy.extend(
            self.subagents
                .active_count_by_session()
                .into_keys()
                .map(|(_, sid)| sid),
        );
        busy
    }

    /// Runs one pass now (blocking; call off the UI thread). Returns `None` when a pass is
    /// already running.
    pub fn clean_old_tool_output_now(&self) -> Option<CleanupReport> {
        if PASS_RUNNING.swap(true, Ordering::AcqRel) {
            return None;
        }
        struct Reset;
        impl Drop for Reset {
            fn drop(&mut self) {
                PASS_RUNNING.store(false, Ordering::Release);
            }
        }
        let _reset = Reset;
        let now = now_unix();
        let busy = self.chats_in_use();
        let mut report =
            clean_chats_dir(&self.paths.data.join("chats"), now, &|id| busy.contains(id));
        report.absorb(
            self.subagents
                .trim_old_step_output(now.saturating_mul(1000), SUBAGENT_IDLE_SECS * 1000),
        );
        let mut status = CleanupStatus::load(&self.paths.data);
        status.last_run = Some(now);
        status.last_freed_bytes = report.bytes_freed;
        status.last_chats_trimmed = report.chats_trimmed;
        status.total_freed_bytes = status.total_freed_bytes.saturating_add(report.bytes_freed);
        status.save(&self.paths.data);
        if report.chats_trimmed > 0 || !report.errors.is_empty() {
            tracing::info!(
                "tool output cleanup: trimmed {} of {} chats, freed {} bytes ({} in use, {} forked, {} errors)",
                report.chats_trimmed,
                report.chats_scanned,
                report.bytes_freed,
                report.skipped_busy,
                report.skipped_forked,
                report.errors.len()
            );
        }
        Some(report)
    }

    /// Starts the background loop: shortly after startup, then about once a day, it runs a
    /// pass if the setting is on. Must be called inside a Tokio runtime.
    pub fn start_tool_output_retention(self: &Arc<Self>) -> tokio::task::JoinHandle<()> {
        let app = Arc::downgrade(self);
        tokio::spawn(async move {
            tokio::time::sleep(LOOP_STARTUP_DELAY).await;
            loop {
                let Some(app) = app.upgrade() else { break };
                if app.delete_old_tool_output()
                    && app.tool_output_cleanup_status().auto_pass_due(now_unix())
                {
                    let bg = Arc::clone(&app);
                    let _ =
                        tokio::task::spawn_blocking(move || bg.clean_old_tool_output_now()).await;
                }
                drop(app);
                tokio::time::sleep(LOOP_CHECK_INTERVAL).await;
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const NOW: u64 = 1_800_000_000;

    fn days_ago(d: u64) -> u64 {
        NOW - d * DAY_SECS
    }

    fn call(id: &str, name: &str, args: Value) -> Value {
        json!({ "id": id, "type": "function", "function": { "name": name, "arguments": args.to_string() } })
    }

    fn tool(id: &str, content: impl Into<Value>) -> Value {
        json!({ "role": "tool", "tool_call_id": id, "content": content.into() })
    }

    fn big(prefix: &str, n: usize) -> String {
        let mut s = String::from(prefix);
        while s.len() < n {
            s.push_str("0123456789abcdef");
        }
        s
    }

    /// A thread with a read, a command, a failing command, a sub-agent call, reasoning, and an answer.
    fn fixture(updated: u64) -> Value {
        json!({
            "id": "chat1",
            "project": "p1",
            "title": "Fixture",
            "created": updated,
            "updated": updated,
            "subagent": null,
            "messages": [
                { "role": "user", "content": big("please look ", 3000) },
                {
                    "role": "assistant",
                    "content": "",
                    "reasoning": big("thinking ", 2000),
                    "tool_calls": [
                        call("c1", "read", json!({ "path": "src/main.rs" })),
                        call("c2", "bash", json!({ "command": big("cargo test ", 1000) })),
                        call("c3", "bash", json!({ "command": "false" })),
                        call("c4", "subagent", json!({ "prompt": big("investigate ", 1500) })),
                    ]
                },
                tool("c1", big("fn main() {} ", 10_000)),
                tool("c2", format!("{}\n(exit code 0)", big("test output ", 8_000))),
                tool("c3", format!("{}\n(exit code 1)", big("boom ", 6_000))),
                tool("c4", big("sub-agent answer ", 5_000)),
                { "role": "assistant", "content": "All done.", "reasoning": "final thoughts" }
            ]
        })
    }

    #[test]
    fn recent_threads_are_untouched() {
        let mut chat = fixture(days_ago(29));
        let before = chat.clone();
        assert_eq!(rule_for(&chat, NOW), TrimRule::None);
        assert!(!trim_chat(&mut chat, NOW).changed());
        assert_eq!(chat, before);
    }

    #[test]
    fn idle_thread_drops_output_inputs_and_reasoning_but_keeps_the_conversation() {
        let mut chat = fixture(days_ago(30));
        let original = chat.clone();
        assert_eq!(rule_for(&chat, NOW), TrimRule::Idle);
        let stats = trim_chat(&mut chat, NOW);
        assert_eq!(stats.outputs_deleted, 2, "{stats:?}");
        assert_eq!(
            stats.inputs_shortened, 1,
            "only the long cargo command: {stats:?}"
        );
        assert_eq!(stats.reasoning_removed, 1);

        let msgs = chat["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 7, "messages are edited in place, never removed");
        // User message and answers untouched.
        assert_eq!(msgs[0], original["messages"][0]);
        assert_eq!(msgs[6]["content"], "All done.");
        // The last answer keeps its reasoning; earlier reasoning goes.
        assert_eq!(msgs[6]["reasoning"], "final thoughts");
        assert!(msgs[1].get("reasoning").is_none());
        // Plain outputs replaced by the marker.
        assert_eq!(msgs[2]["content"], DELETED_OUTPUT_MARKER);
        assert_eq!(msgs[3]["content"], DELETED_OUTPUT_MARKER);
        // Failed step and sub-agent prompt/answer stay whole.
        assert_eq!(msgs[4], original["messages"][4]);
        assert_eq!(msgs[5], original["messages"][5]);
        let calls = msgs[1]["tool_calls"].as_array().unwrap();
        assert_eq!(calls[2], original["messages"][1]["tool_calls"][2]);
        assert_eq!(calls[3], original["messages"][1]["tool_calls"][3]);
        // The long input keeps its ends, still valid JSON, within the cap.
        let args: Value =
            serde_json::from_str(calls[1]["function"]["arguments"].as_str().unwrap()).unwrap();
        let cmd = args["command"].as_str().unwrap();
        assert!(cmd.chars().count() <= IDLE_INPUT_MAX_CHARS);
        assert!(cmd.starts_with("cargo test "));
        assert!(cmd.contains("characters removed"));
        // Tool ids and names survive so the call still renders.
        assert_eq!(calls[1]["id"], "c2");
        assert_eq!(calls[1]["function"]["name"], "bash");
    }

    #[test]
    fn idle_trim_is_idempotent() {
        let mut chat = fixture(days_ago(45));
        assert!(trim_chat(&mut chat, NOW).changed());
        let once = chat.clone();
        assert!(!trim_chat(&mut chat, NOW).changed());
        assert_eq!(chat, once);
    }

    #[test]
    fn subagent_transcripts_age_out_after_two_days_unless_running() {
        let mut chat = fixture(days_ago(2));
        chat["subagent"] = json!({ "parent_chat": "parent", "call_id": "c9", "role": "explore", "model": "m", "status": "completed" });
        assert_eq!(rule_for(&chat, NOW), TrimRule::Idle);
        assert!(trim_chat(&mut chat, NOW).changed());

        let mut running = fixture(days_ago(10));
        running["subagent"] = json!({ "parent_chat": "parent", "call_id": "c9", "role": "explore", "model": "m", "status": "running" });
        assert_eq!(rule_for(&running, NOW), TrimRule::None);

        let mut fresh = fixture(days_ago(1));
        fresh["subagent"] =
            json!({ "parent_chat": "parent", "call_id": "c9", "role": "explore", "model": "m" });
        assert_eq!(rule_for(&fresh, NOW), TrimRule::None);
    }

    #[test]
    fn compacted_thread_shortens_only_before_the_boundary() {
        let mut chat = fixture(days_ago(1));
        // Duplicate the tool turn after the boundary so we can check it stays whole.
        let tail_call = json!({ "role": "assistant", "content": "", "tool_calls": [call("c5", "bash", json!({ "command": big("ls ", 6000) }))] });
        let tail_out = tool("c5", big("listing ", 9000));
        {
            let msgs = chat["messages"].as_array_mut().unwrap();
            msgs.push(tail_call.clone());
            msgs.push(tail_out.clone());
        }
        chat["compaction"] = json!({ "before_index": 7, "summary": "s", "created": days_ago(3) });
        let original = chat.clone();
        assert_eq!(
            rule_for(&chat, NOW),
            TrimRule::Compacted { before_index: 7 }
        );
        let stats = trim_chat(&mut chat, NOW);
        assert_eq!(stats.outputs_shortened, 2, "{stats:?}");
        assert_eq!(stats.outputs_deleted, 0);
        assert_eq!(stats.reasoning_removed, 0);

        let msgs = chat["messages"].as_array().unwrap();
        // Read output keeps both ends within the cap.
        let read = msgs[2]["content"].as_str().unwrap();
        assert!(read.chars().count() <= COMPACTED_OUTPUT_MAX_CHARS);
        assert!(read.starts_with("fn main() {} "));
        // Command output keeps exactly the last 2,000 characters (so its exit footer).
        let out = msgs[3]["content"].as_str().unwrap();
        let orig_out = original["messages"][3]["content"].as_str().unwrap();
        assert!(out.ends_with("(exit code 0)"));
        let kept: String = orig_out
            .chars()
            .skip(orig_out.chars().count() - 2000)
            .collect();
        assert!(out.ends_with(&kept));
        assert!(out.starts_with('['));
        // Failed step, sub-agent, reasoning, and everything after the boundary untouched.
        assert_eq!(msgs[4], original["messages"][4]);
        assert_eq!(msgs[5], original["messages"][5]);
        assert_eq!(msgs[1]["reasoning"], original["messages"][1]["reasoning"]);
        assert_eq!(msgs[7], tail_call);
        assert_eq!(msgs[8], tail_out);
        // Short inputs untouched (cargo command is under 4 KiB).
        assert_eq!(msgs[1]["tool_calls"], original["messages"][1]["tool_calls"]);
        // Idempotent.
        let once = chat.clone();
        assert!(!trim_chat(&mut chat, NOW).changed());
        assert_eq!(chat, once);
    }

    #[test]
    fn recent_compaction_waits_two_days() {
        let mut chat = fixture(days_ago(1));
        chat["compaction"] = json!({ "before_index": 7, "summary": "s", "created": days_ago(1) });
        assert_eq!(rule_for(&chat, NOW), TrimRule::None);
    }

    #[test]
    fn compaction_boundary_past_the_end_is_clamped() {
        let mut chat = fixture(days_ago(1));
        chat["compaction"] = json!({ "before_index": 999, "summary": "s", "created": days_ago(5) });
        assert!(trim_chat(&mut chat, NOW).changed());
        assert_eq!(chat["messages"].as_array().unwrap().len(), 7);
    }

    #[test]
    fn compacted_image_output_keeps_images_and_shortens_text() {
        let image = json!({ "type": "image_url", "image_url": { "url": format!("data:image/png;base64,{}", big("A", 20_000)) } });
        let mut msgs = vec![
            json!({ "role": "assistant", "content": "", "tool_calls": [call("i1", "read", json!({ "path": "shot.png" }))] }),
            tool(
                "i1",
                json!([{ "type": "text", "text": big("caption ", 5000) }, image.clone()]),
            ),
        ];
        let stats = trim_compacted(&mut msgs, 2);
        assert_eq!(stats.outputs_shortened, 1);
        assert_eq!(msgs[1]["content"][1], image);
        assert!(
            msgs[1]["content"][0]["text"]
                .as_str()
                .unwrap()
                .chars()
                .count()
                <= COMPACTED_OUTPUT_MAX_CHARS
        );
    }

    #[test]
    fn idle_trim_replaces_image_output_and_leaves_tiny_output() {
        let mut msgs = vec![
            json!({ "role": "assistant", "content": "", "tool_calls": [call("i1", "read", json!({})), call("i2", "glob", json!({}))] }),
            tool(
                "i1",
                json!([{ "type": "image_url", "image_url": { "url": big("data:", 9000) } }]),
            ),
            tool("i2", "ok"),
        ];
        let stats = trim_idle(&mut msgs);
        assert_eq!(stats.outputs_deleted, 1);
        assert_eq!(msgs[1]["content"], DELETED_OUTPUT_MARKER);
        assert_eq!(msgs[2]["content"], "ok");
    }

    #[test]
    fn failure_detection_matches_the_chat_window() {
        assert!(tool_output_failed("read", "Error: no such file"));
        assert!(tool_output_failed("edit", "The user declined this change"));
        assert!(tool_output_failed("bash", "Not run: blocked"));
        assert!(tool_output_failed("bash", "x\n(exit code 2)\n"));
        assert!(tool_output_failed("bash", "(no output, exit code 127)"));
        assert!(tool_output_failed("bash", "...\n(killed by a signal)"));
        assert!(tool_output_failed("bash", "...\n(timed out after 120s)"));
        assert!(!tool_output_failed("bash", "ok\n(exit code 0)"));
        assert!(
            !tool_output_failed("read", "fine\n(exit code 1)"),
            "only commands use exit footers"
        );
        assert!(!tool_output_failed("read", "all good"));
    }

    #[test]
    fn keep_ends_and_keep_tail_are_char_safe_and_idempotent() {
        let s = "é".repeat(5000);
        let capped = keep_ends(&s, 1000);
        assert!(capped.chars().count() <= 1000);
        assert_eq!(keep_ends(&capped, 1000), capped);
        let tail = keep_tail(&s, 2000);
        assert!(tail.ends_with(&"é".repeat(2000)));
        assert_eq!(keep_tail(&tail, 2000), tail);
        assert_eq!(keep_tail("short", 2000), "short");
        assert_eq!(keep_ends("short", 10), "short");
    }

    #[test]
    fn non_json_arguments_are_capped_as_text() {
        let mut c = json!({ "id": "x", "function": { "name": "bash", "arguments": big("not json ", 9000) } });
        assert!(cap_call_arguments(&mut c, 300));
        assert!(c["function"]["arguments"].as_str().unwrap().chars().count() <= 300);
    }

    #[test]
    fn live_forks_protect_their_ancestors() {
        let h =
            |id: &str, parent: Option<&str>, updated: u64, archived: bool, sub: bool| ChatHeader {
                id: id.into(),
                updated,
                parent_id: parent.map(Into::into),
                subagent: sub.then_some(serde::de::IgnoredAny),
                archived,
            };
        let headers = vec![
            h("root", None, days_ago(90), false, false),
            h("mid", Some("root"), days_ago(60), false, false),
            h("live", Some("mid"), days_ago(3), false, false),
            h("oldroot", None, days_ago(90), false, false),
            h("deadfork", Some("oldroot"), days_ago(40), false, false),
            h("archroot", None, days_ago(90), false, false),
            h("archfork", Some("archroot"), days_ago(1), true, false),
        ];
        let p = forked_from_live(&headers, NOW);
        assert!(p.contains("mid") && p.contains("root"));
        assert!(
            !p.contains("oldroot"),
            "a fork idle for 30+ days no longer protects"
        );
        assert!(!p.contains("archroot"), "an archived fork does not protect");
        assert!(!p.contains("live"));
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "superviser-retention-{tag}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn clean_chats_dir_rewrites_idle_chats_and_skips_busy_forked_and_sidecars() {
        let root = temp_dir("dir");
        let proj = root.join("p1");
        std::fs::create_dir_all(&proj).unwrap();
        let write = |id: &str, mut v: Value| {
            v["id"] = json!(id);
            std::fs::write(
                proj.join(format!("{id}.json")),
                serde_json::to_vec(&v).unwrap(),
            )
            .unwrap();
        };
        write("idle", fixture(days_ago(40)));
        write("busy", fixture(days_ago(40)));
        write("parent", fixture(days_ago(40)));
        let mut fork = fixture(days_ago(1));
        fork["parent_id"] = json!("parent");
        write("fork", fork);
        write("fresh", fixture(days_ago(1)));
        let sidecar = proj.join("idle.checkpoints.json");
        std::fs::write(&sidecar, b"[]").unwrap();
        let stale_tmp = proj.join(".idle.json.1.2.trim.tmp");
        std::fs::write(&stale_tmp, b"partial").unwrap();
        let old = SystemTime::now() - Duration::from_secs(2 * 60 * 60);
        std::fs::File::options()
            .write(true)
            .open(&stale_tmp)
            .unwrap()
            .set_modified(old)
            .unwrap();

        let size_before = std::fs::metadata(proj.join("idle.json")).unwrap().len();
        let report = clean_chats_dir(&root, NOW, &|id| id == "busy");
        assert_eq!(report.chats_scanned, 5);
        assert_eq!(report.chats_trimmed, 1, "{report:?}");
        assert_eq!(report.skipped_busy, 1);
        assert_eq!(report.skipped_forked, 1);
        assert!(report.errors.is_empty(), "{report:?}");
        let size_after = std::fs::metadata(proj.join("idle.json")).unwrap().len();
        assert_eq!(report.bytes_freed, size_before - size_after);
        assert!(!stale_tmp.exists(), "crash leftovers are removed");
        assert_eq!(
            std::fs::read(&sidecar).unwrap(),
            b"[]",
            "checkpoint sidecars untouched"
        );

        let trimmed: Value =
            serde_json::from_slice(&std::fs::read(proj.join("idle.json")).unwrap()).unwrap();
        assert_eq!(trimmed["messages"][2]["content"], DELETED_OUTPUT_MARKER);
        assert_eq!(
            trimmed["updated"],
            days_ago(40),
            "activity time is preserved"
        );
        // Field order is preserved (Entropy reads `subagent` from the file's first 8 KiB).
        let raw = String::from_utf8(std::fs::read(proj.join("idle.json")).unwrap()).unwrap();
        assert!(raw.find("\"subagent\"").unwrap() < raw.find("\"messages\"").unwrap());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(proj.join("idle.json"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        let busy: Value =
            serde_json::from_slice(&std::fs::read(proj.join("busy.json")).unwrap()).unwrap();
        assert_ne!(busy["messages"][2]["content"], DELETED_OUTPUT_MARKER);

        // A second pass finds nothing left to do.
        let again = clean_chats_dir(&root, NOW, &|id| id == "busy");
        assert_eq!(again.chats_trimmed, 0);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn replace_if_unchanged_refuses_when_the_file_moved_on() {
        let dir = temp_dir("swap");
        let path = dir.join("abc.json");
        std::fs::write(&path, b"{\"v\":1}").unwrap();
        let stale = file_stamp(&std::fs::metadata(&path).unwrap());
        std::fs::write(&path, b"{\"v\":2, \"newer\": true}").unwrap();
        assert!(!replace_if_unchanged(&path, stale, b"{}").unwrap());
        assert_eq!(std::fs::read(&path).unwrap(), b"{\"v\":2, \"newer\": true}");
        let fresh = file_stamp(&std::fs::metadata(&path).unwrap());
        assert!(replace_if_unchanged(&path, fresh, b"{}").unwrap());
        assert_eq!(std::fs::read(&path).unwrap(), b"{}");
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().ends_with(TEMP_SUFFIX))
            .collect();
        assert!(leftovers.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn status_due_once_a_day() {
        let mut s = CleanupStatus::default();
        assert!(s.auto_pass_due(NOW));
        s.last_run = Some(NOW - DAY_SECS + 60);
        assert!(!s.auto_pass_due(NOW));
        s.last_run = Some(NOW - DAY_SECS);
        assert!(s.auto_pass_due(NOW));
    }

    #[test]
    fn note_open_chat_tracks_per_window() {
        note_open_chat(9_000_001, Some("abc"));
        note_open_chat(9_000_002, Some("def"));
        note_open_chat(9_000_001, None);
        let open = open_chats().lock().unwrap();
        assert!(!open.contains_key(&9_000_001));
        assert_eq!(open.get(&9_000_002).map(String::as_str), Some("def"));
    }
}
