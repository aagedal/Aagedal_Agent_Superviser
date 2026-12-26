//! First-class sub-agent event tracking, keyboard navigation, strip, and inspector.

use super::*;

impl ChatWindow {
    // --- First-class Sub-Agent tracking UI (T3 Code-style strip + inspector drawer) ---

    pub(super) fn handle_subagent_event(&mut self, rec: SubagentRecord, cx: &mut Context<Self>) {
        if self.selected_project.as_deref() != Some(rec.project.as_str())
            || self.active_session.as_deref() != Some(rec.parent_session.as_str())
        {
            cx.notify();
            return;
        }
        let should_load_patch = rec.patch_path.is_some()
            && !self.patch_previews.contains_key(&rec.id);
        let rec_for_patch = should_load_patch.then(|| rec.clone());
        if let Some(existing) = self.subagents.iter_mut().find(|s| s.id == rec.id) {
            *existing = rec;
        } else {
            self.subagents.push(rec);
        }
        if let Some(r) = rec_for_patch {
            self.load_subagent_patch_preview(&r, cx);
        }
        cx.notify();
    }

    pub(super) fn load_subagent_patch_preview(&mut self, rec: &SubagentRecord, cx: &mut Context<Self>) {
        let Some(raw_path) = rec.patch_path.as_deref().filter(|s| !s.trim().is_empty()) else {
            return;
        };
        let sub_id = rec.id.clone();
        let origin_gen = self.chat_gen;
        let path = PathBuf::from(raw_path);
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let res = tokio::task::spawn_blocking(move || {
                superviser_backend::agent::preview_worktree_patch(&path)
            })
            .await
            .unwrap_or_else(|e| Err(anyhow::anyhow!("{e}")))
            .map_err(|e| format!("{e:#}"));
            let _ = tx.send(res);
        });
        cx.spawn(async move |this, cx| {
            let Ok(res) = rx.await else {
                return;
            };
            let _ = this.update(cx, |this, cx| {
                if this.chat_gen == origin_gen {
                    this.patch_previews.insert(sub_id, res);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(super) fn ensure_inspected_patch_loaded(&mut self, cx: &mut Context<Self>) {
        let Some(id) = self.inspected_subagent.clone() else {
            return;
        };
        if self.patch_previews.contains_key(&id) {
            return;
        }
        if let Some(rec) = self.subagents.iter().find(|s| s.id == id).cloned()
            && rec.patch_path.is_some()
        {
            self.load_subagent_patch_preview(&rec, cx);
        }
    }

    pub(super) fn apply_subagent_patch(
        &mut self,
        subagent_id: String,
        allow_three_way: bool,
        cx: &mut Context<Self>,
    ) {
        if self.patch_busy.contains(&subagent_id) {
            return;
        }
        let Some(pid) = self.selected_project.clone() else {
            return;
        };
        let Some(parent_session) = self
            .subagents
            .iter()
            .find(|s| s.id == subagent_id)
            .map(|r| r.parent_session.clone())
            .or_else(|| self.active_session.clone())
        else {
            return;
        };
        self.patch_busy.insert(subagent_id.clone());
        self.patch_notice.remove(&subagent_id);
        cx.notify();

        let origin_gen = self.chat_gen;
        let app = self.backend.app.clone();
        let sid_task = subagent_id.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let res = superviser_backend::agent::apply_worktree_patch_with_options(
                &app,
                &pid,
                &parent_session,
                &sid_task,
                allow_three_way,
            )
            .await
            .map_err(|e| format!("{e:#}"));
            let _ = tx.send(res);
        });
        cx.spawn(async move |this, cx| {
            let res = rx.await;
            let _ = this.update(cx, |this, cx| {
                this.patch_busy.remove(&subagent_id);
                let same_chat = this.chat_gen == origin_gen;
                match res {
                    Ok(Ok(summary)) => {
                        this.patch_three_way_ready.remove(&subagent_id);
                        if same_chat {
                            this.patch_notice
                                .insert(subagent_id.clone(), (summary.clone(), false));
                            this.blocks.push(ChatBlock::StatusNote {
                                text: summary,
                                is_error: false,
                            });
                            this.refresh_git(false, cx);
                            if this.show_diff_drawer {
                                this.refresh_diff_drawer(cx);
                            }
                        }
                    }
                    Ok(Err(err)) => {
                        if same_chat {
                            if !allow_three_way {
                                this.patch_three_way_ready.insert(subagent_id.clone());
                            }
                            this.patch_notice.insert(subagent_id, (err, true));
                        }
                    }
                    Err(_) => {
                        if same_chat {
                            this.patch_notice
                                .insert(subagent_id, ("Applying patch failed unexpectedly.".into(), true));
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn discard_subagent_patch(&mut self, subagent_id: String, cx: &mut Context<Self>) {
        if self.patch_busy.contains(&subagent_id) {
            return;
        }
        let Some(pid) = self.selected_project.clone() else {
            return;
        };
        let Some(parent_session) = self
            .subagents
            .iter()
            .find(|s| s.id == subagent_id)
            .map(|r| r.parent_session.clone())
            .or_else(|| self.active_session.clone())
        else {
            return;
        };
        match superviser_backend::agent::discard_worktree_patch(
            &self.backend.app,
            &pid,
            &parent_session,
            &subagent_id,
        ) {
            Ok(()) => {
                self.patch_previews.remove(&subagent_id);
                self.expanded_patch_preview.remove(&subagent_id);
                self.patch_three_way_ready.remove(&subagent_id);
                self.patch_notice
                    .insert(subagent_id, ("Worktree patch discarded.".into(), false));
            }
            Err(e) => {
                self.patch_notice
                    .insert(subagent_id, (format!("{e:#}"), true));
            }
        }
        cx.notify();
    }

    pub(super) fn toggle_inspect_subagent(&mut self, id: String, cx: &mut Context<Self>) {
        if self.inspected_subagent.as_deref() == Some(id.as_str()) {
            self.inspected_subagent = None;
            self.subagent_full_view = false;
        } else {
            self.inspected_subagent = Some(id);
            self.show_diff_drawer = false;
            self.show_desk_drawer = false;
            self.show_info_panel = false;
            self.subagent_followup_error = None;
            self.ensure_inspected_patch_loaded(cx);
        }
        cx.notify();
    }

    pub(super) fn open_or_focus_subagent(&mut self, cx: &mut Context<Self>) {
        if self.inspected_subagent.is_some() {
            // Second ⌘⌥↓ steps into Level 3 Full Transcript view.
            self.subagent_full_view = true;
            cx.notify();
            return;
        }
        let target = self
            .subagents
            .iter()
            .rev()
            .find(|s| s.state.is_active())
            .or_else(|| self.subagents.last())
            .map(|s| s.id.clone());
        if let Some(id) = target {
            self.inspected_subagent = Some(id);
            self.right_dock_tab = file_viewer::RightDockTab::Subagent;
            self.show_desk_drawer = false;
            self.subagent_followup_error = None;
            self.ensure_inspected_patch_loaded(cx);
            cx.notify();
        }
    }

    pub(super) fn cycle_subagent(&mut self, delta: isize, cx: &mut Context<Self>) {
        if self.subagents.is_empty() {
            return;
        }
        let len = self.subagents.len() as isize;
        let next_idx = match self
            .inspected_subagent
            .as_deref()
            .and_then(|id| self.subagents.iter().position(|s| s.id == id))
        {
            Some(cur) => ((cur as isize + delta).rem_euclid(len)) as usize,
            None => if delta >= 0 { 0 } else { self.subagents.len() - 1 },
        };
        self.inspected_subagent = Some(self.subagents[next_idx].id.clone());
        self.right_dock_tab = file_viewer::RightDockTab::Subagent;
        self.show_desk_drawer = false;
        self.subagent_followup_error = None;
        self.ensure_inspected_patch_loaded(cx);
        cx.notify();
    }

    pub(super) fn step_back_subagent(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.subagent_full_view {
            self.subagent_full_view = false;
            cx.notify();
        } else if self.inspected_subagent.is_some() {
            self.inspected_subagent = None;
            self.focus_composer(window, cx);
            cx.notify();
        }
    }

    pub(super) fn toggle_subagent_step_output(
        &mut self,
        subagent_id: String,
        step_id: String,
        cx: &mut Context<Self>,
    ) {
        let key = (subagent_id, step_id);
        if !self.expanded_subagent_steps.remove(&key) {
            self.expanded_subagent_steps.insert(key);
        }
        cx.notify();
    }

    pub(super) fn submit_subagent_followup(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(sub_id) = self.inspected_subagent.clone() else {
            return;
        };
        let question = self
            .subagent_followup_input
            .read(cx)
            .value()
            .trim()
            .to_string();
        if question.is_empty() {
            return;
        }
        let Some(pid) = self.selected_project.clone() else {
            return;
        };
        let Some(parent_session) = self
            .subagents
            .iter()
            .find(|s| s.id == sub_id)
            .map(|r| r.parent_session.clone())
            .or_else(|| self.active_session.clone())
        else {
            return;
        };
        let app = self.backend.app.clone();
        let _guard = self.backend.tokio.enter();
        match superviser_backend::agent::followup_subagent(
            app,
            &pid,
            &parent_session,
            &sub_id,
            &question,
        ) {
            Ok(()) => {
                self.subagent_followup_error = None;
                self.subagent_followup_input
                    .update(cx, |s, cx| s.set_value("", window, cx));
            }
            Err(e) => {
                self.subagent_followup_error = Some(format!("{e:#}"));
            }
        }
        cx.notify();
    }

    pub(super) fn cancel_subagent(&mut self, id: String, cx: &mut Context<Self>) {
        let Some(pid) = self.selected_project.clone() else {
            return;
        };
        let Some(parent_session) = self
            .subagents
            .iter()
            .find(|s| s.id == id)
            .map(|r| r.parent_session.clone())
            .or_else(|| self.active_session.clone())
        else {
            return;
        };
        let app = self.backend.app.clone();
        app.subagents.cancel_scoped(&pid, &parent_session, &id, &app.bus);
        app.chats.cancel_subagent(&parent_session, &id);
        cx.notify();
    }

    pub(super) fn cancel_all_subagents(&mut self, cx: &mut Context<Self>) {
        let (Some(pid), Some(parent_session)) =
            (self.selected_project.clone(), self.active_session.clone())
        else {
            return;
        };
        let app = self.backend.app.clone();
        let cancelled_tracker = app
            .subagents
            .cancel_all_scoped(&pid, &parent_session, &app.bus);
        let cancelled_session = app.chats.cancel_all_subagents(&parent_session);
        let cancelled = cancelled_tracker.max(cancelled_session);
        if cancelled > 0 {
            self.show_toast(
                format!(
                    "Stopped {cancelled} running sub-agent{}.",
                    if cancelled == 1 { "" } else { "s" }
                ),
                None,
                cx,
            );
        }
        cx.notify();
    }

    pub(super) fn format_tokens_short(tokens: u64) -> String {
        format!("{} tok", format_tokens(tokens))
    }

    pub(super) fn subagent_elapsed(rec: &SubagentRecord) -> String {
        let end = rec.finished_ms.unwrap_or_else(subagents::now_ms);
        let secs = end.saturating_sub(rec.started_ms) / 1000;
        format_elapsed(secs)
    }

    pub(super) fn subagent_status_visual(
        state: SubagentState,
        p: crate::theme::Palette,
    ) -> (&'static str, Hsla) {
        match state {
            SubagentState::Running => ("●", p.accent),
            SubagentState::Completed => ("✓", p.good),
            SubagentState::Failed => ("✕", p.bad),
            SubagentState::Cancelled => ("○", p.muted),
        }
    }

    /// Computes `(used_tokens, window_tokens, ratio_0_to_1, color)` for a sub-agent's
    /// context window meter when the harness reported a non-zero `context_window`.
    pub(super) fn subagent_context_meter(
        rec: &SubagentRecord,
        p: crate::theme::Palette,
    ) -> Option<(u64, u64, f64, Hsla)> {
        let win = rec.context_window.filter(|&w| w > 0)?;
        let used = rec.context_tokens.unwrap_or(0);
        let ratio = (used as f64 / win as f64).clamp(0.0, 1.0);
        let pct = ratio * 100.0;
        let color = if pct >= 90.0 {
            p.bad
        } else if pct >= 70.0 {
            p.warn
        } else {
            p.good
        };
        Some((used, win, ratio, color))
    }

    pub(super) fn render_subagent_strip(
        &self,
        p: crate::theme::Palette,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let running = self.subagents.iter().filter(|s| s.state.is_active()).count();
        let cancellable_running = self
            .subagents
            .iter()
            .filter(|s| s.state.is_active() && s.cancellable)
            .count();
        let total = self.subagents.len();
        let cumulative_tokens: u64 = self
            .subagents
            .iter()
            .filter_map(|s| s.tokens)
            .fold(0u64, u64::saturating_add);
        let tok_suffix = if cumulative_tokens > 0 {
            format!(" · {}", Self::format_tokens_short(cumulative_tokens))
        } else {
            String::new()
        };
        let heading = if running > 0 {
            format!("Sub-agents ({running}/{total} active{tok_suffix})")
        } else {
            format!("Sub-agents ({total}{tok_suffix})")
        };

        h_flex()
            .flex_shrink_0()
            .px_4()
            .py(px(5.0))
            .gap_2()
            .items_center()
            .flex_wrap()
            .bg(p.panel)
            .border_b_1()
            .border_color(p.line)
            .child(
                div()
                    .text_xs()
                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                    .text_color(p.muted)
                    .child(heading),
            )
            .when(cancellable_running >= 2, |bar| {
                bar.child(
                    Button::new("subagent-stop-all")
                        .xsmall()
                        .ghost()
                        .label("Stop all")
                        .tooltip("Stop all running sub-agents in this chat")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.cancel_all_subagents(cx);
                        })),
                )
            })
            .children(self.subagents.iter().enumerate().map(|(i, rec)| {
                let (glyph, color) = Self::subagent_status_visual(rec.state, p);
                let elapsed = Self::subagent_elapsed(rec);
                let active = self.inspected_subagent.as_deref() == Some(rec.id.as_str());
                let id_click = rec.id.clone();
                let id_key = rec.id.clone();
                let pill_focus = window
                    .use_keyed_state(("subagent-pill-focus", i), cx, |_, cx| cx.focus_handle())
                    .read(cx)
                    .clone();
                let is_focused = pill_focus.is_focused(window);
                let steps_label = if rec.steps.is_empty() {
                    String::new()
                } else {
                    format!(" · {} steps", rec.steps.len())
                };
                let ctx_pill = Self::subagent_context_meter(rec, p).and_then(|(used, _, ratio, col)| {
                    (used > 0 || rec.state.is_active()).then(|| {
                        let prefix = if rec.context_estimated && used > 0 { "~" } else { "" };
                        (format!("{prefix}{:.0}%", ratio * 100.0), col)
                    })
                });
                h_flex()
                    .id(("subagent-pill", i))
                    .track_focus(&pill_focus)
                    .tab_stop(true)
                    .tab_index(0)
                    .cursor_pointer()
                    .px_2()
                    .py(px(2.0))
                    .gap_1()
                    .items_center()
                    .rounded(px(6.0))
                    .border_1()
                    .border_color(if active || is_focused { p.accent } else { p.line })
                    .bg(if active { p.accent.opacity(0.14) } else { p.chip })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.toggle_inspect_subagent(id_click.clone(), cx);
                    }))
                    .on_key_down(cx.listener(move |this, ev: &KeyDownEvent, _, cx| {
                        let mods = &ev.keystroke.modifiers;
                        if !mods.platform
                            && !mods.control
                            && !mods.alt
                            && matches!(ev.keystroke.key.as_str(), "enter" | "space")
                        {
                            cx.stop_propagation();
                            this.toggle_inspect_subagent(id_key.clone(), cx);
                        }
                    }))
                    .child(div().text_xs().text_color(color).child(glyph))
                    .child(
                        div()
                            .text_xs()
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .child(rec.role.clone()),
                    )
                    .child(
                        div()
                            .max_w(px(180.0))
                            .text_xs()
                            .text_color(p.muted)
                            .truncate()
                            .child(rec.title.clone()),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(p.muted)
                            .child(format!("{elapsed}{steps_label}")),
                    )
                    .when_some(ctx_pill, |pill, (pct_text, ctx_col)| {
                        pill.child(
                            div()
                                .px_1()
                                .py(px(0.5))
                                .rounded(px(4.0))
                                .bg(ctx_col.opacity(0.14))
                                .text_size(px(10.0))
                                .font_weight(gpui_kit::FontWeight::MEDIUM)
                                .text_color(ctx_col)
                                .child(pct_text),
                        )
                    })
                    .when(rec.patch_path.is_some() && rec.patch_status.is_none(), |pill| {
                        pill.child(
                            div()
                                .px_1p5()
                                .py(px(0.5))
                                .rounded(px(4.0))
                                .bg(p.accent.opacity(0.18))
                                .text_size(px(10.0))
                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                .text_color(p.accent)
                                .child("Patch"),
                        )
                    })
            }))
    }

    /// Right-hand split inspector drawer (Level 2) or full-width transcript drill-down (Level 3)
    /// for navigating sub-agent work without squeezing vertical chat space.
    pub(super) fn render_subagent_inspector(
        &self,
        rec: &SubagentRecord,
        full_view: bool,
        p: crate::theme::Palette,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let (glyph, color) = Self::subagent_status_visual(rec.state, p);
        let elapsed = Self::subagent_elapsed(rec);
        let sub_id_stop = rec.id.clone();
        let sub_id_for_steps = rec.id.clone();
        let child_sid = rec.child_session.clone();
        let output_body = rec.result.clone().or_else(|| rec.live_text.clone());
        let live_thinking = rec
            .result
            .is_none()
            .then(|| rec.live_thinking.clone())
            .flatten()
            .filter(|s| !s.trim().is_empty());
        let ctx_meter = Self::subagent_context_meter(rec, p);
        let prefill_status = (rec.state.is_active()
            && output_body.is_none()
            && live_thinking.is_none())
        .then(|| match (rec.turn, rec.max_steps) {
            (Some(t), Some(max)) if t > 0 && max > 0 => {
                format!("Prefilling / waiting for response (turn {t}/{max})…")
            }
            _ => "Prefilling prompt…".to_string(),
        });
        let total = self.subagents.len();
        let cur_idx = self
            .subagents
            .iter()
            .position(|s| s.id == rec.id)
            .unwrap_or(0);
        let parent_title = self
            .active_session
            .as_deref()
            .and_then(|id| self.sessions.iter().find(|s| s.id == id))
            .map(|s| self.display_session_title(s))
            .unwrap_or_else(|| "Parent chat".into());
        let is_opencode_child = self.engine == ChatEngine::OpenCode
            && child_sid
                .as_deref()
                .is_some_and(|s| !s.starts_with("subagent:"));

        let root = if full_view {
            v_flex().flex_1().min_w_0().min_h_0().bg(p.bg)
        } else {
            let _ = window;
            v_flex().size_full().min_w_0().min_h_0().bg(p.bg)
        };

        root
            // Level 3 Breadcrumb bar when drilled into Full Transcript view
            .when(full_view, |panel| {
                panel.child(
                    h_flex()
                        .flex_shrink_0()
                        .px_4()
                        .py_2()
                        .gap_2()
                        .items_center()
                        .justify_between()
                        .bg(p.chip)
                        .border_b_1()
                        .border_color(p.line)
                        .child(
                            h_flex()
                                .flex_1()
                                .min_w_0()
                                .gap_2()
                                .items_center()
                                .child(
                                    Button::new("subagent-back-parent")
                                        .xsmall()
                                        .primary()
                                        .label("← Back to Parent")
                                        .tooltip("Return to split view or parent chat (⌘⇧↑)")
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.step_back_subagent(window, cx);
                                        })),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .text_xs()
                                        .text_color(p.muted)
                                        .truncate()
                                        .child(format!(
                                            "{parent_title}  ›  {}: {}",
                                            rec.role, rec.title
                                        )),
                                ),
                        )
                        .child(
                            div()
                                .flex_shrink_0()
                                .text_xs()
                                .text_color(p.muted)
                                .child("⌘⌥[ / ⌘⌥] siblings · ⌘⇧↑ back"),
                        ),
                )
            })
            // Inspector header with sibling stepper, model/token/status badges, Full view toggle, Stop & Close
            .child(
                v_flex()
                    .flex_shrink_0()
                    .px_3()
                    .py_2()
                    .gap_1p5()
                    .bg(p.panel)
                    .border_b_1()
                    .border_color(p.line)
                    .child(
                        h_flex()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                h_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .gap_1p5()
                                    .items_center()
                                    .child(div().text_xs().text_color(color).child(glyph))
                                    .child(Tag::secondary().small().child(rec.role.clone()))
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .text_sm()
                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                            .truncate()
                                            .child(rec.title.clone()),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .flex_shrink_0()
                                    .gap_1()
                                    .items_center()
                                    .when(total > 1, |row| {
                                        row.child(
                                            Button::new("subagent-prev")
                                                .xsmall()
                                                .ghost()
                                                .label("◀")
                                                .tooltip("Previous sub-agent (⌘⌥[)")
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.cycle_subagent(-1, cx);
                                                })),
                                        )
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(p.muted)
                                                .child(format!("{}/{total}", cur_idx + 1)),
                                        )
                                        .child(
                                            Button::new("subagent-next")
                                                .xsmall()
                                                .ghost()
                                                .label("▶")
                                                .tooltip("Next sub-agent (⌘⌥])")
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.cycle_subagent(1, cx);
                                                })),
                                        )
                                    })
                                    .child(
                                        Button::new("subagent-toggle-full")
                                            .xsmall()
                                            .ghost()
                                            .label(if full_view { "Split" } else { "Full" })
                                            .tooltip(if full_view {
                                                "Return to side-by-side split inspector"
                                            } else {
                                                "Expand to full transcript view (⌘⇧↓)"
                                            })
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.subagent_full_view = !this.subagent_full_view;
                                                cx.notify();
                                            })),
                                    )
                                    .when(rec.state.is_active() && rec.cancellable, |row| {
                                        row.child(
                                            Button::new("subagent-inspector-stop")
                                                .xsmall()
                                                .danger()
                                                .label("Stop")
                                                .tooltip("Stop running sub-agent (⌘⇧K)")
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.cancel_subagent(sub_id_stop.clone(), cx);
                                                })),
                                        )
                                    })
                                    .child(
                                        Button::new("subagent-inspector-close")
                                            .xsmall()
                                            .ghost()
                                            .label("×")
                                            .tooltip("Close sub-agent inspector (Esc)")
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.inspected_subagent = None;
                                                this.subagent_full_view = false;
                                                this.focus_composer(window, cx);
                                                cx.notify();
                                            })),
                                    ),
                            ),
                    )
                    .child(
                        h_flex()
                            .flex_wrap()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(color)
                                    .child(format!("{} · {elapsed}", rec.state.label())),
                            )
                            .when_some(
                                rec.mode
                                    .as_deref()
                                    .filter(|m| !m.is_empty() && *m != "read_only")
                                    .map(|m| match m {
                                        "worktree" => "Worktree".to_string(),
                                        "verify" => "Verify".to_string(),
                                        other => other.to_string(),
                                    }),
                                |row, mode_lbl| row.child(Tag::secondary().small().child(mode_lbl)),
                            )
                            .when_some(rec.model.clone(), |row, m| {
                                row.child(Tag::secondary().small().child(m))
                            })
                            .when_some(rec.tokens, |row, tok| {
                                row.child(
                                    Tag::secondary()
                                        .small()
                                        .child(Self::format_tokens_short(tok)),
                                )
                            })
                            .when(is_opencode_child, |row| {
                                let sid = child_sid.clone().unwrap_or_default();
                                row.child(
                                    Button::new("subagent-open-session")
                                        .xsmall()
                                        .label("Open OpenCode session")
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.show_chat(Some(sid.clone()), window, cx);
                                        })),
                                )
                            }),
                    )
                    .when_some(ctx_meter, |hdr, (used, win, ratio, ctx_color)| {
                        let approx = if rec.context_estimated && used > 0 { "~" } else { "" };
                        let pct = ratio * 100.0;
                        let mut right_parts = Vec::new();
                        if let (Some(t), Some(max)) = (rec.turn, rec.max_steps)
                            && max > 0
                        {
                            right_parts.push(format!("turn {t}/{max}"));
                        }
                        if let Some(max_tok) = rec.max_tokens
                            && max_tok > 0
                        {
                            let spent = rec.tokens.unwrap_or(0);
                            right_parts.push(format!(
                                "budget {}/{}",
                                format_tokens(spent),
                                format_tokens(max_tok)
                            ));
                        }
                        if rec.pruned_epochs > 0 {
                            right_parts.push(format!("pruned {}×", rec.pruned_epochs));
                        }
                        let right_meta = right_parts.join(" · ");
                        hdr.child(
                            v_flex()
                                .w_full()
                                .gap_1()
                                .pt_0p5()
                                .child(
                                    h_flex()
                                        .w_full()
                                        .items_center()
                                        .justify_between()
                                        .gap_2()
                                        .child(
                                            div()
                                                .text_size(px(11.0))
                                                .text_color(p.muted)
                                                .child(format!(
                                                    "Context {approx}{} / {} ({pct:.0}%)",
                                                    format_tokens(used),
                                                    format_tokens(win),
                                                )),
                                        )
                                        .when(!right_meta.is_empty(), |row| {
                                            row.child(
                                                div()
                                                    .text_size(px(11.0))
                                                    .text_color(p.muted)
                                                    .child(right_meta),
                                            )
                                        }),
                                )
                                .child(
                                    div()
                                        .w_full()
                                        .h(px(4.0))
                                        .rounded_full()
                                        .bg(p.chip)
                                        .overflow_hidden()
                                        .child(
                                            div()
                                                .h_full()
                                                .w(gpui_kit::relative(ratio as f32))
                                                .bg(ctx_color),
                                        ),
                                ),
                        )
                    }),
            )
            // Scrollable body: Task, expandable Steps with `step.output`, Error, Result/Live output, Follow-ups
            .child(
                div()
                    .id("subagent-inspector-body")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .px_3()
                    .py_3()
                    .child(
                        v_flex()
                            .w_full()
                            .gap_3()
                            .when(!rec.prompt.is_empty(), |col| {
                                col.child(
                                    v_flex()
                                        .gap_1()
                                        .child(
                                            div()
                                                .text_xs()
                                                .font_weight(gpui_kit::FontWeight::MEDIUM)
                                                .text_color(p.muted)
                                                .child("Task"),
                                        )
                                        .child(
                                            div()
                                                .px_2p5()
                                                .py_2()
                                                .rounded(px(6.0))
                                                .bg(p.chip)
                                                .text_xs()
                                                .child(rec.prompt.clone()),
                                        ),
                                )
                            })
                            .when(!rec.steps.is_empty(), |col| {
                                col.child(
                                    v_flex()
                                        .gap_1()
                                        .child(
                                            h_flex()
                                                .justify_between()
                                                .items_center()
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .font_weight(gpui_kit::FontWeight::MEDIUM)
                                                        .text_color(p.muted)
                                                        .child(format!(
                                                            "Steps ({}) — click to inspect output",
                                                            rec.steps.len()
                                                        )),
                                                ),
                                        )
                                        .children(rec.steps.iter().enumerate().map(|(si, step)| {
                                            let st_color = match step.status.as_str() {
                                                "failed" => p.bad,
                                                "in_progress" => p.accent,
                                                _ => p.good,
                                            };
                                            let has_output = step
                                                .output
                                                .as_deref()
                                                .is_some_and(|o| !o.trim().is_empty());
                                            let is_open = self.expanded_subagent_steps.contains(&(
                                                sub_id_for_steps.clone(),
                                                step.id.clone(),
                                            ));
                                            let sub_click = sub_id_for_steps.clone();
                                            let step_click = step.id.clone();
                                            let step_out_copy = step.output.clone();

                                            v_flex()
                                                .rounded(px(6.0))
                                                .bg(p.panel)
                                                .border_1()
                                                .border_color(if is_open { p.accent } else { p.line })
                                                .child(
                                                    h_flex()
                                                        .id(("subagent-step-row", si))
                                                        .px_2()
                                                        .py(px(4.0))
                                                        .gap_1p5()
                                                        .items_center()
                                                        .when(has_output, |row| {
                                                            row.cursor_pointer().on_click(
                                                                cx.listener(move |this, _, _, cx| {
                                                                    this.toggle_subagent_step_output(
                                                                        sub_click.clone(),
                                                                        step_click.clone(),
                                                                        cx,
                                                                    );
                                                                }),
                                                            )
                                                        })
                                                        .child(
                                                            div()
                                                                .text_xs()
                                                                .text_color(p.muted)
                                                                .child(if !has_output {
                                                                    "·"
                                                                } else if is_open {
                                                                    "▾"
                                                                } else {
                                                                    "▸"
                                                                }),
                                                        )
                                                        .child(
                                                            div()
                                                                .text_xs()
                                                                .font_weight(
                                                                    gpui_kit::FontWeight::SEMIBOLD,
                                                                )
                                                                .child(step.verb.clone()),
                                                        )
                                                        .child(
                                                            div()
                                                                .flex_1()
                                                                .min_w_0()
                                                                .text_xs()
                                                                .font_family(crate::design::font::MONO)
                                                                .text_color(p.muted)
                                                                .truncate()
                                                                .child(step.subject.clone()),
                                                        )
                                                        .child(
                                                            div()
                                                                .text_xs()
                                                                .text_color(st_color)
                                                                .child(step.status.clone()),
                                                        ),
                                                )
                                                .when(is_open && has_output, |card| {
                                                    let out_text =
                                                        step_out_copy.clone().unwrap_or_default();
                                                    let out_for_clip = out_text.clone();
                                                    let step_file = self
                                                        .selected_project
                                                        .as_deref()
                                                        .and_then(|pid| {
                                                            let clean = step.subject.trim();
                                                            (!clean.is_empty())
                                                                .then(|| self.cached_project_file(pid, clean))
                                                                .flatten()
                                                        })
                                                        .filter(|info| !info.is_dir);
                                                    let ed_lbl = step_file
                                                        .as_ref()
                                                        .and_then(|_| self.effective_editor_label());
                                                    let sf_open = step.subject.clone();
                                                    let sf_ed = step.subject.clone();
                                                    card.child(
                                                        v_flex()
                                                            .px_2()
                                                            .pb_2()
                                                            .pt_1()
                                                            .gap_1()
                                                            .border_t_1()
                                                            .border_color(p.line)
                                                            .bg(p.bg)
                                                            .child(
                                                                div()
                                                                    .max_h(px(220.0))
                                                                    .id(("subagent-step-out", si))
                                                                    .overflow_y_scroll()
                                                                    .text_xs()
                                                                    .font_family(crate::design::font::MONO)
                                                                    .text_color(p.text)
                                                                    .child(out_text),
                                                            )
                                                            .child(
                                                                h_flex()
                                                                    .justify_end()
                                                                    .gap_1()
                                                                    .when_some(step_file, |row, file_info| {
                                                                        row.child(self.render_open_file_button(
                                                                            format!("sub-step-open-{si}"),
                                                                            sf_open.clone(),
                                                                            file_info.runs_code,
                                                                            ed_lbl.clone(),
                                                                            p,
                                                                            cx,
                                                                        ))
                                                                        .when_some(ed_lbl.clone(), |r, ed| {
                                                                            r.child(
                                                                                Button::new(("sub-step-ed", si))
                                                                                    .xsmall()
                                                                                    .ghost()
                                                                                    .label(ed)
                                                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                                                        this.open_project_file(sf_ed.clone(), "editor", cx);
                                                                                    })),
                                                                            )
                                                                        })
                                                                    })
                                                                    .child(
                                                                        Button::new((
                                                                            "sub-step-copy",
                                                                            si,
                                                                        ))
                                                                        .xsmall()
                                                                        .ghost()
                                                                        .label("Copy output")
                                                                        .on_click(cx.listener(
                                                                            move |this, _, _, cx| {
                                                                                cx.write_to_clipboard(
                                                                                    ClipboardItem::new_string(
                                                                                        out_for_clip.clone(),
                                                                                    ),
                                                                                );
                                                                                this.show_toast("Copied step output".to_string(), None, cx);
                                                                            },
                                                                        )),
                                                                    ),
                                                            ),
                                                    )
                                                })
                                        })),
                                )
                            })
                            .when_some(rec.error.clone(), |col, err| {
                                col.child(
                                    div()
                                        .px_2p5()
                                        .py_2()
                                        .rounded(px(6.0))
                                        .bg(p.bad.opacity(0.14))
                                        .text_xs()
                                        .text_color(p.bad)
                                        .child(err),
                                )
                            })
                            .when_some(rec.patch_path.clone(), |col, _| {
                                let sid_apply = rec.id.clone();
                                let sid_apply_3way = rec.id.clone();
                                let sid_discard = rec.id.clone();
                                let sid_toggle = rec.id.clone();
                                let status = rec.patch_status.as_deref();
                                let is_busy = self.patch_busy.contains(&rec.id);
                                let can_three_way = self.patch_three_way_ready.contains(&rec.id);
                                let preview_open = self.expanded_patch_preview.contains(&rec.id);
                                let preview = self.patch_previews.get(&rec.id).cloned();
                                let notice = self.patch_notice.get(&rec.id).cloned();

                                col.child(
                                    v_flex()
                                        .p_2p5()
                                        .gap_2()
                                        .rounded(px(7.0))
                                        .bg(p.panel)
                                        .border_1()
                                        .border_color(match status {
                                            Some("applied") => p.good.opacity(0.6),
                                            Some("discarded") => p.line,
                                            _ => p.accent.opacity(0.6),
                                        })
                                        .child(
                                            h_flex()
                                                .items_center()
                                                .justify_between()
                                                .gap_2()
                                                .child(
                                                    h_flex()
                                                        .items_center()
                                                        .gap_1p5()
                                                        .child(
                                                            div()
                                                                .text_xs()
                                                                .font_weight(
                                                                    gpui_kit::FontWeight::SEMIBOLD,
                                                                )
                                                                .child("Worktree Patch"),
                                                        )
                                                        .when_some(
                                                            preview.as_ref().and_then(|r| r.as_ref().ok()),
                                                            |row, report| {
                                                                row.child(
                                                                    div()
                                                                        .text_xs()
                                                                        .text_color(p.muted)
                                                                        .child(format!(
                                                                            "{} file{}",
                                                                            report.files.len(),
                                                                            if report.files.len() == 1 {
                                                                                ""
                                                                            } else {
                                                                                "s"
                                                                            }
                                                                        )),
                                                                )
                                                                .child(
                                                                    div()
                                                                        .text_xs()
                                                                        .text_color(p.good)
                                                                        .child(format!(
                                                                            "+{}",
                                                                            report.total_added
                                                                        )),
                                                                )
                                                                .child(
                                                                    div()
                                                                        .text_xs()
                                                                        .text_color(p.bad)
                                                                        .child(format!(
                                                                            "-{}",
                                                                            report.total_removed
                                                                        )),
                                                                )
                                                            },
                                                        ),
                                                )
                                                .child(match status {
                                                    Some("applied") => div()
                                                        .px_1p5()
                                                        .py(px(1.0))
                                                        .rounded(px(4.0))
                                                        .bg(p.good.opacity(0.16))
                                                        .text_xs()
                                                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                        .text_color(p.good)
                                                        .child("✓ Applied")
                                                        .into_any_element(),
                                                    Some("discarded") => Tag::secondary()
                                                        .small()
                                                        .child("Discarded")
                                                        .into_any_element(),
                                                    _ => h_flex()
                                                        .gap_1()
                                                        .items_center()
                                                        .child(
                                                            Button::new("subagent-patch-preview")
                                                                .xsmall()
                                                                .ghost()
                                                                .label(if preview_open {
                                                                    "Hide diff"
                                                                } else {
                                                                    "Diff"
                                                                })
                                                                .on_click(cx.listener(
                                                                    move |this, _, _, cx| {
                                                                        if !this
                                                                            .expanded_patch_preview
                                                                            .remove(&sid_toggle)
                                                                        {
                                                                            this.expanded_patch_preview
                                                                                .insert(
                                                                                    sid_toggle.clone(),
                                                                                );
                                                                            this.ensure_inspected_patch_loaded(cx);
                                                                        }
                                                                        cx.notify();
                                                                    },
                                                                )),
                                                        )
                                                        .child(
                                                            Button::new("subagent-patch-apply")
                                                                .xsmall()
                                                                .primary()
                                                                .disabled(is_busy)
                                                                .label(if is_busy {
                                                                    "Applying…"
                                                                } else {
                                                                    "Apply patch"
                                                                })
                                                                .tooltip("Run `git apply --check` preflight and apply this worktree patch to the project")
                                                                .on_click(cx.listener(
                                                                    move |this, _, _, cx| {
                                                                        this.apply_subagent_patch(
                                                                            sid_apply.clone(),
                                                                            false,
                                                                            cx,
                                                                        );
                                                                    },
                                                                )),
                                                        )
                                                        .when(can_three_way, |row| {
                                                            row.child(
                                                                Button::new("subagent-patch-apply-3way")
                                                                    .xsmall()
                                                                    .disabled(is_busy)
                                                                    .label("Try 3-way")
                                                                    .tooltip("Retry with `git apply --3way` to merge parallel worktree changes")
                                                                    .on_click(cx.listener(
                                                                        move |this, _, _, cx| {
                                                                            this.apply_subagent_patch(
                                                                                sid_apply_3way.clone(),
                                                                                true,
                                                                                cx,
                                                                            );
                                                                        },
                                                                    )),
                                                            )
                                                        })
                                                        .child({
                                                            let confirming_discard = self
                                                                .confirm_discard_subagent_patch
                                                                .as_deref()
                                                                == Some(sid_discard.as_str());
                                                            if confirming_discard {
                                                                h_flex()
                                                                    .gap_1()
                                                                    .items_center()
                                                                    .child(
                                                                        Button::new("subagent-patch-discard-confirm")
                                                                            .xsmall()
                                                                            .danger()
                                                                            .disabled(is_busy)
                                                                            .label("Confirm discard")
                                                                            .on_click(cx.listener(
                                                                                move |this, _, _, cx| {
                                                                                    this.confirm_discard_subagent_patch = None;
                                                                                    this.discard_subagent_patch(
                                                                                        sid_discard.clone(),
                                                                                        cx,
                                                                                    );
                                                                                },
                                                                            )),
                                                                    )
                                                                    .child(
                                                                        Button::new("subagent-patch-discard-cancel")
                                                                            .xsmall()
                                                                            .ghost()
                                                                            .label("Cancel")
                                                                            .on_click(cx.listener(|this, _, _, cx| {
                                                                                this.confirm_discard_subagent_patch = None;
                                                                                cx.notify();
                                                                            })),
                                                                    )
                                                                    .into_any_element()
                                                            } else {
                                                                Button::new("subagent-patch-discard")
                                                                    .xsmall()
                                                                    .ghost()
                                                                    .disabled(is_busy)
                                                                    .label("Discard")
                                                                    .tooltip("Remove the saved worktree patch without modifying your workspace")
                                                                    .on_click(cx.listener(
                                                                        move |this, _, _, cx| {
                                                                            this.confirm_discard_subagent_patch =
                                                                                Some(sid_discard.clone());
                                                                            cx.notify();
                                                                        },
                                                                    ))
                                                                    .into_any_element()
                                                            }
                                                        })
                                                        .into_any_element(),
                                                }),
                                        )
                                        .when_some(notice, |card, (msg, is_err)| {
                                            card.child(
                                                div()
                                                    .px_2()
                                                    .py_1()
                                                    .rounded(px(5.0))
                                                    .bg(if is_err {
                                                        p.bad.opacity(0.14)
                                                    } else {
                                                        p.good.opacity(0.14)
                                                    })
                                                    .text_xs()
                                                    .text_color(if is_err { p.bad } else { p.text })
                                                    .child(msg),
                                            )
                                        })
                                        .when(preview_open, |card| match preview {
                                            Some(Ok(report)) if !report.files.is_empty() => {
                                                let mut diff_rows: Vec<(Hsla, Hsla, String)> =
                                                    Vec::new();
                                                let mut omitted_lines: usize = 0;
                                                let mut omitted_files: usize = 0;
                                                for (file_idx, file) in report.files.iter().enumerate() {
                                                    if diff_rows.len() >= 260 {
                                                        omitted_files = report.files.len() - file_idx;
                                                        for rem in &report.files[file_idx..] {
                                                            omitted_lines += rem.patch.lines().count();
                                                        }
                                                        break;
                                                    }
                                                    diff_rows.push((
                                                        p.chip,
                                                        p.text,
                                                        format!(
                                                            "{} (+{} / -{})",
                                                            file.path, file.added, file.removed
                                                        ),
                                                    ));
                                                    let total_file_lines = file.patch.lines().count();
                                                    let mut shown_file_lines = 0usize;
                                                    for line in file.patch.lines().take(180) {
                                                        shown_file_lines += 1;
                                                        if line.starts_with("diff --git")
                                                            || line.starts_with("index ")
                                                        {
                                                            continue;
                                                        }
                                                        let (bg, fg) = if line.starts_with('+')
                                                            && !line.starts_with("+++")
                                                        {
                                                            (p.good.opacity(0.14), p.text)
                                                        } else if line.starts_with('-')
                                                            && !line.starts_with("---")
                                                        {
                                                            (p.bad.opacity(0.14), p.text)
                                                        } else if line.starts_with("@@") {
                                                            (p.accent.opacity(0.10), p.accent)
                                                        } else {
                                                            (p.bg, p.muted)
                                                        };
                                                        diff_rows.push((bg, fg, line.to_string()));
                                                        if diff_rows.len() >= 260 {
                                                            break;
                                                        }
                                                    }
                                                    omitted_lines += total_file_lines.saturating_sub(shown_file_lines);
                                                }
                                                card.child(
                                                    div()
                                                        .id("subagent-patch-diff-scroll")
                                                        .max_h(px(260.0))
                                                        .overflow_y_scrollbar()
                                                        .rounded(crate::design::radius::SM)
                                                        .border_1()
                                                        .border_color(p.line)
                                                        .bg(p.bg)
                                                        .child(
                                                            v_flex()
                                                                .w_full()
                                                                .children(
                                                                    diff_rows.into_iter().map(
                                                                        |(bg, fg, line)| {
                                                                            div()
                                                                                .w_full()
                                                                                .px_2()
                                                                                .py(px(0.5))
                                                                                .bg(bg)
                                                                                .text_size(px(11.0))
                                                                                .font_family(crate::design::font::MONO)
                                                                                .text_color(fg)
                                                                                .child(line)
                                                                        },
                                                                    ),
                                                                )
                                                                .when(omitted_lines > 0 || omitted_files > 0, |col| {
                                                                    let note = if omitted_files > 0 {
                                                                        format!(
                                                                            "… {omitted_lines} more lines across {omitted_files} more file{} not shown in preview",
                                                                            if omitted_files == 1 { "" } else { "s" }
                                                                        )
                                                                    } else {
                                                                        format!("… {omitted_lines} more diff lines not shown in preview")
                                                                    };
                                                                    col.child(
                                                                        div()
                                                                            .w_full()
                                                                            .px_2()
                                                                            .py_1()
                                                                            .border_t_1()
                                                                            .border_color(p.line)
                                                                            .bg(p.warn.opacity(0.10))
                                                                            .text_xs()
                                                                            .text_color(p.warn)
                                                                            .child(note),
                                                                    )
                                                                }),
                                                        ),
                                                )
                                            }
                                            Some(Ok(_)) => card.child(
                                                div()
                                                    .text_xs()
                                                    .text_color(p.muted)
                                                    .child("Patch file is empty."),
                                            ),
                                            Some(Err(err)) => card.child(
                                                div()
                                                    .text_xs()
                                                    .text_color(p.bad)
                                                    .child(err),
                                            ),
                                            None => card.child(
                                                div()
                                                    .text_xs()
                                                    .text_color(p.muted)
                                                    .child("Loading patch preview…"),
                                            ),
                                        }),
                                )
                            })
                            .when_some(live_thinking, |col, thinking| {
                                col.child(
                                    v_flex()
                                        .gap_1()
                                        .child(
                                            div()
                                                .text_xs()
                                                .font_weight(gpui_kit::FontWeight::MEDIUM)
                                                .text_color(p.accent)
                                                .child("✦ Thinking"),
                                        )
                                        .child(
                                            div()
                                                .id("subagent-live-thinking-scroll")
                                                .max_h(px(200.0))
                                                .overflow_y_scroll()
                                                .px_2p5()
                                                .py_2()
                                                .rounded(px(6.0))
                                                .bg(p.chip.opacity(0.7))
                                                .border_1()
                                                .border_color(p.accent.opacity(0.28))
                                                .text_xs()
                                                .text_color(p.muted)
                                                .child(thinking),
                                        ),
                                )
                            })
                            .when_some(prefill_status, |col, status_msg| {
                                col.child(
                                    div()
                                        .px_2p5()
                                        .py_2()
                                        .rounded(px(6.0))
                                        .bg(p.chip.opacity(0.6))
                                        .border_1()
                                        .border_color(p.line)
                                        .text_xs()
                                        .text_color(p.muted)
                                        .child(status_msg),
                                )
                            })
                            .when_some(output_body, |col, text| {
                                col.child(
                                    v_flex()
                                        .gap_1()
                                        .child(
                                            div()
                                                .text_xs()
                                                .font_weight(gpui_kit::FontWeight::MEDIUM)
                                                .text_color(p.muted)
                                                .child(if rec.result.is_some() {
                                                    "Summary"
                                                } else {
                                                    "Live output"
                                                }),
                                        )
                                        .child(
                                            div()
                                                .px_3()
                                                .py_2()
                                                .rounded(px(6.0))
                                                .bg(p.panel)
                                                .border_1()
                                                .border_color(p.line)
                                                .text_xs()
                                                .child(
                                                    TextView::markdown(
                                                        ("subagent-md", str_id_hash(&rec.id)),
                                                        text,
                                                    )
                                                    .selectable(true),
                                                ),
                                        ),
                                )
                            })
                            // Follow-up Q&A thread inside this sub-agent's own context
                            .when(!rec.follow_ups.is_empty(), |col| {
                                col.child(
                                    v_flex()
                                        .gap_2()
                                        .child(
                                            div()
                                                .text_xs()
                                                .font_weight(gpui_kit::FontWeight::MEDIUM)
                                                .text_color(p.muted)
                                                .child(format!(
                                                    "Follow-ups ({})",
                                                    rec.follow_ups.len()
                                                )),
                                        )
                                        .children(rec.follow_ups.iter().enumerate().map(
                                            |(fi, fu)| {
                                                v_flex()
                                                    .gap_1()
                                                    .child(
                                                        div()
                                                            .px_2p5()
                                                            .py_1p5()
                                                            .rounded(px(6.0))
                                                            .bg(p.accent.opacity(0.14))
                                                            .text_xs()
                                                            .child(format!("You: {}", fu.question)),
                                                    )
                                                    .when_some(fu.error.clone(), |b, err| {
                                                        b.child(
                                                            div()
                                                                .px_2p5()
                                                                .py_1p5()
                                                                .rounded(px(6.0))
                                                                .bg(p.bad.opacity(0.14))
                                                                .text_xs()
                                                                .text_color(p.bad)
                                                                .child(err),
                                                        )
                                                    })
                                                    .when_some(fu.answer.clone(), |b, ans| {
                                                        b.child(
                                                            div()
                                                                .px_2p5()
                                                                .py_2()
                                                                .rounded(px(6.0))
                                                                .bg(p.panel)
                                                                .border_1()
                                                                .border_color(p.line)
                                                                .text_xs()
                                                                .child(
                                                                    TextView::markdown(
                                                                        (
                                                                            "subagent-fu-md",
                                                                            str_id_hash(&rec.id)
                                                                                .wrapping_mul(31)
                                                                                .wrapping_add(fi),
                                                                        ),
                                                                        ans,
                                                                    )
                                                                    .selectable(true),
                                                                ),
                                                        )
                                                    })
                                                    .when(
                                                        fu.answer.is_none() && fu.error.is_none(),
                                                        |b| {
                                                            b.child(
                                                                div()
                                                                    .text_xs()
                                                                    .text_color(p.muted)
                                                                    .child("Thinking…"),
                                                            )
                                                        },
                                                    )
                                            },
                                        )),
                                )
                            }),
                    ),
            )
            // Follow-up composer footer for completed sub-agents (queries sub-agent context without bloating parent chat)
            .when(!rec.state.is_active(), |panel| {
                panel.child(
                    v_flex()
                        .flex_shrink_0()
                        .px_3()
                        .py_2()
                        .gap_1()
                        .bg(p.panel)
                        .border_t_1()
                        .border_color(p.line)
                        .when_some(self.subagent_followup_error.clone(), |col, err| {
                            col.child(div().text_xs().text_color(p.bad).child(err))
                        })
                        .child(
                            h_flex()
                                .gap_1p5()
                                .items_center()
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .child(Input::new(&self.subagent_followup_input).small()),
                                )
                                .child(
                                    Button::new("subagent-followup-send")
                                        .primary()
                                        .xsmall()
                                        .disabled(
                                            self.subagent_followup_input
                                                .read(cx)
                                                .value()
                                                .trim()
                                                .is_empty(),
                                        )
                                        .label("Ask")
                                        .tooltip("Ask a follow-up in this sub-agent's context without adding tokens to the parent chat")
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.submit_subagent_followup(window, cx);
                                        })),
                                ),
                        ),
                )
            })
    }
}

/// Deterministic FNV-1a hash of a sub-agent id so parallel sub-agents started in the same
/// millisecond never collide on GPUI `TextView` element ids.
fn str_id_hash(s: &str) -> usize {
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in s.as_bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h as usize
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn str_id_hash_distinguishes_parallel_subagent_ids() {
        assert_ne!(str_id_hash("sub_1"), str_id_hash("sub_2"));
        assert_eq!(str_id_hash("sub_abc"), str_id_hash("sub_abc"));
    }
}
