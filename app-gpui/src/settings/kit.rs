//! Shared building blocks for settings pages: a page header, titled groups of rows in one
//! rounded card, a row with its label on the left and its control on the right, and a
//! folded "Advanced" group that starts closed so the first screen stays short.

use gpui_kit::assets::IconName;
use gpui_kit::component::Icon;
use gpui_kit::component::h_flex;
use gpui_kit::component::v_flex;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, ClickEvent, ElementId, InteractiveElement, IntoElement, ParentElement,
    SharedString, StatefulInteractiveElement, Styled, Window, div, px,
};

use crate::theme::Palette;

/// Title and one-line explanation at the top of a settings page.
pub(super) fn page_header(
    title: impl Into<SharedString>,
    description: impl Into<SharedString>,
    p: Palette,
) -> impl IntoElement {
    v_flex()
        .gap_1()
        .pb_1()
        .child(
            div()
                .text_lg()
                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                .text_color(p.text)
                .child(title.into()),
        )
        .child(
            div()
                .text_sm()
                .text_color(p.muted)
                .child(description.into()),
        )
}

/// A page header with buttons on the right of the title. The buttons wrap below the
/// title when the page gets too narrow for both.
pub(super) fn page_header_with_actions(
    title: impl Into<SharedString>,
    description: impl Into<SharedString>,
    actions: impl IntoElement,
    p: Palette,
) -> impl IntoElement {
    v_flex()
        .gap_1()
        .pb_1()
        .child(
            h_flex()
                .w_full()
                .gap_x_4()
                .gap_y_2()
                .flex_wrap()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .text_lg()
                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                        .text_color(p.text)
                        .child(title.into()),
                )
                .child(
                    h_flex()
                        .flex_shrink_0()
                        .gap_1p5()
                        .items_center()
                        .child(actions),
                ),
        )
        .child(
            div()
                .text_sm()
                .text_color(p.muted)
                .child(description.into()),
        )
}

/// The small muted heading above a group's card.
pub(super) fn section_title(title: impl Into<SharedString>, p: Palette) -> impl IntoElement {
    div()
        .px_1()
        .text_xs()
        .font_weight(gpui_kit::FontWeight::MEDIUM)
        .text_color(p.muted)
        .child(title.into())
}

/// A titled group: a small heading above one rounded card that holds `rows`, with a
/// hairline between each row.
pub(super) fn section(
    title: impl Into<SharedString>,
    rows: impl IntoIterator<Item = AnyElement>,
    p: Palette,
) -> impl IntoElement {
    v_flex()
        .gap_2()
        .child(section_title(title, p))
        .child(card(rows, p))
}

/// A titled group with something small on the right of its heading, such as a file path
/// or a "Show all" link.
pub(super) fn section_with_trailing(
    title: impl Into<SharedString>,
    trailing: impl IntoElement,
    rows: impl IntoIterator<Item = AnyElement>,
    p: Palette,
) -> impl IntoElement {
    v_flex()
        .gap_2()
        .child(
            h_flex()
                .w_full()
                .gap_2()
                .items_center()
                .justify_between()
                .child(section_title(title, p))
                .child(
                    h_flex()
                        .min_w_0()
                        .pr_1()
                        .gap_1p5()
                        .items_center()
                        .child(trailing),
                ),
        )
        .child(card(rows, p))
}

/// A row with only a muted sentence, for empty states inside a card.
pub(super) fn empty_row(text: impl Into<SharedString>, p: Palette) -> AnyElement {
    row_body(div().text_xs().text_color(p.muted).child(text.into()))
}

/// One rounded card holding `rows`, a hairline between each.
pub(super) fn card(rows: impl IntoIterator<Item = AnyElement>, p: Palette) -> impl IntoElement {
    v_flex()
        .w_full()
        .rounded(px(10.0))
        .bg(p.panel)
        .border_1()
        .border_color(p.line)
        .children(rows.into_iter().enumerate().map(|(ix, row)| {
            div()
                .w_full()
                .when(ix > 0, |d| d.border_t_1().border_color(p.line.opacity(0.6)))
                .child(row)
        }))
}

/// A row: label and optional description on the left, the control on the right. The
/// control drops below the label when the card gets too narrow for both.
pub(super) fn row(
    title: impl Into<SharedString>,
    description: Option<SharedString>,
    control: impl IntoElement,
    p: Palette,
) -> AnyElement {
    h_flex()
        .w_full()
        .px_4()
        .py_3()
        .gap_x_4()
        .gap_y_2()
        .flex_wrap()
        .items_center()
        .justify_between()
        .child(
            v_flex()
                .flex_1()
                .min_w(px(220.0))
                .gap_0p5()
                .child(
                    div()
                        .text_sm()
                        .font_weight(gpui_kit::FontWeight::MEDIUM)
                        .text_color(p.text)
                        .child(title.into()),
                )
                .when_some(description, |col, desc| {
                    col.child(div().text_xs().text_color(p.muted).child(desc))
                }),
        )
        .child(
            h_flex()
                .flex_shrink_0()
                .items_center()
                .gap_2()
                .child(control),
        )
        .into_any_element()
}

/// Free-form content laid out with a row's padding, for things that aren't label + control.
pub(super) fn row_body(content: impl IntoElement) -> AnyElement {
    div()
        .w_full()
        .px_4()
        .py_3()
        .child(content)
        .into_any_element()
}

/// The clickable header of a folded group: a chevron, a title and a one-line summary.
fn fold_header_row(
    id: impl Into<ElementId>,
    title: impl Into<SharedString>,
    summary: impl Into<SharedString>,
    open: bool,
    on_toggle: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    p: Palette,
) -> AnyElement {
    h_flex()
        .id(id.into())
        .w_full()
        .px_4()
        .py_3()
        .gap_2()
        .items_center()
        .cursor_pointer()
        .rounded(px(10.0))
        .hover(|d| d.bg(p.hover))
        .on_click(on_toggle)
        .child(
            Icon::new(if open {
                IconName::ChevronDown
            } else {
                IconName::ChevronRight
            })
            .size(px(14.0))
            .text_color(p.muted),
        )
        .child(
            div()
                .flex_shrink_0()
                .text_sm()
                .font_weight(gpui_kit::FontWeight::MEDIUM)
                .text_color(p.text)
                .child(title.into()),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .text_xs()
                .text_color(p.muted)
                .child(summary.into()),
        )
        .into_any_element()
}

/// A group that starts folded: a clickable header with a chevron and a one-line summary,
/// and the rows beneath it only while `open`.
pub(super) fn folded_section(
    id: impl Into<ElementId>,
    title: impl Into<SharedString>,
    summary: impl Into<SharedString>,
    open: bool,
    on_toggle: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    rows: impl IntoIterator<Item = AnyElement>,
    p: Palette,
) -> impl IntoElement {
    let mut items = vec![fold_header_row(id, title, summary, open, on_toggle, p)];
    if open {
        items.extend(rows);
    }
    card(items, p)
}

/// Only the header of a folded group, as its own card, for pages whose folded content is
/// a run of existing cards rather than rows. Render that content after it while `open`.
pub(super) fn fold_header(
    id: impl Into<ElementId>,
    title: impl Into<SharedString>,
    summary: impl Into<SharedString>,
    open: bool,
    on_toggle: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    p: Palette,
) -> impl IntoElement {
    card([fold_header_row(id, title, summary, open, on_toggle, p)], p)
}

/// A segmented choice: one small button per option, the selected one filled.
pub(super) fn segmented<T: Copy + PartialEq + 'static>(
    id: &'static str,
    options: impl IntoIterator<Item = (T, SharedString, Option<IconName>)>,
    selected: T,
    on_select: impl Fn(T, &mut Window, &mut App) + Clone + 'static,
    p: Palette,
) -> impl IntoElement {
    h_flex()
        .p(px(2.0))
        .gap(px(2.0))
        .rounded(px(7.0))
        .bg(p.chip)
        .border_1()
        .border_color(p.line.opacity(0.75))
        .children(
            options
                .into_iter()
                .enumerate()
                .map(|(ix, (value, label, icon))| {
                    let active = value == selected;
                    let on_select = on_select.clone();
                    h_flex()
                        .id((id, ix))
                        .px_2p5()
                        .py(px(3.0))
                        .gap_1p5()
                        .items_center()
                        .rounded(px(5.0))
                        .border_1()
                        .cursor_pointer()
                        .text_xs()
                        .when(active, |d| {
                            d.bg(p.panel)
                                .border_color(p.line)
                                .text_color(p.text)
                                .font_weight(gpui_kit::FontWeight::MEDIUM)
                        })
                        .when(!active, |d| {
                            d.border_color(gpui_kit::transparent_black())
                                .text_color(p.muted)
                                .hover(|d| d.text_color(p.text))
                        })
                        .on_click(move |_, window, cx| on_select(value, window, cx))
                        .when_some(icon, |d, icon| d.child(Icon::new(icon).size(px(12.0))))
                        .child(label)
                }),
        )
}
