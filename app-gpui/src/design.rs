//! Quiet-inspired visual design system tokens: neutral scale, geometry radii,
//! and GPUI-calibrated shadow ladder (`plane`, `frame`, `popover`, `dialog`).
//!
//! GPUI's box-shadow shader takes `blur_radius` as the Gaussian standard deviation
//! `sigma` directly (half of CSS's `blur-radius`), so every blur value below is
//! calibrated for GPUI rather than copied verbatim from CSS. Floating surfaces
//! are edged with a translucent hairline ring rendered as a zero-blur spread
//! shadow layer instead of an opaque 1px border so the drop shadow blends
//! cleanly through the edge.

use gpui_kit::{
    App, BoxShadow, Div, Hsla, InteractiveElement, MouseButton, Pixels, Stateful, Window,
    WindowControlArea, div, hsla, px,
};

struct WindowDragState {
    should_move: bool,
}

/// Left inset reserving room for macOS traffic lights when not fullscreen.
pub fn traffic_light_left_padding(window: &Window) -> Pixels {
    #[cfg(target_os = "macos")]
    {
        if window.is_fullscreen() {
            px(12.0)
        } else {
            px(90.0)
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = window;
        px(12.0)
    }
}

/// Returns a draggable top-chrome strip matching `TitleBar`'s native window-move
/// and double-click zoom behavior, without forcing a full-width bar across split planes.
pub fn window_drag_strip(
    id: &'static str,
    window: &mut Window,
    cx: &mut App,
) -> Stateful<Div> {
    let state = window.use_keyed_state(id, cx, |_, _| WindowDragState {
        should_move: false,
    });
    div()
        .id(id)
        .window_control_area(WindowControlArea::Drag)
        .on_mouse_down_out(window.listener_for(&state, |state, _, _, _| {
            state.should_move = false;
        }))
        .on_mouse_down(
            MouseButton::Left,
            window.listener_for(&state, |state, ev: &gpui_kit::MouseDownEvent, window, cx| {
                gpui_kit::base::GlobalState::suppress_text_selection(cx);
                if window.default_prevented() {
                    state.should_move = false;
                    return;
                }
                if ev.click_count >= 2 {
                    state.should_move = false;
                    #[cfg(target_os = "macos")]
                    window.titlebar_double_click();
                    #[cfg(not(target_os = "macos"))]
                    window.zoom_window();
                } else {
                    state.should_move = true;
                }
            }),
        )
        .on_mouse_up(
            MouseButton::Left,
            window.listener_for(&state, |state, _, _, _| {
                state.should_move = false;
            }),
        )
        .on_mouse_move(window.listener_for(
            &state,
            |state, ev: &gpui_kit::MouseMoveEvent, window, cx| {
                if ev.pressed_button != Some(MouseButton::Left) {
                    state.should_move = false;
                    return;
                }
                if state.should_move {
                    state.should_move = false;
                    cx.stop_active_drag(window);
                    window.start_window_move();
                }
            },
        ))
}

/// Platform-appropriate monospace font stack (SF Mono on macOS, Consolas on Windows, monospace on Linux).
pub mod font {
    #[cfg(target_os = "macos")]
    pub const MONO: &str = "SF Mono";
    #[cfg(target_os = "windows")]
    pub const MONO: &str = "Consolas";
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    pub const MONO: &str = "monospace";

    /// Returns the active monospace font family from the persisted theme configuration.
    pub fn mono() -> &'static str {
        crate::theme::current_theme_config().mono_font.family()
    }
}

/// Geometry radii scaled off a single base radius (`R = 8px`).
#[allow(dead_code)]
pub mod radius {
    use super::{Pixels, px};

    /// Base radius (`R`).
    pub const R: f32 = 8.0;

    /// Micro chips, badges, inline pills (`R - 4`).
    pub const XS: Pixels = px(R - 4.0);
    /// Compact controls, inputs, toolbar triggers, menu rows (`R - 2`).
    pub const SM: Pixels = px(R - 2.0);
    /// Standard cards, sidebar rows, inline callouts (`R`).
    pub const MD: Pixels = px(R);
    /// Popovers, dropdowns, floating menus (`R + 2`).
    pub const LG: Pixels = px(R + 2.0);
    /// Modal sheets, dialogs, message bubbles (`R + 4`).
    pub const XL: Pixels = px(R + 4.0);
    /// Unified composer card (`R + 6`).
    pub const COMPOSER: Pixels = px(R + 6.0);
}

/// Elevation shadow ladder (hairline ring + GPUI-calibrated Gaussian drop).
#[allow(dead_code)]
pub mod shadow {
    use super::{BoxShadow, Hsla, hsla, px};

    /// Translucent hairline edge ring used instead of an opaque 1px border on
    /// elevated surfaces: dark ink in light mode, subtle specular rim in dark.
    pub fn ring_color(is_dark: bool) -> Hsla {
        if is_dark {
            hsla(0.0, 0.0, 1.0, 0.11)
        } else {
            hsla(30.0 / 360.0, 0.08, 0.12, 0.085)
        }
    }

    /// Subtle structural plane shadow separating the elevated workspace canvas
    /// from the recessed sidebar sitting directly on the window background.
    /// Casts leftward off the workspace's left edge without needing a 1px rule.
    pub fn plane(is_dark: bool) -> Vec<BoxShadow> {
        if is_dark {
            vec![
                BoxShadow::new(px(-1.0), px(0.0), hsla(0.0, 0.0, 1.0, 0.06))
                    .blur_radius(px(0.0))
                    .spread_radius(px(0.0)),
                BoxShadow::new(px(-2.0), px(0.0), hsla(0.0, 0.0, 0.0, 0.28))
                    .blur_radius(px(5.0))
                    .spread_radius(px(-1.0)),
            ]
        } else {
            vec![
                BoxShadow::new(px(0.0), px(0.0), hsla(30.0 / 360.0, 0.08, 0.10, 0.06))
                    .blur_radius(px(0.0))
                    .spread_radius(px(0.5)),
                BoxShadow::new(px(-2.0), px(0.0), hsla(30.0 / 360.0, 0.08, 0.10, 0.045))
                    .blur_radius(px(4.5))
                    .spread_radius(px(-1.0)),
            ]
        }
    }

    /// Grounded card elevation on the workspace plane (composer at rest,
    /// inline elevated frames): 0.5pt translucent ring + gentle contact drop.
    pub fn frame(is_dark: bool) -> Vec<BoxShadow> {
        let ring = ring_color(is_dark);
        if is_dark {
            vec![
                BoxShadow::new(px(0.0), px(0.0), ring)
                    .blur_radius(px(0.0))
                    .spread_radius(px(0.5)),
                BoxShadow::new(px(0.0), px(2.0), hsla(0.0, 0.0, 0.0, 0.28))
                    .blur_radius(px(4.0))
                    .spread_radius(px(-1.0)),
                BoxShadow::new(px(0.0), px(1.0), hsla(0.0, 0.0, 0.0, 0.18))
                    .blur_radius(px(1.5))
                    .spread_radius(px(0.0)),
            ]
        } else {
            vec![
                BoxShadow::new(px(0.0), px(0.0), ring)
                    .blur_radius(px(0.0))
                    .spread_radius(px(0.5)),
                BoxShadow::new(px(0.0), px(2.0), hsla(30.0 / 360.0, 0.08, 0.10, 0.055))
                    .blur_radius(px(4.0))
                    .spread_radius(px(-1.0)),
                BoxShadow::new(px(0.0), px(1.0), hsla(30.0 / 360.0, 0.08, 0.10, 0.04))
                    .blur_radius(px(1.5))
                    .spread_radius(px(0.0)),
            ]
        }
    }

    /// Slightly taller lift for centered hero frames (empty-state composer).
    pub fn frame_lifted(is_dark: bool) -> Vec<BoxShadow> {
        let ring = ring_color(is_dark);
        if is_dark {
            vec![
                BoxShadow::new(px(0.0), px(0.0), ring)
                    .blur_radius(px(0.0))
                    .spread_radius(px(0.5)),
                BoxShadow::new(px(0.0), px(6.0), hsla(0.0, 0.0, 0.0, 0.34))
                    .blur_radius(px(8.0))
                    .spread_radius(px(-2.0)),
                BoxShadow::new(px(0.0), px(2.0), hsla(0.0, 0.0, 0.0, 0.22))
                    .blur_radius(px(2.5))
                    .spread_radius(px(-1.0)),
            ]
        } else {
            vec![
                BoxShadow::new(px(0.0), px(0.0), ring)
                    .blur_radius(px(0.0))
                    .spread_radius(px(0.5)),
                BoxShadow::new(px(0.0), px(6.0), hsla(30.0 / 360.0, 0.08, 0.10, 0.07))
                    .blur_radius(px(8.0))
                    .spread_radius(px(-2.0)),
                BoxShadow::new(px(0.0), px(2.0), hsla(30.0 / 360.0, 0.08, 0.10, 0.045))
                    .blur_radius(px(2.5))
                    .spread_radius(px(-1.0)),
            ]
        }
    }

    /// Active / focused frame (composer focused, plan mode, or busy state):
    /// crisp tinted 1pt ring + subtle halo + soft contact drop.
    pub fn frame_accent(accent: Hsla, lifted: bool, is_dark: bool) -> Vec<BoxShadow> {
        let mut layers = vec![
            BoxShadow::new(px(0.0), px(0.0), accent.opacity(if is_dark { 0.72 } else { 0.65 }))
                .blur_radius(px(0.0))
                .spread_radius(px(1.0)),
            BoxShadow::new(px(0.0), px(0.0), accent.opacity(if is_dark { 0.16 } else { 0.12 }))
                .blur_radius(px(0.5))
                .spread_radius(px(3.0)),
        ];
        if lifted {
            layers.push(
                BoxShadow::new(
                    px(0.0),
                    px(6.0),
                    hsla(0.0, 0.0, 0.0, if is_dark { 0.34 } else { 0.07 }),
                )
                .blur_radius(px(8.0))
                .spread_radius(px(-2.0)),
            );
        } else {
            layers.push(
                BoxShadow::new(
                    px(0.0),
                    px(2.0),
                    hsla(0.0, 0.0, 0.0, if is_dark { 0.28 } else { 0.055 }),
                )
                .blur_radius(px(4.0))
                .spread_radius(px(-1.0)),
            );
        }
        layers
    }

    /// Floating popovers, menus, and pickers: 0.5pt ring + crisp medium lift.
    pub fn popover(is_dark: bool) -> Vec<BoxShadow> {
        let ring = ring_color(is_dark);
        if is_dark {
            vec![
                BoxShadow::new(px(0.0), px(0.0), ring)
                    .blur_radius(px(0.0))
                    .spread_radius(px(0.5)),
                BoxShadow::new(px(0.0), px(6.0), hsla(0.0, 0.0, 0.0, 0.42))
                    .blur_radius(px(7.0))
                    .spread_radius(px(-2.0)),
                BoxShadow::new(px(0.0), px(2.0), hsla(0.0, 0.0, 0.0, 0.28))
                    .blur_radius(px(2.5))
                    .spread_radius(px(-1.0)),
            ]
        } else {
            vec![
                BoxShadow::new(px(0.0), px(0.0), ring)
                    .blur_radius(px(0.0))
                    .spread_radius(px(0.5)),
                BoxShadow::new(px(0.0), px(5.0), hsla(30.0 / 360.0, 0.08, 0.10, 0.095))
                    .blur_radius(px(6.0))
                    .spread_radius(px(-1.5)),
                BoxShadow::new(px(0.0), px(2.0), hsla(30.0 / 360.0, 0.08, 0.10, 0.06))
                    .blur_radius(px(2.0))
                    .spread_radius(px(-1.0)),
            ]
        }
    }

    /// Modal sheets and dialogs: 0.5pt ring + deep dual-layer drop.
    pub fn dialog(is_dark: bool) -> Vec<BoxShadow> {
        let ring = ring_color(is_dark);
        if is_dark {
            vec![
                BoxShadow::new(px(0.0), px(0.0), ring)
                    .blur_radius(px(0.0))
                    .spread_radius(px(0.5)),
                BoxShadow::new(px(0.0), px(14.0), hsla(0.0, 0.0, 0.0, 0.52))
                    .blur_radius(px(16.0))
                    .spread_radius(px(-4.0)),
                BoxShadow::new(px(0.0), px(4.0), hsla(0.0, 0.0, 0.0, 0.32))
                    .blur_radius(px(5.0))
                    .spread_radius(px(-2.0)),
            ]
        } else {
            vec![
                BoxShadow::new(px(0.0), px(0.0), ring)
                    .blur_radius(px(0.0))
                    .spread_radius(px(0.5)),
                BoxShadow::new(px(0.0), px(14.0), hsla(30.0 / 360.0, 0.08, 0.10, 0.13))
                    .blur_radius(px(16.0))
                    .spread_radius(px(-4.0)),
                BoxShadow::new(px(0.0), px(4.0), hsla(30.0 / 360.0, 0.08, 0.10, 0.07))
                    .blur_radius(px(5.0))
                    .spread_radius(px(-2.0)),
            ]
        }
    }

    /// Notice / toast elevation with a semantic tinted hairline ring.
    pub fn notice(tint: Hsla, is_dark: bool) -> Vec<BoxShadow> {
        vec![
            BoxShadow::new(px(0.0), px(0.0), tint.opacity(if is_dark { 0.55 } else { 0.45 }))
                .blur_radius(px(0.0))
                .spread_radius(px(0.5)),
            BoxShadow::new(
                px(0.0),
                px(8.0),
                hsla(0.0, 0.0, 0.0, if is_dark { 0.42 } else { 0.10 }),
            )
            .blur_radius(px(9.0))
            .spread_radius(px(-3.0)),
            BoxShadow::new(
                px(0.0),
                px(2.0),
                hsla(0.0, 0.0, 0.0, if is_dark { 0.26 } else { 0.06 }),
            )
            .blur_radius(px(3.0))
            .spread_radius(px(-1.0)),
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn radius_scale_is_monotonic() {
        let xs: f32 = radius::XS.into();
        let sm: f32 = radius::SM.into();
        let md: f32 = radius::MD.into();
        let lg: f32 = radius::LG.into();
        let xl: f32 = radius::XL.into();
        let composer: f32 = radius::COMPOSER.into();
        assert!(xs < sm && sm < md && md < lg && lg < xl && xl < composer);
    }

    #[test]
    fn shadow_ladder_produces_layered_shadows_for_both_modes() {
        for is_dark in [false, true] {
            assert_eq!(shadow::plane(is_dark).len(), 2);
            assert_eq!(shadow::frame(is_dark).len(), 3);
            assert_eq!(shadow::frame_lifted(is_dark).len(), 3);
            assert_eq!(shadow::popover(is_dark).len(), 3);
            assert_eq!(shadow::dialog(is_dark).len(), 3);
            assert_eq!(
                shadow::frame_accent(hsla(0.4, 0.5, 0.4, 1.0), false, is_dark).len(),
                3
            );
            assert_eq!(
                shadow::notice(hsla(0.0, 0.7, 0.5, 1.0), is_dark).len(),
                3
            );
        }
    }
}
