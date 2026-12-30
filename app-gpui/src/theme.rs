//! Agent Superviser color tokens applied on top of GPUI Kit's theme.
//! Shared light/dark warm stone-and-paper neutral ramp with curated WCAG-AA accent presets
//! and optional JSON theme import/export.

use std::path::{Path, PathBuf};
use std::sync::{OnceLock, RwLock};

use gpui_kit::component::theme::{Theme, ThemeMode};
use gpui_kit::{App, Hsla, Window, hsla, rgb};
use serde::{Deserialize, Serialize};

/// Curated accent theme presets (every preset meets WCAG AA >= 4.5:1 contrast in light & dark).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThemePreset {
    #[default]
    Forest,
    Ocean,
    Amber,
    Violet,
    Rose,
    Mono,
}

impl ThemePreset {
    pub const ALL: &'static [Self] = &[
        Self::Forest,
        Self::Ocean,
        Self::Amber,
        Self::Violet,
        Self::Rose,
        Self::Mono,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Forest => "Forest",
            Self::Ocean => "Ocean",
            Self::Amber => "Amber",
            Self::Violet => "Violet",
            Self::Rose => "Rose",
            Self::Mono => "Mono",
        }
    }

    pub fn next(self) -> Self {
        let idx = Self::ALL.iter().position(|&p| p == self).unwrap_or(0);
        Self::ALL[(idx + 1) % Self::ALL.len()]
    }

    /// `(dark_accent, dark_accent_text, dark_bubble_bg, dark_bubble_border, light_accent, light_accent_text, light_bubble_bg, light_bubble_border)`
    pub fn colors(self) -> (u32, u32, u32, u32, u32, u32, u32, u32) {
        match self {
            Self::Forest => (
                0x46b376, 0x06150c, 0x1f2d25, 0x2d4336,
                0x1d7a46, 0xffffff, 0xf0f5f1, 0xd7e6dc,
            ),
            Self::Ocean => (
                0x56a3f5, 0x051324, 0x1a2634, 0x293d54,
                0x1d5bbf, 0xffffff, 0xedf4fc, 0xcfdfef,
            ),
            Self::Amber => (
                0xe0a83a, 0x1c1202, 0x2c2416, 0x453821,
                0x9a5c00, 0xffffff, 0xfbf5ea, 0xe8d9be,
            ),
            Self::Violet => (
                0xa58eff, 0x110829, 0x241f33, 0x393152,
                0x5b3cc4, 0xffffff, 0xf3f0fc, 0xdcd3f5,
            ),
            Self::Rose => (
                0xf2748b, 0x24060d, 0x301e23, 0x4a2c34,
                0xb42347, 0xffffff, 0xfcf0f3, 0xefd2da,
            ),
            Self::Mono => (
                0xd4d2cb, 0x141413, 0x242320, 0x383631,
                0x2c2b27, 0xffffff, 0xf0efe9, 0xdcdad2,
            ),
        }
    }
}

/// Curated monospace font choices for code, diffs, terminal, and numeric readouts.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MonoFont {
    #[default]
    System,
    JetBrainsMono,
    Menlo,
    FiraCode,
    Monaco,
}

impl MonoFont {
    pub const ALL: &'static [Self] = &[
        Self::System,
        Self::JetBrainsMono,
        Self::Menlo,
        Self::FiraCode,
        Self::Monaco,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::System => {
                #[cfg(target_os = "macos")]
                {
                    "SF Mono"
                }
                #[cfg(target_os = "windows")]
                {
                    "Consolas"
                }
                #[cfg(not(any(target_os = "macos", target_os = "windows")))]
                {
                    "System Mono"
                }
            }
            Self::JetBrainsMono => "JetBrains Mono",
            Self::Menlo => "Menlo",
            Self::FiraCode => "Fira Code",
            Self::Monaco => "Monaco",
        }
    }

    pub fn family(self) -> &'static str {
        match self {
            Self::System => crate::design::font::MONO,
            Self::JetBrainsMono => "JetBrains Mono",
            Self::Menlo => "Menlo",
            Self::FiraCode => "Fira Code",
            Self::Monaco => "Monaco",
        }
    }

    pub fn next(self) -> Self {
        let idx = Self::ALL.iter().position(|&f| f == self).unwrap_or(0);
        Self::ALL[(idx + 1) % Self::ALL.len()]
    }
}

/// Light or dark appearance: follow the system (default) or pin one.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ColorScheme {
    #[default]
    System,
    Light,
    Dark,
}

impl ColorScheme {
    pub const ALL: [Self; 3] = [Self::System, Self::Light, Self::Dark];

    pub fn label(self) -> &'static str {
        match self {
            Self::System => "System",
            Self::Light => "Light",
            Self::Dark => "Dark",
        }
    }

    pub fn icon(self) -> gpui_kit::assets::IconName {
        match self {
            Self::System => gpui_kit::assets::IconName::Monitor,
            Self::Light => gpui_kit::assets::IconName::Sun,
            Self::Dark => gpui_kit::assets::IconName::Moon,
        }
    }
}

/// Thread row layout density in the chat sidebar.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SidebarDensity {
    /// Single-line minimal thread rows.
    Compact,
    /// T3 Code–style contextual cards with project, status, and metadata row (default).
    #[default]
    Comfortable,
}

impl SidebarDensity {
    pub fn label(self) -> &'static str {
        match self {
            Self::Compact => "Compact",
            Self::Comfortable => "Comfortable",
        }
    }

    pub fn toggle(self) -> Self {
        match self {
            Self::Compact => Self::Comfortable,
            Self::Comfortable => Self::Compact,
        }
    }
}

fn default_true() -> bool {
    true
}

/// Customizable sidebar thread-row elements (inspired by T3 Code's row customization).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SidebarRowOptions {
    /// Show relative timestamps / elapsed runtime on the right side of each row.
    #[serde(default = "default_true")]
    pub show_time: bool,
    /// Show Git worktree branch badge on rows bound to a worktree.
    #[serde(default = "default_true")]
    pub show_worktree: bool,
    /// Show watched GitHub PR status pill on rows watching a PR.
    #[serde(default = "default_true")]
    pub show_pr: bool,
    /// Show model / message-count subtitle in Comfortable mode (or compact tag in Compact mode).
    #[serde(default = "default_true")]
    pub show_model: bool,
    /// Show sandbox isolation shield icon on rows.
    #[serde(default)]
    pub show_isolation: bool,
}

impl Default for SidebarRowOptions {
    fn default() -> Self {
        Self {
            show_time: true,
            show_worktree: true,
            show_pr: true,
            show_model: true,
            show_isolation: false,
        }
    }
}

/// Persisted theme configuration (stored in `<data_dir>/theme.json`), shareable as JSON.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ThemeConfig {
    pub preset: ThemePreset,
    /// Light, dark, or follow the system.
    #[serde(default)]
    pub color_scheme: ColorScheme,
    /// Optional custom hex accent override for dark mode (e.g. `"#46b376"`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub accent_dark: Option<String>,
    /// Optional custom hex accent override for light mode (e.g. `"#1d7a46"`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub accent_light: Option<String>,
    /// Preferred monospace font family across code blocks, diffs, and terminal.
    #[serde(default)]
    pub mono_font: MonoFont,
    /// Sidebar thread list density (`Compact` single-line vs `Comfortable` multi-line).
    #[serde(default)]
    pub sidebar_density: SidebarDensity,
    /// Fine-grained sidebar row element toggles.
    #[serde(default)]
    pub sidebar_rows: SidebarRowOptions,
}

impl ThemeConfig {
    pub fn to_shareable_json(&self) -> String {
        serde_json::to_string_pretty(&serde_json::json!({
            "schema": "agent-superviser/theme/v1",
            "preset": self.preset,
            "accent_dark": self.accent_dark,
            "accent_light": self.accent_light,
            "mono_font": self.mono_font,
            "sidebar_density": self.sidebar_density,
            "sidebar_rows": self.sidebar_rows,
        }))
        .unwrap_or_else(|_| "{}".to_string())
    }

    pub fn from_shareable_json(raw: &str) -> anyhow::Result<Self> {
        let mut parsed: Self = serde_json::from_str(raw.trim())
            .map_err(|e| anyhow::anyhow!("Invalid theme JSON: {e}"))?;
        if let Some(ref hex) = parsed.accent_dark
            && parse_hex_rgb(hex).is_none()
        {
            anyhow::bail!("Invalid dark accent hex color `{hex}` (expected #RRGGBB)");
        }
        if let Some(ref hex) = parsed.accent_light
            && parse_hex_rgb(hex).is_none()
        {
            anyhow::bail!("Invalid light accent hex color `{hex}` (expected #RRGGBB)");
        }
        parsed.accent_dark = parsed.accent_dark.map(|s| s.trim().to_string());
        parsed.accent_light = parsed.accent_light.map(|s| s.trim().to_string());
        Ok(parsed)
    }
}

fn parse_hex_rgb(raw: &str) -> Option<u32> {
    let hex = raw.trim().strip_prefix('#').unwrap_or(raw.trim());
    if hex.len() != 6 {
        return None;
    }
    u32::from_str_radix(hex, 16).ok()
}

fn contrast_text_for_rgb(color_rgb: u32) -> u32 {
    let r = ((color_rgb >> 16) & 0xff) as f32 / 255.0;
    let g = ((color_rgb >> 8) & 0xff) as f32 / 255.0;
    let b = (color_rgb & 0xff) as f32 / 255.0;
    let lin = |v: f32| {
        if v <= 0.03928 {
            v / 12.92
        } else {
            ((v + 0.055) / 1.055).powf(2.4)
        }
    };
    let lum = 0.2126 * lin(r) + 0.7152 * lin(g) + 0.0722 * lin(b);
    if lum > 0.34 { 0x111111 } else { 0xffffff }
}

static THEME_CONFIG: OnceLock<RwLock<ThemeConfig>> = OnceLock::new();
static THEME_FILE: OnceLock<RwLock<Option<PathBuf>>> = OnceLock::new();

fn theme_store() -> &'static RwLock<ThemeConfig> {
    THEME_CONFIG.get_or_init(|| RwLock::new(ThemeConfig::default()))
}

fn theme_file_store() -> &'static RwLock<Option<PathBuf>> {
    THEME_FILE.get_or_init(|| RwLock::new(None))
}

pub fn load_theme_from_dir(data_dir: &Path) {
    let path = data_dir.join("theme.json");
    if let Ok(mut f) = theme_file_store().write() {
        *f = Some(path.clone());
    }
    if let Ok(raw) = std::fs::read_to_string(&path)
        && let Ok(cfg) = serde_json::from_str::<ThemeConfig>(&raw)
        && let Ok(mut guard) = theme_store().write()
    {
        *guard = cfg;
    }
}

pub fn current_theme_config() -> ThemeConfig {
    theme_store()
        .read()
        .map(|g| g.clone())
        .unwrap_or_default()
}

pub fn set_theme_config(cfg: ThemeConfig, cx: &mut App) -> anyhow::Result<()> {
    if let Ok(mut guard) = theme_store().write() {
        *guard = cfg.clone();
    }
    if let Some(path) = theme_file_store().read().ok().and_then(|g| g.clone()) {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let body = serde_json::to_string_pretty(&cfg)?;
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, body)?;
        std::fs::rename(&tmp, &path)?;
    }
    apply_theme_to_all_windows(cx);
    Ok(())
}

pub fn apply_theme_to_all_windows(cx: &mut App) {
    apply_theme(None, cx);
    // Defer window updates so callers inside an active window click/key handler don't hit
    // GPUI's re-entrant `handle.update` refusal on the currently borrowed window.
    cx.defer(|cx| {
        for handle in cx.windows() {
            let _ = handle.update(cx, |_, window, cx| {
                apply_theme(Some(window), cx);
                window.refresh();
            });
        }
    });
}

/// Agent Superviser accent & semantic palette for light and dark mode.
///
/// Surface hierarchy follows a quiet paper-over-stone model:
/// - `bg`: recessed window backdrop & flat sidebar canvas
/// - `panel`: primary elevated workspace surface (chat plane, cards, dialogs)
/// - `surface_subtle`: gentle secondary inset / composer fill on top of `panel`
/// - `hover` / `selected`: translucent neutral washes that blend on any surface
#[derive(Clone, Copy)]
pub struct Palette {
    pub bg: Hsla,
    pub panel: Hsla,
    pub surface_subtle: Hsla,
    pub text: Hsla,
    pub muted: Hsla,
    pub line: Hsla,
    pub chip: Hsla,
    pub hover: Hsla,
    pub selected: Hsla,
    pub user_bubble_bg: Hsla,
    pub user_bubble_border: Hsla,
    pub user_bubble_text: Hsla,
    pub accent: Hsla,
    pub accent_text: Hsla,
    pub good: Hsla,
    pub good_text: Hsla,
    pub warn: Hsla,
    pub warn_text: Hsla,
    pub bad: Hsla,
    pub bad_text: Hsla,
    pub info: Hsla,
    pub green_1: Hsla,
    pub on_green_1: Hsla,
    pub green_2: Hsla,
    pub on_green_2: Hsla,
    pub green_3: Hsla,
    pub on_green_3: Hsla,
}

pub fn palette(is_dark: bool) -> Palette {
    palette_for_config(&current_theme_config(), is_dark)
}

pub fn palette_for_config(cfg: &ThemeConfig, is_dark: bool) -> Palette {
    let (
        d_acc,
        d_acc_txt,
        d_bub_bg,
        d_bub_bd,
        l_acc,
        l_acc_txt,
        l_bub_bg,
        l_bub_bd,
    ) = cfg.preset.colors();

    let (accent_rgb, accent_txt_rgb) = if is_dark {
        if let Some(custom) = cfg.accent_dark.as_deref().and_then(parse_hex_rgb) {
            (custom, contrast_text_for_rgb(custom))
        } else {
            (d_acc, d_acc_txt)
        }
    } else if let Some(custom) = cfg.accent_light.as_deref().and_then(parse_hex_rgb) {
        (custom, contrast_text_for_rgb(custom))
    } else {
        (l_acc, l_acc_txt)
    };

    if is_dark {
        Palette {
            bg: rgb(0x141413).into(),
            panel: rgb(0x1b1b19).into(),
            surface_subtle: rgb(0x22221f).into(),
            text: rgb(0xeceae4).into(),
            muted: rgb(0x96928a).into(),
            line: rgb(0x2c2b27).into(),
            chip: rgb(0x262521).into(),
            hover: hsla(40.0 / 360.0, 0.10, 0.92, 0.06),
            selected: hsla(40.0 / 360.0, 0.10, 0.92, 0.10),
            user_bubble_bg: rgb(d_bub_bg).into(),
            user_bubble_border: rgb(d_bub_bd).into(),
            user_bubble_text: rgb(0xeceae4).into(),
            accent: rgb(accent_rgb).into(),
            accent_text: rgb(accent_txt_rgb).into(),
            good: rgb(0x5cc98a).into(),
            good_text: rgb(0x06150c).into(),
            warn: rgb(0xe0a83a).into(),
            warn_text: rgb(0x1c1202).into(),
            bad: rgb(0xf07167).into(),
            bad_text: rgb(0x1f0706).into(),
            info: rgb(0x60a5fa).into(),
            green_1: rgb(0x24402e).into(),
            on_green_1: rgb(0xc9f0d6).into(),
            green_2: rgb(0x2f7a4b).into(),
            on_green_2: rgb(0xeffff4).into(),
            green_3: rgb(0x46b376).into(),
            on_green_3: rgb(0x06150c).into(),
        }
    } else {
        Palette {
            bg: rgb(0xf5f4f1).into(),
            panel: rgb(0xffffff).into(),
            surface_subtle: rgb(0xfaf9f7).into(),
            text: rgb(0x1c1b18).into(),
            muted: rgb(0x6e6a63).into(),
            line: rgb(0xe7e5e0).into(),
            chip: rgb(0xedece7).into(),
            hover: hsla(36.0 / 360.0, 0.08, 0.12, 0.055),
            selected: hsla(36.0 / 360.0, 0.08, 0.12, 0.09),
            user_bubble_bg: rgb(l_bub_bg).into(),
            user_bubble_border: rgb(l_bub_bd).into(),
            user_bubble_text: rgb(0x1c1b18).into(),
            accent: rgb(accent_rgb).into(),
            accent_text: rgb(accent_txt_rgb).into(),
            good: rgb(0x1d7a46).into(),
            good_text: rgb(0xffffff).into(),
            warn: rgb(0x9a6400).into(),
            warn_text: rgb(0xffffff).into(),
            bad: rgb(0xb3261e).into(),
            bad_text: rgb(0xffffff).into(),
            info: rgb(0x2563eb).into(),
            green_1: rgb(0xd4f0dd).into(),
            on_green_1: rgb(0x14532d).into(),
            green_2: rgb(0x8fd5a6).into(),
            on_green_2: rgb(0x0f3d22).into(),
            green_3: rgb(0x1d7a46).into(),
            on_green_3: rgb(0xffffff).into(),
        }
    }
}

/// Syncs with the system appearance (light/dark) and applies our green brand palette.
pub fn apply_theme(window: Option<&mut Window>, cx: &mut App) {
    match current_theme_config().color_scheme {
        ColorScheme::System => Theme::sync_system_appearance(window, cx),
        ColorScheme::Light => Theme::change(ThemeMode::Light, window, cx),
        ColorScheme::Dark => Theme::change(ThemeMode::Dark, window, cx),
    }
    let is_dark = Theme::global(cx).mode == ThemeMode::Dark;
    let p = palette(is_dark);

    let theme = Theme::global_mut(cx);
    theme.mono_font_family = current_theme_config().mono_font.family().into();
    theme.background = p.bg;
    theme.foreground = p.text;
    theme.title_bar = p.bg;
    theme.title_bar_border = p.line.opacity(0.75);
    theme.muted = p.chip;
    theme.muted_foreground = p.muted;
    theme.border = p.line;
    theme.input = p.line;
    theme.primary = p.accent;
    theme.primary_foreground = p.accent_text;
    theme.primary_hover = p.accent.opacity(0.88);
    theme.primary_active = p.accent.opacity(0.78);
    theme.button_primary = p.accent;
    theme.button_primary_foreground = p.accent_text;
    theme.button_primary_hover = p.accent.opacity(0.88);
    theme.button_primary_active = p.accent.opacity(0.78);
    theme.tokens.primary = p.accent.into();
    theme.tokens.primary_hover = p.accent.opacity(0.88).into();
    theme.tokens.primary_active = p.accent.opacity(0.78).into();
    theme.tokens.button_primary = p.accent.into();
    theme.tokens.button_primary_hover = p.accent.opacity(0.88).into();
    theme.tokens.button_primary_active = p.accent.opacity(0.78).into();
    theme.sidebar = p.bg;
    theme.sidebar_border = p.line;
    theme.popover = p.panel;
    theme.popover_foreground = p.text;
    theme.colors.list = p.panel;
    theme.secondary = p.panel;
    theme.secondary_foreground = p.text;
    theme.secondary_hover = p.chip;
    theme.secondary_active = p.line;
    theme.success = p.good;
    theme.success_foreground = p.good_text;
    theme.success_hover = p.good.opacity(0.88);
    theme.success_active = p.good.opacity(0.78);
    theme.warning = p.warn;
    theme.warning_foreground = p.warn_text;
    theme.warning_hover = p.warn.opacity(0.88);
    theme.warning_active = p.warn.opacity(0.78);
    theme.danger = p.bad;
    theme.danger_foreground = p.bad_text;
    theme.danger_hover = p.bad.opacity(0.88);
    theme.danger_active = p.bad.opacity(0.78);
    theme.info = p.info;
    theme.info_foreground = if is_dark {
        rgb(0x041a1f).into()
    } else {
        rgb(0xffffff).into()
    };
    theme.ring = p.accent;
}

pub fn gib(bytes: u64) -> String {
    format!("{:.1} GB", bytes as f64 / (1024.0 * 1024.0 * 1024.0))
}

pub fn whole_gib(bytes: u64) -> String {
    format!("{} GB", (bytes as f64 / (1024.0 * 1024.0 * 1024.0)).round() as u64)
}

/// Colour tokens for things people tag by colour (thread groups): one readable foreground
/// per mode (Tailwind 600, or 700 where 600 is too light, in light mode; 400 in dark) and a
/// faint background tint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TagColor {
    Gray,
    Red,
    Orange,
    Amber,
    Green,
    Teal,
    Blue,
    Violet,
    Pink,
}

impl TagColor {
    pub const ALL: &'static [Self] = &[
        Self::Gray,
        Self::Red,
        Self::Orange,
        Self::Amber,
        Self::Green,
        Self::Teal,
        Self::Blue,
        Self::Violet,
        Self::Pink,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Gray => "Gray",
            Self::Red => "Red",
            Self::Orange => "Orange",
            Self::Amber => "Amber",
            Self::Green => "Green",
            Self::Teal => "Teal",
            Self::Blue => "Blue",
            Self::Violet => "Violet",
            Self::Pink => "Pink",
        }
    }

    /// `(light, dark)` foreground RGB.
    fn rgb_pair(self) -> (u32, u32) {
        match self {
            Self::Gray => (0x57534e, 0xa8a29e),
            Self::Red => (0xdc2626, 0xf87171),
            Self::Orange => (0xea580c, 0xfb923c),
            Self::Amber => (0xb45309, 0xfbbf24),
            Self::Green => (0x15803d, 0x4ade80),
            Self::Teal => (0x0f766e, 0x2dd4bf),
            Self::Blue => (0x2563eb, 0x60a5fa),
            Self::Violet => (0x7c3aed, 0xa78bfa),
            Self::Pink => (0xdb2777, 0xf472b6),
        }
    }

    /// Icon and swatch colour.
    pub fn fg(self, is_dark: bool) -> Hsla {
        let (light, dark) = self.rgb_pair();
        rgb(if is_dark { dark } else { light }).into()
    }

    /// Faint background behind tinted rows; text stays readable on it.
    pub fn tint(self, is_dark: bool) -> Hsla {
        self.fg(is_dark).opacity(if is_dark { 0.12 } else { 0.09 })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn relative_luminance(c: Hsla) -> f32 {
        let rgba = c.to_rgb();
        let linear = |v: f32| {
            if v <= 0.03928 {
                v / 12.92
            } else {
                ((v + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * linear(rgba.r) + 0.7152 * linear(rgba.g) + 0.0722 * linear(rgba.b)
    }

    fn contrast_ratio(a: Hsla, b: Hsla) -> f32 {
        let la = relative_luminance(a);
        let lb = relative_luminance(b);
        let (hi, lo) = if la >= lb { (la, lb) } else { (lb, la) };
        (hi + 0.05) / (lo + 0.05)
    }

    #[test]
    fn semantic_tag_pairs_meet_wcag_aa_contrast() {
        for &preset in ThemePreset::ALL {
            let cfg = ThemeConfig {
                preset,
                ..Default::default()
            };
            for is_dark in [false, true] {
                let p = palette_for_config(&cfg, is_dark);
                for (name, bg, fg) in [
                    ("accent", p.accent, p.accent_text),
                    ("good", p.good, p.good_text),
                    ("warn", p.warn, p.warn_text),
                    ("bad", p.bad, p.bad_text),
                    ("green_1", p.green_1, p.on_green_1),
                    ("green_2", p.green_2, p.on_green_2),
                    ("green_3", p.green_3, p.on_green_3),
                ] {
                    let ratio = contrast_ratio(bg, fg);
                    assert!(
                        ratio >= 4.5,
                        "{preset:?}/{name} (is_dark={is_dark}) contrast {ratio:.2} < 4.5"
                    );
                }
            }
        }
    }

    #[test]
    fn tag_colors_stay_visible_on_sidebar_surfaces() {
        for is_dark in [false, true] {
            let p = palette(is_dark);
            for &color in TagColor::ALL {
                for (name, bg) in [("bg", p.bg), ("panel", p.panel)] {
                    // Icons need 3:1 against what they sit on (WCAG non-text contrast).
                    let ratio = contrast_ratio(bg, color.fg(is_dark));
                    assert!(ratio >= 3.0, "{color:?} on {name} (is_dark={is_dark}) contrast {ratio:.2} < 3");
                }
            }
        }
    }

    #[test]
    fn theme_json_roundtrips_and_validates_hex() {
        let cfg = ThemeConfig {
            preset: ThemePreset::Ocean,
            color_scheme: ColorScheme::System,
            accent_dark: Some("#56a3f5".into()),
            accent_light: None,
            mono_font: MonoFont::JetBrainsMono,
            sidebar_density: SidebarDensity::Comfortable,
            sidebar_rows: SidebarRowOptions {
                show_time: true,
                show_worktree: false,
                show_pr: true,
                show_model: true,
                show_isolation: true,
            },
        };
        let raw = cfg.to_shareable_json();
        let parsed = ThemeConfig::from_shareable_json(&raw).unwrap();
        assert_eq!(parsed, cfg);
        // Legacy theme JSON without new fields still deserializes cleanly with T3-style defaults.
        let legacy = ThemeConfig::from_shareable_json(r#"{"preset":"amber"}"#).unwrap();
        assert_eq!(legacy.preset, ThemePreset::Amber);
        assert_eq!(legacy.mono_font, MonoFont::System);
        assert_eq!(legacy.sidebar_density, SidebarDensity::Comfortable);
        assert_eq!(legacy.color_scheme, ColorScheme::System);
        assert!(legacy.sidebar_rows.show_time);
        assert!(legacy.sidebar_rows.show_model);
        assert!(ThemeConfig::from_shareable_json(r#"{"accent_dark":"not-hex"}"#).is_err());
    }

    #[test]
    fn color_scheme_persists_in_theme_file_but_not_in_shared_json() {
        let cfg = ThemeConfig {
            color_scheme: ColorScheme::Dark,
            ..ThemeConfig::default()
        };
        let saved = serde_json::to_string(&cfg).unwrap();
        let loaded: ThemeConfig = serde_json::from_str(&saved).unwrap();
        assert_eq!(loaded.color_scheme, ColorScheme::Dark);
        // Sharing a theme passes on colors and fonts, not the sharer's light/dark choice.
        assert!(!cfg.to_shareable_json().contains("color_scheme"));
    }

    #[test]
    fn mono_font_cycles_all_variants() {
        let mut cur = MonoFont::System;
        for _ in 0..MonoFont::ALL.len() {
            assert!(!cur.family().is_empty());
            cur = cur.next();
        }
        assert_eq!(cur, MonoFont::System);
    }
}
