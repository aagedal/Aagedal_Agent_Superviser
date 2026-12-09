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
use gpui_kit::component::{Sizable, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, ClipboardItem, Corners, Div, Hsla, IntoElement, ParentElement, SharedString,
    Styled, div, px, rgb,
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

/// Returns `true` if `markdown` contains a fenced block that may parse as a native visual.
pub(super) fn may_contain_visuals(markdown: &str) -> bool {
    markdown.contains("```")
        && (markdown.contains("chart")
            || markdown.contains("dashboard")
            || markdown.contains("CHART")
            || markdown.contains("DASHBOARD"))
}

/// Splits `markdown` into alternating Markdown and parsed native visual segments.
/// Unclosed fences (still streaming) or malformed JSON blocks stay verbatim inside Markdown so
/// nothing disappears or flickers during generation.
pub(super) fn split_markdown_visuals(markdown: &str) -> Vec<MarkdownPart> {
    if !may_contain_visuals(markdown) {
        return vec![MarkdownPart::Markdown(markdown.to_string())];
    }

    let mut parts: Vec<MarkdownPart> = Vec::new();
    let mut md_buf = String::new();
    let lines: Vec<&str> = markdown.split_inclusive('\n').collect();
    let mut i = 0;

    while i < lines.len() {
        let line = lines[i];
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("```") {
            let lang = rest
                .split_whitespace()
                .next()
                .unwrap_or("")
                .to_ascii_lowercase();
            if matches!(lang.as_str(), "chart" | "dashboard" | "json-chart") {
                // Scan ahead for the closing ``` fence.
                let mut body = String::new();
                let mut closed_at = None;
                let mut j = i + 1;
                while j < lines.len() {
                    if lines[j].trim() == "```" {
                        closed_at = Some(j);
                        break;
                    }
                    body.push_str(lines[j]);
                    j += 1;
                }
                if let Some(end_idx) = closed_at
                    && let Some(spec) = parse_visual_spec(&body)
                {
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
        }
        md_buf.push_str(line);
        i += 1;
    }

    if !md_buf.is_empty() || parts.is_empty() {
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
            }
        } else if let Some(c) = parse_chart(&val) {
            charts.push(c);
        }
    }

    if kpis.is_empty() && charts.is_empty() && tables.is_empty() {
        return None;
    }

    // Avoid repeating title/subtitle twice when a standalone chart/table was wrapped.
    let single_wrapped = kpis.is_empty()
        && ((charts.len() == 1 && tables.is_empty() && charts[0].title == title)
            || (tables.len() == 1 && charts.is_empty() && tables[0].title == title));

    Some(VisualSpec {
        title: if single_wrapped { None } else { title },
        subtitle: if single_wrapped { None } else { subtitle },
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
    for key in keys {
        if let Some(v) = obj.get(*key) {
            if let Some(n) = v.as_f64().filter(|n| n.is_finite()) {
                return Some(n);
            }
            if let Some(s) = v.as_str()
                && let Ok(n) = s.trim().replace(',', "").parse::<f64>()
                && n.is_finite()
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
            let text = get_str(m, &["text", "value", "label"]);
            let detail = get_str(m, &["detail", "sub", "subtitle"]);
            let tone = get_str(m, &["tone", "color"]);
            let mono = m.get("mono").and_then(Value::as_bool).unwrap_or(false);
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
    let num = if (val - val.round()).abs() < 1e-6 {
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

/// Renders a complete native GPUI dashboard or chart visual inline in chat.
pub(super) fn render_visual_card(
    id_seed: usize,
    raw_json: String,
    spec: &VisualSpec,
    p: Palette,
    is_dark: bool,
) -> AnyElement {
    let copy_json = raw_json;
    let card_bg = if is_dark { p.panel } else { p.bg };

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
                .child(copy_data_button(id_seed, copy_json.clone())),
        );
    }

    // 1. KPI cards strip
    if !spec.kpis.is_empty() {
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
                                .font_family("Menlo")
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
        let show_copy_on_first = spec.title.is_none() && spec.subtitle.is_none();
        root = root.child(
            h_flex()
                .w_full()
                .gap_2p5()
                .flex_wrap()
                .items_stretch()
                .children(spec.charts.iter().enumerate().map(|(ci, chart)| {
                    let chart_id = id_seed.saturating_mul(32).saturating_add(ci);
                    let copy_here =
                        (show_copy_on_first && ci == 0).then(|| copy_json.clone());
                    render_chart_card(chart_id, chart, two_up, copy_here, p, is_dark)
                })),
        );
    }

    // 3. Rich comparison matrix tables
    if !spec.tables.is_empty() {
        let show_copy_on_first =
            spec.title.is_none() && spec.subtitle.is_none() && spec.charts.is_empty();
        for (ti, table) in spec.tables.iter().enumerate() {
            let copy_here = (show_copy_on_first && ti == 0).then(|| copy_json.clone());
            root = root.child(render_table_card(
                id_seed.saturating_mul(32).saturating_add(16 + ti),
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
    copy_json: Option<String>,
    p: Palette,
    is_dark: bool,
) -> Div {
    let card_bg = if is_dark { p.panel } else { p.bg };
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
                                .when_some(copy_json, |row, json| {
                                    row.child(copy_data_button(chart_id, json))
                                }),
                        ),
                )
                .when_some(chart.subtitle.clone(), |col, sub| {
                    col.child(div().text_size(px(11.0)).text_color(p.muted).child(sub))
                }),
        );
    }

    let body: AnyElement = match chart.kind {
        ChartKind::HBar => render_hbar_body(chart, p, is_dark).into_any_element(),
        ChartKind::Bar => render_vertical_bar_body(chart_id, chart, p, is_dark).into_any_element(),
        ChartKind::Line => render_line_body(chart_id, chart, p, is_dark).into_any_element(),
        ChartKind::Area => render_area_body(chart_id, chart, p, is_dark).into_any_element(),
        ChartKind::Pie | ChartKind::Donut => {
            render_pie_body(chart_id, chart, p, is_dark).into_any_element()
        }
    };

    card.child(body)
}

/// Horizontal comparison bar rows matching the crisp T3 Code dashboard aesthetic:
/// colored dot + label on left, proportional rounded bar with optional inline pill badge,
/// and right-aligned monospace value.
fn render_hbar_body(chart: &ChartSpec, p: Palette, is_dark: bool) -> impl IntoElement {
    let max_val = chart
        .items
        .iter()
        .map(|d| d.value.abs())
        .fold(0.0_f64, f64::max)
        .max(1e-9);
    let badge_fg: Hsla = if is_dark {
        rgb(0x0b1020).into()
    } else {
        rgb(0xffffff).into()
    };

    v_flex()
        .w_full()
        .gap_2()
        .children(chart.items.iter().enumerate().map(|(i, item)| {
            let color = resolve_color(item.color.as_deref(), i, p, is_dark);
            let frac = (item.value.max(0.0) / max_val).clamp(0.04, 1.0) as f32;
            let val_text = item
                .display
                .clone()
                .unwrap_or_else(|| format_number(item.value, chart.unit.as_deref()));

            h_flex()
                .w_full()
                .items_center()
                .gap_2p5()
                // Dot + label
                .child(
                    h_flex()
                        .w(px(96.0))
                        .flex_shrink_0()
                        .items_center()
                        .gap_1p5()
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
                        .child(
                            h_flex()
                                .h(px(18.0))
                                .w(gpui_kit::relative(frac))
                                .min_w(px(if item.badge.is_some() { 34.0 } else { 8.0 }))
                                .px_1p5()
                                .items_center()
                                .rounded(px(5.0))
                                .bg(color)
                                .when_some(item.badge.clone(), |bar, badge| {
                                    bar.child(
                                        div()
                                            .text_size(px(10.0))
                                            .font_weight(gpui_kit::FontWeight::BOLD)
                                            .font_family("Menlo")
                                            .text_color(badge_fg)
                                            .truncate()
                                            .child(badge),
                                    )
                                }),
                        ),
                )
                // Right-aligned value
                .child(
                    div()
                        .w(px(64.0))
                        .flex_shrink_0()
                        .text_right()
                        .text_xs()
                        .font_family("Menlo")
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
            .y_tick_format(move |v| format_number(v, unit.as_deref())),
    )
}

fn render_pie_body(
    chart_id: usize,
    chart: &ChartSpec,
    p: Palette,
    is_dark: bool,
) -> impl IntoElement {
    let rows = to_plot_rows(chart, p, is_dark);
    let total: f64 = rows
        .iter()
        .map(|r| r.value.max(0.0))
        .sum::<f64>()
        .max(1e-9);
    let is_donut = chart.kind == ChartKind::Donut;
    let legend_rows = rows.clone();

    let mut pie = PieChart::new(rows)
        .id(("visual-pie", chart_id))
        .appear(false)
        .value(|d: &PlotRow| d.value.max(0.0) as f32)
        .color(|d: &PlotRow| d.color)
        .pad_angle(0.02)
        .tooltip_name(|d: &PlotRow| d.label.clone())
        .tooltip_value(|d: &PlotRow, _, pct| format!("{} ({:.0}%)", d.display, pct * 100.0).into());
    if is_donut {
        pie = pie.inner_radius_ratio(0.56);
    }

    h_flex()
        .w_full()
        .gap_3()
        .items_center()
        .flex_wrap()
        .child(div().size(px(156.0)).flex_shrink_0().child(pie))
        .child(
            v_flex()
                .flex_1()
                .min_w(px(140.0))
                .gap_1p5()
                .children(legend_rows.into_iter().map(|row| {
                    let pct = (row.value.max(0.0) / total * 100.0).round() as u64;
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
                                .font_family("Menlo")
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
    copy_json: Option<String>,
    p: Palette,
    is_dark: bool,
) -> Div {
    let card_bg = if is_dark { p.panel } else { p.bg };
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
                                        .when_some(copy_json, |row, json| {
                                            row.child(copy_data_button(table_id, json))
                                        }),
                                ),
                        )
                        .when_some(table.subtitle.clone(), |col, sub| {
                            col.child(div().text_size(px(11.0)).text_color(p.muted).child(sub))
                        }),
                )
            },
        )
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
                        .min_w_0()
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
                        .when(!is_last, |r| r.border_b_1().border_color(p.line.opacity(0.6)))
                        .children((0..col_count).map(|ci| {
                            let right = col_right_aligned.get(&ci).copied().unwrap_or(false);
                            let cell = row.get(ci);
                            let mut box_ = v_flex()
                                .flex_1()
                                .min_w_0()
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
                                                .font_family("Menlo")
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
                                            .when(c.mono, |d| d.font_family("Menlo"))
                                            .text_color(text_col)
                                            .child(text.clone()),
                                    );
                                }
                                if let Some(detail) = &c.detail {
                                    box_ = box_.child(
                                        div()
                                            .text_size(px(10.5))
                                            .font_family("Menlo")
                                            .text_color(p.muted)
                                            .child(detail.clone()),
                                    );
                                }
                            }
                            box_
                        }))
                })),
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
}
