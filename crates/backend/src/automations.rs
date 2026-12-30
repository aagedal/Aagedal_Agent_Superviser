//! Scheduled automations: persisted recurring & one-shot agent tasks, background scheduler,
//! Entropy [`ToolProvider`], and capability-authenticated Streamable HTTP MCP endpoint for ACP
//! harnesses (`/projects/<id>/automations/mcp`).

use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, bail};
use chrono::{Datelike, Local, MappedLocalTime, NaiveDateTime, TimeZone, Timelike};
use entropy::{ApprovalPolicy, OutputCallback, ToolProvider};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use superviser_core::hardware::SystemMemorySnapshot;
use superviser_core::installed::InstalledModel;
use superviser_core::model_families::{
    RawCloudModel, group_cloud_models, resolve_cloud_model,
};
use superviser_core::providers::{self, SubscriptionProvider};
use superviser_core::sandbox::Isolation;
use superviser_core::secrets;
use tokio::sync::{Notify, watch};

use crate::acp::AcpBackend;
use crate::agent::{self, TurnOptions};
use crate::events::{AppEvent, EventBus};
use crate::git;
use crate::state::{App, ChatWorktree, McpEndpointKind};

pub const TOOL_AUTOMATION_LIST: &str = "automation_list";
pub const TOOL_AUTOMATION_CREATE: &str = "automation_create";
pub const TOOL_AUTOMATION_UPDATE: &str = "automation_update";
pub const TOOL_AUTOMATION_DELETE: &str = "automation_delete";
pub const TOOL_AUTOMATION_RUN_NOW: &str = "automation_run_now";

pub const ALL_AUTOMATION_TOOL_NAMES: &[&str] = &[
    TOOL_AUTOMATION_LIST,
    TOOL_AUTOMATION_CREATE,
    TOOL_AUTOMATION_UPDATE,
    TOOL_AUTOMATION_DELETE,
    TOOL_AUTOMATION_RUN_NOW,
];

const AUTOMATIONS_STORE_FILENAME: &str = "automations.json";
const MAX_HISTORY_PER_AUTOMATION: usize = 20;
const MAX_INTERVAL_MINUTES: u32 = 30 * 24 * 60; // 30 days
const SCHEDULER_MAX_SLEEP_SECS: u64 = 30;
const MAX_PROMPT_CHARS: usize = 16_000;
const MAX_NAME_CHARS: usize = 120;
const MAX_PRE_CHECK_CHARS: usize = 1_000;
#[cfg(target_os = "macos")]
const PRE_CHECK_TIMEOUT_SECS: u64 = 15;
#[cfg(target_os = "macos")]
const MAX_PRE_CHECK_OUTPUT_BYTES: usize = 4_096;

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn default_true() -> bool {
    true
}

/// When an automation runs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AutomationSchedule {
    /// Run once at a specific Unix timestamp (auto-pauses after firing).
    Once { at_unix: u64 },
    /// Run every `every_minutes` minutes (`1..=43200`).
    Interval { every_minutes: u32 },
    /// Run every day at local `hour:minute`.
    Daily { hour: u8, minute: u8 },
    /// Run on specific local weekdays (`1 = Mon .. 7 = Sun`) at `hour:minute`.
    Weekly {
        weekdays: Vec<u8>,
        hour: u8,
        minute: u8,
    },
    /// Standard 5-field cron expression (`min hour dom month dow`) in local time.
    Cron { expression: String },
}

const MAX_REASONABLE_UNIX: u64 = 253_402_300_799; // 9999-12-31T23:59:59Z
const MAX_ONCE_DELAY_MINUTES: u64 = 525_600 * 10; // 10 years

fn safe_local_from_unix(ts: u64) -> Option<chrono::DateTime<Local>> {
    if ts > MAX_REASONABLE_UNIX {
        return None;
    }
    let secs = i64::try_from(ts).ok()?;
    Local.timestamp_opt(secs, 0).single()
}

/// Every instant `naive` maps to in the local timezone, in chronological order: none in a DST
/// spring-forward gap, two in a fall-back fold.
///
/// `MappedLocalTime::earliest()`/`latest()` can't be used for this: chrono's Unix backend orders
/// a fold by UTC offset (standard time first), which is the *later* instant, while its Windows
/// backend puts the earlier instant first.
fn local_instants(naive: NaiveDateTime) -> Vec<i64> {
    match Local.from_local_datetime(&naive) {
        MappedLocalTime::Single(dt) => vec![dt.timestamp()],
        MappedLocalTime::Ambiguous(a, b) => {
            let (a, b) = (a.timestamp(), b.timestamp());
            vec![a.min(b), a.max(b)]
        }
        MappedLocalTime::None => Vec::new(),
    }
}

/// Resolves `naive` in the local timezone to the first Unix timestamp strictly greater than
/// `after_unix`, so in a DST fall-back fold the second occurrence is used once the first passed.
fn local_timestamp_after(naive: NaiveDateTime, after_unix: u64) -> Option<u64> {
    let after = i64::try_from(after_unix).ok()?;
    let ts = local_instants(naive).into_iter().find(|&ts| ts > after)?;
    u64::try_from(ts).ok()
}

/// Resolves `naive` to its *first* local occurrence if that is strictly after `after_unix`.
///
/// Daily and Weekly schedules fire once per matching local day, so on a DST fall-back day the
/// repeated wall-clock time must not also resolve to its second occurrence: `claim_due`
/// reschedules right after a run, and `local_timestamp_after` would then fire the same day's run
/// again an hour later. Cron keeps that behaviour because it walks every naive minute.
fn local_first_occurrence_after(naive: NaiveDateTime, after_unix: u64) -> Option<u64> {
    let ts = u64::try_from(*local_instants(naive).first()?).ok()?;
    (ts > after_unix).then_some(ts)
}

impl AutomationSchedule {
    pub fn kind_key(&self) -> &'static str {
        match self {
            Self::Once { .. } => "once",
            Self::Interval { .. } => "interval",
            Self::Daily { .. } => "daily",
            Self::Weekly { .. } => "weekly",
            Self::Cron { .. } => "cron",
        }
    }

    /// Normalizes and validates the schedule.
    pub fn normalized(self) -> anyhow::Result<Self> {
        match self {
            Self::Once { at_unix } => {
                if at_unix == 0 || at_unix > MAX_REASONABLE_UNIX {
                    bail!("One-time schedule requires a valid timestamp.");
                }
                Ok(Self::Once { at_unix })
            }
            Self::Interval { every_minutes } => {
                if every_minutes == 0 {
                    bail!("Interval must be at least 1 minute.");
                }
                Ok(Self::Interval {
                    every_minutes: every_minutes.min(MAX_INTERVAL_MINUTES),
                })
            }
            Self::Daily { hour, minute } => {
                if hour > 23 || minute > 59 {
                    bail!("Daily time must have hour 0–23 and minute 0–59.");
                }
                Ok(Self::Daily { hour, minute })
            }
            Self::Weekly {
                mut weekdays,
                hour,
                minute,
            } => {
                if hour > 23 || minute > 59 {
                    bail!("Weekly time must have hour 0–23 and minute 0–59.");
                }
                weekdays.retain(|d| (1..=7).contains(d));
                weekdays.sort_unstable();
                weekdays.dedup();
                if weekdays.is_empty() {
                    bail!("Weekly schedule requires at least one weekday (1=Mon .. 7=Sun).");
                }
                Ok(Self::Weekly {
                    weekdays,
                    hour,
                    minute,
                })
            }
            Self::Cron { expression } => {
                let expr = expression.trim().to_string();
                ParsedCron::parse(&expr)?;
                Ok(Self::Cron { expression: expr })
            }
        }
    }

    /// Computes the next Unix timestamp strictly greater than `after_unix` when this schedule fires.
    pub fn next_run_after(&self, after_unix: u64) -> Option<u64> {
        match self {
            Self::Once { at_unix } => {
                (*at_unix > after_unix && *at_unix <= MAX_REASONABLE_UNIX).then_some(*at_unix)
            }
            Self::Interval { every_minutes } => {
                let step = u64::from((*every_minutes).max(1)) * 60;
                let next = after_unix.saturating_add(step);
                (next <= MAX_REASONABLE_UNIX).then_some(next)
            }
            Self::Daily { hour, minute } => {
                let base = safe_local_from_unix(after_unix)?;
                let mut date = base.date_naive();
                for _ in 0..4 {
                    if let Some(naive) = date.and_hms_opt(u32::from(*hour), u32::from(*minute), 0)
                        && let Some(ts) = local_first_occurrence_after(naive, after_unix)
                    {
                        return Some(ts);
                    }
                    date = date.succ_opt()?;
                }
                None
            }
            Self::Weekly {
                weekdays,
                hour,
                minute,
            } => {
                if weekdays.is_empty() {
                    return None;
                }
                let base = safe_local_from_unix(after_unix)?;
                let mut date = base.date_naive();
                for _ in 0..15 {
                    let dow = date.weekday().number_from_monday() as u8;
                    if weekdays.contains(&dow)
                        && let Some(naive) =
                            date.and_hms_opt(u32::from(*hour), u32::from(*minute), 0)
                        && let Some(ts) = local_first_occurrence_after(naive, after_unix)
                    {
                        return Some(ts);
                    }
                    date = date.succ_opt()?;
                }
                None
            }
            Self::Cron { expression } => {
                let cron = ParsedCron::parse(expression).ok()?;
                cron.next_after(after_unix)
            }
        }
    }

    /// Concise human-readable schedule summary for UI lists and badges.
    pub fn human_summary(&self) -> String {
        match self {
            Self::Once { at_unix } => {
                if let Some(dt) = safe_local_from_unix(*at_unix) {
                    format!("Once · {}", dt.format("%b %-d at %H:%M"))
                } else {
                    format!("Once · {at_unix}")
                }
            }
            Self::Interval { every_minutes } => {
                let m = *every_minutes;
                if m == 1 {
                    "Every minute".into()
                } else if m % 1440 == 0 {
                    let d = m / 1440;
                    if d == 1 {
                        "Every 24 hours".into()
                    } else {
                        format!("Every {d} days")
                    }
                } else if m % 60 == 0 {
                    let h = m / 60;
                    if h == 1 {
                        "Every hour".into()
                    } else {
                        format!("Every {h} hours")
                    }
                } else {
                    format!("Every {m} min")
                }
            }
            Self::Daily { hour, minute } => format!("Daily at {:02}:{:02}", hour, minute),
            Self::Weekly {
                weekdays,
                hour,
                minute,
            } => {
                let days_str = if weekdays.as_slice() == [1, 2, 3, 4, 5] {
                    "Weekdays".to_string()
                } else if weekdays.as_slice() == [6, 7] {
                    "Weekends".to_string()
                } else if weekdays.len() == 7 {
                    "Every day".to_string()
                } else {
                    weekdays
                        .iter()
                        .map(|d| weekday_short(*d))
                        .collect::<Vec<_>>()
                        .join(", ")
                };
                format!("{days_str} at {:02}:{:02}", hour, minute)
            }
            Self::Cron { expression } => format!("Cron · {expression}"),
        }
    }
}

pub fn weekday_short(day: u8) -> &'static str {
    match day {
        1 => "Mon",
        2 => "Tue",
        3 => "Wed",
        4 => "Thu",
        5 => "Fri",
        6 => "Sat",
        7 => "Sun",
        _ => "?",
    }
}

fn parse_weekday_token(raw: &str) -> Option<u8> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "mon" | "monday" => Some(1),
        "2" | "tue" | "tues" | "tuesday" => Some(2),
        "3" | "wed" | "wednesday" => Some(3),
        "4" | "thu" | "thur" | "thurs" | "thursday" => Some(4),
        "5" | "fri" | "friday" => Some(5),
        "6" | "sat" | "saturday" => Some(6),
        "7" | "0" | "sun" | "sunday" => Some(7),
        _ => None,
    }
}

/// Parsed 5-field Vixie cron expression (`min hour dom month dow`).
#[derive(Debug, Clone)]
struct ParsedCron {
    minutes: u64,
    hours: u32,
    dom: u32,
    months: u16,
    /// Bit `0` = Sunday, `1` = Monday .. `6` = Saturday.
    dow: u8,
    dom_wildcard: bool,
    dow_wildcard: bool,
}

impl ParsedCron {
    fn parse(expr: &str) -> anyhow::Result<Self> {
        let fields: Vec<&str> = expr.split_whitespace().collect();
        if fields.len() != 5 {
            bail!(
                "Cron expression must have 5 space-separated fields (min hour dom month dow), got {}.",
                fields.len()
            );
        }
        let (minutes, _) = parse_cron_field(fields[0], 0, 59, false)?;
        let (hours, _) = parse_cron_field(fields[1], 0, 23, false)?;
        let (dom, dom_wildcard) = parse_cron_field(fields[2], 1, 31, false)?;
        let (months, _) = parse_cron_field(fields[3], 1, 12, false)?;
        let (dow_raw, dow_wildcard) = parse_cron_field(fields[4], 0, 7, true)?;
        // Normalize Sunday (7 -> 0).
        let mut dow = (dow_raw & 0x7F) as u8;
        if (dow_raw & (1 << 7)) != 0 {
            dow |= 1 << 0;
        }
        Ok(Self {
            minutes,
            hours: hours as u32,
            dom: dom as u32,
            months: months as u16,
            dow,
            dom_wildcard,
            dow_wildcard,
        })
    }

    fn matches_day(&self, dom: u32, dow_sun0: u32) -> bool {
        let dom_ok = (self.dom & (1u32 << dom)) != 0;
        let dow_ok = (self.dow & (1u8 << dow_sun0)) != 0;
        if self.dom_wildcard && self.dow_wildcard {
            true
        } else if self.dom_wildcard {
            dow_ok
        } else if self.dow_wildcard {
            dom_ok
        } else {
            dom_ok || dow_ok
        }
    }

    fn next_after(&self, after_unix: u64) -> Option<u64> {
        // Start from the next whole minute strictly after `after_unix`.
        let start_unix = ((after_unix / 60).saturating_add(1)).saturating_mul(60);
        let start_dt = safe_local_from_unix(start_unix)?;
        let mut cur = start_dt.naive_local();
        let max_year = cur.year() + 4;

        while cur.year() <= max_year {
            let month = cur.month();
            if (self.months & (1u16 << month)) == 0 {
                let (ny, nm) = if month == 12 {
                    (cur.year() + 1, 1)
                } else {
                    (cur.year(), month + 1)
                };
                cur = chrono::NaiveDate::from_ymd_opt(ny, nm, 1)?.and_hms_opt(0, 0, 0)?;
                continue;
            }
            let dom = cur.day();
            let dow_sun0 = cur.weekday().num_days_from_sunday();
            if !self.matches_day(dom, dow_sun0) {
                cur = cur.date().succ_opt()?.and_hms_opt(0, 0, 0)?;
                continue;
            }
            let hour = cur.hour();
            if (self.hours & (1u32 << hour)) == 0 {
                cur += chrono::Duration::hours(1);
                cur = cur.date().and_hms_opt(cur.hour(), 0, 0)?;
                continue;
            }
            let min = cur.minute();
            if (self.minutes & (1u64 << min)) == 0 {
                cur += chrono::Duration::minutes(1);
                continue;
            }
            if let Some(ts) = local_timestamp_after(cur, after_unix) {
                return Some(ts);
            }
            cur += chrono::Duration::minutes(1);
        }
        None
    }
}

fn parse_cron_field(
    field: &str,
    min_val: u32,
    max_val: u32,
    allow_dow_names: bool,
) -> anyhow::Result<(u64, bool)> {
    let trimmed = field.trim();
    if trimmed.is_empty() {
        bail!("Empty cron field.");
    }
    let is_wildcard = trimmed == "*";
    let mut mask = 0u64;
    for part in trimmed.split(',') {
        let part = part.trim();
        if part.is_empty() {
            bail!("Empty segment in cron field `{field}`.");
        }
        let (range_part, step) = if let Some((lhs, rhs)) = part.split_once('/') {
            let s: u32 = rhs
                .parse()
                .with_context(|| format!("Invalid cron step `{rhs}` in `{field}`"))?;
            if s == 0 {
                bail!("Cron step cannot be 0 in `{field}`.");
            }
            (lhs, s)
        } else {
            (part, 1u32)
        };

        let (start, end) = if range_part == "*" {
            (min_val, max_val)
        } else if let Some((a, b)) = range_part.split_once('-') {
            let lo = parse_cron_atom(a, min_val, max_val, allow_dow_names)?;
            let mut hi = parse_cron_atom(b, min_val, max_val, allow_dow_names)?;
            // In cron day-of-week fields, `mon-sun` / `fri-sun` treat ending `sun` (`0`) as `7`.
            if allow_dow_names && hi == 0 && lo > 0 && max_val >= 7 {
                hi = 7;
            }
            if lo > hi {
                bail!("Invalid cron range `{range_part}` in `{field}`.");
            }
            (lo, hi)
        } else {
            let v = parse_cron_atom(range_part, min_val, max_val, allow_dow_names)?;
            if part.contains('/') {
                (v, max_val)
            } else {
                (v, v)
            }
        };

        let mut v = start;
        while v <= end {
            mask |= 1u64 << v;
            v = match v.checked_add(step) {
                Some(next) => next,
                None => break,
            };
        }
    }
    if mask == 0 {
        bail!("Cron field `{field}` matches no values.");
    }
    Ok((mask, is_wildcard))
}

fn parse_cron_atom(
    raw: &str,
    min_val: u32,
    max_val: u32,
    allow_dow_names: bool,
) -> anyhow::Result<u32> {
    let s = raw.trim();
    if allow_dow_names {
        let mapped = match s.to_ascii_lowercase().as_str() {
            "sun" => Some(0),
            "mon" => Some(1),
            "tue" => Some(2),
            "wed" => Some(3),
            "thu" => Some(4),
            "fri" => Some(5),
            "sat" => Some(6),
            _ => None,
        };
        if let Some(v) = mapped {
            return Ok(v);
        }
    }
    let v: u32 = s
        .parse()
        .with_context(|| format!("Invalid cron value `{s}`"))?;
    if v < min_val || v > max_val {
        bail!("Cron value {v} out of range ({min_val}..={max_val}).");
    }
    Ok(v)
}

/// Which harness/model runs the automation.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AutomationEngine {
    /// Automatically use the active loaded local model (or safely auto-load an installed one).
    #[default]
    Auto,
    /// Built-in local harness (Entropy) with an optional specific installed model ID.
    Local {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model_id: Option<String>,
    },
    /// External subscription ACP harness (Antigravity, Claude, Codex, OpenCode Go).
    Subscription {
        provider: SubscriptionProvider,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model_id: Option<String>,
    },
}

impl AutomationEngine {
    pub fn label(&self) -> String {
        match self {
            Self::Auto => "Local (auto)".into(),
            Self::Local { model_id: None } => "Local (default)".into(),
            Self::Local { model_id: Some(id) } => format!("Local · {id}"),
            Self::Subscription {
                provider,
                model_id: None,
            } => provider.label().into(),
            Self::Subscription {
                provider,
                model_id: Some(id),
            } => format!("{} · {id}", provider.label()),
        }
    }

    pub fn from_harness_key(harness: &str, model_id: Option<String>) -> Self {
        let model_id = model_id.filter(|s| !s.trim().is_empty());
        match harness.trim().to_ascii_lowercase().as_str() {
            "antigravity" => Self::Subscription {
                provider: SubscriptionProvider::Antigravity,
                model_id,
            },
            "claude" => Self::Subscription {
                provider: SubscriptionProvider::Claude,
                model_id,
            },
            "codex" => Self::Subscription {
                provider: SubscriptionProvider::Codex,
                model_id,
            },
            "opencode-go" | "opencode_go" => Self::Subscription {
                provider: SubscriptionProvider::OpenCodeGo,
                model_id,
            },
            "local" | "builtin" => match model_id {
                Some(id) => Self::Local { model_id: Some(id) },
                None => Self::Auto,
            },
            _ => Self::Auto,
        }
    }
}

/// Whether each run starts a fresh chat thread or appends to a persistent thread.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AutomationThreadMode {
    #[default]
    NewThread,
    ReuseThread,
}

impl AutomationThreadMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::NewThread => "New thread per run",
            Self::ReuseThread => "Reuse same thread",
        }
    }

    pub fn parse_str(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "new" | "new_thread" | "fresh" => Some(Self::NewThread),
            "reuse" | "reuse_thread" | "same" | "same_thread" | "current" => {
                Some(Self::ReuseThread)
            }
            _ => None,
        }
    }
}

/// Current lifecycle status of an automation.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AutomationStatus {
    #[default]
    Idle,
    Running,
    Paused,
    Interrupted,
    Error,
}

impl AutomationStatus {
    pub fn label(self) -> &'static str {
        match self {
            Self::Idle => "Scheduled",
            Self::Running => "Launching…",
            Self::Paused => "Paused",
            Self::Interrupted => "Interrupted",
            Self::Error => "Error",
        }
    }
}

/// Durable checkpoint persisted right before an automation dispatches so a crash or app restart
/// detects the interrupted run and surfaces one-click resumption (inspired by Pi Durable).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InFlightAutomationRun {
    pub run_id: String,
    pub started_at: u64,
    #[serde(default)]
    pub manual: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<String>,
}

/// Who created an automation.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AutomationCreator {
    #[default]
    User,
    Agent {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        harness: Option<String>,
    },
}

/// One historical execution of an automation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AutomationRunRecord {
    pub started_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<String>,
    #[serde(default)]
    pub harness: String,
    #[serde(default)]
    pub manual: bool,
    #[serde(default)]
    pub ok: bool,
    /// True when a scheduled run was skipped with 0 LLM tokens because its `pre_check_command`
    /// exited non-zero.
    #[serde(default)]
    pub skipped: bool,
    /// True when the app closed or crashed mid-run before the automation finished dispatching.
    #[serde(default)]
    pub interrupted: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Persisted scheduled automation record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AutomationRecord {
    pub id: String,
    pub name: String,
    pub prompt: String,
    /// Optional zero-token shell pre-check command run before waking the LLM on scheduled runs.
    /// If it exits `0`, the automation runs (and any stdout is prepended to the prompt); if it
    /// exits non-zero, the scheduled run is skipped cleanly without loading/calling any model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pre_check_command: Option<String>,
    pub project_id: String,
    pub schedule: AutomationSchedule,
    #[serde(default)]
    pub engine: AutomationEngine,
    #[serde(default)]
    pub thread_mode: AutomationThreadMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reuse_session_id: Option<String>,
    #[serde(default)]
    pub use_worktree: bool,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_true")]
    pub notify_on_run: bool,
    #[serde(default)]
    pub created_by: AutomationCreator,
    #[serde(default)]
    pub created_at: u64,
    #[serde(default)]
    pub updated_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_run_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_run_at: Option<u64>,
    #[serde(default)]
    pub run_count: u64,
    #[serde(default)]
    pub status: AutomationStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_thread_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_harness: Option<String>,
    /// Durable checkpoint for a currently dispatching run; cleared upon completion or recovered
    /// into [`AutomationStatus::Interrupted`] if the app restarts mid-run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub in_flight_run: Option<InFlightAutomationRun>,
    #[serde(default)]
    pub history: Vec<AutomationRunRecord>,
}

/// Request payload for creating a new automation.
#[derive(Debug, Clone)]
pub struct CreateAutomationRequest {
    pub name: String,
    pub prompt: String,
    pub pre_check_command: Option<String>,
    pub project_id: String,
    pub schedule: AutomationSchedule,
    pub engine: AutomationEngine,
    pub thread_mode: AutomationThreadMode,
    pub reuse_session_id: Option<String>,
    pub use_worktree: bool,
    pub enabled: bool,
    pub notify_on_run: bool,
    pub created_by: AutomationCreator,
}

/// Patch payload for updating an existing automation.
#[derive(Debug, Clone, Default)]
pub struct UpdateAutomationRequest {
    pub name: Option<String>,
    pub prompt: Option<String>,
    pub pre_check_command: Option<String>,
    pub project_id: Option<String>,
    pub schedule: Option<AutomationSchedule>,
    pub engine: Option<AutomationEngine>,
    pub thread_mode: Option<AutomationThreadMode>,
    pub use_worktree: Option<bool>,
    pub enabled: Option<bool>,
    pub notify_on_run: Option<bool>,
}

/// Persisted automation store + background scheduler coordinator.
pub struct AutomationManager {
    store_path: PathBuf,
    bus: EventBus,
    records: Mutex<Vec<AutomationRecord>>,
    /// Serializes disk persistence without holding `self.records` across file I/O.
    persist_lock: Mutex<()>,
    wake: Arc<Notify>,
    stopped: AtomicBool,
}

impl AutomationManager {
    pub fn new(data_dir: &Path, bus: EventBus) -> Self {
        let store_path = data_dir.join(AUTOMATIONS_STORE_FILENAME);
        let mut records: Vec<AutomationRecord> =
            crate::state::load_json_or_backup(&store_path, AUTOMATIONS_STORE_FILENAME);
        let now = now_unix_secs();
        let mut repaired = false;
        for rec in &mut records {
            // Recover any run left in-flight from a prior crash/restart into an explicit
            // `Interrupted` state with an audit history entry so the user can resume it in 1 click.
            if rec.status == AutomationStatus::Running || rec.in_flight_run.is_some() {
                let in_flight = rec.in_flight_run.take();
                let started_at = in_flight
                    .as_ref()
                    .map(|f| f.started_at)
                    .or(rec.last_run_at)
                    .unwrap_or(now);
                let manual = in_flight.as_ref().is_some_and(|f| f.manual);
                let thread_id = in_flight
                    .and_then(|f| f.thread_id)
                    .or_else(|| rec.last_thread_id.clone());
                let msg = "Interrupted when Agent Superviser closed before this run completed — click Resume run to retry.".to_string();
                rec.status = AutomationStatus::Interrupted;
                rec.last_error = Some(msg.clone());
                rec.history.insert(
                    0,
                    AutomationRunRecord {
                        started_at,
                        finished_at: Some(now),
                        thread_id,
                        harness: "interrupted".to_string(),
                        manual,
                        ok: false,
                        skipped: false,
                        interrupted: true,
                        error: Some(msg),
                    },
                );
                rec.history.truncate(MAX_HISTORY_PER_AUTOMATION);
                repaired = true;
            }
            if rec.enabled {
                if rec.next_run_at.is_none() {
                    rec.next_run_at = rec.schedule.next_run_after(now);
                    if rec.next_run_at.is_none() {
                        rec.enabled = false;
                        rec.status = AutomationStatus::Paused;
                    }
                    repaired = true;
                }
            } else if rec.status == AutomationStatus::Idle {
                rec.status = AutomationStatus::Paused;
                repaired = true;
            }
        }
        let mgr = Self {
            store_path,
            bus,
            records: Mutex::new(records),
            persist_lock: Mutex::new(()),
            wake: Arc::new(Notify::new()),
            stopped: AtomicBool::new(false),
        };
        if repaired {
            let snapshot = mgr.records.lock().unwrap_or_else(|e| e.into_inner()).clone();
            mgr.persist_snapshot(&snapshot);
        }
        mgr
    }

    pub fn stop(&self) {
        self.stopped.store(true, Ordering::SeqCst);
        self.wake.notify_one();
        self.wake.notify_waiters();
    }

    pub fn is_stopped(&self) -> bool {
        self.stopped.load(Ordering::SeqCst)
    }

    pub fn list(&self) -> Vec<AutomationRecord> {
        let mut out = self
            .records
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        out.sort_by(|a, b| {
            b.enabled
                .cmp(&a.enabled)
                .then_with(|| {
                    a.next_run_at
                        .unwrap_or(u64::MAX)
                        .cmp(&b.next_run_at.unwrap_or(u64::MAX))
                })
                .then_with(|| b.updated_at.cmp(&a.updated_at))
        });
        out
    }

    pub fn list_for_project(&self, project_id: &str) -> Vec<AutomationRecord> {
        self.list()
            .into_iter()
            .filter(|r| r.project_id == project_id)
            .collect()
    }

    pub fn get(&self, id: &str) -> Option<AutomationRecord> {
        self.records
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .find(|r| r.id == id)
            .cloned()
    }

    pub fn enabled_count(&self) -> usize {
        self.records
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter(|r| r.enabled)
            .count()
    }

    pub fn create(&self, req: CreateAutomationRequest) -> anyhow::Result<AutomationRecord> {
        let name = sanitize_name(&req.name)?;
        let prompt = sanitize_prompt(&req.prompt)?;
        let pre_check_command = sanitize_pre_check_command(req.pre_check_command.as_deref());
        if req.project_id.trim().is_empty() {
            bail!("Automation requires a target project.");
        }
        let schedule = req.schedule.normalized()?;
        let now = now_unix_secs();
        if let AutomationSchedule::Once { at_unix } = schedule
            && at_unix <= now
        {
            bail!("One-time schedule timestamp must be in the future.");
        }
        let next_run_at = if req.enabled {
            schedule.next_run_after(now)
        } else {
            None
        };
        let status = if req.enabled && next_run_at.is_some() {
            AutomationStatus::Idle
        } else {
            AutomationStatus::Paused
        };
        let enabled = req.enabled && next_run_at.is_some();

        let id = generate_automation_id();
        let rec = AutomationRecord {
            id,
            name,
            prompt,
            pre_check_command,
            project_id: req.project_id,
            schedule,
            engine: req.engine,
            thread_mode: req.thread_mode,
            reuse_session_id: req.reuse_session_id.filter(|s| !s.trim().is_empty()),
            use_worktree: req.use_worktree,
            enabled,
            notify_on_run: req.notify_on_run,
            created_by: req.created_by,
            created_at: now,
            updated_at: now,
            last_run_at: None,
            next_run_at,
            run_count: 0,
            status,
            last_error: None,
            last_thread_id: None,
            last_harness: None,
            in_flight_run: None,
            history: Vec::new(),
        };

        let snapshot = {
            let mut guard = self.records.lock().unwrap_or_else(|e| e.into_inner());
            guard.push(rec.clone());
            guard.clone()
        };
        self.persist_snapshot(&snapshot);
        self.wake.notify_one();
        self.bus.emit(AppEvent::Automations);
        Ok(rec)
    }

    pub fn update(
        &self,
        id: &str,
        patch: UpdateAutomationRequest,
    ) -> anyhow::Result<AutomationRecord> {
        let now = now_unix_secs();
        let updated = {
            let mut guard = self.records.lock().unwrap_or_else(|e| e.into_inner());
            let Some(rec) = guard.iter_mut().find(|r| r.id == id) else {
                bail!("Automation `{id}` not found.");
            };
            // Validate and mutate on a clone first so failed updates never leave partial state.
            let mut candidate = rec.clone();
            if let Some(name) = patch.name {
                candidate.name = sanitize_name(&name)?;
            }
            if let Some(prompt) = patch.prompt {
                candidate.prompt = sanitize_prompt(&prompt)?;
            }
            if let Some(pre_check) = patch.pre_check_command {
                candidate.pre_check_command = sanitize_pre_check_command(Some(&pre_check));
            }
            if let Some(pid) = patch.project_id {
                if pid.trim().is_empty() {
                    bail!("Automation project_id cannot be empty.");
                }
                if candidate.project_id != pid {
                    candidate.project_id = pid;
                    candidate.reuse_session_id = None;
                    candidate.last_thread_id = None;
                }
            }
            let mut schedule_changed = false;
            if let Some(schedule) = patch.schedule {
                let normalized = schedule.normalized()?;
                if let AutomationSchedule::Once { at_unix } = normalized
                    && at_unix <= now
                    && patch.enabled.unwrap_or(candidate.enabled)
                {
                    bail!("One-time schedule timestamp must be in the future.");
                }
                candidate.schedule = normalized;
                schedule_changed = true;
            }
            if let Some(engine) = patch.engine
                && candidate.engine != engine
            {
                candidate.engine = engine;
                candidate.reuse_session_id = None;
                candidate.last_thread_id = None;
            }
            if let Some(mode) = patch.thread_mode {
                candidate.thread_mode = mode;
            }
            if let Some(wt) = patch.use_worktree {
                candidate.use_worktree = wt;
            }
            if let Some(notify) = patch.notify_on_run {
                candidate.notify_on_run = notify;
            }
            if let Some(enabled) = patch.enabled {
                candidate.enabled = enabled;
                if enabled {
                    candidate.next_run_at = candidate.schedule.next_run_after(now);
                    if candidate.next_run_at.is_none() {
                        bail!("Cannot enable a one-time automation whose scheduled time has passed.");
                    }
                    if candidate.status != AutomationStatus::Running {
                        candidate.status = AutomationStatus::Idle;
                    }
                    candidate.last_error = None;
                } else {
                    candidate.next_run_at = None;
                    if candidate.status != AutomationStatus::Running {
                        candidate.status = AutomationStatus::Paused;
                    }
                }
            } else if schedule_changed && candidate.enabled {
                candidate.next_run_at = candidate.schedule.next_run_after(now);
                if candidate.next_run_at.is_none() {
                    candidate.enabled = false;
                    candidate.status = AutomationStatus::Paused;
                }
            }
            candidate.updated_at = now;
            *rec = candidate.clone();
            let snapshot = guard.clone();
            (candidate, snapshot)
        };
        self.persist_snapshot(&updated.1);
        self.wake.notify_one();
        self.bus.emit(AppEvent::Automations);
        Ok(updated.0)
    }

    pub fn set_enabled(&self, id: &str, enabled: bool) -> anyhow::Result<AutomationRecord> {
        self.update(
            id,
            UpdateAutomationRequest {
                enabled: Some(enabled),
                ..Default::default()
            },
        )
    }

    pub fn delete(&self, id: &str) -> Option<AutomationRecord> {
        let (removed, snapshot) = {
            let mut guard = self.records.lock().unwrap_or_else(|e| e.into_inner());
            let pos = guard.iter().position(|r| r.id == id)?;
            let rec = guard.remove(pos);
            let snapshot = guard.clone();
            (rec, snapshot)
        };
        self.persist_snapshot(&snapshot);
        self.wake.notify_one();
        self.bus.emit(AppEvent::Automations);
        Some(removed)
    }

    pub fn remove_project(&self, project_id: &str) {
        let snapshot = {
            let mut guard = self.records.lock().unwrap_or_else(|e| e.into_inner());
            let before = guard.len();
            guard.retain(|r| r.project_id != project_id);
            (guard.len() != before).then(|| guard.clone())
        };
        if let Some(snapshot) = snapshot {
            self.persist_snapshot(&snapshot);
            self.wake.notify_one();
            self.bus.emit(AppEvent::Automations);
        }
    }

    fn mutate(&self, id: &str, f: impl FnOnce(&mut AutomationRecord)) {
        let snapshot = {
            let mut guard = self.records.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(rec) = guard.iter_mut().find(|r| r.id == id) {
                f(rec);
                rec.updated_at = now_unix_secs();
                Some(guard.clone())
            } else {
                None
            }
        };
        if let Some(snapshot) = snapshot {
            self.persist_snapshot(&snapshot);
            self.bus.emit(AppEvent::Automations);
        }
    }

    fn persist_snapshot(&self, records: &[AutomationRecord]) {
        let _io_guard = self.persist_lock.lock().unwrap_or_else(|e| e.into_inner());
        match serde_json::to_string_pretty(records) {
            Ok(text) => {
                if let Err(e) =
                    superviser_core::paths::write_private(&self.store_path, text.as_bytes())
                {
                    tracing::warn!("saving {}: {e:#}", self.store_path.display());
                }
            }
            Err(e) => tracing::warn!("serializing automations: {e:#}"),
        }
    }

    /// Collects all due automations, advances their `next_run_at`, marks them `Running`, and
    /// returns snapshots ready to execute.
    fn claim_due(&self, now: u64) -> Vec<AutomationRecord> {
        let claimed = {
            let mut guard = self.records.lock().unwrap_or_else(|e| e.into_inner());
            let mut due = Vec::new();
            for rec in guard.iter_mut() {
                if !rec.enabled || rec.status == AutomationStatus::Running {
                    continue;
                }
                let Some(next_at) = rec.next_run_at else {
                    continue;
                };
                if next_at <= now {
                    rec.status = AutomationStatus::Running;
                    rec.last_run_at = Some(now);
                    rec.last_error = None;
                    rec.in_flight_run = Some(InFlightAutomationRun {
                        run_id: generate_run_id(),
                        started_at: now,
                        manual: false,
                        thread_id: rec.reuse_session_id.clone(),
                    });
                    match rec.schedule {
                        AutomationSchedule::Once { .. } => {
                            rec.enabled = false;
                            rec.next_run_at = None;
                        }
                        _ => {
                            rec.next_run_at = rec.schedule.next_run_after(now);
                            if rec.next_run_at.is_none() {
                                rec.enabled = false;
                            }
                        }
                    }
                    rec.updated_at = now;
                    due.push(rec.clone());
                }
            }
            let snapshot = (!due.is_empty()).then(|| guard.clone());
            (due, snapshot)
        };
        if let Some(snapshot) = claimed.1 {
            self.persist_snapshot(&snapshot);
            self.bus.emit(AppEvent::Automations);
        }
        claimed.0
    }

    /// Computes how long the background scheduler should sleep until the next due automation.
    fn next_sleep_duration(&self, now: u64) -> Duration {
        let guard = self.records.lock().unwrap_or_else(|e| e.into_inner());
        let earliest = guard
            .iter()
            .filter(|r| r.enabled && r.status != AutomationStatus::Running)
            .filter_map(|r| r.next_run_at)
            .min();
        match earliest {
            Some(ts) if ts <= now => Duration::from_secs(1),
            Some(ts) => Duration::from_secs((ts - now).clamp(1, SCHEDULER_MAX_SLEEP_SECS)),
            None => Duration::from_secs(SCHEDULER_MAX_SLEEP_SECS),
        }
    }

    /// Spawns the background Tokio scheduler loop for all persisted automations (holding `Weak<App>`).
    pub fn start_scheduler(app: Arc<App>) -> tokio::task::JoinHandle<()> {
        let wake = app.automations.wake.clone();
        let weak_app = Arc::downgrade(&app);
        tokio::spawn(async move {
            loop {
                let Some(app) = weak_app.upgrade() else {
                    break;
                };
                if app.automations.is_stopped() {
                    break;
                }
                let now = now_unix_secs();
                let due = app.automations.claim_due(now);
                for rec in due {
                    let run_app = app.clone();
                    tokio::spawn(async move {
                        execute_automation_run(run_app, rec, false).await;
                    });
                }
                if app.automations.is_stopped() {
                    break;
                }
                let sleep_for = app.automations.next_sleep_duration(now_unix_secs());
                drop(app);
                tokio::select! {
                    _ = tokio::time::sleep(sleep_for) => {}
                    _ = wake.notified() => {}
                }
            }
        })
    }

    /// Triggers an immediate manual run of automation `id` without disturbing its regular schedule.
    pub async fn run_now(app: &Arc<App>, id: &str) -> anyhow::Result<AutomationRunRecord> {
        let rec = {
            let mut guard = app
                .automations
                .records
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let Some(rec) = guard.iter_mut().find(|r| r.id == id) else {
                bail!("Automation `{id}` not found.");
            };
            if rec.status == AutomationStatus::Running {
                bail!("Automation `{}` is already launching.", rec.name);
            }
            let now = now_unix_secs();
            rec.status = AutomationStatus::Running;
            rec.last_run_at = Some(now);
            rec.last_error = None;
            rec.in_flight_run = Some(InFlightAutomationRun {
                run_id: generate_run_id(),
                started_at: now,
                manual: true,
                thread_id: rec.reuse_session_id.clone(),
            });
            rec.updated_at = now;
            let snapshot = rec.clone();
            let all_records = guard.clone();
            (snapshot, all_records)
        };
        app.automations.persist_snapshot(&rec.1);
        app.bus.emit(AppEvent::Automations);
        Ok(execute_automation_run(app.clone(), rec.0, true).await)
    }
}

fn sanitize_name(raw: &str) -> anyhow::Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("Automation name cannot be empty.");
    }
    let clean: String = trimmed
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(MAX_NAME_CHARS)
        .collect();
    let clean = clean.trim().to_string();
    if clean.is_empty() {
        bail!("Automation name cannot be empty.");
    }
    Ok(clean)
}

fn sanitize_prompt(raw: &str) -> anyhow::Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("Automation prompt cannot be empty.");
    }
    let truncated: String = trimmed.chars().take(MAX_PROMPT_CHARS).collect();
    Ok(truncated)
}

fn sanitize_pre_check_command(raw: Option<&str>) -> Option<String> {
    let collapsed = raw?
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join(" && ");
    if collapsed.is_empty() {
        return None;
    }
    Some(collapsed.chars().take(MAX_PRE_CHECK_CHARS).collect())
}

/// Runs an automation's optional zero-token pre-check shell command inside the project's
/// sandbox (on macOS Seatbelt) with a short timeout and bounded stdout capture.
/// Returns `Ok(Some(stdout))` when exit status is `0` (proceed with LLM), or `Ok(None)` when
/// exit status is non-zero (skip with 0 tokens).
async fn run_pre_check_command(
    app: &Arc<App>,
    rec: &AutomationRecord,
    cmd_str: &str,
) -> anyhow::Result<Option<String>> {
    #[cfg(target_os = "macos")]
    use tokio::io::AsyncReadExt as _;
    let project = app
        .project(&rec.project_id)
        .context("Project for this automation no longer exists.")?;
    if project.isolation == superviser_core::sandbox::Isolation::LinuxVm {
        bail!(
            "Refusing to run automation `pre_check_command` on the host for Linux VM-isolated project `{}`.",
            project.name
        );
    }
    let cwd = project.main().to_path_buf();

    #[cfg(target_os = "macos")]
    let std_cmd = {
        use superviser_core::sandbox::seatbelt::{
            GuardKeyAccess, ProjectPathRules, shell, write_project_profile_with_path_rules,
        };
        let profile = write_project_profile_with_path_rules(
            &app.paths,
            project.main(),
            project.related(),
            project.network,
            &project.blocked_programs,
            ProjectPathRules {
                hidden: &project.hidden_paths,
                write_protected: &project.write_protected_paths,
            },
            false,
            &[],
            GuardKeyAccess::None,
            &format!("precheck-{}", rec.id),
        )?;
        shell(&profile, &cwd, cmd_str)
    };
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (cwd, cmd_str);
        bail!(
            "Refusing to run unsandboxed automation `pre_check_command` on this platform without Seatbelt isolation."
        );
    }

    #[cfg(target_os = "macos")]
    {
        let mut tokio_cmd = tokio::process::Command::from(std_cmd);
        tokio_cmd
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true);
        tokio_cmd.process_group(0);

        let mut child = tokio_cmd
            .spawn()
            .context("spawning automation pre-check command")?;
        let pgid = child.id();
        let mut stdout = child.stdout.take();
        let read_task = tokio::spawn(async move {
            let mut buf = Vec::new();
            if let Some(ref mut out) = stdout {
                let mut chunk = [0u8; 4096];
                while let Ok(n) = out.read(&mut chunk).await {
                    if n == 0 {
                        break;
                    }
                    if buf.len() < MAX_PRE_CHECK_OUTPUT_BYTES + 256 {
                        let take = (MAX_PRE_CHECK_OUTPUT_BYTES + 256 - buf.len()).min(n);
                        buf.extend_from_slice(&chunk[..take]);
                    }
                }
            }
            buf
        });

        // Ensures the entire process group is terminated and stdout reader aborted on timeout
        // or if the outer future is cancelled mid-wait (preventing hung/orphaned grandchildren).
        struct PreCheckProcessGroupGuard {
            pgid: Option<u32>,
            read_handle: Option<tokio::task::AbortHandle>,
            disarmed: bool,
        }
        impl Drop for PreCheckProcessGroupGuard {
            fn drop(&mut self) {
                if !self.disarmed {
                    if let Some(pid) = self.pgid {
                        unsafe extern "C" {
                            fn kill(pid: i32, sig: i32) -> i32;
                        }
                        if let Ok(p) = i32::try_from(pid)
                            && p > 0
                        {
                            unsafe { kill(-p, 9) };
                        }
                    }
                    if let Some(h) = self.read_handle.take() {
                        h.abort();
                    }
                }
            }
        }
        let mut pg_guard = PreCheckProcessGroupGuard {
            pgid,
            read_handle: Some(read_task.abort_handle()),
            disarmed: false,
        };

        // Bound BOTH `child.wait()` and `read_task` inside the timeout so a command that spawns
        // a background grandchild inheriting stdout and exits early cannot hang forever.
        let (status, stdout_bytes) = match tokio::time::timeout(
            Duration::from_secs(PRE_CHECK_TIMEOUT_SECS),
            async {
                let status = child
                    .wait()
                    .await
                    .context("waiting on automation pre-check command")?;
                let stdout_bytes = read_task.await.unwrap_or_default();
                Ok::<_, anyhow::Error>((status, stdout_bytes))
            },
        )
        .await
        {
            Ok(res) => {
                pg_guard.disarmed = true;
                res?
            }
            Err(_) => {
                drop(pg_guard);
                let _ = child.kill().await;
                bail!("Pre-check command timed out after {PRE_CHECK_TIMEOUT_SECS}s.");
            }
        };

        if status.success() {
            let raw_stdout = String::from_utf8_lossy(&stdout_bytes);
            let trimmed = raw_stdout.trim();
            let bounded = if trimmed.len() > MAX_PRE_CHECK_OUTPUT_BYTES {
                let cut = trimmed
                    .char_indices()
                    .take_while(|(i, _)| *i < MAX_PRE_CHECK_OUTPUT_BYTES)
                    .last()
                    .map(|(i, c)| i + c.len_utf8())
                    .unwrap_or(0);
                format!("{}…", &trimmed[..cut])
            } else {
                trimmed.to_string()
            };
            Ok(Some(bounded))
        } else {
            Ok(None)
        }
    }
}

fn generate_automation_id() -> String {
    let raw = secrets::generate_key("");
    let suffix: String = raw.chars().take(12).collect();
    format!("auto-{suffix}")
}

fn generate_run_id() -> String {
    let raw = secrets::generate_key("");
    let suffix: String = raw.chars().take(12).collect();
    format!("run-{suffix}")
}

/// Marks an automation `Interrupted` if `execute_automation_run` is cancelled/dropped mid-flight.
struct RunStatusGuard {
    app: Arc<App>,
    id: String,
    armed: bool,
}

impl Drop for RunStatusGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let now = now_unix_secs();
        self.app.automations.mutate(&self.id, |r| {
            if r.status == AutomationStatus::Running {
                let in_flight = r.in_flight_run.take();
                let started_at = in_flight
                    .as_ref()
                    .map(|f| f.started_at)
                    .or(r.last_run_at)
                    .unwrap_or(now);
                let manual = in_flight.as_ref().is_some_and(|f| f.manual);
                let thread_id = in_flight
                    .and_then(|f| f.thread_id)
                    .or_else(|| r.last_thread_id.clone());
                let msg = "Run was interrupted before completing — click Resume run to retry.".to_string();
                r.status = AutomationStatus::Interrupted;
                r.last_error = Some(msg.clone());
                r.history.insert(
                    0,
                    AutomationRunRecord {
                        started_at,
                        finished_at: Some(now),
                        thread_id,
                        harness: "interrupted".to_string(),
                        manual,
                        ok: false,
                        skipped: false,
                        interrupted: true,
                        error: Some(msg),
                    },
                );
                r.history.truncate(MAX_HISTORY_PER_AUTOMATION);
            }
        });
    }
}

/// Dispatches one automation run and updates its persisted status & run history.
async fn execute_automation_run(
    app: Arc<App>,
    rec: AutomationRecord,
    manual: bool,
) -> AutomationRunRecord {
    let mut status_guard = RunStatusGuard {
        app: app.clone(),
        id: rec.id.clone(),
        armed: true,
    };
    let started_at = now_unix_secs();
    // On scheduled runs, evaluate any configured zero-token pre-check gate before waking an LLM.
    let mut pre_check_output: Option<String> = None;
    if !manual
        && let Some(cmd) = rec.pre_check_command.as_deref().filter(|s| !s.trim().is_empty())
    {
        match run_pre_check_command(&app, &rec, cmd).await {
            Ok(None) => {
                let finished_at = now_unix_secs();
                status_guard.armed = false;
                let run = AutomationRunRecord {
                    started_at,
                    finished_at: Some(finished_at),
                    thread_id: None,
                    harness: "pre-check".to_string(),
                    manual: false,
                    ok: true,
                    skipped: true,
                    interrupted: false,
                    error: None,
                };
                app.automations.mutate(&rec.id, |r| {
                    r.in_flight_run = None;
                    r.last_error = None;
                    r.status = if r.enabled {
                        AutomationStatus::Idle
                    } else {
                        AutomationStatus::Paused
                    };
                    r.history.insert(0, run.clone());
                    r.history.truncate(MAX_HISTORY_PER_AUTOMATION);
                });
                return run;
            }
            Ok(Some(stdout)) => {
                if !stdout.is_empty() {
                    pre_check_output = Some(stdout);
                }
            }
            Err(e) => {
                tracing::warn!(
                    "automation `{}` ({}) pre-check failed: {e:#}",
                    rec.name,
                    rec.id
                );
                let finished_at = now_unix_secs();
                status_guard.armed = false;
                let msg = format!("{e:#}");
                let run = AutomationRunRecord {
                    started_at,
                    finished_at: Some(finished_at),
                    thread_id: None,
                    harness: "pre-check".to_string(),
                    manual: false,
                    ok: false,
                    skipped: false,
                    interrupted: false,
                    error: Some(msg.clone()),
                };
                app.automations.mutate(&rec.id, |r| {
                    r.in_flight_run = None;
                    r.last_error = Some(msg.clone());
                    r.status = AutomationStatus::Error;
                    r.history.insert(0, run.clone());
                    r.history.truncate(MAX_HISTORY_PER_AUTOMATION);
                });
                return run;
            }
        }
    }

    let res = dispatch_automation_turn(&app, &rec, pre_check_output.as_deref()).await;
    let finished_at = now_unix_secs();
    status_guard.armed = false;

    match res {
        Ok((thread_id, harness)) => {
            let run = AutomationRunRecord {
                started_at,
                finished_at: Some(finished_at),
                thread_id: Some(thread_id.clone()),
                harness: harness.clone(),
                manual,
                ok: true,
                skipped: false,
                interrupted: false,
                error: None,
            };
            app.automations.mutate(&rec.id, |r| {
                r.in_flight_run = None;
                r.run_count = r.run_count.saturating_add(1);
                // Only write back thread linkage if project & engine weren't edited mid-flight.
                if r.project_id == rec.project_id && r.engine == rec.engine {
                    r.last_thread_id = Some(thread_id.clone());
                    r.last_harness = Some(harness.clone());
                    if r.thread_mode == AutomationThreadMode::ReuseThread {
                        r.reuse_session_id = Some(thread_id.clone());
                    }
                }
                r.last_error = None;
                r.status = if r.enabled {
                    AutomationStatus::Idle
                } else {
                    AutomationStatus::Paused
                };
                r.history.insert(0, run.clone());
                r.history.truncate(MAX_HISTORY_PER_AUTOMATION);
            });
            if rec.notify_on_run {
                crate::notify::send_system_notification(
                    &format!("Automation started: {}", rec.name),
                    app.project(&rec.project_id).map(|p| p.name).as_deref(),
                    if manual {
                        "Triggered manually and running in Chat."
                    } else {
                        "Scheduled automation launched in Chat."
                    },
                    false,
                );
            }
            run
        }
        Err(e) => {
            let msg = format!("{e:#}");
            tracing::warn!("automation `{}` ({}) failed: {msg}", rec.name, rec.id);
            let run = AutomationRunRecord {
                started_at,
                finished_at: Some(finished_at),
                thread_id: None,
                harness: String::new(),
                manual,
                ok: false,
                skipped: false,
                interrupted: false,
                error: Some(msg.clone()),
            };
            app.automations.mutate(&rec.id, |r| {
                r.in_flight_run = None;
                r.last_error = Some(msg.clone());
                r.status = AutomationStatus::Error;
                r.history.insert(0, run.clone());
                r.history.truncate(MAX_HISTORY_PER_AUTOMATION);
            });
            if rec.notify_on_run {
                crate::notify::send_system_notification(
                    &format!("Automation failed: {}", rec.name),
                    app.project(&rec.project_id).map(|p| p.name).as_deref(),
                    &msg,
                    true,
                );
            }
            run
        }
    }
}

async fn resolve_or_autoload_local_model(
    app: &Arc<App>,
    preferred_model_id: Option<&str>,
    automation_name: &str,
) -> anyhow::Result<InstalledModel> {
    let _autoload_guard = app.lock_on_demand_load().await;
    if let Some(pref_id) = preferred_model_id {
        if let Some((loaded, _)) = app.loaded(pref_id) {
            return Ok(loaded);
        }
    } else if let Some((loaded, _)) = app.loaded_models().into_iter().next() {
        return Ok(loaded);
    }

    let candidate = if let Some(pref_id) = preferred_model_id {
        let Some(found) = app.find_installed(pref_id) else {
            bail!(
                "Requested local model `{pref_id}` for automation `{automation_name}` is not installed."
            );
        };
        Some(found)
    } else {
        let last = app
            .settings
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .last_model
            .clone();
        last.as_deref()
            .and_then(|id| app.find_installed(id))
            .or_else(|| {
                app.installed()
                    .into_iter()
                    .find(|m| app.fit(&m.model).is_some())
            })
    };

    let Some(candidate) = candidate else {
        bail!(
            "No compatible local model is installed to run automation `{automation_name}`."
        );
    };

    let room = app.room_for(&candidate.id)?;
    if !room.fits || !room.unload.is_empty() {
        if !room.unload.is_empty() {
            bail!(
                "Skipped auto-loading {} for `{automation_name}`: another model is using GPU memory.",
                candidate.model.name
            );
        }
        bail!(
            "Skipped auto-loading {} for `{automation_name}`: model doesn't fit in memory budget.",
            candidate.model.name
        );
    }
    let Some(fit) = app.fit(&candidate.model) else {
        bail!(
            "Skipped auto-loading {} for `{automation_name}`: model doesn't fit in memory.",
            candidate.model.name
        );
    };

    let snapshot = tokio::task::spawn_blocking(SystemMemorySnapshot::detect)
        .await
        .ok()
        .flatten()
        .context("Could not inspect system memory before auto-loading local model.")?;
    let host_ram_needed = app.hardware.host_ram_for(fit.required, fit.kv_ram_bytes);
    if let Err(block) = snapshot.can_background_load(host_ram_needed) {
        bail!(
            "Skipped auto-loading {} for `{automation_name}`: {}.",
            candidate.model.name,
            block.reason()
        );
    }

    app.load_model(&candidate.id).await?;
    Ok(app
        .loaded(&candidate.id)
        .map(|(m, _)| m)
        .unwrap_or(candidate))
}

async fn resolve_subscription_model(
    app: &App,
    provider: SubscriptionProvider,
    explicit_model: Option<&str>,
) -> String {
    if let Some(m) = explicit_model.map(str::trim).filter(|s| !s.is_empty()) {
        return m.to_string();
    }
    let backend = AcpBackend::from_subscription_provider(provider);
    let (cached_models, _) = app.engines.cached_models(backend, None);
    let raw_list: Vec<RawCloudModel> = if !cached_models.is_empty() {
        cached_models
            .into_iter()
            .map(|m| RawCloudModel {
                id: m.id,
                name: m.name,
                description: m.description,
            })
            .collect()
    } else {
        tokio::task::spawn_blocking(move || providers::probe_cli_models(provider))
            .await
            .unwrap_or_default()
            .into_iter()
            .map(|m| RawCloudModel {
                id: m.id,
                name: m.name,
                description: m.description,
            })
            .collect()
    };
    let acp_rcfg = app.engines.cached_reasoning_config(backend, None);
    let families = group_cloud_models(provider, &raw_list, acp_rcfg.as_ref());
    let sel = app.subscription_model_selection(provider);
    let legacy = app.subscription_model(provider);
    if let Some(res) = resolve_cloud_model(
        provider,
        &families,
        sel.as_ref(),
        legacy.as_deref(),
        None,
        acp_rcfg.as_ref(),
    ) {
        res.raw_model_id
    } else {
        legacy.unwrap_or_default()
    }
}

struct EphemeralWorktreeGuard {
    app: Arc<App>,
    project_id: String,
    project_main: PathBuf,
    worktrees_dir: PathBuf,
    wt_path: PathBuf,
    recorded_session_id: Option<String>,
    armed: bool,
}

impl Drop for EphemeralWorktreeGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        if let Some(sid) = self.recorded_session_id.take() {
            let _ = self.app.set_chat_worktree(&self.project_id, &sid, None);
        }
        let main = self.project_main.clone();
        let wt_dir = self.worktrees_dir.clone();
        let wt_path = self.wt_path.clone();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                let _ = git::remove_worktree(&main, &wt_dir, &wt_path, true).await;
            });
        }
    }
}

async fn dispatch_automation_turn(
    app: &Arc<App>,
    rec: &AutomationRecord,
    pre_check_output: Option<&str>,
) -> anyhow::Result<(String, String)> {
    if app.automations.is_stopped() {
        bail!("Automation scheduler is shutting down.");
    }
    let project = app
        .project(&rec.project_id)
        .context("Project for this automation no longer exists.")?;

    let formatted_prompt = match pre_check_output.filter(|s| !s.trim().is_empty()) {
        Some(out) => format!(
            "[Scheduled Automation: \"{}\"]\n\n[Pre-check output]\n```\n{}\n```\n\n{}",
            rec.name, out, rec.prompt
        ),
        None => format!(
            "[Scheduled Automation: \"{}\"]\n\n{}",
            rec.name, rec.prompt
        ),
    };
    let reuse_sid = (rec.thread_mode == AutomationThreadMode::ReuseThread)
        .then(|| {
            rec.reuse_session_id
                .as_deref()
                .or(rec.last_thread_id.as_deref())
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        })
        .flatten();

    let can_worktree = match &rec.engine {
        AutomationEngine::Subscription { .. } => true,
        AutomationEngine::Auto | AutomationEngine::Local { .. } => {
            project.isolation == Isolation::MacosSandbox
        }
    };
    let should_worktree = reuse_sid.is_none() && rec.use_worktree && can_worktree;
    let mut created_wt: Option<ChatWorktree> = None;
    let mut wt_guard: Option<EphemeralWorktreeGuard> = None;
    let worktrees_dir = app.paths.worktrees_dir();
    if should_worktree {
        let st = git::status(project.main()).await;
        if st.is_repo {
            let wt = git::create_worktree(
                project.main(),
                &worktrees_dir,
                &project.name,
                &rec.name,
                None,
            )
            .await?;
            wt_guard = Some(EphemeralWorktreeGuard {
                app: app.clone(),
                project_id: rec.project_id.clone(),
                project_main: project.main().to_path_buf(),
                worktrees_dir: worktrees_dir.clone(),
                wt_path: wt.path.clone(),
                recorded_session_id: None,
                armed: true,
            });
            created_wt = Some(ChatWorktree {
                path: wt.path,
                branch: wt.branch,
                base_branch: wt.base_branch,
            });
        }
    }

    let launch_res: anyhow::Result<(String, String)> = match &rec.engine {
        AutomationEngine::Auto | AutomationEngine::Local { .. } => {
            let preferred = match &rec.engine {
                AutomationEngine::Local { model_id } => model_id.as_deref(),
                _ => None,
            };
            let loaded = resolve_or_autoload_local_model(app, preferred, &rec.name).await?;
            let model_id = loaded.id;
            let opts = TurnOptions {
                worktree: created_wt.clone(),
                ..TurnOptions::default()
            };
            agent::send_with_options(
                app.clone(),
                &rec.project_id,
                reuse_sid.as_deref(),
                &formatted_prompt,
                &[],
                &model_id,
                opts,
            )
            .map(|sid| {
                let _ = app.set_chat_model(&rec.project_id, &sid, Some(model_id));
                (sid, "builtin".to_string())
            })
        }
        AutomationEngine::Subscription { provider, model_id } => {
            if !app.is_subscription_provider_enabled(*provider) {
                bail!(
                    "{} subscription provider is disabled in Settings.",
                    provider.label()
                );
            }
            let backend = AcpBackend::from_subscription_provider(*provider);
            let resolved_model =
                resolve_subscription_model(app, *provider, model_id.as_deref()).await;
            let wt_root = created_wt
                .as_ref()
                .map(|w| w.path.clone())
                .or_else(|| {
                    reuse_sid
                        .as_deref()
                        .and_then(|sid| app.chat_worktree(&rec.project_id, sid))
                        .map(|w| w.path)
                })
                .filter(|p| p.is_dir());

            async {
                let eng = app
                    .engines
                    .get_for_root(app, &project, backend, wt_root.as_deref())
                    .await?;
                let sid = if let Some(existing) = reuse_sid.as_deref() {
                    existing.to_string()
                } else {
                    let s = eng.new_session_in(wt_root.as_deref()).await?;
                    if let Some(wt) = created_wt {
                        let _ = app.set_chat_worktree(&rec.project_id, &s, Some(wt));
                        if let Some(g) = wt_guard.as_mut() {
                            g.recorded_session_id = Some(s.clone());
                        }
                    }
                    s
                };
                if !resolved_model.is_empty() {
                    let _ = app.set_chat_model(&rec.project_id, &sid, Some(resolved_model.clone()));
                }
                eng.prompt_with_reasoning(
                    app.bus.clone(),
                    &sid,
                    &formatted_prompt,
                    &[],
                    None,
                    &resolved_model,
                    None,
                )?;
                Ok((sid, backend.key().to_string()))
            }
            .await
        }
    };

    let (session_id, harness) = match launch_res {
        Ok(v) => {
            if let Some(g) = wt_guard.as_mut() {
                g.armed = false;
            }
            v
        }
        Err(e) => {
            if let Some(mut g) = wt_guard.take() {
                g.armed = false;
                if let Some(sid) = g.recorded_session_id.take() {
                    let _ = app.set_chat_worktree(&rec.project_id, &sid, None);
                }
                let _ = git::remove_worktree(project.main(), &worktrees_dir, &g.wt_path, true).await;
            }
            return Err(e);
        }
    };

    if reuse_sid.is_none() {
        let stamp = Local::now().format("%b %-d %H:%M");
        let title = format!("{} ({stamp})", rec.name);
        let _ = app.set_chat_title(&rec.project_id, &session_id, Some(title));
    }
    Ok((session_id, harness))
}

/// Calling context for host-side automation tools (both Entropy and ACP MCP).
#[derive(Debug, Clone)]
pub struct AutomationToolContext {
    pub project_id: String,
    pub session_id: String,
    pub harness: String,
    pub model_id: Option<String>,
    pub from_mcp: bool,
    pub trusted_host_client: bool,
    pub read_only: bool,
}

/// Shared JSON schema definitions for both Entropy [`AutomationToolProvider`] and the ACP MCP server.
pub fn automation_tool_schemas() -> Vec<Value> {
    vec![
        json!({
            "name": TOOL_AUTOMATION_LIST,
            "description": "List scheduled automations in Agent Superviser (schedules, enabled state, next run time, and recent run results).",
            "input_schema": {
                "type": "object",
                "properties": {
                    "all_projects": {
                        "type": "boolean",
                        "description": "When true (trusted host clients), list automations across all projects instead of only the current project."
                    },
                    "enabled_only": {
                        "type": "boolean",
                        "description": "When true, return only enabled automations."
                    }
                }
            }
        }),
        json!({
            "name": TOOL_AUTOMATION_CREATE,
            "description": "Create a new scheduled automation (recurring or one-shot agent task) that runs automatically in Agent Superviser and appears in the Automations UI.",
            "input_schema": {
                "type": "object",
                "properties": {
                    "name": {
                        "type": "string",
                        "description": "Short human-readable name for the automation (e.g. 'Daily PR triage')."
                    },
                    "prompt": {
                        "type": "string",
                        "description": "The full prompt/instructions the agent will execute whenever this automation runs."
                    },
                    "schedule_type": {
                        "type": "string",
                        "enum": ["once", "interval", "daily", "weekly", "cron"],
                        "description": "Schedule cadence type."
                    },
                    "every_minutes": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 43200,
                        "description": "For schedule_type='interval': minutes between runs (e.g. 60 for hourly)."
                    },
                    "hour": {
                        "type": "integer",
                        "minimum": 0,
                        "maximum": 23,
                        "description": "For schedule_type='daily' or 'weekly': local hour (0-23)."
                    },
                    "minute": {
                        "type": "integer",
                        "minimum": 0,
                        "maximum": 59,
                        "description": "For schedule_type='daily' or 'weekly': local minute (0-59)."
                    },
                    "time": {
                        "type": "string",
                        "description": "Alternative to hour/minute for daily/weekly schedules in HH:MM 24-hour local time (e.g. '09:30')."
                    },
                    "weekdays": {
                        "type": "array",
                        "items": { "type": ["string", "integer"] },
                        "description": "For schedule_type='weekly': weekdays such as ['mon','wed','fri'] or [1,3,5] (1=Mon .. 7=Sun)."
                    },
                    "run_at": {
                        "type": ["string", "integer"],
                        "description": "For schedule_type='once': ISO-8601 local/RFC3339 datetime (e.g. '2026-12-14T09:00:00') or Unix epoch seconds."
                    },
                    "delay_minutes": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "For schedule_type='once': run once after this many minutes from now."
                    },
                    "cron": {
                        "type": "string",
                        "description": "For schedule_type='cron': standard 5-field cron expression in local time (min hour dom month dow), e.g. '0 9 * * 1-5'."
                    },
                    "project_id": {
                        "type": "string",
                        "description": "Optional target project ID (defaults to the current project)."
                    },
                    "thread_mode": {
                        "type": "string",
                        "enum": ["new_thread", "reuse_thread"],
                        "description": "Whether each run starts a fresh chat thread (default) or reuses the same thread."
                    },
                    "use_worktree": {
                        "type": "boolean",
                        "description": "When true on a Git repository, run each new thread in an isolated linked worktree."
                    },
                    "enabled": {
                        "type": "boolean",
                        "description": "Whether the automation starts enabled (default true)."
                    },
                    "notify_on_run": {
                        "type": "boolean",
                        "description": "Send a macOS/system notification when the automation launches or fails (default true)."
                    },
                    "pre_check_command": {
                        "type": "string",
                        "description": "Optional zero-token shell command run before waking the LLM on scheduled ticks; exit 0 runs the automation, non-zero skips it."
                    }
                },
                "required": ["name", "prompt", "schedule_type"]
            }
        }),
        json!({
            "name": TOOL_AUTOMATION_UPDATE,
            "description": "Update an existing scheduled automation (enable/disable, rename, change prompt, or change schedule).",
            "input_schema": {
                "type": "object",
                "properties": {
                    "id": { "type": "string", "description": "Automation ID to update." },
                    "name": { "type": "string" },
                    "prompt": { "type": "string" },
                    "pre_check_command": {
                        "type": "string",
                        "description": "Optional zero-token shell pre-check command (empty string clears it)."
                    },
                    "enabled": { "type": "boolean" },
                    "schedule_type": {
                        "type": "string",
                        "enum": ["once", "interval", "daily", "weekly", "cron"]
                    },
                    "every_minutes": { "type": "integer" },
                    "hour": { "type": "integer" },
                    "minute": { "type": "integer" },
                    "time": { "type": "string" },
                    "weekdays": { "type": "array", "items": { "type": ["string", "integer"] } },
                    "run_at": { "type": ["string", "integer"] },
                    "delay_minutes": { "type": "integer" },
                    "cron": { "type": "string" },
                    "thread_mode": { "type": "string", "enum": ["new_thread", "reuse_thread"] },
                    "use_worktree": { "type": "boolean" },
                    "notify_on_run": { "type": "boolean" }
                },
                "required": ["id"]
            }
        }),
        json!({
            "name": TOOL_AUTOMATION_DELETE,
            "description": "Delete a scheduled automation permanently by ID.",
            "input_schema": {
                "type": "object",
                "properties": {
                    "id": { "type": "string", "description": "Automation ID to delete." }
                },
                "required": ["id"]
            }
        }),
        json!({
            "name": TOOL_AUTOMATION_RUN_NOW,
            "description": "Trigger a scheduled automation immediately without changing its regular schedule.",
            "input_schema": {
                "type": "object",
                "properties": {
                    "id": { "type": "string", "description": "Automation ID to run right now." }
                },
                "required": ["id"]
            }
        }),
    ]
}

fn parse_hour_minute_from_args(args: &Value) -> anyhow::Result<(u8, u8)> {
    if let Some(time_str) = args.get("time").and_then(Value::as_str)
        && !time_str.trim().is_empty()
    {
        return parse_hh_mm(time_str);
    }
    let hour = args
        .get("hour")
        .and_then(Value::as_u64)
        .context("Missing `hour` (0-23) or `time` ('HH:MM').")?;
    let minute = args.get("minute").and_then(Value::as_u64).unwrap_or(0);
    if hour > 23 || minute > 59 {
        bail!("Time must have hour 0–23 and minute 0–59.");
    }
    Ok((hour as u8, minute as u8))
}

pub fn parse_hh_mm(raw: &str) -> anyhow::Result<(u8, u8)> {
    let trimmed = raw.trim();
    let (h_str, m_str) = trimmed
        .split_once(':')
        .context("Time must be formatted as HH:MM (24-hour local time).")?;
    let hour: u8 = h_str
        .trim()
        .parse()
        .context("Invalid hour in HH:MM time.")?;
    let minute: u8 = m_str
        .trim()
        .parse()
        .context("Invalid minute in HH:MM time.")?;
    if hour > 23 || minute > 59 {
        bail!("Time must be between 00:00 and 23:59.");
    }
    Ok((hour, minute))
}

fn parse_run_at_value(val: &Value) -> anyhow::Result<u64> {
    if let Some(ts) = val.as_u64() {
        if ts == 0 || ts > MAX_REASONABLE_UNIX {
            bail!("`run_at` timestamp is out of range.");
        }
        return Ok(ts);
    }
    if let Some(s) = val.as_str() {
        let trimmed = s.trim();
        if let Ok(ts) = trimmed.parse::<u64>() {
            if ts == 0 || ts > MAX_REASONABLE_UNIX {
                bail!("`run_at` timestamp is out of range.");
            }
            return Ok(ts);
        }
        if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(trimmed) {
            let ts = u64::try_from(dt.timestamp().max(0)).unwrap_or(0);
            if ts == 0 || ts > MAX_REASONABLE_UNIX {
                bail!("`run_at` timestamp is out of range.");
            }
            return Ok(ts);
        }
        let now = now_unix_secs();
        for fmt in ["%Y-%m-%dT%H:%M:%S", "%Y-%m-%dT%H:%M", "%Y-%m-%d %H:%M:%S", "%Y-%m-%d %H:%M"] {
            if let Ok(naive) = NaiveDateTime::parse_from_str(trimmed, fmt) {
                if let Some(ts) = local_timestamp_after(naive, now) {
                    return Ok(ts);
                }
                if let Some(local_dt) = Local.from_local_datetime(&naive).earliest() {
                    return Ok(local_dt.timestamp().max(0) as u64);
                }
            }
        }
    }
    bail!("Could not parse `run_at`. Use RFC3339/ISO-8601 (e.g. '2026-12-14T09:00:00') or Unix seconds.")
}

fn parse_schedule_from_args(args: &Value) -> anyhow::Result<AutomationSchedule> {
    let kind = args
        .get("schedule_type")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase())
        .context("Missing required `schedule_type` ('once', 'interval', 'daily', 'weekly', or 'cron').")?;
    match kind.as_str() {
        "once" | "one_shot" | "oneshot" => {
            if let Some(delay) = args.get("delay_minutes").and_then(Value::as_u64) {
                if delay == 0 || delay > MAX_ONCE_DELAY_MINUTES {
                    bail!("`delay_minutes` must be between 1 and {MAX_ONCE_DELAY_MINUTES}.");
                }
                let at_unix = now_unix_secs().saturating_add(delay.saturating_mul(60));
                Ok(AutomationSchedule::Once { at_unix })
            } else if let Some(val) = args.get("run_at") {
                let at_unix = parse_run_at_value(val)?;
                Ok(AutomationSchedule::Once { at_unix })
            } else {
                bail!("`once` schedule requires either `delay_minutes` or `run_at`.");
            }
        }
        "interval" | "every" => {
            let mins = args
                .get("every_minutes")
                .or_else(|| args.get("interval_minutes"))
                .and_then(Value::as_u64)
                .context("`interval` schedule requires `every_minutes`.")?;
            if mins == 0 || mins > u64::from(MAX_INTERVAL_MINUTES) {
                bail!("`every_minutes` must be between 1 and {MAX_INTERVAL_MINUTES}.");
            }
            Ok(AutomationSchedule::Interval {
                every_minutes: mins as u32,
            })
        }
        "daily" => {
            let (hour, minute) = parse_hour_minute_from_args(args)?;
            Ok(AutomationSchedule::Daily { hour, minute })
        }
        "weekly" => {
            let (hour, minute) = parse_hour_minute_from_args(args)?;
            let arr = args
                .get("weekdays")
                .and_then(Value::as_array)
                .context("`weekly` schedule requires `weekdays` array (e.g. ['mon','wed','fri']).")?;
            let mut weekdays = Vec::new();
            for item in arr {
                if let Some(n) = item.as_u64() {
                    let mapped = if n == 0 { 7 } else { n };
                    if (1..=7).contains(&mapped) {
                        weekdays.push(mapped as u8);
                    }
                } else if let Some(s) = item.as_str()
                    && let Some(d) = parse_weekday_token(s)
                {
                    weekdays.push(d);
                }
            }
            Ok(AutomationSchedule::Weekly {
                weekdays,
                hour,
                minute,
            })
        }
        "cron" => {
            let expr = args
                .get("cron")
                .or_else(|| args.get("expression"))
                .and_then(Value::as_str)
                .context("`cron` schedule requires `cron` 5-field expression.")?;
            Ok(AutomationSchedule::Cron {
                expression: expr.trim().to_string(),
            })
        }
        other => bail!("Unsupported schedule_type `{other}`."),
    }
}

fn automation_summary_json(app: &App, rec: &AutomationRecord) -> Value {
    let project_name = app
        .project(&rec.project_id)
        .map(|p| p.name)
        .unwrap_or_else(|| rec.project_id.clone());
    let next_run_local = rec
        .next_run_at
        .and_then(safe_local_from_unix)
        .map(|dt| dt.to_rfc3339());
    let last_run_local = rec
        .last_run_at
        .and_then(safe_local_from_unix)
        .map(|dt| dt.to_rfc3339());
    json!({
        "id": rec.id,
        "name": rec.name,
        "project_id": rec.project_id,
        "project_name": project_name,
        "schedule_summary": rec.schedule.human_summary(),
        "schedule": rec.schedule,
        "engine": rec.engine.label(),
        "thread_mode": rec.thread_mode,
        "use_worktree": rec.use_worktree,
        "pre_check_command": rec.pre_check_command,
        "enabled": rec.enabled,
        "status": rec.status,
        "run_count": rec.run_count,
        "next_run_at": rec.next_run_at,
        "next_run_local": next_run_local,
        "last_run_at": rec.last_run_at,
        "last_run_local": last_run_local,
        "last_thread_id": rec.last_thread_id,
        "last_error": rec.last_error,
        "prompt": rec.prompt,
    })
}

/// Returns whether an ACP `superviser-automations` tool call requires interactive user approval.
///
/// Always asks on cross-project mutations (even under `Approvals::Never`) and on any mutating
/// automation tool when `policy != ApprovalPolicy::Never`.
pub fn automation_tool_needs_approval(
    app: &App,
    caller_project_id: &str,
    tool_name: &str,
    args: &Value,
    policy: ApprovalPolicy,
) -> bool {
    match tool_name {
        TOOL_AUTOMATION_LIST => false,
        TOOL_AUTOMATION_CREATE => {
            if args
                .get("pre_check_command")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.trim().is_empty())
            {
                return true;
            }
            let target_project = args
                .get("project_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(caller_project_id);
            if target_project != caller_project_id {
                return true;
            }
            policy != ApprovalPolicy::Never
        }
        TOOL_AUTOMATION_UPDATE | TOOL_AUTOMATION_DELETE | TOOL_AUTOMATION_RUN_NOW => {
            if tool_name == TOOL_AUTOMATION_UPDATE
                && args
                    .get("pre_check_command")
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.trim().is_empty())
            {
                return true;
            }
            let target_project = args
                .get("id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .and_then(|id| app.automations.get(id))
                .map(|r| r.project_id);
            if target_project
                .as_deref()
                .is_some_and(|tp| tp != caller_project_id)
            {
                return true;
            }
            policy != ApprovalPolicy::Never
        }
        _ => true,
    }
}

fn enforce_automation_mutation_approval(
    app: &App,
    ctx: &AutomationToolContext,
    tool_name: &str,
    target_project: &str,
    requires_explicit_user: bool,
) -> anyhow::Result<()> {
    let caller_approvals_never = app
        .project(&ctx.project_id)
        .is_some_and(|p| p.approvals == superviser_core::project::Approvals::Never);
    if ctx.from_mcp {
        if target_project != ctx.project_id {
            if !ctx.trusted_host_client {
                bail!("Sandboxed agents cannot modify automations in another project.");
            }
            if !app.mcp_caps.consume_approval(
                &ctx.project_id,
                &ctx.session_id,
                tool_name,
                Some(target_project),
                true,
            ) {
                bail!(
                    "Refusing unapproved cross-project `{tool_name}` for `{target_project}` over MCP; explicit host user approval is required."
                );
            }
        } else if requires_explicit_user {
            if !app.mcp_caps.consume_approval(
                &ctx.project_id,
                &ctx.session_id,
                tool_name,
                Some(target_project),
                true,
            ) {
                bail!(
                    "Refusing unapproved `{tool_name}` with `pre_check_command` over MCP; explicit host user approval is required."
                );
            }
        } else if (!caller_approvals_never || !ctx.trusted_host_client)
            && !app.mcp_caps.consume_approval(
                &ctx.project_id,
                &ctx.session_id,
                tool_name,
                Some(target_project),
                !ctx.trusted_host_client,
            )
        {
            bail!(
                "Refusing unapproved `{tool_name}` over MCP; explicit host approval is required."
            );
        }
    } else if target_project != ctx.project_id {
        if !ctx.trusted_host_client {
            bail!("Sandboxed agents cannot modify automations in another project.");
        }
        if !app.mcp_caps.consume_approval(
            &ctx.project_id,
            &ctx.session_id,
            tool_name,
            Some(target_project),
            true,
        ) {
            bail!(
                "Refusing unapproved cross-project `{tool_name}` for `{target_project}` without explicit host approval; ask the user to confirm or switch to that project."
            );
        }
    } else if requires_explicit_user
        && !app.mcp_caps.consume_approval(
            &ctx.project_id,
            &ctx.session_id,
            tool_name,
            Some(target_project),
            true,
        )
    {
        bail!(
            "Refusing unapproved `{tool_name}` with `pre_check_command`; explicit host user approval is required."
        );
    }
    Ok(())
}

pub async fn execute_automation_tool(
    app: &Arc<App>,
    ctx: &AutomationToolContext,
    name: &str,
    args: &Value,
) -> anyhow::Result<String> {
    if ctx.read_only && name != TOOL_AUTOMATION_LIST {
        bail!("Automations are read-only in Plan mode.");
    }

    match name {
        TOOL_AUTOMATION_LIST => {
            let caller_approvals_never = app
                .project(&ctx.project_id)
                .is_some_and(|p| p.approvals == superviser_core::project::Approvals::Never);
            let all_projects = args
                .get("all_projects")
                .and_then(Value::as_bool)
                .unwrap_or(false)
                && ctx.trusted_host_client
                && !caller_approvals_never;
            let enabled_only = args
                .get("enabled_only")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let mut list = if all_projects {
                app.automations.list()
            } else {
                app.automations.list_for_project(&ctx.project_id)
            };
            if enabled_only {
                list.retain(|r| r.enabled);
            }
            let items: Vec<Value> = list
                .iter()
                .map(|r| automation_summary_json(app, r))
                .collect();
            Ok(serde_json::to_string_pretty(&json!({
                "count": items.len(),
                "automations": items,
            }))?)
        }
        TOOL_AUTOMATION_CREATE => {
            let name = args
                .get("name")
                .and_then(Value::as_str)
                .context("Missing required `name`.")?;
            let prompt = args
                .get("prompt")
                .and_then(Value::as_str)
                .context("Missing required `prompt`.")?;
            let schedule = parse_schedule_from_args(args)?;
            let target_project = args
                .get("project_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(&ctx.project_id);
            if target_project != ctx.project_id && !ctx.trusted_host_client {
                bail!("Sandboxed agents can only create automations in the current project.");
            }
            if app.project(target_project).is_none() {
                bail!("Project `{target_project}` does not exist.");
            }
            let has_pre_check = args
                .get("pre_check_command")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.trim().is_empty());
            enforce_automation_mutation_approval(
                app,
                ctx,
                TOOL_AUTOMATION_CREATE,
                target_project,
                has_pre_check,
            )?;
            let thread_mode = args
                .get("thread_mode")
                .and_then(Value::as_str)
                .and_then(AutomationThreadMode::parse_str)
                .unwrap_or(AutomationThreadMode::NewThread);
            let use_worktree = args
                .get("use_worktree")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let enabled = args.get("enabled").and_then(Value::as_bool).unwrap_or(true);
            let notify_on_run = args
                .get("notify_on_run")
                .and_then(Value::as_bool)
                .unwrap_or(true);

            let engine = AutomationEngine::from_harness_key(&ctx.harness, ctx.model_id.clone());
            // Only link the caller's session for `ReuseThread` when `engine` actually targets the
            // same harness (e.g. never save an OpenCode ACP session ID on a built-in Entropy task).
            let caller_matches_engine = match &engine {
                AutomationEngine::Auto | AutomationEngine::Local { .. } => {
                    ctx.harness.eq_ignore_ascii_case("builtin")
                }
                AutomationEngine::Subscription { provider, .. } => {
                    let key = AcpBackend::from_subscription_provider(*provider).key();
                    ctx.harness.eq_ignore_ascii_case(key)
                }
            };
            let reuse_session_id = (thread_mode == AutomationThreadMode::ReuseThread
                && target_project == ctx.project_id
                && caller_matches_engine
                && !ctx.session_id.is_empty())
            .then(|| ctx.session_id.clone());

            let rec = app.automations.create(CreateAutomationRequest {
                name: name.to_string(),
                prompt: prompt.to_string(),
                pre_check_command: args
                    .get("pre_check_command")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                project_id: target_project.to_string(),
                schedule,
                engine,
                thread_mode,
                reuse_session_id,
                use_worktree,
                enabled,
                notify_on_run,
                created_by: AutomationCreator::Agent {
                    session_id: (!ctx.session_id.is_empty()).then(|| ctx.session_id.clone()),
                    harness: Some(ctx.harness.clone()),
                },
            })?;
            Ok(serde_json::to_string_pretty(&json!({
                "created": true,
                "automation": automation_summary_json(app, &rec),
            }))?)
        }
        TOOL_AUTOMATION_UPDATE => {
            let id = args
                .get("id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .context("Missing required `id`.")?;
            let existing = app
                .automations
                .get(id)
                .with_context(|| format!("Automation `{id}` not found."))?;
            if existing.project_id != ctx.project_id && !ctx.trusted_host_client {
                bail!("Cannot modify an automation belonging to another project.");
            }
            let has_pre_check = args
                .get("pre_check_command")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.trim().is_empty());
            enforce_automation_mutation_approval(
                app,
                ctx,
                TOOL_AUTOMATION_UPDATE,
                &existing.project_id,
                has_pre_check,
            )?;
            let schedule = if args.get("schedule_type").is_some() {
                Some(parse_schedule_from_args(args)?)
            } else {
                None
            };
            let patch = UpdateAutomationRequest {
                name: args
                    .get("name")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                prompt: args
                    .get("prompt")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                pre_check_command: args
                    .get("pre_check_command")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                project_id: None,
                schedule,
                engine: None,
                thread_mode: args
                    .get("thread_mode")
                    .and_then(Value::as_str)
                    .and_then(AutomationThreadMode::parse_str),
                use_worktree: args.get("use_worktree").and_then(Value::as_bool),
                enabled: args.get("enabled").and_then(Value::as_bool),
                notify_on_run: args.get("notify_on_run").and_then(Value::as_bool),
            };
            let updated = app.automations.update(id, patch)?;
            Ok(serde_json::to_string_pretty(&json!({
                "updated": true,
                "automation": automation_summary_json(app, &updated),
            }))?)
        }
        TOOL_AUTOMATION_DELETE => {
            let id = args
                .get("id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .context("Missing required `id`.")?;
            let existing = app
                .automations
                .get(id)
                .with_context(|| format!("Automation `{id}` not found."))?;
            if existing.project_id != ctx.project_id && !ctx.trusted_host_client {
                bail!("Cannot delete an automation belonging to another project.");
            }
            enforce_automation_mutation_approval(
                app,
                ctx,
                TOOL_AUTOMATION_DELETE,
                &existing.project_id,
                false,
            )?;
            app.automations.delete(id);
            Ok(serde_json::to_string_pretty(&json!({
                "deleted": true,
                "id": id,
                "name": existing.name,
            }))?)
        }
        TOOL_AUTOMATION_RUN_NOW => {
            let id = args
                .get("id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .context("Missing required `id`.")?;
            let existing = app
                .automations
                .get(id)
                .with_context(|| format!("Automation `{id}` not found."))?;
            if existing.project_id != ctx.project_id && !ctx.trusted_host_client {
                bail!("Cannot trigger an automation belonging to another project.");
            }
            enforce_automation_mutation_approval(
                app,
                ctx,
                TOOL_AUTOMATION_RUN_NOW,
                &existing.project_id,
                false,
            )?;
            let run = AutomationManager::run_now(app, id).await?;
            Ok(serde_json::to_string_pretty(&json!({
                "triggered": run.ok,
                "id": id,
                "thread_id": run.thread_id,
                "harness": run.harness,
                "error": run.error,
            }))?)
        }
        other => bail!("Unknown automation tool `{other}`."),
    }
}

/// Entropy [`ToolProvider`] exposing scheduled automation tools to the built-in local agent.
pub struct AutomationToolProvider {
    app: Weak<App>,
    ctx: AutomationToolContext,
}

impl AutomationToolProvider {
    pub fn new(app: &Arc<App>, ctx: AutomationToolContext) -> Self {
        Self {
            app: Arc::downgrade(app),
            ctx,
        }
    }

    pub fn prompt_guidance(&self) -> String {
        "\n\n## Scheduled Automations\n\
         You have host-side tools (`automation_list`, `automation_create`, `automation_update`, `automation_delete`, `automation_run_now`) \
         to create and manage recurring or one-shot scheduled tasks for the user (intervals, daily, weekly, cron, or one-time runs). \
         Automations you create appear immediately in the user's Automations view. \
         Only create, modify, delete, or trigger automations when the user asks you to schedule or manage automated tasks."
            .into()
    }
}

impl ToolProvider for AutomationToolProvider {
    fn definitions(&self) -> Vec<Value> {
        automation_tool_schemas()
            .into_iter()
            .filter(|t| !self.ctx.read_only || t["name"].as_str() == Some(TOOL_AUTOMATION_LIST))
            .map(|t| {
                json!({
                    "type": "function",
                    "function": {
                        "name": t["name"],
                        "description": t["description"],
                        "parameters": t["input_schema"],
                    }
                })
            })
            .collect()
    }

    fn handles(&self, name: &str) -> bool {
        if self.ctx.read_only {
            name == TOOL_AUTOMATION_LIST
        } else {
            ALL_AUTOMATION_TOOL_NAMES.contains(&name)
        }
    }

    fn replay_policy(&self, name: &str) -> entropy::ReplayPolicy {
        match name {
            TOOL_AUTOMATION_LIST => entropy::ReplayPolicy::Safe,
            _ => entropy::ReplayPolicy::Unsafe,
        }
    }

    fn needs_approval(&self, name: &str, policy: ApprovalPolicy) -> bool {
        match name {
            TOOL_AUTOMATION_LIST => false,
            TOOL_AUTOMATION_CREATE
            | TOOL_AUTOMATION_UPDATE
            | TOOL_AUTOMATION_DELETE
            | TOOL_AUTOMATION_RUN_NOW => policy != ApprovalPolicy::Never,
            _ => true,
        }
    }

    fn needs_approval_for_args(&self, name: &str, arguments: &str, policy: ApprovalPolicy) -> bool {
        let Some(app) = self.app.upgrade() else {
            return true;
        };
        let parsed: Value = serde_json::from_str(arguments).unwrap_or_else(|_| json!({}));
        automation_tool_needs_approval(&app, &self.ctx.project_id, name, &parsed, policy)
    }

    fn run(
        &self,
        name: &str,
        arguments: &str,
        mut cancel: watch::Receiver<bool>,
        _on_output: Option<OutputCallback>,
    ) -> Pin<Box<dyn Future<Output = String> + Send + '_>> {
        let name = name.to_string();
        let arguments = arguments.to_string();
        Box::pin(async move {
            if *cancel.borrow() {
                return "Cancelled.".into();
            }
            let Some(app) = self.app.upgrade() else {
                return "Agent Superviser backend is shutting down.".into();
            };
            let args: Value = match serde_json::from_str(&arguments) {
                Ok(v) => v,
                Err(e) => return format!("Invalid JSON arguments for {name}: {e}"),
            };
            let work = execute_automation_tool(&app, &self.ctx, &name, &args);
            let cancelled = async move {
                let _ = cancel.wait_for(|&c| c).await;
                if *cancel.borrow() {
                    return;
                }
                std::future::pending::<()>().await;
            };
            tokio::select! {
                res = work => match res {
                    Ok(text) => text,
                    Err(e) => format!("Error: {e:#}"),
                },
                _ = cancelled => "Cancelled.".into(),
            }
        })
    }
}

/// Handles stateless Streamable HTTP MCP JSON-RPC requests for `/projects/<id>/automations/mcp`.
///
/// Requires a valid host-generated per-engine/per-project capability token (`McpEndpointKind::Automations`).
pub async fn handle_automations_mcp_jsonrpc(
    app: &Arc<App>,
    project_id: Option<&str>,
    _path_and_query: &str,
    presented_token: Option<&str>,
    body: &[u8],
) -> (u16, Option<Value>) {
    use crate::mcp_rpc::{
        McpParseOutcome, mcp_err, mcp_ok, mcp_tool_text, negotiate_protocol_version,
        parse_mcp_request, resolve_capability_session_id, verify_project_capability,
    };

    let (pid, cap) = match verify_project_capability(
        app,
        McpEndpointKind::Automations,
        "/automations/mcp",
        project_id,
        presented_token,
    ) {
        Ok(v) => v,
        Err(resp) => return resp,
    };

    let req = match parse_mcp_request(body, false) {
        McpParseOutcome::Request(r) => r,
        McpParseOutcome::Response(resp) => return resp,
    };
    let id = &req.id;

    match req.method.as_str() {
        "initialize" => {
            let protocol_version =
                negotiate_protocol_version(&req.params, entropy::MCP_STATELESS_PROTOCOL_VERSION);
            mcp_ok(
                id,
                json!({
                    "protocolVersion": protocol_version,
                    "capabilities": { "tools": {} },
                    "serverInfo": {
                        "name": "superviser-automations",
                        "version": env!("CARGO_PKG_VERSION"),
                    }
                }),
            )
        }
        "ping" => mcp_ok(id, json!({})),
        "tools/list" => {
            let tools: Vec<Value> = automation_tool_schemas()
                .into_iter()
                .map(|t| {
                    json!({
                        "name": t["name"],
                        "description": t["description"],
                        "inputSchema": t["input_schema"],
                    })
                })
                .collect();
            mcp_ok(id, json!({ "tools": tools }))
        }
        "tools/call" => {
            let tool_name = req.params["name"].as_str().unwrap_or("");
            let args = req
                .params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            let session_id = resolve_capability_session_id(app, &cap, &pid);
            let ctx = AutomationToolContext {
                project_id: cap.project_id.clone(),
                session_id: session_id.clone(),
                harness: cap.backend.key().to_string(),
                model_id: (!session_id.is_empty())
                    .then(|| app.chat_model(&cap.project_id, &session_id))
                    .flatten(),
                from_mcp: true,
                trusted_host_client: cap.trusted_host_client,
                read_only: false,
            };
            match execute_automation_tool(app, &ctx, tool_name, &args).await {
                Ok(text) => mcp_tool_text(id, text, false),
                Err(e) => mcp_tool_text(id, format!("{e:#}"), true),
            }
        }
        other => mcp_err(id, -32601, format!("Method not found: {other}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "as-automations-{label}-{}-{}",
            std::process::id(),
            secrets::generate_key("")
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Adapts to the machine's time zone: under one with DST (e.g. `TZ=America/New_York` or
    /// `TZ=Europe/Oslo`) it covers the fall-back day where 01:30 / 02:30 occur twice; under UTC
    /// it only checks the once-per-day invariant.
    #[test]
    fn daily_schedule_fires_once_at_first_occurrence_on_dst_fall_back() {
        let start = 1_767_225_600; // 2026-01-01T00:00:00Z
        for (hour, minute) in [(1, 30), (2, 30)] {
            let daily = AutomationSchedule::Daily { hour, minute };
            let mut prev = start;
            let mut prev_date = None;
            for _ in 0..400 {
                let next = daily.next_run_after(prev).unwrap();
                let local = safe_local_from_unix(next).unwrap();
                let date = local.date_naive();
                assert!(
                    prev_date.is_none_or(|d| date > d),
                    "Daily {hour:02}:{minute:02} fired twice on {date}"
                );
                let instants = local_instants(local.naive_local());
                if let [first, second] = instants[..] {
                    assert_eq!(next as i64, first, "Daily {hour:02}:{minute:02} on {date} skipped the first occurrence");
                    let naive = local.naive_local();
                    assert_eq!(local_timestamp_after(naive, next - 1), Some(next));
                    assert_eq!(local_timestamp_after(naive, next), Some(second as u64));
                }
                prev_date = Some(date);
                prev = next;
            }
        }
    }

    #[test]
    fn interval_daily_weekly_and_cron_schedules_compute_future_runs() {
        let now = now_unix_secs();
        let iv = AutomationSchedule::Interval { every_minutes: 15 }
            .normalized()
            .unwrap();
        assert_eq!(iv.next_run_after(now), Some(now + 900));
        assert_eq!(iv.human_summary(), "Every 15 min");

        let daily = AutomationSchedule::Daily { hour: 9, minute: 30 }
            .normalized()
            .unwrap();
        let next_daily = daily.next_run_after(now).unwrap();
        assert!(next_daily > now);
        assert!(next_daily <= now + 48 * 3600);
        assert_eq!(daily.human_summary(), "Daily at 09:30");

        let weekly = AutomationSchedule::Weekly {
            weekdays: vec![5, 1, 3, 1],
            hour: 8,
            minute: 0,
        }
        .normalized()
        .unwrap();
        if let AutomationSchedule::Weekly { weekdays, .. } = &weekly {
            assert_eq!(weekdays, &[1, 3, 5]);
        } else {
            panic!("expected weekly");
        }
        let next_weekly = weekly.next_run_after(now).unwrap();
        assert!(next_weekly > now);
        assert!(next_weekly <= now + 8 * 86400);

        let cron = AutomationSchedule::Cron {
            expression: "*/5 * * * *".into(),
        }
        .normalized()
        .unwrap();
        let next_cron = cron.next_run_after(now).unwrap();
        assert!(next_cron > now);
        assert!(next_cron <= now + 600);
        assert_eq!(next_cron % 300, 0);
    }

    #[test]
    fn cron_parser_rejects_invalid_expressions() {
        assert!(ParsedCron::parse("* * *").is_err());
        assert!(ParsedCron::parse("60 * * * *").is_err());
        assert!(ParsedCron::parse("*/0 * * * *").is_err());
        assert!(ParsedCron::parse("0 9 * * 1-5").is_ok());
        assert!(ParsedCron::parse("15 14 1 * MON-FRI").is_ok());
        assert!(ParsedCron::parse("0 9 * * fri-sun").is_ok());
        assert!(ParsedCron::parse("0 9 * * mon-sun").is_ok());
    }

    #[test]
    fn automation_manager_persists_crud_and_claims_due() {
        let dir = temp_dir("crud");
        let bus = EventBus::new();
        let mgr = AutomationManager::new(&dir, bus.clone());

        let created = mgr
            .create(CreateAutomationRequest {
                name: "Morning check".into(),
                prompt: "Run git status and summarize changes.".into(),
                pre_check_command: Some("test -n \"$(git status --porcelain)\"".into()),
                project_id: "proj-1".into(),
                schedule: AutomationSchedule::Interval { every_minutes: 30 },
                engine: AutomationEngine::Auto,
                thread_mode: AutomationThreadMode::NewThread,
                reuse_session_id: None,
                use_worktree: false,
                enabled: true,
                notify_on_run: true,
                created_by: AutomationCreator::User,
            })
            .unwrap();
        assert_eq!(mgr.list().len(), 1);
        assert!(created.next_run_at.is_some());

        // Reload from disk.
        let reloaded = AutomationManager::new(&dir, bus);
        assert_eq!(reloaded.list().len(), 1);
        assert_eq!(reloaded.get(&created.id).unwrap().name, "Morning check");

        // Advance time past next_run_at and claim.
        let due_at = created.next_run_at.unwrap() + 1;
        let claimed = reloaded.claim_due(due_at);
        assert_eq!(claimed.len(), 1);
        assert_eq!(claimed[0].id, created.id);
        let after = reloaded.get(&created.id).unwrap();
        assert_eq!(after.status, AutomationStatus::Running);
        assert!(after.next_run_at.unwrap() > due_at);

        // Reload from disk while still marked Running (simulating a crash/restart mid-run)
        // and verify durable recovery transitions it to `Interrupted` with an audit entry.
        let crashed_reload = AutomationManager::new(&dir, EventBus::new());
        let recovered = crashed_reload.get(&created.id).unwrap();
        assert_eq!(recovered.status, AutomationStatus::Interrupted);
        assert!(recovered.in_flight_run.is_none());
        assert_eq!(recovered.history.len(), 1);
        assert!(recovered.history[0].interrupted);
        assert!(!recovered.history[0].ok);

        // Update and delete.
        let updated = reloaded
            .update(
                &created.id,
                UpdateAutomationRequest {
                    enabled: Some(false),
                    ..Default::default()
                },
            )
            .unwrap();
        assert!(!updated.enabled);
        assert!(updated.next_run_at.is_none());

        // Failed update (e.g. past one-time schedule) must not mutate stored record in-place.
        let err = reloaded.update(
            &created.id,
            UpdateAutomationRequest {
                name: Some("Corrupted name".into()),
                schedule: Some(AutomationSchedule::Once { at_unix: 1_000 }),
                enabled: Some(true),
                ..Default::default()
            },
        );
        assert!(err.is_err());
        let intact = reloaded.get(&created.id).unwrap();
        assert_eq!(intact.name, "Morning check");
        assert!(!intact.enabled);

        assert!(reloaded.delete(&created.id).is_some());
        assert!(reloaded.list().is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parses_agent_schedule_arguments() {
        let daily = parse_schedule_from_args(&json!({
            "schedule_type": "daily",
            "time": "08:45"
        }))
        .unwrap();
        assert_eq!(daily, AutomationSchedule::Daily { hour: 8, minute: 45 });

        let weekly = parse_schedule_from_args(&json!({
            "schedule_type": "weekly",
            "weekdays": ["mon", "fri"],
            "hour": 17,
            "minute": 30
        }))
        .unwrap();
        assert_eq!(
            weekly,
            AutomationSchedule::Weekly {
                weekdays: vec![1, 5],
                hour: 17,
                minute: 30
            }
        );

        let once = parse_schedule_from_args(&json!({
            "schedule_type": "once",
            "delay_minutes": 10
        }))
        .unwrap();
        assert!(matches!(once, AutomationSchedule::Once { .. }));
    }

    #[tokio::test]
    async fn mcp_endpoint_enforces_capability_and_supports_agent_crud() {
        let dir = temp_dir("mcp");
        let app = Arc::new(
            App::new_with_paths(superviser_core::paths::Paths::at(&dir), false).unwrap(),
        );
        let proj_dir = dir.join("proj");
        std::fs::create_dir_all(&proj_dir).unwrap();
        let proj = superviser_core::project::Project::new(proj_dir);
        app.settings.lock().unwrap().projects.push(proj.clone());

        // Missing or wrong-endpoint token is rejected with 401.
        let pr_tok = app.mcp_caps.issue(
            McpEndpointKind::Pr,
            &proj.id,
            AcpBackend::Claude,
            1,
            Some("sess-1"),
            true,
        );
        let list_req = serde_json::to_vec(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/list"
        }))
        .unwrap();
        let (status, _) = handle_automations_mcp_jsonrpc(
            &app,
            Some(&proj.id),
            "/automations/mcp",
            Some(&pr_tok),
            &list_req,
        )
        .await;
        assert_eq!(status, 401);

        // Valid Automations capability token works for tools/list and CRUD.
        let tok = app.mcp_caps.issue(
            McpEndpointKind::Automations,
            &proj.id,
            AcpBackend::Claude,
            1,
            Some("sess-1"),
            true,
        );
        let (status, body) = handle_automations_mcp_jsonrpc(
            &app,
            Some(&proj.id),
            "/automations/mcp",
            Some(&tok),
            &list_req,
        )
        .await;
        assert_eq!(status, 200);
        let tools = body.unwrap()["result"]["tools"].as_array().unwrap().len();
        assert_eq!(tools, ALL_AUTOMATION_TOOL_NAMES.len());

        let create_req = serde_json::to_vec(&json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": TOOL_AUTOMATION_CREATE,
                "arguments": {
                    "name": "Nightly audit",
                    "prompt": "Check for clippy warnings.",
                    "schedule_type": "daily",
                    "time": "22:00"
                }
            }
        }))
        .unwrap();
        // Unapproved mutating MCP tool call must be refused (fail-closed).
        let (status, body) = handle_automations_mcp_jsonrpc(
            &app,
            Some(&proj.id),
            "/automations/mcp",
            Some(&tok),
            &create_req,
        )
        .await;
        assert_eq!(status, 200);
        let unapproved = body.unwrap();
        assert_eq!(unapproved["result"]["isError"], true);
        assert!(app.automations.list_for_project(&proj.id).is_empty());

        // With an explicit host approval grant, the same MCP call succeeds.
        app.mcp_caps.record_approval(
            &proj.id,
            "sess-1",
            TOOL_AUTOMATION_CREATE,
            Some(&proj.id),
            true,
        );
        let (status, body) = handle_automations_mcp_jsonrpc(
            &app,
            Some(&proj.id),
            "/automations/mcp",
            Some(&tok),
            &create_req,
        )
        .await;
        assert_eq!(status, 200);
        let res_body = body.unwrap();
        assert_eq!(res_body["result"]["isError"], false);
        let list = app.automations.list_for_project(&proj.id);
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].name, "Nightly audit");
        assert!(matches!(list[0].created_by, AutomationCreator::Agent { .. }));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn builtin_cross_project_automation_mutations_require_and_accept_explicit_approval() {
        let dir = temp_dir("builtin-cross-proj");
        let app = Arc::new(
            App::new_with_paths(superviser_core::paths::Paths::at(&dir), false).unwrap(),
        );
        let proj_a_dir = dir.join("proj-a");
        let proj_b_dir = dir.join("proj-b");
        std::fs::create_dir_all(&proj_a_dir).unwrap();
        std::fs::create_dir_all(&proj_b_dir).unwrap();

        let mut proj_a = superviser_core::project::Project::new(proj_a_dir);
        proj_a.approvals = superviser_core::project::Approvals::Never;
        let proj_b = superviser_core::project::Project::new(proj_b_dir);
        {
            let mut s = app.settings.lock().unwrap();
            s.projects.push(proj_a.clone());
            s.projects.push(proj_b.clone());
        }

        let ctx = AutomationToolContext {
            project_id: proj_a.id.clone(),
            session_id: "builtin-sess-a".into(),
            harness: "builtin".into(),
            model_id: None,
            from_mcp: false,
            trusted_host_client: true,
            read_only: false,
        };

        let create_args = json!({
            "project_id": proj_b.id,
            "name": "Cross-project audit",
            "prompt": "Check tests",
            "schedule_type": "daily",
            "time": "09:00"
        });

        // 1. Unapproved cross-project automation_create under Approvals::Never MUST fail closed.
        assert!(
            execute_automation_tool(&app, &ctx, TOOL_AUTOMATION_CREATE, &create_args)
                .await
                .is_err()
        );
        assert!(app.automations.list_for_project(&proj_b.id).is_empty());

        // 2. Explicit user approval via built-in Chats::answer_with_scope allows one call.
        app.chats.record_pending_approval_for_test(
            &proj_a.id,
            &ctx.session_id,
            "call-auto-create",
            TOOL_AUTOMATION_CREATE,
            &create_args.to_string(),
        );
        app.chats.answer_with_scope(
            &ctx.session_id,
            "call-auto-create",
            true,
            crate::agent::ApprovalScope::Once,
        );
        let created_out = execute_automation_tool(&app, &ctx, TOOL_AUTOMATION_CREATE, &create_args)
            .await
            .unwrap();
        assert!(created_out.contains("Cross-project audit"));
        let list_b = app.automations.list_for_project(&proj_b.id);
        assert_eq!(list_b.len(), 1);
        let auto_id = list_b[0].id.clone();

        // Single-use grant is consumed; second unapproved call fails closed.
        assert!(
            execute_automation_tool(&app, &ctx, TOOL_AUTOMATION_CREATE, &create_args)
                .await
                .is_err()
        );

        // 3. Cross-project automation_update resolves target project from automation ID.
        let update_args = json!({
            "id": auto_id,
            "enabled": false
        });
        assert!(
            execute_automation_tool(&app, &ctx, TOOL_AUTOMATION_UPDATE, &update_args)
                .await
                .is_err()
        );
        app.chats.record_pending_approval_for_test(
            &proj_a.id,
            &ctx.session_id,
            "call-auto-update",
            TOOL_AUTOMATION_UPDATE,
            &update_args.to_string(),
        );
        app.chats.answer_with_scope(
            &ctx.session_id,
            "call-auto-update",
            true,
            crate::agent::ApprovalScope::Once,
        );
        execute_automation_tool(&app, &ctx, TOOL_AUTOMATION_UPDATE, &update_args)
            .await
            .unwrap();
        assert!(!app.automations.get(&auto_id).unwrap().enabled);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pre_check_command_sanitizes_and_clears_on_empty() {
        assert_eq!(sanitize_pre_check_command(Some("   \n  ")), None);
        assert_eq!(
            sanitize_pre_check_command(Some("  git fetch \n  git status --porcelain  ")),
            Some("git fetch && git status --porcelain".into())
        );
    }

    #[tokio::test]
    async fn pre_check_command_requires_explicit_approval_even_under_approvals_never() {
        let dir = std::env::temp_dir().join(format!(
            "superviser-auto-precheck-approval-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let root_a = dir.join("proj-a");
        std::fs::create_dir_all(&root_a).unwrap();

        let paths = superviser_core::paths::Paths::at(dir.join("data"));
        let app = Arc::new(App::new_with_paths(paths, false).unwrap());
        let mut proj_a = superviser_core::project::Project::new(root_a);
        proj_a.approvals = superviser_core::project::Approvals::Never;
        app.settings.lock().unwrap().projects.push(proj_a.clone());

        let mcp_ctx = AutomationToolContext {
            project_id: proj_a.id.clone(),
            session_id: "sess-mcp".into(),
            harness: "claude".into(),
            model_id: None,
            from_mcp: true,
            trusted_host_client: true,
            read_only: false,
        };
        let create_with_precheck = json!({
            "name": "Shell precheck",
            "prompt": "Run task",
            "schedule_type": "daily",
            "time": "09:00",
            "pre_check_command": "echo hi"
        });
        assert!(
            execute_automation_tool(&app, &mcp_ctx, TOOL_AUTOMATION_CREATE, &create_with_precheck)
                .await
                .is_err(),
            "same-project MCP automation_create with pre_check_command must require explicit approval under Approvals::Never"
        );

        let builtin_ctx = AutomationToolContext {
            from_mcp: false,
            session_id: "sess-builtin".into(),
            ..mcp_ctx.clone()
        };
        assert!(
            execute_automation_tool(&app, &builtin_ctx, TOOL_AUTOMATION_CREATE, &create_with_precheck)
                .await
                .is_err(),
            "built-in automation_create with pre_check_command must require explicit approval"
        );

        // Recording explicit user approval allows creation.
        app.mcp_caps.record_approval(
            &proj_a.id,
            &mcp_ctx.session_id,
            TOOL_AUTOMATION_CREATE,
            Some(&proj_a.id),
            true,
        );
        execute_automation_tool(&app, &mcp_ctx, TOOL_AUTOMATION_CREATE, &create_with_precheck)
            .await
            .unwrap();

        let _ = std::fs::remove_dir_all(&dir);
    }
}
