//! Host-side RSS/Atom news reader and Open-Meteo weather tools for local models.
//!
//! Gives local models safe, structured access to up-to-date world/science/tech news and current
//! weather forecasts without arbitrary web scraping:
//! - Strictly read-only, gated by project `Network::Internet` and the `"web"` tool group.
//! - Curated neutral, trustworthy public-service & science/tech RSS/Atom feeds out of the box,
//!   plus user-configurable toggles and custom HTTPS feeds persisted in `<data>/feeds/state.json`.
//! - SSRF-hardened HTTP fetches (HTTPS-only, DNS/IP validation rejecting private/loopback/
//!   link-local/CGNAT ranges, pinned IP resolution, safe redirect re-validation, bounded bodies).
//! - Free, open-source Open-Meteo geocoding + forecast API (zero API keys required).
//! - Short in-memory TTL caching (10 minutes) so repeated turns stay fast and polite.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use chrono::{DateTime, Utc};
use entropy::{ApprovalPolicy, OutputCallback, ToolProvider};
use futures_util::future::join_all;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use superviser_core::paths::{Paths, write_private};
use tokio::sync::watch;

use crate::events::{AppEvent, EventBus};

pub const TOOL_NEWS_HEADLINES: &str = "news_headlines";
pub const TOOL_GET_WEATHER: &str = "get_weather";

const FETCH_TIMEOUT: Duration = Duration::from_secs(10);
const CACHE_TTL: Duration = Duration::from_secs(10 * 60);
const MAX_FEED_BYTES: usize = 1_500_000;
const MAX_WEATHER_BYTES: usize = 256 * 1024;
const MAX_REDIRECTS: usize = 3;
const MAX_SUMMARY_CHARS: usize = 260;
const MAX_TITLE_CHARS: usize = 180;
const DEFAULT_HEADLINE_LIMIT: usize = 10;
const MAX_HEADLINE_LIMIT: usize = 25;
const MAX_CUSTOM_FEEDS: usize = 50;

fn default_true() -> bool {
    true
}

fn default_celsius() -> String {
    "celsius".to_string()
}

/// One configured RSS/Atom news feed (built-in curated or user-added custom).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FeedEntry {
    pub id: String,
    pub name: String,
    pub url: String,
    pub category: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub custom: bool,
}

/// Curated neutral, trustworthy RSS/Atom news feeds offered out of the box.
pub fn default_feeds() -> Vec<FeedEntry> {
    vec![
        FeedEntry {
            id: "bbc-world".into(),
            name: "BBC News — World".into(),
            url: "https://feeds.bbci.co.uk/news/world/rss.xml".into(),
            category: "World".into(),
            enabled: true,
            custom: false,
        },
        FeedEntry {
            id: "npr-news".into(),
            name: "NPR News".into(),
            url: "https://feeds.npr.org/1001/rss.xml".into(),
            category: "World".into(),
            enabled: true,
            custom: false,
        },
        FeedEntry {
            id: "dw-world".into(),
            name: "Deutsche Welle (DW) — World".into(),
            url: "https://rss.dw.com/rdf/rss-en-world".into(),
            category: "World".into(),
            enabled: true,
            custom: false,
        },
        FeedEntry {
            id: "france24-world".into(),
            name: "France 24 — World".into(),
            url: "https://www.france24.com/en/rss".into(),
            category: "World".into(),
            enabled: true,
            custom: false,
        },
        FeedEntry {
            id: "nature-news".into(),
            name: "Nature — Science News".into(),
            url: "https://www.nature.com/nature.rss".into(),
            category: "Science".into(),
            enabled: true,
            custom: false,
        },
        FeedEntry {
            id: "ars-technica".into(),
            name: "Ars Technica".into(),
            url: "https://feeds.arstechnica.com/arstechnica/index".into(),
            category: "Tech".into(),
            enabled: true,
            custom: false,
        },
        FeedEntry {
            id: "nrk-toppsaker".into(),
            name: "NRK — Toppsaker (Norway)".into(),
            url: "https://www.nrk.no/toppsaker.rss".into(),
            category: "Nordic".into(),
            enabled: false,
            custom: false,
        },
        FeedEntry {
            id: "sciencedaily".into(),
            name: "ScienceDaily — Top Science".into(),
            url: "https://www.sciencedaily.com/rss/top.xml".into(),
            category: "Science".into(),
            enabled: false,
            custom: false,
        },
        FeedEntry {
            id: "hacker-news".into(),
            name: "Hacker News — Front Page".into(),
            url: "https://hnrss.org/frontpage".into(),
            category: "Tech".into(),
            enabled: false,
            custom: false,
        },
    ]
}

/// Persisted RSS News Reader & Weather tool settings (`<data>/feeds/state.json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FeedsSettings {
    #[serde(default = "default_true")]
    pub news_enabled: bool,
    #[serde(default = "default_true")]
    pub weather_enabled: bool,
    #[serde(default)]
    pub default_location: String,
    #[serde(default = "default_celsius")]
    pub temperature_unit: String,
    #[serde(default = "default_feeds")]
    pub feeds: Vec<FeedEntry>,
}

impl Default for FeedsSettings {
    fn default() -> Self {
        Self {
            news_enabled: true,
            weather_enabled: true,
            default_location: String::new(),
            temperature_unit: default_celsius(),
            feeds: default_feeds(),
        }
    }
}

impl FeedsSettings {
    /// Ensures any newly added built-in feeds appear while preserving user toggles and custom feeds.
    fn merge_defaults(mut self) -> Self {
        let mut seen_ids: HashSet<String> = self.feeds.iter().map(|f| f.id.clone()).collect();
        for builtin in default_feeds() {
            if seen_ids.insert(builtin.id.clone()) {
                self.feeds.push(builtin);
            }
        }
        if !matches!(self.temperature_unit.as_str(), "celsius" | "fahrenheit") {
            self.temperature_unit = default_celsius();
        }
        self
    }

    pub fn enabled_feeds(&self) -> Vec<FeedEntry> {
        self.feeds.iter().filter(|f| f.enabled).cloned().collect()
    }

    pub fn is_fahrenheit(&self) -> bool {
        self.temperature_unit.eq_ignore_ascii_case("fahrenheit")
    }
}

/// One normalized headline parsed from an RSS 2.0, RSS 1.0/RDF, or Atom feed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeedHeadline {
    pub source: String,
    pub category: String,
    pub title: String,
    pub summary: String,
    pub link: String,
    pub published_raw: Option<String>,
    pub published_unix: Option<i64>,
}

struct CachedFeed {
    fetched_at: Instant,
    items: Vec<FeedHeadline>,
}

struct CachedWeather {
    fetched_at: Instant,
    report: String,
}

/// Manages live RSS/Atom news feeds and Open-Meteo weather queries with persistent settings and
/// short in-memory caching.
pub struct FeedsManager {
    paths: Paths,
    bus: EventBus,
    settings: Mutex<FeedsSettings>,
    feed_cache: Mutex<HashMap<String, CachedFeed>>,
    weather_cache: Mutex<HashMap<String, CachedWeather>>,
}

impl FeedsManager {
    pub fn new(paths: Paths, bus: EventBus) -> Self {
        let settings = std::fs::read_to_string(paths.feeds_state())
            .ok()
            .and_then(|s| serde_json::from_str::<FeedsSettings>(&s).ok())
            .map(FeedsSettings::merge_defaults)
            .unwrap_or_default();
        Self {
            paths,
            bus,
            settings: Mutex::new(settings),
            feed_cache: Mutex::new(HashMap::new()),
            weather_cache: Mutex::new(HashMap::new()),
        }
    }

    pub fn settings(&self) -> FeedsSettings {
        self.settings
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn has_any_enabled_tool(&self) -> bool {
        let s = self.settings();
        let news_ready = s.news_enabled && s.feeds.iter().any(|f| f.enabled);
        news_ready || s.weather_enabled
    }

    fn try_update_settings<R>(
        &self,
        mutate: impl FnOnce(&mut FeedsSettings) -> anyhow::Result<R>,
    ) -> anyhow::Result<(FeedsSettings, R)> {
        let (updated, result) = {
            let mut guard = self.settings.lock().unwrap_or_else(|e| e.into_inner());
            let mut candidate = guard.clone();
            let result = mutate(&mut candidate)?;
            candidate.default_location = candidate
                .default_location
                .trim()
                .chars()
                .take(100)
                .collect();
            if !matches!(candidate.temperature_unit.as_str(), "celsius" | "fahrenheit") {
                candidate.temperature_unit = default_celsius();
            }
            let payload = serde_json::to_string_pretty(&candidate)?;
            write_private(&self.paths.feeds_state(), payload.as_bytes())
                .context("saving feeds settings")?;
            *guard = candidate.clone();
            (candidate, result)
        };
        self.bus.emit(AppEvent::Knowledge);
        Ok((updated, result))
    }

    pub fn update_settings(
        &self,
        mutate: impl FnOnce(&mut FeedsSettings),
    ) -> anyhow::Result<FeedsSettings> {
        let (updated, ()) = self.try_update_settings(|s| {
            mutate(s);
            Ok(())
        })?;
        Ok(updated)
    }

    pub fn set_feed_enabled(&self, feed_id: &str, enabled: bool) -> anyhow::Result<FeedsSettings> {
        self.update_settings(|s| {
            if let Some(feed) = s.feeds.iter_mut().find(|f| f.id == feed_id) {
                feed.enabled = enabled;
            }
        })
    }

    pub fn add_custom_feed(&self, name: &str, url: &str) -> anyhow::Result<FeedEntry> {
        let clean_name: String = name
            .trim()
            .chars()
            .filter(|c| !c.is_control())
            .take(80)
            .collect();
        if clean_name.is_empty() {
            bail!("Enter a display name for the RSS feed.");
        }
        let parsed = validate_public_https_url(url)?;
        let normalized_url = parsed.to_string();

        let slug: String = clean_name
            .to_ascii_lowercase()
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .collect();
        let slug = slug.trim_matches('-');
        let base_id = if slug.is_empty() {
            "custom-feed".to_string()
        } else {
            format!("custom-{slug}")
        };

        let (_, entry) = self.try_update_settings(|s| {
            let custom_count = s.feeds.iter().filter(|f| f.custom).count();
            if custom_count >= MAX_CUSTOM_FEEDS {
                bail!("Reached the maximum of {MAX_CUSTOM_FEEDS} custom feeds.");
            }
            if s.feeds
                .iter()
                .any(|f| f.url.eq_ignore_ascii_case(&normalized_url))
            {
                bail!("This feed URL is already in your list.");
            }
            let mut id = base_id.clone();
            let mut suffix = 2u32;
            while s.feeds.iter().any(|f| f.id == id) {
                id = format!("{base_id}-{suffix}");
                suffix += 1;
            }
            let entry = FeedEntry {
                id,
                name: clean_name,
                url: normalized_url,
                category: "Custom".into(),
                enabled: true,
                custom: true,
            };
            s.feeds.push(entry.clone());
            Ok(entry)
        })?;
        Ok(entry)
    }

    pub fn remove_custom_feed(&self, feed_id: &str) -> anyhow::Result<bool> {
        let mut removed = false;
        self.update_settings(|s| {
            let before = s.feeds.len();
            s.feeds.retain(|f| !(f.custom && f.id == feed_id));
            removed = s.feeds.len() != before;
        })?;
        Ok(removed)
    }

    pub fn clear_cache(&self) {
        self.feed_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.weather_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    /// Fetches headlines from enabled feeds matching optional `category`, `feed`, and `query` filters.
    pub async fn fetch_headlines(
        &self,
        query: Option<&str>,
        category: Option<&str>,
        feed_filter: Option<&str>,
        limit: usize,
    ) -> anyhow::Result<String> {
        let settings = self.settings();
        if !settings.news_enabled {
            bail!("RSS news reader is disabled in Settings → Knowledge.");
        }
        let mut targets: Vec<FeedEntry> = settings.enabled_feeds();
        if targets.is_empty() {
            bail!("No RSS news feeds are enabled. Turn on at least one feed in Settings → Knowledge.");
        }

        if let Some(cat) = category.map(str::trim).filter(|s| !s.is_empty()) {
            let cat_l = cat.to_ascii_lowercase();
            let filtered: Vec<FeedEntry> = targets
                .iter()
                .filter(|f| f.category.to_ascii_lowercase().contains(&cat_l))
                .cloned()
                .collect();
            if filtered.is_empty() {
                let cats: Vec<String> = targets
                    .iter()
                    .map(|f| f.category.clone())
                    .collect::<HashSet<_>>()
                    .into_iter()
                    .collect();
                bail!(
                    "No enabled feeds match category '{cat}'. Available categories: {}",
                    cats.join(", ")
                );
            }
            targets = filtered;
        }

        if let Some(ff) = feed_filter.map(str::trim).filter(|s| !s.is_empty()) {
            let ff_l = ff.to_ascii_lowercase();
            let filtered: Vec<FeedEntry> = targets
                .iter()
                .filter(|f| {
                    f.id.to_ascii_lowercase().contains(&ff_l)
                        || f.name.to_ascii_lowercase().contains(&ff_l)
                })
                .cloned()
                .collect();
            if filtered.is_empty() {
                let names: Vec<&str> = targets.iter().map(|f| f.name.as_str()).collect();
                bail!(
                    "No enabled feeds match '{ff}'. Enabled feeds: {}",
                    names.join(", ")
                );
            }
            targets = filtered;
        }

        let results = join_all(targets.into_iter().map(|feed| async move {
            let res = self.fetch_one_feed(&feed).await;
            (feed.name, res)
        }))
        .await;

        let mut all_items: Vec<FeedHeadline> = Vec::new();
        let mut ok_sources: Vec<String> = Vec::new();
        let mut failed_sources: Vec<String> = Vec::new();

        for (name, res) in results {
            match res {
                Ok(items) => {
                    ok_sources.push(name);
                    all_items.extend(items);
                }
                Err(err) => {
                    tracing::warn!("RSS feed '{name}' fetch failed: {err:#}");
                    failed_sources.push(format!("{name} ({err})"));
                }
            }
        }

        if ok_sources.is_empty() {
            bail!(
                "Could not fetch any enabled RSS feeds: {}",
                failed_sources.join("; ")
            );
        }

        // Sort newest-first when publication timestamps are available, preserving source diversity
        // on ties.
        all_items.sort_by(|a, b| {
            b.published_unix
                .unwrap_or(i64::MIN)
                .cmp(&a.published_unix.unwrap_or(i64::MIN))
                .then_with(|| a.source.cmp(&b.source))
        });

        // Deduplicate by normalized lowercase title.
        let mut seen_titles: HashSet<String> = HashSet::new();
        all_items.retain(|item| seen_titles.insert(item.title.to_ascii_lowercase()));

        if let Some(q) = query.map(str::trim).filter(|s| !s.is_empty()) {
            let terms: Vec<String> = q
                .split_whitespace()
                .map(|w| w.to_ascii_lowercase())
                .filter(|w| !w.is_empty())
                .collect();
            if !terms.is_empty() {
                all_items.retain(|item| {
                    let hay = format!(
                        "{} {} {}",
                        item.title.to_ascii_lowercase(),
                        item.summary.to_ascii_lowercase(),
                        item.source.to_ascii_lowercase()
                    );
                    terms.iter().all(|t| hay.contains(t))
                });
            }
        }

        let limit = limit.clamp(1, MAX_HEADLINE_LIMIT);
        let total_matches = all_items.len();
        all_items.truncate(limit);

        let now_str = Utc::now().format("%Y-%m-%d %H:%M UTC");
        let mut out = format!(
            "Latest headlines as of {now_str} (sources: {}):\n",
            ok_sources.join(", ")
        );
        if all_items.is_empty() {
            if let Some(q) = query.map(str::trim).filter(|s| !s.is_empty()) {
                out.push_str(&format!("\nNo recent headlines matched \"{q}\".\n"));
            } else {
                out.push_str("\nNo headlines found in the enabled feeds.\n");
            }
        } else {
            for (idx, item) in all_items.iter().enumerate() {
                let date_part = item
                    .published_unix
                    .and_then(|ts| DateTime::<Utc>::from_timestamp(ts, 0))
                    .map(|dt| format!(" · {}", dt.format("%Y-%m-%d %H:%M UTC")))
                    .or_else(|| {
                        item.published_raw
                            .as_deref()
                            .filter(|s| !s.is_empty())
                            .map(|s| format!(" · {s}"))
                    })
                    .unwrap_or_default();
                out.push_str(&format!(
                    "\n[{}] **{}** ({}{})\n",
                    idx + 1,
                    item.title,
                    item.source,
                    date_part
                ));
                if !item.summary.is_empty() {
                    out.push_str(&format!("    {}\n", item.summary));
                }
                if !item.link.is_empty() {
                    out.push_str(&format!("    Link: {}\n", item.link));
                }
            }
            if total_matches > all_items.len() {
                out.push_str(&format!(
                    "\nShowing {} of {} matching items (increase `limit` or refine `query`/`category`/`feed`).\n",
                    all_items.len(),
                    total_matches
                ));
            }
        }
        if !failed_sources.is_empty() {
            out.push_str(&format!(
                "\nNote: {} feed(s) temporarily unavailable: {}\n",
                failed_sources.len(),
                failed_sources.join("; ")
            ));
        }
        Ok(out)
    }

    async fn fetch_one_feed(&self, feed: &FeedEntry) -> anyhow::Result<Vec<FeedHeadline>> {
        {
            let cache = self.feed_cache.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(hit) = cache.get(&feed.url)
                && hit.fetched_at.elapsed() < CACHE_TTL
            {
                return Ok(hit.items.clone());
            }
        }

        let body = safe_https_get_text(&feed.url, MAX_FEED_BYTES).await?;
        let items = parse_feed_xml(&body, &feed.name, &feed.category)
            .with_context(|| format!("parsing XML from {}", feed.name))?;

        {
            let mut cache = self.feed_cache.lock().unwrap_or_else(|e| e.into_inner());
            cache.retain(|_, v| v.fetched_at.elapsed() < CACHE_TTL);
            cache.insert(
                feed.url.clone(),
                CachedFeed {
                    fetched_at: Instant::now(),
                    items: items.clone(),
                },
            );
        }
        Ok(items)
    }

    /// Fetches current weather and a multi-day forecast for `location` (or saved `default_location`)
    /// using Open-Meteo's free open-data Geocoding + Forecast APIs.
    pub async fn fetch_weather(
        &self,
        location: Option<&str>,
        days: u8,
    ) -> anyhow::Result<String> {
        let settings = self.settings();
        if !settings.weather_enabled {
            bail!("Weather tool is disabled in Settings → Knowledge.");
        }
        let loc_query = location
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| settings.default_location.trim());
        if loc_query.is_empty() {
            bail!(
                "No location provided and no default weather city is configured. \
                 Pass a `location` (e.g. \"Oslo\", \"London\", \"Tokyo\") or set a default city in Settings → Knowledge."
            );
        }
        let days = days.clamp(1, 7);
        let fahrenheit = settings.is_fahrenheit();
        let cache_key = format!(
            "{}:{days}:{}",
            loc_query.to_ascii_lowercase(),
            if fahrenheit { "f" } else { "c" }
        );
        {
            let cache = self.weather_cache.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(hit) = cache.get(&cache_key)
                && hit.fetched_at.elapsed() < CACHE_TTL
            {
                return Ok(hit.report.clone());
            }
        }

        let mut geo_url = reqwest::Url::parse("https://geocoding-api.open-meteo.com/v1/search")?;
        geo_url
            .query_pairs_mut()
            .append_pair("name", loc_query)
            .append_pair("count", "1")
            .append_pair("language", "en")
            .append_pair("format", "json");
        let geo_raw = safe_https_get_text(geo_url.as_str(), MAX_WEATHER_BYTES).await?;
        let geo_json: Value = serde_json::from_str(&geo_raw).context("parsing Open-Meteo geocoding JSON")?;
        let place = geo_json
            .get("results")
            .and_then(Value::as_array)
            .and_then(|arr| arr.first())
            .ok_or_else(|| anyhow::anyhow!("Could not find location \"{loc_query}\"."))?;

        let lat = place["latitude"]
            .as_f64()
            .context("geocoding response missing latitude")?;
        let lon = place["longitude"]
            .as_f64()
            .context("geocoding response missing longitude")?;
        let place_name = place["name"].as_str().unwrap_or(loc_query);
        let admin = place["admin1"].as_str().unwrap_or("");
        let country = place["country"].as_str().unwrap_or("");
        let display_place = match (admin.is_empty(), country.is_empty()) {
            (false, false) if !admin.eq_ignore_ascii_case(place_name) => {
                format!("{place_name}, {admin}, {country}")
            }
            (_, false) => format!("{place_name}, {country}"),
            _ => place_name.to_string(),
        };

        let mut wx_url = reqwest::Url::parse("https://api.open-meteo.com/v1/forecast")?;
        {
            let mut q = wx_url.query_pairs_mut();
            q.append_pair("latitude", &format!("{lat:.4}"));
            q.append_pair("longitude", &format!("{lon:.4}"));
            q.append_pair(
                "current",
                "temperature_2m,apparent_temperature,relative_humidity_2m,precipitation,weather_code,wind_speed_10m",
            );
            q.append_pair(
                "daily",
                "weather_code,temperature_2m_max,temperature_2m_min,precipitation_probability_max,precipitation_sum",
            );
            q.append_pair("forecast_days", &days.to_string());
            q.append_pair("timezone", "auto");
            if fahrenheit {
                q.append_pair("temperature_unit", "fahrenheit");
                q.append_pair("wind_speed_unit", "mph");
            }
        }
        let wx_raw = safe_https_get_text(wx_url.as_str(), MAX_WEATHER_BYTES).await?;
        let wx: Value = serde_json::from_str(&wx_raw).context("parsing Open-Meteo forecast JSON")?;

        let report = format_weather_report(&display_place, &wx, fahrenheit);

        {
            let mut cache = self.weather_cache.lock().unwrap_or_else(|e| e.into_inner());
            cache.retain(|_, v| v.fetched_at.elapsed() < CACHE_TTL);
            cache.insert(
                cache_key,
                CachedWeather {
                    fetched_at: Instant::now(),
                    report: report.clone(),
                },
            );
        }
        Ok(report)
    }
}

/// Host-side Entropy [`ToolProvider`] exposing `news_headlines` and `get_weather`.
pub struct FeedsToolProvider {
    feeds: Arc<FeedsManager>,
}

impl FeedsToolProvider {
    pub fn new(feeds: Arc<FeedsManager>) -> Self {
        Self { feeds }
    }

    pub fn prompt_guidance(&self) -> String {
        let s = self.feeds.settings();
        let has_news = s.news_enabled && s.feeds.iter().any(|f| f.enabled);
        let has_weather = s.weather_enabled;
        match (has_news, has_weather) {
            (true, true) => {
                let loc_note = if s.default_location.trim().is_empty() {
                    String::new()
                } else {
                    format!(" (default city: {})", s.default_location.trim())
                };
                format!(
                    "\n\n## Live News & Weather\n\
                     Use `news_headlines` to read recent headlines from the user's configured neutral RSS news feeds, \
                     and `get_weather`{loc_note} for up-to-date weather and forecasts. \
                     When `get_weather` succeeds, the app automatically renders a visual weather card below your reply, so keep your text concise and focus on key takeaways."
                )
            }
            (true, false) => "\n\n## Live News\n\
                              Use `news_headlines` to read recent headlines from the user's configured neutral RSS news feeds."
                .into(),
            (false, true) => {
                let loc_note = if s.default_location.trim().is_empty() {
                    String::new()
                } else {
                    format!(" (default city: {})", s.default_location.trim())
                };
                format!(
                    "\n\n## Live Weather\n\
                     Use `get_weather`{loc_note} for up-to-date weather and forecasts. \
                     When `get_weather` succeeds, the app automatically renders a visual weather card below your reply, so keep your text concise and focus on key takeaways."
                )
            }
            (false, false) => String::new(),
        }
    }
}

impl ToolProvider for FeedsToolProvider {
    fn definitions(&self) -> Vec<Value> {
        let s = self.feeds.settings();
        let mut defs = Vec::new();
        if s.news_enabled && s.feeds.iter().any(|f| f.enabled) {
            defs.push(json!({
                "type": "function",
                "function": {
                    "name": TOOL_NEWS_HEADLINES,
                    "description": "Read latest news headlines and summaries from configured neutral RSS/Atom feeds.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "query": {
                                "type": "string",
                                "description": "Optional keyword filter across titles and summaries."
                            },
                            "category": {
                                "type": "string",
                                "description": "Optional feed category filter (e.g. World, Science, Tech, Nordic, Custom)."
                            },
                            "feed": {
                                "type": "string",
                                "description": "Optional feed name or id filter (e.g. BBC, NPR, DW, Nature)."
                            },
                            "limit": {
                                "type": "integer",
                                "description": "Max headlines to return (1..25, default 10)."
                            }
                        }
                    }
                }
            }));
        }
        if s.weather_enabled {
            defs.push(json!({
                "type": "function",
                "function": {
                    "name": TOOL_GET_WEATHER,
                    "description": "Get current weather conditions and a multi-day forecast via Open-Meteo.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "location": {
                                "type": "string",
                                "description": "City or place name (e.g. 'Oslo', 'London', 'Tokyo'). Optional if a default city is set."
                            },
                            "days": {
                                "type": "integer",
                                "description": "Forecast days (1..7, default 3)."
                            }
                        }
                    }
                }
            }));
        }
        defs
    }

    fn handles(&self, name: &str) -> bool {
        let s = self.feeds.settings();
        match name {
            TOOL_NEWS_HEADLINES => s.news_enabled && s.feeds.iter().any(|f| f.enabled),
            TOOL_GET_WEATHER => s.weather_enabled,
            _ => false,
        }
    }

    fn replay_policy(&self, _name: &str) -> entropy::ReplayPolicy {
        entropy::ReplayPolicy::Safe
    }

    fn needs_approval(&self, _name: &str, _policy: ApprovalPolicy) -> bool {
        false
    }

    fn run(
        &self,
        name: &str,
        args: &str,
        mut cancelled: watch::Receiver<bool>,
        _output: Option<OutputCallback>,
    ) -> Pin<Box<dyn Future<Output = String> + Send>> {
        let feeds = Arc::clone(&self.feeds);
        let name = name.to_string();
        let args = args.to_string();
        Box::pin(async move {
            if *cancelled.borrow() {
                return "Cancelled.".into();
            }
            let work = async move {
                let parsed: Value = if args.trim().is_empty() {
                    json!({})
                } else {
                    serde_json::from_str(&args).context("parsing tool arguments JSON")?
                };
                match name.as_str() {
                    TOOL_NEWS_HEADLINES => {
                        let query = parsed.get("query").and_then(Value::as_str);
                        let category = parsed.get("category").and_then(Value::as_str);
                        let feed = parsed.get("feed").and_then(Value::as_str);
                        let limit = parsed
                            .get("limit")
                            .and_then(Value::as_u64)
                            .map(|n| n as usize)
                            .unwrap_or(DEFAULT_HEADLINE_LIMIT);
                        feeds.fetch_headlines(query, category, feed, limit).await
                    }
                    TOOL_GET_WEATHER => {
                        let location = parsed.get("location").and_then(Value::as_str);
                        let days = parsed
                            .get("days")
                            .and_then(Value::as_u64)
                            .map(|n| n.clamp(1, 7) as u8)
                            .unwrap_or(3);
                        feeds.fetch_weather(location, days).await
                    }
                    other => bail!("unknown feeds tool: {other}"),
                }
            };
            tokio::select! {
                res = work => match res {
                    Ok(text) => text,
                    Err(err) => format!("Error: {err:#}"),
                },
                _ = cancelled.wait_for(|v| *v) => "Cancelled.".into(),
            }
        })
    }
}

/// Validates that `raw` is a public `https://` URL without credentials, IP literals, or local hostnames.
pub fn validate_public_https_url(raw: &str) -> anyhow::Result<reqwest::Url> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("Feed URL cannot be empty.");
    }
    let url = reqwest::Url::parse(trimmed).context("Invalid feed URL")?;
    if url.scheme() != "https" {
        bail!("Only https:// URLs are allowed.");
    }
    if !url.username().is_empty() || url.password().is_some() {
        bail!("URLs with embedded credentials are not allowed.");
    }
    if let Some(port) = url.port()
        && port != 443
    {
        bail!("Only standard HTTPS port 443 is allowed.");
    }
    // `Url::domain()` returns `None` for all `Host::Ipv4(_)` and `Host::Ipv6(_)` literals
    // (including bracketed IPv6 and numeric/hex IPv4 encodings).
    let Some(domain) = url.domain() else {
        if url.host().is_some() {
            bail!("Direct IP address URLs are not allowed.");
        }
        bail!("URL is missing a hostname");
    };
    let host = domain.trim_end_matches('.').to_ascii_lowercase();
    if host.is_empty() {
        bail!("URL is missing a hostname");
    }
    if host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .parse::<IpAddr>()
        .is_ok()
    {
        bail!("Direct IP address URLs are not allowed.");
    }
    if host == "localhost"
        || host.ends_with(".localhost")
        || host.ends_with(".local")
        || host.ends_with(".internal")
        || host.ends_with(".lan")
        || host.ends_with(".home.arpa")
        || !host.contains('.')
    {
        bail!("Local or private hostnames are not allowed.");
    }
    Ok(url)
}

fn is_global_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_global_v4(v4),
        IpAddr::V6(v6) => {
            if let Some(mapped) = v6.to_ipv4_mapped() {
                return is_global_v4(mapped);
            }
            let segs = v6.segments();
            let seg0 = segs[0];
            let is_unique_local = (seg0 & 0xfe00) == 0xfc00;
            let is_link_local = (seg0 & 0xffc0) == 0xfe80;
            let is_site_local = (seg0 & 0xffc0) == 0xfec0;
            let is_doc = seg0 == 0x2001 && segs[1] == 0x0db8;
            // NAT64 well-known prefix (64:ff9b::/96) and local-use prefix (64:ff9b:1::/48).
            let is_nat64_well_known = seg0 == 0x0064
                && segs[1] == 0xff9b
                && segs[2] == 0
                && segs[3] == 0
                && segs[4] == 0
                && segs[5] == 0;
            let is_nat64_local = seg0 == 0x0064 && segs[1] == 0xff9b && segs[2] == 0x0001;
            // Discard-only (100::/64), Teredo (2001::/32), 6to4 (2002::/16), IPv4-compatible (::/96).
            let is_discard = seg0 == 0x0100 && segs[1] == 0 && segs[2] == 0 && segs[3] == 0;
            let is_teredo = seg0 == 0x2001 && segs[1] == 0x0000;
            let is_6to4 = seg0 == 0x2002;
            let is_ipv4_compat = segs[0] == 0
                && segs[1] == 0
                && segs[2] == 0
                && segs[3] == 0
                && segs[4] == 0
                && segs[5] == 0;
            !v6.is_loopback()
                && !v6.is_unspecified()
                && !v6.is_multicast()
                && !is_unique_local
                && !is_link_local
                && !is_site_local
                && !is_doc
                && !is_nat64_well_known
                && !is_nat64_local
                && !is_discard
                && !is_teredo
                && !is_6to4
                && !is_ipv4_compat
        }
    }
}

fn is_global_v4(ip: Ipv4Addr) -> bool {
    let [a, b, ..] = ip.octets();
    let is_cgnat = a == 100 && (64..=127).contains(&b);
    let is_benchmark = a == 198 && (18..=19).contains(&b);
    let is_this_net = a == 0;
    !ip.is_private()
        && !ip.is_loopback()
        && !ip.is_link_local()
        && !ip.is_broadcast()
        && !ip.is_documentation()
        && !ip.is_multicast()
        && !ip.is_unspecified()
        && !is_cgnat
        && !is_benchmark
        && !is_this_net
        && ip != Ipv4Addr::new(169, 254, 169, 254)
        && ip != Ipv4Addr::new(192, 0, 0, 0)
        && !(a >= 240)
}

/// Performs an SSRF-hardened HTTPS GET (DNS resolution check + IP pinning + safe redirect loop +
/// bounded body read).
async fn safe_https_get_text(initial_url: &str, max_bytes: usize) -> anyhow::Result<String> {
    let mut current = validate_public_https_url(initial_url)?;

    for hop in 0..=MAX_REDIRECTS {
        let host = current
            .host_str()
            .context("URL missing host")?
            .to_string();
        let port = current.port_or_known_default().unwrap_or(443);

        let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host.as_str(), port))
            .await
            .with_context(|| format!("resolving {host}"))?
            .collect();
        if addrs.is_empty() {
            bail!("DNS lookup returned no addresses for {host}");
        }
        for addr in &addrs {
            if !is_global_ip(addr.ip()) {
                bail!("Refused non-public IP address {} for {host}", addr.ip());
            }
        }

        let client = reqwest::Client::builder()
            .user_agent("AgentSuperviser/0.5 (RSS/Weather Reader)")
            .timeout(FETCH_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .resolve_to_addrs(&host, &addrs)
            .build()
            .context("building pinned HTTPS client")?;

        let mut resp = client
            .get(current.clone())
            .send()
            .await
            .with_context(|| format!("fetching {host}"))?;

        let status = resp.status();
        if status.is_redirection() {
            if hop == MAX_REDIRECTS {
                bail!("Too many redirects fetching {host}");
            }
            let loc = resp
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .context("redirect missing Location header")?;
            let next_url = current.join(loc).context("invalid redirect URL")?;
            current = validate_public_https_url(next_url.as_str())?;
            continue;
        }

        if !status.is_success() {
            bail!("HTTP {} from {host}", status.as_u16());
        }

        let mut buf = Vec::new();
        while let Some(chunk) = resp.chunk().await.context("reading response body")? {
            if buf.len().saturating_add(chunk.len()) > max_bytes {
                let remaining = max_bytes.saturating_sub(buf.len());
                buf.extend_from_slice(&chunk[..remaining]);
                break;
            }
            buf.extend_from_slice(&chunk);
        }
        return Ok(String::from_utf8_lossy(&buf).into_owned());
    }

    bail!("Failed fetching {initial_url}");
}

/// Parses RSS 2.0, RSS 1.0/RDF, or Atom XML into normalized [`FeedHeadline`] records.
pub fn parse_feed_xml(xml: &str, source: &str, category: &str) -> anyhow::Result<Vec<FeedHeadline>> {
    let trimmed = xml.trim_start_matches('\u{feff}').trim();
    let doc = roxmltree::Document::parse(trimmed).context("invalid XML feed")?;
    let mut items = Vec::new();

    for node in doc.descendants().filter(|n| n.is_element()) {
        let tag = node.tag_name().name();
        if tag.eq_ignore_ascii_case("item") {
            let title = child_text(node, &["title"]).unwrap_or_default();
            let title = sanitize_text(&title, MAX_TITLE_CHARS);
            if title.is_empty() {
                continue;
            }
            let summary_raw = child_text(node, &["description", "summary", "encoded"]).unwrap_or_default();
            let summary = sanitize_text(&summary_raw, MAX_SUMMARY_CHARS);
            let link = child_text(node, &["link"])
                .map(|s| sanitize_link(&s))
                .unwrap_or_default();
            let pub_raw = child_text(node, &["pubDate", "date", "published", "updated"])
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            let published_unix = pub_raw.as_deref().and_then(parse_feed_timestamp);
            items.push(FeedHeadline {
                source: source.to_string(),
                category: category.to_string(),
                title,
                summary,
                link,
                published_raw: pub_raw,
                published_unix,
            });
        } else if tag.eq_ignore_ascii_case("entry") {
            let title = child_text(node, &["title"]).unwrap_or_default();
            let title = sanitize_text(&title, MAX_TITLE_CHARS);
            if title.is_empty() {
                continue;
            }
            let summary_raw = child_text(node, &["summary", "content"]).unwrap_or_default();
            let summary = sanitize_text(&summary_raw, MAX_SUMMARY_CHARS);
            let link = atom_entry_link(node)
                .map(|s| sanitize_link(&s))
                .unwrap_or_default();
            let pub_raw = child_text(node, &["published", "updated"])
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            let published_unix = pub_raw.as_deref().and_then(parse_feed_timestamp);
            items.push(FeedHeadline {
                source: source.to_string(),
                category: category.to_string(),
                title,
                summary,
                link,
                published_raw: pub_raw,
                published_unix,
            });
        }
    }
    Ok(items)
}

fn child_text(parent: roxmltree::Node<'_, '_>, names: &[&str]) -> Option<String> {
    for want in names {
        for child in parent.children().filter(|c| c.is_element()) {
            if child.tag_name().name().eq_ignore_ascii_case(want) {
                let mut text = String::new();
                for desc in child.descendants().filter(|d| d.is_text()) {
                    if let Some(t) = desc.text() {
                        text.push_str(t);
                    }
                }
                if !text.trim().is_empty() {
                    return Some(text);
                }
            }
        }
    }
    None
}

fn atom_entry_link(entry: roxmltree::Node<'_, '_>) -> Option<String> {
    let mut fallback: Option<String> = None;
    for child in entry.children().filter(|c| c.is_element()) {
        if child.tag_name().name().eq_ignore_ascii_case("link") {
            let href = child
                .attribute("href")
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .or_else(|| child.text().map(|t| t.trim().to_string()).filter(|s| !s.is_empty()));
            let Some(href) = href else { continue };
            let rel = child.attribute("rel").unwrap_or("alternate");
            if rel.eq_ignore_ascii_case("alternate") {
                return Some(href);
            }
            if fallback.is_none() {
                fallback = Some(href);
            }
        }
    }
    fallback
}

fn sanitize_link(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.starts_with("https://") || trimmed.starts_with("http://") {
        trimmed
            .chars()
            .filter(|c| !c.is_control() && !c.is_whitespace())
            .take(400)
            .collect()
    } else {
        String::new()
    }
}

/// Strips HTML tags, decodes common entities, removes control characters, collapses whitespace,
/// and truncates cleanly to `max_chars`.
pub fn sanitize_text(raw: &str, max_chars: usize) -> String {
    // Strip `<script>...</script>` and `<style>...</style>` blocks first, then any remaining tags.
    let mut stripped = String::with_capacity(raw.len());
    let mut in_tag = false;
    let mut tag_buf = String::new();
    let mut skip_until_close: Option<&'static str> = None;

    for ch in raw.chars() {
        if in_tag {
            if ch == '>' {
                in_tag = false;
                let tag_l = tag_buf.trim().to_ascii_lowercase();
                if let Some(target) = skip_until_close {
                    if tag_l.starts_with(&format!("/{target}")) {
                        skip_until_close = None;
                    }
                } else if tag_l.starts_with("script") {
                    skip_until_close = Some("script");
                } else if tag_l.starts_with("style") {
                    skip_until_close = Some("style");
                }
                tag_buf.clear();
                if skip_until_close.is_none() {
                    stripped.push(' ');
                }
            } else {
                tag_buf.push(ch);
            }
        } else if ch == '<' {
            in_tag = true;
            tag_buf.clear();
        } else if skip_until_close.is_none() {
            stripped.push(ch);
        }
    }

    let decoded = decode_basic_html_entities(&stripped);
    let collapsed: String = decoded
        .split_whitespace()
        .map(|w| {
            w.chars()
                .filter(|c| !c.is_control())
                .collect::<String>()
        })
        .filter(|w| !w.is_empty())
        .collect::<Vec<_>>()
        .join(" ");

    if collapsed.chars().count() <= max_chars {
        collapsed
    } else {
        let cut: String = collapsed.chars().take(max_chars.saturating_sub(1)).collect();
        format!("{}…", cut.trim_end())
    }
}

fn decode_basic_html_entities(s: &str) -> String {
    // `&amp;` goes last so an escaped entity (`&amp;lt;`) decodes once, to `&lt;`, not to `<`.
    s.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'")
        .replace("&nbsp;", " ")
        .replace("&#8217;", "'")
        .replace("&#8216;", "'")
        .replace("&#8220;", "\"")
        .replace("&#8221;", "\"")
        .replace("&#8211;", "–")
        .replace("&#8212;", "—")
        .replace("&amp;", "&")
}

fn parse_feed_timestamp(raw: &str) -> Option<i64> {
    let trimmed = raw.trim();
    if let Ok(dt) = DateTime::parse_from_rfc2822(trimmed) {
        return Some(dt.timestamp());
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(trimmed) {
        return Some(dt.timestamp());
    }
    // Common RSS variant with `GMT` / `UTC` suffix instead of `+0000`.
    let normalized = trimmed
        .replace(" GMT", " +0000")
        .replace(" UTC", " +0000");
    DateTime::parse_from_rfc2822(&normalized)
        .ok()
        .map(|dt| dt.timestamp())
}

fn format_weather_report(place: &str, wx: &Value, fahrenheit: bool) -> String {
    let deg = if fahrenheit { "°F" } else { "°C" };
    let wind_unit = if fahrenheit { "mph" } else { "km/h" };
    let tz = wx["timezone"].as_str().unwrap_or("local");

    let mut out = format!("Weather for **{place}** (timezone: {tz}, source: Open-Meteo):\n");
    if let Some(cur) = wx.get("current") {
        let time = cur["time"].as_str().unwrap_or("");
        let temp = cur["temperature_2m"].as_f64();
        let feels = cur["apparent_temperature"].as_f64();
        let hum = cur["relative_humidity_2m"].as_f64();
        let wind = cur["wind_speed_10m"].as_f64();
        let precip = cur["precipitation"].as_f64();
        let code = cur["weather_code"].as_u64().unwrap_or(0) as u16;
        let cond = wmo_weather_description(code);

        out.push_str(&format!("\nCurrent ({time}): {cond}"));
        if let Some(t) = temp {
            out.push_str(&format!(", {t:.1}{deg}"));
        }
        if let Some(f) = feels {
            out.push_str(&format!(" (feels like {f:.1}{deg})"));
        }
        if let Some(h) = hum {
            out.push_str(&format!(", humidity {h:.0}%"));
        }
        if let Some(w) = wind {
            out.push_str(&format!(", wind {w:.1} {wind_unit}"));
        }
        if let Some(p) = precip
            && p > 0.0
        {
            out.push_str(&format!(", precipitation {p:.1} mm"));
        }
        out.push('\n');
    }

    if let Some(daily) = wx.get("daily")
        && let Some(dates) = daily["time"].as_array()
    {
        let codes = daily["weather_code"].as_array();
        let highs = daily["temperature_2m_max"].as_array();
        let lows = daily["temperature_2m_min"].as_array();
        let probs = daily["precipitation_probability_max"].as_array();
        let sums = daily["precipitation_sum"].as_array();

        out.push_str("\nForecast:\n");
        for (i, d) in dates.iter().enumerate() {
            let date = d.as_str().unwrap_or("?");
            let code = codes
                .and_then(|a| a.get(i))
                .and_then(Value::as_u64)
                .unwrap_or(0) as u16;
            let cond = wmo_weather_description(code);
            let hi = highs.and_then(|a| a.get(i)).and_then(Value::as_f64);
            let lo = lows.and_then(|a| a.get(i)).and_then(Value::as_f64);
            let prob = probs.and_then(|a| a.get(i)).and_then(Value::as_f64);
            let sum = sums.and_then(|a| a.get(i)).and_then(Value::as_f64);

            out.push_str(&format!("- {date}: {cond}"));
            if let (Some(l), Some(h)) = (lo, hi) {
                out.push_str(&format!(", {l:.1}{deg} – {h:.1}{deg}"));
            }
            if let Some(p) = prob {
                out.push_str(&format!(", precip chance {p:.0}%"));
            }
            if let Some(s) = sum
                && s > 0.0
            {
                out.push_str(&format!(" ({s:.1} mm)"));
            }
            out.push('\n');
        }
    }
    out
}

/// Decodes Open-Meteo / WMO weather interpretation codes into plain English.
pub fn wmo_weather_description(code: u16) -> &'static str {
    match code {
        0 => "Clear sky",
        1 => "Mainly clear",
        2 => "Partly cloudy",
        3 => "Overcast",
        45 => "Fog",
        48 => "Depositing rime fog",
        51 => "Light drizzle",
        53 => "Moderate drizzle",
        55 => "Dense drizzle",
        56 | 57 => "Freezing drizzle",
        61 => "Slight rain",
        63 => "Moderate rain",
        65 => "Heavy rain",
        66 | 67 => "Freezing rain",
        71 => "Slight snowfall",
        73 => "Moderate snowfall",
        75 => "Heavy snowfall",
        77 => "Snow grains",
        80 => "Slight rain showers",
        81 => "Moderate rain showers",
        82 => "Violent rain showers",
        85 => "Slight snow showers",
        86 => "Heavy snow showers",
        95 => "Thunderstorm",
        96 | 99 => "Thunderstorm with hail",
        _ => "Unknown conditions",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv6Addr;

    #[test]
    fn html_entities_decode_exactly_once() {
        assert_eq!(decode_basic_html_entities("a &lt;b&gt; &amp; c"), "a <b> & c");
        assert_eq!(decode_basic_html_entities("literal &amp;lt;tag&amp;gt;"), "literal &lt;tag&gt;");
        assert_eq!(decode_basic_html_entities("&amp;amp;"), "&amp;");
    }

    #[test]
    fn parses_rss2_rdf_and_atom_feeds_and_strips_html() {
        let rss2 = r#"<?xml version="1.0" encoding="UTF-8"?>
        <rss version="2.0"><channel><title>BBC</title>
        <item>
          <title>Global climate summit &amp; talks</title>
          <link>https://www.bbc.com/news/1</link>
          <description>&lt;p&gt;Delegates met &lt;script&gt;alert(1)&lt;/script&gt;today.&lt;/p&gt;</description>
          <pubDate>Wed, 16 Dec 2026 12:00:00 GMT</pubDate>
        </item></channel></rss>"#;
        let items = parse_feed_xml(rss2, "BBC News", "World").unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].title, "Global climate summit & talks");
        assert_eq!(items[0].summary, "Delegates met today.");
        assert_eq!(items[0].link, "https://www.bbc.com/news/1");
        assert!(items[0].published_unix.is_some());

        let rdf = r#"<rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"
          xmlns="http://purl.org/rss/1.0/" xmlns:dc="http://purl.org/dc/elements/1.1/">
          <item><title>DW Update</title><link>https://www.dw.com/en/1</link>
          <description>Summary text</description><dc:date>2026-12-16T10:30:00Z</dc:date></item>
        </rdf:RDF>"#;
        let rdf_items = parse_feed_xml(rdf, "DW", "World").unwrap();
        assert_eq!(rdf_items.len(), 1);
        assert_eq!(rdf_items[0].title, "DW Update");
        assert!(rdf_items[0].published_unix.is_some());

        let atom = r#"<feed xmlns="http://www.w3.org/2005/Atom">
          <entry>
            <title>Atom Story</title>
            <link rel="alternate" href="https://example.org/story"/>
            <summary>Clean summary</summary>
            <updated>2026-12-16T11:00:00Z</updated>
          </entry>
        </feed>"#;
        let atom_items = parse_feed_xml(atom, "Example", "Custom").unwrap();
        assert_eq!(atom_items.len(), 1);
        assert_eq!(atom_items[0].link, "https://example.org/story");
        assert_eq!(atom_items[0].summary, "Clean summary");
    }

    #[test]
    fn rejects_non_https_and_private_or_local_urls() {
        assert!(validate_public_https_url("https://feeds.bbci.co.uk/news/world/rss.xml").is_ok());
        assert!(validate_public_https_url("http://feeds.bbci.co.uk/news/world/rss.xml").is_err());
        assert!(validate_public_https_url("https://localhost/feed.xml").is_err());
        assert!(validate_public_https_url("https://127.0.0.1/feed.xml").is_err());
        assert!(validate_public_https_url("https://169.254.169.254/latest").is_err());
        assert!(validate_public_https_url("https://printer.local/rss").is_err());
        assert!(validate_public_https_url("https://user:pass@example.com/rss").is_err());
        assert!(validate_public_https_url("https://example.com:8443/rss").is_err());
        // Direct IPv6 literals and numeric IPv4 literals must be rejected directly.
        assert!(validate_public_https_url("https://[::1]/rss").is_err());
        assert!(validate_public_https_url("https://[2606:4700:4700::1111]/rss").is_err());
        assert!(validate_public_https_url("https://[64:ff9b::127.0.0.1]/rss").is_err());
        assert!(validate_public_https_url("https://2130706433/rss").is_err());
        assert!(validate_public_https_url("https://localhost./rss").is_err());

        assert!(!is_global_ip(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1))));
        assert!(!is_global_ip(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1))));
        assert!(!is_global_ip(IpAddr::V4(Ipv4Addr::new(100, 64, 0, 1))));
        assert!(!is_global_ip(IpAddr::V4(Ipv4Addr::new(169, 254, 169, 254))));
        assert!(!is_global_ip(IpAddr::V6(Ipv6Addr::LOCALHOST)));
        assert!(is_global_ip(IpAddr::V4(Ipv4Addr::new(151, 101, 1, 69))));

        // Hardened IPv6 SSRF ranges: NAT64, site-local, discard, Teredo, 6to4, IPv4-compatible.
        for blocked in [
            "64:ff9b::127.0.0.1",
            "64:ff9b:1::10.0.0.1",
            "fec0::1",
            "100::1",
            "2001::1",
            "2002:7f00:1::1",
            "::127.0.0.1",
            "::169.254.169.254",
            "::ffff:127.0.0.1",
        ] {
            let ip: IpAddr = blocked.parse().unwrap();
            assert!(!is_global_ip(ip), "expected IPv6 SSRF range {blocked} to be blocked");
        }
        assert!(is_global_ip("2606:4700:4700::1111".parse::<IpAddr>().unwrap()));
    }

    #[test]
    fn formats_weather_report_and_wmo_codes() {
        let wx = json!({
            "timezone": "Europe/Oslo",
            "current": {
                "time": "2026-12-17T00:00",
                "temperature_2m": -2.4,
                "apparent_temperature": -6.1,
                "relative_humidity_2m": 82.0,
                "precipitation": 0.2,
                "weather_code": 71,
                "wind_speed_10m": 12.5
            },
            "daily": {
                "time": ["2026-12-17", "2026-12-18"],
                "weather_code": [71, 2],
                "temperature_2m_max": [0.5, 1.8],
                "temperature_2m_min": [-4.2, -3.0],
                "precipitation_probability_max": [65.0, 15.0],
                "precipitation_sum": [2.4, 0.0]
            }
        });
        let report = format_weather_report("Oslo, Norway", &wx, false);
        assert!(report.contains("Oslo, Norway"));
        assert!(report.contains("Slight snowfall"));
        assert!(report.contains("-2.4°C"));
        assert!(report.contains("Partly cloudy"));
        assert_eq!(wmo_weather_description(95), "Thunderstorm");
    }

    #[test]
    fn persists_custom_feeds_and_preserves_defaults() {
        let base = std::env::temp_dir().join(format!("superviser-feeds-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let paths = Paths::at(&base);
        let mgr = FeedsManager::new(paths.clone(), EventBus::new());
        assert!(mgr.has_any_enabled_tool());
        let added = mgr
            .add_custom_feed("My Tech Blog", "https://example.org/rss.xml")
            .unwrap();
        assert!(added.custom);
        assert!(mgr.remove_custom_feed(&added.id).unwrap());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn feeds_settings_and_custom_feed_rollback_on_persistence_failure() {
        let base = std::env::temp_dir().join(format!(
            "superviser-feeds-rollback-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let paths = Paths::at(&base);
        let mgr = FeedsManager::new(paths.clone(), EventBus::new());
        let before = mgr.settings();

        // Replace feeds state file with a directory so `write_private` fails deterministically.
        let state_path = paths.feeds_state();
        let _ = std::fs::remove_file(&state_path);
        std::fs::create_dir_all(&state_path).unwrap();

        let err = mgr.update_settings(|s| {
            s.default_location = "Atlantis".into();
        });
        assert!(err.is_err());
        assert_eq!(mgr.settings().default_location, before.default_location);

        let err_add = mgr.add_custom_feed("Rollback Blog", "https://example.org/rollback.xml");
        assert!(err_add.is_err());
        assert!(
            !mgr.settings()
                .feeds
                .iter()
                .any(|f| f.url.contains("rollback.xml"))
        );

        let _ = std::fs::remove_dir_all(&base);
    }
}
