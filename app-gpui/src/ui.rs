//! Shared UI chrome primitives (modal backdrops, keyboard hint badges, and toast styling).

use gpui_kit::{
    App, Div, Hsla, InteractiveElement, IntoElement, ParentElement, SharedString, Stateful,
    StatefulInteractiveElement, Styled, Window, div, hsla, px,
};

use crate::theme::Palette;

/// Renders a full-window translucent modal scrim that intercepts backdrop clicks.
pub fn modal_backdrop(
    id: &'static str,
    is_dark: bool,
    on_dismiss: impl Fn(&mut Window, &mut App) + 'static,
) -> Stateful<Div> {
    let scrim: Hsla = if is_dark {
        hsla(0.0, 0.0, 0.0, 0.58)
    } else {
        hsla(0.0, 0.0, 0.0, 0.36)
    };
    div()
        .id(id)
        .absolute()
        .inset_0()
        .occlude()
        .bg(scrim)
        .flex()
        .items_center()
        .justify_center()
        .on_mouse_down(gpui_kit::MouseButton::Left, |_, window, cx| {
            window.prevent_default();
            cx.stop_propagation();
        })
        .on_mouse_down(gpui_kit::MouseButton::Right, |_, window, cx| {
            window.prevent_default();
            cx.stop_propagation();
        })
        .on_scroll(|_, _, cx| {
            cx.stop_propagation();
        })
        .on_click(move |_, window, cx| {
            cx.stop_propagation();
            on_dismiss(window, cx);
        })
}

/// Renders a compact keyboard shortcut keycap pill (e.g., `⌘K`, `⇧Tab`, `Esc`).
pub fn kbd_badge(keys: impl Into<SharedString>, p: Palette) -> impl IntoElement {
    div()
        .flex_shrink_0()
        .px(px(5.0))
        .py(px(1.5))
        .rounded(crate::design::radius::XS)
        .bg(p.chip)
        .border_1()
        .border_color(p.line.opacity(0.9))
        .text_size(px(10.5))
        .font_weight(gpui_kit::FontWeight::MEDIUM)
        .text_color(p.muted)
        .child(keys.into())
}
