//! Native Metal-rendered in-chat dashboards and charts for Agent Superviser.
//!
//! Parses closed fenced ```` ```chart ```` and ```` ```dashboard ```` JSON blocks inside assistant
//! Markdown messages and renders them directly with GPUI / `gpui_kit::component::chart`—no WebView,
//! zero extra RAM, full light/dark theme integration, and graceful fallback to normal code blocks
//! while streaming or if the JSON is incomplete.

use std::collections::HashMap;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::chart::{AreaChart, BarChart, LineChart, PieChart};
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{Sizable, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, ClipboardItem, Corners, Div, Hsla, InteractiveElement, IntoElement,
    ParentElement, SharedString, StatefulInteractiveElement, Styled, div, px, rgb,
};
use serde_json::Value;

use crate::theme::Palette;

/// A segment of an assistant Markdown reply: either standard Markdown text or a parsed native visual.
#[derive(Debug, Clone)]
pub(super) enum MarkdownPart {
    Markdown(String),
    Visual { raw: String, spec: VisualSpec },
}

/// Top-level parsed dashboard or standalone chart/table specification.
#[derive(Debug, Clone)]
pub(super) struct VisualSpec {
    pub title: Option<String>,
    pub subtitle: Option<String>,
    pub kpis: Vec<KpiCard>,
    pub charts: Vec<ChartSpec>,
    pub tables: Vec<TableSpec>,
}

#[derive(Debug, Clone)]
pub(super) struct KpiCard {
    pub label: String,
    pub value: String,
    pub detail: Option<String>,
    pub tone: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ChartKind {
    HBar,
    Bar,
    Line,
    Area,
    Pie,
    Donut,
}

#[derive(Debug, Clone)]
pub(super) struct ChartSpec {
    pub kind: ChartKind,
    pub title: Option<String>,
    pub subtitle: Option<String>,
    pub note: Option<String>,
    pub unit: Option<String>,
    pub items: Vec<ChartDatum>,
}

#[derive(Debug, Clone)]
pub(super) struct ChartDatum {
    pub label: String,
    pub value: f64,
    pub display: Option<String>,
    pub badge: Option<String>,
    pub color: Option<String>,
}

#[derive(Debug, Clone)]
pub(super) struct TableSpec {
    pub title: Option<String>,
    pub subtitle: Option<String>,
    pub note: Option<String>,
    pub columns: Vec<String>,
    pub rows: Vec<Vec<TableCell>>,
}

#[derive(Debug, Clone)]
pub(super) struct TableCell {
    pub text: Option<String>,
    pub badge: Option<String>,
    pub detail: Option<String>,
    pub tone: Option<String>,
    pub mono: bool,
}

fn contains_ascii_ignore_case(haystack: &str, needle: &str) -> bool {
    let h = haystack.as_bytes();
    let n = needle.as_bytes();
    if n.is_empty() || n.len() > h.len() {
        return false;
    }
    h.windows(n.len()).any(|w| w.eq_ignore_ascii_case(n))
}

/// Parses a CommonMark fenced-code opening line (`<= 3` leading spaces, 3+ `` ` `` or `~`).
/// For backtick fences, CommonMark forbids `` ` `` inside the info string, which also rejects
/// single-line inline spans such as ```` ```chart foo``` ````.
fn parse_fence_open(line: &str) -> Option<(u8, usize, &str)> {
    let stripped = line.trim_end_matches(['\r', '\n']);
    let leading_spaces = stripped.bytes().take_while(|&b| b == b' ').count();
    if leading_spaces > 3 {
        return None;
    }
    let rest = &stripped[leading_spaces..];
    let fence_char = *rest.as_bytes().first()?;
    if fence_char != b'`' && fence_char != b'~' {
        return None;
    }
    let fence_len = rest.bytes().take_while(|&b| b == fence_char).count();
    if fence_len < 3 {
        return None;
    }
    let info = &rest[fence_len..];
    if fence_char == b'`' && info.as_bytes().contains(&b'`') {
        return None;
    }
    Some((fence_char, fence_len, info.trim()))
}

/// Returns `true` if `line` is a valid CommonMark closing fence for `(fence_char, min_len)`.
fn is_fence_close(line: &str, fence_char: u8, min_len: usize) -> bool {
    let stripped = line.trim_end_matches(['\r', '\n']);
    let leading_spaces = stripped.bytes().take_while(|&b| b == b' ').count();
    if leading_spaces > 3 {
        return false;
    }
    let rest = &stripped[leading_spaces..];
    let fence_len = rest.bytes().take_while(|&b| b == fence_char).count();
    fence_len >= min_len && rest[fence_len..].bytes().all(|b| b == b' ' || b == b'\t')
}

/// Returns `true` if `markdown` contains a fenced block that may parse as a native visual.
pub(super) fn may_contain_visuals(markdown: &str) -> bool {
    (markdown.contains("```") || markdown.contains("~~~"))
        && (contains_ascii_ignore_case(markdown, "chart")
            || contains_ascii_ignore_case(markdown, "dashboard")
            || contains_ascii_ignore_case(markdown, "\"kpis\"")
            || contains_ascii_ignore_case(markdown, "\"items\""))
}

/// Splits `markdown` into alternating Markdown and parsed native visual segments.
/// Unclosed fences (still streaming), outer code fences quoting chart/dashboard examples,
/// or malformed JSON blocks stay verbatim inside Markdown so nothing disappears or corrupts.
pub(super) fn split_markdown_visuals(markdown: &str) -> Vec<MarkdownPart> {
    if !may_contain_visuals(markdown) {
        return vec![MarkdownPart::Markdown(markdown.to_string())];
    }

    let mut parts: Vec<MarkdownPart> = Vec::new();
    let mut md_buf = String::new();
    let lines: Vec<&str> = markdown.split_inclusive('\n').collect();
    let mut outer_fence: Option<(u8, usize)> = None;
    let mut i = 0;

    while i < lines.len() {
        let line = lines[i];
        if let Some((fence_char, fence_len)) = outer_fence {
            md_buf.push_str(line);
            if is_fence_close(line, fence_char, fence_len) {
                outer_fence = None;
            }
            i += 1;
            continue;
        }
        if let Some((fence_char, fence_len, info)) = parse_fence_open(line) {
            let lang = info
                .split_whitespace()
                .next()
                .unwrap_or("")
                .to_ascii_lowercase();
            let is_explicit_visual_fence =
                matches!(lang.as_str(), "chart" | "dashboard" | "json-chart");
            let is_json_fallback_fence = matches!(lang.as_str(), "json" | "");
            if is_explicit_visual_fence || is_json_fallback_fence {
                // Scan ahead for a matching closing fence.
                let mut body = String::new();
                let mut closed_at = None;
                let mut j = i + 1;
                while j < lines.len() {
                    if is_fence_close(lines[j], fence_char, fence_len) {
                        closed_at = Some(j);
                        break;
                    }
                    body.push_str(lines[j]);
                    j += 1;
                }
                let parsed = closed_at.and_then(|end_idx| {
                    let spec = if is_explicit_visual_fence {
                        parse_visual_spec(&body)
                    } else {
                        parse_strict_json_visual_spec(&body)
                    }?;
                    Some((end_idx, spec))
                });
                if let Some((end_idx, spec)) = parsed {
                    if !md_buf.trim().is_empty() {
                        parts.push(MarkdownPart::Markdown(std::mem::take(&mut md_buf)));
                    } else {
                        md_buf.clear();
                    }
                    parts.push(MarkdownPart::Visual {
                        raw: body.trim().to_string(),
                        spec,
                    });
                    i = end_idx + 1;
                    continue;
                }
            }
            // Any non-visual (or streaming/invalid) fence opens an outer fenced block so
            // quoted examples inside it are left verbatim in Markdown.
            outer_fence = Some((fence_char, fence_len));
        }
        md_buf.push_str(line);
        i += 1;
    }

    if !md_buf.trim().is_empty() || parts.is_empty() {
        parts.push(MarkdownPart::Markdown(md_buf));
    }
    parts
}

/// Strips trailing commas before `}` or `]` outside strings so slightly sloppy local-model JSON
/// still parses cleanly.
fn strip_trailing_commas(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut in_str = false;
    let mut escaped = false;
    let mut i = 0;
    while i < bytes.len() {
        let ch = input[i..].chars().next().unwrap();
        let ch_len = ch.len_utf8();
        if in_str {
            out.push(ch);
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_str = false;
            }
            i += ch_len;
            continue;
        }
        if ch == '"' {
            in_str = true;
            out.push(ch);
            i += ch_len;
            continue;
        }
        if ch == ',' {
            // Look ahead past whitespace for `}` or `]`.
            let rest = input[i + ch_len..].trim_start();
            if rest.starts_with('}') || rest.starts_with(']') {
                i += ch_len;
                continue;
            }
        }
        out.push(ch);
        i += ch_len;
    }
    out
}

/// Strictly parses a ` ```json ` or bare ` ``` ` fenced block as a native [`VisualSpec`] ONLY
/// when the JSON object unambiguously conforms to Agent Superviser's dashboard or chart schema.
/// This rescues smaller local models that emit valid dashboard/chart JSON under a `json` fence
/// instead of `chart`/`dashboard`, while leaving arbitrary JSON snippets untouched as code blocks.
fn parse_strict_json_visual_spec(raw: &str) -> Option<VisualSpec> {
    let cleaned = raw.trim().trim_start_matches('\u{feff}');
    if !cleaned.starts_with('{') || !cleaned.ends_with('}') {
        return None;
    }
    let val: Value = serde_json::from_str(cleaned)
        .or_else(|_| serde_json::from_str(&strip_trailing_commas(cleaned)))
        .ok()?;
    let obj = val.as_object()?;

    const DASHBOARD_KEYS: &[&str] = &[
        "title",
        "subtitle",
        "description",
        "kpis",
        "charts",
        "table",
        "tables",
    ];
    const STANDALONE_CHART_KEYS: &[&str] = &[
        "type",
        "kind",
        "title",
        "subtitle",
        "description",
        "note",
        "unit",
        "items",
    ];

    let looks_like_dashboard = (obj.get("charts").is_some_and(Value::is_array)
        || obj.get("kpis").is_some_and(Value::is_array))
        && obj.keys().all(|k| DASHBOARD_KEYS.contains(&k.as_str()));

    let looks_like_standalone_chart = obj
        .get("type")
        .or_else(|| obj.get("kind"))
        .and_then(Value::as_str)
        .is_some_and(|t| {
            matches!(
                t.trim().to_ascii_lowercase().as_str(),
                "hbar" | "horizontal_bar" | "bar" | "bars" | "line" | "area" | "pie" | "donut" | "doughnut"
            )
        })
        && obj.get("items").is_some_and(|v| v.as_array().is_some_and(|a| !a.is_empty()))
        && obj.keys().all(|k| STANDALONE_CHART_KEYS.contains(&k.as_str()));

    if !looks_like_dashboard && !looks_like_standalone_chart {
        return None;
    }

    let spec = parse_visual_spec(cleaned)?;
    // Require at least one parsed chart or KPI card so empty/malformed arrays stay code blocks.
    if spec.charts.is_empty() && spec.kpis.is_empty() {
        return None;
    }
    Some(spec)
}

pub(super) fn parse_visual_spec(raw: &str) -> Option<VisualSpec> {
    let cleaned = raw.trim().trim_start_matches('\u{feff}');
    if cleaned.is_empty() {
        return None;
    }
    let val: Value = serde_json::from_str(cleaned)
        .or_else(|_| serde_json::from_str(&strip_trailing_commas(cleaned)))
        .ok()?;
    let obj = val.as_object()?;

    let title = get_str(obj, &["title"]);
    let subtitle = get_str(obj, &["subtitle", "description"]);

    let mut kpis: Vec<KpiCard> = obj
        .get("kpis")
        .or_else(|| obj.get("metrics"))
        .or_else(|| obj.get("stats"))
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(parse_kpi).collect())
        .unwrap_or_default();

    let mut charts: Vec<ChartSpec> = obj
        .get("charts")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(parse_chart).collect())
        .unwrap_or_default();

    let mut tables: Vec<TableSpec> = Vec::new();
    if let Some(t) = obj.get("table").and_then(parse_table) {
        tables.push(t);
    }
    if let Some(arr) = obj.get("tables").and_then(Value::as_array) {
        for item in arr {
            if let Some(t) = parse_table(item) {
                tables.push(t);
            }
        }
    }

    // Also support standalone single-widget JSON objects:
    // { "type": "bar"|"hbar"|"line"|"area"|"pie"|"donut"|"kpis"|"table", ... }
    let mut standalone_wrapped = false;
    if kpis.is_empty() && charts.is_empty() && tables.is_empty() {
        let kind = get_str(obj, &["type", "kind"])
            .unwrap_or_default()
            .to_ascii_lowercase();
        if matches!(kind.as_str(), "kpis" | "kpi" | "stats" | "metrics") {
            if let Some(arr) = obj
                .get("items")
                .or_else(|| obj.get("data"))
                .and_then(Value::as_array)
            {
                kpis = arr.iter().filter_map(parse_kpi).collect();
            }
        } else if kind == "table" || obj.contains_key("columns") {
            if let Some(t) = parse_table(&val) {
                tables.push(t);
                standalone_wrapped = true;
            }
        } else if let Some(c) = parse_chart(&val) {
            charts.push(c);
            standalone_wrapped = true;
        }
    }

    if kpis.is_empty() && charts.is_empty() && tables.is_empty() {
        return None;
    }

    // Avoid repeating title/subtitle twice when a standalone chart/table was wrapped, or when
    // a single-child dashboard duplicates the exact same non-empty title/subtitle.
    let (single_child_title, single_child_subtitle) =
        if kpis.is_empty() && charts.len() == 1 && tables.is_empty() {
            (charts[0].title.as_deref(), charts[0].subtitle.as_deref())
        } else if kpis.is_empty() && tables.len() == 1 && charts.is_empty() {
            (tables[0].title.as_deref(), tables[0].subtitle.as_deref())
        } else {
            (None, None)
        };
    let root_title =
        if standalone_wrapped || (title.is_some() && title.as_deref() == single_child_title) {
            None
        } else {
            title
        };
    let root_subtitle = if standalone_wrapped
        || (subtitle.is_some() && subtitle.as_deref() == single_child_subtitle)
    {
        None
    } else {
        subtitle
    };

    Some(VisualSpec {
        title: root_title,
        subtitle: root_subtitle,
        kpis,
        charts,
        tables,
    })
}

fn get_str(obj: &serde_json::Map<String, Value>, keys: &[&str]) -> Option<String> {
    for key in keys {
        if let Some(v) = obj.get(*key) {
            match v {
                Value::String(s) if !s.trim().is_empty() => return Some(s.trim().to_string()),
                Value::Number(n) => return Some(n.to_string()),
                _ => {}
            }
        }
    }
    None
}

fn get_f64(obj: &serde_json::Map<String, Value>, keys: &[&str]) -> Option<f64> {
    // Cap magnitude well below `f32::MAX` (~3.4e38) so chart scale/arc math in `f32` never overflows to Inf/NaN.
    const MAX_CHART_MAGNITUDE: f64 = 1e30;
    for key in keys {
        if let Some(v) = obj.get(*key) {
            if let Some(n) = v
                .as_f64()
                .filter(|n| n.is_finite() && n.abs() <= MAX_CHART_MAGNITUDE)
            {
                return Some(n);
            }
            if let Some(s) = v.as_str()
                && let Ok(n) = s.trim().replace(',', "").parse::<f64>()
                && n.is_finite()
                && n.abs() <= MAX_CHART_MAGNITUDE
            {
                return Some(n);
            }
        }
    }
    None
}

fn parse_kpi(v: &Value) -> Option<KpiCard> {
    let obj = v.as_object()?;
    let label = get_str(obj, &["label", "title", "name"])?;
    let value = get_str(obj, &["value", "metric", "text"])?;
    let detail = get_str(obj, &["detail", "subtitle", "sub", "note"]);
    let tone = get_str(obj, &["tone", "color"]);
    Some(KpiCard {
        label,
        value,
        detail,
        tone,
    })
}

fn parse_chart_kind(raw: Option<&str>) -> ChartKind {
    match raw.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
        Some("hbar" | "horizontal_bar" | "horizontal-bar" | "bars") => ChartKind::HBar,
        Some("bar" | "vbar" | "column" | "vertical_bar") => ChartKind::Bar,
        Some("line" | "trend") => ChartKind::Line,
        Some("area") => ChartKind::Area,
        Some("pie") => ChartKind::Pie,
        Some("donut" | "doughnut" | "ring") => ChartKind::Donut,
        _ => ChartKind::HBar,
    }
}

fn parse_chart(v: &Value) -> Option<ChartSpec> {
    let obj = v.as_object()?;
    let raw_items = obj
        .get("items")
        .or_else(|| obj.get("data"))
        .or_else(|| obj.get("points"))
        .or_else(|| obj.get("series"))
        .and_then(Value::as_array)?;
    let items: Vec<ChartDatum> = raw_items
        .iter()
        .filter_map(|item| {
            let m = item.as_object()?;
            let label = get_str(m, &["label", "name", "x", "category"])?;
            let value = get_f64(m, &["value", "y", "amount", "count", "score"])?;
            let display = get_str(m, &["display", "formatted", "value_label", "text"]);
            let badge = get_str(m, &["badge", "tag", "pill"]);
            let color = get_str(m, &["color", "tone"]);
            Some(ChartDatum {
                label,
                value,
                display,
                badge,
                color,
            })
        })
        .collect();
    if items.is_empty() {
        return None;
    }
    let kind_str = get_str(obj, &["type", "kind"]);
    Some(ChartSpec {
        kind: parse_chart_kind(kind_str.as_deref()),
        title: get_str(obj, &["title", "name"]),
        subtitle: get_str(obj, &["subtitle", "description"]),
        note: get_str(obj, &["note", "meta", "right"]),
        unit: get_str(obj, &["unit", "suffix"]),
        items,
    })
}

fn parse_table(v: &Value) -> Option<TableSpec> {
    let obj = v.as_object()?;
    let columns: Vec<String> = obj
        .get("columns")
        .or_else(|| obj.get("headers"))
        .and_then(Value::as_array)?
        .iter()
        .filter_map(|c| match c {
            Value::String(s) => Some(s.clone()),
            Value::Object(m) => get_str(m, &["label", "title", "name"]),
            _ => None,
        })
        .collect();
    if columns.is_empty() {
        return None;
    }
    let rows: Vec<Vec<TableCell>> = obj
        .get("rows")
        .and_then(Value::as_array)?
        .iter()
        .filter_map(|row| {
            if let Some(arr) = row.as_array() {
                Some(arr.iter().map(parse_table_cell).collect())
            } else {
                // Allow object-keyed rows matched against column names.
                row.as_object().map(|m| {
                    columns
                        .iter()
                        .map(|col| {
                            m.get(col)
                                .map(parse_table_cell)
                                .unwrap_or_else(|| TableCell {
                                    text: Some("—".into()),
                                    badge: None,
                                    detail: None,
                                    tone: None,
                                    mono: false,
                                })
                        })
                        .collect()
                })
            }
        })
        .collect();
    if rows.is_empty() {
        return None;
    }
    Some(TableSpec {
        title: get_str(obj, &["title", "name"]),
        subtitle: get_str(obj, &["subtitle", "description"]),
        note: get_str(obj, &["note", "meta", "right"]),
        columns,
        rows,
    })
}

fn parse_table_cell(v: &Value) -> TableCell {
    match v {
        Value::Object(m) => {
            let badge = get_str(m, &["badge", "status", "tag"]);
            let mut text = get_str(m, &["text", "value", "label"]);
            let detail = get_str(m, &["detail", "sub", "subtitle"]);
            let tone = get_str(m, &["tone", "color"]);
            let mono = m.get("mono").and_then(Value::as_bool).unwrap_or(false);
            if badge.is_none() && text.is_none() && detail.is_none() {
                text = Some("—".into());
            }
            TableCell {
                text,
                badge,
                detail,
                tone,
                mono,
            }
        }
        Value::Number(n) => TableCell {
            text: Some(n.to_string()),
            badge: None,
            detail: None,
            tone: None,
            mono: true,
        },
        Value::Bool(b) => TableCell {
            text: None,
            badge: Some(if *b { "PASS".into() } else { "FAIL".into() }),
            detail: None,
            tone: Some(if *b { "good".into() } else { "bad".into() }),
            mono: false,
        },
        Value::String(s) => {
            let t = s.trim();
            let upper = t.to_ascii_uppercase();
            if matches!(upper.as_str(), "PASS" | "OK" | "YES") {
                TableCell {
                    text: None,
                    badge: Some(t.to_string()),
                    detail: None,
                    tone: Some("good".into()),
                    mono: false,
                }
            } else if matches!(upper.as_str(), "FAIL" | "ERROR" | "NO") {
                TableCell {
                    text: None,
                    badge: Some(t.to_string()),
                    detail: None,
                    tone: Some("bad".into()),
                    mono: false,
                }
            } else if matches!(upper.as_str(), "WARN" | "SKIP" | "PARTIAL") {
                TableCell {
                    text: None,
                    badge: Some(t.to_string()),
                    detail: None,
                    tone: Some("warn".into()),
                    mono: false,
                }
            } else {
                TableCell {
                    text: Some(t.to_string()),
                    badge: None,
                    detail: None,
                    tone: None,
                    mono: looks_numeric(t),
                }
            }
        }
        _ => TableCell {
            text: Some("—".into()),
            badge: None,
            detail: None,
            tone: None,
            mono: false,
        },
    }
}

fn looks_numeric(s: &str) -> bool {
    !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_digit() || matches!(c, '.' | ',' | '%' | 'x' | 's' | 'k' | 'M' | '+' | '-' | ' '))
        && s.chars().any(|c| c.is_ascii_digit())
}

fn series_palette(is_dark: bool) -> [Hsla; 8] {
    if is_dark {
        [
            rgb(0x4f83ff).into(), // blue
            rgb(0x34d399).into(), // emerald
            rgb(0xf59e0b).into(), // amber
            rgb(0xa78bfa).into(), // violet
            rgb(0xf87171).into(), // coral/red
            rgb(0x84cc16).into(), // lime
            rgb(0x22d3ee).into(), // cyan
            rgb(0xf472b6).into(), // pink
        ]
    } else {
        [
            rgb(0x2563eb).into(), // blue
            rgb(0x059669).into(), // emerald
            rgb(0xd97706).into(), // amber
            rgb(0x7c3aed).into(), // violet
            rgb(0xdc2626).into(), // red
            rgb(0x65a30d).into(), // lime
            rgb(0x0891b2).into(), // cyan
            rgb(0xdb2777).into(), // pink
        ]
    }
}

fn resolve_color(name: Option<&str>, fallback_idx: usize, p: Palette, is_dark: bool) -> Hsla {
    let pal = series_palette(is_dark);
    let Some(raw) = name.map(|s| s.trim()) else {
        return pal[fallback_idx % pal.len()];
    };
    if let Some(hex) = raw.strip_prefix('#')
        && hex.len() == 6
        && let Ok(v) = u32::from_str_radix(hex, 16)
    {
        return rgb(v).into();
    }
    match raw.to_ascii_lowercase().as_str() {
        "good" | "green" | "emerald" | "pass" | "success" => p.good,
        "accent" | "blue" | "primary" | "info" => pal[0],
        "teal" | "mint" => pal[1],
        "warn" | "amber" | "yellow" | "orange" => p.warn,
        "purple" | "violet" => pal[3],
        "bad" | "red" | "coral" | "fail" | "danger" | "error" => p.bad,
        "lime" => pal[5],
        "cyan" => pal[6],
        "pink" => pal[7],
        "muted" | "neutral" | "gray" | "grey" => p.text,
        _ => pal[fallback_idx % pal.len()],
    }
}

fn format_number(val: f64, unit: Option<&str>) -> String {
    if !val.is_finite() {
        return "—".to_string();
    }
    let val = if val.abs() < 1e-9 { 0.0 } else { val };
    let num = if val.abs() >= 1e15 {
        format!("{val:.2e}")
    } else if (val - val.round()).abs() < 1e-6 {
        format!("{}", val.round() as i64)
    } else if val.abs() >= 100.0 {
        format!("{val:.1}")
    } else {
        format!("{val:.2}")
    };
    match unit {
        Some(u) if !u.is_empty() => {
            if u.starts_with('%') || u == "x" || u == "s" || u == "ms" || u == "k" || u == "M" {
                format!("{num}{u}")
            } else {
                format!("{num} {u}")
            }
        }
        _ => num,
    }
}

/// Deterministic FNV-1a mix so visual cards, charts, tables, and copy buttons never share
/// colliding GPUI `ElementId`s across different messages or segments.
fn visual_elem_id(id_seed: u64, namespace: u8, idx: usize) -> usize {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in id_seed.to_le_bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x100000001b3);
    }
    h ^= u64::from(namespace);
    h = h.wrapping_mul(0x100000001b3);
    for b in (idx as u64).to_le_bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x100000001b3);
    }
    h as usize
}

/// Renders a complete native GPUI dashboard or chart visual inline in chat.
pub(super) fn render_visual_card(
    id_seed: u64,
    raw_json: String,
    spec: &VisualSpec,
    p: Palette,
    is_dark: bool,
) -> AnyElement {
    let copy_json = raw_json;
    let card_bg = p.surface_subtle;
    let copy_btn_id = visual_elem_id(id_seed, 1, 0);

    let mut root = v_flex()
        .w_full()
        .my_1()
        .gap_2p5();

    // Optional top dashboard header + subtle Copy JSON button
    if spec.title.is_some() || spec.subtitle.is_some() {
        root = root.child(
            h_flex()
                .w_full()
                .items_start()
                .justify_between()
                .gap_2()
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .gap_0p5()
                        .when_some(spec.title.clone(), |col, t| {
                            col.child(
                                div()
                                    .text_sm()
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .text_color(p.text)
                                    .child(t),
                            )
                        })
                        .when_some(spec.subtitle.clone(), |col, s| {
                            col.child(div().text_xs().text_color(p.muted).child(s))
                        }),
                )
                .when(!copy_json.is_empty(), |row| {
                    row.child(copy_data_button(copy_btn_id, copy_json.clone()))
                }),
        );
    }

    // 1. KPI cards strip
    if !spec.kpis.is_empty() {
        let show_copy_for_kpi_only = !copy_json.is_empty()
            && spec.title.is_none()
            && spec.subtitle.is_none()
            && spec.charts.is_empty()
            && spec.tables.is_empty();
        if show_copy_for_kpi_only {
            root = root.child(
                h_flex()
                    .w_full()
                    .justify_end()
                    .child(copy_data_button(copy_btn_id, copy_json.clone())),
            );
        }
        root = root.child(
            h_flex()
                .w_full()
                .gap_2()
                .flex_wrap()
                .items_stretch()
                .children(spec.kpis.iter().map(|kpi| {
                    let val_color = kpi
                        .tone
                        .as_deref()
                        .map(|t| resolve_color(Some(t), 0, p, is_dark))
                        .unwrap_or(p.text);
                    v_flex()
                        .flex_1()
                        .min_w(px(155.0))
                        .p_3()
                        .gap_1()
                        .rounded(px(10.0))
                        .bg(card_bg)
                        .border_1()
                        .border_color(p.line)
                        .child(
                            div()
                                .text_size(px(10.0))
                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                .text_color(p.muted)
                                .child(kpi.label.to_ascii_uppercase()),
                        )
                        .child(
                            div()
                                .text_size(px(21.0))
                                .font_weight(gpui_kit::FontWeight::BOLD)
                                .font_family(crate::design::font::MONO)
                                .text_color(val_color)
                                .child(kpi.value.clone()),
                        )
                        .when_some(kpi.detail.clone(), |card, d| {
                            card.child(
                                div()
                                    .text_xs()
                                    .text_color(p.muted)
                                    .child(d),
                            )
                        })
                })),
        );
    }

    // 2. Charts grid (2-up side-by-side when 2+ charts, full width for 1 chart)
    if !spec.charts.is_empty() {
        let two_up = spec.charts.len() >= 2;
        let show_copy_on_first =
            !copy_json.is_empty() && spec.title.is_none() && spec.subtitle.is_none();
        root = root.child(
            h_flex()
                .w_full()
                .gap_2p5()
                .flex_wrap()
                .items_stretch()
                .children(spec.charts.iter().enumerate().map(|(ci, chart)| {
                    let chart_id = visual_elem_id(id_seed, 2, ci);
                    let copy_here =
                        (show_copy_on_first && ci == 0).then(|| (copy_btn_id, copy_json.clone()));
                    render_chart_card(chart_id, chart, two_up, copy_here, p, is_dark)
                })),
        );
    }

    // 3. Rich comparison matrix tables
    if !spec.tables.is_empty() {
        let show_copy_on_first = !copy_json.is_empty()
            && spec.title.is_none()
            && spec.subtitle.is_none()
            && spec.charts.is_empty();
        for (ti, table) in spec.tables.iter().enumerate() {
            let copy_here =
                (show_copy_on_first && ti == 0).then(|| (copy_btn_id, copy_json.clone()));
            root = root.child(render_table_card(
                visual_elem_id(id_seed, 3, ti),
                table,
                copy_here,
                p,
                is_dark,
            ));
        }
    }

    root.into_any_element()
}

fn copy_data_button(id_seed: usize, json: String) -> impl IntoElement {
    Button::new(("visual-copy-json", id_seed))
        .ghost()
        .xsmall()
        .icon(IconName::Copy)
        .tooltip("Copy chart JSON data")
        .on_click(move |_, _, cx: &mut App| {
            cx.write_to_clipboard(ClipboardItem::new_string(json.clone()));
        })
}

fn render_chart_card(
    chart_id: usize,
    chart: &ChartSpec,
    two_up: bool,
    copy_json: Option<(usize, String)>,
    p: Palette,
    is_dark: bool,
) -> Div {
    let card_bg = p.surface_subtle;
    let mut card = v_flex()
        .flex_1()
        .min_w(px(if two_up { 310.0 } else { 260.0 }))
        .p_3()
        .gap_2p5()
        .rounded(px(10.0))
        .bg(card_bg)
        .border_1()
        .border_color(p.line);

    if chart.title.is_some() || chart.note.is_some() || chart.subtitle.is_some() || copy_json.is_some() {
        card = card.child(
            v_flex()
                .gap_0p5()
                .child(
                    h_flex()
                        .w_full()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_xs()
                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                .text_color(p.text)
                                .truncate()
                                .child(chart.title.clone().unwrap_or_default()),
                        )
                        .child(
                            h_flex()
                                .flex_shrink_0()
                                .items_center()
                                .gap_1()
                                .when_some(chart.note.clone(), |row, note| {
                                    row.child(
                                        div()
                                            .text_size(px(10.5))
                                            .text_color(p.muted)
                                            .child(note),
                                    )
                                })
                                .when_some(copy_json, |row, (btn_id, json)| {
                                    row.child(copy_data_button(btn_id, json))
                                }),
                        ),
                )
                .when_some(chart.subtitle.clone(), |col, sub| {
                    col.child(div().text_size(px(11.0)).text_color(p.muted).child(sub))
                }),
        );
    }

    let body: AnyElement = match chart.kind {
        ChartKind::HBar => render_hbar_body(chart_id, chart, p, is_dark).into_any_element(),
        ChartKind::Bar => render_vertical_bar_body(chart_id, chart, p, is_dark).into_any_element(),
        ChartKind::Line => render_line_body(chart_id, chart, p, is_dark).into_any_element(),
        ChartKind::Area => render_area_body(chart_id, chart, p, is_dark).into_any_element(),
        ChartKind::Pie | ChartKind::Donut => {
            render_pie_body(chart_id, chart, p, is_dark).into_any_element()
        }
    };

    card.child(body)
}

fn contrast_fg_for(bg: Hsla) -> Hsla {
    let rgba = bg.to_rgb();
    let lin = |v: f32| {
        if v <= 0.03928 {
            v / 12.92
        } else {
            ((v + 0.055) / 1.055).powf(2.4)
        }
    };
    let lum = 0.2126 * lin(rgba.r) + 0.7152 * lin(rgba.g) + 0.0722 * lin(rgba.b);
    if lum > 0.32 {
        rgb(0x0b1020).into()
    } else {
        rgb(0xffffff).into()
    }
}

/// Horizontal comparison bar rows matching the crisp T3 Code dashboard aesthetic:
/// colored dot + label on left, proportional rounded bar with optional inline pill badge,
/// and right-aligned monospace value.
fn render_hbar_body(chart_id: usize, chart: &ChartSpec, p: Palette, is_dark: bool) -> impl IntoElement {
    let max_val = chart
        .items
        .iter()
        .map(|d| d.value.max(0.0))
        .fold(0.0_f64, f64::max);

    v_flex()
        .w_full()
        .gap_2()
        .children(chart.items.iter().enumerate().map(|(i, item)| {
            let color = resolve_color(item.color.as_deref(), i, p, is_dark);
            let badge_fg = contrast_fg_for(color);
            let is_positive = item.value > 0.0 && max_val > 0.0;
            let frac = if is_positive {
                (item.value / max_val).clamp(0.02, 1.0) as f32
            } else {
                0.0
            };
            let val_text = item
                .display
                .clone()
                .unwrap_or_else(|| format_number(item.value, chart.unit.as_deref()));
            let full_label = item.label.clone();

            h_flex()
                .w_full()
                .items_center()
                .gap_2p5()
                // Dot + label
                .child(
                    h_flex()
                        .id(("hbar-label", chart_id.saturating_mul(256).saturating_add(i)))
                        .w(px(96.0))
                        .flex_shrink_0()
                        .items_center()
                        .gap_1p5()
                        .tooltip(move |w, cx| Tooltip::new(full_label.clone()).build(w, cx))
                        .child(div().size(px(7.0)).flex_shrink_0().rounded_full().bg(color))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_xs()
                                .font_weight(gpui_kit::FontWeight::MEDIUM)
                                .text_color(p.text)
                                .truncate()
                                .child(item.label.clone()),
                        ),
                )
                // Proportional bar track
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .h(px(20.0))
                        .flex()
                        .items_center()
                        .child(if is_positive {
                            h_flex()
                                .h(px(18.0))
                                .w(gpui_kit::relative(frac))
                                .min_w(px(if item.badge.is_some() { 34.0 } else { 6.0 }))
                                .px_1p5()
                                .items_center()
                                .overflow_hidden()
                                .rounded(px(5.0))
                                .bg(color)
                                .when_some(item.badge.clone(), |bar, badge| {
                                    bar.child(
                                        div()
                                            .min_w_0()
                                            .text_size(px(10.0))
                                            .font_weight(gpui_kit::FontWeight::BOLD)
                                            .font_family(crate::design::font::MONO)
                                            .text_color(badge_fg)
                                            .truncate()
                                            .child(badge),
                                    )
                                })
                                .into_any_element()
                        } else {
                            div()
                                .h(px(14.0))
                                .w(px(2.0))
                                .rounded_full()
                                .bg(p.line)
                                .into_any_element()
                        }),
                )
                // Right-aligned value
                .child(
                    div()
                        .w(px(64.0))
                        .flex_shrink_0()
                        .text_right()
                        .text_xs()
                        .font_family(crate::design::font::MONO)
                        .text_color(p.text.opacity(0.9))
                        .truncate()
                        .child(val_text),
                )
        }))
}

#[derive(Clone)]
struct PlotRow {
    label: SharedString,
    value: f64,
    display: SharedString,
    color: Hsla,
}

fn to_plot_rows(chart: &ChartSpec, p: Palette, is_dark: bool) -> Vec<PlotRow> {
    chart
        .items
        .iter()
        .enumerate()
        .map(|(i, d)| PlotRow {
            label: d.label.clone().into(),
            value: d.value,
            display: d
                .display
                .clone()
                .unwrap_or_else(|| format_number(d.value, chart.unit.as_deref()))
                .into(),
            color: resolve_color(d.color.as_deref(), i, p, is_dark),
        })
        .collect()
}

fn render_vertical_bar_body(
    chart_id: usize,
    chart: &ChartSpec,
    p: Palette,
    is_dark: bool,
) -> impl IntoElement {
    let rows = to_plot_rows(chart, p, is_dark);
    let unit = chart.unit.clone();
    div().w_full().h(px(190.0)).child(
        BarChart::new(rows)
            .id(("visual-vbar", chart_id))
            .appear(false)
            .band(|d: &PlotRow| d.label.clone())
            .value(|d: &PlotRow| d.value)
            .fill(|d: &PlotRow, _, _, _| d.color)
            .value_axis(true)
            .grid(true)
            .corner_radii(Corners {
                top_left: px(5.0),
                top_right: px(5.0),
                bottom_left: px(0.0),
                bottom_right: px(0.0),
            })
            .value_tick_format(move |v| format_number(v, unit.as_deref()))
            .tooltip_value(|d: &PlotRow, _| d.display.clone()),
    )
}

fn render_line_body(
    chart_id: usize,
    chart: &ChartSpec,
    p: Palette,
    is_dark: bool,
) -> impl IntoElement {
    let rows = to_plot_rows(chart, p, is_dark);
    let stroke = rows
        .first()
        .map(|r| r.color)
        .unwrap_or_else(|| resolve_color(None, 0, p, is_dark));
    let unit = chart.unit.clone();
    div().w_full().h(px(190.0)).child(
        LineChart::new(rows)
            .id(("visual-line", chart_id))
            .appear(false)
            .x(|d: &PlotRow| d.label.clone())
            .y(|d: &PlotRow| d.value)
            .stroke(stroke)
            .dot()
            .y_axis(true)
            .y_tick_format(move |v| format_number(v, unit.as_deref()))
            .tooltip_value(|d: &PlotRow, _| d.display.clone()),
    )
}

fn render_area_body(
    chart_id: usize,
    chart: &ChartSpec,
    p: Palette,
    is_dark: bool,
) -> impl IntoElement {
    let rows = to_plot_rows(chart, p, is_dark);
    let stroke = rows
        .first()
        .map(|r| r.color)
        .unwrap_or_else(|| resolve_color(None, 0, p, is_dark));
    let unit = chart.unit.clone();
    div().w_full().h(px(190.0)).child(
        AreaChart::new(rows)
            .id(("visual-area", chart_id))
            .appear(false)
            .x(|d: &PlotRow| d.label.clone())
            .y(|d: &PlotRow| d.value)
            .stroke(stroke)
            .fill(stroke.opacity(0.22))
            .y_axis(true)
            .y_tick_format(move |v| format_number(v, unit.as_deref()))
            .tooltip_value(|d: &PlotRow, _, _| d.display.clone()),
    )
}

fn render_pie_body(
    chart_id: usize,
    chart: &ChartSpec,
    p: Palette,
    is_dark: bool,
) -> impl IntoElement {
    let rows = to_plot_rows(chart, p, is_dark);
    let total: f64 = rows.iter().map(|r| r.value.max(0.0)).sum();
    let has_positive = total > 0.0;
    let is_donut = chart.kind == ChartKind::Donut;
    let legend_rows = rows.clone();

    let mut pie = PieChart::new(rows)
        .id(("visual-pie", chart_id))
        .appear(false)
        .value(|d: &PlotRow| d.value.max(0.0) as f32)
        .color(|d: &PlotRow| d.color)
        .pad_angle(0.02)
        .tooltip_name(|d: &PlotRow| d.label.clone())
        .tooltip_value(|d: &PlotRow, _, pct| format!("{} ({pct:.0}%)", d.display).into());
    if is_donut {
        pie = pie.inner_radius_ratio(0.56);
    }

    h_flex()
        .w_full()
        .gap_3()
        .items_center()
        .flex_wrap()
        .when(has_positive, |row| {
            row.child(div().size(px(156.0)).flex_shrink_0().child(pie))
        })
        .child(
            v_flex()
                .flex_1()
                .min_w(px(140.0))
                .gap_1p5()
                .children(legend_rows.into_iter().map(|row| {
                    let pct = if total > 0.0 {
                        (row.value.max(0.0) / total * 100.0).round() as u64
                    } else {
                        0
                    };
                    h_flex()
                        .w_full()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(
                            h_flex()
                                .flex_1()
                                .min_w_0()
                                .items_center()
                                .gap_1p5()
                                .child(
                                    div()
                                        .size(px(8.0))
                                        .flex_shrink_0()
                                        .rounded_full()
                                        .bg(row.color),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .text_xs()
                                        .text_color(p.text)
                                        .truncate()
                                        .child(row.label),
                                ),
                        )
                        .child(
                            div()
                                .flex_shrink_0()
                                .text_xs()
                                .font_family(crate::design::font::MONO)
                                .text_color(p.muted)
                                .child(format!("{} ({pct}%)", row.display)),
                        )
                })),
        )
}

/// Rich comparison matrix table supporting colored status pills (`PASS`/`FAIL`/`WARN`)
/// and quiet muted sub-details inside every cell.
fn render_table_card(
    table_id: usize,
    table: &TableSpec,
    copy_json: Option<(usize, String)>,
    p: Palette,
    is_dark: bool,
) -> Div {
    let card_bg = p.surface_subtle;
    let col_count = table.columns.len().max(1);
    // Estimate whether each column is mostly numeric so headers/values right-align cleanly.
    let col_right_aligned: HashMap<usize, bool> = (0..col_count)
        .map(|ci| {
            let all_mono = ci > 0
                && !table.rows.is_empty()
                && table.rows.iter().all(|row| {
                    row.get(ci)
                        .is_some_and(|c| c.badge.is_none() && c.detail.is_none() && c.mono)
                });
            (ci, all_mono)
        })
        .collect();

    v_flex()
        .w_full()
        .p_3()
        .gap_2()
        .rounded(px(10.0))
        .bg(card_bg)
        .border_1()
        .border_color(p.line)
        .when(
            table.title.is_some()
                || table.subtitle.is_some()
                || table.note.is_some()
                || copy_json.is_some(),
            |card| {
                card.child(
                    v_flex()
                        .gap_0p5()
                        .child(
                            h_flex()
                                .w_full()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .text_xs()
                                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                        .text_color(p.text)
                                        .truncate()
                                        .child(table.title.clone().unwrap_or_default()),
                                )
                                .child(
                                    h_flex()
                                        .flex_shrink_0()
                                        .items_center()
                                        .gap_1()
                                        .when_some(table.note.clone(), |row, note| {
                                            row.child(
                                                div()
                                                    .text_size(px(10.5))
                                                    .text_color(p.muted)
                                                    .child(note),
                                            )
                                        })
                                        .when_some(copy_json, |row, (btn_id, json)| {
                                            row.child(copy_data_button(btn_id, json))
                                        }),
                                ),
                        )
                        .when_some(table.subtitle.clone(), |col, sub| {
                            col.child(div().text_size(px(11.0)).text_color(p.muted).child(sub))
                        }),
                )
            },
        )
        // Scrollable table grid (horizontal scroll when 4+ columns prevent column crushing)
        .child(
            div()
                .id(("visual-table-scroll", table_id))
                .w_full()
                .when(col_count >= 4, |d| d.overflow_x_scroll())
                .child(
                    v_flex()
                        .w_full()
                        .when(col_count >= 4, |d| d.min_w(px((col_count as f32) * 96.0)))
                        // Column headers
                        .child(
                            h_flex()
                                .w_full()
                                .pb_1p5()
                                .gap_2()
                                .items_end()
                                .border_b_1()
                                .border_color(p.line)
                                .children(table.columns.iter().enumerate().map(|(ci, col)| {
                                    let right = col_right_aligned.get(&ci).copied().unwrap_or(false);
                                    div()
                                        .flex_1()
                                        .min_w(if col_count >= 4 { px(88.0) } else { px(0.0) })
                                        .when(right, |d| d.text_right())
                                        .text_size(px(11.0))
                                        .font_weight(gpui_kit::FontWeight::MEDIUM)
                                        .text_color(p.muted)
                                        .child(col.clone())
                                })),
                        )
                        // Data rows
                        .child(
                            v_flex()
                                .w_full()
                                .children(table.rows.iter().enumerate().map(|(ri, row)| {
                                    let is_last = ri + 1 == table.rows.len();
                                    h_flex()
                                        .w_full()
                                        .py_2()
                                        .gap_2()
                                        .items_center()
                                        .when(!is_last, |r| {
                                            r.border_b_1().border_color(p.line.opacity(0.6))
                                        })
                                        .children((0..col_count).map(|ci| {
                                            let right = col_right_aligned
                                                .get(&ci)
                                                .copied()
                                                .unwrap_or(false);
                                            let cell = row.get(ci);
                                            let mut box_ = v_flex()
                                                .flex_1()
                                                .min_w(if col_count >= 4 { px(88.0) } else { px(0.0) })
                                                .gap_0p5()
                                                .when(right, |c| c.items_end());
                                            if let Some(c) = cell {
                                                if let Some(badge) = &c.badge {
                                                    let tone_col = resolve_color(
                                                        c.tone.as_deref().or(Some(badge.as_str())),
                                                        0,
                                                        p,
                                                        is_dark,
                                                    );
                                                    box_ = box_.child(
                                                        h_flex().child(
                                                            div()
                                                                .px_1p5()
                                                                .py(px(1.5))
                                                                .rounded(px(5.0))
                                                                .bg(tone_col.opacity(0.18))
                                                                .border_1()
                                                                .border_color(tone_col.opacity(0.4))
                                                                .text_size(px(10.0))
                                                                .font_weight(gpui_kit::FontWeight::BOLD)
                                                                .font_family(crate::design::font::MONO)
                                                                .text_color(tone_col)
                                                                .child(badge.clone()),
                                                        ),
                                                    );
                                                }
                                                if let Some(text) = &c.text {
                                                    let text_col = c
                                                        .tone
                                                        .as_deref()
                                                        .map(|t| resolve_color(Some(t), 0, p, is_dark))
                                                        .unwrap_or(p.text);
                                                    box_ = box_.child(
                                                        div()
                                                            .text_xs()
                                                            .when(ci == 0 || c.mono, |d| {
                                                                d.font_weight(if ci == 0 {
                                                                    gpui_kit::FontWeight::SEMIBOLD
                                                                } else {
                                                                    gpui_kit::FontWeight::MEDIUM
                                                                })
                                                            })
                                                            .when(c.mono, |d| d.font_family(crate::design::font::MONO))
                                                            .text_color(text_col)
                                                            .child(text.clone()),
                                                    );
                                                }
                                                if let Some(detail) = &c.detail {
                                                    box_ = box_.child(
                                                        div()
                                                            .text_size(px(10.5))
                                                            .font_family(crate::design::font::MONO)
                                                            .text_color(p.muted)
                                                            .child(detail.clone()),
                                                    );
                                                }
                                            }
                                            box_
                                        }))
                                })),
                        ),
                ),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_dashboard_and_surrounding_markdown() {
        let md = r#"Here are the benchmark results:

```dashboard
{
  "kpis": [
    { "label": "Pass Rate Leader", "value": "4 / 4", "detail": "entropy (100%)", "tone": "good" },
    { "label": "Lowest Tokens", "value": "726k", "detail": "3.3x less", "tone": "accent" }
  ],
  "charts": [
    {
      "type": "hbar",
      "title": "Total Tokens",
      "note": "prompt + completion",
      "items": [
        { "label": "entropy", "value": 726, "display": "726k", "badge": "4/4" },
        { "label": "claude", "value": 2377, "display": "2,377k", "badge": "2/4" },
      ]
    }
  ],
  "table": {
    "title": "Capability Matrix",
    "columns": ["Harness", "C1", "Blended"],
    "rows": [
      ["entropy", { "badge": "PASS", "detail": "88.6k · 39.1s", "tone": "good" }, "0.9991"],
      ["pi", "FAIL", "0.7490"]
    ]
  }
}
```

Summary done."#;

        let parts = split_markdown_visuals(md);
        assert_eq!(parts.len(), 3);
        assert!(matches!(&parts[0], MarkdownPart::Markdown(s) if s.contains("benchmark results")));
        assert!(matches!(&parts[2], MarkdownPart::Markdown(s) if s.contains("Summary done.")));
        let MarkdownPart::Visual { spec, .. } = &parts[1] else {
            panic!("expected Visual segment");
        };
        assert_eq!(spec.kpis.len(), 2);
        assert_eq!(spec.charts.len(), 1);
        assert_eq!(spec.charts[0].kind, ChartKind::HBar);
        assert_eq!(spec.charts[0].items.len(), 2);
        assert_eq!(spec.tables.len(), 1);
        assert_eq!(spec.tables[0].rows.len(), 2);
        assert_eq!(spec.tables[0].rows[1][1].badge.as_deref(), Some("FAIL"));
        assert_eq!(spec.tables[0].rows[1][1].tone.as_deref(), Some("bad"));
    }

    #[test]
    fn standalone_chart_shorthand_parses_all_kinds() {
        for (kind_str, expected) in [
            ("bar", ChartKind::Bar),
            ("hbar", ChartKind::HBar),
            ("line", ChartKind::Line),
            ("area", ChartKind::Area),
            ("pie", ChartKind::Pie),
            ("donut", ChartKind::Donut),
        ] {
            let raw = format!(
                r#"{{ "type": "{kind_str}", "title": "T", "data": [{{ "name": "A", "value": 10 }}, {{ "name": "B", "value": 25 }}] }}"#
            );
            let spec = parse_visual_spec(&raw).expect("valid chart");
            assert_eq!(spec.charts.len(), 1);
            assert_eq!(spec.charts[0].kind, expected);
            assert_eq!(spec.title, None);
        }
    }

    #[test]
    fn streaming_or_invalid_fences_fall_back_to_markdown() {
        let streaming = "Working:\n```chart\n{\"type\": \"bar\", \"items\": [";
        let parts = split_markdown_visuals(streaming);
        assert_eq!(parts.len(), 1);
        assert!(matches!(&parts[0], MarkdownPart::Markdown(_)));

        let invalid = "```chart\nnot json at all\n```\n";
        let parts2 = split_markdown_visuals(invalid);
        assert_eq!(parts2.len(), 1);
        assert!(matches!(&parts2[0], MarkdownPart::Markdown(_)));
    }

    #[test]
    fn preserves_outer_fences_indented_blocks_and_inline_backticks() {
        let quoted_backtick = "````markdown\n```chart\n{\"type\":\"bar\",\"items\":[{\"label\":\"A\",\"value\":1}]}\n```\n````\n";
        let parts = split_markdown_visuals(quoted_backtick);
        assert_eq!(parts.len(), 1);
        assert!(matches!(&parts[0], MarkdownPart::Markdown(s) if s == quoted_backtick));

        let quoted_tilde = "~~~markdown\n```dashboard\n{\"kpis\":[{\"label\":\"X\",\"value\":\"1\"}]}\n```\n~~~\n";
        let parts_tilde = split_markdown_visuals(quoted_tilde);
        assert_eq!(parts_tilde.len(), 1);
        assert!(matches!(&parts_tilde[0], MarkdownPart::Markdown(s) if s == quoted_tilde));

        let indented = "    ```chart\n    {\"type\":\"bar\",\"items\":[{\"label\":\"A\",\"value\":1}]}\n    ```\n";
        let parts_ind = split_markdown_visuals(indented);
        assert_eq!(parts_ind.len(), 1);
        assert!(matches!(&parts_ind[0], MarkdownPart::Markdown(_)));

        let inline = "Use ```chart {\"type\":\"bar\"}``` inline.\n";
        let parts_inline = split_markdown_visuals(inline);
        assert_eq!(parts_inline.len(), 1);
        assert!(matches!(&parts_inline[0], MarkdownPart::Markdown(_)));
    }

    #[test]
    fn handles_mixed_case_tilde_fences_and_trailing_blank_lines() {
        let md = "~~~Chart\n{\"type\":\"bar\",\"items\":[{\"label\":\"A\",\"value\":42}]}\n~~~\n\n";
        assert!(may_contain_visuals(md));
        let parts = split_markdown_visuals(md);
        assert_eq!(parts.len(), 1);
        assert!(matches!(&parts[0], MarkdownPart::Visual { .. }));

        let md_upper = "````Dashboard\n{\"kpis\":[{\"label\":\"Score\",\"value\":\"99%\"}]}\n````\n";
        assert!(may_contain_visuals(md_upper));
        let parts_u = split_markdown_visuals(md_upper);
        assert_eq!(parts_u.len(), 1);
        assert!(matches!(&parts_u[0], MarkdownPart::Visual { .. }));
    }

    #[test]
    fn preserves_root_subtitle_when_single_chart_has_no_title() {
        let raw = r#"{
            "subtitle": "Last 24h",
            "charts": [
                { "type": "bar", "items": [{ "label": "A", "value": 10 }] }
            ]
        }"#;
        let spec = parse_visual_spec(raw).expect("valid dashboard");
        assert_eq!(spec.title, None);
        assert_eq!(spec.subtitle.as_deref(), Some("Last 24h"));
    }

    #[test]
    fn formats_extreme_and_non_finite_numbers_safely() {
        assert_eq!(format_number(f64::NAN, Some("%")), "—");
        assert_eq!(format_number(f64::INFINITY, None), "—");
        assert_eq!(format_number(-0.0000000001, None), "0");
        assert_eq!(format_number(42.0, Some("%")), "42%");
        assert_eq!(format_number(42.5, Some("tok/s")), "42.50 tok/s");
        let huge = format_number(1e20, None);
        assert!(!huge.contains("9223372036854775807"), "must not saturate i64: {huge}");

        // Huge numbers beyond f32 safe range are rejected instead of overflowing to f32::INFINITY.
        let overflow_json = r#"{"type":"pie","items":[{"label":"Huge","value":1e45},{"label":"Ok","value":10}]}"#;
        let spec = parse_visual_spec(overflow_json).expect("ok item still parses");
        assert_eq!(spec.charts[0].items.len(), 1);
        assert_eq!(spec.charts[0].items[0].label, "Ok");
    }

    #[test]
    fn empty_table_object_cell_renders_em_dash_and_trailing_commas_in_strings_survive() {
        let raw = r#"{
            "type": "table",
            "columns": ["Name", "Note"],
            "rows": [
                ["a, }", {},],
            ],
        }"#;
        let spec = parse_visual_spec(raw).expect("valid table");
        assert_eq!(spec.tables[0].rows[0][0].text.as_deref(), Some("a, }"));
        assert_eq!(spec.tables[0].rows[0][1].text.as_deref(), Some("—"));
    }

    #[test]
    fn rescues_valid_dashboard_and_chart_emitted_in_json_fence_without_false_positives() {
        let gemma_md = r#"```json
{
  "charts": [
    {
      "type": "bar",
      "title": "File Distribution by Extension",
      "subtitle": "Summary of files in the current repository",
      "unit": "Count",
      "items": [
        { "label": ".md", "value": 4, "color": "blue" },
        { "label": ".wav", "value": 3, "color": "green" }
      ]
    }
  ],
  "kpis": [
    { "label": "Total Files", "value": "15", "tone": "accent" },
    { "label": "Total Size", "value": "13.71 MB", "tone": "accent" }
  ]
}
```
Summary."#;
        assert!(may_contain_visuals(gemma_md));
        let parts = split_markdown_visuals(gemma_md);
        assert_eq!(parts.len(), 2);
        let MarkdownPart::Visual { spec, .. } = &parts[0] else {
            panic!("expected Visual segment for json-fenced dashboard");
        };
        assert_eq!(spec.charts.len(), 1);
        assert_eq!(spec.charts[0].kind, ChartKind::Bar);
        assert_eq!(spec.charts[0].items.len(), 2);
        assert_eq!(spec.kpis.len(), 2);

        let standalone_json = r#"```json
{
  "type": "pie",
  "title": "Languages",
  "items": [
    { "label": "Rust", "value": 80 },
    { "label": "C", "value": 20 }
  ]
}
```"#;
        let parts_s = split_markdown_visuals(standalone_json);
        assert!(matches!(&parts_s[0], MarkdownPart::Visual { .. }));

        // Arbitrary JSON blocks must NOT be hijacked into visuals.
        let ordinary_json = r#"```json
{
  "name": "my-app",
  "type": "bar",
  "items": [{ "label": "x", "value": 1 }],
  "version": "1.0.0"
}
```"#;
        let parts_ord = split_markdown_visuals(ordinary_json);
        assert_eq!(parts_ord.len(), 1);
        assert!(matches!(&parts_ord[0], MarkdownPart::Markdown(_)));

        let api_json = r#"```json
{ "status": "ok", "charts": [] }
```"#;
        let parts_api = split_markdown_visuals(api_json);
        assert_eq!(parts_api.len(), 1);
        assert!(matches!(&parts_api[0], MarkdownPart::Markdown(_)));
    }
}
