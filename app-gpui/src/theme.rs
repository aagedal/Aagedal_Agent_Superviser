//! Agent Superviser color tokens applied on top of GPUI Kit's theme.
//! Shared light/dark warm stone-and-paper neutral ramp and deepening-green setup accents.

use gpui_kit::component::theme::{Theme, ThemeMode};
use gpui_kit::{App, Hsla, Window, hsla, rgb};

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
            user_bubble_bg: rgb(0x1f2d25).into(),
            user_bubble_border: rgb(0x2d4336).into(),
            user_bubble_text: rgb(0xeceae4).into(),
            accent: rgb(0x46b376).into(),
            accent_text: rgb(0x06150c).into(),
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
            user_bubble_bg: rgb(0xf0f5f1).into(),
            user_bubble_border: rgb(0xd7e6dc).into(),
            user_bubble_text: rgb(0x1c1b18).into(),
            accent: rgb(0x1d7a46).into(),
            accent_text: rgb(0xffffff).into(),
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
    Theme::sync_system_appearance(window, cx);
    let is_dark = Theme::global(cx).mode == ThemeMode::Dark;
    let p = palette(is_dark);

    let theme = Theme::global_mut(cx);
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
        for is_dark in [false, true] {
            let p = palette(is_dark);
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
                    "{name} (is_dark={is_dark}) contrast {ratio:.2} < 4.5"
                );
            }
        }
    }
}
