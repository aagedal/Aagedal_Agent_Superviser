//! Native GPUI weather card automatically rendered beneath assistant replies whenever the
//! `get_weather` tool runs in that turn (live and on reopened historical chats).

use std::f32::consts::TAU;

use chrono::{Datelike, NaiveDate, Weekday};
use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    App, Bounds, Div, Hsla, ParentElement, PathBuilder, Pixels, Styled, Window, canvas, div, hsla,
    point, px,
};

use super::types::ChatBlock;
use crate::theme::Palette;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum WeatherKind {
    Clear,
    PartlyCloudy,
    Cloudy,
    Fog,
    Drizzle,
    Rain,
    Snow,
    Thunderstorm,
}

#[derive(Debug, Clone, PartialEq)]
pub(super) struct ForecastDay {
    pub(super) iso_date: String,
    pub(super) condition: String,
    pub(super) kind: WeatherKind,
    pub(super) low: f64,
    pub(super) high: f64,
    pub(super) precip_chance: Option<u8>,
    pub(super) precip_mm: Option<f64>,
}

#[derive(Debug, Clone, PartialEq)]
pub(super) struct WeatherCardData {
    pub(super) place: String,
    pub(super) timezone: Option<String>,
    pub(super) unit: String,
    pub(super) observed_time: Option<String>,
    pub(super) is_night: bool,
    pub(super) condition: String,
    pub(super) kind: WeatherKind,
    pub(super) temp: f64,
    pub(super) feels_like: Option<f64>,
    pub(super) humidity_pct: Option<u8>,
    pub(super) wind: Option<String>,
    pub(super) precip_mm: Option<f64>,
    pub(super) forecast: Vec<ForecastDay>,
}

/// Classifies an Open-Meteo / WMO plain-English weather description into a visual icon family.
pub(super) fn classify_weather_kind(cond: &str) -> WeatherKind {
    let lower = cond.trim().to_ascii_lowercase();
    if lower.contains("thunder") || lower.contains("storm") {
        WeatherKind::Thunderstorm
    } else if lower.contains("snow") || lower.contains("sleet") || lower.contains("hail") {
        WeatherKind::Snow
    } else if lower.contains("drizzle") {
        WeatherKind::Drizzle
    } else if lower.contains("rain") || lower.contains("shower") {
        WeatherKind::Rain
    } else if lower.contains("fog") || lower.contains("mist") || lower.contains("haze") {
        WeatherKind::Fog
    } else if lower.contains("partly") || lower.contains("mainly clear") {
        WeatherKind::PartlyCloudy
    } else if lower.contains("overcast") || lower.contains("cloud") {
        WeatherKind::Cloudy
    } else {
        WeatherKind::Clear
    }
}

fn parse_temp_and_unit(s: &str) -> Option<(f64, String)> {
    let trimmed = s.trim();
    if let Some(num) = trimmed.strip_suffix("°C") {
        return num.trim().parse::<f64>().ok().map(|v| (v, "°C".into()));
    }
    if let Some(num) = trimmed.strip_suffix("°F") {
        return num.trim().parse::<f64>().ok().map(|v| (v, "°F".into()));
    }
    None
}

fn infer_is_night(iso_time: &str) -> bool {
    // Open-Meteo current time format: `YYYY-MM-DDTHH:MM`
    let Some((_, time_part)) = iso_time.split_once('T') else {
        return false;
    };
    let Some(hour_str) = time_part.split(':').next() else {
        return false;
    };
    let Ok(hour) = hour_str.trim().parse::<u32>() else {
        return false;
    };
    !(6..20).contains(&hour)
}

fn format_observed_clock(iso_time: &str) -> Option<String> {
    let (_, time_part) = iso_time.split_once('T')?;
    let trimmed = time_part.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

fn format_forecast_day_label(iso_date: &str, idx: usize) -> (String, String) {
    let parsed = NaiveDate::parse_from_str(iso_date.trim(), "%Y-%m-%d").ok();
    let short_date = parsed
        .map(|d| {
            let mon = match d.month() {
                1 => "Jan",
                2 => "Feb",
                3 => "Mar",
                4 => "Apr",
                5 => "May",
                6 => "Jun",
                7 => "Jul",
                8 => "Aug",
                9 => "Sep",
                10 => "Oct",
                11 => "Nov",
                12 => "Dec",
                _ => "",
            };
            format!("{mon} {}", d.day())
        })
        .unwrap_or_else(|| iso_date.trim().to_string());

    if idx == 0 {
        return ("Today".into(), short_date);
    }
    let weekday = parsed
        .map(|d| match d.weekday() {
            Weekday::Mon => "Mon",
            Weekday::Tue => "Tue",
            Weekday::Wed => "Wed",
            Weekday::Thu => "Thu",
            Weekday::Fri => "Fri",
            Weekday::Sat => "Sat",
            Weekday::Sun => "Sun",
        })
        .unwrap_or(iso_date.trim());
    (weekday.into(), short_date)
}

/// Parses the plain-text output produced by `feeds::format_weather_report` into structured card
/// data. Returns `None` if `raw` is not a recognized weather report.
pub(super) fn parse_weather_report(raw: &str) -> Option<WeatherCardData> {
    let mut lines = raw.lines().map(str::trim);
    let header = lines.find(|l| !l.is_empty())?;
    let after_prefix = header.strip_prefix("Weather for **")?;
    let (place, rest_header) = after_prefix.split_once("**")?;
    let place = place.trim().to_string();
    if place.is_empty() {
        return None;
    }

    let timezone = rest_header.find("timezone:").map(|idx| {
        let tail = &rest_header[idx + "timezone:".len()..];
        tail.split([',', ')']).next().unwrap_or("").trim().to_string()
    }).filter(|s| !s.is_empty());

    let mut observed_time: Option<String> = None;
    let mut is_night = false;
    let mut condition = String::new();
    let mut temp: Option<f64> = None;
    let mut unit = "°C".to_string();
    let mut feels_like: Option<f64> = None;
    let mut humidity_pct: Option<u8> = None;
    let mut wind: Option<String> = None;
    let mut precip_mm: Option<f64> = None;
    let mut forecast: Vec<ForecastDay> = Vec::new();
    let mut in_forecast = false;

    for line in lines {
        if line.is_empty() {
            continue;
        }
        if line.eq_ignore_ascii_case("Forecast:") {
            in_forecast = true;
            continue;
        }
        if !in_forecast && let Some(rest) = line.strip_prefix("Current (") {
            let Some((time_str, after_paren)) = rest.split_once("):") else {
                continue;
            };
            let time_str = time_str.trim();
            if !time_str.is_empty() {
                is_night = infer_is_night(time_str);
                observed_time = format_observed_clock(time_str);
            }
            let parts: Vec<&str> = after_paren.split(',').map(str::trim).collect();
            if let Some(first) = parts.first() {
                condition = (*first).to_string();
            }
            for part in parts.iter().skip(1) {
                if let Some(rem) = part.strip_prefix("humidity ") {
                    if let Ok(v) = rem.trim().trim_end_matches('%').trim().parse::<f64>() {
                        humidity_pct = Some(v.round().clamp(0.0, 100.0) as u8);
                    }
                } else if let Some(rem) = part.strip_prefix("wind ") {
                    let w = rem.trim();
                    if !w.is_empty() {
                        wind = Some(w.to_string());
                    }
                } else if let Some(rem) = part.strip_prefix("precipitation ") {
                    if let Ok(v) = rem.trim().trim_end_matches("mm").trim().parse::<f64>() {
                        precip_mm = Some(v);
                    }
                } else if temp.is_none() {
                    // Format: `-0.6°C (feels like -3.8°C)` or `-0.6°C`
                    let (t_part, feels_part) = match part.split_once("(feels like ") {
                        Some((a, b)) => (a.trim(), Some(b.trim_end_matches(')').trim())),
                        None => (*part, None),
                    };
                    if let Some((v, u)) = parse_temp_and_unit(t_part) {
                        temp = Some(v);
                        unit = u;
                    }
                    if let Some(fp) = feels_part
                        && let Some((fv, _)) = parse_temp_and_unit(fp)
                    {
                        feels_like = Some(fv);
                    }
                }
            }
            continue;
        }
        if in_forecast && let Some(item) = line.strip_prefix("- ") {
            let Some((date_str, body)) = item.split_once(':') else {
                continue;
            };
            let parts: Vec<&str> = body.split(',').map(str::trim).collect();
            let day_cond = parts.first().copied().unwrap_or("").to_string();
            let mut low: Option<f64> = None;
            let mut high: Option<f64> = None;
            let mut day_prob: Option<u8> = None;
            let mut day_mm: Option<f64> = None;

            for part in parts.iter().skip(1) {
                if let Some(rem) = part.strip_prefix("precip chance ") {
                    let (pct_part, mm_part) = match rem.split_once('(') {
                        Some((a, b)) => (a.trim(), Some(b.trim_end_matches(')').trim())),
                        None => (rem.trim(), None),
                    };
                    if let Ok(v) = pct_part.trim_end_matches('%').trim().parse::<f64>() {
                        day_prob = Some(v.round().clamp(0.0, 100.0) as u8);
                    }
                    if let Some(mm_str) = mm_part
                        && let Ok(v) = mm_str.trim_end_matches("mm").trim().parse::<f64>()
                    {
                        day_mm = Some(v);
                    }
                } else if low.is_none()
                    && let Some((lo_s, hi_s)) = part.split_once('–').or_else(|| part.split_once(" - "))
                    && let (Some((lo_v, u)), Some((hi_v, _))) =
                        (parse_temp_and_unit(lo_s), parse_temp_and_unit(hi_s))
                {
                    low = Some(lo_v);
                    high = Some(hi_v);
                    if temp.is_none() {
                        unit = u;
                    }
                }
            }
            if let (Some(lo), Some(hi)) = (low, high) {
                forecast.push(ForecastDay {
                    iso_date: date_str.trim().to_string(),
                    kind: classify_weather_kind(&day_cond),
                    condition: day_cond,
                    low: lo,
                    high: hi,
                    precip_chance: day_prob,
                    precip_mm: day_mm,
                });
            }
        }
    }

    let temp = temp?;
    if condition.is_empty() {
        condition = "Weather".into();
    }
    let kind = classify_weather_kind(&condition);

    Some(WeatherCardData {
        place,
        timezone,
        unit,
        observed_time,
        is_night,
        condition,
        kind,
        temp,
        feels_like,
        humidity_pct,
        wind,
        precip_mm,
        forecast,
    })
}

/// Scans backward from `assistant_block_idx` within the same user turn for any completed
/// `get_weather` tool calls, returning parsed weather cards in call order (deduplicated by place).
pub(super) fn collect_turn_weather_cards(
    blocks: &[ChatBlock],
    assistant_block_idx: usize,
) -> Vec<WeatherCardData> {
    if assistant_block_idx >= blocks.len() {
        return Vec::new();
    }
    let mut found: Vec<WeatherCardData> = Vec::new();
    let mut start = assistant_block_idx;
    while start > 0 {
        start -= 1;
        match &blocks[start] {
            ChatBlock::User { .. } => break,
            // Stop at an earlier substantive assistant reply in the same turn so cards attach
            // directly to the reply that follows the tool call, not duplicated on later replies.
            ChatBlock::Assistant { text, .. } if !text.trim().is_empty() => break,
            _ => {}
        }
    }
    for block in &blocks[start..assistant_block_idx] {
        let ChatBlock::ToolCall(tc) = block else {
            continue;
        };
        if matches!(
            tc.status.as_str(),
            "failed" | "declined" | "blocked" | "blocked by guard" | "running…" | "waiting for you"
        ) {
            continue;
        }
        let is_weather_tool = tc.raw["name"].as_str() == Some("get_weather")
            || tc.raw["title"].as_str() == Some("get_weather")
            || tc
                .output
                .as_deref()
                .is_some_and(|o| o.trim_start().starts_with("Weather for **"));
        if !is_weather_tool {
            continue;
        }
        if let Some(output) = tc.output.as_deref()
            && let Some(card) = parse_weather_report(output)
        {
            if let Some(existing) = found
                .iter_mut()
                .find(|c| c.place.eq_ignore_ascii_case(&card.place))
            {
                *existing = card;
            } else {
                found.push(card);
            }
        }
    }
    found
}

fn fill_circle(cx: f32, cy: f32, r: f32, color: Hsla, window: &mut Window) {
    if r <= 0.25 {
        return;
    }
    let steps = 28usize;
    let mut b = PathBuilder::fill();
    for i in 0..steps {
        let a = (i as f32 / steps as f32) * TAU;
        let pt = point(px(cx + a.cos() * r), px(cy + a.sin() * r));
        if i == 0 {
            b.move_to(pt);
        } else {
            b.line_to(pt);
        }
    }
    b.close();
    if let Ok(path) = b.build() {
        window.paint_path(path, color);
    }
}

fn fill_capsule(
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
    half_width: f32,
    color: Hsla,
    window: &mut Window,
) {
    let dx = x1 - x0;
    let dy = y1 - y0;
    let len = (dx * dx + dy * dy).sqrt();
    if len <= 0.1 {
        fill_circle(x0, y0, half_width, color, window);
        return;
    }
    let nx = -dy / len * half_width;
    let ny = dx / len * half_width;
    let mut b = PathBuilder::fill();
    b.move_to(point(px(x0 + nx), px(y0 + ny)));
    b.line_to(point(px(x1 + nx), px(y1 + ny)));
    b.line_to(point(px(x1 - nx), px(y1 - ny)));
    b.line_to(point(px(x0 - nx), px(y0 - ny)));
    b.close();
    if let Ok(path) = b.build() {
        window.paint_path(path, color);
    }
    fill_circle(x0, y0, half_width, color, window);
    fill_circle(x1, y1, half_width, color, window);
}

fn fill_cloud(
    origin_x: f32,
    origin_y: f32,
    width: f32,
    height: f32,
    color: Hsla,
    window: &mut Window,
) {
    // Smooth multi-lobe cloud silhouette built from overlapping circles + flat rounded base.
    let base_y = origin_y + height * 0.72;
    let r_left = height * 0.28;
    let r_mid = height * 0.40;
    let r_right = height * 0.30;
    let lx = origin_x + width * 0.26;
    let mx = origin_x + width * 0.50;
    let rx = origin_x + width * 0.74;

    fill_circle(lx, base_y - r_left * 0.62, r_left, color, window);
    fill_circle(mx, base_y - r_mid * 0.82, r_mid, color, window);
    fill_circle(rx, base_y - r_right * 0.55, r_right, color, window);

    // Connect lobes along a flat soft bottom edge.
    let mut b = PathBuilder::fill();
    let bot = base_y + height * 0.08;
    let top = base_y - height * 0.26;
    b.move_to(point(px(lx), px(top)));
    b.line_to(point(px(rx), px(top)));
    b.line_to(point(px(rx), px(bot)));
    b.line_to(point(px(lx), px(bot)));
    b.close();
    if let Ok(path) = b.build() {
        window.paint_path(path, color);
    }
    fill_circle(lx, (top + bot) * 0.5, (bot - top) * 0.5, color, window);
    fill_circle(rx, (top + bot) * 0.5, (bot - top) * 0.5, color, window);
}

fn paint_sun(cx: f32, cy: f32, r: f32, with_rays: bool, window: &mut Window) {
    let glow = hsla(0.11, 0.95, 0.60, 0.24);
    let core = hsla(0.11, 0.95, 0.58, 1.0);
    let ray_col = hsla(0.11, 0.95, 0.62, 0.88);
    fill_circle(cx, cy, r * 1.38, glow, window);
    if with_rays {
        let ray_inner = r * 1.24;
        let ray_outer = r * 1.68;
        let ray_w = (r * 0.12).max(0.9);
        for i in 0..8 {
            let a = (i as f32 / 8.0) * TAU;
            fill_capsule(
                cx + a.cos() * ray_inner,
                cy + a.sin() * ray_inner,
                cx + a.cos() * ray_outer,
                cy + a.sin() * ray_outer,
                ray_w,
                ray_col,
                window,
            );
        }
    }
    fill_circle(cx, cy, r, core, window);
}

fn paint_moon(cx: f32, cy: f32, r: f32, bg_cut: Hsla, window: &mut Window) {
    let glow = hsla(0.62, 0.75, 0.74, 0.22);
    let moon = hsla(0.14, 0.55, 0.86, 1.0);
    fill_circle(cx, cy, r * 1.35, glow, window);
    fill_circle(cx, cy, r, moon, window);
    fill_circle(cx + r * 0.38, cy - r * 0.24, r * 0.84, bg_cut, window);
}

fn paint_weather_illustration(
    kind: WeatherKind,
    is_night: bool,
    is_dark: bool,
    card_bg: Hsla,
    bounds: Bounds<Pixels>,
    window: &mut Window,
) {
    let ox = bounds.origin.x.as_f32();
    let oy = bounds.origin.y.as_f32();
    let w = bounds.size.width.as_f32();
    let h = bounds.size.height.as_f32();

    let cloud_front = if is_dark {
        hsla(0.58, 0.18, 0.88, 0.96)
    } else {
        hsla(0.58, 0.22, 0.98, 0.98)
    };
    let cloud_back = if is_dark {
        hsla(0.59, 0.18, 0.68, 0.72)
    } else {
        hsla(0.59, 0.24, 0.76, 0.82)
    };
    let cloud_storm = if is_dark {
        hsla(0.62, 0.18, 0.54, 0.94)
    } else {
        hsla(0.62, 0.20, 0.48, 0.92)
    };
    let rain_col = if is_dark {
        hsla(0.56, 0.88, 0.66, 0.92)
    } else {
        hsla(0.57, 0.82, 0.48, 0.92)
    };
    let snow_col = if is_dark {
        hsla(0.56, 0.70, 0.92, 0.96)
    } else {
        hsla(0.57, 0.70, 0.58, 0.95)
    };

    match kind {
        WeatherKind::Clear => {
            if is_night {
                paint_moon(ox + w * 0.50, oy + h * 0.50, h * 0.30, card_bg, window);
            } else {
                paint_sun(ox + w * 0.50, oy + h * 0.50, h * 0.25, true, window);
            }
        }
        WeatherKind::PartlyCloudy => {
            if is_night {
                paint_moon(ox + w * 0.34, oy + h * 0.35, h * 0.23, card_bg, window);
            } else {
                paint_sun(ox + w * 0.34, oy + h * 0.36, h * 0.20, true, window);
            }
            fill_cloud(ox + w * 0.16, oy + h * 0.24, w * 0.74, h * 0.66, cloud_front, window);
        }
        WeatherKind::Cloudy => {
            fill_cloud(ox + w * 0.24, oy + h * 0.12, w * 0.66, h * 0.58, cloud_back, window);
            fill_cloud(ox + w * 0.08, oy + h * 0.26, w * 0.78, h * 0.66, cloud_front, window);
        }
        WeatherKind::Fog => {
            fill_cloud(ox + w * 0.12, oy + h * 0.06, w * 0.76, h * 0.56, cloud_back, window);
            let bar_h = (h * 0.045).max(1.2);
            let fog_col = cloud_front.opacity(0.72);
            fill_capsule(ox + w * 0.16, oy + h * 0.68, ox + w * 0.84, oy + h * 0.68, bar_h, fog_col, window);
            fill_capsule(ox + w * 0.24, oy + h * 0.82, ox + w * 0.76, oy + h * 0.82, bar_h, fog_col.opacity(0.75), window);
        }
        WeatherKind::Drizzle | WeatherKind::Rain => {
            fill_cloud(ox + w * 0.12, oy + h * 0.04, w * 0.76, h * 0.58, cloud_front, window);
            let drop_r = (h * 0.036).max(1.0);
            let drop_len = if kind == WeatherKind::Rain { h * 0.20 } else { h * 0.12 };
            let xs = if kind == WeatherKind::Rain {
                [0.30, 0.48, 0.66]
            } else {
                [0.36, 0.52, 0.68]
            };
            for (i, xf) in xs.iter().enumerate() {
                let y0 = oy + h * (0.64 + if i == 1 { 0.06 } else { 0.0 });
                let x0 = ox + w * *xf;
                fill_capsule(x0, y0, x0 - w * 0.05, y0 + drop_len, drop_r, rain_col, window);
            }
        }
        WeatherKind::Snow => {
            fill_cloud(ox + w * 0.12, oy + h * 0.04, w * 0.76, h * 0.58, cloud_front, window);
            let flake_r = (h * 0.055).max(1.4);
            for (xf, yf) in [(0.30, 0.72), (0.50, 0.82), (0.70, 0.72), (0.40, 0.88), (0.62, 0.88)] {
                fill_circle(ox + w * xf, oy + h * yf, flake_r, snow_col, window);
            }
        }
        WeatherKind::Thunderstorm => {
            fill_cloud(ox + w * 0.10, oy + h * 0.04, w * 0.80, h * 0.58, cloud_storm, window);
            // Crisp lightning bolt below cloud
            let bolt_col = hsla(0.12, 0.96, 0.58, 1.0);
            let mut b = PathBuilder::fill();
            b.move_to(point(px(ox + w * 0.52), px(oy + h * 0.52)));
            b.line_to(point(px(ox + w * 0.40), px(oy + h * 0.74)));
            b.line_to(point(px(ox + w * 0.51), px(oy + h * 0.74)));
            b.line_to(point(px(ox + w * 0.44), px(oy + h * 0.94)));
            b.line_to(point(px(ox + w * 0.62), px(oy + h * 0.68)));
            b.line_to(point(px(ox + w * 0.51), px(oy + h * 0.68)));
            b.close();
            if let Ok(path) = b.build() {
                window.paint_path(path, bolt_col);
            }
        }
    }
}

fn render_weather_icon(
    kind: WeatherKind,
    is_night: bool,
    is_dark: bool,
    card_bg: Hsla,
    width: f32,
    height: f32,
) -> Div {
    div()
        .w(px(width))
        .h(px(height))
        .flex_shrink_0()
        .child(
            canvas(
                move |bounds: Bounds<Pixels>, _window: &mut Window, _cx: &mut App| bounds,
                move |_bounds, bounds, window: &mut Window, _cx: &mut App| {
                    paint_weather_illustration(kind, is_night, is_dark, card_bg, bounds, window);
                },
            )
            .size_full(),
        )
}

fn weather_card_palette(kind: WeatherKind, is_night: bool, is_dark: bool) -> (Hsla, Hsla, Hsla) {
    // Returns (card_bg, card_border, accent_tint)
    if is_dark {
        match (kind, is_night) {
            (WeatherKind::Clear, false) => (
                hsla(0.09, 0.24, 0.14, 1.0),
                hsla(0.11, 0.55, 0.48, 0.35),
                hsla(0.11, 0.92, 0.62, 1.0),
            ),
            (WeatherKind::Clear, true) => (
                hsla(0.64, 0.28, 0.13, 1.0),
                hsla(0.63, 0.50, 0.55, 0.32),
                hsla(0.60, 0.78, 0.74, 1.0),
            ),
            (WeatherKind::PartlyCloudy, _) => (
                hsla(0.58, 0.22, 0.14, 1.0),
                hsla(0.57, 0.42, 0.52, 0.32),
                hsla(0.56, 0.78, 0.68, 1.0),
            ),
            (WeatherKind::Drizzle | WeatherKind::Rain, _) => (
                hsla(0.59, 0.28, 0.13, 1.0),
                hsla(0.57, 0.58, 0.52, 0.36),
                hsla(0.56, 0.88, 0.66, 1.0),
            ),
            (WeatherKind::Snow, _) => (
                hsla(0.56, 0.22, 0.15, 1.0),
                hsla(0.55, 0.48, 0.68, 0.34),
                hsla(0.55, 0.75, 0.80, 1.0),
            ),
            (WeatherKind::Thunderstorm, _) => (
                hsla(0.68, 0.24, 0.13, 1.0),
                hsla(0.12, 0.65, 0.52, 0.34),
                hsla(0.12, 0.92, 0.62, 1.0),
            ),
            (WeatherKind::Cloudy | WeatherKind::Fog, _) => (
                hsla(0.60, 0.12, 0.14, 1.0),
                hsla(0.60, 0.16, 0.48, 0.30),
                hsla(0.58, 0.35, 0.74, 1.0),
            ),
        }
    } else {
        match (kind, is_night) {
            (WeatherKind::Clear, false) => (
                hsla(0.11, 0.55, 0.96, 1.0),
                hsla(0.10, 0.55, 0.72, 0.55),
                hsla(0.08, 0.82, 0.44, 1.0),
            ),
            (WeatherKind::Clear, true) => (
                hsla(0.63, 0.36, 0.95, 1.0),
                hsla(0.63, 0.40, 0.74, 0.55),
                hsla(0.63, 0.58, 0.44, 1.0),
            ),
            (WeatherKind::PartlyCloudy, _) => (
                hsla(0.57, 0.40, 0.96, 1.0),
                hsla(0.57, 0.38, 0.76, 0.55),
                hsla(0.57, 0.68, 0.42, 1.0),
            ),
            (WeatherKind::Drizzle | WeatherKind::Rain, _) => (
                hsla(0.58, 0.44, 0.95, 1.0),
                hsla(0.57, 0.48, 0.72, 0.58),
                hsla(0.58, 0.76, 0.40, 1.0),
            ),
            (WeatherKind::Snow, _) => (
                hsla(0.55, 0.45, 0.96, 1.0),
                hsla(0.55, 0.40, 0.76, 0.55),
                hsla(0.56, 0.68, 0.44, 1.0),
            ),
            (WeatherKind::Thunderstorm, _) => (
                hsla(0.68, 0.28, 0.95, 1.0),
                hsla(0.68, 0.32, 0.74, 0.55),
                hsla(0.10, 0.82, 0.42, 1.0),
            ),
            (WeatherKind::Cloudy | WeatherKind::Fog, _) => (
                hsla(0.60, 0.16, 0.95, 1.0),
                hsla(0.60, 0.18, 0.78, 0.55),
                hsla(0.60, 0.28, 0.42, 1.0),
            ),
        }
    }
}

fn temp_bar_color(mid_temp: f64, is_fahrenheit: bool, is_dark: bool) -> Hsla {
    let c = if is_fahrenheit {
        (mid_temp - 32.0) * 5.0 / 9.0
    } else {
        mid_temp
    };
    if c <= 0.0 {
        if is_dark {
            hsla(0.56, 0.85, 0.64, 0.92)
        } else {
            hsla(0.57, 0.82, 0.48, 0.90)
        }
    } else if c <= 12.0 {
        if is_dark {
            hsla(0.50, 0.78, 0.58, 0.92)
        } else {
            hsla(0.51, 0.72, 0.42, 0.90)
        }
    } else if c <= 23.0 {
        if is_dark {
            hsla(0.12, 0.90, 0.58, 0.92)
        } else {
            hsla(0.10, 0.88, 0.46, 0.90)
        }
    } else if is_dark {
        hsla(0.04, 0.88, 0.60, 0.92)
    } else {
        hsla(0.03, 0.84, 0.48, 0.90)
    }
}

/// Renders a polished native GPUI weather card with custom vector sky/cloud graphics,
/// large temperature typography, current metrics, and a multi-day temperature-range forecast.
pub(super) fn render_weather_card(
    card: &WeatherCardData,
    p: Palette,
    is_dark: bool,
) -> Div {
    let (card_bg, card_border, accent) = weather_card_palette(card.kind, card.is_night, is_dark);
    let is_f = card.unit.contains('F');
    let temp_main = format!("{:.1}°", card.temp);
    let unit_letter = if is_f { "F" } else { "C" };

    let mut meta_pills: Vec<(String, String)> = Vec::new();
    if let Some(feels) = card.feels_like {
        meta_pills.push(("Feels like".into(), format!("{feels:.1}{}", card.unit)));
    }
    if let Some(hum) = card.humidity_pct {
        meta_pills.push(("Humidity".into(), format!("{hum}%")));
    }
    if let Some(wind) = &card.wind {
        meta_pills.push(("Wind".into(), wind.clone()));
    }
    if let Some(mm) = card.precip_mm
        && mm > 0.0
    {
        meta_pills.push(("Precip".into(), format!("{mm:.1} mm")));
    }

    let (week_min, week_max) = card.forecast.iter().fold(
        (f64::INFINITY, f64::NEG_INFINITY),
        |(lo, hi), d| (lo.min(d.low), hi.max(d.high)),
    );
    let temp_span = (week_max - week_min).max(1.0);

    v_flex()
        .w_full()
        .max_w(px(540.0))
        .p_3p5()
        .gap_3()
        .rounded(crate::design::radius::LG)
        .bg(card_bg)
        .border_1()
        .border_color(card_border)
        // Hero row: vector sky illustration + big temp + location & condition
        .child(
            h_flex()
                .w_full()
                .items_center()
                .justify_between()
                .gap_3()
                .child(
                    h_flex()
                        .items_center()
                        .gap_3()
                        .child(render_weather_icon(
                            card.kind,
                            card.is_night,
                            is_dark,
                            card_bg,
                            72.0,
                            56.0,
                        ))
                        .child(
                            h_flex()
                                .items_start()
                                .gap(px(2.0))
                                .child(
                                    div()
                                        .text_size(px(36.0))
                                        .line_height(px(38.0))
                                        .font_weight(gpui_kit::FontWeight::BOLD)
                                        .text_color(p.text)
                                        .child(temp_main),
                                )
                                .child(
                                    div()
                                        .pt(px(5.0))
                                        .text_size(px(14.0))
                                        .font_weight(gpui_kit::FontWeight::MEDIUM)
                                        .text_color(p.muted)
                                        .child(unit_letter),
                                ),
                        ),
                )
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .items_end()
                        .gap(px(2.0))
                        .child(
                            div()
                                .max_w_full()
                                .truncate()
                                .text_sm()
                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                .text_color(p.text)
                                .child(card.place.clone()),
                        )
                        .child(
                            div()
                                .text_xs()
                                .font_weight(gpui_kit::FontWeight::MEDIUM)
                                .text_color(accent)
                                .child(card.condition.clone()),
                        )
                        .when_some(card.observed_time.clone(), |col, clock| {
                            let label = match &card.timezone {
                                Some(tz) => format!("{clock} · {tz}"),
                                None => clock,
                            };
                            col.child(
                                div()
                                    .text_size(px(10.5))
                                    .text_color(p.muted.opacity(0.85))
                                    .child(label),
                            )
                        }),
                ),
        )
        // Secondary current metrics strip
        .when(!meta_pills.is_empty(), |col| {
            col.child(
                h_flex()
                    .w_full()
                    .flex_wrap()
                    .gap_2()
                    .children(meta_pills.into_iter().map(|(label, value)| {
                        h_flex()
                            .px_2()
                            .py_1()
                            .gap_1p5()
                            .items_center()
                            .rounded(crate::design::radius::SM)
                            .bg(if is_dark {
                                hsla(0.0, 0.0, 1.0, 0.05)
                            } else {
                                hsla(0.0, 0.0, 0.0, 0.04)
                            })
                            .child(
                                div()
                                    .text_size(px(10.5))
                                    .text_color(p.muted)
                                    .child(label),
                            )
                            .child(
                                div()
                                    .text_size(px(11.0))
                                    .font_family(crate::design::font::MONO)
                                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                                    .text_color(p.text)
                                    .child(value),
                            )
                    })),
            )
        })
        // Multi-day forecast rows with Apple Weather-style range bars
        .when(!card.forecast.is_empty(), |col| {
            let track_w: f32 = 86.0;
            let bar_track_bg = if is_dark {
                hsla(0.0, 0.0, 1.0, 0.09)
            } else {
                hsla(0.0, 0.0, 0.0, 0.08)
            };
            let rain_badge_col = if is_dark {
                hsla(0.56, 0.88, 0.68, 1.0)
            } else {
                hsla(0.58, 0.78, 0.42, 1.0)
            };
            col.child(
                v_flex()
                    .w_full()
                    .pt_2()
                    .gap_1p5()
                    .border_t_1()
                    .border_color(card_border.opacity(0.65))
                    .children(card.forecast.iter().enumerate().map(|(idx, day)| {
                        let (day_name, date_short) = format_forecast_day_label(&day.iso_date, idx);
                        let left_frac = ((day.low - week_min) / temp_span).clamp(0.0, 1.0) as f32;
                        let right_frac = ((day.high - week_min) / temp_span).clamp(0.0, 1.0) as f32;
                        let fill_left = (left_frac * track_w).min(track_w - 6.0);
                        let fill_w = ((right_frac - left_frac) * track_w).max(6.0);
                        let bar_col = temp_bar_color((day.low + day.high) * 0.5, is_f, is_dark);
                        let precip_label = match (day.precip_chance, day.precip_mm) {
                            (Some(pct), Some(mm)) if pct >= 20 && mm >= 0.2 => {
                                Some(format!("{pct}% · {mm:.0}mm"))
                            }
                            (Some(pct), _) if pct >= 20 => Some(format!("{pct}%")),
                            (_, Some(mm)) if mm >= 0.2 => Some(format!("{mm:.1}mm")),
                            _ => None,
                        };

                        h_flex()
                            .w_full()
                            .items_center()
                            .gap_2()
                            // Day + short date
                            .child(
                                h_flex()
                                    .w(px(94.0))
                                    .flex_shrink_0()
                                    .items_baseline()
                                    .gap_1p5()
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_weight(if idx == 0 {
                                                gpui_kit::FontWeight::SEMIBOLD
                                            } else {
                                                gpui_kit::FontWeight::MEDIUM
                                            })
                                            .text_color(p.text)
                                            .child(day_name),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(10.5))
                                            .text_color(p.muted.opacity(0.85))
                                            .child(date_short),
                                    ),
                            )
                            // Mini vector weather icon
                            .child(render_weather_icon(
                                day.kind, false, is_dark, card_bg, 24.0, 20.0,
                            ))
                            // Condition + precip badge
                            .child(
                                h_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .items_center()
                                    .gap_1p5()
                                    .child(
                                        div()
                                            .truncate()
                                            .text_size(px(11.0))
                                            .text_color(p.muted)
                                            .child(day.condition.clone()),
                                    )
                                    .when_some(precip_label, |row, lbl| {
                                        row.child(
                                            div()
                                                .flex_shrink_0()
                                                .px_1()
                                                .rounded(px(4.0))
                                                .bg(rain_badge_col.opacity(0.14))
                                                .text_size(px(10.0))
                                                .font_family(crate::design::font::MONO)
                                                .text_color(rain_badge_col)
                                                .child(lbl),
                                        )
                                    }),
                            )
                            // Low temp + proportional range bar + High temp
                            .child(
                                h_flex()
                                    .flex_shrink_0()
                                    .items_center()
                                    .gap_1p5()
                                    .child(
                                        div()
                                            .w(px(34.0))
                                            .text_right()
                                            .text_size(px(11.0))
                                            .font_family(crate::design::font::MONO)
                                            .text_color(p.muted)
                                            .child(format!("{:.0}°", day.low)),
                                    )
                                    .child(
                                        div()
                                            .relative()
                                            .w(px(track_w))
                                            .h(px(5.0))
                                            .rounded_full()
                                            .bg(bar_track_bg)
                                            .child(
                                                div()
                                                    .absolute()
                                                    .top_0()
                                                    .bottom_0()
                                                    .left(px(fill_left))
                                                    .w(px(fill_w.min(track_w - fill_left)))
                                                    .rounded_full()
                                                    .bg(bar_col),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .w(px(34.0))
                                            .text_size(px(11.0))
                                            .font_family(crate::design::font::MONO)
                                            .font_weight(gpui_kit::FontWeight::MEDIUM)
                                            .text_color(p.text)
                                            .child(format!("{:.0}°", day.high)),
                                    ),
                            )
                    })),
            )
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_open_meteo_celsius_report_with_negative_temps_and_rain() {
        let sample = "\
Weather for **Oslo, Norway** (timezone: Europe/Oslo, source: Open-Meteo):

Current (2026-12-29T22:15): Partly cloudy, -0.6°C (feels like -3.8°C), humidity 82%, wind 10.2 km/h

Forecast:
- 2026-12-29: Overcast, -1.1°C – 4.6°C, precip chance 0%
- 2026-12-30: Slight rain, -3.1°C – 1.8°C, precip chance 96% (4.2 mm)
- 2026-12-31: Moderate rain, 1.7°C – 3.2°C, precip chance 90% (14.0 mm)
";
        let card = parse_weather_report(sample).expect("should parse weather report");
        assert_eq!(card.place, "Oslo, Norway");
        assert_eq!(card.timezone.as_deref(), Some("Europe/Oslo"));
        assert_eq!(card.unit, "°C");
        assert_eq!(card.observed_time.as_deref(), Some("22:15"));
        assert!(card.is_night);
        assert_eq!(card.kind, WeatherKind::PartlyCloudy);
        assert!((card.temp - (-0.6)).abs() < 1e-6);
        assert!((card.feels_like.unwrap() - (-3.8)).abs() < 1e-6);
        assert_eq!(card.humidity_pct, Some(82));
        assert_eq!(card.wind.as_deref(), Some("10.2 km/h"));
        assert_eq!(card.forecast.len(), 3);
        assert_eq!(card.forecast[0].kind, WeatherKind::Cloudy);
        assert_eq!(card.forecast[1].precip_chance, Some(96));
        assert!((card.forecast[1].precip_mm.unwrap() - 4.2).abs() < 1e-6);
        assert_eq!(card.forecast[2].kind, WeatherKind::Rain);
    }

    #[test]
    fn parses_fahrenheit_daytime_report_and_ignores_unrelated_output() {
        let sample = "\
Weather for **New York, United States** (timezone: America/New_York, source: Open-Meteo):

Current (2026-07-14T13:00): Clear sky, 84.5°F (feels like 88.2°F), humidity 55%, wind 8.4 mph, precipitation 0.3 mm

Forecast:
- 2026-07-14: Thunderstorm, 71.0°F – 89.0°F, precip chance 80% (6.5 mm)
";
        let card = parse_weather_report(sample).expect("should parse Fahrenheit report");
        assert_eq!(card.unit, "°F");
        assert!(!card.is_night);
        assert_eq!(card.kind, WeatherKind::Clear);
        assert!((card.precip_mm.unwrap() - 0.3).abs() < 1e-6);
        assert_eq!(card.forecast[0].kind, WeatherKind::Thunderstorm);

        assert!(parse_weather_report("Latest headlines as of 2026-12-29").is_none());
    }
}
