//! Structured interactive multi-choice clarification card (`ask_user`) rendered above the
//! composer when the built-in agent pauses for a user decision.

use super::*;

#[derive(Clone, Debug)]
pub(super) struct PendingUserQuestion {
    pub(super) chat_id: String,
    pub(super) request_id: String,
    pub(super) questions: Vec<superviser_backend::UserQuestionItem>,
    pub(super) active_idx: usize,
    pub(super) selected: Vec<Vec<usize>>,
    pub(super) custom_answers: Vec<String>,
}

impl PendingUserQuestion {
    pub(super) fn new(
        chat_id: String,
        request_id: String,
        questions: Vec<superviser_backend::UserQuestionItem>,
    ) -> Self {
        let n = questions.len();
        Self {
            chat_id,
            request_id,
            questions,
            active_idx: 0,
            selected: vec![Vec::new(); n],
            custom_answers: vec![String::new(); n],
        }
    }

    pub(super) fn toggle_option(&mut self, q_idx: usize, opt_idx: usize) {
        let Some(q) = self.questions.get(q_idx) else {
            return;
        };
        if opt_idx >= q.options.len() {
            return;
        }
        let sel = &mut self.selected[q_idx];
        if q.multi_select {
            if let Some(pos) = sel.iter().position(|&x| x == opt_idx) {
                sel.remove(pos);
            } else {
                sel.push(opt_idx);
                sel.sort_unstable();
            }
        } else {
            sel.clear();
            sel.push(opt_idx);
            // Clear custom fallback when explicitly selecting a preset option in single-select.
            self.custom_answers[q_idx].clear();
        }
    }

    pub(super) fn to_answer_json(&self) -> String {
        let answers: Vec<serde_json::Value> = self
            .questions
            .iter()
            .enumerate()
            .map(|(qi, q)| {
                let custom = self.custom_answers[qi].trim();
                let mut combined: Vec<String> = if !q.multi_select && !custom.is_empty() {
                    // For single-select questions, an explicit custom "Other…" answer overrides
                    // any previously highlighted preset option so we never send conflicting answers.
                    vec![custom.to_string()]
                } else {
                    let mut out: Vec<String> = self.selected[qi]
                        .iter()
                        .filter_map(|&oi| q.options.get(oi).map(|s| s.to_string()))
                        .collect();
                    if !custom.is_empty() {
                        out.push(custom.to_string());
                    }
                    out
                };
                if combined.is_empty() && !custom.is_empty() {
                    combined.push(custom.to_string());
                }
                serde_json::json!({
                    "question": q.question,
                    "answers": combined,
                })
            })
            .collect();
        serde_json::json!({ "answers": answers }).to_string()
    }

    pub(super) fn has_any_answer(&self) -> bool {
        self.selected.iter().any(|s| !s.is_empty())
            || self.custom_answers.iter().any(|c| !c.trim().is_empty())
    }
}

impl ChatWindow {
    /// Returns the front pending `ask_user` question belonging to the currently visible Builtin thread.
    pub(super) fn active_pending_user_question(&self) -> Option<&PendingUserQuestion> {
        if self.engine != ChatEngine::Builtin {
            return None;
        }
        let sid = self.active_session.as_deref()?;
        self.pending_user_questions_by_session
            .get(sid)
            .and_then(|q| q.front())
            .filter(|q| q.chat_id == sid)
    }

    /// Saves the current text of `ask_user_other_input` back onto the active thread's pending
    /// question before switching away so in-progress custom answers aren't lost or leaked.
    pub(super) fn save_active_ask_user_input(&mut self, cx: &App) {
        if self.engine != ChatEngine::Builtin {
            return;
        }
        let Some(sid) = self.active_session.as_deref() else {
            return;
        };
        if let Some(pending) = self
            .pending_user_questions_by_session
            .get_mut(sid)
            .and_then(|q| q.front_mut())
            && pending.active_idx < pending.custom_answers.len()
        {
            pending.custom_answers[pending.active_idx] =
                self.ask_user_other_input.read(cx).value().to_string();
        }
    }

    /// Synchronizes `ask_user_other_input` with the newly active session's pending question (or
    /// clears it when no question is pending for this session).
    pub(super) fn sync_ask_user_input_for_active(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let val = self
            .active_pending_user_question()
            .and_then(|p| p.custom_answers.get(p.active_idx))
            .cloned()
            .unwrap_or_default();
        self.ask_user_other_input
            .update(cx, |s, cx| s.set_value(val, window, cx));
    }

    /// Submits the active structured `ask_user` answers back to the waiting built-in agent turn.
    pub(super) fn submit_pending_user_question(
        &mut self,
        skipped: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.engine != ChatEngine::Builtin {
            return;
        }
        let Some(sid) = self.active_session.clone() else {
            return;
        };
        let Some(mut pending) = self
            .pending_user_questions_by_session
            .get_mut(&sid)
            .and_then(|q| q.pop_front())
        else {
            return;
        };
        let active_q = pending.active_idx;
        let custom_now = self.ask_user_other_input.read(cx).value().trim().to_string();
        if active_q < pending.custom_answers.len() {
            pending.custom_answers[active_q] = custom_now;
            if !pending.custom_answers[active_q].is_empty()
                && pending
                    .questions
                    .get(active_q)
                    .is_some_and(|q| !q.multi_select)
            {
                pending.selected[active_q].clear();
            }
        }
        if !skipped && !pending.has_any_answer() {
            self.pending_user_questions_by_session
                .entry(sid)
                .or_default()
                .push_front(pending);
            cx.notify();
            return;
        }
        if self
            .pending_user_questions_by_session
            .get(&sid)
            .is_some_and(|q| q.is_empty())
        {
            self.pending_user_questions_by_session.remove(&sid);
        }
        self.sync_ask_user_input_for_active(window, cx);
        let payload = if skipped {
            r#"{"skipped":true,"note":"User skipped the clarifying questions; proceed with reasonable defaults."}"#.to_string()
        } else {
            pending.to_answer_json()
        };
        self.backend
            .app
            .chats
            .respond_user_question(&pending.request_id, payload);
        self.focus_composer(window, cx);
        cx.notify();
    }

    /// Switches active tab in a multi-question `ask_user` card while preserving the current "Other…" text.
    pub(super) fn select_user_question_tab(
        &mut self,
        next_idx: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.engine != ChatEngine::Builtin {
            return;
        }
        let Some(sid) = self.active_session.as_deref() else {
            return;
        };
        let cur_text = self.ask_user_other_input.read(cx).value().to_string();
        let next_custom = {
            let Some(pending) = self
                .pending_user_questions_by_session
                .get_mut(sid)
                .and_then(|q| q.front_mut())
            else {
                return;
            };
            if next_idx >= pending.questions.len() || next_idx == pending.active_idx {
                return;
            }
            let cur_idx = pending.active_idx;
            if cur_idx < pending.custom_answers.len() {
                pending.custom_answers[cur_idx] = cur_text;
            }
            pending.active_idx = next_idx;
            pending.custom_answers[next_idx].clone()
        };
        self.ask_user_other_input
            .update(cx, |s, cx| s.set_value(next_custom, window, cx));
        cx.notify();
    }

    /// Archives the active worktree-backed thread and cleanly removes its linked Git worktree
    /// (refusing to discard dirty changes silently; reporting cleanly via toast if git rejects removal).
    pub(super) fn finish_and_cleanup_worktree_thread(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.busy {
            self.show_toast(
                "Stop the active agent turn before cleaning up this worktree.".into(),
                None,
                cx,
            );
            return;
        }
        if self.git_busy.is_some() {
            self.show_toast(
                "Wait for the current Git operation to finish first.".into(),
                None,
                cx,
            );
            return;
        }
        let (Some(pid), Some(sid)) = (self.selected_project.clone(), self.active_session.clone())
        else {
            return;
        };
        let Some(wt) = self.active_chat_worktree() else {
            self.show_toast("This thread is not running in a linked worktree.".into(), None, cx);
            return;
        };
        let Some(proj) = self.backend.app.project(&pid) else {
            return;
        };
        let main_root = proj.main().to_path_buf();
        let wt_dir = self.backend.app.paths.worktrees_dir();
        let wt_path = wt.path.clone();
        let wt_branch = wt.branch.clone();
        let app = self.backend.app.clone();
        let pid_bg = pid.clone();
        let sid_bg = sid.clone();
        self.git_busy = Some(format!("Cleaning up worktree {wt_branch}…"));
        cx.notify();

        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let res = git::remove_worktree(&main_root, &wt_dir, &wt_path, false).await;
            if res.is_ok() {
                let _ = app.set_chat_worktree(&pid_bg, &sid_bg, None);
            }
            let _ = tx.send(res.map_err(|e| format!("{e:#}")));
        });

        cx.spawn_in(window, async move |this, cx| {
            let res = rx.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.git_busy = None;
                match res {
                    Ok(Ok(())) => {
                        this.archive_chat(pid.clone(), sid.clone(), true, window, cx);
                        this.show_toast(
                            format!("Archived thread and removed worktree `{wt_branch}`."),
                            None,
                            cx,
                        );
                    }
                    Ok(Err(err)) => {
                        this.show_toast(
                            format!("Worktree not removed (commit or discard edits first): {err}"),
                            None,
                            cx,
                        );
                    }
                    Err(_) => {
                        this.show_toast(
                            "Worktree cleanup task ended unexpectedly.".into(),
                            None,
                            cx,
                        );
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Renders the T3 Code–style structured multiple-choice clarification card above the composer.
    pub(super) fn render_ask_user_card(
        &self,
        pending: &PendingUserQuestion,
        p: crate::theme::Palette,
        is_dark: bool,
        cx: &mut Context<Self>,
    ) -> Div {
        let total = pending.questions.len();
        let qi = pending.active_idx.min(total.saturating_sub(1));
        let Some(q) = pending.questions.get(qi) else {
            return div();
        };
        let selected_set = &pending.selected[qi];
        let custom_non_empty = !self.ask_user_other_input.read(cx).value().trim().is_empty();
        let can_submit = pending.has_any_answer() || custom_non_empty;

        v_flex()
            .w_full()
            .p_3()
            .gap_2()
            .rounded(crate::design::radius::LG)
            .bg(if is_dark { p.surface_subtle } else { p.panel })
            .border_1()
            .border_color(p.accent.opacity(0.5))
            .shadow(crate::design::shadow::frame(is_dark))
            .child(
                h_flex()
                    .w_full()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        h_flex()
                            .gap_1p5()
                            .items_center()
                            .child(
                                Icon::new(IconName::Sparkles)
                                    .size(px(13.0))
                                    .text_color(p.accent),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .text_color(p.text)
                                    .child(if total > 1 {
                                        format!("Clarification ({}/{total})", qi + 1)
                                    } else {
                                        "Clarification needed".to_string()
                                    }),
                            )
                            .when(q.multi_select, |row| {
                                row.child(
                                    div()
                                        .px_1p5()
                                        .py(px(1.0))
                                        .rounded(crate::design::radius::XS)
                                        .bg(p.chip)
                                        .text_size(px(10.0))
                                        .text_color(p.muted)
                                        .child("Select all that apply"),
                                )
                            }),
                    )
                    .child(
                        h_flex()
                            .gap_1()
                            .items_center()
                            .when(total > 1, |row| {
                                row.children((0..total).map(|ti| {
                                    let active = ti == qi;
                                    let answered = !pending.selected[ti].is_empty()
                                        || if active {
                                            custom_non_empty
                                        } else {
                                            !pending.custom_answers[ti].trim().is_empty()
                                        };
                                    h_flex()
                                        .id(("ask-q-tab", ti))
                                        .cursor_pointer()
                                        .px_1p5()
                                        .py(px(2.0))
                                        .rounded(crate::design::radius::XS)
                                        .bg(if active {
                                            p.accent
                                        } else if answered {
                                            p.good.opacity(0.16)
                                        } else {
                                            p.chip
                                        })
                                        .text_size(px(10.5))
                                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                        .text_color(if active {
                                            p.accent_text
                                        } else if answered {
                                            p.good
                                        } else {
                                            p.muted
                                        })
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.select_user_question_tab(ti, window, cx);
                                        }))
                                        .child(format!("Q{}", ti + 1))
                                }))
                            })
                            .child(
                                Button::new("ask-user-skip")
                                    .ghost()
                                    .xsmall()
                                    .label("Skip")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.submit_pending_user_question(true, window, cx);
                                    })),
                            ),
                    ),
            )
            .child(
                div()
                    .w_full()
                    .text_sm()
                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                    .text_color(p.text)
                    .child(q.question.clone()),
            )
            .child(
                v_flex()
                    .w_full()
                    .gap_1()
                    .children(q.options.iter().enumerate().map(|(oi, opt)| {
                        let is_selected = selected_set.contains(&oi);
                        let is_recommended = opt.starts_with("(Recommended)");
                        let display_opt = opt
                            .strip_prefix("(Recommended)")
                            .map(str::trim)
                            .unwrap_or(opt.as_str())
                            .to_string();
                        h_flex()
                            .id(("ask-opt", qi * 16 + oi))
                            .w_full()
                            .cursor_pointer()
                            .px_2p5()
                            .py_1p5()
                            .gap_2()
                            .items_center()
                            .justify_between()
                            .rounded(crate::design::radius::SM)
                            .bg(if is_selected {
                                p.accent.opacity(0.14)
                            } else {
                                p.bg.opacity(0.55)
                            })
                            .border_1()
                            .border_color(if is_selected {
                                p.accent
                            } else {
                                p.line.opacity(0.75)
                            })
                            .hover(move |d| d.bg(p.hover))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                let mut advance_to = None;
                                let mut clear_other_input = false;
                                if this.engine == ChatEngine::Builtin
                                    && let Some(sid) = this.active_session.as_deref()
                                    && let Some(pend) = this
                                        .pending_user_questions_by_session
                                        .get_mut(sid)
                                        .and_then(|q| q.front_mut())
                                {
                                    let multi = pend
                                        .questions
                                        .get(qi)
                                        .is_some_and(|item| item.multi_select);
                                    pend.toggle_option(qi, oi);
                                    if !multi {
                                        clear_other_input = true;
                                        if qi + 1 < pend.questions.len() {
                                            advance_to = Some(qi + 1);
                                        }
                                    }
                                }
                                if clear_other_input {
                                    this.ask_user_other_input
                                        .update(cx, |s, cx| s.set_value("", window, cx));
                                }
                                if let Some(next_q) = advance_to {
                                    this.select_user_question_tab(next_q, window, cx);
                                } else {
                                    cx.notify();
                                }
                            }))
                            .child(
                                h_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .gap_2()
                                    .items_center()
                                    .child(
                                        h_flex()
                                            .size(px(18.0))
                                            .flex_shrink_0()
                                            .items_center()
                                            .justify_center()
                                            .rounded(crate::design::radius::XS)
                                            .bg(if is_selected { p.accent } else { p.chip })
                                            .font_family(crate::design::font::mono())
                                            .text_size(px(10.0))
                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                            .text_color(if is_selected {
                                                p.accent_text
                                            } else {
                                                p.muted
                                            })
                                            .child(format!("{}", oi + 1)),
                                    )
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .text_xs()
                                            .text_color(p.text)
                                            .child(display_opt),
                                    ),
                            )
                            .when(is_recommended, |row| {
                                row.child(
                                    div()
                                        .flex_shrink_0()
                                        .px_1p5()
                                        .py(px(1.0))
                                        .rounded(crate::design::radius::XS)
                                        .bg(p.accent.opacity(0.12))
                                        .text_size(px(9.5))
                                        .font_weight(gpui_kit::FontWeight::MEDIUM)
                                        .text_color(p.accent)
                                        .child("Recommended"),
                                )
                            })
                    })),
            )
            .child(
                h_flex()
                    .w_full()
                    .gap_2()
                    .items_center()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(Input::new(&self.ask_user_other_input).small()),
                    )
                    .when(total > 1 && qi + 1 < total, |row| {
                        row.child(
                            Button::new("ask-user-next")
                                .small()
                                .label("Next →")
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.select_user_question_tab(qi + 1, window, cx);
                                })),
                        )
                    })
                    .child(
                        Button::new("ask-user-submit")
                            .primary()
                            .small()
                            .disabled(!can_submit)
                            .label(if total > 1 {
                                "Submit answers"
                            } else {
                                "Submit"
                            })
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.submit_pending_user_question(false, window, cx);
                            })),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pending_user_question_handles_single_multi_and_custom_answers() {
        let mut pending = PendingUserQuestion::new(
            "chat-1".into(),
            "req-1".into(),
            vec![
                superviser_backend::UserQuestionItem {
                    question: "Storage backend?".into(),
                    options: vec!["(Recommended) SQLite".into(), "JSON files".into()],
                    multi_select: false,
                },
                superviser_backend::UserQuestionItem {
                    question: "Targets?".into(),
                    options: vec!["macOS".into(), "Linux".into()],
                    multi_select: true,
                },
            ],
        );
        pending.toggle_option(0, 0);
        pending.toggle_option(0, 1);
        assert_eq!(pending.selected[0], vec![1]);
        pending.toggle_option(1, 0);
        pending.toggle_option(1, 1);
        assert_eq!(pending.selected[1], vec![0, 1]);
        pending.custom_answers[1] = "Windows".into();

        let raw = pending.to_answer_json();
        let val: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(val["answers"][0]["answers"][0], "JSON files");
        assert_eq!(val["answers"][1]["answers"], serde_json::json!(["macOS", "Linux", "Windows"]));
    }
}
