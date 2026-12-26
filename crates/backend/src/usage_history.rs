//! Persistent daily usage history & local impact summary ("Wrapped"-style metrics).
//!
//! Aggregates completed local guard proxy requests and guard verdicts into daily buckets
//! persisted privately at `<data_dir>/usage-history.json`, so cumulative local token usage,
//! top models, prompt-cache savings, guard protection totals, and estimated cloud API savings
//! survive app restarts.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use chrono::{Local, NaiveDate};
use serde::{Deserialize, Serialize};
use superviser_core::paths::write_private;
use superviser_guard::{CompletedRequestUsage, Verdict};

/// Maximum number of distinct model entries kept per daily bucket to bound file growth.
const MAX_MODELS_PER_DAY: usize = 64;
/// Maximum number of daily buckets retained (3 years).
const MAX_RETAINED_DAYS: usize = 1095;
/// Minimum spacing between automatic disk flushes during busy streaming bursts.
const FLUSH_DEBOUNCE: Duration = Duration::from_secs(2);

/// Conservative reference frontier-API pricing used to estimate local savings (USD / 1M tokens).
const REF_UNCACHED_INPUT_USD_PER_M: f64 = 3.0;
const REF_CACHED_INPUT_USD_PER_M: f64 = 0.30;
const REF_OUTPUT_USD_PER_M: f64 = 15.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum UsagePeriod {
    Today,
    Days7,
    Days30,
    #[default]
    AllTime,
}

impl UsagePeriod {
    pub const ALL: &'static [Self] = &[Self::Today, Self::Days7, Self::Days30, Self::AllTime];

    pub fn label(self) -> &'static str {
        match self {
            Self::Today => "Today",
            Self::Days7 => "7d",
            Self::Days30 => "30d",
            Self::AllTime => "All time",
        }
    }

    pub fn long_label(self) -> &'static str {
        match self {
            Self::Today => "Today",
            Self::Days7 => "Last 7 days",
            Self::Days30 => "Last 30 days",
            Self::AllTime => "All time",
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct DailyModelUsage {
    pub requests: u64,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub cached_tokens: u64,
    #[serde(default)]
    pub tps_sum: f64,
    #[serde(default)]
    pub tps_count: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct DailyUsage {
    pub date: String,
    pub requests: u64,
    pub model_requests: u64,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub cached_tokens: u64,
    pub guard_checked: u64,
    pub guard_warned: u64,
    pub guard_blocked: u64,
    #[serde(default)]
    pub tps_sum: f64,
    #[serde(default)]
    pub tps_count: u64,
    #[serde(default)]
    pub models: BTreeMap<String, DailyModelUsage>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct ExternalUsageBucket {
    pub source: String,
    pub date: String,
    pub provider: String,
    pub model: String,
    pub requests: u64,
    pub prompt_tokens: u64,
    pub cached_tokens: u64,
    pub completion_tokens: u64,
    #[serde(default)]
    pub cost_usd: f64,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ImportedUsageSummary {
    pub active_days: usize,
    pub total_requests: u64,
    pub prompt_tokens: u64,
    pub cached_tokens: u64,
    pub completion_tokens: u64,
    pub total_cost_usd: f64,
    pub top_models: Vec<ModelUsageTotal>,
}

impl ImportedUsageSummary {
    pub fn total_tokens(&self) -> u64 {
        self.prompt_tokens.saturating_add(self.completion_tokens)
    }

    pub fn is_empty(&self) -> bool {
        self.total_requests == 0 && self.total_tokens() == 0
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct UsageHistoryFile {
    #[serde(default = "default_version")]
    version: u32,
    #[serde(default)]
    days: BTreeMap<String, DailyUsage>,
    /// Idempotent external/imported daily usage buckets (e.g. imported from T3 Code), kept
    /// separate from local guard traffic so local cloud-savings estimates stay accurate.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    external_buckets: BTreeMap<String, ExternalUsageBucket>,
}

fn default_version() -> u32 {
    1
}

#[derive(Debug, Clone, PartialEq)]
pub struct ModelUsageTotal {
    pub model: String,
    pub requests: u64,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub cached_tokens: u64,
    pub avg_tok_per_sec: Option<f64>,
}

impl ModelUsageTotal {
    pub fn total_tokens(&self) -> u64 {
        self.prompt_tokens.saturating_add(self.completion_tokens)
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct UsageSummary {
    pub active_days: usize,
    pub total_requests: u64,
    pub model_requests: u64,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub cached_tokens: u64,
    pub avg_tok_per_sec: Option<f64>,
    pub guard_checked: u64,
    pub guard_warned: u64,
    pub guard_blocked: u64,
    pub top_models: Vec<ModelUsageTotal>,
    pub estimated_cloud_savings_usd: f64,
}

impl UsageSummary {
    pub fn total_tokens(&self) -> u64 {
        self.prompt_tokens.saturating_add(self.completion_tokens)
    }

    pub fn cache_hit_pct(&self) -> Option<u64> {
        if self.prompt_tokens == 0 || self.cached_tokens == 0 {
            return None;
        }
        let ratio = (self.cached_tokens.min(self.prompt_tokens) as f64
            / self.prompt_tokens as f64)
            * 100.0;
        Some(ratio.round() as u64)
    }

    pub fn is_empty(&self) -> bool {
        self.total_requests == 0 && self.guard_checked == 0 && self.total_tokens() == 0
    }

    /// Formats a clean plain-text summary suitable for copying/sharing.
    pub fn format_shareable_summary(&self, period: UsagePeriod) -> String {
        let mut out = format!("Agent Superviser — Local Usage ({})\n", period.long_label());
        out.push_str(&format!(
            "• Tokens: {} total ({} in, {} out",
            format_compact_count(self.total_tokens()),
            format_compact_count(self.prompt_tokens),
            format_compact_count(self.completion_tokens),
        ));
        if let Some(pct) = self.cache_hit_pct() {
            out.push_str(&format!(", {pct}% cached"));
        }
        out.push_str(")\n");
        out.push_str(&format!(
            "• Requests: {} across {} active day{}\n",
            self.model_requests.max(self.total_requests),
            self.active_days,
            if self.active_days == 1 { "" } else { "s" }
        ));
        if let Some(tps) = self.avg_tok_per_sec {
            out.push_str(&format!("• Average speed: {tps:.1} tok/s\n"));
        }
        out.push_str(&format!(
            "• Est. cloud API spend saved: ${:.2}\n",
            self.estimated_cloud_savings_usd
        ));
        if self.guard_checked > 0 {
            out.push_str(&format!(
                "• Guard: {} tool calls checked ({} warned, {} blocked)\n",
                self.guard_checked, self.guard_warned, self.guard_blocked
            ));
        }
        if !self.top_models.is_empty() {
            out.push_str("• Top local models:\n");
            for (idx, m) in self.top_models.iter().take(5).enumerate() {
                out.push_str(&format!(
                    "  {}. {} — {} tokens ({} reqs)\n",
                    idx + 1,
                    m.model,
                    format_compact_count(m.total_tokens()),
                    m.requests
                ));
            }
        }
        out
    }
}

struct StoreInner {
    file: UsageHistoryFile,
    dirty: bool,
    last_saved: Option<Instant>,
}

pub struct UsageHistoryStore {
    path: PathBuf,
    inner: Mutex<StoreInner>,
}

impl UsageHistoryStore {
    pub fn load(path: PathBuf) -> Self {
        let file = std::fs::read_to_string(&path)
            .ok()
            .and_then(|raw| serde_json::from_str::<UsageHistoryFile>(&raw).ok())
            .unwrap_or_default();
        Self {
            path,
            inner: Mutex::new(StoreInner {
                file,
                dirty: false,
                last_saved: None,
            }),
        }
    }

    pub fn record_request(&self, usage: CompletedRequestUsage) {
        let today = Local::now().date_naive();
        self.record_request_on_date(today, usage);
    }

    pub fn record_request_on_date(&self, date: NaiveDate, usage: CompletedRequestUsage) {
        let key = date.format("%Y-%m-%d").to_string();
        let should_flush = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let day = inner
                .file
                .days
                .entry(key.clone())
                .or_insert_with(|| DailyUsage {
                    date: key,
                    ..DailyUsage::default()
                });
            day.requests = day.requests.saturating_add(1);
            if usage.is_model_request {
                day.model_requests = day.model_requests.saturating_add(1);
            }
            day.prompt_tokens = day.prompt_tokens.saturating_add(usage.prompt_tokens);
            day.completion_tokens = day.completion_tokens.saturating_add(usage.completion_tokens);
            day.cached_tokens = day.cached_tokens.saturating_add(usage.cached_tokens);
            if let Some(tps) = usage.tok_per_sec.filter(|v| v.is_finite() && *v > 0.0) {
                day.tps_sum += tps;
                day.tps_count = day.tps_count.saturating_add(1);
            }
            if usage.is_model_request
                && let Some(model) = usage.model.as_deref().map(str::trim).filter(|m| !m.is_empty())
            {
                let model_key = truncate_str(model, 160);
                if day.models.contains_key(&model_key) || day.models.len() < MAX_MODELS_PER_DAY {
                    let m = day.models.entry(model_key).or_default();
                    m.requests = m.requests.saturating_add(1);
                    m.prompt_tokens = m.prompt_tokens.saturating_add(usage.prompt_tokens);
                    m.completion_tokens =
                        m.completion_tokens.saturating_add(usage.completion_tokens);
                    m.cached_tokens = m.cached_tokens.saturating_add(usage.cached_tokens);
                    if let Some(tps) = usage.tok_per_sec.filter(|v| v.is_finite() && *v > 0.0) {
                        m.tps_sum += tps;
                        m.tps_count = m.tps_count.saturating_add(1);
                    }
                }
            }
            prune_old_days(&mut inner.file.days);
            inner.dirty = true;
            inner
                .last_saved
                .is_none_or(|t| t.elapsed() >= FLUSH_DEBOUNCE)
        };
        if should_flush {
            self.flush();
        }
    }

    pub fn record_guard_verdict(&self, verdict: Verdict) {
        let today = Local::now().date_naive();
        self.record_guard_verdict_on_date(today, verdict);
    }

    pub fn record_guard_verdict_on_date(&self, date: NaiveDate, verdict: Verdict) {
        let key = date.format("%Y-%m-%d").to_string();
        let should_flush = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let day = inner
                .file
                .days
                .entry(key.clone())
                .or_insert_with(|| DailyUsage {
                    date: key,
                    ..DailyUsage::default()
                });
            day.guard_checked = day.guard_checked.saturating_add(1);
            match verdict {
                Verdict::Suspicious => day.guard_warned = day.guard_warned.saturating_add(1),
                Verdict::Blocked | Verdict::Flagged => {
                    day.guard_blocked = day.guard_blocked.saturating_add(1);
                }
                Verdict::Passed => {}
            }
            prune_old_days(&mut inner.file.days);
            inner.dirty = true;
            inner
                .last_saved
                .is_none_or(|t| t.elapsed() >= FLUSH_DEBOUNCE)
        };
        if should_flush {
            self.flush();
        }
    }

    /// Persists any pending updates to disk atomically (0o600).
    pub fn flush(&self) {
        let payload = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if !inner.dirty {
                return;
            }
            match serde_json::to_string_pretty(&inner.file) {
                Ok(json) => {
                    inner.dirty = false;
                    inner.last_saved = Some(Instant::now());
                    json
                }
                Err(err) => {
                    tracing::warn!("failed to serialize usage history: {err}");
                    return;
                }
            }
        };
        if let Err(err) = write_private(&self.path, payload.as_bytes()) {
            tracing::warn!("failed to write usage history to {}: {err}", self.path.display());
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.dirty = true;
        }
    }

    /// Aggregates stored daily buckets over `period` relative to local today.
    pub fn summary(&self, period: UsagePeriod) -> UsageSummary {
        self.summary_as_of(period, Local::now().date_naive())
    }

    pub fn summary_as_of(&self, period: UsagePeriod, today: NaiveDate) -> UsageSummary {
        let cutoff = match period {
            UsagePeriod::Today => Some(today),
            UsagePeriod::Days7 => Some(today - chrono::Duration::days(6)),
            UsagePeriod::Days30 => Some(today - chrono::Duration::days(29)),
            UsagePeriod::AllTime => None,
        };

        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut summary = UsageSummary::default();
        let mut tps_sum = 0.0;
        let mut tps_count = 0u64;
        let mut by_model: BTreeMap<String, (u64, u64, u64, u64, f64, u64)> = BTreeMap::new();

        for (date_str, day) in &inner.file.days {
            if let Some(min_date) = cutoff {
                let Ok(parsed) = NaiveDate::parse_from_str(date_str, "%Y-%m-%d") else {
                    continue;
                };
                if parsed < min_date || parsed > today {
                    continue;
                }
            }
            if day.requests > 0 || day.guard_checked > 0 {
                summary.active_days += 1;
            }
            summary.total_requests = summary.total_requests.saturating_add(day.requests);
            summary.model_requests = summary.model_requests.saturating_add(day.model_requests);
            summary.prompt_tokens = summary.prompt_tokens.saturating_add(day.prompt_tokens);
            summary.completion_tokens = summary
                .completion_tokens
                .saturating_add(day.completion_tokens);
            summary.cached_tokens = summary.cached_tokens.saturating_add(day.cached_tokens);
            summary.guard_checked = summary.guard_checked.saturating_add(day.guard_checked);
            summary.guard_warned = summary.guard_warned.saturating_add(day.guard_warned);
            summary.guard_blocked = summary.guard_blocked.saturating_add(day.guard_blocked);
            tps_sum += day.tps_sum;
            tps_count = tps_count.saturating_add(day.tps_count);

            for (name, m) in &day.models {
                let entry = by_model.entry(name.clone()).or_default();
                entry.0 = entry.0.saturating_add(m.requests);
                entry.1 = entry.1.saturating_add(m.prompt_tokens);
                entry.2 = entry.2.saturating_add(m.completion_tokens);
                entry.3 = entry.3.saturating_add(m.cached_tokens);
                entry.4 += m.tps_sum;
                entry.5 = entry.5.saturating_add(m.tps_count);
            }
        }

        summary.avg_tok_per_sec = (tps_count > 0).then_some(tps_sum / tps_count as f64);
        summary.estimated_cloud_savings_usd = estimate_cloud_savings_usd(
            summary.prompt_tokens,
            summary.cached_tokens,
            summary.completion_tokens,
        );

        let mut models: Vec<ModelUsageTotal> = by_model
            .into_iter()
            .map(
                |(model, (requests, prompt_tokens, completion_tokens, cached_tokens, ms, mc))| {
                    ModelUsageTotal {
                        model,
                        requests,
                        prompt_tokens,
                        completion_tokens,
                        cached_tokens,
                        avg_tok_per_sec: (mc > 0).then_some(ms / mc as f64),
                    }
                },
            )
            .collect();
        models.sort_by(|a, b| {
            b.total_tokens()
                .cmp(&a.total_tokens())
                .then_with(|| b.requests.cmp(&a.requests))
                .then_with(|| a.model.cmp(&b.model))
        });
        models.truncate(8);
        summary.top_models = models;
        summary
    }

    /// Upserts external/imported daily usage buckets (keyed idempotently by
    /// `source:date:provider:model`) and persists immediately.
    pub fn upsert_external_buckets(&self, buckets: Vec<ExternalUsageBucket>) -> usize {
        if buckets.is_empty() {
            return 0;
        }
        let count = buckets.len();
        {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            for bucket in buckets {
                let key = format!(
                    "{}:{}:{}:{}",
                    bucket.source, bucket.date, bucket.provider, bucket.model
                );
                inner.file.external_buckets.insert(key, bucket);
            }
            inner.dirty = true;
        }
        self.flush();
        count
    }

    /// Aggregates imported external usage buckets (e.g. from T3 Code) over `period`.
    pub fn imported_summary(&self, period: UsagePeriod) -> ImportedUsageSummary {
        self.imported_summary_as_of(period, Local::now().date_naive())
    }

    pub fn imported_summary_as_of(
        &self,
        period: UsagePeriod,
        today: NaiveDate,
    ) -> ImportedUsageSummary {
        let cutoff = match period {
            UsagePeriod::Today => Some(today),
            UsagePeriod::Days7 => Some(today - chrono::Duration::days(6)),
            UsagePeriod::Days30 => Some(today - chrono::Duration::days(29)),
            UsagePeriod::AllTime => None,
        };
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut summary = ImportedUsageSummary::default();
        let mut days_seen = std::collections::HashSet::new();
        let mut by_model: BTreeMap<String, (u64, u64, u64, u64)> = BTreeMap::new();

        for b in inner.file.external_buckets.values() {
            if let Some(min_date) = cutoff {
                let Ok(parsed) = NaiveDate::parse_from_str(&b.date, "%Y-%m-%d") else {
                    continue;
                };
                if parsed < min_date || parsed > today {
                    continue;
                }
            }
            if b.requests > 0 || b.prompt_tokens > 0 || b.completion_tokens > 0 {
                days_seen.insert(b.date.clone());
            }
            summary.total_requests = summary.total_requests.saturating_add(b.requests);
            summary.prompt_tokens = summary.prompt_tokens.saturating_add(b.prompt_tokens);
            summary.cached_tokens = summary.cached_tokens.saturating_add(b.cached_tokens);
            summary.completion_tokens = summary
                .completion_tokens
                .saturating_add(b.completion_tokens);
            summary.total_cost_usd += b.cost_usd;

            let label = if b.provider.is_empty() || b.provider == "unknown" {
                b.model.clone()
            } else {
                format!("{}: {}", b.provider, b.model)
            };
            let entry = by_model.entry(label).or_default();
            entry.0 = entry.0.saturating_add(b.requests);
            entry.1 = entry.1.saturating_add(b.prompt_tokens);
            entry.2 = entry.2.saturating_add(b.completion_tokens);
            entry.3 = entry.3.saturating_add(b.cached_tokens);
        }
        summary.active_days = days_seen.len();
        let mut models: Vec<ModelUsageTotal> = by_model
            .into_iter()
            .map(|(model, (requests, prompt_tokens, completion_tokens, cached_tokens))| {
                ModelUsageTotal {
                    model,
                    requests,
                    prompt_tokens,
                    completion_tokens,
                    cached_tokens,
                    avg_tok_per_sec: None,
                }
            })
            .collect();
        models.sort_by(|a, b| {
            b.total_tokens()
                .cmp(&a.total_tokens())
                .then_with(|| b.requests.cmp(&a.requests))
                .then_with(|| a.model.cmp(&b.model))
        });
        models.truncate(6);
        summary.top_models = models;
        summary
    }
}

pub fn estimate_cloud_savings_usd(
    prompt_tokens: u64,
    cached_tokens: u64,
    completion_tokens: u64,
) -> f64 {
    let cached = cached_tokens.min(prompt_tokens);
    let uncached = prompt_tokens.saturating_sub(cached);
    let in_cost = (uncached as f64 / 1_000_000.0) * REF_UNCACHED_INPUT_USD_PER_M;
    let cache_cost = (cached as f64 / 1_000_000.0) * REF_CACHED_INPUT_USD_PER_M;
    let out_cost = (completion_tokens as f64 / 1_000_000.0) * REF_OUTPUT_USD_PER_M;
    in_cost + cache_cost + out_cost
}

fn prune_old_days(days: &mut BTreeMap<String, DailyUsage>) {
    while days.len() > MAX_RETAINED_DAYS {
        let Some(oldest) = days.keys().next().cloned() else {
            break;
        };
        days.remove(&oldest);
    }
}

fn truncate_str(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        s.to_string()
    } else {
        s.chars().take(max_chars).collect()
    }
}

fn format_compact_count(n: u64) -> String {
    if n >= 1_000_000_000 {
        format!("{:.2}B", n as f64 / 1_000_000_000.0)
    } else if n >= 1_000_000 {
        format!("{:.2}M", n as f64 / 1_000_000.0)
    } else if n >= 1_000 {
        format!("{:.1}k", n as f64 / 1_000.0)
    } else {
        n.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_req(model: &str, prompt: u64, comp: u64, cached: u64, tps: Option<f64>) -> CompletedRequestUsage {
        CompletedRequestUsage {
            model: Some(model.into()),
            is_model_request: true,
            succeeded: true,
            prompt_tokens: prompt,
            completion_tokens: comp,
            cached_tokens: cached,
            tok_per_sec: tps,
        }
    }

    #[test]
    fn persists_and_aggregates_by_period() {
        let dir = std::env::temp_dir().join(format!(
            "superviser-usage-history-test-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("usage-history.json");

        let today = NaiveDate::from_ymd_opt(2026, 12, 26).unwrap();
        let days_5_ago = today - chrono::Duration::days(5);
        let days_20_ago = today - chrono::Duration::days(20);
        let days_60_ago = today - chrono::Duration::days(60);

        {
            let store = UsageHistoryStore::load(path.clone());
            store.record_request_on_date(today, mk_req("qwen4-35b", 10_000, 2_000, 6_000, Some(60.0)));
            store.record_request_on_date(days_5_ago, mk_req("qwen4-35b", 20_000, 4_000, 10_000, Some(50.0)));
            store.record_request_on_date(days_20_ago, mk_req("gemma4-27b", 30_000, 5_000, 0, Some(40.0)));
            store.record_request_on_date(days_60_ago, mk_req("llama-8b", 5_000, 1_000, 0, Some(90.0)));
            store.record_guard_verdict_on_date(today, Verdict::Passed);
            store.record_guard_verdict_on_date(today, Verdict::Suspicious);
            store.record_guard_verdict_on_date(today, Verdict::Blocked);
            store.flush();
        }

        // Reload from disk to verify persistence.
        let reloaded = UsageHistoryStore::load(path);

        let today_sum = reloaded.summary_as_of(UsagePeriod::Today, today);
        assert_eq!(today_sum.active_days, 1);
        assert_eq!(today_sum.prompt_tokens, 10_000);
        assert_eq!(today_sum.completion_tokens, 2_000);
        assert_eq!(today_sum.cached_tokens, 6_000);
        assert_eq!(today_sum.cache_hit_pct(), Some(60));
        assert_eq!(today_sum.guard_checked, 3);
        assert_eq!(today_sum.guard_warned, 1);
        assert_eq!(today_sum.guard_blocked, 1);

        let week_sum = reloaded.summary_as_of(UsagePeriod::Days7, today);
        assert_eq!(week_sum.active_days, 2);
        assert_eq!(week_sum.prompt_tokens, 30_000);
        assert_eq!(week_sum.completion_tokens, 6_000);

        let month_sum = reloaded.summary_as_of(UsagePeriod::Days30, today);
        assert_eq!(month_sum.active_days, 3);
        assert_eq!(month_sum.top_models.len(), 2);
        assert_eq!(month_sum.top_models[0].model, "qwen4-35b");
        assert_eq!(month_sum.top_models[1].model, "gemma4-27b");

        let all_sum = reloaded.summary_as_of(UsagePeriod::AllTime, today);
        assert_eq!(all_sum.active_days, 4);
        assert_eq!(all_sum.total_tokens(), 77_000);
        assert!(all_sum.estimated_cloud_savings_usd > 0.0);
        let text = all_sum.format_shareable_summary(UsagePeriod::AllTime);
        assert!(text.contains("qwen4-35b"));
        assert!(text.contains("Est. cloud API spend saved"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cloud_savings_handles_cached_tokens_exceeding_prompt() {
        let usd = estimate_cloud_savings_usd(1_000_000, 2_000_000, 1_000_000);
        // 1M cached input ($0.30) + 1M output ($15.00) = $15.30
        assert!((usd - 15.30).abs() < 1e-6);
    }
}
