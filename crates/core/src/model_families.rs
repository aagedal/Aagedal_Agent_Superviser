//! Cloud model family normalization, version pinning, stale-pin detection, and unified reasoning levels.
//!
//! External subscription harnesses (Antigravity, Claude, Codex, OpenCode Go) often expose raw model IDs
//! that bake version numbers and reasoning levels into flat strings (e.g. `gemini-4-neon-low`,
//! `gemini-4-neon-high`, `claude-opus-4-6`, `claude-opus-4-5`, `gpt-5.4-codex`). This module
//! normalizes those flat lists into clean model families (`Neon`, `Opus`, `GPT Codex`) with:
//! - Automatic **Latest** version resolution (plus optional user version pinning).
//! - Unified [`ReasoningLevel`] options, separating reasoning depth from model selection.
//! - Model-specific default reasoning levels with a `High` fallback.
//! - Detection of stale/unavailable pinned versions for one-click auto-upgrade.

use std::cmp::Ordering;
use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::providers::SubscriptionProvider;

/// Preferred reasoning depth for local and cloud models.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReasoningLevel {
    /// Keep the model's recommended default (for cloud models, resolves via per-family default or `High`).
    #[default]
    Default,
    /// Disable thinking (`reasoning_effort = "none"`, `enable_thinking = false`).
    #[serde(alias = "none")]
    Off,
    /// Light thinking (`reasoning_effort = "low"`).
    Low,
    /// Balanced thinking (`reasoning_effort = "medium"`).
    Medium,
    /// Deep thinking (`reasoning_effort = "high"`).
    High,
    /// Maximum / extra-high thinking (`reasoning_effort = "xhigh"` / `"max"`).
    #[serde(alias = "xhigh", alias = "extra_high")]
    Max,
}

impl ReasoningLevel {
    /// All reasoning levels supported by local models (Entropy / llama.cpp / MLX).
    pub const ALL: &'static [Self] = &[
        Self::Default,
        Self::Off,
        Self::Low,
        Self::Medium,
        Self::High,
        Self::Max,
    ];

    /// Concrete (non-`Default`) reasoning levels ordered from lowest to highest depth.
    pub const CONCRETE_ORDER: &'static [Self] = &[
        Self::Off,
        Self::Low,
        Self::Medium,
        Self::High,
        Self::Max,
    ];

    pub fn api_value(self) -> Option<&'static str> {
        match self {
            Self::Default => None,
            Self::Off => Some("none"),
            Self::Low => Some("low"),
            Self::Medium => Some("medium"),
            Self::High => Some("high"),
            Self::Max => Some("xhigh"),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Default => "Auto",
            Self::Off => "Off",
            Self::Low => "Low",
            Self::Medium => "Medium",
            Self::High => "High",
            Self::Max => "Max",
        }
    }

    pub fn compact_label(self) -> &'static str {
        match self {
            Self::Default => "Auto",
            Self::Off => "Off",
            Self::Low => "Low",
            Self::Medium => "Med",
            Self::High => "High",
            Self::Max => "Max",
        }
    }

    pub fn short_label(self) -> &'static str {
        match self {
            Self::Default => "Think: Auto",
            Self::Off => "Think: Off",
            Self::Low => "Think: Low",
            Self::Medium => "Think: Med",
            Self::High => "Think: High",
            Self::Max => "Think: Max",
        }
    }

    pub fn rank(self) -> u8 {
        match self {
            Self::Off => 0,
            Self::Low => 1,
            Self::Medium => 2,
            Self::High => 3,
            Self::Max => 4,
            Self::Default => 3,
        }
    }

    /// Parses a provider-supplied reasoning/effort string into a concrete [`ReasoningLevel`].
    pub fn parse_effort(raw: &str) -> Option<Self> {
        let norm = raw.trim().to_ascii_lowercase().replace(['-', ' '], "_");
        match norm.as_str() {
            "off" | "none" | "disabled" | "minimal" | "0" | "no_thinking" => Some(Self::Off),
            "low" | "light" | "fast" => Some(Self::Low),
            "medium" | "med" | "balanced" | "normal" | "moderate" | "standard" => {
                Some(Self::Medium)
            }
            "high" | "deep" | "thinking" | "extended" => Some(Self::High),
            "max" | "xhigh" | "extra_high" | "very_high" | "ultrathink" | "maximum" => {
                Some(Self::Max)
            }
            _ => None,
        }
    }
}

/// A selectable reasoning/thinking `configOptions` entry advertised by an ACP harness.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcpReasoningConfig {
    /// The ACP `configId` to pass to `session/set_config_option` (e.g. `"reasoning_effort"`, `"thought_level"`).
    pub config_id: String,
    /// `(raw_value, display_name)` choices advertised by the harness.
    pub choices: Vec<(String, String)>,
    /// Current/default value advertised by the harness.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current: Option<String>,
}

impl AcpReasoningConfig {
    /// Concrete [`ReasoningLevel`] options supported by this ACP config, sorted lowest-to-highest.
    pub fn supported_levels(&self) -> Vec<ReasoningLevel> {
        let mut levels = Vec::new();
        for (val, name) in &self.choices {
            if let Some(lvl) =
                ReasoningLevel::parse_effort(val).or_else(|| ReasoningLevel::parse_effort(name))
                && !levels.contains(&lvl)
            {
                levels.push(lvl);
            }
        }
        levels.sort_by_key(|l| l.rank());
        levels
    }

    /// Resolves a desired [`ReasoningLevel`] to the harness's raw option value.
    pub fn value_for_level(&self, desired: ReasoningLevel) -> Option<String> {
        if let Some((val, _)) = self.choices.iter().find(|(val, name)| {
            ReasoningLevel::parse_effort(val) == Some(desired)
                || ReasoningLevel::parse_effort(name) == Some(desired)
        }) {
            return Some(val.clone());
        }
        // Snap to closest available level if exact match isn't offered.
        let target_rank = desired.rank() as i16;
        self.choices
            .iter()
            .filter_map(|(val, name)| {
                let lvl = ReasoningLevel::parse_effort(val)
                    .or_else(|| ReasoningLevel::parse_effort(name))?;
                let dist = (lvl.rank() as i16 - target_rank).abs();
                Some((dist, std::cmp::Reverse(lvl.rank()), val.clone()))
            })
            .min_by_key(|(dist, rev_rank, _)| (*dist, *rev_rank))
            .map(|(_, _, val)| val)
    }

    /// Parses the harness's advertised default reasoning level, if any.
    pub fn default_level(&self) -> Option<ReasoningLevel> {
        self.current
            .as_deref()
            .and_then(ReasoningLevel::parse_effort)
    }
}

/// Generic raw model descriptor accepted by the family normalizer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawCloudModel {
    pub id: String,
    pub name: String,
    pub description: Option<String>,
}

/// Sortable semantic version extracted from a model ID (e.g. `4.6`, `5.4`, `4.0`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelVersion {
    /// Numeric components (e.g. `[4, 6]` for `4.6`, `[4]` for `4`).
    pub parts: Vec<u32>,
    /// Human-readable display label (e.g. `"4.6"`, `"4.0"`).
    pub display: String,
    /// Optional YYYYMMDD release date suffix (e.g. `20250929`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub date_suffix: Option<u32>,
    /// True for floating provider aliases like `"opus"`, `"sonnet"`, `"default"` that track latest.
    #[serde(default)]
    pub is_floating_alias: bool,
}

impl Ord for ModelVersion {
    fn cmp(&self, other: &Self) -> Ordering {
        // Floating aliases sort above dated/numbered versions only if there are no numbered versions;
        // when concrete numbered versions exist we prefer the highest concrete version so we know
        // its explicit number (e.g. 4.6), while keeping aliases available.
        let max_len = self.parts.len().max(other.parts.len());
        for i in 0..max_len {
            let a = self.parts.get(i).copied().unwrap_or(0);
            let b = other.parts.get(i).copied().unwrap_or(0);
            match a.cmp(&b) {
                Ordering::Equal => continue,
                ord => return ord,
            }
        }
        // Undated alias (`None`) beats dated snapshot (`Some(20250929)`) for the same major.minor.
        match (self.date_suffix, other.date_suffix) {
            (None, Some(_)) => Ordering::Greater,
            (Some(_), None) => Ordering::Less,
            (Some(a), Some(b)) => a.cmp(&b),
            (None, None) => self.is_floating_alias.cmp(&other.is_floating_alias),
        }
    }
}

impl PartialOrd for ModelVersion {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// One version inside a [`CloudModelFamily`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CloudModelVersion {
    /// Stable version key used for pinning (e.g. `"4.6"`, `"4.0"`, or raw ID when unversioned).
    pub version_key: String,
    /// Friendly display string (e.g. `"4.6"`, `"4.0"`, `"Default"`).
    pub version_label: String,
    /// Parsed version for sorting newest-first.
    pub version: Option<ModelVersion>,
    /// Effort levels baked directly into raw model IDs for this version (e.g. `[(Low, "gemini-4-neon-low"), (High, "gemini-4-neon-high")]`).
    pub effort_variants: Vec<(ReasoningLevel, String)>,
    /// Fallback/primary raw model ID for this version.
    pub default_raw_id: String,
    /// Optional model description.
    pub description: Option<String>,
}

impl CloudModelVersion {
    /// All raw model IDs collapsed into this version entry.
    pub fn raw_ids(&self) -> Vec<&str> {
        let mut ids = Vec::new();
        if !self.default_raw_id.is_empty() {
            ids.push(self.default_raw_id.as_str());
        }
        for (_, id) in &self.effort_variants {
            if !ids.contains(&id.as_str()) {
                ids.push(id.as_str());
            }
        }
        ids
    }

    pub fn contains_raw_id(&self, raw_id: &str) -> bool {
        self.default_raw_id == raw_id || self.effort_variants.iter().any(|(_, id)| id == raw_id)
    }

    /// Resolves the raw model ID for a desired concrete reasoning level.
    pub fn raw_id_for_effort(&self, desired: ReasoningLevel) -> String {
        if self.effort_variants.is_empty() {
            return self.default_raw_id.clone();
        }
        if let Some((_, id)) = self.effort_variants.iter().find(|(lvl, _)| *lvl == desired) {
            return id.clone();
        }
        let target_rank = desired.rank() as i16;
        self.effort_variants
            .iter()
            .min_by_key(|(lvl, _)| {
                let dist = (lvl.rank() as i16 - target_rank).abs();
                (dist, std::cmp::Reverse(lvl.rank()))
            })
            .map(|(_, id)| id.clone())
            .unwrap_or_else(|| self.default_raw_id.clone())
    }
}

/// One normalized model family shown as a single entry in the Chat model picker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CloudModelFamily {
    pub provider: SubscriptionProvider,
    /// Stable canonical family slug (e.g. `"opus"`, `"neon"`, `"gpt-codex"`).
    pub family_id: String,
    /// Clean UI label without version or effort (e.g. `"Opus"`, `"Neon"`, `"GPT Codex"`).
    pub label: String,
    /// Versions sorted newest-first (`versions[0]` is Latest).
    pub versions: Vec<CloudModelVersion>,
    /// Supported reasoning levels (from baked effort variants or ACP reasoning config).
    pub supported_reasoning: Vec<ReasoningLevel>,
    /// Recommended default reasoning level for this family (falls back to `High`).
    pub default_reasoning: ReasoningLevel,
    /// True when effort is selected by switching raw model IDs rather than ACP `configOptions`.
    pub effort_via_model_id: bool,
}

impl CloudModelFamily {
    pub fn latest_version(&self) -> Option<&CloudModelVersion> {
        self.versions.first()
    }

    pub fn version_by_key(&self, key: &str) -> Option<&CloudModelVersion> {
        self.versions
            .iter()
            .find(|v| v.version_key == key || v.contains_raw_id(key))
    }

    pub fn contains_raw_id(&self, raw_id: &str) -> bool {
        self.versions.iter().any(|v| v.contains_raw_id(raw_id))
    }

    pub fn all_raw_ids(&self) -> Vec<String> {
        let mut out = Vec::new();
        for v in &self.versions {
            for id in v.raw_ids() {
                if !out.iter().any(|x| x == id) {
                    out.push(id.to_string());
                }
            }
        }
        out
    }
}

/// Persisted user selection for an external subscription provider.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloudModelSelection {
    /// Canonical family ID (e.g. `"opus"`, `"neon"`, `"gpt-codex"`).
    pub family_id: String,
    /// `None` tracks the latest version automatically; `Some(version_key)` locks a specific version.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pinned_version: Option<String>,
    /// Exact raw model ID captured when pinning (used for warning labels & exact-match checks).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pinned_raw_id: Option<String>,
}

impl CloudModelSelection {
    pub fn latest(family_id: impl Into<String>) -> Self {
        Self {
            family_id: family_id.into(),
            pinned_version: None,
            pinned_raw_id: None,
        }
    }

    pub fn pinned(
        family_id: impl Into<String>,
        version_key: impl Into<String>,
        raw_id: Option<String>,
    ) -> Self {
        Self {
            family_id: family_id.into(),
            pinned_version: Some(version_key.into()),
            pinned_raw_id: raw_id,
        }
    }

    pub fn is_pinned(&self) -> bool {
        self.pinned_version.is_some()
    }
}

/// Warning surfaced when a user's pinned model version is missing or rejected by the provider.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StalePinWarning {
    pub provider: SubscriptionProvider,
    pub family_id: String,
    pub family_label: String,
    pub pinned_label: String,
    pub suggested_family_id: String,
    pub suggested_label: String,
    pub suggested_version_label: Option<String>,
    pub reason: String,
}

/// Fully resolved cloud model dispatch parameters for a turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedCloudModel {
    pub provider: SubscriptionProvider,
    pub family_id: String,
    pub family_label: String,
    pub version_key: String,
    pub version_label: String,
    pub is_pinned: bool,
    /// Exact model ID to send to the ACP harness.
    pub raw_model_id: String,
    /// Effective concrete reasoning level that will be used.
    pub effective_reasoning: ReasoningLevel,
    /// True when the model's recommended default level is used (the user didn't pick one).
    pub reasoning_is_default: bool,
    /// Model's recommended default reasoning level.
    pub default_reasoning: ReasoningLevel,
    /// Concrete reasoning levels supported for this model.
    pub supported_reasoning: Vec<ReasoningLevel>,
    /// Optional ACP `(config_id, value)` pair to send via `session/set_config_option`.
    pub acp_reasoning_option: Option<(String, String)>,
    /// Non-`None` when a pinned model version is missing from the current provider catalog.
    pub stale_pin: Option<StalePinWarning>,
}

/// Strips a leading provider namespace prefix such as `opencode-go/` or `anthropic/`.
fn strip_provider_prefix(id: &str) -> &str {
    for prefix in [
        "opencode-go/",
        "anthropic/",
        "openai/",
        "google/",
        "antigravity/",
        "codex/",
    ] {
        if let Some(rest) = id.strip_prefix(prefix)
            && !rest.is_empty()
        {
            return rest;
        }
    }
    id
}

/// Extracts a baked reasoning effort suffix from a raw model ID and/or display name.
/// Returns `(id_without_effort, name_without_effort, Option<ReasoningLevel>)`.
fn extract_baked_effort(raw_id: &str, raw_name: &str) -> (String, String, Option<ReasoningLevel>) {
    let mut id_clean = raw_id.trim().to_string();
    let mut name_clean = raw_name.trim().to_string();
    let mut found: Option<ReasoningLevel> = None;

    // 1. Check slash-separated effort suffix on ID (e.g. `gpt-5.4/high`).
    if let Some((base, tail)) = id_clean.rsplit_once('/')
        && !base.is_empty()
        && let Some(lvl) = ReasoningLevel::parse_effort(tail)
    {
        id_clean = base.to_string();
        found = Some(lvl);
    }

    // 2. Check hyphen/underscore-separated effort suffix on ID (e.g. `gemini-4-neon-high`, `claude-opus-4-6-thinking`).
    if found.is_none() {
        let lower = id_clean.to_ascii_lowercase();
        const SUFFIXES: &[(&str, ReasoningLevel)] = &[
            ("-extra-high", ReasoningLevel::Max),
            ("_extra_high", ReasoningLevel::Max),
            ("-xhigh", ReasoningLevel::Max),
            ("_xhigh", ReasoningLevel::Max),
            ("-max", ReasoningLevel::Max),
            ("-high", ReasoningLevel::High),
            ("_high", ReasoningLevel::High),
            ("-medium", ReasoningLevel::Medium),
            ("_medium", ReasoningLevel::Medium),
            ("-med", ReasoningLevel::Medium),
            ("-low", ReasoningLevel::Low),
            ("_low", ReasoningLevel::Low),
            ("-minimal", ReasoningLevel::Off),
            ("-none", ReasoningLevel::Off),
            ("-off", ReasoningLevel::Off),
            ("-thinking", ReasoningLevel::High),
            ("_thinking", ReasoningLevel::High),
        ];
        for &(suffix, lvl) in SUFFIXES {
            if lower.ends_with(suffix) && id_clean.len() > suffix.len() {
                id_clean.truncate(id_clean.len() - suffix.len());
                found = Some(lvl);
                break;
            }
        }
    }

    // 3. Strip trailing parenthetical effort from display name (e.g. `"Gemini 4 Neon (High)"`).
    if let Some(open) = name_clean.rfind('(')
        && name_clean.ends_with(')')
        && open > 0
    {
        let inner = &name_clean[open + 1..name_clean.len() - 1];
        if let Some(lvl) = ReasoningLevel::parse_effort(inner) {
            if found.is_none() {
                found = Some(lvl);
            }
            name_clean = name_clean[..open].trim().to_string();
        }
    }

    (id_clean, name_clean, found)
}

fn is_date_token(tok: &str) -> Option<u32> {
    if tok.len() == 8 && tok.starts_with("20") && tok.bytes().all(|b| b.is_ascii_digit()) {
        tok.parse::<u32>().ok()
    } else {
        None
    }
}

fn is_param_size_token(tok: &str) -> bool {
    let lower = tok.to_ascii_lowercase();
    if let Some(num) = lower.strip_suffix('b') {
        !num.is_empty() && num.chars().all(|c| c.is_ascii_digit() || c == '.')
    } else {
        false
    }
}

fn parse_dotted_version(tok: &str) -> Option<Vec<u32>> {
    if !tok.contains('.') {
        return None;
    }
    let parts: Option<Vec<u32>> = tok.split('.').map(|p| p.parse::<u32>().ok()).collect();
    parts.filter(|v| v.len() >= 2 && v[0] <= 99)
}

fn parse_small_uint(tok: &str) -> Option<u32> {
    if tok.is_empty() || tok.len() > 2 || !tok.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    tok.parse::<u32>().ok()
}

fn format_version_parts(parts: &[u32]) -> String {
    match parts {
        [] => "Default".into(),
        [major] => format!("{major}.0"),
        many => many
            .iter()
            .map(u32::to_string)
            .collect::<Vec<_>>()
            .join("."),
    }
}

fn title_case_token(tok: &str) -> String {
    match tok.to_ascii_lowercase().as_str() {
        "gpt" => "GPT".into(),
        "glm" => "GLM".into(),
        "oss" => "OSS".into(),
        "ai" => "AI".into(),
        "pro" => "Pro".into(),
        "flash" => "Flash".into(),
        "lite" => "Lite".into(),
        "mini" => "Mini".into(),
        "nano" => "Nano".into(),
        "codex" => "Codex".into(),
        "coder" => "Coder".into(),
        "opus" => "Opus".into(),
        "sonnet" => "Sonnet".into(),
        "haiku" => "Haiku".into(),
        "neon" => "Neon".into(),
        "gemini" => "Gemini".into(),
        "claude" => "Claude".into(),
        "minimax" => "MiniMax".into(),
        "kimi" => "Kimi".into(),
        "qwen" => "Qwen".into(),
        "deepseek" => "DeepSeek".into(),
        other => {
            let mut chars = other.chars();
            match chars.next() {
                None => String::new(),
                Some(first) => format!("{}{}", first.to_uppercase(), chars.as_str()),
            }
        }
    }
}

#[derive(Debug, Clone)]
struct ParsedRawModel {
    raw_id: String,
    description: Option<String>,
    family_id: String,
    family_label: String,
    version: Option<ModelVersion>,
    baked_effort: Option<ReasoningLevel>,
}

fn parse_raw_model(provider: SubscriptionProvider, raw: &RawCloudModel) -> ParsedRawModel {
    let (id_no_effort, name_no_effort, baked_effort) = extract_baked_effort(&raw.id, &raw.name);
    let stripped = strip_provider_prefix(&id_no_effort);
    let lower = stripped.to_ascii_lowercase();

    // Strip optional trailing `-latest` alias marker.
    let (core_lower, is_explicit_latest) = match lower.strip_suffix("-latest") {
        Some(rest) if !rest.is_empty() => (rest, true),
        _ => (lower.as_str(), false),
    };

    let mut tokens: Vec<&str> = core_lower
        .split('-')
        .filter(|t| !t.is_empty())
        .collect();

    // Extract trailing YYYYMMDD date stamp if present.
    let mut date_suffix: Option<u32> = None;
    if let Some(&last) = tokens.last()
        && let Some(d) = is_date_token(last)
    {
        date_suffix = Some(d);
        tokens.pop();
    }

    // Handle embedded letter-prefix versions like `k2.5`, `m2.5`, `qwen3`, `v3.2` when appropriate,
    // and standalone numeric tokens like `4-6`, `5.4`, `4`, `3.5`.
    let mut version_parts: Option<Vec<u32>> = None;
    let mut family_tokens: Vec<String> = Vec::new();

    let mut i = 0;
    while i < tokens.len() {
        let tok = tokens[i];
        if is_param_size_token(tok) {
            family_tokens.push(tok.to_string());
            i += 1;
            continue;
        }
        if version_parts.is_none() {
            // Pattern A: dotted numeric token (`5.4`, `3.5`, `2.5`, `4.6`).
            if let Some(parts) = parse_dotted_version(tok) {
                version_parts = Some(parts);
                i += 1;
                continue;
            }
            // Pattern B: two consecutive small integer tokens (`4`, `6` in `claude-opus-4-6`).
            if let Some(major) = parse_small_uint(tok) {
                if let Some(next_tok) = tokens.get(i + 1)
                    && let Some(minor) = parse_small_uint(next_tok)
                {
                    version_parts = Some(vec![major, minor]);
                    i += 2;
                    continue;
                }
                version_parts = Some(vec![major]);
                i += 1;
                continue;
            }
            // Pattern C: single-letter version prefix like `k2.5` or `m2.5` (after a family token like `kimi` / `minimax`).
            if !family_tokens.is_empty()
                && tok.len() >= 3
                && tok.as_bytes()[0].is_ascii_alphabetic()
                && let Some(parts) = parse_dotted_version(&tok[1..])
            {
                version_parts = Some(parts);
                i += 1;
                continue;
            }
            // Pattern D: `qwen3` -> family `qwen`, version `[3]` (only when prefix length >= 3 so `o3`/`o4` stay intact).
            if tok.len() >= 4
                && let Some(pos) = tok.find(|c: char| c.is_ascii_digit())
                && pos >= 3
                && let Some(major) = parse_small_uint(&tok[pos..])
            {
                family_tokens.push(tok[..pos].to_string());
                version_parts = Some(vec![major]);
                i += 1;
                continue;
            }
        }
        family_tokens.push(tok.to_string());
        i += 1;
    }

    // Normalize redundant vendor prefix per provider so:
    // - On Claude: `claude-opus-4-6` -> family "opus", label "Opus"
    // - On Antigravity: `gemini-4-neon-high` -> family "neon", label "Neon" (while keeping `gemini-pro` -> "Gemini Pro", `claude-opus` -> "Claude Opus")
    let mut canonical_tokens = family_tokens.clone();
    match provider {
        SubscriptionProvider::Claude => {
            if canonical_tokens.first().map(String::as_str) == Some("claude")
                && canonical_tokens.len() > 1
            {
                canonical_tokens.remove(0);
            }
        }
        SubscriptionProvider::Antigravity => {
            if canonical_tokens.len() == 2
                && canonical_tokens[0] == "gemini"
                && canonical_tokens[1] == "neon"
            {
                canonical_tokens.remove(0);
            }
        }
        SubscriptionProvider::Codex | SubscriptionProvider::OpenCodeGo => {}
    }

    let family_id = if canonical_tokens.is_empty() {
        core_lower.to_string()
    } else {
        canonical_tokens.join("-")
    };

    let family_label = if canonical_tokens.is_empty() {
        if !name_no_effort.is_empty() {
            name_no_effort
        } else {
            raw.id.clone()
        }
    } else {
        canonical_tokens
            .iter()
            .map(|t| title_case_token(t))
            .collect::<Vec<_>>()
            .join(" ")
    };

    let version = if let Some(parts) = version_parts {
        let display = format_version_parts(&parts);
        Some(ModelVersion {
            parts,
            display,
            date_suffix,
            is_floating_alias: is_explicit_latest,
        })
    } else if is_explicit_latest
        || matches!(
            family_id.as_str(),
            "opus" | "sonnet" | "haiku" | "default" | "codex"
        )
    {
        Some(ModelVersion {
            parts: Vec::new(),
            display: "Default".into(),
            date_suffix: None,
            is_floating_alias: true,
        })
    } else {
        None
    };

    ParsedRawModel {
        raw_id: raw.id.clone(),
        description: raw.description.clone(),
        family_id,
        family_label,
        version,
        baked_effort,
    }
}

/// Model-specific default reasoning depth (matching T3 Code conventions, falling back to `High`).
pub fn recommended_default_reasoning(
    family_id: &str,
    supported: &[ReasoningLevel],
    acp_default: Option<ReasoningLevel>,
) -> ReasoningLevel {
    let pick_closest = |preferred: ReasoningLevel| -> ReasoningLevel {
        if supported.is_empty() || supported.contains(&preferred) {
            return preferred;
        }
        let target = preferred.rank() as i16;
        supported
            .iter()
            .copied()
            .min_by_key(|lvl| ((lvl.rank() as i16 - target).abs(), std::cmp::Reverse(lvl.rank())))
            .unwrap_or(ReasoningLevel::High)
    };

    if let Some(from_acp) = acp_default
        && from_acp != ReasoningLevel::Default
    {
        return pick_closest(from_acp);
    }

    let id = family_id.to_ascii_lowercase();
    // "mini" must be a whole token: as a substring it also matches `gemini` and `minimax`.
    let has_token = |t: &str| id.split(['-', '_', '.', ' ']).any(|x| x == t);
    let preferred = if id.contains("haiku") || id.contains("flash") || has_token("mini") || id.contains("nano") {
        ReasoningLevel::Low
    } else if id.contains("sonnet") || id == "gpt" || id.contains("kimi") || id.contains("minimax") {
        ReasoningLevel::Medium
    } else if id.contains("opus")
        || id.contains("neon")
        || id.contains("codex")
        || id.contains("pro")
        || id.starts_with("o3")
        || id.starts_with("o4")
    {
        ReasoningLevel::High
    } else {
        // Explicit fallback requested: default to High when no model-specific default is known.
        ReasoningLevel::High
    };

    pick_closest(preferred)
}

/// Groups a provider's flat discovered model list into normalized [`CloudModelFamily`] entries.
///
/// Families preserve the provider's first-seen order (which usually puts flagship models first),
/// while versions inside each family are sorted newest-first so `versions[0]` is always `Latest`.
pub fn group_cloud_models(
    provider: SubscriptionProvider,
    raw_models: &[RawCloudModel],
    acp_reasoning: Option<&AcpReasoningConfig>,
) -> Vec<CloudModelFamily> {
    let mut family_order: Vec<String> = Vec::new();
    let mut family_labels: BTreeMap<String, String> = BTreeMap::new();
    let mut grouped_parsed: BTreeMap<String, Vec<ParsedRawModel>> = BTreeMap::new();

    for raw in raw_models {
        let parsed = parse_raw_model(provider, raw);
        if !grouped_parsed.contains_key(&parsed.family_id) {
            family_order.push(parsed.family_id.clone());
            family_labels.insert(parsed.family_id.clone(), parsed.family_label.clone());
        }
        grouped_parsed
            .entry(parsed.family_id.clone())
            .or_default()
            .push(parsed);
    }

    let acp_levels = acp_reasoning
        .map(AcpReasoningConfig::supported_levels)
        .unwrap_or_default();
    let acp_default = acp_reasoning.and_then(AcpReasoningConfig::default_level);

    let mut families = Vec::with_capacity(family_order.len());
    for fid in family_order {
        let items = grouped_parsed.remove(&fid).unwrap_or_default();
        let label = family_labels.remove(&fid).unwrap_or_else(|| fid.clone());

        // Group items within this family by version key.
        let mut version_order: Vec<String> = Vec::new();
        let mut by_version: BTreeMap<String, Vec<ParsedRawModel>> = BTreeMap::new();
        for item in items {
            let vkey = match &item.version {
                Some(v) if !v.parts.is_empty() => match v.date_suffix {
                    Some(d) => format!("{}-{d}", v.display),
                    None => v.display.clone(),
                },
                Some(v) if v.is_floating_alias => "default".to_string(),
                _ => item.raw_id.clone(),
            };
            if !by_version.contains_key(&vkey) {
                version_order.push(vkey.clone());
            }
            by_version.entry(vkey).or_default().push(item);
        }

        let mut versions: Vec<CloudModelVersion> = Vec::new();
        for vkey in version_order {
            let vitems = by_version.remove(&vkey).unwrap_or_default();
            let sample_version = vitems.iter().find_map(|x| x.version.clone());
            let version_label = sample_version
                .as_ref()
                .map(|v| match v.date_suffix {
                    Some(d) => format!("{} ({d})", v.display),
                    None => v.display.clone(),
                })
                .unwrap_or_else(|| "Default".into());
            let description = vitems.iter().find_map(|x| x.description.clone());

            let mut effort_variants: Vec<(ReasoningLevel, String)> = Vec::new();
            let mut plain_raw_id: Option<String> = None;

            for item in &vitems {
                if let Some(eff) = item.baked_effort {
                    if !effort_variants.iter().any(|(l, _)| *l == eff) {
                        effort_variants.push((eff, item.raw_id.clone()));
                    }
                } else if plain_raw_id.is_none() {
                    plain_raw_id = Some(item.raw_id.clone());
                }
            }
            // If a version has BOTH a plain ID (e.g. `claude-sonnet-4-5`) AND a `-thinking` ID
            // (`claude-sonnet-4-5-thinking`), treat the plain ID as `Off` so users can toggle cleanly.
            if let Some(ref plain) = plain_raw_id
                && !effort_variants.is_empty()
                && !effort_variants.iter().any(|(l, _)| *l == ReasoningLevel::Off)
            {
                effort_variants.push((ReasoningLevel::Off, plain.clone()));
            }
            effort_variants.sort_by_key(|(l, _)| l.rank());

            let default_raw_id = plain_raw_id
                .or_else(|| {
                    effort_variants
                        .iter()
                        .find(|(l, _)| *l == ReasoningLevel::High)
                        .or_else(|| effort_variants.last())
                        .map(|(_, id)| id.clone())
                })
                .unwrap_or_else(|| vitems[0].raw_id.clone());

            versions.push(CloudModelVersion {
                version_key: vkey,
                version_label,
                version: sample_version,
                effort_variants,
                default_raw_id,
                description,
            });
        }

        // Sort concrete numbered versions newest-first, putting unversioned floating aliases after
        // explicit numbered versions (so `4.6` displays as `Latest · 4.6`) unless no numbered versions exist.
        versions.sort_by(|a, b| match (&a.version, &b.version) {
            (Some(va), Some(vb)) => {
                let a_num = !va.parts.is_empty();
                let b_num = !vb.parts.is_empty();
                b_num.cmp(&a_num).then_with(|| vb.cmp(va))
            }
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (None, None) => a.version_key.cmp(&b.version_key),
        });

        let mut baked_levels: Vec<ReasoningLevel> = Vec::new();
        for v in &versions {
            for (lvl, _) in &v.effort_variants {
                if !baked_levels.contains(lvl) {
                    baked_levels.push(*lvl);
                }
            }
        }
        baked_levels.sort_by_key(|l| l.rank());

        let (effort_via_model_id, supported_reasoning) = if !baked_levels.is_empty() {
            (true, baked_levels)
        } else if !acp_levels.is_empty() {
            (false, acp_levels.clone())
        } else {
            (false, Vec::new())
        };

        let default_reasoning =
            recommended_default_reasoning(&fid, &supported_reasoning, if effort_via_model_id { None } else { acp_default });

        families.push(CloudModelFamily {
            provider,
            family_id: fid,
            label,
            versions,
            supported_reasoning,
            default_reasoning,
            effort_via_model_id,
        });
    }

    families
}

/// Converts a legacy raw model ID selection (from `settings.subscription_models`) into a
/// [`CloudModelSelection`] against the current family catalog.
pub fn selection_from_legacy_raw_id(
    families: &[CloudModelFamily],
    raw_id: &str,
) -> Option<CloudModelSelection> {
    let trimmed = raw_id.trim();
    if trimmed.is_empty() {
        return None;
    }
    for fam in families {
        if fam.family_id == trimmed {
            return Some(CloudModelSelection::latest(fam.family_id.clone()));
        }
        if let Some(ver) = fam.versions.iter().find(|v| v.contains_raw_id(trimmed)) {
            // If it already matches the latest version, default to tracking Latest rather than locking an old ID.
            let is_latest = fam
                .latest_version()
                .is_some_and(|lv| lv.version_key == ver.version_key);
            if is_latest {
                return Some(CloudModelSelection::latest(fam.family_id.clone()));
            }
            return Some(CloudModelSelection::pinned(
                fam.family_id.clone(),
                ver.version_key.clone(),
                Some(trimmed.to_string()),
            ));
        }
    }
    None
}

/// Resolves the active cloud model family, version, raw ID, reasoning level, ACP config option,
/// and any stale-pin warning for a provider.
pub fn resolve_cloud_model(
    provider: SubscriptionProvider,
    families: &[CloudModelFamily],
    selection: Option<&CloudModelSelection>,
    legacy_raw_id: Option<&str>,
    user_reasoning: Option<ReasoningLevel>,
    acp_reasoning: Option<&AcpReasoningConfig>,
) -> Option<ResolvedCloudModel> {
    if families.is_empty() {
        return None;
    }

    let derived_legacy = if selection.is_none() {
        legacy_raw_id.and_then(|id| selection_from_legacy_raw_id(families, id))
    } else {
        None
    };
    let effective_sel = selection.or(derived_legacy.as_ref());

    let mut stale_pin: Option<StalePinWarning> = None;

    let (family, version, is_pinned) = match effective_sel {
        Some(sel) => {
            if let Some(fam) = families.iter().find(|f| f.family_id == sel.family_id) {
                if let Some(pinned_key) = sel.pinned_version.as_deref() {
                    if let Some(ver) = fam.version_by_key(pinned_key).or_else(|| {
                        sel.pinned_raw_id
                            .as_deref()
                            .and_then(|rid| fam.version_by_key(rid))
                    }) {
                        (fam, ver, true)
                    } else {
                        let latest = fam.latest_version()?;
                        stale_pin = Some(StalePinWarning {
                            provider,
                            family_id: fam.family_id.clone(),
                            family_label: fam.label.clone(),
                            pinned_label: format!("{} {}", fam.label, pinned_key),
                            suggested_family_id: fam.family_id.clone(),
                            suggested_label: fam.label.clone(),
                            suggested_version_label: Some(latest.version_label.clone()),
                            reason: format!(
                                "Pinned version {} {} is no longer offered by {}.",
                                fam.label,
                                pinned_key,
                                provider.label()
                            ),
                        });
                        (fam, latest, true)
                    }
                } else {
                    (fam, fam.latest_version()?, false)
                }
            } else {
                // Entire pinned family disappeared from the provider catalog.
                let fallback_fam = &families[0];
                let fallback_ver = fallback_fam.latest_version()?;
                if sel.is_pinned() {
                    let pinned_desc = sel
                        .pinned_raw_id
                        .clone()
                        .or_else(|| {
                            sel.pinned_version
                                .as_ref()
                                .map(|v| format!("{} {v}", sel.family_id))
                        })
                        .unwrap_or_else(|| sel.family_id.clone());
                    stale_pin = Some(StalePinWarning {
                        provider,
                        family_id: sel.family_id.clone(),
                        family_label: sel.family_id.clone(),
                        pinned_label: pinned_desc.clone(),
                        suggested_family_id: fallback_fam.family_id.clone(),
                        suggested_label: fallback_fam.label.clone(),
                        suggested_version_label: Some(fallback_ver.version_label.clone()),
                        reason: format!(
                            "Pinned model {pinned_desc} is no longer available from {}.",
                            provider.label()
                        ),
                    });
                }
                (fallback_fam, fallback_ver, sel.is_pinned())
            }
        }
        None => {
            // Check if a legacy raw ID wasn't found in the catalog at all.
            let fallback_fam = &families[0];
            let fallback_ver = fallback_fam.latest_version()?;
            if let Some(raw) = legacy_raw_id.filter(|s| !s.trim().is_empty()) {
                stale_pin = Some(StalePinWarning {
                    provider,
                    family_id: fallback_fam.family_id.clone(),
                    family_label: fallback_fam.label.clone(),
                    pinned_label: raw.to_string(),
                    suggested_family_id: fallback_fam.family_id.clone(),
                    suggested_label: fallback_fam.label.clone(),
                    suggested_version_label: Some(fallback_ver.version_label.clone()),
                    reason: format!(
                        "Previously selected model `{raw}` is no longer available from {}.",
                        provider.label()
                    ),
                });
            }
            (fallback_fam, fallback_ver, false)
        }
    };

    let (effective_reasoning, reasoning_is_default) = match user_reasoning {
        Some(lvl) if lvl != ReasoningLevel::Default => {
            if family.supported_reasoning.is_empty() || family.supported_reasoning.contains(&lvl) {
                (lvl, false)
            } else {
                // Snap user override to closest supported level.
                let target = lvl.rank() as i16;
                let snapped = family
                    .supported_reasoning
                    .iter()
                    .copied()
                    .min_by_key(|c| ((c.rank() as i16 - target).abs(), std::cmp::Reverse(c.rank())))
                    .unwrap_or(family.default_reasoning);
                (snapped, false)
            }
        }
        _ => (family.default_reasoning, true),
    };

    let raw_model_id = if family.effort_via_model_id {
        version.raw_id_for_effort(effective_reasoning)
    } else {
        version.default_raw_id.clone()
    };

    let acp_reasoning_option = if !family.effort_via_model_id {
        acp_reasoning.and_then(|cfg| {
            cfg.value_for_level(effective_reasoning)
                .map(|val| (cfg.config_id.clone(), val))
        })
    } else {
        None
    };

    Some(ResolvedCloudModel {
        provider,
        family_id: family.family_id.clone(),
        family_label: family.label.clone(),
        version_key: version.version_key.clone(),
        version_label: version.version_label.clone(),
        is_pinned,
        raw_model_id,
        effective_reasoning,
        reasoning_is_default,
        default_reasoning: family.default_reasoning,
        supported_reasoning: family.supported_reasoning.clone(),
        acp_reasoning_option,
        stale_pin,
    })
}

/// Returns `true` when an ACP turn error indicates the selected/pinned model is no longer available
/// or supported by the cloud provider.
pub fn is_model_unavailable_error(err: &str) -> bool {
    let lower = err.to_ascii_lowercase();
    let mentions_model = lower.contains("model")
        || lower.contains("opus")
        || lower.contains("sonnet")
        || lower.contains("haiku")
        || lower.contains("gemini")
        || lower.contains("gpt-")
        || lower.contains("codex");
    if !mentions_model {
        return false;
    }
    lower.contains("not found")
        || lower.contains("model_not_found")
        || lower.contains("does not exist")
        || lower.contains("no longer available")
        || lower.contains("no longer supported")
        || lower.contains("deprecated")
        || lower.contains("unavailable")
        || lower.contains("unknown model")
        || lower.contains("invalid model")
        || lower.contains("unsupported model")
        || lower.contains("retired")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raw(id: &str, name: &str) -> RawCloudModel {
        RawCloudModel {
            id: id.into(),
            name: name.into(),
            description: None,
        }
    }

    #[test]
    fn groups_antigravity_neon_efforts_into_single_family() {
        let models = vec![
            raw("gemini-4-neon-low", "Gemini 4 Neon (Low)"),
            raw("gemini-4-neon-high", "Gemini 4 Neon (High)"),
            raw("gemini-3.5-pro-low", "Gemini 3.5 Pro (Low)"),
            raw("gemini-3.5-pro-high", "Gemini 3.5 Pro (High)"),
            raw("gemini-2.5-pro", "Gemini 2.5 Pro"),
        ];
        let families = group_cloud_models(SubscriptionProvider::Antigravity, &models, None);
        assert_eq!(families.len(), 2);

        let neon = &families[0];
        assert_eq!(neon.family_id, "neon");
        assert_eq!(neon.label, "Neon");
        assert_eq!(neon.versions.len(), 1);
        assert_eq!(neon.versions[0].version_label, "4.0");
        assert_eq!(
            neon.supported_reasoning,
            vec![ReasoningLevel::Low, ReasoningLevel::High]
        );
        assert_eq!(neon.default_reasoning, ReasoningLevel::High);
        assert!(neon.effort_via_model_id);

        let pro = &families[1];
        assert_eq!(pro.family_id, "gemini-pro");
        assert_eq!(pro.label, "Gemini Pro");
        assert_eq!(pro.versions.len(), 2);
        assert_eq!(pro.versions[0].version_label, "3.5");
        assert_eq!(pro.versions[1].version_label, "2.5");
    }

    #[test]
    fn groups_claude_opus_versions_newest_first_with_latest_default() {
        let models = vec![
            raw("claude-opus-4-1", "Claude Opus 4.1"),
            raw("claude-opus-4-6", "Claude Opus 4.6"),
            raw("claude-opus-4-5", "Claude Opus 4.5"),
            raw("claude-sonnet-4-5", "Claude Sonnet 4.5"),
            raw("claude-sonnet-4-6", "Claude Sonnet 4.6"),
        ];
        let acp_cfg = AcpReasoningConfig {
            config_id: "reasoning_effort".into(),
            choices: vec![
                ("low".into(), "Low".into()),
                ("medium".into(), "Medium".into()),
                ("high".into(), "High".into()),
                ("max".into(), "Max".into()),
            ],
            current: None,
        };
        let families = group_cloud_models(SubscriptionProvider::Claude, &models, Some(&acp_cfg));
        assert_eq!(families.len(), 2);

        let opus = &families[0];
        assert_eq!(opus.family_id, "opus");
        assert_eq!(opus.label, "Opus");
        assert_eq!(opus.versions[0].version_label, "4.6");
        assert_eq!(opus.versions[1].version_label, "4.5");
        assert_eq!(opus.versions[2].version_label, "4.1");
        assert_eq!(opus.default_reasoning, ReasoningLevel::High);

        let sonnet = &families[1];
        assert_eq!(sonnet.family_id, "sonnet");
        assert_eq!(sonnet.label, "Sonnet");
        assert_eq!(sonnet.versions[0].version_label, "4.6");
        assert_eq!(sonnet.default_reasoning, ReasoningLevel::Medium);

        // Resolving Opus with Latest + default reasoning picks 4.6 + High via ACP config option.
        let resolved = resolve_cloud_model(
            SubscriptionProvider::Claude,
            &families,
            Some(&CloudModelSelection::latest("opus")),
            None,
            None,
            Some(&acp_cfg),
        )
        .unwrap();
        assert_eq!(resolved.raw_model_id, "claude-opus-4-6");
        assert_eq!(resolved.effective_reasoning, ReasoningLevel::High);
        assert_eq!(
            resolved.acp_reasoning_option,
            Some(("reasoning_effort".into(), "high".into()))
        );
        assert!(resolved.stale_pin.is_none());
    }

    #[test]
    fn pinned_version_resolves_and_detects_stale_pin_when_removed() {
        let models_v1 = vec![
            raw("claude-opus-4-6", "Claude Opus 4.6"),
            raw("claude-opus-4-1", "Claude Opus 4.1"),
        ];
        let fam_v1 = group_cloud_models(SubscriptionProvider::Claude, &models_v1, None);
        let pin = CloudModelSelection::pinned("opus", "4.1", Some("claude-opus-4-1".into()));

        let ok = resolve_cloud_model(
            SubscriptionProvider::Claude,
            &fam_v1,
            Some(&pin),
            None,
            None,
            None,
        )
        .unwrap();
        assert_eq!(ok.raw_model_id, "claude-opus-4-1");
        assert!(ok.is_pinned);
        assert!(ok.stale_pin.is_none());

        // Provider retires 4.1 and ships 5.0
        let models_v2 = vec![
            raw("claude-opus-5-0", "Claude Opus 5.0"),
            raw("claude-opus-4-6", "Claude Opus 4.6"),
        ];
        let fam_v2 = group_cloud_models(SubscriptionProvider::Claude, &models_v2, None);
        let stale = resolve_cloud_model(
            SubscriptionProvider::Claude,
            &fam_v2,
            Some(&pin),
            None,
            None,
            None,
        )
        .unwrap();
        assert_eq!(stale.raw_model_id, "claude-opus-5-0");
        let warn = stale.stale_pin.expect("stale pin warning expected");
        assert_eq!(warn.suggested_version_label.as_deref(), Some("5.0"));
        assert!(warn.pinned_label.contains("4.1"));
    }

    #[test]
    fn effort_override_switches_baked_model_id() {
        let models = vec![
            raw("gemini-4-neon-low", "Gemini 4 Neon (Low)"),
            raw("gemini-4-neon-high", "Gemini 4 Neon (High)"),
        ];
        let families = group_cloud_models(SubscriptionProvider::Antigravity, &models, None);

        let res_high = resolve_cloud_model(
            SubscriptionProvider::Antigravity,
            &families,
            Some(&CloudModelSelection::latest("neon")),
            None,
            None,
            None,
        )
        .unwrap();
        assert_eq!(res_high.raw_model_id, "gemini-4-neon-high");
        assert_eq!(res_high.effective_reasoning, ReasoningLevel::High);

        let res_low = resolve_cloud_model(
            SubscriptionProvider::Antigravity,
            &families,
            Some(&CloudModelSelection::latest("neon")),
            None,
            Some(ReasoningLevel::Low),
            None,
        )
        .unwrap();
        assert_eq!(res_low.raw_model_id, "gemini-4-neon-low");
        assert_eq!(res_low.effective_reasoning, ReasoningLevel::Low);
        assert!(!res_low.reasoning_is_default);
    }

    #[test]
    fn mini_default_matches_whole_token_only() {
        let supported = vec![ReasoningLevel::Low, ReasoningLevel::Medium, ReasoningLevel::High];
        let default = |id| recommended_default_reasoning(id, &supported, None);
        assert_eq!(default("gemini-pro"), ReasoningLevel::High);
        assert_eq!(default("minimax"), ReasoningLevel::Medium);
        assert_eq!(default("o4-mini"), ReasoningLevel::Low);
        assert_eq!(default("gpt-mini"), ReasoningLevel::Low);
        assert_eq!(default("gemini-flash"), ReasoningLevel::Low);
    }

    #[test]
    fn unknown_model_family_falls_back_to_high_reasoning() {
        let supported = vec![ReasoningLevel::Low, ReasoningLevel::Medium, ReasoningLevel::High];
        assert_eq!(
            recommended_default_reasoning("mystery-model", &supported, None),
            ReasoningLevel::High
        );
    }

    #[test]
    fn detects_model_unavailable_errors() {
        assert!(is_model_unavailable_error(
            "Error: model `claude-opus-4-1` is deprecated and no longer available"
        ));
        assert!(is_model_unavailable_error("model_not_found: gemini-3-pro"));
        assert!(!is_model_unavailable_error("connection timed out"));
        assert!(!is_model_unavailable_error("rate limit exceeded"));
    }

    #[test]
    fn reasoning_level_max_maps_to_xhigh_and_is_included_in_all() {
        assert_eq!(ReasoningLevel::Max.api_value(), Some("xhigh"));
        assert!(ReasoningLevel::ALL.contains(&ReasoningLevel::Max));
        assert_eq!(ReasoningLevel::parse_effort("xhigh"), Some(ReasoningLevel::Max));
    }
}
