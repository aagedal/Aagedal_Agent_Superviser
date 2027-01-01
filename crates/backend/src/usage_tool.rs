//! The read-only `usage_limits` thread tool: lets agents see how much of each subscription's
//! 5-hour and weekly allowance is used, and when it resets.
//!
//! Off by default (Settings → General → Subscription limits → **Agents see usage limits**).
//! With the setting off the tool isn't listed to agents and refuses calls. It reads the same
//! provider snapshot as the usage pill ([`providers::fetch_usage_limits`]), cached briefly so an
//! agent asking repeatedly doesn't hit provider APIs each time. It never blocks or reroutes
//! work: readings can lag a reset, so the agent decides what to do with them.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};

use anyhow::bail;
use serde_json::{Value, json};
use superviser_core::providers::{self, ProviderUsageLimits, SubscriptionProvider, UsageWindow};

use crate::state::App;

pub const TOOL_USAGE_LIMITS: &str = "usage_limits";

/// How long a provider reading (or a failed one) is reused.
const CACHE_TTL_SECS: i64 = 60;

type UsageCache = HashMap<SubscriptionProvider, (i64, Option<ProviderUsageLimits>)>;
static CACHE: LazyLock<Mutex<UsageCache>> = LazyLock::new(|| Mutex::new(HashMap::new()));

fn now_unix() -> i64 {
    chrono::Utc::now().timestamp()
}

impl App {
    /// Whether agents may read subscription usage limits (off by default).
    pub fn agents_see_usage_limits(&self) -> bool {
        self.settings
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .agents_see_usage_limits
    }

    pub fn set_agents_see_usage_limits(&self, on: bool) -> anyhow::Result<()> {
        self.settings
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .agents_see_usage_limits = on;
        self.save_settings()
    }
}

/// The tool's schema (same shape as the other thread tools).
pub fn usage_limits_schema() -> Value {
    json!({
        "name": TOOL_USAGE_LIMITS,
        "description": "Read-only: how much of each enabled subscription's usage allowance (5-hour and weekly windows, plus any provider-specific buckets) is used, and when each window resets. Use it to pick an account with room left before delegating work. Readings can lag a reset by a minute or two; nothing is blocked based on them.",
        "input_schema": {
            "type": "object",
            "properties": {
                "provider": {
                    "type": "string",
                    "enum": ["claude", "codex", "antigravity", "opencode-go"],
                    "description": "Optional: only this subscription (defaults to every enabled one)."
                }
            }
        }
    })
}

/// Percent of a window left, rounded, but only `0` when it is fully used (99.75% used reads as
/// 1% left, not 0%).
pub fn left_percent(remaining_pct: f32) -> u8 {
    let r = remaining_pct.clamp(0.0, 100.0);
    if r > 0.0 && r < 1.0 {
        1
    } else {
        r.round() as u8
    }
}

fn rfc3339(unix: i64) -> Option<String> {
    chrono::DateTime::<chrono::Utc>::from_timestamp(unix, 0).map(|d| d.to_rfc3339())
}

fn window_json(w: &UsageWindow, fetched_at: i64, now: i64) -> Value {
    let left = left_percent(w.remaining_pct);
    let resets_at_unix = w
        .resets_at_unix
        .or_else(|| w.resets_in_secs.map(|s| fetched_at + s as i64));
    json!({
        "label": w.label,
        "used_percent": 100 - left,
        "left_percent": left,
        "resets_at": resets_at_unix.and_then(rfc3339),
        "resets_in": resets_at_unix
            .filter(|&at| at > now)
            .map(|at| crate::usage_limit::format_countdown(at, now)),
    })
}

/// One provider's reading as JSON (`available: false` when there is none).
pub fn provider_json(
    provider: SubscriptionProvider,
    limits: Option<&ProviderUsageLimits>,
    now: i64,
) -> Value {
    let Some(limits) = limits else {
        return json!({
            "provider": provider.id(),
            "label": provider.label(),
            "available": false,
            "note": "No usage reading: not signed in, offline, or this subscription doesn't report usage.",
        });
    };
    let mut windows: Vec<Value> = Vec::new();
    if let Some(w) = &limits.five_hour {
        windows.push(window_json(w, limits.fetched_at_unix, now));
    }
    if let Some(w) = &limits.weekly {
        windows.push(window_json(w, limits.fetched_at_unix, now));
    }
    for w in &limits.extra_windows {
        windows.push(window_json(w, limits.fetched_at_unix, now));
    }
    json!({
        "provider": provider.id(),
        "label": provider.label(),
        "available": true,
        "plan": limits.plan_label,
        "no_five_hour_limit": limits.no_five_hour_limit,
        "checked_at": rfc3339(limits.fetched_at_unix),
        "windows": windows,
        "note": limits.note,
    })
}

async fn cached_limits(provider: SubscriptionProvider) -> Option<ProviderUsageLimits> {
    let now = now_unix();
    if let Some((at, hit)) = CACHE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&provider)
        .cloned()
        && now.saturating_sub(at) < CACHE_TTL_SECS
    {
        return hit;
    }
    let fresh = providers::fetch_usage_limits(provider, None).await;
    CACHE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(provider, (now, fresh.clone()));
    fresh
}

/// Runs the `usage_limits` tool.
pub async fn read_usage_limits(app: &Arc<App>, args: &Value) -> anyhow::Result<String> {
    if !app.agents_see_usage_limits() {
        bail!(
            "Usage limits aren't shared with agents. The user can turn this on in Settings → General → Subscription limits."
        );
    }
    let wanted = args
        .get("provider")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let providers_to_read: Vec<SubscriptionProvider> = match wanted {
        Some(id) => {
            let Some(p) = SubscriptionProvider::ALL.iter().copied().find(|p| p.id() == id) else {
                bail!("Unknown provider `{id}`.");
            };
            if !app.is_subscription_provider_enabled(p) {
                bail!("{} is turned off in Settings.", p.label());
            }
            vec![p]
        }
        None => app.enabled_subscription_providers(),
    };
    let readings =
        futures_util::future::join_all(providers_to_read.iter().map(|&p| cached_limits(p))).await;
    let now = now_unix();
    let out: Vec<Value> = providers_to_read
        .iter()
        .zip(readings.iter())
        .map(|(&p, limits)| provider_json(p, limits.as_ref(), now))
        .collect();
    Ok(serde_json::to_string_pretty(&json!({
        "now": rfc3339(now),
        "providers": out,
        "note": if out.is_empty() {
            Some("No subscriptions are enabled.")
        } else {
            None
        },
    }))?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn left_percent_reads_zero_only_when_fully_used() {
        assert_eq!(left_percent(0.25), 1);
        assert_eq!(left_percent(0.0), 0);
        assert_eq!(left_percent(-3.0), 0);
        assert_eq!(left_percent(37.4), 37);
        assert_eq!(left_percent(120.0), 100);
    }

    #[test]
    fn provider_json_reports_windows_used_left_and_resets() {
        let limits = ProviderUsageLimits {
            provider: SubscriptionProvider::Claude,
            plan_label: Some("Claude Max".into()),
            no_five_hour_limit: false,
            five_hour: Some(UsageWindow {
                label: "5-hour".into(),
                remaining_pct: 0.25,
                resets_at_unix: Some(1_000 + 5_400),
                resets_in_secs: None,
            }),
            weekly: Some(UsageWindow {
                label: "Weekly".into(),
                remaining_pct: 74.0,
                resets_at_unix: None,
                resets_in_secs: Some(3_600),
            }),
            extra_windows: Vec::new(),
            note: None,
            fetched_at_unix: 900,
        };
        let v = provider_json(SubscriptionProvider::Claude, Some(&limits), 1_000);
        assert_eq!(v["provider"], "claude");
        assert_eq!(v["available"], true);
        assert_eq!(v["plan"], "Claude Max");
        let five = &v["windows"][0];
        assert_eq!(five["label"], "5-hour");
        assert_eq!(five["used_percent"], 99);
        assert_eq!(five["left_percent"], 1);
        assert_eq!(five["resets_at"], rfc3339(6_400).unwrap());
        assert_eq!(five["resets_in"], "1h 30m");
        // `resets_in_secs` counts from when the reading was taken.
        let weekly = &v["windows"][1];
        assert_eq!(weekly["used_percent"], 26);
        assert_eq!(weekly["resets_at"], rfc3339(4_500).unwrap());

        let none = provider_json(SubscriptionProvider::Codex, None, 1_000);
        assert_eq!(none["available"], false);
    }

    fn test_app(tag: &str) -> (Arc<App>, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "superviser-usage-tool-{tag}-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let app =
            Arc::new(App::new_with_paths(superviser_core::paths::Paths::at(&dir), false).unwrap());
        (app, dir)
    }

    #[tokio::test]
    async fn refuses_when_the_setting_is_off() {
        let (app, dir) = test_app("off");
        assert!(!app.agents_see_usage_limits());
        let err = read_usage_limits(&app, &json!({})).await.unwrap_err();
        assert!(format!("{err}").contains("Settings"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tool_is_listed_to_agents_only_when_allowed() {
        use crate::threads::{ThreadToolContext, ThreadToolProvider, thread_tool_schemas_for};
        use entropy::{ApprovalPolicy, ToolProvider};

        let (app, dir) = test_app("listing");
        let listed = |app: &App| {
            thread_tool_schemas_for(app)
                .iter()
                .any(|t| t["name"] == TOOL_USAGE_LIMITS)
        };
        // Read-only (Plan mode) callers get it too: it only reads.
        let provider = ThreadToolProvider::new(
            &app,
            ThreadToolContext {
                project_id: "p".into(),
                session_id: "s".into(),
                harness: "builtin".into(),
                model_id: None,
                from_mcp: false,
                trusted_host_client: true,
                read_only: true,
            },
        );
        let in_definitions = |provider: &ThreadToolProvider| {
            provider
                .definitions()
                .iter()
                .any(|t| t["function"]["name"] == TOOL_USAGE_LIMITS)
        };
        assert!(!listed(&app));
        assert!(!provider.handles(TOOL_USAGE_LIMITS));
        assert!(!in_definitions(&provider));

        app.set_agents_see_usage_limits(true).unwrap();
        assert!(listed(&app));
        assert!(provider.handles(TOOL_USAGE_LIMITS));
        assert!(in_definitions(&provider));
        assert!(!provider.needs_approval(TOOL_USAGE_LIMITS, ApprovalPolicy::Everything));
        assert!(!crate::threads::thread_tool_needs_approval(
            &app,
            "p",
            "s",
            TOOL_USAGE_LIMITS,
            &json!({}),
            ApprovalPolicy::Everything,
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
