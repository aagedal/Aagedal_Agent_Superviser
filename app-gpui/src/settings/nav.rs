//! The settings sidebar: one icon and label per page, grouped by how often people need them,
//! with badges for pending updates. Narrow windows get an icon-only rail.

use super::*;
use gpui_kit::component::input::{MoveDown, MoveUp};

/// Window width below which the sidebar shrinks to an icon rail.
const RAIL_BELOW_WIDTH: f32 = 960.0;
const SIDEBAR_WIDTH: f32 = 212.0;
const RAIL_WIDTH: f32 = 52.0;

impl SettingsWindow {
    pub(super) fn render_settings_nav(
        &self,
        active_tab: SettingsTab,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let is_dark = cx.theme().mode == ThemeMode::Dark;
        let p = palette(is_dark);
        let rail = window.viewport_size().width < px(RAIL_BELOW_WIDTH);
        let stale_knowledge = self.backend.app.knowledge.stale_update_count();
        let has_app_update = self.backend.app.available_app_update().is_some();
        let needs_setup = self.backend.app.needs_setup();
        let tabs = SettingsTab::for_surface(SettingsSurface::Settings);

        let query = self.nav_search_input.read(cx).value();
        let searching = !rail && !query.trim().is_empty();

        let mut list = v_flex().w_full().gap(px(1.0));
        if searching {
            list = list.child(self.render_search_results(p, cx));
        }
        for (group_ix, (heading, group)) in SettingsTab::nav_groups()
            .iter()
            .enumerate()
            .filter(|_| !searching)
        {
            if group_ix > 0 {
                list = list.child(match (rail, heading) {
                    (false, Some(heading)) => div()
                        .px_2p5()
                        .pt_4()
                        .pb_1()
                        .text_xs()
                        .font_weight(gpui_kit::FontWeight::MEDIUM)
                        .text_color(p.muted)
                        .child(*heading)
                        .into_any_element(),
                    _ => div()
                        .mx_2()
                        .my_2()
                        .h(px(1.0))
                        .bg(p.line.opacity(0.6))
                        .into_any_element(),
                });
            }
            for &tab in group.iter() {
                let badge = match tab {
                    SettingsTab::Knowledge if stale_knowledge > 0 => {
                        NavBadge::Count(stale_knowledge)
                    }
                    SettingsTab::About if has_app_update => NavBadge::Dot,
                    _ => NavBadge::None,
                };
                // ⌘1–9 follow the sidebar order; show the shortcut in the tooltip.
                let shortcut = tabs
                    .iter()
                    .position(|&t| t == tab)
                    .filter(|&ix| ix < 9)
                    .map(|ix| ix + 1);
                list = list.child(self.render_nav_item(
                    tab,
                    tab == active_tab,
                    badge,
                    shortcut,
                    rail,
                    p,
                    cx,
                ));
            }
        }

        v_flex()
            .id("settings-nav")
            .flex_shrink_0()
            .h_full()
            .w(px(if rail { RAIL_WIDTH } else { SIDEBAR_WIDTH }))
            .px_2()
            .py_3()
            .gap_3()
            .justify_between()
            .bg(p.bg)
            .border_r_1()
            .border_color(p.line.opacity(0.75))
            .overflow_y_scroll()
            .child(
                v_flex()
                    .w_full()
                    .gap_3()
                    .when(!rail, |col| col.child(self.render_search_box(p, cx)))
                    .child(list),
            )
            .when(needs_setup && !searching, |col| {
                col.child(if rail {
                    div()
                        .flex()
                        .justify_center()
                        .child(
                            Button::new("settings-nav-setup")
                                .ghost()
                                .small()
                                .icon(IconName::Sparkles)
                                .tooltip("Finish setting up: the guide picks a model and a project folder for you")
                                .on_click(|_, _, cx| open_setup(cx)),
                        )
                        .into_any_element()
                } else {
                    v_flex()
                        .p_3()
                        .gap_2()
                        .rounded(crate::design::radius::MD)
                        .bg(p.accent.opacity(0.08))
                        .border_1()
                        .border_color(p.accent.opacity(0.35))
                        .child(
                            div()
                                .text_xs()
                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                .text_color(p.text)
                                .child("New here?"),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(p.muted)
                                .child("The setup guide picks a model and a project folder for you."),
                        )
                        .child(
                            Button::new("settings-nav-setup")
                                .primary()
                                .xsmall()
                                .icon(IconName::Sparkles)
                                .label("Open setup guide")
                                .on_click(|_, _, cx| open_setup(cx)),
                        )
                        .into_any_element()
                })
            })
    }

    /// The search box at the top of the sidebar. Up and Down move through the results,
    /// Enter opens one, Esc clears the search.
    fn render_search_box(
        &self,
        p: crate::theme::Palette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        div()
            .id("settings-nav-search")
            .w_full()
            // Capture the input's own Up/Down actions so they move through the results.
            .capture_action(cx.listener(|this, _: &MoveDown, _window, cx| {
                this.step_search_selection(1, cx);
            }))
            .capture_action(cx.listener(|this, _: &MoveUp, _window, cx| {
                this.step_search_selection(-1, cx);
            }))
            .child(
                Input::new(&self.nav_search_input)
                    .small()
                    .cleanable(true)
                    .prefix(
                        Icon::new(IconName::Search)
                            .size(px(14.0))
                            .text_color(p.muted),
                    ),
            )
    }

    fn step_search_selection(&mut self, step: isize, cx: &mut Context<Self>) {
        let count = self.nav_search_results(cx).len();
        if count == 0 {
            cx.propagate();
            return;
        }
        let current = self.nav_search_ix.min(count - 1) as isize;
        self.nav_search_ix = (current + step).rem_euclid(count as isize) as usize;
        cx.notify();
    }

    /// What the search finds, in place of the page list while something is typed.
    fn render_search_results(
        &self,
        p: crate::theme::Palette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let results = self.nav_search_results(cx);
        if results.is_empty() {
            return v_flex()
                .px_2p5()
                .py_2()
                .gap_1()
                .child(
                    div()
                        .text_sm()
                        .text_color(p.text)
                        .child("No settings match"),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(p.muted)
                        .child("Try another word, like \"theme\" or \"model\"."),
                )
                .into_any_element();
        }
        let selected = self.nav_search_ix.min(results.len() - 1);
        let mut col = v_flex().w_full().gap(px(1.0));
        for (ix, item) in results.into_iter().enumerate() {
            let item = *item;
            let active = ix == selected;
            col = col.child(
                h_flex()
                    .id(SharedString::from(format!("settings-search-{ix}")))
                    .w_full()
                    .px_2p5()
                    .py_1p5()
                    .gap_2p5()
                    .items_center()
                    .rounded(crate::design::radius::SM)
                    .cursor_pointer()
                    .when(active, |d| d.bg(p.selected))
                    .when(!active, |d| d.hover(|d| d.bg(p.hover)))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.open_search_result(item, window, cx);
                    }))
                    .child(
                        Icon::new(item.tab.icon())
                            .size(px(15.0))
                            .flex_shrink_0()
                            .text_color(if active { p.accent } else { p.muted }),
                    )
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .child(
                                div()
                                    .text_sm()
                                    .text_color(p.text)
                                    .truncate()
                                    .child(item.title),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(p.muted)
                                    .truncate()
                                    .child(item.tab.label()),
                            ),
                    ),
            );
        }
        col.into_any_element()
    }

    #[allow(clippy::too_many_arguments)]
    fn render_nav_item(
        &self,
        tab: SettingsTab,
        active: bool,
        badge: NavBadge,
        shortcut: Option<usize>,
        rail: bool,
        p: crate::theme::Palette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let tooltip: SharedString = match (rail, shortcut) {
            (true, Some(n)) => format!("{} (⌘{n}): {}", tab.label(), tab.summary()),
            (true, None) => format!("{}: {}", tab.label(), tab.summary()),
            (false, Some(n)) => format!("{} (⌘{n})", tab.summary()),
            (false, None) => tab.summary().to_string(),
        }
        .into();
        let badge_el = match badge {
            NavBadge::None => None,
            NavBadge::Dot => Some(
                div()
                    .size(px(7.0))
                    .rounded_full()
                    .bg(p.accent)
                    .into_any_element(),
            ),
            NavBadge::Count(n) => Some(
                div()
                    .px_1p5()
                    .rounded_full()
                    .bg(p.accent.opacity(0.18))
                    .text_size(px(10.5))
                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                    .text_color(p.accent_text)
                    .child(n.to_string())
                    .into_any_element(),
            ),
        };

        h_flex()
            .id(SharedString::from(format!("settings-nav-{}", tab.label())))
            .relative()
            .w_full()
            .h(px(30.0))
            .px_2p5()
            .gap_2p5()
            .items_center()
            .when(rail, |d| d.justify_center().px_0())
            .rounded(crate::design::radius::SM)
            .cursor_pointer()
            .text_sm()
            .when(active, |d| {
                d.bg(p.selected)
                    .text_color(p.text)
                    .font_weight(gpui_kit::FontWeight::MEDIUM)
            })
            .when(!active, |d| {
                d.text_color(p.muted)
                    .hover(|d| d.bg(p.hover).text_color(p.text))
            })
            .tooltip(move |w, cx| Tooltip::new(tooltip.clone()).build(w, cx))
            .on_click(cx.listener(move |this, _, window, cx| {
                this.set_tab(tab, window, cx);
            }))
            .child(
                Icon::new(tab.icon())
                    .size(px(15.0))
                    .flex_shrink_0()
                    .text_color(if active { p.accent } else { p.muted }),
            )
            .when(!rail, |d| {
                d.child(div().flex_1().min_w_0().truncate().child(tab.label()))
                    .when_some(badge_el, |d, b| d.child(b))
            })
            .when(rail && badge != NavBadge::None, |d| {
                d.child(
                    div()
                        .absolute()
                        .top(px(5.0))
                        .right(px(7.0))
                        .size(px(6.0))
                        .rounded_full()
                        .bg(p.accent),
                )
            })
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum NavBadge {
    None,
    Dot,
    Count(usize),
}
