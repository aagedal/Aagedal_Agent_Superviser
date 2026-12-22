//! Shared UI chrome primitives (modal backdrops, keyboard hint badges, and toast styling).

use gpui_kit::{
    App, Div, ElementId, Entity, Hsla, InteractiveElement, IntoElement, ParentElement, SharedString,
    Stateful, StatefulInteractiveElement, Styled, Window,
    component::input::{Textarea, TextareaState},
    div, hsla,
    prelude::FluentBuilder,
    px, rems,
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

/// Renders a `Textarea` with a multi-line wrapping placeholder overlay when empty.
///
/// `gpui_kit::Textarea`'s built-in placeholder renders on a single unwrapped line and clips
/// horizontally inside narrower drawers and cards. Set `.placeholder("")` on the `TextareaState`
/// and render it with this helper so help text always wraps to fit the input width.
pub fn textarea_with_wrapped_placeholder(
    id: impl Into<ElementId>,
    state: &Entity<TextareaState>,
    placeholder: impl Into<SharedString>,
    p: Palette,
    cx: &App,
) -> Div {
    let is_empty = state.read(cx).value().is_empty();
    let pad_x = gpui_kit::component::Size::Medium.input_px();
    let pad_y = gpui_kit::component::Size::Medium.input_py();
    let focus_state = state.clone();
    div()
        .relative()
        .w_full()
        .min_w_0()
        .child(Textarea::new(state).w_full())
        .when(is_empty, |wrap| {
            wrap.child(
                div()
                    .id(id)
                    .absolute()
                    .top(pad_y)
                    .left(pad_x)
                    .right(pad_x)
                    .text_sm()
                    .line_height(rems(1.25))
                    .text_color(p.muted.opacity(0.86))
                    .cursor_text()
                    .on_mouse_down(gpui_kit::MouseButton::Left, move |_, window, cx| {
                        focus_state.update(cx, |s, cx| s.focus(window, cx));
                    })
                    .child(placeholder.into()),
            )
        })
}
