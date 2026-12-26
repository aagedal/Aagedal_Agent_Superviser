//! Dedicated isolated GPUI view for the virtualized left-sidebar thread list.
//!
//! In GPUI, scrolling a `uniform_list` calls `cx.notify(window.current_view())` on every scroll
//! tick. Hosting the virtualized thread list in its own child `Entity<SidebarListView>` ensures
//! trackpad scrolling and row hover only re-render the ~10 visible sidebar rows—never re-running
//! `ChatWindow::render()` (Markdown transcript, composer, right Workspace Dock, or Terminal).

use std::cell::RefCell;
use std::collections::HashMap;
use std::ops::Range;
use std::rc::Rc;

use gpui_kit::{Context, Entity, IntoElement, Render, Subscription, UniformListScrollHandle, WeakEntity, Window, div, hsla, px, uniform_list};

use super::*;

#[derive(Default)]
pub(super) struct SidebarListSnapshot {
    pub active_sessions: Vec<(SessionMeta, usize)>,
    pub active_subagents: Rc<HashMap<(String, String), usize>>,
    pub active_pr_watches: Rc<HashMap<String, PrWatchRecord>>,
    pub chat_titles: std::sync::Arc<HashMap<String, String>>,
    pub theme_cfg: Rc<crate::theme::ThemeConfig>,
    pub any_subscription_session: bool,
    pub palette: Option<crate::theme::Palette>,
    pub is_dark: bool,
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
        let idx = self
            .snapshot
            .borrow()
            .active_sessions
            .iter()
            .position(|(s, _)| s.project_id == project_id && s.id == session_id);
        if let Some(i) = idx {
            self.scroll_handle
                .scroll_to_item(i, gpui_kit::ScrollStrategy::Nearest);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn render_virtual_row(
        &self,
        idx: usize,
        s: &SessionMeta,
        depth: usize,
        chat_ent: &Entity<ChatWindow>,
        snap: &SidebarListSnapshot,
        p: crate::theme::Palette,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui_kit::AnyElement {
        let is_dark = snap.is_dark;
        let display_title = if snap.chat_titles.is_empty() {
            s.title.clone()
        } else {
            snap.chat_titles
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
            has_unsent_draft,
            focus_handle,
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
                chat.session_has_unsent_draft(&s.project_id, &s.id),
                chat.session_focus_handles
                    .get(&(s.project_id.clone(), s.id.clone()))
                    .cloned(),
                is_ren,
                is_ren.then(|| chat.rename_session_input.clone()),
                confirming_del,
            )
        };
        let show_harness_badge = s.engine.is_subscription() || snap.any_subscription_session;
        let harness_badge_label = s.engine.short_label();
        let harness_is_sub = s.engine.is_subscription();
        let active_subagent_count = snap
            .active_subagents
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
        let pr_watch_badge = snap
            .active_pr_watches
            .get(&s.id)
            .filter(|w| w.project_id == s.project_id)
            .cloned();
        let is_hovered = self
            .hovered_session
            .as_ref()
            .is_some_and(|(hp, hs)| hp == &s.project_id && hs == &s.id);
        let row_opts = snap.theme_cfg.sidebar_rows;
        let compact_row = snap.theme_cfg.sidebar_density == crate::theme::SidebarDensity::Compact;

        let pid_open = s.project_id.clone();
        let sid_open = s.id.clone();
        let engine_open = s.engine;
        let pid_hover = s.project_id.clone();
        let sid_hover = s.id.clone();
        let pid_drop = s.project_id.clone();
        let sid_drop = s.id.clone();
        let eng_drop = s.engine;
        let chat_open = chat_ent.clone();
        let chat_drop = chat_ent.clone();
        let chat_key = chat_ent.clone();
        let pid_key = s.project_id.clone();
        let sid_key = s.id.clone();
        let eng_key = s.engine;

        let is_focused = focus_handle
            .as_ref()
            .is_some_and(|fh| fh.is_focused(window));
        let show_row_actions = active || is_hovered || is_focused;
        let title_key = display_title.clone();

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
            let hint: SharedString =
                "Click to open · h Snooze · a Archive · p Pin · r Rename · Drop files to attach".into();
            (title, body, points, hint)
        });

        let mut card = v_flex()
            .id(("vsession-row", idx))
            .relative()
            .flex_1()
            .min_w_0()
            .cursor_pointer()
            .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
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
            }))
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
            .when(!compact_row, |d| d.px_2p5().py_2().gap_1())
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
                if confirming_del {
                    return;
                }
                chat_open.update(cx, |this, cx| {
                    if this.sidebar_click_guarded() {
                        return;
                    }
                    this.mark_sidebar_user_action();
                    this.open_session(pid_open.clone(), sid_open.clone(), engine_open, window, cx);
                });
            });

        if let Some(fh) = focus_handle {
            card = card
                .track_focus(&fh)
                .tab_stop(true)
                .tab_index(0)
                .on_key_down(move |ev: &KeyDownEvent, window, cx| {
                    let mods = &ev.keystroke.modifiers;
                    if mods.platform || mods.control || mods.alt {
                        return;
                    }
                    let key = ev.keystroke.key.clone();
                    chat_key.update(cx, |this, cx| {
                        if this.renaming_session.is_some() {
                            return;
                        }
                        match key.as_str() {
                            "enter" | "space" => {
                                cx.stop_propagation();
                                this.open_session(
                                    pid_key.clone(),
                                    sid_key.clone(),
                                    eng_key,
                                    window,
                                    cx,
                                );
                            }
                            "up" => {
                                cx.stop_propagation();
                                this.focus_adjacent_session_row(&pid_key, &sid_key, -1, window, cx);
                            }
                            "down" => {
                                cx.stop_propagation();
                                this.focus_adjacent_session_row(&pid_key, &sid_key, 1, window, cx);
                            }
                            "home" => {
                                cx.stop_propagation();
                                this.focus_edge_session_row(true, window, cx);
                            }
                            "end" => {
                                cx.stop_propagation();
                                this.focus_edge_session_row(false, window, cx);
                            }
                            "h" => {
                                cx.stop_propagation();
                                if this.is_snoozed(&pid_key, &sid_key) {
                                    this.snooze_chat(
                                        pid_key.clone(),
                                        sid_key.clone(),
                                        None,
                                        window,
                                        cx,
                                    );
                                } else {
                                    this.open_snooze_picker(pid_key.clone(), sid_key.clone(), cx);
                                }
                            }
                            "a" => {
                                cx.stop_propagation();
                                let archived = this.is_archived(&pid_key, &sid_key);
                                this.archive_chat(
                                    pid_key.clone(),
                                    sid_key.clone(),
                                    !archived,
                                    window,
                                    cx,
                                );
                            }
                            "r" => {
                                cx.stop_propagation();
                                this.begin_rename_session(
                                    pid_key.clone(),
                                    sid_key.clone(),
                                    window,
                                    cx,
                                );
                            }
                            "p" => {
                                cx.stop_propagation();
                                this.toggle_pin_chat(pid_key.clone(), sid_key.clone(), cx);
                            }
                            "backspace" | "delete" => {
                                cx.stop_propagation();
                                let already_armed = this
                                    .confirm_delete_chat
                                    .as_ref()
                                    .is_some_and(|(p, s, _, e)| {
                                        p == &pid_key && s == &sid_key && *e == eng_key
                                    });
                                if already_armed {
                                    this.delete_chat(
                                        pid_key.clone(),
                                        sid_key.clone(),
                                        eng_key,
                                        window,
                                        cx,
                                    );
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
            } else {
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
                    .child(monogram)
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
            } else if let Some(elapsed) = working_elapsed {
                div()
                    .flex_shrink_0()
                    .font_family(crate::design::font::mono())
                    .text_size(px(10.5))
                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                    .text_color(p.accent)
                    .child(elapsed)
                    .into_any_element()
            } else if row_opts.show_time {
                if let Some(t) = rel_time {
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
            let wt_compact = row_opts.show_worktree.then_some(worktree_badge).flatten();
            let pr_compact = row_opts.show_pr.then_some(pr_watch_badge).flatten();
            let model_compact = row_opts
                .show_model
                .then(|| s.model_name.clone())
                .flatten()
                .filter(|m| !m.is_empty());

            card = card
                .child(if confirming_del {
                    h_flex()
                        .w_full()
                        .items_center()
                        .gap_1p5()
                        .pr(px(116.0))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_size(px(12.0))
                                .line_height(px(17.0))
                                .font_weight(gpui_kit::FontWeight::MEDIUM)
                                .text_color(p.bad)
                                .truncate()
                                .child(if has_worktree {
                                    "Delete + worktree?"
                                } else {
                                    "Delete this chat?"
                                }),
                        )
                        .into_any_element()
                } else {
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
                                    row.child(render_isolation_icon(("vsession-iso-c", idx), s.isolation, p))
                                })
                                .child(if let Some(ref ren) = rename_input {
                                    div()
                                        .id(("vsession-ren-c-wrap", idx))
                                        .flex_1()
                                        .min_w_0()
                                        .on_click(|_, _, cx| cx.stop_propagation())
                                        .child(Input::new(ren).xsmall())
                                        .into_any_element()
                                } else {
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
                                        .child(display_title.clone())
                                        .into_any_element()
                                })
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
                        .child(compact_right)
                        .into_any_element()
                })
                .when(confirming_del, |card| {
                    let pid_confirm = s.project_id.clone();
                    let sid_confirm = s.id.clone();
                    let eng_confirm = s.engine;
                    let ce_confirm = chat_ent.clone();
                    let ce_cancel = chat_ent.clone();
                    card.child(
                        h_flex()
                            .id(("vsession-c-del-bar", idx))
                            .absolute()
                            .right_1()
                            .top(px(2.0))
                            .bottom(px(2.0))
                            .gap_1()
                            .items_center()
                            .on_click(|_, _, cx| cx.stop_propagation())
                            .child(
                                Button::new(("vsession-c-confirm-del", idx))
                                    .danger()
                                    .xsmall()
                                    .label("Delete")
                                    .on_click(move |_, window, cx| {
                                        cx.stop_propagation();
                                        ce_confirm.update(cx, |this, cx| {
                                            this.delete_chat(
                                                pid_confirm.clone(),
                                                sid_confirm.clone(),
                                                eng_confirm,
                                                window,
                                                cx,
                                            );
                                        });
                                    }),
                            )
                            .child(
                                Button::new(("vsession-c-cancel-del", idx))
                                    .ghost()
                                    .xsmall()
                                    .label("Cancel")
                                    .on_click(move |_, _, cx| {
                                        cx.stop_propagation();
                                        ce_cancel.update(cx, |this, cx| {
                                            this.confirm_delete_chat = None;
                                            cx.notify();
                                        });
                                    }),
                            ),
                    )
                })
                .when((is_hovered || is_focused) && !is_renaming && !confirming_del, |card| {
                    let hover_bg = if active { p.selected } else { p.bg };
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
                    let ce_p = chat_ent.clone();
                    let ce_sn = chat_ent.clone();
                    let ce_a = chat_ent.clone();
                    let ce_d = chat_ent.clone();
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
                            .child(
                                Button::new(("vsession-c-pin", idx))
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
                                        ce_p.update(cx, |this, cx| {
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
                            .child(
                                Button::new(("vsession-c-snooze", idx))
                                    .ghost()
                                    .xsmall()
                                    .icon(IconName::Clock)
                                    .tooltip("Snooze (h)")
                                    .on_click(move |_, _, cx| {
                                        cx.stop_propagation();
                                        ce_sn.update(cx, |this, cx| {
                                            if !this.sidebar_click_guarded() {
                                                this.open_snooze_picker(
                                                    pid_sn.clone(),
                                                    sid_sn.clone(),
                                                    cx,
                                                );
                                            }
                                        });
                                    }),
                            )
                            .child(
                                Button::new(("vsession-c-arch", idx))
                                    .ghost()
                                    .xsmall()
                                    .icon(IconName::Archive)
                                    .tooltip("Archive (a)")
                                    .on_click(move |_, window, cx| {
                                        cx.stop_propagation();
                                        ce_a.update(cx, |this, cx| {
                                            if !this.sidebar_click_guarded() {
                                                this.archive_chat(
                                                    pid_a.clone(),
                                                    sid_a.clone(),
                                                    true,
                                                    window,
                                                    cx,
                                                );
                                            }
                                        });
                                    }),
                            )
                            .child(
                                Button::new(("vsession-c-del", idx))
                                    .ghost()
                                    .xsmall()
                                    .icon(IconName::Trash)
                                    .tooltip("Delete chat")
                                    .on_click(move |_, _, cx| {
                                        cx.stop_propagation();
                                        ce_d.update(cx, |this, cx| {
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
            let status_right = if awaiting_approval {
                div()
                    .flex_shrink_0()
                    .text_xs()
                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                    .text_color(p.warn)
                    .child("⚠ Approval")
                    .into_any_element()
            } else if let Some(elapsed) = working_elapsed {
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
                            .child(format!("Working {elapsed}")),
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
                    .child("✓ Done")
                    .into_any_element()
            } else if row_opts.show_time {
                if let Some(t) = rel_time {
                    div()
                        .flex_shrink_0()
                        .text_xs()
                        .text_color(p.muted.opacity(0.85))
                        .child(t)
                        .into_any_element()
                } else {
                    div().into_any_element()
                }
            } else {
                div().into_any_element()
            };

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
                .child(if let Some(ref ren) = rename_input {
                    div()
                        .id(("vsession-ren-wrap", idx))
                        .w_full()
                        .on_click(|_, _, cx| cx.stop_propagation())
                        .child(Input::new(ren).xsmall())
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
                })
                .child(if confirming_del {
                    let pid_confirm = s.project_id.clone();
                    let sid_confirm = s.id.clone();
                    let eng_confirm = s.engine;
                    let ce_confirm = chat_ent.clone();
                    let ce_cancel = chat_ent.clone();
                    h_flex()
                        .id(("vsession-del-bar", idx))
                        .w_full()
                        .h(px(20.0))
                        .items_center()
                        .justify_between()
                        .gap_1p5()
                        .on_click(|_, _, cx| cx.stop_propagation())
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_xs()
                                .font_weight(gpui_kit::FontWeight::MEDIUM)
                                .text_color(p.bad)
                                .truncate()
                                .child(if has_worktree {
                                    "Delete + worktree?"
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
                                    Button::new(("vsession-confirm-del", idx))
                                        .danger()
                                        .xsmall()
                                        .label("Delete")
                                        .on_click(move |_, window, cx| {
                                            cx.stop_propagation();
                                            ce_confirm.update(cx, |this, cx| {
                                                this.delete_chat(
                                                    pid_confirm.clone(),
                                                    sid_confirm.clone(),
                                                    eng_confirm,
                                                    window,
                                                    cx,
                                                );
                                            });
                                        }),
                                )
                                .child(
                                    Button::new(("vsession-cancel-del", idx))
                                        .ghost()
                                        .xsmall()
                                        .label("Cancel")
                                        .on_click(move |_, _, cx| {
                                            cx.stop_propagation();
                                            ce_cancel.update(cx, |this, cx| {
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
                                    row.child(render_isolation_icon(("vsession-iso", idx), s.isolation, p))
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
                                            .text_color(if harness_is_sub {
                                                p.accent
                                            } else {
                                                p.muted
                                            })
                                            .child(harness_badge_label),
                                    )
                                })
                                .when(row_opts.show_worktree, |row| {
                                    row.when_some(worktree_badge, |row, br| {
                                        let short_br =
                                            br.strip_prefix("as/").unwrap_or(&br).to_string();
                                        row.child(
                                            div()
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
                                                .child(format!("⎇ {short_br}")),
                                        )
                                    })
                                })
                                .when(row_opts.show_pr, |row| {
                                    row.when_some(pr_watch_badge, |row, watch| {
                                        let dot_color =
                                            super::git_modals::pr_watch_color(&watch, p);
                                        row.child(
                                            h_flex()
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
                            let title_d = display_title.clone();
                            let eng_d = s.engine;
                            let ce_ref = chat_ent.clone();
                            let ce_pin = chat_ent.clone();
                            let ce_ren = chat_ent.clone();
                            let ce_sn = chat_ent.clone();
                            let ce_arc = chat_ent.clone();
                            let ce_del = chat_ent.clone();
                            row.child(
                                h_flex()
                                    .flex_shrink_0()
                                    .gap_0p5()
                                    .items_center()
                                    .when(!active, |row| {
                                        row.child(
                                            Button::new(("vsession-ref", idx))
                                                .ghost()
                                                .xsmall()
                                                .icon(IconName::Link2)
                                                .tooltip("Reference thread in current chat")
                                                .on_click(move |_, _, cx| {
                                                    cx.stop_propagation();
                                                    ce_ref.update(cx, |this, cx| {
                                                        if !this.sidebar_click_guarded() {
                                                            this.attach_referenced_thread(
                                                                click_ref.clone(),
                                                                cx,
                                                            );
                                                        }
                                                    });
                                                }),
                                        )
                                    })
                                    .child(
                                        Button::new(("vsession-pin", idx))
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
                                    .child(
                                        Button::new(("vsession-ren", idx))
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
                                    .child(
                                        Button::new(("vsession-snooze", idx))
                                            .ghost()
                                            .xsmall()
                                            .icon(IconName::Clock)
                                            .tooltip("Snooze thread (h)")
                                            .on_click(move |_, _, cx| {
                                                cx.stop_propagation();
                                                ce_sn.update(cx, |this, cx| {
                                                    if !this.sidebar_click_guarded() {
                                                        this.open_snooze_picker(
                                                            pid_sn.clone(),
                                                            sid_sn.clone(),
                                                            cx,
                                                        );
                                                    }
                                                });
                                            }),
                                    )
                                    .child(
                                        Button::new(("vsession-arc", idx))
                                            .ghost()
                                            .xsmall()
                                            .icon(IconName::Archive)
                                            .tooltip("Archive chat")
                                            .on_click(move |_, window, cx| {
                                                cx.stop_propagation();
                                                ce_arc.update(cx, |this, cx| {
                                                    if !this.sidebar_click_guarded() {
                                                        this.archive_chat(
                                                            pid_a.clone(),
                                                            sid_a.clone(),
                                                            true,
                                                            window,
                                                            cx,
                                                        );
                                                    }
                                                });
                                            }),
                                    )
                                    .child(
                                        Button::new(("vsession-del", idx))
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

        let indent = (depth.min(3) as f32) * 14.0;
        div()
            .w_full()
            .pb(px(4.0))
            .when(depth > 0, |wrap| wrap.pl(px(indent)))
            .child(card)
            .into_any_element()
    }
}

impl Render for SidebarListView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let item_count = self.snapshot.borrow().active_sessions.len();
        uniform_list(
            "chat-list-virtual",
            item_count,
            cx.processor(move |this, range: Range<usize>, window, cx| {
                let Some(chat_ent) = this.chat.upgrade() else {
                    return Vec::new();
                };
                let snap = this.snapshot.borrow();
                let Some(p) = snap.palette else {
                    return Vec::new();
                };
                range
                    .filter_map(|i| {
                        let (s, depth) = snap.active_sessions.get(i)?;
                        Some(this.render_virtual_row(
                            i, s, *depth, &chat_ent, &snap, p, window, cx,
                        ))
                    })
                    .collect::<Vec<_>>()
            }),
        )
        .size_full()
        .track_scroll(&self.scroll_handle)
    }
}
