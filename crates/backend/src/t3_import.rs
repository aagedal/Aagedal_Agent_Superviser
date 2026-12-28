//! Cross-platform, read-only importer for T3 Code (`~/.t3/userdata/`) data:
//! - Token usage statistics (`usage-summary-cache-v1.json`) -> [`UsageHistoryStore`] external buckets
//! - Projects (`projection_projects` in `statev2.sqlite` / `state.sqlite`) -> [`Settings::projects`]
//! - Chat threads & messages (`orchestration_v2_projection_threads` / `projection_threads`) ->
//!   built-in `ChatStore` + titles, archive timestamps, and pins
//! - Selected preferences (`settings.json` & `client-settings.json`): worktree auto-cleanup days,
//!   enabled subscription harnesses, sidebar grouping, and speech custom vocabulary
//!
//! All SQLite reads use `rusqlite` in strict read-only mode (`SQLITE_OPEN_READ_ONLY` +
//! `PRAGMA query_only = ON`) so a live T3 Code WAL database is never modified or locked out.
//! Re-running an import is idempotent (deterministic `t3-<id>` chat IDs and keyed usage buckets).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use chrono::DateTime;
use entropy::{Chat, ChatStore};
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use superviser_core::project::{Project, ProjectScript, ProjectScriptKind};
use superviser_core::providers::SubscriptionProvider;

use crate::state::App;
use crate::usage_history::ExternalUsageBucket;

const SOURCE_T3CODE: &str = "t3code";

/// User-selectable categories when importing from T3 Code.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct T3ImportOptions {
    pub import_usage: bool,
    pub import_threads: bool,
    pub import_projects: bool,
    pub import_settings: bool,
    pub include_archived_threads: bool,
}

impl Default for T3ImportOptions {
    fn default() -> Self {
        Self {
            import_usage: true,
            import_threads: true,
            import_projects: true,
            import_settings: true,
            include_archived_threads: true,
        }
    }
}

/// Non-destructive preview of discoverable T3 Code data in a userdata folder.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct T3ImportPreview {
    pub userdata_dir: PathBuf,
    pub database_file: Option<String>,
    pub has_usage_cache: bool,
    pub has_settings: bool,
    pub projects_found: usize,
    pub existing_projects_on_disk: usize,
    pub threads_found: usize,
    pub archived_threads_found: usize,
    pub messages_found: usize,
    pub usage_buckets_found: usize,
    pub usage_total_tokens: u64,
    pub usage_total_cost_usd: f64,
    pub detected_providers: Vec<String>,
    pub detected_worktree_cleanup_days: Option<u32>,
    pub detected_speech_language: Option<String>,
    pub detected_custom_words: usize,
}

/// Summary of what an import run applied into Agent Superviser.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct T3ImportReport {
    pub projects_added: usize,
    pub projects_matched: usize,
    pub scripts_imported: usize,
    pub threads_imported: usize,
    pub threads_updated: usize,
    pub threads_skipped: usize,
    pub messages_imported: usize,
    pub usage_buckets_imported: usize,
    pub providers_enabled: usize,
    pub settings_applied: Vec<String>,
    pub warnings: Vec<String>,
}

/// Resolves T3 Code's default userdata directory (`~/.t3/userdata`, or `T3_USERDATA_DIR` /
/// `T3_HOME/userdata` when overridden).
pub fn default_t3_userdata_dir() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("T3_USERDATA_DIR").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(dir));
    }
    if let Some(home) = std::env::var_os("T3_HOME").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(home).join("userdata"));
    }
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .filter(|v| !v.is_empty())
        .map(|h| PathBuf::from(h).join(".t3").join("userdata"))
}

fn find_t3_database(userdata_dir: &Path) -> Option<(PathBuf, &'static str)> {
    for name in ["statev2.sqlite", "state.sqlite"] {
        let p = userdata_dir.join(name);
        if p.is_file() {
            return Some((p, name));
        }
    }
    None
}

fn open_readonly_sqlite(db_path: &Path) -> anyhow::Result<Connection> {
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = Connection::open_with_flags(db_path, flags)
        .with_context(|| format!("opening T3 Code SQLite database {}", db_path.display()))?;
    let _ = conn.execute_batch("PRAGMA query_only = ON; PRAGMA busy_timeout = 3000;");
    Ok(conn)
}

fn table_exists(conn: &Connection, name: &str) -> bool {
    conn.query_row(
        "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1 LIMIT 1",
        [name],
        |_| Ok(()),
    )
    .is_ok()
}

fn parse_iso_unix(raw: Option<&str>) -> Option<u64> {
    let s = raw?.trim();
    if s.is_empty() {
        return None;
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
        return u64::try_from(dt.timestamp()).ok();
    }
    // Fallback for SQLite `YYYY-MM-DD HH:MM:SS` timestamps without timezone.
    chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S")
        .ok()
        .and_then(|ndt| u64::try_from(ndt.and_utc().timestamp()).ok())
}

/// Generates a deterministic 16-char lowercase hex chat ID from a T3 Code `thread_id` so
/// imported threads satisfy `entropy::ChatStore`'s strict ID validation and re-imports remain
/// 100% idempotent without duplicating threads.
fn deterministic_imported_chat_id(raw_thread_id: &str) -> String {
    // Stable FNV-1a 128-bit hash (platform-independent, zero extra crates).
    let mut h: u128 = 0x6c62_272e_07bb_0142_62b8_2175_6295_c58d;
    for &b in b"t3code:".iter().chain(raw_thread_id.as_bytes()) {
        h ^= u128::from(b);
        h = h.wrapping_mul(0x0000_0000_0100_0000_0000_0000_0000_013b);
    }
    format!("{:016x}", (h ^ (h >> 64)) as u64)
}

#[derive(Debug, Clone)]
struct RawT3Project {
    project_id: String,
    title: String,
    workspace_root: PathBuf,
    scripts: Vec<ProjectScript>,
}

#[derive(Debug, Clone)]
struct RawT3Thread {
    thread_id: String,
    project_id: String,
    title: String,
    created_unix: Option<u64>,
    updated_unix: Option<u64>,
    archived_unix: Option<u64>,
    pinned: bool,
}

#[derive(Debug, Clone)]
struct RawT3Message {
    role: String,
    text: String,
}

fn read_t3_projects(conn: &Connection) -> Vec<RawT3Project> {
    if !table_exists(conn, "projection_projects") {
        return Vec::new();
    }
    let Ok(mut stmt) = conn.prepare(
        "SELECT project_id, title, workspace_root, scripts_json \
         FROM projection_projects \
         WHERE deleted_at IS NULL",
    ) else {
        return Vec::new();
    };
    let Ok(rows) = stmt.query_map([], |row| {
        let project_id: String = row.get(0)?;
        let title: String = row.get(1)?;
        let workspace_root: String = row.get(2)?;
        let scripts_json: Option<String> = row.get(3).ok();
        Ok((project_id, title, workspace_root, scripts_json))
    }) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for row in rows.flatten() {
        let (project_id, title, root_str, scripts_json) = row;
        if root_str.trim().is_empty() {
            continue;
        }
        let scripts = parse_t3_scripts_json(scripts_json.as_deref());
        out.push(RawT3Project {
            project_id,
            title,
            workspace_root: PathBuf::from(root_str),
            scripts,
        });
    }
    out
}

fn parse_t3_scripts_json(raw: Option<&str>) -> Vec<ProjectScript> {
    let Some(text) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Vec::new();
    };
    let Ok(Value::Array(items)) = serde_json::from_str::<Value>(text) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in items {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let command = obj
            .get("command")
            .or_else(|| obj.get("cmd"))
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if command.is_empty() {
            continue;
        }
        let name = obj
            .get("name")
            .or_else(|| obj.get("label"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(command)
            .to_string();
        let lower = name.to_ascii_lowercase();
        let kind = if lower.contains("test") {
            ProjectScriptKind::Test
        } else if lower.contains("build") {
            ProjectScriptKind::Build
        } else if lower.contains("lint") || lower.contains("check") {
            ProjectScriptKind::Lint
        } else if lower.contains("dev") || lower.contains("start") || lower.contains("serve") {
            ProjectScriptKind::Dev
        } else {
            ProjectScriptKind::Custom
        };
        out.push(ProjectScript {
            name,
            command: command.to_string(),
            kind,
        });
    }
    out
}

fn read_t3_threads(conn: &Connection) -> Vec<RawT3Thread> {
    let mut by_id: BTreeMap<String, RawT3Thread> = BTreeMap::new();

    // 1. Prefer Orchestration V2 threads (`statev2.sqlite`).
    if table_exists(conn, "orchestration_v2_projection_threads")
        && let Ok(mut stmt) = conn.prepare(
            "SELECT thread_id, project_id, title, created_at, updated_at, archived_at, payload_json \
             FROM orchestration_v2_projection_threads \
             WHERE deleted_at IS NULL",
        )
        && let Ok(rows) = stmt.query_map([], |row| {
            let thread_id: String = row.get(0)?;
            let project_id: String = row.get(1)?;
            let title: String = row.get(2)?;
            let created_at: Option<String> = row.get(3).ok();
            let updated_at: Option<String> = row.get(4).ok();
            let archived_at: Option<String> = row.get(5).ok();
            let payload_json: Option<String> = row.get(6).ok();
            Ok((
                thread_id,
                project_id,
                title,
                created_at,
                updated_at,
                archived_at,
                payload_json,
            ))
        })
    {
        for (thread_id, project_id, title, created_at, updated_at, archived_at, payload_json) in
            rows.flatten()
        {
            let payload = payload_json
                .as_deref()
                .and_then(|raw| serde_json::from_str::<Value>(raw).ok());
            let settled_at = payload
                .as_ref()
                .and_then(|v| v.get("settledAt").and_then(Value::as_str))
                .and_then(|s| parse_iso_unix(Some(s)));
            let archived_unix = parse_iso_unix(archived_at.as_deref()).or(settled_at);
            let pinned = payload
                .as_ref()
                .and_then(|v| v.get("pinnedAt"))
                .is_some_and(|v| !v.is_null());
            by_id.insert(
                thread_id.clone(),
                RawT3Thread {
                    thread_id,
                    project_id,
                    title,
                    created_unix: parse_iso_unix(created_at.as_deref()),
                    updated_unix: parse_iso_unix(updated_at.as_deref()),
                    archived_unix,
                    pinned,
                },
            );
        }
    }

    // 2. Also include any non-overlapping legacy `projection_threads` rows.
    if table_exists(conn, "projection_threads")
        && let Ok(mut stmt) = conn.prepare(
            "SELECT thread_id, project_id, title, created_at, updated_at, archived_at, settled_at, pinned_at \
             FROM projection_threads \
             WHERE deleted_at IS NULL",
        )
        && let Ok(rows) = stmt.query_map([], |row| {
            let thread_id: String = row.get(0)?;
            let project_id: String = row.get(1)?;
            let title: String = row.get(2)?;
            let created_at: Option<String> = row.get(3).ok();
            let updated_at: Option<String> = row.get(4).ok();
            let archived_at: Option<String> = row.get(5).ok();
            let settled_at: Option<String> = row.get(6).ok();
            let pinned_at: Option<String> = row.get(7).ok();
            Ok((
                thread_id,
                project_id,
                title,
                created_at,
                updated_at,
                archived_at,
                settled_at,
                pinned_at,
            ))
        })
    {
        for (thread_id, project_id, title, created_at, updated_at, archived_at, settled_at, pinned_at) in
            rows.flatten()
        {
            by_id.entry(thread_id.clone()).or_insert_with(|| RawT3Thread {
                thread_id,
                project_id,
                title,
                created_unix: parse_iso_unix(created_at.as_deref()),
                updated_unix: parse_iso_unix(updated_at.as_deref()),
                archived_unix: parse_iso_unix(archived_at.as_deref())
                    .or_else(|| parse_iso_unix(settled_at.as_deref())),
                pinned: pinned_at.is_some_and(|s| !s.trim().is_empty()),
            });
        }
    }

    by_id.into_values().collect()
}

fn read_t3_messages_by_thread(conn: &Connection) -> HashMap<String, Vec<RawT3Message>> {
    let mut by_thread: HashMap<String, Vec<RawT3Message>> = HashMap::new();

    if table_exists(conn, "orchestration_v2_projection_messages")
        && let Ok(mut stmt) = conn.prepare(
            "SELECT thread_id, role, payload_json \
             FROM orchestration_v2_projection_messages \
             ORDER BY thread_id ASC, created_at ASC, rowid ASC",
        )
        && let Ok(rows) = stmt.query_map([], |row| {
            let thread_id: String = row.get(0)?;
            let role: String = row.get(1)?;
            let payload_json: Option<String> = row.get(2).ok();
            Ok((thread_id, role, payload_json))
        })
    {
        for (thread_id, role, payload_json) in rows.flatten() {
            let Some(text) = payload_json
                .as_deref()
                .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
                .and_then(|v| v.get("text").and_then(Value::as_str).map(str::to_string))
                .filter(|t| !t.trim().is_empty())
            else {
                continue;
            };
            let normalized_role = normalize_t3_role(&role);
            by_thread
                .entry(thread_id)
                .or_default()
                .push(RawT3Message {
                    role: normalized_role,
                    text,
                });
        }
    }

    if table_exists(conn, "projection_thread_messages")
        && let Ok(mut stmt) = conn.prepare(
            "SELECT thread_id, role, text \
             FROM projection_thread_messages \
             ORDER BY thread_id ASC, created_at ASC, rowid ASC",
        )
        && let Ok(rows) = stmt.query_map([], |row| {
            let thread_id: String = row.get(0)?;
            let role: String = row.get(1)?;
            let text: String = row.get(2)?;
            Ok((thread_id, role, text))
        })
    {
        let mut legacy_by_thread: HashMap<String, Vec<RawT3Message>> = HashMap::new();
        for (thread_id, role, text) in rows.flatten() {
            if text.trim().is_empty() {
                continue;
            }
            legacy_by_thread
                .entry(thread_id)
                .or_default()
                .push(RawT3Message {
                    role: normalize_t3_role(&role),
                    text,
                });
        }
        for (tid, msgs) in legacy_by_thread {
            by_thread.entry(tid).or_insert(msgs);
        }
    }

    by_thread
}

fn normalize_t3_role(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "user" => "user".to_string(),
        "assistant" => "assistant".to_string(),
        "system" => "system".to_string(),
        _ => "assistant".to_string(),
    }
}

fn read_t3_usage_buckets(userdata_dir: &Path) -> Vec<ExternalUsageBucket> {
    let path = userdata_dir.join("usage-summary-cache-v1.json");
    let Ok(raw) = std::fs::read_to_string(&path) else {
        return Vec::new();
    };
    let Ok(root) = serde_json::from_str::<Value>(&raw) else {
        return Vec::new();
    };
    let Some(entries) = root.get("entries").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut aggregated: BTreeMap<(String, String, String), ExternalUsageBucket> = BTreeMap::new();
    for entry in entries {
        let Some(buckets) = entry
            .get("summary")
            .and_then(|s| s.get("buckets"))
            .and_then(Value::as_array)
        else {
            continue;
        };
        for b in buckets {
            let Some(day) = b.get("day").and_then(Value::as_str).map(str::trim) else {
                continue;
            };
            if day.len() != 10 {
                continue;
            }
            let provider = b
                .get("provider")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("unknown")
                .to_string();
            let model = b
                .get("model")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|m| !m.is_empty())
                .unwrap_or("unknown")
                .to_string();
            let totals = b.get("totals");
            let uncached_in = totals
                .and_then(|t| t.get("uncachedInputTokens"))
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let cached_in = totals
                .and_then(|t| t.get("cachedInputTokens"))
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let cache_create = totals
                .and_then(|t| t.get("cacheCreationTokens"))
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let output = totals
                .and_then(|t| t.get("outputTokens"))
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let reasoning = totals
                .and_then(|t| t.get("reasoningTokens"))
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let records = b.get("records").and_then(Value::as_u64).unwrap_or(0);
            let cost = b
                .get("costUsd")
                .and_then(Value::as_f64)
                .filter(|c| c.is_finite() && *c >= 0.0)
                .unwrap_or(0.0);

            let prompt_tokens = uncached_in
                .saturating_add(cached_in)
                .saturating_add(cache_create);
            let completion_tokens = output.saturating_add(reasoning);
            if prompt_tokens == 0 && completion_tokens == 0 && records == 0 {
                continue;
            }

            let key = (day.to_string(), provider.clone(), model.clone());
            let acc = aggregated
                .entry(key)
                .or_insert_with(|| ExternalUsageBucket {
                    source: SOURCE_T3CODE.to_string(),
                    date: day.to_string(),
                    provider,
                    model,
                    ..ExternalUsageBucket::default()
                });
            acc.requests = acc.requests.saturating_add(records);
            acc.prompt_tokens = acc.prompt_tokens.saturating_add(prompt_tokens);
            acc.cached_tokens = acc.cached_tokens.saturating_add(cached_in);
            acc.completion_tokens = acc.completion_tokens.saturating_add(completion_tokens);
            acc.cost_usd += cost;
        }
    }
    aggregated.into_values().collect()
}

#[derive(Debug, Default)]
struct ParsedT3Settings {
    providers: Vec<SubscriptionProvider>,
    worktree_settled_days: Option<u32>,
    sidebar_group_by_project: Option<bool>,
    speech_language: Option<String>,
    speech_custom_words: Vec<String>,
}

fn read_t3_settings(userdata_dir: &Path) -> (bool, ParsedT3Settings) {
    let mut parsed = ParsedT3Settings::default();
    let mut found_any = false;

    if let Ok(raw) = std::fs::read_to_string(userdata_dir.join("settings.json"))
        && let Ok(val) = serde_json::from_str::<Value>(&raw)
    {
        found_any = true;
        if let Some(days) = val
            .get("storageCleanup")
            .and_then(|sc| sc.get("worktreeSettledAfterDays"))
            .and_then(Value::as_u64)
            .and_then(|n| u32::try_from(n).ok())
            .filter(|&d| d > 0)
        {
            parsed.worktree_settled_days = Some(days.min(365));
        }
        if let Some(instances) = val.get("providerInstances").and_then(Value::as_object) {
            for (k, v) in instances {
                let enabled = v
                    .get("enabled")
                    .and_then(Value::as_bool)
                    .unwrap_or(true);
                if !enabled {
                    continue;
                }
                let mapped = match k.to_ascii_lowercase().as_str() {
                    "claudeagent" | "claude" => Some(SubscriptionProvider::Claude),
                    "codex" => Some(SubscriptionProvider::Codex),
                    "antigravity" => Some(SubscriptionProvider::Antigravity),
                    "opencode" => Some(SubscriptionProvider::OpenCodeGo),
                    _ => None,
                };
                if let Some(p) = mapped
                    && !parsed.providers.contains(&p)
                {
                    parsed.providers.push(p);
                }
            }
        }
    }

    if let Ok(raw) = std::fs::read_to_string(userdata_dir.join("client-settings.json"))
        && let Ok(val) = serde_json::from_str::<Value>(&raw)
    {
        found_any = true;
        if let Some(mode) = val
            .get("sidebarProjectGroupingMode")
            .and_then(Value::as_str)
        {
            let lower = mode.to_ascii_lowercase();
            if lower.contains("flat") || lower == "none" || lower == "chronological" {
                parsed.sidebar_group_by_project = Some(false);
            } else if lower.contains("project") || lower == "grouped" {
                parsed.sidebar_group_by_project = Some(true);
            }
        }
        if let Some(lang) = val
            .get("speechLanguage")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            parsed.speech_language = Some(lang.to_string());
        }
        if let Some(words) = val.get("speechCustomWords").and_then(Value::as_array) {
            for w in words {
                if let Some(s) = w.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                    parsed.speech_custom_words.push(s.to_string());
                }
            }
        }
    }

    (found_any, parsed)
}

/// Scans a T3 Code userdata folder read-only and returns counts of importable items.
pub fn inspect_t3_userdata(userdata_dir: &Path) -> anyhow::Result<T3ImportPreview> {
    if !userdata_dir.is_dir() {
        bail!(
            "T3 Code userdata folder not found at {}",
            userdata_dir.display()
        );
    }
    let mut preview = T3ImportPreview {
        userdata_dir: userdata_dir.to_path_buf(),
        ..T3ImportPreview::default()
    };

    if let Some((db_path, db_name)) = find_t3_database(userdata_dir) {
        preview.database_file = Some(db_name.to_string());
        let conn = open_readonly_sqlite(&db_path)?;
        let projects = read_t3_projects(&conn);
        preview.projects_found = projects.len();
        preview.existing_projects_on_disk = projects
            .iter()
            .filter(|p| p.workspace_root.is_dir())
            .count();

        let threads = read_t3_threads(&conn);
        preview.threads_found = threads.len();
        preview.archived_threads_found = threads
            .iter()
            .filter(|t| t.archived_unix.is_some())
            .count();

        let msgs = read_t3_messages_by_thread(&conn);
        preview.messages_found = msgs.values().map(Vec::len).sum();
    }

    let buckets = read_t3_usage_buckets(userdata_dir);
    preview.has_usage_cache = !buckets.is_empty();
    preview.usage_buckets_found = buckets.len();
    preview.usage_total_tokens = buckets
        .iter()
        .map(|b| b.prompt_tokens.saturating_add(b.completion_tokens))
        .sum();
    preview.usage_total_cost_usd = buckets.iter().map(|b| b.cost_usd).sum();

    let (has_settings, parsed_settings) = read_t3_settings(userdata_dir);
    preview.has_settings = has_settings;
    preview.detected_providers = parsed_settings
        .providers
        .iter()
        .map(|p| p.label().to_string())
        .collect();
    preview.detected_worktree_cleanup_days = parsed_settings.worktree_settled_days;
    preview.detected_speech_language = parsed_settings.speech_language;
    preview.detected_custom_words = parsed_settings.speech_custom_words.len();

    Ok(preview)
}

/// Imports selected T3 Code data (usage statistics, projects, threads, and settings) into `app`.
/// Runs synchronously (call inside `spawn_blocking` from async/UI code) and is safe to re-run.
pub fn import_from_t3_code(
    app: &App,
    userdata_dir: &Path,
    options: T3ImportOptions,
) -> anyhow::Result<T3ImportReport> {
    if !userdata_dir.is_dir() {
        bail!(
            "T3 Code userdata folder not found at {}",
            userdata_dir.display()
        );
    }
    let mut report = T3ImportReport::default();

    // 1. Token usage statistics
    if options.import_usage {
        let buckets = read_t3_usage_buckets(userdata_dir);
        if !buckets.is_empty() {
            report.usage_buckets_imported = app.usage_history.upsert_external_buckets(buckets);
        }
    }

    // 2. Projects & threads from SQLite
    if (options.import_projects || options.import_threads)
        && let Some((db_path, _)) = find_t3_database(userdata_dir)
    {
        let conn = open_readonly_sqlite(&db_path)?;
        let raw_projects = read_t3_projects(&conn);

        // Map T3 project_id -> Agent Superviser project_id (matching by canonical folder path).
        let mut existing_by_root: HashMap<PathBuf, Project> = {
            let settings = app.settings.lock().unwrap_or_else(|e| e.into_inner());
            settings
                .projects
                .iter()
                .map(|p| {
                    let canon = std::fs::canonicalize(p.main())
                        .unwrap_or_else(|_| p.main().to_path_buf());
                    (canon, p.clone())
                })
                .collect()
        };

        let mut t3_proj_to_superviser: HashMap<String, String> = HashMap::new();

        for raw_p in raw_projects {
            if !raw_p.workspace_root.is_dir() {
                continue;
            }
            let canon = std::fs::canonicalize(&raw_p.workspace_root)
                .unwrap_or_else(|_| raw_p.workspace_root.clone());
            if let Some(mut existing) = existing_by_root.get(&canon).cloned() {
                report.projects_matched += 1;
                t3_proj_to_superviser.insert(raw_p.project_id.clone(), existing.id.clone());
                if options.import_projects && !raw_p.scripts.is_empty() {
                    let mut added = 0usize;
                    for s in raw_p.scripts {
                        if !existing
                            .scripts
                            .iter()
                            .any(|e| e.command.trim() == s.command.trim())
                        {
                            existing.scripts.push(s);
                            added += 1;
                        }
                    }
                    if added > 0
                        && app.save_project(existing.clone()).is_ok()
                    {
                        report.scripts_imported += added;
                        existing_by_root.insert(canon, existing);
                    }
                }
            } else if options.import_projects {
                let mut new_proj = Project::new(canon.clone());
                if !raw_p.title.trim().is_empty() {
                    new_proj.name = raw_p.title.trim().to_string();
                }
                let script_count = raw_p.scripts.len();
                new_proj.scripts = raw_p.scripts;
                match app.save_project(new_proj) {
                    Ok(saved) => {
                        report.projects_added += 1;
                        report.scripts_imported += script_count;
                        t3_proj_to_superviser.insert(raw_p.project_id.clone(), saved.id.clone());
                        existing_by_root.insert(canon, saved);
                    }
                    Err(e) => {
                        report.warnings.push(format!(
                            "Skipped project `{}`: {e:#}",
                            raw_p.workspace_root.display()
                        ));
                    }
                }
            }
        }

        if options.import_threads {
            let raw_threads = read_t3_threads(&conn);
            let msgs_by_thread = read_t3_messages_by_thread(&conn);
            let store = ChatStore::in_data_dir(&app.paths.data);

            for thread in raw_threads {
                if !options.include_archived_threads && thread.archived_unix.is_some() {
                    report.threads_skipped += 1;
                    continue;
                }
                let Some(sup_project_id) = t3_proj_to_superviser.get(&thread.project_id) else {
                    report.threads_skipped += 1;
                    continue;
                };
                let Some(msgs) = msgs_by_thread.get(&thread.thread_id) else {
                    report.threads_skipped += 1;
                    continue;
                };
                if msgs.is_empty() {
                    report.threads_skipped += 1;
                    continue;
                }

                let chat_id = deterministic_imported_chat_id(&thread.thread_id);
                let existing = store.load(sup_project_id, &chat_id).ok();
                if let Some(ref existing_chat) = existing {
                    // Never clobber follow-up messages or edits added locally inside Agent
                    // Superviser: only refresh when the existing transcript is still an exact
                    // prefix of the T3 Code transcript.
                    let local_diverged = existing_chat.messages.len() > msgs.len()
                        || existing_chat.messages.iter().zip(msgs.iter()).any(|(em, tm)| {
                            em.get("role").and_then(|v| v.as_str()) != Some(tm.role.as_str())
                                || em.get("content").and_then(|v| v.as_str())
                                    != Some(tm.text.as_str())
                        });
                    if local_diverged {
                        report.threads_skipped += 1;
                        continue;
                    }
                }
                let already_exists = existing.is_some();
                let mut chat = Chat::new(sup_project_id);
                chat.id = chat_id.clone();
                if !thread.title.trim().is_empty() {
                    chat.title = thread.title.trim().to_string();
                }
                if let Some(ts) = thread.created_unix {
                    chat.created = ts;
                }
                if let Some(ts) = thread.updated_unix {
                    chat.updated = ts;
                }
                for m in msgs {
                    chat.messages.push(json!({
                        "role": m.role,
                        "content": m.text,
                    }));
                }
                if let Err(e) = store.save(&mut chat) {
                    report.warnings.push(format!(
                        "Failed saving imported thread `{}`: {e:#}",
                        thread.title
                    ));
                    continue;
                }

                if !thread.title.trim().is_empty() {
                    let _ = app.set_chat_title(
                        sup_project_id,
                        &chat_id,
                        Some(thread.title.trim().to_string()),
                    );
                }
                if let Some(archived_ts) = thread.archived_unix {
                    let _ = app.set_chat_archived_at(sup_project_id, &chat_id, true, archived_ts);
                }
                if thread.pinned {
                    let _ = app.set_chat_pinned(sup_project_id, &chat_id, true);
                }

                report.messages_imported += msgs.len();
                if already_exists {
                    report.threads_updated += 1;
                } else {
                    report.threads_imported += 1;
                }
            }
        }
    }

    // 3. Settings
    if options.import_settings {
        let (_, parsed) = read_t3_settings(userdata_dir);
        if let Some(days) = parsed.worktree_settled_days
            && app.set_worktree_auto_cleanup_days(Some(days)).is_ok()
        {
            report
                .settings_applied
                .push(format!("Worktree auto-cleanup: {days} days"));
        }
        if !parsed.providers.is_empty() {
            let mut newly_enabled = 0usize;
            for provider in parsed.providers {
                if !app.is_subscription_provider_enabled(provider)
                    && app.set_subscription_provider_enabled(provider, true).is_ok()
                {
                    newly_enabled += 1;
                }
            }
            if newly_enabled > 0 {
                report.providers_enabled = newly_enabled;
                report.settings_applied.push(format!(
                    "Enabled {newly_enabled} subscription harness{}",
                    if newly_enabled == 1 { "" } else { "es" }
                ));
            }
        }
        if let Some(group_by_proj) = parsed.sidebar_group_by_project {
            let mut settings = app.settings.lock().unwrap_or_else(|e| e.into_inner());
            settings.sidebar_group_by_project = group_by_proj;
            drop(settings);
            if app.save_settings().is_ok() {
                report.settings_applied.push(format!(
                    "Sidebar project grouping: {}",
                    if group_by_proj { "On" } else { "Off" }
                ));
            }
        }
        if parsed.speech_language.is_some() || !parsed.speech_custom_words.is_empty() {
            if let Some(lang) = parsed.speech_language {
                let cur_lang = app.speech.settings().language;
                if (cur_lang.trim().is_empty() || cur_lang.eq_ignore_ascii_case("auto"))
                    && app
                        .speech
                        .update_settings(|s| {
                            s.language = lang.clone();
                        })
                        .is_ok()
                {
                    report
                        .settings_applied
                        .push(format!("Speech language: {lang}"));
                }
            }
            if !parsed.speech_custom_words.is_empty() {
                let existing: HashSet<String> = app
                    .speech
                    .settings()
                    .custom_vocabulary
                    .iter()
                    .map(|w| w.to_ascii_lowercase())
                    .collect();
                let new_words: Vec<String> = parsed
                    .speech_custom_words
                    .into_iter()
                    .filter(|w| !existing.contains(&w.to_ascii_lowercase()))
                    .collect();
                if !new_words.is_empty() {
                    let joined = new_words.join("\n");
                    if app
                        .speech
                        .add_vocabulary_terms(crate::speech::VocabularyScope::Shared, &joined)
                        .is_ok()
                    {
                        report.settings_applied.push(format!(
                            "Merged {} speech vocabulary term(s)",
                            new_words.len()
                        ));
                    }
                }
            }
        }
    }

    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::usage_history::UsagePeriod;
    use superviser_core::paths::Paths;

    fn build_fake_t3_userdata(root: &Path, project_dir: &Path) {
        std::fs::create_dir_all(root).unwrap();
        let db_path = root.join("statev2.sqlite");
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE projection_projects (
                project_id TEXT PRIMARY KEY,
                title TEXT NOT NULL,
                workspace_root TEXT NOT NULL,
                scripts_json TEXT NOT NULL,
                deleted_at TEXT
            );
            CREATE TABLE orchestration_v2_projection_threads (
                thread_id TEXT PRIMARY KEY,
                project_id TEXT NOT NULL,
                title TEXT NOT NULL,
                created_at TEXT,
                updated_at TEXT,
                archived_at TEXT,
                deleted_at TEXT,
                payload_json TEXT
            );
            CREATE TABLE orchestration_v2_projection_messages (
                message_id TEXT PRIMARY KEY,
                thread_id TEXT NOT NULL,
                role TEXT NOT NULL,
                created_at TEXT,
                payload_json TEXT
            );",
        )
        .unwrap();

        conn.execute(
            "INSERT INTO projection_projects VALUES (?1, ?2, ?3, ?4, NULL)",
            rusqlite::params![
                "p1",
                "Demo Repo",
                project_dir.to_string_lossy().to_string(),
                r#"[{"name":"Run tests","command":"cargo test"}]"#,
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO orchestration_v2_projection_threads VALUES (?1, ?2, ?3, ?4, ?5, ?6, NULL, ?7)",
            rusqlite::params![
                "th-1",
                "p1",
                "Refactor parser",
                "2026-12-20T10:00:00Z",
                "2026-12-20T11:00:00Z",
                Option::<String>::None,
                r#"{"pinnedAt":"2026-12-20T11:00:00Z"}"#,
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO orchestration_v2_projection_threads VALUES (?1, ?2, ?3, ?4, ?5, ?6, NULL, ?7)",
            rusqlite::params![
                "th-2",
                "p1",
                "Old settled task",
                "2026-12-10T10:00:00Z",
                "2026-12-10T11:00:00Z",
                "2026-12-12T12:00:00Z",
                r#"{"settledAt":"2026-12-12T12:00:00Z"}"#,
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO orchestration_v2_projection_messages VALUES ('m1','th-1','user','2026-12-20T10:00:00Z',?1)",
            [r#"{"text":"Please refactor the parser."}"#],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO orchestration_v2_projection_messages VALUES ('m2','th-1','assistant','2026-12-20T10:01:00Z',?1)",
            [r#"{"text":"Done! Split it into two modules."}"#],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO orchestration_v2_projection_messages VALUES ('m3','th-2','user','2026-12-10T10:00:00Z',?1)",
            [r#"{"text":"Fix warning"}"#],
        )
        .unwrap();

        let usage_json = json!({
            "version": 1,
            "entries": [{
                "key": "all",
                "summary": {
                    "buckets": [{
                        "day": "2026-12-20",
                        "provider": "claudeAgent",
                        "model": "claude-opus-4-6",
                        "totals": {
                            "uncachedInputTokens": 1000,
                            "cachedInputTokens": 4000,
                            "cacheCreationTokens": 500,
                            "outputTokens": 800,
                            "reasoningTokens": 200
                        },
                        "costUsd": 0.42,
                        "records": 5
                    }]
                }
            }]
        });
        std::fs::write(
            root.join("usage-summary-cache-v1.json"),
            serde_json::to_string(&usage_json).unwrap(),
        )
        .unwrap();

        let settings_json = json!({
            "storageCleanup": { "worktreeSettledAfterDays": 14 },
            "providerInstances": {
                "claudeAgent": { "enabled": true },
                "codex": { "enabled": false }
            }
        });
        std::fs::write(
            root.join("settings.json"),
            serde_json::to_string(&settings_json).unwrap(),
        )
        .unwrap();

        let client_settings = json!({
            "sidebarProjectGroupingMode": "flat",
            "speechLanguage": "en",
            "speechCustomWords": ["Superviser", "MoEShift"]
        });
        std::fs::write(
            root.join("client-settings.json"),
            serde_json::to_string(&client_settings).unwrap(),
        )
        .unwrap();
    }

    #[test]
    fn preview_and_idempotent_import_from_t3_code() {
        let dir = std::env::temp_dir().join(format!(
            "superviser-t3-import-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let t3_dir = dir.join("t3-userdata");
        let project_dir = dir.join("demo-repo");
        std::fs::create_dir_all(&project_dir).unwrap();
        build_fake_t3_userdata(&t3_dir, &project_dir);

        let preview = inspect_t3_userdata(&t3_dir).unwrap();
        assert_eq!(preview.database_file.as_deref(), Some("statev2.sqlite"));
        assert_eq!(preview.projects_found, 1);
        assert_eq!(preview.threads_found, 2);
        assert_eq!(preview.archived_threads_found, 1);
        assert_eq!(preview.messages_found, 3);
        assert_eq!(preview.usage_buckets_found, 1);
        assert_eq!(preview.usage_total_tokens, 6500);
        assert_eq!(preview.detected_worktree_cleanup_days, Some(14));

        let app = App::new_with_paths(Paths::at(dir.join("app-data")), false).unwrap();
        let report1 = import_from_t3_code(&app, &t3_dir, T3ImportOptions::default()).unwrap();
        assert_eq!(report1.projects_added, 1);
        assert_eq!(report1.scripts_imported, 1);
        assert_eq!(report1.threads_imported, 2, "report1={report1:?}");
        assert_eq!(report1.messages_imported, 3);
        assert_eq!(report1.usage_buckets_imported, 1);
        assert_eq!(report1.providers_enabled, 1);
        assert_eq!(app.worktree_auto_cleanup_days(), Some(14));
        assert!(app.is_subscription_provider_enabled(SubscriptionProvider::Claude));
        assert!(!app.is_subscription_provider_enabled(SubscriptionProvider::Codex));

        // Verify imported usage stays separate from local savings while showing accurate totals.
        let local_sum = app.usage_summary(UsagePeriod::AllTime);
        assert_eq!(local_sum.total_tokens(), 0);
        let imp_sum = app.imported_usage_summary(UsagePeriod::AllTime);
        assert_eq!(imp_sum.total_requests, 5);
        assert_eq!(imp_sum.prompt_tokens, 5500);
        assert_eq!(imp_sum.cached_tokens, 4000);
        assert_eq!(imp_sum.completion_tokens, 1000);
        assert!((imp_sum.total_cost_usd - 0.42).abs() < 1e-6);

        // Re-importing must be idempotent: no duplicate projects, threads, or doubled tokens.
        let report2 = import_from_t3_code(&app, &t3_dir, T3ImportOptions::default()).unwrap();
        assert_eq!(report2.projects_added, 0);
        assert_eq!(report2.projects_matched, 1);
        assert_eq!(report2.threads_imported, 0);
        assert_eq!(report2.threads_updated, 2);
        let imp_sum2 = app.imported_usage_summary(UsagePeriod::AllTime);
        assert_eq!(imp_sum2.total_tokens(), 6500);

        // Appending a local follow-up message in Agent Superviser must prevent subsequent T3
        // re-imports from wiping local progress.
        let sup_proj_id = app.settings.lock().unwrap().projects[0].id.clone();
        let store = ChatStore::in_data_dir(&app.paths.data);
        let imported_id = deterministic_imported_chat_id("th-1");
        let mut local_chat = store.load(&sup_proj_id, &imported_id).unwrap();
        let orig_len = local_chat.messages.len();
        local_chat.messages.push(json!({
            "role": "user",
            "content": "Follow-up written in Agent Superviser",
        }));
        store.save(&mut local_chat).unwrap();

        let report3 = import_from_t3_code(&app, &t3_dir, T3ImportOptions::default()).unwrap();
        assert_eq!(report3.threads_skipped, 1);
        assert_eq!(report3.threads_updated, 1);
        let preserved = store.load(&sup_proj_id, &imported_id).unwrap();
        assert_eq!(preserved.messages.len(), orig_len + 1);
        assert_eq!(
            preserved.messages.last().and_then(|m| m.get("content")).and_then(|v| v.as_str()),
            Some("Follow-up written in Agent Superviser")
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
