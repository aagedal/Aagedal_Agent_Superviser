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
            Self::Claude => "Claude Pro / Max / Ultra",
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

/// One rolling quota/usage window (e.g. 5-hour burst limit or 7-day weekly limit).
#[derive(Debug, Clone, PartialEq)]
pub struct UsageWindow {
    /// Short label for UI display (e.g. `"5-hour"`, `"Weekly"`, or a model-group bucket name).
    pub label: String,
    /// Remaining allowance percentage (`0.0..=100.0`).
    pub remaining_pct: f32,
    /// Optional Unix timestamp (seconds) when this window resets.
    pub resets_at_unix: Option<i64>,
    /// Optional reset countdown in seconds supplied directly by the provider.
    pub resets_in_secs: Option<u64>,
}

impl UsageWindow {
    /// Remaining percentage rounded to `0..=100`.
    pub fn remaining_rounded(&self) -> u8 {
        self.remaining_pct.clamp(0.0, 100.0).round() as u8
    }

    /// Formats a compact human-readable reset countdown (e.g. `"resets in 2h 15m"`).
    pub fn format_reset(&self, now_unix: i64) -> Option<String> {
        let secs = if let Some(at) = self.resets_at_unix {
            let delta = at.saturating_sub(now_unix);
            if delta <= 0 {
                return Some("resets soon".into());
            }
            delta as u64
        } else {
            self.resets_in_secs?
        };
        Some(format_reset_countdown(secs))
    }
}

/// Subscription quota / usage-limit snapshot for an external [`SubscriptionProvider`].
#[derive(Debug, Clone, PartialEq)]
pub struct ProviderUsageLimits {
    pub provider: SubscriptionProvider,
    /// Optional detected plan/tier label (e.g. `"Claude Ultra"`, `"Claude Max"`, `"ChatGPT Pro"`).
    pub plan_label: Option<String>,
    /// True when the account is known to be on a plan with no 5-hour cap (e.g. Claude Ultra).
    pub no_five_hour_limit: bool,
    /// Rolling 5-hour window (`None` on plans without a 5-hour cap such as Claude Ultra).
    pub five_hour: Option<UsageWindow>,
    /// Rolling 7-day weekly window.
    pub weekly: Option<UsageWindow>,
    /// Additional provider-specific quota buckets (e.g. Antigravity model-group quotas).
    pub extra_windows: Vec<UsageWindow>,
    /// Optional status note when live quota data isn't exposed via a standalone API.
    pub note: Option<String>,
    /// Unix timestamp (seconds) when this snapshot was fetched.
    pub fetched_at_unix: i64,
}

impl ProviderUsageLimits {
    pub fn has_limits(&self) -> bool {
        self.five_hour.is_some() || self.weekly.is_some() || !self.extra_windows.is_empty()
    }

    /// Lowest remaining percentage across all active windows (for at-a-glance badges/color).
    pub fn lowest_remaining_pct(&self) -> Option<f32> {
        let mut min_val: Option<f32> = None;
        for w in self
            .five_hour
            .iter()
            .chain(self.weekly.iter())
            .chain(self.extra_windows.iter())
        {
            let pct = w.remaining_pct.clamp(0.0, 100.0);
            min_val = Some(match min_val {
                Some(cur) => cur.min(pct),
                None => pct,
            });
        }
        min_val
    }

    /// Compact toolbar suffix showing remaining allowance (e.g. `"5h 63% · 7d 74%"` or `"7d 74%"` on Claude Ultra).
    pub fn compact_toolbar_summary(&self) -> Option<String> {
        match (&self.five_hour, &self.weekly) {
            (Some(h), Some(w)) => Some(format!(
                "5h {}% · 7d {}%",
                h.remaining_rounded(),
                w.remaining_rounded()
            )),
            (None, Some(w)) => Some(format!("7d {}%", w.remaining_rounded())),
            (Some(h), None) => Some(format!("5h {}%", h.remaining_rounded())),
            (None, None) => self
                .lowest_remaining_pct()
                .map(|pct| format!("{}% left", pct.round() as u8)),
        }
    }

    /// Like [`Self::compact_toolbar_summary`], but a used-up window shows how long until it
    /// resets instead of `0%` (e.g. `"5h ⏸ 1h 23m · 7d 74%"`).
    pub fn compact_toolbar_summary_at(&self, now_unix: i64) -> Option<String> {
        let part = |prefix: &str, w: &UsageWindow| match w.format_reset(now_unix) {
            Some(reset) if w.remaining_pct < 1.0 => {
                let left = reset.strip_prefix("resets in ").unwrap_or("soon");
                format!("{prefix} ⏸ {left}")
            }
            _ => format!("{prefix} {}%", w.remaining_rounded()),
        };
        match (&self.five_hour, &self.weekly) {
            (Some(h), Some(w)) => Some(format!("{} · {}", part("5h", h), part("7d", w))),
            (None, Some(w)) => Some(part("7d", w)),
            (Some(h), None) => Some(part("5h", h)),
            (None, None) => self.compact_toolbar_summary(),
        }
    }

    /// Multi-detail summary suitable for tooltips on provider switcher pills or the toolbar button.
    pub fn tooltip_summary(&self, now_unix: i64) -> Option<String> {
        if !self.has_limits() {
            return self.note.clone();
        }
        let mut parts = Vec::new();
        if let Some(plan) = &self.plan_label {
            parts.push(plan.clone());
        }
        if let Some(h) = &self.five_hour {
            let mut s = format!("5h: {}% left", h.remaining_rounded());
            if let Some(r) = h.format_reset(now_unix) {
                s.push_str(&format!(" ({r})"));
            }
            parts.push(s);
        }
        if let Some(w) = &self.weekly {
            let mut s = format!("Weekly: {}% left", w.remaining_rounded());
            if let Some(r) = w.format_reset(now_unix) {
                s.push_str(&format!(" ({r})"));
            }
            parts.push(s);
        }
        if self.five_hour.is_none() && self.weekly.is_none() {
            for b in self.extra_windows.iter().take(3) {
                let mut s = format!("{}: {}% left", b.label, b.remaining_rounded());
                if let Some(r) = b.format_reset(now_unix) {
                    s.push_str(&format!(" ({r})"));
                }
                parts.push(s);
            }
        }
        Some(parts.join(" · "))
    }
}

fn format_reset_countdown(secs: u64) -> String {
    if secs < 60 {
        return "resets soon".into();
    }
    let days = secs / 86_400;
    let hours = (secs % 86_400) / 3_600;
    let mins = (secs % 3_600) / 60;
    if days > 0 {
        if hours > 0 {
            format!("resets in {days}d {hours}h")
        } else {
            format!("resets in {days}d")
        }
    } else if hours > 0 {
        if mins > 0 {
            format!("resets in {hours}h {mins}m")
        } else {
            format!("resets in {hours}h")
        }
    } else {
        format!("resets in {mins}m")
    }
}

fn now_unix_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

/// Parses an RFC-3339 timestamp (e.g. `"2026-12-06T04:59:59.123456+00:00"` or `"...Z"`)
/// into Unix epoch seconds without requiring extra parser features.
pub fn parse_rfc3339_unix(raw: &str) -> Option<i64> {
    let s = raw.trim();
    let (date_part, rest) = s.split_once(['T', 't', ' '])?;
    let mut d_it = date_part.split('-');
    let year: i64 = d_it.next()?.parse().ok()?;
    let month: u32 = d_it.next()?.parse().ok()?;
    let day: u32 = d_it.next()?.parse().ok()?;
    if d_it.next().is_some()
        || !(1..=9999).contains(&year)
        || !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
    {
        return None;
    }

    // Split timezone suffix (`Z`, `+HH:MM`, `-HH:MM`).
    let (time_part, tz_offset_secs): (&str, i64) = if let Some(t) = rest.strip_suffix(['Z', 'z']) {
        (t, 0)
    } else {
        let idx = rest.rfind(['+', '-'])?;
        let sign: i64 = if &rest[idx..=idx] == "+" { 1 } else { -1 };
        let tz = &rest[idx + 1..];
        let (zh, zm) = tz.split_once(':')?;
        let hours: i64 = zh.parse().ok()?;
        let mins: i64 = zm.parse().ok()?;
        if !(0..=23).contains(&hours) || !(0..=59).contains(&mins) {
            return None;
        }
        (&rest[..idx], sign * (hours * 3600 + mins * 60))
    };

    let main_time = time_part.split('.').next()?;
    let mut t_it = main_time.split(':');
    let hour: i64 = t_it.next()?.parse().ok()?;
    let min: i64 = t_it.next()?.parse().ok()?;
    let sec: i64 = t_it.next().unwrap_or("0").parse().ok()?;
    if !(0..=23).contains(&hour) || !(0..=59).contains(&min) || !(0..=60).contains(&sec) {
        return None;
    }

    // Howard Hinnant's civil-from-days inverse (days since 1970-01-01).
    let y = year - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = (y - era * 400) as u64;
    let m = month as u64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + (day as u64) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era.checked_mul(146_097)?.checked_add(doe as i64)?.checked_sub(719_468)?;

    days.checked_mul(86_400)?
        .checked_add(hour.checked_mul(3_600)?)?
        .checked_add(min.checked_mul(60)?)?
        .checked_add(sec)?
        .checked_sub(tz_offset_secs)
}

fn format_claude_plan_label(raw: &str) -> Option<String> {
    let lower = raw.trim().to_ascii_lowercase();
    if lower.is_empty() || lower.contains('@') {
        return None;
    }
    if lower.contains("ultra") {
        Some("Claude Ultra".into())
    } else if lower.contains("max") {
        Some("Claude Max".into())
    } else if lower.contains("pro") {
        Some("Claude Pro".into())
    } else if lower.contains("team") {
        Some("Claude Team".into())
    } else if lower.contains("enterprise") {
        Some("Claude Enterprise".into())
    } else {
        None
    }
}

fn format_codex_plan_label(raw: &str) -> Option<String> {
    let lower = raw.trim().to_ascii_lowercase();
    match lower.as_str() {
        "" => None,
        "plus" => Some("ChatGPT Plus".into()),
        "pro" => Some("ChatGPT Pro".into()),
        "team" => Some("ChatGPT Team".into()),
        "business" => Some("ChatGPT Business".into()),
        "enterprise" => Some("ChatGPT Enterprise".into()),
        "education" | "edu" => Some("ChatGPT Edu".into()),
        "free" => Some("ChatGPT Free".into()),
        _ => Some(format!("ChatGPT {}", raw.trim())),
    }
}

/// Parses Anthropic's `/api/oauth/usage` JSON into [`ProviderUsageLimits`].
///
/// Accounts on the **Claude Ultra** plan have no 5-hour rolling cap (only a weekly limit), so
/// `five_hour` is always omitted when the plan is Ultra or when the API returns `five_hour: null`.
pub fn parse_claude_usage_json(
    val: &Value,
    plan_hint: Option<&str>,
    now_unix: i64,
) -> Option<ProviderUsageLimits> {
    let api_plan = val
        .get("subscription_type")
        .or_else(|| val.get("subscriptionType"))
        .or_else(|| val.get("plan"))
        .or_else(|| val.get("plan_type"))
        .and_then(Value::as_str);
    // Ignore email addresses that `probe.detail` may fall back to when `subscriptionType` is absent.
    let safe_hint = plan_hint.filter(|p| !p.contains('@'));
    let combined_plan = api_plan.or(safe_hint);
    let plan_label = combined_plan.and_then(format_claude_plan_label);
    let is_ultra = combined_plan
        .is_some_and(|p| p.to_ascii_lowercase().contains("ultra"))
        || safe_hint.is_some_and(|p| p.to_ascii_lowercase().contains("ultra"));

    let parse_bucket = |obj: &Value, label: &str| -> Option<UsageWindow> {
        let util = obj.get("utilization").and_then(Value::as_f64)? as f32;
        if !util.is_finite() {
            return None;
        }
        let resets_at_unix = obj
            .get("resets_at")
            .and_then(Value::as_str)
            .and_then(parse_rfc3339_unix);
        Some(UsageWindow {
            label: label.into(),
            remaining_pct: (100.0 - util).clamp(0.0, 100.0),
            resets_at_unix,
            resets_in_secs: None,
        })
    };

    let five_hour = if is_ultra {
        None
    } else {
        val.get("five_hour")
            .filter(|v| v.is_object())
            .and_then(|v| parse_bucket(v, "5-hour"))
    };
    let weekly = val
        .get("seven_day")
        .filter(|v| v.is_object())
        .and_then(|v| parse_bucket(v, "Weekly"));

    if five_hour.is_none() && weekly.is_none() {
        return None;
    }

    Some(ProviderUsageLimits {
        provider: SubscriptionProvider::Claude,
        plan_label,
        no_five_hour_limit: is_ultra || (five_hour.is_none() && weekly.is_some()),
        five_hour,
        weekly,
        extra_windows: Vec::new(),
        note: None,
        fetched_at_unix: now_unix,
    })
}

/// Parses OpenAI Codex `wham/usage` JSON (or local Codex session `rate_limits` JSON) into
/// [`ProviderUsageLimits`], classifying windows dynamically by their window duration.
pub fn parse_codex_usage_json(val: &Value, now_unix: i64) -> Option<ProviderUsageLimits> {
    let plan_label = val
        .get("plan_type")
        .or_else(|| val.get("planType"))
        .and_then(Value::as_str)
        .and_then(format_codex_plan_label);

    let rl = val
        .get("rate_limit")
        .or_else(|| val.get("rate_limits"))
        .filter(|v| v.is_object())
        .unwrap_or(val);

    let mut five_hour: Option<UsageWindow> = None;
    let mut weekly: Option<UsageWindow> = None;
    let mut extra_windows: Vec<UsageWindow> = Vec::new();

    for key in [
        "primary_window",
        "secondary_window",
        "primary",
        "secondary",
    ] {
        let Some(w) = rl.get(key).filter(|v| v.is_object()) else {
            continue;
        };
        let Some(used) = w.get("used_percent").and_then(Value::as_f64) else {
            continue;
        };
        if !used.is_finite() {
            continue;
        }
        let window_secs = w
            .get("limit_window_seconds")
            .and_then(Value::as_u64)
            .or_else(|| {
                w.get("window_minutes")
                    .and_then(Value::as_u64)
                    .map(|m| m.saturating_mul(60))
            });
        let resets_in_secs = w
            .get("reset_after_seconds")
            .and_then(Value::as_u64);
        let resets_at_unix = w
            .get("reset_at")
            .or_else(|| w.get("resets_at"))
            .and_then(|v| {
                v.as_i64()
                    .or_else(|| v.as_str().and_then(parse_rfc3339_unix))
            })
            .or_else(|| {
                resets_in_secs
                    .map(|s| now_unix.saturating_add(i64::try_from(s).unwrap_or(i64::MAX)))
            });
        let remaining_pct = (100.0 - used as f32).clamp(0.0, 100.0);

        match window_secs {
            Some(s) if s <= 21_600 => {
                if five_hour.is_none() {
                    five_hour = Some(UsageWindow {
                        label: "5-hour".into(),
                        remaining_pct,
                        resets_at_unix,
                        resets_in_secs,
                    });
                }
            }
            Some(s) if s >= 259_200 => {
                if weekly.is_none() {
                    weekly = Some(UsageWindow {
                        label: "Weekly".into(),
                        remaining_pct,
                        resets_at_unix,
                        resets_in_secs,
                    });
                }
            }
            _ => {
                let fallback_label = if key.starts_with("primary") && five_hour.is_none() {
                    "5-hour"
                } else if weekly.is_none() {
                    "Weekly"
                } else {
                    "Quota"
                };
                if fallback_label == "5-hour" {
                    five_hour = Some(UsageWindow {
                        label: "5-hour".into(),
                        remaining_pct,
                        resets_at_unix,
                        resets_in_secs,
                    });
                } else if fallback_label == "Weekly" {
                    weekly = Some(UsageWindow {
                        label: "Weekly".into(),
                        remaining_pct,
                        resets_at_unix,
                        resets_in_secs,
                    });
                } else {
                    extra_windows.push(UsageWindow {
                        label: fallback_label.into(),
                        remaining_pct,
                        resets_at_unix,
                        resets_in_secs,
                    });
                }
            }
        }
    }

    if five_hour.is_none() && weekly.is_none() && extra_windows.is_empty() {
        return None;
    }

    Some(ProviderUsageLimits {
        provider: SubscriptionProvider::Codex,
        plan_label,
        no_five_hour_limit: five_hour.is_none() && weekly.is_some(),
        five_hour,
        weekly,
        extra_windows,
        note: None,
        fetched_at_unix: now_unix,
    })
}

/// Extracts the most recent active `rate_limits` snapshot from the tail of a Codex session JSONL file.
/// Windows whose `resets_at_unix` is already in the past (`<= now_unix`) are dropped so stale logs
/// never display already-reset quotas as active warnings.
pub fn parse_codex_session_jsonl_usage(tail_text: &str, now_unix: i64) -> Option<ProviderUsageLimits> {
    parse_codex_session_jsonl_usage_with_anchor(tail_text, now_unix, None)
}

fn parse_codex_session_jsonl_usage_with_anchor(
    tail_text: &str,
    now_unix: i64,
    fallback_anchor_unix: Option<i64>,
) -> Option<ProviderUsageLimits> {
    for line in tail_text.lines().rev() {
        let trimmed = line.trim();
        if !trimmed.contains("rate_limits") {
            continue;
        }
        let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        let candidate = val
            .pointer("/payload/rate_limits")
            .or_else(|| val.get("rate_limits"));
        if let Some(rl) = candidate {
            let record_ts = val
                .get("timestamp")
                .or_else(|| val.pointer("/payload/timestamp"))
                .and_then(|v| v.as_i64().or_else(|| v.as_str().and_then(parse_rfc3339_unix)))
                .or(fallback_anchor_unix);
            // Anchor relative `reset_after_seconds` to the record's own timestamp (or file mtime)
            // rather than `now_unix`, so stale historical logs never appear perpetually fresh.
            let anchor = record_ts.unwrap_or(0);
            let Some(mut limits) = parse_codex_usage_json(rl, anchor) else {
                continue;
            };
            limits.fetched_at_unix = now_unix;
            let drop_if_stale = |w: &mut Option<UsageWindow>| {
                if let Some(win) = w.as_mut() {
                    if record_ts.is_none() && win.resets_in_secs.is_some() && win.resets_at_unix == win.resets_in_secs.map(|s| i64::try_from(s).unwrap_or(i64::MAX)) {
                        // Relative-only window with no known timestamp cannot be verified as still active.
                        *w = None;
                        return;
                    }
                    if let Some(at) = win.resets_at_unix {
                        if at <= now_unix {
                            *w = None;
                            return;
                        }
                        if win.resets_in_secs.is_some() {
                            win.resets_in_secs = Some((at - now_unix) as u64);
                        }
                    }
                }
            };
            let had_five_hour = limits.five_hour.is_some();
            drop_if_stale(&mut limits.five_hour);
            drop_if_stale(&mut limits.weekly);
            limits.extra_windows.retain_mut(|win| {
                if record_ts.is_none()
                    && win.resets_in_secs.is_some()
                    && win.resets_at_unix == win.resets_in_secs.map(|s| i64::try_from(s).unwrap_or(i64::MAX))
                {
                    return false;
                }
                if let Some(at) = win.resets_at_unix {
                    if at <= now_unix {
                        return false;
                    }
                    if win.resets_in_secs.is_some() {
                        win.resets_in_secs = Some((at - now_unix) as u64);
                    }
                }
                true
            });
            if had_five_hour {
                limits.no_five_hour_limit = false;
            }
            if limits.has_limits() {
                return Some(limits);
            }
            // The newest rate_limits record in this log has already expired; older records in the
            // same file are strictly older, so stop scanning this file.
            return None;
        }
    }
    None
}

/// Parses `agy usage --json` output into [`ProviderUsageLimits`].
pub fn parse_antigravity_usage_json(val: &Value, now_unix: i64) -> Option<ProviderUsageLimits> {
    let data = val
        .pointer("/command/data")
        .or_else(|| val.get("data"))
        .unwrap_or(val);

    let mut five_hour: Option<UsageWindow> = None;
    let mut weekly: Option<UsageWindow> = None;
    let mut extra_windows: Vec<UsageWindow> = Vec::new();
    let mut seen_labels: std::collections::HashSet<String> = std::collections::HashSet::new();

    let mut collect_bucket = |bucket: &Value, fallback_name: Option<&str>| {
        let remaining_pct = if let Some(frac) = bucket
            .get("remaining_fraction")
            .or_else(|| bucket.get("remainingFraction"))
            .and_then(Value::as_f64)
        {
            let pct = if frac <= 1.0 { frac * 100.0 } else { frac };
            pct as f32
        } else if let Some(rem) = bucket
            .get("remaining_percent")
            .or_else(|| bucket.get("remainingPercent"))
            .and_then(Value::as_f64)
        {
            rem as f32
        } else if let Some(used) = bucket
            .get("used_percent")
            .or_else(|| bucket.get("utilization"))
            .and_then(Value::as_f64)
        {
            (100.0 - used) as f32
        } else {
            return;
        };
        if !remaining_pct.is_finite() {
            return;
        }
        let label = bucket
            .get("label")
            .or_else(|| bucket.get("display_name"))
            .or_else(|| bucket.get("name"))
            .or_else(|| bucket.get("id"))
            .and_then(Value::as_str)
            .or(fallback_name)
            .unwrap_or("Quota")
            .trim()
            .to_string();
        let resets_in_secs = bucket
            .get("reset_in_seconds")
            .or_else(|| bucket.get("resetInSeconds"))
            .and_then(Value::as_u64);
        let resets_at_unix = bucket
            .get("reset_time")
            .or_else(|| bucket.get("resetTime"))
            .or_else(|| bucket.get("resets_at"))
            .and_then(|v| {
                v.as_i64()
                    .or_else(|| v.as_str().and_then(parse_rfc3339_unix))
            })
            .or_else(|| {
                resets_in_secs
                    .map(|s| now_unix.saturating_add(i64::try_from(s).unwrap_or(i64::MAX)))
            });

        let lower = label.to_ascii_lowercase();
        let win = UsageWindow {
            label,
            remaining_pct: remaining_pct.clamp(0.0, 100.0),
            resets_at_unix,
            resets_in_secs,
        };
        if (lower.contains("5h") || lower.contains("5-hour") || lower.contains("five_hour"))
            && five_hour.is_none()
        {
            five_hour = Some(UsageWindow {
                label: "5-hour".into(),
                ..win
            });
        } else if (lower.contains("week") || lower.contains("7d") || lower.contains("seven_day"))
            && weekly.is_none()
        {
            weekly = Some(UsageWindow {
                label: "Weekly".into(),
                ..win
            });
        } else if seen_labels.insert(lower) {
            extra_windows.push(win);
        }
    };

    if let Some(groups) = data.get("groups").and_then(Value::as_array) {
        for group in groups {
            let group_name = group
                .get("label")
                .or_else(|| group.get("name"))
                .or_else(|| group.get("id"))
                .and_then(Value::as_str);
            if let Some(buckets) = group.get("buckets").and_then(Value::as_array) {
                for b in buckets {
                    collect_bucket(b, group_name);
                }
            } else {
                collect_bucket(group, group_name);
            }
        }
    }
    if let Some(buckets) = data.get("buckets").and_then(Value::as_array) {
        for b in buckets {
            collect_bucket(b, None);
        }
    }
    if let Some(five) = data.get("five_hour").filter(|v| v.is_object()) {
        collect_bucket(five, Some("5-hour"));
    }
    if let Some(wk) = data.get("seven_day").or_else(|| data.get("weekly")).filter(|v| v.is_object()) {
        collect_bucket(wk, Some("Weekly"));
    }

    if extra_windows.len() > 4 {
        // Keep the 4 lowest-remaining buckets so constrained quotas are never truncated away.
        extra_windows.sort_by(|a, b| a.remaining_pct.total_cmp(&b.remaining_pct));
        extra_windows.truncate(4);
    }

    if five_hour.is_none() && weekly.is_none() && extra_windows.is_empty() {
        return None;
    }

    let plan_label = data
        .get("plan")
        .or_else(|| data.get("tier"))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(|s| s.trim().to_string());

    Some(ProviderUsageLimits {
        provider: SubscriptionProvider::Antigravity,
        plan_label,
        no_five_hour_limit: false,
        five_hour,
        weekly,
        extra_windows,
        note: None,
        fetched_at_unix: now_unix,
    })
}

fn read_claude_oauth_credentials() -> Option<(String, Option<String>)> {
    let parse_creds = |text: &str| -> Option<(String, Option<String>)> {
        let val: Value = serde_json::from_str(text.trim()).ok()?;
        let oauth = val.get("claudeAiOauth").unwrap_or(&val);
        let token = oauth
            .get("accessToken")
            .or_else(|| oauth.get("access_token"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())?
            .to_string();
        let plan = oauth
            .get("subscriptionType")
            .or_else(|| oauth.get("rateLimitTier"))
            .and_then(Value::as_str)
            .map(str::to_string);
        Some((token, plan))
    };

    // Prefer `~/.claude/.credentials.json` when present (instant, avoids Keychain prompt).
    if let Some(base) = directories::BaseDirs::new() {
        let path = base.home_dir().join(".claude").join(".credentials.json");
        if let Ok(text) = std::fs::read_to_string(path)
            && let Some(parsed) = parse_creds(&text)
        {
            return Some(parsed);
        }
    }

    #[cfg(target_os = "macos")]
    {
        let mut cmd = Command::new("/usr/bin/security");
        cmd.args([
            "find-generic-password",
            "-s",
            "Claude Code-credentials",
            "-w",
        ]);
        if let Some(out) = run_with_timeout(cmd, Duration::from_secs(3))
            && out.status.success()
            && let Some(parsed) = parse_creds(&String::from_utf8_lossy(&out.stdout))
        {
            return Some(parsed);
        }
    }

    None
}

fn codex_home_dir() -> Option<PathBuf> {
    if let Some(v) = std::env::var_os("CODEX_HOME").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(v));
    }
    directories::BaseDirs::new().map(|d| d.home_dir().join(".codex"))
}

fn read_codex_auth_tokens() -> Option<(String, Option<String>)> {
    let path = codex_home_dir()?.join("auth.json");
    let text = std::fs::read_to_string(path).ok()?;
    let val: Value = serde_json::from_str(&text).ok()?;
    let tokens = val.get("tokens").unwrap_or(&val);
    let access_token = tokens
        .get("access_token")
        .or_else(|| tokens.get("accessToken"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?
        .to_string();
    let account_id = tokens
        .get("account_id")
        .or_else(|| tokens.get("accountId"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    Some((access_token, account_id))
}

fn read_latest_codex_session_usage(now_unix: i64) -> Option<ProviderUsageLimits> {
    let sessions_dir = codex_home_dir()?.join("sessions");
    read_latest_codex_session_usage_in(&sessions_dir, now_unix)
}

fn read_latest_codex_session_usage_in(
    sessions_dir: &Path,
    now_unix: i64,
) -> Option<ProviderUsageLimits> {
    use std::io::{Read as _, Seek as _, SeekFrom};
    if !sessions_dir.is_dir() {
        return None;
    }
    // Traverse `sessions/YYYY/MM/DD` newest-first so large histories never exhaust the bounded
    // walk on older date folders before reaching today's session logs.
    let mut stack = vec![sessions_dir.to_path_buf()];
    let mut candidates: Vec<(std::time::SystemTime, PathBuf)> = Vec::new();
    let mut visited = 0usize;
    'walk: while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        let mut subdirs: Vec<(std::ffi::OsString, PathBuf)> = Vec::new();
        for entry in entries.flatten() {
            visited += 1;
            if visited > 512 {
                break 'walk;
            }
            let path = entry.path();
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if meta.is_dir() {
                subdirs.push((entry.file_name(), path));
            } else if path.extension().and_then(|e| e.to_str()) == Some("jsonl") {
                let mtime = meta.modified().unwrap_or(std::time::UNIX_EPOCH);
                candidates.push((mtime, path));
            }
        }
        // Sort ascending before pushing onto the LIFO stack so lexicographically newest folders
        // (e.g. `2026/12/05`) are popped and scanned first.
        subdirs.sort_by(|a, b| a.0.cmp(&b.0));
        for (_, sub) in subdirs {
            stack.push(sub);
        }
    }
    candidates.sort_by_key(|a| std::cmp::Reverse(a.0));
    const MAX_LOG_AGE_SECS: i64 = 7 * 86_400;
    for (mtime, path) in candidates.into_iter().take(5) {
        if let Ok(dur) = mtime.duration_since(std::time::UNIX_EPOCH)
            && now_unix.saturating_sub(dur.as_secs() as i64) > MAX_LOG_AGE_SECS
        {
            continue;
        }
        let Ok(mut file) = std::fs::File::open(&path) else {
            continue;
        };
        let meta = file.metadata().ok();
        let len = meta.as_ref().map(|m| m.len()).unwrap_or(0);
        let mtime_unix = meta
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .and_then(|d| i64::try_from(d.as_secs()).ok());
        const TAIL_BYTES: u64 = 128 * 1024;
        if len > TAIL_BYTES {
            let _ = file.seek(SeekFrom::End(-(TAIL_BYTES as i64)));
        }
        let mut buf = Vec::new();
        if file.take(TAIL_BYTES).read_to_end(&mut buf).is_err() {
            continue;
        }
        let text = String::from_utf8_lossy(&buf);
        if let Some(limits) = parse_codex_session_jsonl_usage_with_anchor(&text, now_unix, mtime_unix) {
            return Some(limits);
        }
    }
    None
}

fn usage_http_client() -> Option<&'static reqwest::Client> {
    static CLIENT: std::sync::OnceLock<Option<reqwest::Client>> = std::sync::OnceLock::new();
    CLIENT
        .get_or_init(|| {
            reqwest::Client::builder()
                .timeout(Duration::from_secs(6))
                .https_only(true)
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .ok()
        })
        .as_ref()
}

/// Fetches current subscription quota/usage limits (5-hour and weekly remaining %) for `provider`.
///
/// Runs asynchronously with short timeouts and fails gracefully (`None`) when credentials or
/// network access are unavailable. Never logs credentials or access tokens.
pub async fn fetch_usage_limits(
    provider: SubscriptionProvider,
    plan_hint: Option<String>,
) -> Option<ProviderUsageLimits> {
    let now_unix = now_unix_secs();

    match provider {
        SubscriptionProvider::Claude => {
            let creds = tokio::task::spawn_blocking(read_claude_oauth_credentials)
                .await
                .ok()
                .flatten()?;
            let (token, cred_plan) = creds;
            let effective_hint = cred_plan.or(plan_hint);
            let client = usage_http_client()?;
            let resp = client
                .get("https://api.anthropic.com/api/oauth/usage")
                .bearer_auth(&token)
                .header("anthropic-beta", "oauth-2025-04-20")
                .header("Accept", "application/json")
                .header("User-Agent", "agent-superviser")
                .send()
                .await
                .ok()?;
            if !resp.status().is_success() {
                return None;
            }
            let val: Value = resp.json().await.ok()?;
            parse_claude_usage_json(&val, effective_hint.as_deref(), now_unix)
        }
        SubscriptionProvider::Codex => {
            if let Some((token, account_id)) =
                tokio::task::spawn_blocking(read_codex_auth_tokens)
                    .await
                    .ok()
                    .flatten()
                && let Some(client) = usage_http_client()
            {
                let mut req = client
                    .get("https://chatgpt.com/backend-api/wham/usage")
                    .bearer_auth(&token)
                    .header("Accept", "application/json")
                    .header("User-Agent", "agent-superviser");
                if let Some(acc) = account_id {
                    req = req.header("ChatGPT-Account-Id", acc);
                }
                if let Ok(resp) = req.send().await
                    && resp.status().is_success()
                    && let Ok(val) = resp.json::<Value>().await
                    && let Some(limits) = parse_codex_usage_json(&val, now_unix)
                {
                    return Some(limits);
                }
            }
            // Offline / fallback: read the latest rate-limit snapshot recorded by Codex CLI.
            tokio::task::spawn_blocking(move || read_latest_codex_session_usage(now_unix))
                .await
                .ok()
                .flatten()
        }
        SubscriptionProvider::Antigravity => {
            tokio::task::spawn_blocking(move || {
                let bin = antigravity::binary()?;
                let mut cmd = Command::new(bin);
                cmd.args(["usage", "--json"]);
                antigravity::sanitize_command_env(&mut cmd);
                let out = run_with_timeout(cmd, Duration::from_secs(8))?;
                if !out.status.success() {
                    return None;
                }
                let val: Value = serde_json::from_slice(&out.stdout).ok()?;
                parse_antigravity_usage_json(&val, now_unix)
            })
            .await
            .ok()
            .flatten()
        }
        SubscriptionProvider::OpenCodeGo => Some(ProviderUsageLimits {
            provider: SubscriptionProvider::OpenCodeGo,
            plan_label: Some("OpenCode Go".into()),
            no_five_hour_limit: false,
            five_hour: None,
            weekly: None,
            extra_windows: Vec::new(),
            note: Some("Check opencode.ai for live 5-hour & weekly Go limits.".into()),
            fetched_at_unix: now_unix,
        }),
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

/// Pinned upstream package versions so `npx` and Linux VM builds never silently pull an
/// unreviewed harness or ACP adapter release. Override via `SUPERVISER_*_ACP_PKG` if needed.
pub const PINNED_CLAUDE_CODE_VERSION: &str = "2.1.358";
pub const PINNED_CLAUDE_ACP_VERSION: &str = "0.120.1";
pub const PINNED_CODEX_CLI_VERSION: &str = "0.180.0";
pub const PINNED_CODEX_ACP_VERSION: &str = "2.16.1";

/// Privacy / telemetry / auto-updater opt-out environment variables applied to external
/// harnesses whenever telemetry opt-out is enabled in Safety settings.
pub const PRIVACY_OPT_OUT_ENV: &[(&str, &str)] = &[
    ("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1"),
    ("DISABLE_TELEMETRY", "1"),
    ("DISABLE_ERROR_REPORTING", "1"),
    ("DISABLE_AUTOUPDATER", "1"),
    ("DO_NOT_TRACK", "1"),
    ("OTEL_SDK_DISABLED", "1"),
    ("CODEX_DISABLE_TELEMETRY", "1"),
    ("OPENCODE_DISABLE_AUTOUPDATE", "1"),
];

fn pinned_acp_package(env_var: &str, default_pkg: &str) -> String {
    std::env::var(env_var)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty() && !s.contains(['\n', '\r', '\0']))
        .unwrap_or_else(|| default_pkg.to_string())
}

/// The npm package an `npx --yes <package>` ACP command runs, if it is one.
pub fn npx_adapter_package(spec: &AcpCommandSpec) -> Option<&str> {
    if !spec.via_npx {
        return None;
    }
    match spec.args.as_slice() {
        [yes, pkg] if yes == "--yes" => Some(pkg.as_str()),
        _ => None,
    }
}

/// npm's npx cache directory for `package` (`<npm cache>/_npx/<hash>`), hashed the way
/// `libnpmexec` does: the first 16 hex digits of the SHA-512 of the package spec as given.
pub fn npx_cache_dir_for(npm_cache: &Path, package: &str) -> PathBuf {
    use sha2::{Digest, Sha512};
    let digest = hex::encode(Sha512::digest(package.as_bytes()));
    npm_cache.join("_npx").join(&digest[..16])
}

fn npm_cache_dir() -> Option<PathBuf> {
    std::env::var_os("npm_config_cache")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| directories::BaseDirs::new().map(|d| d.home_dir().join(".npm")))
}

/// Package name of an npm spec (`@scope/name@1.2.3` → `@scope/name`).
fn npm_package_name(spec: &str) -> &str {
    let search_from = usize::from(spec.starts_with('@'));
    match spec[search_from..].find('@') {
        Some(i) => &spec[..search_from + i],
        None => spec,
    }
}

/// Whether an npx cache install of `package` finished: the package itself is present and every
/// installed dependency directory has its `package.json`. npm writes a package's files before
/// its manifest, so an interrupted install leaves a directory without one, which npx still
/// treats as installed (a truncated 400 MB `claude` binary once made Claude fail to start).
fn npx_install_is_complete(install_dir: &Path, package: &str) -> bool {
    let modules = install_dir.join("node_modules");
    if !modules.join(npm_package_name(package)).join("package.json").is_file() {
        return false;
    }
    let Ok(entries) = std::fs::read_dir(&modules) else {
        return false;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with('.') || !entry.path().is_dir() {
            continue;
        }
        let packages: Vec<PathBuf> = if name.starts_with('@') {
            std::fs::read_dir(entry.path())
                .map(|scoped| scoped.flatten().map(|e| e.path()).filter(|p| p.is_dir()).collect())
                .unwrap_or_default()
        } else {
            vec![entry.path()]
        };
        if packages.iter().any(|p| !p.join("package.json").is_file()) {
            return false;
        }
    }
    true
}

/// The executable entry of an installed npm package: its `bin` (the one named after the
/// package when there are several), resolved inside `node_modules/<name>`.
fn installed_package_bin(install_dir: &Path, package: &str) -> Option<PathBuf> {
    let name = npm_package_name(package);
    let pkg_dir = install_dir.join("node_modules").join(name);
    let manifest: Value =
        serde_json::from_slice(&std::fs::read(pkg_dir.join("package.json")).ok()?).ok()?;
    let rel = match manifest.get("bin")? {
        Value::String(s) => s.clone(),
        Value::Object(bins) => {
            let short = name.rsplit('/').next().unwrap_or(name);
            bins.get(short)
                .or_else(|| bins.values().next())?
                .as_str()?
                .to_string()
        }
        _ => return None,
    };
    let bin = pkg_dir.join(rel);
    bin.is_file().then_some(bin)
}

/// Whether [`prepare_npx_adapter`] will have to download `spec`'s adapter (missing or broken).
pub fn npx_adapter_needs_install(spec: &AcpCommandSpec) -> bool {
    let Some(package) = npx_adapter_package(spec) else {
        return false;
    };
    npm_cache_dir().is_none_or(|cache| {
        !npx_install_is_complete(&npx_cache_dir_for(&cache, package), package)
    })
}

/// Makes sure the pinned `npx` ACP adapter in `spec` is fully installed in npm's npx cache,
/// installing it (outside any sandbox) when missing or left half-installed, and returns a
/// command that runs the installed adapter directly, without `npx`. Other specs come back as is.
///
/// The macOS Seatbelt profile keeps `~/.npm/_npx` read-only so a harness cannot rewrite the
/// tools it runs. That stops `npx` from installing a newly pinned adapter inside it (EPERM,
/// which npm reports as "root-owned files"), and even with the adapter cached, `npx` itself
/// stalls in the sandbox before starting it. Blocks while npm downloads (a few hundred MB for
/// Claude's, once).
pub fn prepare_npx_adapter(spec: &AcpCommandSpec) -> anyhow::Result<AcpCommandSpec> {
    use anyhow::Context as _;
    let Some(package) = npx_adapter_package(spec) else {
        return Ok(spec.clone());
    };
    let cache = npm_cache_dir().ok_or_else(|| anyhow::anyhow!("no home directory for npm's cache"))?;
    let install_dir = npx_cache_dir_for(&cache, package);
    if npx_install_is_complete(&install_dir, package) {
        return direct_adapter_command(&install_dir, package);
    }
    if install_dir.exists() {
        tracing::warn!("removing incomplete npx install of {package} at {}", install_dir.display());
        std::fs::remove_dir_all(&install_dir)
            .with_context(|| format!("removing incomplete {}", install_dir.display()))?;
    }
    // `--package <spec>` hashes to the same cache directory as `npx --yes <spec>`; `node -e ""`
    // installs without running the adapter.
    let output = std::process::Command::new(&spec.program)
        .args(["--yes", "--package", package, "--", "node", "-e", ""])
        .env("PATH", seatbelt::login_path())
        .stdin(std::process::Stdio::null())
        .output()
        .with_context(|| format!("running {} to install {package}", spec.program.display()))?;
    if !output.status.success() || !npx_install_is_complete(&install_dir, package) {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let tail: Vec<&str> = stderr.lines().filter(|l| !l.trim().is_empty()).rev().take(6).collect();
        anyhow::bail!(
            "Couldn't install {package} with npx ({}): {}",
            output.status,
            tail.into_iter().rev().collect::<Vec<_>>().join(" / ")
        );
    }
    direct_adapter_command(&install_dir, package)
}

fn direct_adapter_command(install_dir: &Path, package: &str) -> anyhow::Result<AcpCommandSpec> {
    let bin = installed_package_bin(install_dir, package)
        .ok_or_else(|| anyhow::anyhow!("{package} is installed but declares no runnable bin"))?;
    // npm bins are usually `#!/usr/bin/env node` scripts; run those with node explicitly so a
    // sanitized PATH can't miss it. Anything else (a native launcher) runs as is.
    let is_node_script = std::fs::read(&bin)
        .map(|b| b.starts_with(b"#!") && b.iter().take(128).copied().collect::<Vec<_>>().windows(4).any(|w| w == b"node"))
        .unwrap_or(false);
    let display = format!("{package} (installed)");
    if is_node_script {
        let node = seatbelt::find_binary("node")
            .ok_or_else(|| anyhow::anyhow!("node was not found to run {package}"))?;
        Ok(AcpCommandSpec {
            program: node,
            args: vec![bin.display().to_string()],
            display,
            via_npx: false,
        })
    } else {
        Ok(AcpCommandSpec {
            program: bin,
            args: Vec::new(),
            display,
            via_npx: false,
        })
    }
}

/// Resolves the stdio ACP command for `provider` (native binary or pinned official ACP npm adapter).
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
            // Fall back to a pinned official ACP adapter via `npx` when Claude CLI is installed.
            cli_binary(provider)?;
            let npx = seatbelt::find_binary("npx")?;
            let pkg = pinned_acp_package(
                "SUPERVISER_CLAUDE_ACP_PKG",
                &format!("@agentclientprotocol/claude-agent-acp@{PINNED_CLAUDE_ACP_VERSION}"),
            );
            Some(AcpCommandSpec {
                program: npx,
                args: vec!["--yes".into(), pkg.clone()],
                display: format!("npx --yes {pkg}"),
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
            // Fall back to a pinned official ACP adapter via `npx` when Codex CLI is installed.
            cli_binary(provider)?;
            let npx = seatbelt::find_binary("npx")?;
            let pkg = pinned_acp_package(
                "SUPERVISER_CODEX_ACP_PKG",
                &format!("@agentclientprotocol/codex-acp@{PINNED_CODEX_ACP_VERSION}"),
            );
            Some(AcpCommandSpec {
                program: npx,
                args: vec!["--yes".into(), pkg.clone()],
                display: format!("npx --yes {pkg}"),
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

pub(crate) fn is_localhost_url(url: &str) -> bool {
    let Ok(parsed) = reqwest::Url::parse(url.trim()) else {
        return false;
    };
    if !matches!(parsed.scheme(), "http" | "https") {
        return false;
    }
    matches!(
        parsed.host_str().map(|h| h.to_ascii_lowercase()).as_deref(),
        Some("localhost" | "127.0.0.1" | "[::1]" | "::1")
    )
}

/// Applies privacy/telemetry/auto-updater opt-out environment variables onto `cmd`.
pub fn apply_privacy_env(cmd: &mut Command, disable_telemetry: bool) {
    if disable_telemetry {
        for &(k, v) in PRIVACY_OPT_OUT_ENV {
            cmd.env(k, v);
        }
    }
}

/// Routes outbound HTTP/HTTPS requests from `cmd` through Agent Superviser's zero-MITM
/// CONNECT egress proxy (`proxy_url`, e.g. `http://127.0.0.1:<port>`), keeping loopback direct.
pub fn apply_egress_proxy_env(cmd: &mut Command, proxy_url: &str) {
    cmd.env("HTTP_PROXY", proxy_url)
        .env("HTTPS_PROXY", proxy_url)
        .env("http_proxy", proxy_url)
        .env("https_proxy", proxy_url)
        .env("NO_PROXY", "127.0.0.1,localhost,::1")
        .env("no_proxy", "127.0.0.1,localhost,::1");
}

/// Prepares environment variables for running `provider` as a supervised cloud/subscription harness
/// with telemetry opt-out enabled by default.
pub fn sanitize_command_env(provider: SubscriptionProvider, cmd: &mut Command) {
    sanitize_command_env_with_options(provider, cmd, true, false);
}

/// Prepares environment variables for running `provider` as a supervised cloud/subscription harness.
///
/// When `clear_ambient_env` is `true` (used for Model 1.5 Seatbelt launches), clears the parent
/// process environment first and restores only [`seatbelt::KEPT_ENVIRONMENT`] so unrelated host
/// secrets (`AWS_*`, `GITHUB_TOKEN`, etc.) never leak into the external harness.
pub fn sanitize_command_env_with_options(
    provider: SubscriptionProvider,
    cmd: &mut Command,
    disable_telemetry: bool,
    clear_ambient_env: bool,
) {
    if clear_ambient_env {
        cmd.env_clear();
        for key in seatbelt::KEPT_ENVIRONMENT {
            if let Some(value) = std::env::var_os(key) {
                cmd.env(key, value);
            }
        }
        // Preserve explicit `CODEX_HOME` if the user configured a non-default Codex dir.
        if provider == SubscriptionProvider::Codex
            && let Some(v) = std::env::var_os("CODEX_HOME").filter(|v| !v.is_empty())
        {
            cmd.env("CODEX_HOME", v);
        }
    }
    match provider {
        SubscriptionProvider::Antigravity => {
            antigravity::sanitize_command_env(cmd);
        }
        SubscriptionProvider::Claude => {
            for key in [
                "CLAUDECODE",
                "CLAUDE_CODE_ENTRYPOINT",
                "CLAUDE_CODE_SSE_PORT",
            ] {
                cmd.env_remove(key);
            }
            if !disable_telemetry {
                cmd.env_remove("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC");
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
    apply_privacy_env(cmd, disable_telemetry);
}

/// Returns the host-home auth/config paths that must be carved out for `provider` when running
/// under macOS Seatbelt ("Model 1.5") so the harness can authenticate without seeing any other
/// agent's credentials, `~/Documents`, `~/Desktop`, `~/.ssh`, or `~/.aws`.
pub fn provider_seatbelt_rw_paths(provider: SubscriptionProvider) -> Vec<PathBuf> {
    let Some(home) = directories::BaseDirs::new().map(|d| d.home_dir().to_path_buf()) else {
        return Vec::new();
    };
    match provider {
        SubscriptionProvider::Claude => vec![home.join(".claude"), home.join(".claude.json")],
        SubscriptionProvider::Codex => vec![codex_home_dir().unwrap_or_else(|| home.join(".codex"))],
        SubscriptionProvider::Antigravity => vec![
            home.join(".gemini"),
            home.join(".config/antigravity"),
            home.join("Library/Application Support/Antigravity"),
        ],
        SubscriptionProvider::OpenCodeGo => vec![
            home.join(".config/opencode"),
            home.join(".local/share/opencode"),
            home.join(".local/state/opencode"),
        ],
    }
}

/// Whether `provider` requires macOS Keychain Mach services for OAuth on macOS Seatbelt fallback.
pub fn provider_requires_keychain(provider: SubscriptionProvider) -> bool {
    matches!(
        provider,
        SubscriptionProvider::Claude | SubscriptionProvider::Antigravity
    )
}

/// Recorded SHA-256 fingerprint for a host harness binary (persisted to detect silent updates or
/// tampering between runs).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BinaryDigestRecord {
    pub path: String,
    pub sha256: String,
    pub first_seen_unix: i64,
    pub last_seen_unix: i64,
}

/// Alert emitted when a host external harness binary's SHA-256 digest changes unexpectedly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BinaryDriftAlert {
    pub provider: SubscriptionProvider,
    pub binary_path: PathBuf,
    pub previous_sha256: String,
    pub current_sha256: String,
}

fn sha256_file_hex(path: &Path) -> Option<String> {
    use sha2::{Digest, Sha256};
    use std::io::Read;
    let mut file = std::fs::File::open(path).ok()?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf).ok()?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Some(hex::encode(hasher.finalize()))
}

/// Computes the SHA-256 of `binary` (following symlinks) and compares it against the last seen
/// digest stored in `<paths.data>/harness-digests.json`. Returns `Some(BinaryDriftAlert)` when
/// the binary has changed since the previous launch so the app can warn the user in Safety.
pub fn check_and_record_binary_digest(
    paths: &Paths,
    provider: SubscriptionProvider,
    binary: &Path,
) -> Option<BinaryDriftAlert> {
    let resolved = std::fs::canonicalize(binary).unwrap_or_else(|_| binary.to_path_buf());
    let current_sha = sha256_file_hex(&resolved)?;
    let store_path = paths.data.join("harness-digests.json");
    let mut records: std::collections::BTreeMap<String, BinaryDigestRecord> =
        std::fs::read(&store_path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();

    let key = provider.id().to_string();
    let now = now_unix_secs();
    let resolved_str = resolved.display().to_string();
    let alert = match records.get_mut(&key) {
        Some(prev) if prev.sha256 != current_sha => {
            let alert = BinaryDriftAlert {
                provider,
                binary_path: resolved,
                previous_sha256: prev.sha256.clone(),
                current_sha256: current_sha.clone(),
            };
            prev.path = resolved_str;
            prev.sha256 = current_sha;
            prev.last_seen_unix = now;
            Some(alert)
        }
        Some(prev) => {
            prev.path = resolved_str;
            prev.last_seen_unix = now;
            None
        }
        None => {
            records.insert(
                key,
                BinaryDigestRecord {
                    path: resolved_str,
                    sha256: current_sha,
                    first_seen_unix: now,
                    last_seen_unix: now,
                },
            );
            None
        }
    };
    if let Ok(json) = serde_json::to_vec_pretty(&records) {
        let _ = write_private(&store_path, &json);
    }
    alert
}

pub(crate) fn run_with_timeout(mut cmd: Command, timeout: Duration) -> Option<std::process::Output> {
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
    let (stdout_tx, stdout_rx) = std::sync::mpsc::channel();
    let (stderr_tx, stderr_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(pipe) = stdout_pipe {
            let _ = pipe.take(MAX_CAPTURE_BYTES).read_to_end(&mut buf);
        }
        let _ = stdout_tx.send(buf);
    });
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(pipe) = stderr_pipe {
            let _ = pipe.take(MAX_CAPTURE_BYTES).read_to_end(&mut buf);
        }
        let _ = stderr_tx.send(buf);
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
    // Guard against a background grandchild inheriting stdout/stderr after the direct child exits:
    // wait up to the remaining deadline without signaling a possibly-recycled PID after `try_wait`
    // has already reaped the direct child.
    let recv_bounded = |rx: std::sync::mpsc::Receiver<Vec<u8>>| -> Vec<u8> {
        let rem = deadline
            .saturating_duration_since(Instant::now())
            .max(Duration::from_millis(100));
        rx.recv_timeout(rem).unwrap_or_default()
    };
    let stdout = recv_bounded(stdout_rx);
    let stderr = recv_bounded(stderr_rx);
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
        (AuthState::Unknown, None)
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
    if combined.contains("not logged in")
        || combined.contains("logged out")
        || combined.contains("not authenticated")
        || combined.contains("unauthenticated")
        || combined.contains("expired")
    {
        return AuthState::SignedOut;
    }
    if !success {
        return AuthState::Unknown;
    }
    let out_lower = stdout.to_ascii_lowercase();
    if out_lower.contains("opencode-go") || out_lower.contains("opencode go") {
        AuthState::SignedIn
    } else {
        AuthState::SignedOut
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

fn strip_ansi_escapes(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' && chars.peek() == Some(&'[') {
            chars.next();
            for next in chars.by_ref() {
                if ('@'..='~').contains(&next) {
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// Parses `opencode models` stdout and extracts `opencode-go/<model-id>` entries.
pub fn parse_opencode_go_models_output(stdout: &str) -> Vec<DiscoveredModel> {
    let mut out = Vec::new();
    for line in stdout.lines() {
        let cleaned = strip_ansi_escapes(line);
        let token = cleaned.split_whitespace().next().unwrap_or("").trim();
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

/// Invocations tried in order to list `opencode-go/*` models across OpenCode 2.x and 1.x.
///
/// OpenCode 2.x rejects a positional provider argument (`opencode models opencode-go` fails with
/// `Unexpected positional argument`), so we run `opencode models` first with
/// `OPENCODE_CONFIG_CONTENT` enabling `opencode-go`, fall back to `--standalone` (in case a
/// background service ignored the env override), and finally fall back to the 1.x positional arg.
const OPENCODE_GO_MODELS_CONFIG: &str = r#"{"enabled_providers":["opencode-go"]}"#;

fn probe_opencode_go_models_with_binary(bin: &Path) -> Vec<DiscoveredModel> {
    const ATTEMPTS: &[(&[&str], bool)] = &[
        (&["models"], true),
        (&["models", "--standalone"], true),
        (&["models", "opencode-go"], false),
    ];
    let overall_deadline = Instant::now() + PROBE_TIMEOUT;
    for &(args, with_config) in ATTEMPTS {
        let remaining = overall_deadline.saturating_duration_since(Instant::now());
        if remaining < Duration::from_millis(200) {
            break;
        }
        let mut cmd = Command::new(bin);
        cmd.args(args);
        sanitize_command_env(SubscriptionProvider::OpenCodeGo, &mut cmd);
        if with_config {
            cmd.env("OPENCODE_CONFIG_CONTENT", OPENCODE_GO_MODELS_CONFIG);
        }
        let Some(out) = run_with_timeout(cmd, remaining) else {
            // Timed out — don't stall another 20s retrying a hung CLI.
            break;
        };
        if !out.status.success() {
            continue;
        }
        let models = parse_opencode_go_models_output(&String::from_utf8_lossy(&out.stdout));
        if !models.is_empty() {
            return models;
        }
    }
    Vec::new()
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
        SubscriptionProvider::OpenCodeGo => probe_opencode_go_models_with_binary(&bin),
        SubscriptionProvider::Claude | SubscriptionProvider::Codex => Vec::new(),
    }
}

use crate::managed::shell_quote;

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
             echo 'Signing in to Claude Code (Claude Pro / Max / Ultra subscription)...'\n\
             echo\n\
             {quoted} auth login\n\
             rc=$?\n\
             echo\n\
             if [ \"$rc\" -eq 0 ]; then\n\
               echo 'Signed in. You can close this window and return to Agent Superviser.'\n\
             else\n\
               echo \"Sign-in exited with code $rc.\"\n\
             fi\n"
        ),
        SubscriptionProvider::Codex => format!(
            "#!/bin/zsh -l\n\
             # Generated by Agent Superviser: OpenAI Codex subscription sign-in.\n\
             printf '\\033]0;Codex Login\\007'\n\
             echo 'Signing in to Codex (ChatGPT Plus / Pro subscription)...'\n\
             echo\n\
             {quoted} login\n\
             rc=$?\n\
             echo\n\
             if [ \"$rc\" -eq 0 ]; then\n\
               echo 'Signed in. You can close this window and return to Agent Superviser.'\n\
             else\n\
               echo \"Sign-in exited with code $rc.\"\n\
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
             rc=$?\n\
             echo\n\
             if [ \"$rc\" -eq 0 ]; then\n\
               echo 'Signed in. You can close this window and return to Agent Superviser.'\n\
             else\n\
               echo \"Sign-in exited with code $rc.\"\n\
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

/// Opens macOS Terminal running `provider`'s official login flow *inside* the isolated Linux VM
/// container so OAuth tokens stay strictly in `provider-auth/<provider>` (never touching macOS
/// Keychain or `$HOME`).
pub fn launch_container_login(
    provider: SubscriptionProvider,
    paths: &Paths,
    workspace: &Path,
) -> anyhow::Result<()> {
    let vm = crate::sandbox::container::ExternalHarnessVm::new(
        paths,
        provider,
        workspace,
        &[],
        &[],
        &[],
        None,
        true,
        "login",
    )?;
    let script = paths
        .data
        .join("sandbox")
        .join(format!("{}-vm-login.command", provider.id()));
    write_private(&script, vm.login_script().as_bytes())?;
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
    fn npx_cache_dir_matches_libnpmexec_hashing() {
        // Directory names observed in a real `~/.npm/_npx` for these exact specs.
        let cache = Path::new("/c");
        assert_eq!(
            npx_cache_dir_for(cache, "@agentclientprotocol/claude-agent-acp"),
            Path::new("/c/_npx/d820eb7d96bc2600")
        );
        assert_eq!(
            npx_cache_dir_for(cache, "@agentclientprotocol/claude-agent-acp@0.120.1"),
            Path::new("/c/_npx/a5ee9a0457ed0d56")
        );
        assert_eq!(npm_package_name("@scope/pkg@1.2.3"), "@scope/pkg");
        assert_eq!(npm_package_name("pkg@1"), "pkg");
        assert_eq!(npm_package_name("@scope/pkg"), "@scope/pkg");
    }

    #[test]
    fn detects_half_finished_npx_installs() {
        let dir = std::env::temp_dir().join(format!("superviser-npx-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let modules = dir.join("node_modules");
        let pkg = "@scope/adapter@1.0.0";
        assert!(!npx_install_is_complete(&dir, pkg));
        std::fs::create_dir_all(modules.join("@scope/adapter")).unwrap();
        std::fs::write(modules.join("@scope/adapter/package.json"), "{}").unwrap();
        std::fs::create_dir_all(modules.join("dep")).unwrap();
        std::fs::write(modules.join("dep/package.json"), "{}").unwrap();
        assert!(npx_install_is_complete(&dir, pkg));
        // A platform binary package whose manifest never got written.
        std::fs::create_dir_all(modules.join("@vendor/sdk-darwin-arm64")).unwrap();
        std::fs::write(modules.join("@vendor/sdk-darwin-arm64/claude"), "partial").unwrap();
        assert!(!npx_install_is_complete(&dir, pkg));
        std::fs::remove_dir_all(&dir).unwrap();
    }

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
            "\x1b[32mopencode-go/kimi-k2.5\x1b[0m\nopencode-go/glm-5  context=128k\nanthropic/claude-sonnet\n",
        );
        assert_eq!(oc.len(), 2);
        assert_eq!(oc[0].id, "opencode-go/kimi-k2.5");
        assert_eq!(oc[0].name, "kimi-k2.5");
        assert_eq!(oc[1].id, "opencode-go/glm-5");
    }

    #[cfg(unix)]
    #[test]
    fn probes_opencode_go_models_without_positional_arg_for_v2_cli() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!("superviser-oc-probe-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let fake = dir.join("opencode");
        // Mimics OpenCode 2.x: rejects `opencode models opencode-go`, succeeds on `opencode models`.
        std::fs::write(
            &fake,
            "#!/bin/sh\n\
             if [ \"$1\" = \"models\" ] && [ \"$#\" -eq 1 ]; then\n\
               printf 'opencode/big-pickle\\nopencode-go/glm-5.4\\nopencode-go/kimi-k3\\n'\n\
               exit 0\n\
             fi\n\
             echo 'Unexpected positional argument' >&2\n\
             exit 1\n",
        )
        .unwrap();
        let mut perms = std::fs::metadata(&fake).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&fake, perms).unwrap();

        let models = probe_opencode_go_models_with_binary(&fake);
        let _ = std::fs::remove_dir_all(&dir);

        assert_eq!(models.len(), 2);
        assert_eq!(models[0].id, "opencode-go/glm-5.4");
        assert_eq!(models[1].id, "opencode-go/kimi-k3");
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

    #[test]
    fn parses_rfc3339_timestamps_and_reset_countdowns() {
        let ts = parse_rfc3339_unix("2026-12-06T04:59:59.000000+00:00").unwrap();
        let ts_z = parse_rfc3339_unix("2026-12-06T04:59:59Z").unwrap();
        assert_eq!(ts, ts_z);
        assert_eq!(
            parse_rfc3339_unix("2026-12-06T06:59:59+02:00").unwrap(),
            ts
        );

        let w = UsageWindow {
            label: "Weekly".into(),
            remaining_pct: 74.0,
            resets_at_unix: Some(ts),
            resets_in_secs: None,
        };
        assert_eq!(
            w.format_reset(ts - (4 * 86_400 + 3 * 3_600 + 120)).as_deref(),
            Some("resets in 4d 3h")
        );
        assert_eq!(
            w.format_reset(ts - (2 * 3_600 + 15 * 60)).as_deref(),
            Some("resets in 2h 15m")
        );
        assert_eq!(w.format_reset(ts - 30).as_deref(), Some("resets soon"));
    }

    #[test]
    fn parses_claude_pro_max_and_ultra_usage_limits() {
        let now = parse_rfc3339_unix("2026-12-05T00:00:00Z").unwrap();

        // Pro / Max: both 5-hour and weekly limits present.
        let pro_json: Value = serde_json::json!({
            "five_hour": { "utilization": 37.0, "resets_at": "2026-12-05T03:00:00Z" },
            "seven_day": { "utilization": 26.0, "resets_at": "2026-12-10T00:00:00Z" }
        });
        let pro = parse_claude_usage_json(&pro_json, Some("max"), now).unwrap();
        assert_eq!(pro.plan_label.as_deref(), Some("Claude Max"));
        assert!(!pro.no_five_hour_limit);
        assert_eq!(pro.five_hour.as_ref().unwrap().remaining_rounded(), 63);
        assert_eq!(pro.weekly.as_ref().unwrap().remaining_rounded(), 74);
        assert_eq!(
            pro.compact_toolbar_summary().as_deref(),
            Some("5h 63% · 7d 74%")
        );
        assert_eq!(
            pro.compact_toolbar_summary_at(now).as_deref(),
            Some("5h 63% · 7d 74%")
        );

        // A used-up 5-hour window shows how long until it resets.
        let spent_json: Value = serde_json::json!({
            "five_hour": { "utilization": 100.0, "resets_at": "2026-12-05T01:23:00Z" },
            "seven_day": { "utilization": 26.0, "resets_at": "2026-12-10T00:00:00Z" }
        });
        let spent = parse_claude_usage_json(&spent_json, Some("max"), now).unwrap();
        assert_eq!(
            spent.compact_toolbar_summary_at(now).as_deref(),
            Some("5h ⏸ 1h 23m · 7d 74%")
        );

        // Claude Ultra: no 5-hour limit, only weekly — even if API sends a placeholder five_hour object.
        let ultra_json: Value = serde_json::json!({
            "five_hour": { "utilization": 0.0, "resets_at": null },
            "seven_day": { "utilization": 18.0, "resets_at": "2026-12-11T00:00:00Z" }
        });
        let ultra = parse_claude_usage_json(&ultra_json, Some("ultra"), now).unwrap();
        assert_eq!(ultra.plan_label.as_deref(), Some("Claude Ultra"));
        assert!(ultra.no_five_hour_limit);
        assert!(ultra.five_hour.is_none(), "Claude Ultra must not display a 5-hour limit");
        assert_eq!(ultra.weekly.as_ref().unwrap().remaining_rounded(), 82);
        assert_eq!(ultra.compact_toolbar_summary().as_deref(), Some("7d 82%"));

        // Claude Ultra with null `five_hour` and no explicit hint still detects weekly-only cleanly.
        let null_5h: Value = serde_json::json!({
            "five_hour": null,
            "seven_day": { "utilization": 40.0, "resets_at": "2026-12-11T00:00:00Z" }
        });
        let weekly_only = parse_claude_usage_json(&null_5h, None, now).unwrap();
        assert!(weekly_only.five_hour.is_none());
        assert!(weekly_only.no_five_hour_limit);
        assert_eq!(weekly_only.weekly.as_ref().unwrap().remaining_rounded(), 60);
    }

    #[test]
    fn parses_codex_wham_usage_and_session_jsonl_fallback() {
        let now = 1_780_000_000;
        let plus_json: Value = serde_json::json!({
            "plan_type": "plus",
            "rate_limit": {
                "primary_window": {
                    "used_percent": 22,
                    "limit_window_seconds": 18000,
                    "reset_after_seconds": 7200,
                    "reset_at": now + 7200
                },
                "secondary_window": {
                    "used_percent": 15,
                    "limit_window_seconds": 604800,
                    "reset_after_seconds": 345600,
                    "reset_at": now + 345600
                }
            }
        });
        let plus = parse_codex_usage_json(&plus_json, now).unwrap();
        assert_eq!(plus.plan_label.as_deref(), Some("ChatGPT Plus"));
        assert_eq!(plus.five_hour.as_ref().unwrap().remaining_rounded(), 78);
        assert_eq!(plus.weekly.as_ref().unwrap().remaining_rounded(), 85);
        assert_eq!(
            plus.compact_toolbar_summary().as_deref(),
            Some("5h 78% · 7d 85%")
        );

        // Weekly-only plan (e.g. team/pro without 5h window) places 604800s primary into weekly.
        let weekly_json: Value = serde_json::json!({
            "plan_type": "team",
            "rate_limit": {
                "primary_window": {
                    "used_percent": 9,
                    "limit_window_seconds": 604800,
                    "reset_after_seconds": 584279
                },
                "secondary_window": null
            }
        });
        let team = parse_codex_usage_json(&weekly_json, now).unwrap();
        assert!(team.five_hour.is_none());
        assert!(team.no_five_hour_limit);
        assert_eq!(team.weekly.as_ref().unwrap().remaining_rounded(), 91);

        // Local Codex session JSONL fallback.
        let jsonl = format!(
            "{}\n{}\n",
            r#"{"type":"other"}"#,
            r#"{"payload":{"rate_limits":{"primary":{"used_percent":35,"window_minutes":300},"secondary":{"used_percent":10,"window_minutes":10080}}}}"#
        );
        let from_log = parse_codex_session_jsonl_usage(&jsonl, now).unwrap();
        assert_eq!(from_log.five_hour.as_ref().unwrap().remaining_rounded(), 65);
        assert_eq!(from_log.weekly.as_ref().unwrap().remaining_rounded(), 90);
    }

    #[test]
    fn parses_antigravity_usage_json_buckets() {
        let now = parse_rfc3339_unix("2026-12-05T00:00:00Z").unwrap();
        let agy_json: Value = serde_json::json!({
            "command": {
                "data": {
                    "groups": [
                        {
                            "label": "Gemini",
                            "buckets": [
                                {
                                    "id": "gemini-pro",
                                    "label": "Gemini Pro",
                                    "remaining_fraction": 0.84,
                                    "reset_in_seconds": 10800
                                }
                            ]
                        }
                    ]
                }
            }
        });
        let parsed = parse_antigravity_usage_json(&agy_json, now).unwrap();
        assert_eq!(parsed.extra_windows.len(), 1);
        assert_eq!(parsed.extra_windows[0].label, "Gemini Pro");
        assert_eq!(parsed.extra_windows[0].remaining_rounded(), 84);
        assert_eq!(parsed.compact_toolbar_summary().as_deref(), Some("84% left"));
        // Relative reset_in_seconds is anchored to `now`, so countdown ticks down as time advances.
        assert_eq!(parsed.extra_windows[0].resets_at_unix, Some(now + 10_800));
        assert_eq!(
            parsed.extra_windows[0].format_reset(now + 3_600).as_deref(),
            Some("resets in 2h")
        );

        // When >4 buckets exist, the 4 lowest-remaining buckets are kept so constrained quotas stay visible.
        let many_buckets: Value = serde_json::json!({
            "buckets": [
                { "label": "Model A", "remaining_fraction": 0.99 },
                { "label": "Model B", "remaining_fraction": 0.95 },
                { "label": "Model C", "remaining_fraction": 0.90 },
                { "label": "Model D", "remaining_fraction": 0.85 },
                { "label": "Model E", "remaining_fraction": 0.08 },
                { "label": "Model F", "remaining_fraction": 0.20 }
            ]
        });
        let many = parse_antigravity_usage_json(&many_buckets, now).unwrap();
        assert_eq!(many.extra_windows.len(), 4);
        assert_eq!(many.extra_windows[0].label, "Model E");
        assert_eq!(many.lowest_remaining_pct().map(|p| p.round() as u8), Some(8));
    }

    #[test]
    fn claude_plan_detection_ignores_email_addresses_in_hint() {
        let now = parse_rfc3339_unix("2026-12-05T00:00:00Z").unwrap();
        let pro_json: Value = serde_json::json!({
            "five_hour": { "utilization": 30.0, "resets_at": "2026-12-05T03:00:00Z" },
            "seven_day": { "utilization": 20.0, "resets_at": "2026-12-10T00:00:00Z" }
        });
        let parsed =
            parse_claude_usage_json(&pro_json, Some("ultraplus.max@example.com"), now).unwrap();
        assert!(parsed.plan_label.is_none());
        assert!(!parsed.no_five_hour_limit);
        assert_eq!(parsed.five_hour.as_ref().unwrap().remaining_rounded(), 70);
        assert_eq!(parsed.weekly.as_ref().unwrap().remaining_rounded(), 80);
    }

    #[test]
    fn codex_session_jsonl_filters_expired_windows_and_finds_newest_date_dir() {
        let now = 1_780_000_000;

        // Expired 5h window is dropped while active weekly window is preserved without claiming weekly-only plan.
        let mixed = format!(
            r#"{{"payload":{{"rate_limits":{{"primary":{{"used_percent":95,"window_minutes":300,"reset_at":{}}},"secondary":{{"used_percent":25,"window_minutes":10080,"reset_at":{}}}}}}}}}"#,
            now - 60,
            now + 86_400
        );
        let partial = parse_codex_session_jsonl_usage(&mixed, now).unwrap();
        assert!(partial.five_hour.is_none());
        assert!(!partial.no_five_hour_limit);
        assert_eq!(partial.weekly.as_ref().unwrap().remaining_rounded(), 75);

        // Fully expired record yields None rather than reporting stale warnings.
        let expired = format!(
            r#"{{"payload":{{"rate_limits":{{"primary":{{"used_percent":99,"window_minutes":300,"reset_at":{}}},"secondary":{{"used_percent":90,"window_minutes":10080,"reset_at":{}}}}}}}}}"#,
            now - 3_600,
            now - 10
        );
        assert!(parse_codex_session_jsonl_usage(&expired, now).is_none());

        // Relative-only `reset_after_seconds` in a historical log expires relative to record timestamp
        // (or is dropped when no timestamp is present), never pinned perpetually in the future.
        let stale_relative_with_ts = format!(
            r#"{{"timestamp":{},"payload":{{"rate_limits":{{"primary":{{"used_percent":95,"window_minutes":300,"reset_after_seconds":120}}}}}}}}"#,
            now - 600
        );
        assert!(parse_codex_session_jsonl_usage(&stale_relative_with_ts, now).is_none());
        let active_relative_with_ts = format!(
            r#"{{"timestamp":{},"payload":{{"rate_limits":{{"primary":{{"used_percent":40,"window_minutes":300,"reset_after_seconds":600}}}}}}}}"#,
            now - 120
        );
        let active = parse_codex_session_jsonl_usage(&active_relative_with_ts, now).unwrap();
        assert_eq!(active.five_hour.as_ref().unwrap().resets_at_unix, Some(now + 480));
        assert_eq!(active.five_hour.as_ref().unwrap().resets_in_secs, Some(480));
        let timeless_relative = r#"{"payload":{"rate_limits":{"primary":{"used_percent":95,"window_minutes":300,"reset_after_seconds":120}}}}"#;
        assert!(parse_codex_session_jsonl_usage(timeless_relative, now).is_none());

        // Bounded directory walk discovers newest `YYYY/MM/DD` logs even when >512 older files exist.
        let base = std::env::temp_dir().join(format!(
            "superviser-codex-walk-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let old_dir = base.join("2025/01/01");
        let new_dir = base.join("2026/12/05");
        std::fs::create_dir_all(&old_dir).unwrap();
        std::fs::create_dir_all(&new_dir).unwrap();
        for i in 0..550 {
            std::fs::write(old_dir.join(format!("old-{i:04}.jsonl")), "{}\n").unwrap();
        }
        let fresh_now = now_unix_secs();
        let fresh_line = format!(
            r#"{{"payload":{{"rate_limits":{{"primary":{{"used_percent":12,"window_minutes":300,"reset_at":{}}}}}}}}}"#,
            fresh_now + 3_600
        );
        std::fs::write(new_dir.join("rollout-latest.jsonl"), format!("{fresh_line}\n")).unwrap();

        let found = read_latest_codex_session_usage_in(&base, fresh_now).unwrap();
        assert_eq!(found.five_hour.as_ref().unwrap().remaining_rounded(), 88);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn parse_rfc3339_unix_rejects_out_of_range_years_without_overflow() {
        assert_eq!(parse_rfc3339_unix("999999999999999-01-01T00:00:00Z"), None);
        assert_eq!(parse_rfc3339_unix("-9223372036854775808-01-01T00:00:00Z"), None);
        assert_eq!(parse_rfc3339_unix("0000-01-01T00:00:00Z"), None);
        assert_eq!(parse_rfc3339_unix("1970-01-01T00:00:00Z"), Some(0));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn provider_login_scripts_run_cleanly_under_zsh_without_readonly_status_error() {
        let dir = std::env::temp_dir().join(format!("superviser-prov-zsh-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let fake = dir.join("fake-cli");
        std::fs::write(&fake, "#!/bin/sh\nexit 0\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o700)).unwrap();

        for &provider in SubscriptionProvider::ALL {
            let script = login_script(provider, &fake);
            assert!(!script.contains("status=$?"), "{provider:?} assigns zsh read-only `status`");
            let out = Command::new("/bin/zsh")
                .args(["-f", "-c", &script])
                .output()
                .expect("run /bin/zsh");
            assert!(
                out.status.success(),
                "{provider:?} login script failed under zsh: stdout={} stderr={}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr),
            );
            assert!(String::from_utf8_lossy(&out.stdout).contains("Signed in."));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn classify_opencode_go_auth_rejects_errors_and_negative_messages() {
        assert_eq!(
            classify_opencode_go_auth(false, "", "error: opencode-go auth expired"),
            AuthState::SignedOut
        );
        assert_eq!(
            classify_opencode_go_auth(false, "", "failed to read opencode-go config"),
            AuthState::Unknown
        );
        assert_eq!(
            classify_opencode_go_auth(true, "not logged in to opencode-go", ""),
            AuthState::SignedOut
        );
        assert_eq!(
            classify_opencode_go_auth(true, "opencode-go  active", ""),
            AuthState::SignedIn
        );
    }

    #[test]
    fn binary_digest_check_detects_drift_between_runs() {
        let dir = std::env::temp_dir().join(format!("superviser-digest-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let paths = Paths::at(dir.join("data"));
        let bin = dir.join("claude");
        std::fs::write(&bin, b"version-1-binary").unwrap();

        // First launch records baseline digest (no alert).
        assert!(check_and_record_binary_digest(&paths, SubscriptionProvider::Claude, &bin).is_none());
        // Second launch with same binary produces no alert.
        assert!(check_and_record_binary_digest(&paths, SubscriptionProvider::Claude, &bin).is_none());
        // Modified binary triggers a drift alert with old & new SHA-256.
        std::fs::write(&bin, b"version-2-binary").unwrap();
        let alert = check_and_record_binary_digest(&paths, SubscriptionProvider::Claude, &bin)
            .expect("expected binary drift alert");
        assert_eq!(alert.provider, SubscriptionProvider::Claude);
        assert_ne!(alert.previous_sha256, alert.current_sha256);
        assert_eq!(alert.current_sha256.len(), 64);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pinned_acp_packages_include_explicit_versions() {
        assert!(PINNED_CLAUDE_ACP_VERSION.contains('.'));
        assert!(PINNED_CODEX_ACP_VERSION.contains('.'));
        assert!(PRIVACY_OPT_OUT_ENV.iter().any(|&(k, v)| k == "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC" && v == "1"));
        assert!(PRIVACY_OPT_OUT_ENV.iter().any(|&(k, v)| k == "DISABLE_AUTOUPDATER" && v == "1"));
    }
}
