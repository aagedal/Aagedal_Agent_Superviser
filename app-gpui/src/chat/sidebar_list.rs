//! Dedicated isolated GPUI view for the virtualized left-sidebar thread list and the single
//! shared session-row component used across both the virtualized `uniform_list` (flat, grouped by
//! project, and search results) and non-virtualized shelves (Pinned, Working, Snoozed, Archived).
//!
//! In GPUI, scrolling a `uniform_list` calls `cx.notify(window.current_view())` on every scroll
//! tick. Hosting the virtualized thread list in its own child `Entity<SidebarListView>` ensures
//! trackpad scrolling and row hover only re-render the ~10 visible sidebar rows—never re-running
//! `ChatWindow::render()` (Markdown transcript, composer, right Workspace Dock, or Terminal).

use std::cell::RefCell;
use std::collections::HashMap;
use std::ops::Range;
use std::path::PathBuf;
use std::rc::Rc;

use gpui_kit::{
    App, Context, Entity, IntoElement, Pixels, Render, Subscription, UniformListScrollHandle,
    WeakEntity, Window, div, hsla, px, uniform_list,
};

use super::*;

/// One virtualized item inside [`SidebarListView`]'s `uniform_list`.
#[derive(Clone)]
pub(super) enum SidebarVirtualItem {
    ProjectHeader {
        group_idx: usize,
        project_id: String,
        project_name: String,
        count: usize,
        is_collapsed: bool,
        has_waiting_approval: bool,
        has_busy: bool,
        folder: Option<PathBuf>,
    },
    ProjectDraft {
        isolation: Isolation,
        draft_model: Option<String>,
    },
    Session {
        session: SessionMeta,
        depth: usize,
        show_project_header: bool,
        in_group: bool,
    },
}

#[derive(Default)]
pub(super) struct SidebarListSnapshot {
    pub items: Vec<SidebarVirtualItem>,
    pub search_empty: bool,
    pub group_by_project: bool,
    pub active_subagents: Rc<HashMap<(String, String), usize>>,
    pub active_pr_watches: Rc<HashMap<String, PrWatchRecord>>,
    pub chat_titles: std::sync::Arc<HashMap<String, String>>,
    pub theme_cfg: Rc<crate::theme::ThemeConfig>,
    pub any_subscription_session: bool,
    pub palette: Option<crate::theme::Palette>,
    pub is_dark: bool,
}

/// Parameters for the shared sidebar session-row component.
pub(super) struct SessionRowArgs<'a> {
    pub idx: usize,
    pub id_prefix: &'static str,
    pub s: &'a SessionMeta,
    pub depth: usize,
    pub is_archived: bool,
    pub show_project_header: bool,
    pub search_empty: bool,
    pub any_subscription_session: bool,
    pub is_hovered: bool,
    pub in_group: bool,
    pub fixed_height: Option<Pixels>,
    pub active_subagents: &'a HashMap<(String, String), usize>,
    pub active_pr_watches: &'a HashMap<String, PrWatchRecord>,
    pub chat_titles: &'a HashMap<String, String>,
    pub theme_cfg: &'a crate::theme::ThemeConfig,
    pub p: crate::theme::Palette,
    pub is_dark: bool,
}

/// Single shared sidebar session-row component used by both `SidebarListView` (`uniform_list`)
/// and `ChatWindow::render_session_row` (Pinned, Working, Snoozed, and Archived shelves).
pub(super) fn render_shared_session_row(
    args: SessionRowArgs<'_>,
    chat_ent: &Entity<ChatWindow>,
    on_hover: impl Fn(&bool, &mut Window, &mut App) + 'static,
    window: &mut Window,
    cx: &mut App,
) -> gpui_kit::AnyElement {
    let SessionRowArgs {
        idx,
        id_prefix,
        s,
        depth,
        is_archived,
        show_project_header,
        search_empty,
        any_subscription_session,
        is_hovered,
        in_group,
        fixed_height,
        active_subagents,
        active_pr_watches,
        chat_titles,
        theme_cfg,
        p,
        is_dark,
    } = args;

    let display_title = if chat_titles.is_empty() {
        s.title.clone()
    } else {
        chat_titles
            .get(&format!("{}/{}", s.project_id, s.id))
            .cloned()
            .unwrap_or_else(|| s.title.clone())
    };

    let (
        active,
        awaiting_approval,
        working_elapsed,
        is_done,
        is_errored,
        is_pinned,
        snooze_until_label,
        has_unsent_draft,
        search_hit,
        existing_focus_handle,
        is_renaming,
        rename_input,
        confirming_del,
    ) = {
        let chat = chat_ent.read(cx);
        let is_ren = chat
            .renaming_session
            .as_ref()
            .is_some_and(|(rp, rs)| rp == &s.project_id && rs == &s.id);
        let confirming_del = chat.confirm_delete_chat.as_ref().is_some_and(
            |(cpid, cid, _, ceng)| {
                cpid == &s.project_id && cid == &s.id && *ceng == s.engine
            },
        );
        let hit = if !search_empty {
            chat.sidebar_search_hits
                .get(&(s.project_id.clone(), s.id.clone()))
                .cloned()
        } else {
            None
        };
        (
            chat.active_session.as_deref() == Some(s.id.as_str())
                && chat.selected_project.as_deref() == Some(s.project_id.as_str())
                && chat.engine == s.engine,
            chat.pending_approvals_by_session
                .get(&s.id)
                .is_some_and(|list| !list.is_empty())
                || chat.pending_user_questions_by_session.contains_key(&s.id),
            chat.working_since_by_session
                .get(&s.id)
                .map(|since| format_working_compact(since.elapsed().as_secs())),
            chat.done_sessions.contains(&s.id),
            chat.errored_sessions.contains(&s.id),
            chat.is_pinned(&s.project_id, &s.id),
            chat.snooze_wake_at(&s.project_id, &s.id)
                .map(|ts| format_snooze_until(ts, now_unix_secs())),
            chat.session_has_unsent_draft(&s.project_id, &s.id),
            hit,
            chat.session_focus_handles
                .get(&(s.project_id.clone(), s.id.clone()))
                .cloned(),
            is_ren,
            is_ren.then(|| chat.rename_session_input.clone()),
            confirming_del,
        )
    };

    let is_snoozed = snooze_until_label.is_some();
    let show_harness_badge = s.engine.is_subscription() || any_subscription_session;
    let harness_badge_label = s.engine.short_label();
    let harness_is_sub = s.engine.is_subscription();
    let active_subagent_count = active_subagents
        .get(&(s.project_id.clone(), s.id.clone()))
        .copied()
        .unwrap_or(0);
    let rel_time = s.updated_at.map(format_relative_time);
    let monogram = project_monogram(&s.project_name);
    let (badge_bg, badge_fg) = project_badge_colors(&s.project_id, is_dark);

    let mut footer_meta = s.model_name.clone().unwrap_or_default();
    if s.parent_id.is_some() {
        if !footer_meta.is_empty() {
            footer_meta.push_str(" · ");
        }
        if let Some(at) = s.forked_at {
            footer_meta.push_str(&format!("↳ branch @#{at}"));
        } else {
            footer_meta.push_str("↳ branch");
        }
    }
    if s.message_count > 0 {
        if !footer_meta.is_empty() {
            footer_meta.push_str(" · ");
        }
        footer_meta.push_str(&format!(
            "{} msg{}",
            s.message_count,
            if s.message_count == 1 { "" } else { "s" }
        ));
    }
    if active_subagent_count > 0 {
        if !footer_meta.is_empty() {
            footer_meta.push_str(" · ");
        }
        footer_meta.push_str(&format!(
            "● {active_subagent_count} agent{}",
            if active_subagent_count == 1 { "" } else { "s" }
        ));
    }

    let has_worktree = s.worktree_branch.is_some();
    let worktree_badge = s.worktree_branch.clone();
    let pr_watch_badge = active_pr_watches
        .get(&s.id)
        .filter(|w| w.project_id == s.project_id)
        .cloned();
    let row_opts = theme_cfg.sidebar_rows;
    let compact_row = theme_cfg.sidebar_density == crate::theme::SidebarDensity::Compact
        && !is_renaming
        && !confirming_del
        && search_hit.is_none();

    let is_focused = existing_focus_handle
        .as_ref()
        .is_some_and(|fh| fh.is_focused(window));
    let show_row_actions = active || is_focused || confirming_del || is_hovered;

    let drag_ref = ReferencedThread {
        project_id: s.project_id.clone(),
        project_name: s.project_name.clone(),
        session_id: s.id.clone(),
        title: display_title.clone(),
        harness: s.engine.harness_key().to_string(),
        worktree_branch: s.worktree_branch.clone(),
    };
    let click_ref = drag_ref.clone();
    let drop_accent = p.accent;

    let hover_tooltip = (is_hovered && !is_renaming && !confirming_del).then(|| {
        let title: SharedString = display_title.clone().into();
        let mut bits = vec![s.project_name.clone()];
        if let Some(m) = s.model_name.as_deref().filter(|m| !m.is_empty()) {
            bits.push(m.to_string());
        } else {
            bits.push(s.engine.short_label().to_string());
        }
        if s.message_count > 0 {
            bits.push(format!(
                "{} message{}",
                s.message_count,
                if s.message_count == 1 { "" } else { "s" }
            ));
        }
        let body: SharedString = bits.join(" · ").into();
        let mut points: Vec<(SharedString, SharedString)> = Vec::new();
        if let Some(br) = s.worktree_branch.as_deref() {
            points.push(("Worktree branch".into(), br.to_string().into()));
        }
        if let Some(watch) = pr_watch_badge.as_ref() {
            points.push((
                format!("PR #{}", watch.pr_number).into(),
                format!("{} ({})", watch.pr_title, watch.badge_label()).into(),
            ));
        }
        if has_unsent_draft {
            points.push((
                "Unsent draft".into(),
                "This thread has an unsent prompt waiting in its composer.".into(),
            ));
        }
        if let Some(ref until) = snooze_until_label {
            points.push(("Snoozed".into(), format!("Wakes in / at {until}").into()));
        }
        let hint: SharedString = if is_archived {
            "Archived · Click to view · a Restore · Drop files to attach".into()
        } else if is_snoozed {
            "Snoozed · Click to view · h Wake now · a Archive · Drop files to attach".into()
        } else {
            "Click to open · h Snooze · a Archive · p Pin · r Rename · Drop files to attach".into()
        };
        (title, body, points, hint)
    });

    let pid_open = s.project_id.clone();
    let sid_open = s.id.clone();
    let engine_open = s.engine;
    let pid_drop = s.project_id.clone();
    let sid_drop = s.id.clone();
    let eng_drop = s.engine;
    let pid_key = s.project_id.clone();
    let sid_key = s.id.clone();
    let eng_key = s.engine;
    let title_key = display_title.clone();

    let chat_open = chat_ent.clone();
    let chat_drop = chat_ent.clone();
    let chat_key = chat_ent.clone();

    let mut card = v_flex()
        .id(SharedString::from(format!("{id_prefix}-row-{idx}")))
        .relative()
        .flex_1()
        .min_w_0()
        .cursor_pointer()
        .on_hover(on_hover)
        .when(!is_renaming && !confirming_del, |card| {
            card.on_drag(drag_ref, |drag, _, _, cx| {
                cx.new(|_| DraggedThreadChip {
                    thread: drag.clone(),
                })
            })
        })
        .can_drop(|value, _, _| {
            value.downcast_ref::<ExternalPaths>().is_some_and(|paths| {
                paths.paths().iter().any(|path| {
                    attachments::is_supported_image_path(path)
                        || superviser_docs::is_supported_document_file(path)
                        || superviser_speech::is_supported_audio_file(path)
                })
            })
        })
        .drag_over::<ExternalPaths>(move |style, paths, _, _| {
            if paths.paths().iter().any(|path| {
                attachments::is_supported_image_path(path)
                    || superviser_docs::is_supported_document_file(path)
                    || superviser_speech::is_supported_audio_file(path)
            }) {
                style
                    .border_1()
                    .border_color(drop_accent)
                    .bg(drop_accent.opacity(0.10))
            } else {
                style
            }
        })
        .on_drop(move |paths: &ExternalPaths, window, cx| {
            cx.stop_propagation();
            let paths_owned = paths.paths().to_vec();
            chat_drop.update(cx, |this, cx| {
                this.mark_sidebar_user_action();
                if this.active_presentation.is_some() {
                    this.close_presentation(window, cx);
                }
                let already_open = this.selected_project.as_deref() == Some(pid_drop.as_str())
                    && this.active_session.as_deref() == Some(sid_drop.as_str())
                    && this.engine == eng_drop;
                if !already_open {
                    this.open_session(pid_drop.clone(), sid_drop.clone(), eng_drop, window, cx);
                }
                this.handle_dropped_external_paths(&paths_owned, window, cx);
            });
        })
        .when(compact_row, |d| d.px_2().py(px(5.0)).gap_0())
        .when(!compact_row, |d| {
            if fixed_height.is_some() && !show_project_header {
                d.px_2p5().py_1p5().gap_0p5()
            } else {
                d.px_2p5().py_2().gap_1()
            }
        })
        .rounded(crate::design::radius::MD)
        .border_1()
        .border_color(if confirming_del {
            p.bad.opacity(0.8)
        } else if is_focused {
            p.accent
        } else if active && !compact_row {
            p.line.opacity(0.65)
        } else if has_unsent_draft && !active {
            p.warn.opacity(0.32)
        } else {
            hsla(0.0, 0.0, 0.0, 0.0)
        })
        .when(confirming_del, |d| d.bg(p.bad.opacity(0.08)))
        .when(!confirming_del && (active || is_focused), |d| {
            d.bg(p.selected)
        })
        .when(!confirming_del && !active && !is_focused && has_unsent_draft, |d| {
            d.bg(p.warn.opacity(0.06))
        })
        .when(!confirming_del, |d| d.hover(|d| d.bg(p.hover)))
        .when_some(hover_tooltip, |d, (title, body, points, hint)| {
            d.tooltip(move |w, cx| {
                build_info_tooltip(
                    title.clone(),
                    body.clone(),
                    points.clone(),
                    hint.clone(),
                    w,
                    cx,
                )
            })
        })
        .on_click(move |_, window, cx| {
            if is_renaming || confirming_del {
                return;
            }
            chat_open.update(cx, |this, cx| {
                if this.sidebar_click_guarded() {
                    return;
                }
                this.mark_sidebar_user_action();
                this.open_session(pid_open.clone(), sid_open.clone(), engine_open, window, cx);
            });
        })
        .on_key_down(move |ev: &KeyDownEvent, window, cx| {
            if is_renaming {
                return;
            }
            let mods = &ev.keystroke.modifiers;
            if mods.platform || mods.control || mods.alt {
                return;
            }
            let key = ev.keystroke.key.as_str();
            let handled = matches!(
                key,
                "enter" | "space" | "up" | "down" | "home" | "end" | "h" | "a" | "r" | "p" | "backspace" | "delete"
            );
            if !handled {
                return;
            }
            cx.stop_propagation();
            chat_key.update(cx, |this, cx| {
                if this.renaming_session.is_some() {
                    return;
                }
                match key {
                    "enter" | "space" => {
                        this.open_session(pid_key.clone(), sid_key.clone(), eng_key, window, cx);
                    }
                    "up" => {
                        this.focus_adjacent_session_row(&pid_key, &sid_key, -1, window, cx);
                    }
                    "down" => {
                        this.focus_adjacent_session_row(&pid_key, &sid_key, 1, window, cx);
                    }
                    "home" => {
                        this.focus_edge_session_row(true, window, cx);
                    }
                    "end" => {
                        this.focus_edge_session_row(false, window, cx);
                    }
                    "h" => {
                        if this.is_snoozed(&pid_key, &sid_key) {
                            this.snooze_chat(pid_key.clone(), sid_key.clone(), None, window, cx);
                        } else {
                            this.open_snooze_picker(pid_key.clone(), sid_key.clone(), cx);
                        }
                    }
                    "a" => {
                        let archived = this.is_archived(&pid_key, &sid_key);
                        this.archive_chat(pid_key.clone(), sid_key.clone(), !archived, window, cx);
                    }
                    "r" => {
                        this.begin_rename_session(pid_key.clone(), sid_key.clone(), window, cx);
                    }
                    "p" => {
                        this.toggle_pin_chat(pid_key.clone(), sid_key.clone(), cx);
                    }
                    "backspace" | "delete" => {
                        let already_armed = this
                            .confirm_delete_chat
                            .as_ref()
                            .is_some_and(|(p, s, _, _)| p == &pid_key && s == &sid_key);
                        if already_armed {
                            this.delete_chat(pid_key.clone(), sid_key.clone(), eng_key, window, cx);
                        } else {
                            this.confirm_delete_chat = Some((
                                pid_key.clone(),
                                sid_key.clone(),
                                title_key.clone(),
                                eng_key,
                            ));
                            cx.notify();
                        }
                    }
                    _ => {}
                }
            });
        });

    if let Some(fh) = existing_focus_handle {
        card = card.track_focus(&fh).tab_stop(true).tab_index(0);
    }

    if compact_row {
        let compact_status_dot = if awaiting_approval {
            div()
                .flex_shrink_0()
                .text_size(px(10.5))
                .text_color(p.warn)
                .child("⚠")
                .into_any_element()
        } else if working_elapsed.is_some() {
            div()
                .size(px(6.5))
                .flex_shrink_0()
                .rounded_full()
                .bg(p.accent)
                .into_any_element()
        } else if is_errored {
            div()
                .size(px(6.5))
                .flex_shrink_0()
                .rounded_full()
                .bg(p.bad)
                .into_any_element()
        } else if is_done {
            div()
                .flex_shrink_0()
                .text_size(px(10.5))
                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                .text_color(p.good)
                .child("✓")
                .into_any_element()
        } else if has_unsent_draft {
            div()
                .size(px(6.0))
                .flex_shrink_0()
                .rounded_full()
                .bg(p.warn)
                .into_any_element()
        } else if show_project_header {
            h_flex()
                .size(px(15.0))
                .flex_shrink_0()
                .rounded(crate::design::radius::XS)
                .items_center()
                .justify_center()
                .bg(badge_bg)
                .text_color(badge_fg)
                .text_size(px(8.0))
                .font_weight(gpui_kit::FontWeight::BOLD)
                .child(monogram.clone())
                .into_any_element()
        } else {
            div()
                .size(px(5.0))
                .flex_shrink_0()
                .rounded_full()
                .bg(if active {
                    p.accent.opacity(0.85)
                } else {
                    p.muted.opacity(0.32)
                })
                .into_any_element()
        };

        let compact_right = if awaiting_approval {
            div()
                .flex_shrink_0()
                .text_size(px(10.5))
                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                .text_color(p.warn)
                .child("Approve")
                .into_any_element()
        } else if let Some(elapsed) = working_elapsed.clone() {
            div()
                .flex_shrink_0()
                .font_family(crate::design::font::mono())
                .text_size(px(10.5))
                .font_weight(gpui_kit::FontWeight::MEDIUM)
                .text_color(p.accent)
                .child(elapsed)
                .into_any_element()
        } else if row_opts.show_time {
            if let Some(t) = rel_time.clone() {
                div()
                    .flex_shrink_0()
                    .text_size(px(10.5))
                    .text_color(p.muted.opacity(0.82))
                    .child(t)
                    .into_any_element()
            } else {
                div().into_any_element()
            }
        } else {
            div().into_any_element()
        };

        let hover_bg = if active { p.selected } else { p.bg };
        let wt_compact = row_opts.show_worktree.then(|| worktree_badge.clone()).flatten();
        let pr_compact = row_opts.show_pr.then(|| pr_watch_badge.clone()).flatten();
        let model_compact = row_opts
            .show_model
            .then(|| s.model_name.clone())
            .flatten()
            .filter(|m| !m.is_empty());

        let pid_p = s.project_id.clone();
        let sid_p = s.id.clone();
        let pid_sn = s.project_id.clone();
        let sid_sn = s.id.clone();
        let pid_a = s.project_id.clone();
        let sid_a = s.id.clone();
        let pid_d = s.project_id.clone();
        let sid_d = s.id.clone();
        let title_d = display_title.clone();
        let eng_d = s.engine;
        let ce_pin = chat_ent.clone();
        let ce_sn = chat_ent.clone();
        let ce_arc = chat_ent.clone();
        let ce_del = chat_ent.clone();

        card = card
            .child(
                h_flex()
                    .w_full()
                    .items_center()
                    .justify_between()
                    .gap_1p5()
                    .child(
                        h_flex()
                            .flex_1()
                            .min_w_0()
                            .items_center()
                            .gap_1p5()
                            .child(compact_status_dot)
                            .when(row_opts.show_isolation, |row| {
                                row.child(render_isolation_icon(
                                    SharedString::from(format!("{id_prefix}-iso-c-{idx}")),
                                    s.isolation,
                                    p,
                                ))
                            })
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_size(px(12.5))
                                    .line_height(px(17.0))
                                    .text_color(if active {
                                        p.text
                                    } else {
                                        p.text.opacity(0.88)
                                    })
                                    .font_weight(if active {
                                        gpui_kit::FontWeight::SEMIBOLD
                                    } else {
                                        gpui_kit::FontWeight::NORMAL
                                    })
                                    .truncate()
                                    .child(display_title.clone()),
                            )
                            .when_some(wt_compact, |row, br| {
                                let short_br = br.strip_prefix("as/").unwrap_or(&br).to_string();
                                row.child(
                                    div()
                                        .flex_shrink_0()
                                        .max_w(px(64.0))
                                        .px_1()
                                        .rounded(crate::design::radius::XS)
                                        .bg(p.accent.opacity(0.10))
                                        .font_family(crate::design::font::mono())
                                        .text_size(px(9.5))
                                        .text_color(p.accent)
                                        .truncate()
                                        .child(short_br),
                                )
                            })
                            .when_some(pr_compact, |row, watch| {
                                let dot_color = super::git_modals::pr_watch_color(&watch, p);
                                row.child(
                                    h_flex()
                                        .flex_shrink_0()
                                        .items_center()
                                        .gap(px(3.0))
                                        .px_1()
                                        .rounded(crate::design::radius::XS)
                                        .bg(dot_color.opacity(0.12))
                                        .font_family(crate::design::font::mono())
                                        .text_size(px(9.5))
                                        .text_color(dot_color)
                                        .child(div().size(px(5.0)).rounded_full().bg(dot_color))
                                        .child(format!("#{}", watch.pr_number)),
                                )
                            })
                            .when_some(model_compact, |row, m| {
                                row.child(
                                    div()
                                        .flex_shrink_0()
                                        .max_w(px(72.0))
                                        .text_size(px(10.0))
                                        .text_color(p.muted.opacity(0.75))
                                        .truncate()
                                        .child(m),
                                )
                            }),
                    )
                    .child(compact_right),
            )
            .when(is_hovered || is_focused, |card| {
                card.child(
                    h_flex()
                        .absolute()
                        .right_1()
                        .top(px(2.0))
                        .bottom(px(2.0))
                        .px_1()
                        .gap(px(1.0))
                        .items_center()
                        .rounded(crate::design::radius::SM)
                        .bg(hover_bg)
                        .when(!is_archived, |row| {
                            row.child(
                                Button::new(SharedString::from(format!("{id_prefix}-c-pin-{idx}")))
                                    .ghost()
                                    .xsmall()
                                    .icon(if is_pinned {
                                        IconName::PinOff
                                    } else {
                                        IconName::Pin
                                    })
                                    .tooltip(if is_pinned { "Unpin (p)" } else { "Pin (p)" })
                                    .on_click(move |_, _, cx| {
                                        cx.stop_propagation();
                                        ce_pin.update(cx, |this, cx| {
                                            if !this.sidebar_click_guarded() {
                                                this.toggle_pin_chat(
                                                    pid_p.clone(),
                                                    sid_p.clone(),
                                                    cx,
                                                );
                                            }
                                        });
                                    }),
                            )
                        })
                        .when(!is_archived, |row| {
                            row.child(
                                Button::new(SharedString::from(format!(
                                    "{id_prefix}-c-snooze-{idx}"
                                )))
                                .ghost()
                                .xsmall()
                                .icon(IconName::Clock)
                                .tooltip(if is_snoozed {
                                    "Wake / unsnooze (h)"
                                } else {
                                    "Snooze (h)"
                                })
                                .on_click(move |_, window, cx| {
                                    cx.stop_propagation();
                                    ce_sn.update(cx, |this, cx| {
                                        if this.sidebar_click_guarded() {
                                            return;
                                        }
                                        if is_snoozed {
                                            this.snooze_chat(
                                                pid_sn.clone(),
                                                sid_sn.clone(),
                                                None,
                                                window,
                                                cx,
                                            );
                                        } else {
                                            this.open_snooze_picker(
                                                pid_sn.clone(),
                                                sid_sn.clone(),
                                                cx,
                                            );
                                        }
                                    });
                                }),
                            )
                        })
                        .child(
                            Button::new(SharedString::from(format!("{id_prefix}-c-arch-{idx}")))
                                .ghost()
                                .xsmall()
                                .icon(if is_archived {
                                    IconName::ArchiveRestore
                                } else {
                                    IconName::Archive
                                })
                                .tooltip(if is_archived {
                                    "Restore (a)"
                                } else {
                                    "Archive (a)"
                                })
                                .on_click(move |_, window, cx| {
                                    cx.stop_propagation();
                                    ce_arc.update(cx, |this, cx| {
                                        if !this.sidebar_click_guarded() {
                                            this.archive_chat(
                                                pid_a.clone(),
                                                sid_a.clone(),
                                                !is_archived,
                                                window,
                                                cx,
                                            );
                                        }
                                    });
                                }),
                        )
                        .child(
                            Button::new(SharedString::from(format!("{id_prefix}-c-del-{idx}")))
                                .ghost()
                                .xsmall()
                                .icon(IconName::Trash)
                                .tooltip("Delete chat")
                                .on_click(move |_, _, cx| {
                                    cx.stop_propagation();
                                    ce_del.update(cx, |this, cx| {
                                        if !this.sidebar_click_guarded() {
                                            this.confirm_delete_chat = Some((
                                                pid_d.clone(),
                                                sid_d.clone(),
                                                title_d.clone(),
                                                eng_d,
                                            ));
                                            cx.notify();
                                        }
                                    });
                                }),
                        ),
                )
            });
    } else {
        // Comfortable multi-line layout (or inline rename / delete confirmation / search excerpt)
        let status_right = if awaiting_approval {
            h_flex()
                .flex_shrink_0()
                .items_center()
                .gap_1()
                .child(
                    div()
                        .text_xs()
                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                        .text_color(p.warn)
                        .child("⚠ Approval"),
                )
                .into_any_element()
        } else if let Some(elapsed) = working_elapsed.clone() {
            h_flex()
                .flex_shrink_0()
                .items_center()
                .gap_1()
                .child(div().size(px(6.0)).rounded_full().bg(p.accent))
                .child(
                    div()
                        .text_xs()
                        .font_weight(gpui_kit::FontWeight::MEDIUM)
                        .text_color(p.accent)
                        .child(if show_project_header {
                            format!("Working {elapsed}")
                        } else {
                            elapsed
                        }),
                )
                .into_any_element()
        } else if is_errored {
            div()
                .flex_shrink_0()
                .text_xs()
                .font_weight(gpui_kit::FontWeight::MEDIUM)
                .text_color(p.bad)
                .child("✕ Error")
                .into_any_element()
        } else if is_done {
            div()
                .flex_shrink_0()
                .text_xs()
                .font_weight(gpui_kit::FontWeight::MEDIUM)
                .text_color(p.good)
                .child(if show_project_header { "✓ Done" } else { "✓" })
                .into_any_element()
        } else if row_opts.show_time {
            if let Some(t) = rel_time.clone() {
                div()
                    .flex_shrink_0()
                    .text_size(px(11.0))
                    .text_color(p.muted.opacity(0.85))
                    .child(t)
                    .into_any_element()
            } else {
                div().into_any_element()
            }
        } else {
            div().into_any_element()
        };

        let pid_p = s.project_id.clone();
        let sid_p = s.id.clone();
        let pid_r = s.project_id.clone();
        let sid_r = s.id.clone();
        let pid_sn = s.project_id.clone();
        let sid_sn = s.id.clone();
        let pid_a = s.project_id.clone();
        let sid_a = s.id.clone();
        let pid_d = s.project_id.clone();
        let sid_d = s.id.clone();
        let pid_del_yes = s.project_id.clone();
        let sid_del_yes = s.id.clone();
        let title_d = display_title.clone();
        let eng_d = s.engine;
        let ce_ref = chat_ent.clone();
        let ce_pin = chat_ent.clone();
        let ce_ren = chat_ent.clone();
        let ce_sn = chat_ent.clone();
        let ce_arc = chat_ent.clone();
        let ce_del = chat_ent.clone();
        let ce_del_yes = chat_ent.clone();
        let ce_del_no = chat_ent.clone();

        if show_project_header {
            card = card
                .child(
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
                                    h_flex()
                                        .size(px(16.0))
                                        .flex_shrink_0()
                                        .rounded(crate::design::radius::XS)
                                        .items_center()
                                        .justify_center()
                                        .bg(badge_bg)
                                        .text_color(badge_fg)
                                        .text_size(px(8.5))
                                        .font_weight(gpui_kit::FontWeight::BOLD)
                                        .child(monogram),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .text_size(px(11.0))
                                        .font_weight(gpui_kit::FontWeight::MEDIUM)
                                        .text_color(p.muted)
                                        .truncate()
                                        .child(s.project_name.clone()),
                                ),
                        )
                        .child(status_right),
                )
                .child(if let Some(input) = rename_input {
                    div()
                        .id(SharedString::from(format!("{id_prefix}-rename-{idx}")))
                        .w_full()
                        .on_click(|_, _, cx| cx.stop_propagation())
                        .on_key_down(|_, _, cx| cx.stop_propagation())
                        .child(Input::new(&input).small())
                        .into_any_element()
                } else {
                    div()
                        .w_full()
                        .text_sm()
                        .line_height(px(18.0))
                        .truncate()
                        .text_color(if active { p.text } else { p.text.opacity(0.92) })
                        .font_weight(if active {
                            gpui_kit::FontWeight::SEMIBOLD
                        } else {
                            gpui_kit::FontWeight::MEDIUM
                        })
                        .child(display_title.clone())
                        .into_any_element()
                });
        } else {
            card = card.child(
                h_flex()
                    .w_full()
                    .items_start()
                    .justify_between()
                    .gap_2()
                    .child(if let Some(input) = rename_input {
                        div()
                            .id(SharedString::from(format!("{id_prefix}-rename-g-{idx}")))
                            .flex_1()
                            .min_w_0()
                            .on_click(|_, _, cx| cx.stop_propagation())
                            .on_key_down(|_, _, cx| cx.stop_propagation())
                            .child(Input::new(&input).small())
                            .into_any_element()
                    } else {
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_sm()
                            .line_height(px(18.0))
                            .text_color(if active { p.text } else { p.text.opacity(0.92) })
                            .font_weight(if active {
                                gpui_kit::FontWeight::SEMIBOLD
                            } else {
                                gpui_kit::FontWeight::MEDIUM
                            })
                            .truncate()
                            .child(display_title.clone())
                            .into_any_element()
                    })
                    .child(status_right),
            );
        }

        if let Some(hit) = search_hit {
            let role_lbl = match hit.role.as_str() {
                "user" => "You",
                "assistant" => "Assistant",
                "tool" => "Tool",
                "summary" => "Summary",
                _ => "Match",
            };
            let count_suffix = if hit.match_count > 1 {
                format!(" ({})", hit.match_count)
            } else {
                String::new()
            };
            card = card.child(
                div()
                    .w_full()
                    .px_1p5()
                    .py(px(2.0))
                    .rounded(px(4.0))
                    .bg(p.accent.opacity(0.09))
                    .text_size(px(11.0))
                    .line_height(px(14.0))
                    .max_h(px(18.0))
                    .overflow_hidden()
                    .truncate()
                    .text_color(p.muted)
                    .child(format!("{role_lbl}{count_suffix}: {}", hit.snippet)),
            );
        }

        // Footer row: isolation + badges + metadata + hover/focus actions (or delete confirmation)
        card = card.child(if confirming_del {
            h_flex()
                .id(SharedString::from(format!("{id_prefix}-del-bar-{idx}")))
                .w_full()
                .h(px(20.0))
                .items_center()
                .justify_between()
                .gap_1p5()
                .on_click(|_, _, cx| cx.stop_propagation())
                .child(
                    div()
                        .text_xs()
                        .font_weight(gpui_kit::FontWeight::MEDIUM)
                        .text_color(p.bad)
                        .truncate()
                        .child(if has_worktree {
                            "Delete chat & worktree?"
                        } else {
                            "Delete this chat?"
                        }),
                )
                .child(
                    h_flex()
                        .flex_shrink_0()
                        .gap_1()
                        .items_center()
                        .child(
                            Button::new(SharedString::from(format!(
                                "{id_prefix}-confirm-del-{idx}"
                            )))
                            .danger()
                            .xsmall()
                            .label("Delete")
                            .on_click(move |_, window, cx| {
                                cx.stop_propagation();
                                ce_del_yes.update(cx, |this, cx| {
                                    this.delete_chat(
                                        pid_del_yes.clone(),
                                        sid_del_yes.clone(),
                                        eng_d,
                                        window,
                                        cx,
                                    );
                                });
                            }),
                        )
                        .child(
                            Button::new(SharedString::from(format!(
                                "{id_prefix}-cancel-del-{idx}"
                            )))
                            .ghost()
                            .xsmall()
                            .label("Cancel")
                            .on_click(move |_, _, cx| {
                                cx.stop_propagation();
                                ce_del_no.update(cx, |this, cx| {
                                    this.confirm_delete_chat = None;
                                    cx.notify();
                                });
                            }),
                        ),
                )
                .into_any_element()
        } else {
            h_flex()
                .w_full()
                .h(px(20.0))
                .items_center()
                .justify_between()
                .gap_1()
                .child(
                    h_flex()
                        .flex_1()
                        .min_w_0()
                        .items_center()
                        .gap_1p5()
                        .when(row_opts.show_isolation, |row| {
                            row.child(render_isolation_icon(
                                SharedString::from(format!("{id_prefix}-iso-{idx}")),
                                s.isolation,
                                p,
                            ))
                        })
                        .when(has_unsent_draft, |row| {
                            row.child(
                                h_flex()
                                    .flex_shrink_0()
                                    .items_center()
                                    .gap(px(2.5))
                                    .px_1()
                                    .py(px(0.5))
                                    .rounded(crate::design::radius::XS)
                                    .bg(p.warn.opacity(0.16))
                                    .text_size(px(9.5))
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .text_color(p.warn)
                                    .child(
                                        Icon::new(IconName::SquarePen)
                                            .size(px(9.0))
                                            .text_color(p.warn),
                                    )
                                    .child("Draft"),
                            )
                        })
                        .when(show_harness_badge, |row| {
                            row.child(
                                div()
                                    .flex_shrink_0()
                                    .px_1()
                                    .py(px(0.5))
                                    .rounded(crate::design::radius::XS)
                                    .bg(if harness_is_sub {
                                        p.accent.opacity(0.11)
                                    } else {
                                        p.chip
                                    })
                                    .text_size(px(9.5))
                                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                                    .text_color(if harness_is_sub { p.accent } else { p.muted })
                                    .child(harness_badge_label),
                            )
                        })
                        .when(row_opts.show_worktree, |row| {
                            row.when_some(worktree_badge, |row, br| {
                                let short_br = br.strip_prefix("as/").unwrap_or(&br).to_string();
                                row.child(
                                    div()
                                        .id(SharedString::from(format!("{id_prefix}-wt-{idx}")))
                                        .flex_shrink_0()
                                        .max_w(px(108.0))
                                        .px_1()
                                        .py(px(0.5))
                                        .rounded(crate::design::radius::XS)
                                        .bg(p.accent.opacity(0.11))
                                        .text_size(px(9.5))
                                        .font_weight(gpui_kit::FontWeight::MEDIUM)
                                        .text_color(p.accent)
                                        .truncate()
                                        .tooltip(move |w, cx| {
                                            Tooltip::new(format!("Git worktree branch: {br}"))
                                                .build(w, cx)
                                        })
                                        .child(format!("⎇ {short_br}")),
                                )
                            })
                        })
                        .when(row_opts.show_pr, |row| {
                            row.when_some(pr_watch_badge, |row, watch| {
                                let dot_color = super::git_modals::pr_watch_color(&watch, p);
                                let badge_tip = format!(
                                    "Watching PR #{}: {} ({})",
                                    watch.pr_number,
                                    watch.pr_title,
                                    watch.badge_label()
                                );
                                row.child(
                                    h_flex()
                                        .id(SharedString::from(format!("{id_prefix}-pr-{idx}")))
                                        .flex_shrink_0()
                                        .items_center()
                                        .gap_1()
                                        .px_1()
                                        .py(px(0.5))
                                        .rounded(crate::design::radius::XS)
                                        .bg(dot_color.opacity(0.11))
                                        .text_size(px(9.5))
                                        .font_weight(gpui_kit::FontWeight::MEDIUM)
                                        .text_color(dot_color)
                                        .tooltip(move |w, cx| {
                                            Tooltip::new(badge_tip.clone()).build(w, cx)
                                        })
                                        .child(
                                            div()
                                                .size(px(5.5))
                                                .rounded_full()
                                                .bg(dot_color),
                                        )
                                        .child(format!("#{}", watch.pr_number)),
                                )
                            })
                        })
                        .when(row_opts.show_model, |row| {
                            let meta_label = if !footer_meta.is_empty() {
                                Some(footer_meta)
                            } else if !show_harness_badge {
                                Some(harness_badge_label.to_string())
                            } else {
                                None
                            };
                            row.when_some(meta_label, |row, label| {
                                row.child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .text_size(px(11.0))
                                        .text_color(p.muted.opacity(0.82))
                                        .truncate()
                                        .child(label),
                                )
                            })
                        }),
                )
                .when(show_row_actions, |row| {
                    row.child(
                        h_flex()
                            .flex_shrink_0()
                            .gap_0p5()
                            .items_center()
                            .when(!active, |row| {
                                row.child(
                                    Button::new(SharedString::from(format!(
                                        "{id_prefix}-ref-{idx}"
                                    )))
                                    .ghost()
                                    .xsmall()
                                    .icon(IconName::Link2)
                                    .tooltip("Reference thread in current chat (or drag into chat)")
                                    .on_click(move |_, _, cx| {
                                        cx.stop_propagation();
                                        ce_ref.update(cx, |this, cx| {
                                            this.attach_referenced_thread(click_ref.clone(), cx);
                                        });
                                    }),
                                )
                            })
                            .when(!is_archived, |row| {
                                row.child(
                                    Button::new(SharedString::from(format!(
                                        "{id_prefix}-pin-{idx}"
                                    )))
                                    .ghost()
                                    .xsmall()
                                    .icon(if is_pinned {
                                        IconName::PinOff
                                    } else {
                                        IconName::Pin
                                    })
                                    .tooltip(if is_pinned {
                                        "Unpin thread (p)"
                                    } else {
                                        "Pin thread to top (p)"
                                    })
                                    .on_click(move |_, _, cx| {
                                        cx.stop_propagation();
                                        ce_pin.update(cx, |this, cx| {
                                            if !this.sidebar_click_guarded() {
                                                this.toggle_pin_chat(
                                                    pid_p.clone(),
                                                    sid_p.clone(),
                                                    cx,
                                                );
                                            }
                                        });
                                    }),
                                )
                            })
                            .child(
                                Button::new(SharedString::from(format!(
                                    "{id_prefix}-ren-{idx}"
                                )))
                                .ghost()
                                .xsmall()
                                .icon(IconName::Pencil)
                                .tooltip("Rename thread (⌘⇧U)")
                                .on_click(move |_, window, cx| {
                                    cx.stop_propagation();
                                    ce_ren.update(cx, |this, cx| {
                                        if !this.sidebar_click_guarded() {
                                            this.begin_rename_session(
                                                pid_r.clone(),
                                                sid_r.clone(),
                                                window,
                                                cx,
                                            );
                                        }
                                    });
                                }),
                            )
                            .when(!is_archived, |row| {
                                row.child(
                                    Button::new(SharedString::from(format!(
                                        "{id_prefix}-snooze-{idx}"
                                    )))
                                    .ghost()
                                    .xsmall()
                                    .icon(IconName::Clock)
                                    .tooltip(if is_snoozed {
                                        "Wake thread back to Active (h)"
                                    } else {
                                        "Snooze thread (h)"
                                    })
                                    .on_click(move |_, window, cx| {
                                        cx.stop_propagation();
                                        ce_sn.update(cx, |this, cx| {
                                            if this.sidebar_click_guarded() {
                                                return;
                                            }
                                            if is_snoozed {
                                                this.snooze_chat(
                                                    pid_sn.clone(),
                                                    sid_sn.clone(),
                                                    None,
                                                    window,
                                                    cx,
                                                );
                                            } else {
                                                this.open_snooze_picker(
                                                    pid_sn.clone(),
                                                    sid_sn.clone(),
                                                    cx,
                                                );
                                            }
                                        });
                                    }),
                                )
                            })
                            .child(
                                Button::new(SharedString::from(format!(
                                    "{id_prefix}-arc-{idx}"
                                )))
                                .ghost()
                                .xsmall()
                                .icon(if is_archived {
                                    IconName::ArchiveRestore
                                } else {
                                    IconName::Archive
                                })
                                .tooltip(if is_archived {
                                    "Restore chat to active list"
                                } else {
                                    "Archive chat"
                                })
                                .on_click(move |_, window, cx| {
                                    cx.stop_propagation();
                                    ce_arc.update(cx, |this, cx| {
                                        if !this.sidebar_click_guarded() {
                                            this.archive_chat(
                                                pid_a.clone(),
                                                sid_a.clone(),
                                                !is_archived,
                                                window,
                                                cx,
                                            );
                                        }
                                    });
                                }),
                            )
                            .child(
                                Button::new(SharedString::from(format!(
                                    "{id_prefix}-del-{idx}"
                                )))
                                .ghost()
                                .xsmall()
                                .icon(IconName::Trash)
                                .tooltip("Delete chat")
                                .on_click(move |_, _, cx| {
                                    cx.stop_propagation();
                                    ce_del.update(cx, |this, cx| {
                                        if !this.sidebar_click_guarded() {
                                            this.confirm_delete_chat = Some((
                                                pid_d.clone(),
                                                sid_d.clone(),
                                                title_d.clone(),
                                                eng_d,
                                            ));
                                            cx.notify();
                                        }
                                    });
                                }),
                            ),
                    )
                })
                .into_any_element()
        });
    }

    let left_pad = if in_group { 6.0 } else { 0.0 } + (depth.min(3) as f32) * 10.0;
    let mut wrap = h_flex()
        .flex_shrink_0()
        .w_full()
        .when(left_pad > 0.0, |row| row.pl(px(left_pad)))
        .when(depth > 0, |row| {
            row.gap_1p5().items_stretch().child(
                div()
                    .w(px(2.0))
                    .my_1()
                    .rounded_full()
                    .bg(if active { p.accent } else { p.line }),
            )
        })
        .child(card);

    if let Some(h) = fixed_height {
        wrap = wrap.h(h).pb(px(3.0)).overflow_hidden();
    } else if id_prefix == "vsession" {
        wrap = wrap.pb(px(4.0));
    }
    wrap.into_any_element()
}

pub(super) struct SidebarListView {
    chat: WeakEntity<ChatWindow>,
    snapshot: Rc<RefCell<SidebarListSnapshot>>,
    scroll_handle: UniformListScrollHandle,
    hovered_session: Option<(String, String)>,
    _chat_obs: Subscription,
}

impl SidebarListView {
    pub(super) fn new(
        chat: Entity<ChatWindow>,
        snapshot: Rc<RefCell<SidebarListSnapshot>>,
        cx: &mut Context<Self>,
    ) -> Self {
        let obs = cx.observe(&chat, |_, _, cx| cx.notify());
        Self {
            chat: chat.downgrade(),
            snapshot,
            scroll_handle: UniformListScrollHandle::new(),
            hovered_session: None,
            _chat_obs: obs,
        }
    }

    /// Scrolls the virtualized `uniform_list` to ensure `(project_id, session_id)` is mounted and
    /// visible before keyboard navigation focuses its `FocusHandle`.
    pub(super) fn scroll_to_session(&self, project_id: &str, session_id: &str) {
        let idx = self.snapshot.borrow().items.iter().position(|item| {
            matches!(
                item,
                SidebarVirtualItem::Session { session, .. }
                    if session.project_id == project_id && session.id == session_id
            )
        });
        if let Some(i) = idx {
            self.scroll_handle
                .scroll_to_item(i, gpui_kit::ScrollStrategy::Nearest);
        }
    }

    fn uniform_row_height(snap: &SidebarListSnapshot) -> Option<Pixels> {
        let compact = snap.theme_cfg.sidebar_density == crate::theme::SidebarDensity::Compact;
        if snap.group_by_project {
            Some(if compact { px(36.0) } else { px(58.0) })
        } else if !snap.search_empty {
            Some(px(94.0))
        } else {
            None
        }
    }

    fn render_virtual_item(
        &self,
        idx: usize,
        item: &SidebarVirtualItem,
        chat_ent: &Entity<ChatWindow>,
        snap: &SidebarListSnapshot,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui_kit::AnyElement {
        let Some(p) = snap.palette else {
            return div().into_any_element();
        };
        let fixed_height = Self::uniform_row_height(snap);
        match item {
            SidebarVirtualItem::ProjectHeader {
                group_idx,
                project_id,
                project_name,
                count,
                is_collapsed,
                has_waiting_approval,
                has_busy,
                folder,
            } => {
                let gi = *group_idx;
                let monogram = project_monogram(project_name);
                let (badge_bg, badge_fg) = project_badge_colors(project_id, snap.is_dark);
                let pid_toggle = project_id.clone();
                let pid_new = project_id.clone();
                let new_tip = format!("New chat in {project_name}");
                let proj_hdr_grp: SharedString = format!("proj-hdr-{gi}").into();
                let chat_toggle = chat_ent.clone();
                let chat_new = chat_ent.clone();
                let header = h_flex()
                    .group(proj_hdr_grp.clone())
                    .w_full()
                    .items_center()
                    .justify_between()
                    .gap_1()
                    .px_1p5()
                    .py(px(3.0))
                    .rounded(crate::design::radius::SM)
                    .hover(|d| d.bg(p.hover))
                    .child(
                        h_flex()
                            .id(("proj-group-hdr", gi))
                            .flex_1()
                            .min_w_0()
                            .cursor_pointer()
                            .items_center()
                            .gap_1p5()
                            .on_click(move |_, _, cx| {
                                chat_toggle.update(cx, |this, cx| {
                                    this.mark_sidebar_user_action();
                                    if !this.collapsed_projects.remove(&pid_toggle) {
                                        this.collapsed_projects.insert(pid_toggle.clone());
                                    }
                                    cx.notify();
                                });
                            })
                            .child(
                                Icon::new(if *is_collapsed {
                                    IconName::ChevronRight
                                } else {
                                    IconName::ChevronDown
                                })
                                .size(px(11.0))
                                .flex_shrink_0()
                                .text_color(p.muted.opacity(0.8)),
                            )
                            .child(
                                h_flex()
                                    .size(px(16.0))
                                    .flex_shrink_0()
                                    .rounded(crate::design::radius::XS)
                                    .items_center()
                                    .justify_center()
                                    .bg(badge_bg)
                                    .text_color(badge_fg)
                                    .text_size(px(8.5))
                                    .font_weight(gpui_kit::FontWeight::BOLD)
                                    .child(monogram),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_xs()
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .text_color(p.text.opacity(0.86))
                                    .truncate()
                                    .child(project_name.clone()),
                            )
                            .when(*is_collapsed && *has_waiting_approval, |row| {
                                row.child(
                                    div()
                                        .flex_shrink_0()
                                        .text_size(px(10.5))
                                        .text_color(p.warn)
                                        .child("⚠"),
                                )
                            })
                            .when(
                                *is_collapsed && !*has_waiting_approval && *has_busy,
                                |row| {
                                    row.child(
                                        div()
                                            .size(px(6.0))
                                            .flex_shrink_0()
                                            .rounded_full()
                                            .bg(p.accent),
                                    )
                                },
                            )
                            .when(*is_collapsed && *count > 0, |row| {
                                row.child(
                                    div()
                                        .flex_shrink_0()
                                        .text_size(px(10.5))
                                        .text_color(p.muted)
                                        .child(format!("{count}")),
                                )
                            }),
                    )
                    .when_some(folder.clone(), |row, folder| {
                        let tip = format!("Open {} in Finder", folder.display());
                        let grp_open = proj_hdr_grp.clone();
                        row.child(
                            div()
                                .flex_shrink_0()
                                .opacity(0.0)
                                .group_hover(grp_open, |s| s.opacity(1.0))
                                .child(
                                    Button::new(("proj-group-open", gi))
                                        .ghost()
                                        .xsmall()
                                        .icon(IconName::FolderOpen)
                                        .tooltip(tip)
                                        .on_click(move |_, _, _| {
                                            open_folder_in_file_manager(&folder);
                                        }),
                                ),
                        )
                    })
                    .child(
                        div()
                            .flex_shrink_0()
                            .opacity(0.55)
                            .group_hover(proj_hdr_grp, |s| s.opacity(1.0))
                            .child(
                                Button::new(("proj-group-new", gi))
                                    .ghost()
                                    .xsmall()
                                    .icon(IconName::Plus)
                                    .tooltip(new_tip)
                                    .on_click(move |_, window, cx| {
                                        chat_new.update(cx, |this, cx| {
                                            this.collapsed_projects.remove(&pid_new);
                                            this.start_new_chat_in_project(
                                                pid_new.clone(),
                                                window,
                                                cx,
                                            );
                                        });
                                    }),
                            ),
                    );
                let mut slot = h_flex().w_full().items_end().pb(px(3.0));
                if let Some(h) = fixed_height {
                    slot = slot.h(h);
                }
                slot.child(header).into_any_element()
            }
            SidebarVirtualItem::ProjectDraft {
                isolation,
                draft_model,
            } => {
                let card = v_flex()
                    .flex_1()
                    .min_w_0()
                    .px_2p5()
                    .py_1p5()
                    .gap_0p5()
                    .rounded(crate::design::radius::MD)
                    .border_1()
                    .border_color(p.accent.opacity(0.55))
                    .bg(p.selected)
                    .child(
                        h_flex()
                            .w_full()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .child("New chat"),
                            )
                            .child(div().text_xs().text_color(p.accent).child("Draft")),
                    )
                    .child(
                        h_flex()
                            .items_center()
                            .gap_1p5()
                            .child(render_isolation_icon("draft-iso-grp", *isolation, p))
                            .when_some(draft_model.clone(), |row, model| {
                                row.child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .text_xs()
                                        .text_color(p.muted)
                                        .truncate()
                                        .child(model),
                                )
                            }),
                    );
                let mut slot = h_flex().w_full().pl(px(6.0)).pb(px(3.0));
                if let Some(h) = fixed_height {
                    slot = slot.h(h).overflow_hidden();
                }
                slot.child(card).into_any_element()
            }
            SidebarVirtualItem::Session {
                session,
                depth,
                show_project_header,
                in_group,
            } => {
                let is_hovered = self
                    .hovered_session
                    .as_ref()
                    .is_some_and(|(hp, hs)| hp == &session.project_id && hs == &session.id);
                let pid_hover = session.project_id.clone();
                let sid_hover = session.id.clone();
                let on_hover = cx.listener(move |this, hovered: &bool, _, cx| {
                    let target = (pid_hover.clone(), sid_hover.clone());
                    if *hovered {
                        if this.hovered_session.as_ref() != Some(&target) {
                            this.hovered_session = Some(target);
                            cx.notify();
                        }
                    } else if this.hovered_session.as_ref() == Some(&target) {
                        this.hovered_session = None;
                        cx.notify();
                    }
                });
                render_shared_session_row(
                    SessionRowArgs {
                        idx,
                        id_prefix: "vsession",
                        s: session,
                        depth: *depth,
                        is_archived: false,
                        show_project_header: *show_project_header,
                        search_empty: snap.search_empty,
                        any_subscription_session: snap.any_subscription_session,
                        is_hovered,
                        in_group: *in_group,
                        fixed_height,
                        active_subagents: &snap.active_subagents,
                        active_pr_watches: &snap.active_pr_watches,
                        chat_titles: &snap.chat_titles,
                        theme_cfg: &snap.theme_cfg,
                        p,
                        is_dark: snap.is_dark,
                    },
                    chat_ent,
                    on_hover,
                    window,
                    cx,
                )
            }
        }
    }
}

impl Render for SidebarListView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let item_count = self.snapshot.borrow().items.len();
        uniform_list(
            "chat-list-virtual",
            item_count,
            cx.processor(move |this, range: Range<usize>, window, cx| {
                let Some(chat_ent) = this.chat.upgrade() else {
                    return Vec::new();
                };
                let snap = this.snapshot.borrow();
                if snap.palette.is_none() {
                    return Vec::new();
                }
                range
                    .filter_map(|i| {
                        let item = snap.items.get(i)?;
                        Some(this.render_virtual_item(i, item, &chat_ent, &snap, window, cx))
                    })
                    .collect::<Vec<_>>()
            }),
        )
        .size_full()
        .track_scroll(&self.scroll_handle)
    }
}
