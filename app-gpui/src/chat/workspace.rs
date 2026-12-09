//! @file workspace autocomplete, follow-up queue, rewind checkpoints, diff drawer, and find.

use super::*;

impl ChatWindow {
    // --- @file fuzzy workspace autocomplete ---

    pub(super) fn refresh_workspace_files(&mut self, cx: &mut Context<Self>) {
        self.workspace_files_gen += 1;
        let mine = self.workspace_files_gen;
        let Some(pid) = self.selected_project.clone() else {
            self.workspace_files.clear();
            self.workspace_files_project = None;
            return;
        };
        let Some(main_root) = self.project_root() else {
            return;
        };
        self.workspace_files_project = Some(pid.clone());
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let indexed = tokio::task::spawn_blocking(move || {
                entropy::files::index_workspace_files(&main_root)
            })
            .await
            .unwrap_or_default();
            let _ = tx.send(indexed);
        });
        cx.spawn(async move |this, cx| {
            let Ok(files) = rx.await else { return };
            let _ = this.update(cx, |this, cx| {
                if this.workspace_files_gen == mine
                    && this.workspace_files_project.as_deref() == Some(pid.as_str())
                {
                    this.workspace_files = files;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(super) fn active_at_query(&self, cx: &App) -> Option<(usize, String)> {
        if self.skill_editor.is_some()
            || self.show_skills_panel
            || self.active_slash_query(cx).is_some()
            || self.workspace_files.is_empty()
        {
            return None;
        }
        let text = self.composer.read(cx).value().to_string();
        let (start, token) = extract_at_token(&text)?;
        if self.at_file_dismissed_token.as_deref() == Some(token.as_str()) {
            return None;
        }
        Some((start, token))
    }

    pub(super) fn at_file_matches(&self, token: &str) -> Vec<String> {
        let q = token.strip_prefix('@').unwrap_or(token);
        entropy::files::match_files(&self.workspace_files, q, 8)
    }

    pub(super) fn apply_at_file(
        &mut self,
        start_byte: usize,
        path: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let current = self.composer.read(cx).value().to_string();
        if start_byte <= current.len() && current.is_char_boundary(start_byte) {
            let replaced = format!("{}@{} ", &current[..start_byte], path);
            self.composer
                .update(cx, |s, cx| s.set_value(replaced, window, cx));
        }
        self.at_file_selected = 0;
        self.at_file_dismissed_token = None;
        self.focus_composer(window, cx);
        cx.notify();
    }

    pub(super) fn render_at_file_menu(
        &self,
        start_byte: usize,
        token: &str,
        p: crate::theme::Palette,
        cx: &mut Context<Self>,
    ) -> Option<Div> {
        let matches = self.at_file_matches(token);
        if matches.is_empty() {
            return None;
        }
        let selected = self.at_file_selected.min(matches.len().saturating_sub(1));
        Some(
            v_flex()
                .flex_shrink_0()
                .mx_4()
                .mb_1()
                .p_1p5()
                .gap_0p5()
                .rounded(px(8.0))
                .bg(p.panel)
                .border_1()
                .border_color(p.line)
                .child(
                    h_flex()
                        .px_2()
                        .py_0p5()
                        .justify_between()
                        .child(
                            div()
                                .text_xs()
                                .font_weight(gpui_kit::FontWeight::MEDIUM)
                                .text_color(p.muted)
                                .child("Reference workspace file"),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(p.muted)
                                .child("↑/↓ select · Tab/↵ insert · Esc dismiss"),
                        ),
                )
                .children(matches.into_iter().enumerate().map(|(i, path)| {
                    let is_sel = i == selected;
                    let chosen = path.clone();
                    h_flex()
                        .id(("at-file-item", i))
                        .cursor_pointer()
                        .px_2()
                        .py_1()
                        .rounded(px(5.0))
                        .bg(if is_sel { p.accent.opacity(0.16) } else { p.panel })
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.apply_at_file(start_byte, &chosen, window, cx);
                        }))
                        .child(
                            div()
                                .text_xs()
                                .font_family("Menlo")
                                .text_color(if is_sel { p.accent } else { p.text })
                                .truncate()
                                .child(format!("@{path}")),
                        )
                })),
        )
    }

    // --- Follow-up queue (distinct from mid-turn steering) ---

    pub(super) fn queue_followup_current(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let raw = self.composer.read(cx).value().trim().to_string();
        if raw.is_empty() && self.pending_images.is_empty() && self.active_skill.is_none() {
            return;
        }
        let model_id = if let Some(provider) = self.engine.subscription() {
            self.provider_selected_model
                .get(&provider)
                .cloned()
                .unwrap_or_default()
        } else {
            let Some(mid) = self.selected_model.clone() else {
                return;
            };
            mid
        };
        let (display_text, prompt_text) = if let Some(skill) = self.active_skill.take() {
            let display = if raw.is_empty() {
                format!("/{}", skill.name)
            } else {
                format!("/{} {raw}", skill.name)
            };
            let prompt = skills::format_skill_prompt(&skill, &raw);
            (display, prompt)
        } else {
            (raw.clone(), raw)
        };
        let images = std::mem::take(&mut self.pending_images);
        self.composer
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.attach_notice = None;
        self.queue_paused = false;
        self.queued_followups.push(QueuedFollowup {
            display_text,
            prompt_text,
            images,
            model_id,
        });
        cx.notify();
    }

    pub(super) fn render_followup_queue(
        &self,
        p: crate::theme::Palette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let count = self.queued_followups.len();
        let paused = self.queue_paused;
        v_flex()
            .flex_shrink_0()
            .px_4()
            .py_1p5()
            .gap_1()
            .bg(p.panel)
            .border_t_1()
            .border_color(p.accent.opacity(0.4))
            .child(
                h_flex()
                    .justify_between()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .text_xs()
                            .font_weight(gpui_kit::FontWeight::MEDIUM)
                            .text_color(if paused { p.warn } else { p.accent })
                            .child(if paused {
                                format!("Queued follow-ups ({count}) — paused after stop")
                            } else {
                                format!("Queued follow-ups ({count}) — will run after this turn")
                            }),
                    )
                    .child(
                        h_flex()
                            .gap_1()
                            .when(paused && !self.busy, |row| {
                                row.child(
                                    Button::new("resume-followup-queue")
                                        .primary()
                                        .xsmall()
                                        .label("Send next")
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.queue_paused = false;
                                            if !this.queued_followups.is_empty() {
                                                let next = this.queued_followups.remove(0);
                                                let backup = next.clone();
                                                if !this.send_or_prompt_room(
                                                    next.display_text,
                                                    next.prompt_text,
                                                    next.images,
                                                    next.model_id,
                                                    false,
                                                    window,
                                                    cx,
                                                ) {
                                                    if this.pending_send.is_none() {
                                                        this.queued_followups.insert(0, backup);
                                                    }
                                                    this.queue_paused = true;
                                                }
                                            }
                                        })),
                                )
                            })
                            .child(
                                Button::new("clear-followup-queue")
                                    .ghost()
                                    .xsmall()
                                    .label("Clear")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.queued_followups.clear();
                                        this.queue_paused = false;
                                        cx.notify();
                                    })),
                            ),
                    ),
            )
            .children(self.queued_followups.iter().enumerate().map(|(i, item)| {
                let preview = item.display_text.lines().next().unwrap_or(&item.display_text).to_string();
                h_flex()
                    .px_2()
                    .py_1()
                    .gap_2()
                    .items_center()
                    .rounded(px(6.0))
                    .bg(p.chip)
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_xs()
                            .truncate()
                            .child(format!("{}. {preview}", i + 1)),
                    )
                    .child(
                        Button::new(("pop-queued-followup", i))
                            .ghost()
                            .xsmall()
                            .label("↑ Edit")
                            .tooltip("Pop back into composer to edit")
                            .on_click(cx.listener(move |this, _, window, cx| {
                                if i < this.queued_followups.len() {
                                    let popped = this.queued_followups.remove(i);
                                    this.composer.update(cx, |s, cx| {
                                        s.set_value(popped.display_text, window, cx)
                                    });
                                    this.pending_images = popped.images;
                                    this.focus_composer(window, cx);
                                    cx.notify();
                                }
                            })),
                    )
                    .child(
                        Button::new(("rm-queued-followup", i))
                            .ghost()
                            .xsmall()
                            .label("×")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if i < this.queued_followups.len() {
                                    this.queued_followups.remove(i);
                                    if this.queued_followups.is_empty() {
                                        this.queue_paused = false;
                                    }
                                    cx.notify();
                                }
                            })),
                    )
            }))
    }

    // --- Turn Checkpoints & Rewind (Code + Chat / Code Only / Chat Only) ---

    pub(super) fn refresh_undo_redo_state(&mut self) {
        self.can_redo = match (self.selected_project.as_deref(), self.active_session.as_deref()) {
            (Some(pid), Some(sid)) => self.backend.app.checkpoints.can_redo(pid, sid),
            _ => false,
        };
    }

    pub(super) fn undo_latest_checkpoint(&mut self, cx: &mut Context<Self>) {
        if self.busy || self.compacting {
            self.blocks.push(ChatBlock::StatusNote {
                text: "Wait for the current turn to finish before running `/undo`.".into(),
                is_error: false,
            });
            cx.notify();
            return;
        }
        if self.plan_mode {
            self.blocks.push(ChatBlock::StatusNote {
                text: "Switch out of Plan mode (`/plan`) before restoring workspace files with `/undo`.".into(),
                is_error: false,
            });
            cx.notify();
            return;
        }
        if self.checkpoint_busy {
            return;
        }
        let (Some(pid), Some(sid), Some(root)) = (
            self.selected_project.clone(),
            self.active_session.clone(),
            self.project_root(),
        ) else {
            self.blocks.push(ChatBlock::StatusNote {
                text: "Open an active chat in a Git project to use `/undo`.".into(),
                is_error: false,
            });
            cx.notify();
            return;
        };
        self.checkpoint_busy = true;
        cx.notify();
        let mine = self.chat_gen;
        let app = self.backend.app.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let res = tokio::task::spawn_blocking(move || {
                app.checkpoints
                    .undo_latest(&root, &pid, &sid)
                    .map(|_| ())
                    .map_err(|e| format!("{e:#}"))
            })
            .await
            .unwrap_or_else(|e| Err(format!("Checkpoint undo task failed: {e}")));
            let _ = tx.send(res);
        });
        cx.spawn(async move |this, cx| {
            let res = rx.await;
            let _ = this.update(cx, |this, cx| {
                this.checkpoint_busy = false;
                if this.chat_gen != mine {
                    cx.notify();
                    return;
                }
                match res {
                    Ok(Ok(())) => {
                        this.refresh_undo_redo_state();
                        this.refresh_git(true, cx);
                        if this.show_diff_drawer {
                            this.refresh_diff_drawer(cx);
                        }
                        this.blocks.push(ChatBlock::StatusNote {
                            text: "Undid workspace changes to the previous checkpoint (run `/redo` to re-apply).".into(),
                            is_error: false,
                        });
                    }
                    Ok(Err(err)) => {
                        this.blocks.push(ChatBlock::StatusNote {
                            text: err,
                            is_error: true,
                        });
                    }
                    Err(_) => {}
                }
                this.scroll_if_following();
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn redo_checkpoint(&mut self, cx: &mut Context<Self>) {
        if self.busy || self.compacting {
            self.blocks.push(ChatBlock::StatusNote {
                text: "Wait for the current turn to finish before running `/redo`.".into(),
                is_error: false,
            });
            cx.notify();
            return;
        }
        if self.plan_mode {
            self.blocks.push(ChatBlock::StatusNote {
                text: "Switch out of Plan mode (`/plan`) before re-applying workspace files with `/redo`.".into(),
                is_error: false,
            });
            cx.notify();
            return;
        }
        if self.checkpoint_busy {
            return;
        }
        let (Some(pid), Some(sid), Some(root)) = (
            self.selected_project.clone(),
            self.active_session.clone(),
            self.project_root(),
        ) else {
            self.blocks.push(ChatBlock::StatusNote {
                text: "Open an active chat in a Git project to use `/redo`.".into(),
                is_error: false,
            });
            cx.notify();
            return;
        };
        self.checkpoint_busy = true;
        cx.notify();
        let mine = self.chat_gen;
        let app = self.backend.app.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let res = tokio::task::spawn_blocking(move || {
                app.checkpoints
                    .redo(&root, &pid, &sid)
                    .map(|_| ())
                    .map_err(|e| format!("{e:#}"))
            })
            .await
            .unwrap_or_else(|e| Err(format!("Checkpoint redo task failed: {e}")));
            let _ = tx.send(res);
        });
        cx.spawn(async move |this, cx| {
            let res = rx.await;
            let _ = this.update(cx, |this, cx| {
                this.checkpoint_busy = false;
                if this.chat_gen != mine {
                    cx.notify();
                    return;
                }
                match res {
                    Ok(Ok(())) => {
                        this.refresh_undo_redo_state();
                        this.refresh_git(true, cx);
                        if this.show_diff_drawer {
                            this.refresh_diff_drawer(cx);
                        }
                        this.blocks.push(ChatBlock::StatusNote {
                            text: "Re-applied undone workspace changes (`/redo`).".into(),
                            is_error: false,
                        });
                    }
                    Ok(Err(err)) => {
                        this.blocks.push(ChatBlock::StatusNote {
                            text: err,
                            is_error: true,
                        });
                    }
                    Err(_) => {}
                }
                this.scroll_if_following();
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn rewind_to_checkpoint(
        &mut self,
        msg_index: usize,
        restore_code: bool,
        branch_chat: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.rewind_menu_msg = None;
        if self.busy || self.compacting {
            self.blocks.push(ChatBlock::StatusNote {
                text: "Wait for the current turn to finish before rewinding.".into(),
                is_error: false,
            });
            cx.notify();
            return;
        }
        if self.checkpoint_busy {
            return;
        }
        let (Some(pid), Some(sid)) = (self.selected_project.clone(), self.active_session.clone())
        else {
            return;
        };
        if restore_code {
            let Some(root) = self.project_root() else {
                return;
            };
            self.checkpoint_busy = true;
            cx.notify();
            let mine = self.chat_gen;
            let app = self.backend.app.clone();
            let (tx, rx) = tokio::sync::oneshot::channel();
            self.backend.tokio.spawn(async move {
                let res = tokio::task::spawn_blocking(move || {
                    app.checkpoints
                        .restore(&root, &pid, &sid, msg_index)
                        .map(|_| ())
                        .map_err(|e| format!("{e:#}"))
                })
                .await
                .unwrap_or_else(|e| Err(format!("Checkpoint restore task failed: {e}")));
                let _ = tx.send(res);
            });
            cx.spawn_in(window, async move |this, cx| {
                let res = rx.await;
                let _ = this.update_in(cx, |this, window, cx| {
                    this.checkpoint_busy = false;
                    if this.chat_gen != mine {
                        cx.notify();
                        return;
                    }
                    match res {
                        Ok(Ok(())) => {
                            this.refresh_undo_redo_state();
                            this.refresh_git(true, cx);
                            if this.show_diff_drawer {
                                this.refresh_diff_drawer(cx);
                            }
                            if branch_chat {
                                if msg_index == 0 {
                                    this.show_chat(None, window, cx);
                                    this.draft_open = true;
                                    this.blocks.push(ChatBlock::StatusNote {
                                        text: "Restored workspace files to before turn 1 and started a fresh chat.".into(),
                                        is_error: false,
                                    });
                                    cx.notify();
                                } else {
                                    this.fork_at(msg_index, window, cx);
                                }
                            } else {
                                this.blocks.push(ChatBlock::StatusNote {
                                    text: "Restored workspace files to this turn's checkpoint (chat history kept; run `/redo` to revert).".into(),
                                    is_error: false,
                                });
                                this.scroll_if_following();
                                cx.notify();
                            }
                        }
                        Ok(Err(err)) => {
                            this.blocks.push(ChatBlock::StatusNote {
                                text: format!("Couldn't restore workspace checkpoint: {err}"),
                                is_error: true,
                            });
                            cx.notify();
                        }
                        Err(_) => {
                            cx.notify();
                        }
                    }
                });
            })
            .detach();
            return;
        }
        if branch_chat {
            if msg_index == 0 {
                // Rewind to before the very first message: start a fresh chat in this project.
                self.show_chat(None, window, cx);
                self.draft_open = true;
                self.blocks.push(ChatBlock::StatusNote {
                    text: "Started a fresh chat.".into(),
                    is_error: false,
                });
                cx.notify();
            } else {
                self.fork_at(msg_index, window, cx);
            }
        }
    }

    // --- Multi-scope Diff Review Drawer (Working Tree vs This Chat) ---

    pub(super) fn toggle_diff_drawer(&mut self, scope: Option<DiffScope>, cx: &mut Context<Self>) {
        if let Some(sc) = scope {
            self.diff_scope = sc;
            self.show_diff_drawer = true;
            self.inspected_subagent = None;
            self.subagent_full_view = false;
            self.refresh_diff_drawer(cx);
            cx.notify();
            return;
        }
        self.show_diff_drawer = !self.show_diff_drawer;
        if self.show_diff_drawer {
            self.inspected_subagent = None;
            self.subagent_full_view = false;
            self.refresh_diff_drawer(cx);
        }
        cx.notify();
    }

    pub(super) fn refresh_diff_drawer(&mut self, cx: &mut Context<Self>) {
        let Some(root) = self.project_root() else {
            self.diff_report = None;
            self.diff_error = Some("Select a project first.".into());
            cx.notify();
            return;
        };
        let scope = self.diff_scope;
        let pid = self.selected_project.clone();
        let sid = self.active_session.clone();
        let checkpoints = self.backend.app.checkpoints.clone();
        self.diff_gen += 1;
        let mine = self.diff_gen;
        self.diff_loading = true;
        self.diff_error = None;
        cx.notify();

        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let res: Result<DiffReport, String> = match scope {
                DiffScope::WorkingTree => git::working_tree_diff(&root)
                    .await
                    .map_err(|e| format!("{e:#}")),
                DiffScope::ThisChat => match (pid, sid) {
                    (Some(p), Some(s)) => {
                        tokio::task::spawn_blocking(move || {
                            checkpoints.diff_since_chat_start(&root, &p, &s)
                        })
                        .await
                        .map_err(|e| format!("{e}"))
                        .and_then(|r| r.map_err(|e| format!("{e:#}")))
                        .map(|opt| match opt {
                            Some(raw) => git::parse_unified_diff(&raw),
                            None => DiffReport::default(),
                        })
                    }
                    _ => Ok(DiffReport::default()),
                },
            };
            let _ = tx.send(res);
        });

        cx.spawn(async move |this, cx| {
            let res = rx.await;
            let _ = this.update(cx, |this, cx| {
                if this.diff_gen != mine {
                    return;
                }
                this.diff_loading = false;
                match res {
                    Ok(Ok(report)) => {
                        if this
                            .diff_selected_file
                            .as_deref()
                            .is_none_or(|sel| !report.files.iter().any(|f| f.path == sel))
                        {
                            this.diff_selected_file =
                                report.files.first().map(|f| f.path.clone());
                        }
                        this.diff_report = Some(report);
                    }
                    Ok(Err(e)) => {
                        this.diff_report = None;
                        this.diff_error = Some(e);
                    }
                    Err(_) => {
                        this.diff_error = Some("Diff refresh was cancelled.".into());
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn diff_drawer_width_bounds(viewport_w: f32) -> (f32, f32) {
        // Reserve room for the left sidebar (288px) and a usable chat composer (~372px+)
        // so opening Diff Review on the default 1080px window never crushes the chat input.
        let max_w = (viewport_w - 660.0).clamp(260.0, 820.0);
        let min_w = 240.0_f32.min(max_w);
        (min_w, max_w)
    }

    pub(super) fn render_diff_drawer(
        &self,
        p: crate::theme::Palette,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let scope = self.diff_scope;
        let report = self.diff_report.as_ref();
        let active_file = report.and_then(|r| {
            self.diff_selected_file
                .as_deref()
                .and_then(|sel| r.files.iter().find(|f| f.path == sel))
                .or_else(|| r.files.first())
        });
        let (min_w, max_w) =
            Self::diff_drawer_width_bounds(window.viewport_size().width.as_f32());
        let drawer_w = self.diff_drawer_width.clamp(min_w, max_w);
        let is_resizing = self.diff_resizing.is_some();

        h_flex()
            .w(px(drawer_w))
            .flex_shrink_0()
            .min_h_0()
            .h_full()
            .bg(p.bg)
            // Draggable left-edge resize handle (double-click resets to default width)
            .child(
                div()
                    .id("diff-drawer-resize-handle")
                    .w(px(6.0))
                    .h_full()
                    .flex_shrink_0()
                    .cursor_col_resize()
                    .flex()
                    .items_center()
                    .justify_center()
                    .bg(if is_resizing {
                        p.accent.opacity(0.22)
                    } else {
                        p.bg.opacity(0.0)
                    })
                    .hover(move |d| d.bg(p.accent.opacity(0.16)))
                    .tooltip(|w, cx| {
                        Tooltip::new("Drag to resize diff panel (double-click to reset)")
                            .build(w, cx)
                    })
                    .on_mouse_down(
                        gpui_kit::MouseButton::Left,
                        cx.listener(move |this, ev: &gpui_kit::MouseDownEvent, _, cx| {
                            cx.stop_propagation();
                            if ev.click_count >= 2 {
                                this.diff_drawer_width = 340.0;
                                this.diff_resizing = None;
                            } else {
                                this.diff_resizing = Some((ev.position.x.as_f32(), drawer_w));
                            }
                            cx.notify();
                        }),
                    )
                    .child(
                        div()
                            .w(px(1.0))
                            .h_full()
                            .bg(if is_resizing { p.accent } else { p.line }),
                    ),
            )
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .min_h_0()
                    .h_full()
                    .bg(p.bg)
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
                            .flex_wrap()
                            .justify_between()
                            .items_center()
                            .gap_x_2()
                            .gap_y_1()
                            .child(
                                h_flex()
                                    .gap_2()
                                    .items_center()
                                    .child(
                                        div()
                                            .text_sm()
                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                            .child("Diff Review"),
                                    )
                                    .when_some(report, |row, r| {
                                        row.child(
                                            div()
                                                .text_xs()
                                                .text_color(p.good)
                                                .child(format!("+{}", r.total_added)),
                                        )
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(p.bad)
                                                .child(format!("-{}", r.total_removed)),
                                        )
                                    }),
                            )
                            .child(
                                h_flex()
                                    .gap_1()
                                    .items_center()
                                    .child(
                                        Button::new("diff-ask-review")
                                            .xsmall()
                                            .primary()
                                            .disabled(self.busy)
                                            .label("Review changes")
                                            .tooltip("Ask the agent to review these changes for bugs & edge cases")
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                let prompt = "Review the current git diff for bugs, edge cases, regressions, and missed tests. Report concrete findings with file paths and line numbers before changing anything.";
                                                this.composer.update(cx, |s, cx| {
                                                    s.set_value(prompt, window, cx)
                                                });
                                                this.send_current(window, cx);
                                            })),
                                    )
                                    .child(
                                        Button::new("diff-refresh")
                                            .xsmall()
                                            .ghost()
                                            .label("↻")
                                            .tooltip("Refresh diff")
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.refresh_diff_drawer(cx);
                                            })),
                                    )
                                    .child(
                                        Button::new("diff-close")
                                            .xsmall()
                                            .ghost()
                                            .label("×")
                                            .tooltip("Close diff drawer (Esc / ⌘⇧D)")
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.show_diff_drawer = false;
                                                this.focus_composer(window, cx);
                                                cx.notify();
                                            })),
                                    ),
                            ),
                    )
                    .child(
                        h_flex().items_center().child(
                            h_flex()
                                .p_0p5()
                                .gap_0p5()
                                .items_center()
                                .rounded(px(7.0))
                                .bg(p.bg)
                                .border_1()
                                .border_color(p.line)
                                .child({
                                    let btn =
                                        Button::new("diff-scope-wt").xsmall().label("Working Tree");
                                    let btn = if scope == DiffScope::WorkingTree {
                                        btn.primary()
                                    } else {
                                        btn.ghost()
                                    };
                                    btn.tooltip("Show all uncommitted Git changes in the workspace")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.diff_scope = DiffScope::WorkingTree;
                                            this.refresh_diff_drawer(cx);
                                        }))
                                })
                                .child({
                                    let btn =
                                        Button::new("diff-scope-chat").xsmall().label("This Chat");
                                    let btn = if scope == DiffScope::ThisChat {
                                        btn.primary()
                                    } else {
                                        btn.ghost()
                                    };
                                    btn.tooltip("Show only changes made during the current chat")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.diff_scope = DiffScope::ThisChat;
                                            this.refresh_diff_drawer(cx);
                                        }))
                                }),
                        ),
                    ),
            )
            // File tabs strip
            .when_some(report.filter(|r| !r.files.is_empty()), |panel, r| {
                panel.child(
                    h_flex()
                        .flex_shrink_0()
                        .flex_wrap()
                        .px_3()
                        .py_1p5()
                        .gap_1()
                        .bg(p.bg)
                        .border_b_1()
                        .border_color(p.line)
                        .children(r.files.iter().enumerate().map(|(fi, f)| {
                            let is_sel = active_file.is_some_and(|af| af.path == f.path);
                            let path_click = f.path.clone();
                            let short = f.path.rsplit('/').next().unwrap_or(&f.path).to_string();
                            h_flex()
                                .id(("diff-file-pill", fi))
                                .cursor_pointer()
                                .px_2()
                                .py(px(2.0))
                                .gap_1()
                                .rounded(px(5.0))
                                .border_1()
                                .border_color(if is_sel { p.accent } else { p.line })
                                .bg(if is_sel { p.accent.opacity(0.14) } else { p.chip })
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.diff_selected_file = Some(path_click.clone());
                                    cx.notify();
                                }))
                                .child(div().text_xs().font_family("Menlo").child(short))
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(p.good)
                                        .child(format!("+{}", f.added)),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(p.bad)
                                        .child(format!("-{}", f.removed)),
                                )
                        })),
                )
            })
            // Diff patch body
            .child(
                div()
                    .id("diff-drawer-body")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .p_3()
                    .when(self.diff_loading, |d| {
                        d.child(div().text_xs().text_color(p.muted).child("Loading diff…"))
                    })
                    .when_some(self.diff_error.clone(), |d, err| {
                        d.child(div().text_xs().text_color(p.bad).child(err))
                    })
                    .when(!self.diff_loading && self.diff_error.is_none(), |d| {
                        if let Some(file) = active_file {
                            let ed_lbl = self.effective_editor_label();
                            let p_open = file.path.clone();
                            let p_ed = file.path.clone();
                            let p_finder = file.path.clone();
                            d.child(
                                v_flex()
                                    .w_full()
                                    .gap_0p5()
                                    .child(
                                        h_flex()
                                            .pb_1()
                                            .gap_2()
                                            .items_center()
                                            .justify_between()
                                            .child(
                                                div()
                                                    .flex_1()
                                                    .min_w_0()
                                                    .text_xs()
                                                    .font_family("Menlo")
                                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                    .text_color(p.muted)
                                                    .truncate()
                                                    .child(file.path.clone()),
                                            )
                                            .child(
                                                h_flex()
                                                    .flex_shrink_0()
                                                    .gap_1()
                                                    .child({
                                                        let diff_runs_code = self
                                                            .selected_project
                                                            .as_deref()
                                                            .and_then(|pid| {
                                                                self.cached_project_file(
                                                                    pid, &file.path,
                                                                )
                                                            })
                                                            .is_some_and(|f| f.runs_code);
                                                        self.render_open_file_button(
                                                            "diff-file-open",
                                                            p_open.clone(),
                                                            diff_runs_code,
                                                            ed_lbl.clone(),
                                                            p,
                                                            cx,
                                                        )
                                                    })
                                                    .when_some(ed_lbl, |row, ed| {
                                                        row.child(
                                                            Button::new("diff-file-ed")
                                                                .xsmall()
                                                                .ghost()
                                                                .label(ed.clone())
                                                                .tooltip(format!("Open in default code editor ({ed})"))
                                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                                    this.open_project_file(p_ed.clone(), "editor", cx);
                                                                })),
                                                        )
                                                    })
                                                    .child(
                                                        Button::new("diff-file-finder")
                                                            .xsmall()
                                                            .ghost()
                                                            .icon(IconName::FolderOpen)
                                                            .tooltip("Reveal in Finder")
                                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                                this.open_project_file(p_finder.clone(), "finder", cx);
                                                            })),
                                                    ),
                                            ),
                                    )
                                    .children({
                                        const MAX_PATCH_LINES: usize = 600;
                                        let total_lines = file.patch.lines().count();
                                        let mut rows: Vec<gpui_kit::AnyElement> = file
                                            .patch
                                            .lines()
                                            .take(MAX_PATCH_LINES)
                                            .map(|line| {
                                                let (bg, fg) = if line.starts_with('+') && !line.starts_with("+++") {
                                                    (p.good.opacity(0.14), p.good)
                                                } else if line.starts_with('-') && !line.starts_with("---") {
                                                    (p.bad.opacity(0.14), p.bad)
                                                } else if line.starts_with("@@") {
                                                    (p.accent.opacity(0.12), p.accent)
                                                } else {
                                                    (p.bg, p.text)
                                                };
                                                div()
                                                    .px_1()
                                                    .bg(bg)
                                                    .text_xs()
                                                    .font_family("Menlo")
                                                    .text_color(fg)
                                                    .child(line.to_string())
                                                    .into_any_element()
                                            })
                                            .collect();
                                        if total_lines > MAX_PATCH_LINES {
                                            rows.push(
                                                div()
                                                    .px_1()
                                                    .py_1()
                                                    .text_xs()
                                                    .text_color(p.muted)
                                                    .child(format!(
                                                        "… {} more lines truncated (open file in editor to view full file)",
                                                        total_lines - MAX_PATCH_LINES
                                                    ))
                                                    .into_any_element(),
                                            );
                                        }
                                        rows
                                    }),
                            )
                        } else {
                            d.child(div().text_xs().text_color(p.muted).child(
                                match scope {
                                    DiffScope::WorkingTree => "No uncommitted changes in the working tree.",
                                    DiffScope::ThisChat => "No changes recorded since this chat started.",
                                },
                            ))
                        }
                    }),
            ),
            )
    }

    // --- Opening highlighted project files (default app, default code editor, Finder) ---

    pub(super) fn effective_editor_label(&self) -> Option<String> {
        let configured = self.backend.app.default_editor();
        let resolved = files::resolve_default_editor(configured.as_deref())?;
        Some(files::short_editor_label(resolved).to_string())
    }

    /// Renders an `Open` button for a project file. When opening the file in its default macOS app
    /// could execute code outside the sandbox (`runs_code`), anchors an inline confirmation popover
    /// directly to the `Open` button instead of jumping to a top-of-window banner.
    pub(super) fn render_open_file_button(
        &self,
        id: impl Into<SharedString>,
        path: String,
        runs_code: bool,
        ed_label: Option<String>,
        p: crate::theme::Palette,
        cx: &mut Context<Self>,
    ) -> gpui_kit::AnyElement {
        let id_str: SharedString = id.into();
        if !runs_code {
            return Button::new(id_str)
                .ghost()
                .xsmall()
                .label("Open")
                .tooltip("Open in default system app")
                .on_click(cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    this.open_project_file(path.clone(), "default", cx);
                }))
                .into_any_element();
        }

        let entity = cx.entity().clone();
        let trigger = InlineOpenFileTrigger {
            id: SharedString::from(format!("{id_str}-trig")),
            text_color: p.muted,
            hover_bg: p.chip,
            hover_text: p.text,
            selected: false,
        };
        let pop_id = SharedString::from(format!("{id_str}-pop"));
        let wrap_id = SharedString::from(format!("{id_str}-wrap"));

        div()
            .id(wrap_id)
            .flex_shrink_0()
            .on_mouse_down(gpui_kit::MouseButton::Left, |_, _, cx| {
                cx.stop_propagation();
            })
            .on_click(|_, _, cx| {
                cx.stop_propagation();
            })
            .child(
                Popover::new(pop_id)
                    .anchor(Anchor::BottomRight)
                    .arrow(true)
                    .trigger(trigger)
                    .content(move |_, _, _| {
                        let ent_force = entity.clone();
                        let ent_ed = entity.clone();
                        let ent_finder = entity.clone();
                        let p_force = path.clone();
                        let p_ed = path.clone();
                        let p_finder = path.clone();
                        let display = path.clone();
                        let ed_opt = ed_label.clone();
                        let id_force = SharedString::from(format!("{id_str}-force"));
                        let id_ed = SharedString::from(format!("{id_str}-ed"));
                        let id_finder = SharedString::from(format!("{id_str}-finder"));
                        v_flex()
                            .w(px(300.0))
                            .gap_2()
                            .child(
                                v_flex()
                                    .gap_0p5()
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                            .text_color(p.text)
                                            .child("Open in default app?"),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(p.muted)
                                            .child(format!(
                                                "Opening \"{display}\" in its default macOS app could run code or scripts outside the sandbox."
                                            )),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .flex_wrap()
                                    .gap_1p5()
                                    .items_center()
                                    .child(
                                        Button::new(id_force)
                                            .primary()
                                            .xsmall()
                                            .label("Open in default app")
                                            .on_click(move |_, _, cx| {
                                                ent_force.update(cx, |this, cx| {
                                                    this.open_project_file(
                                                        p_force.clone(),
                                                        "default_force",
                                                        cx,
                                                    );
                                                });
                                            }),
                                    )
                                    .when_some(ed_opt, |row, ed| {
                                        row.child(
                                            Button::new(id_ed)
                                                .xsmall()
                                                .label(format!("Open in {ed}"))
                                                .on_click(move |_, _, cx| {
                                                    ent_ed.update(cx, |this, cx| {
                                                        this.open_project_file(
                                                            p_ed.clone(),
                                                            "editor",
                                                            cx,
                                                        );
                                                    });
                                                }),
                                        )
                                    })
                                    .child(
                                        Button::new(id_finder)
                                            .ghost()
                                            .xsmall()
                                            .label("Finder")
                                            .on_click(move |_, _, cx| {
                                                ent_finder.update(cx, |this, cx| {
                                                    this.open_project_file(
                                                        p_finder.clone(),
                                                        "finder",
                                                        cx,
                                                    );
                                                });
                                            }),
                                    ),
                            )
                    }),
            )
            .into_any_element()
    }

    pub(super) fn open_project_file(&mut self, path: String, how: &'static str, cx: &mut Context<Self>) {
        let Some(pid) = self.selected_project.clone() else {
            return;
        };
        match files::open_file_for_chat(
            &self.backend.app,
            &pid,
            self.active_session.as_deref(),
            &path,
            how,
            None,
        ) {
            Ok(()) => {
                self.file_open_error = None;
            }
            Err(e) => {
                self.file_open_error = Some(format!("{e:#}"));
            }
        }
        cx.notify();
    }

    // --- Global Expand/Collapse & In-Chat Transcript Find ---

    pub(super) fn work_group_ranges(&self) -> Vec<(usize, usize, usize)> {
        let mut ranges = Vec::new();
        let mut i = 0;
        while i < self.blocks.len() {
            if is_work_block(&self.blocks[i]) {
                let start = i;
                while i < self.blocks.len() && is_work_block(&self.blocks[i]) {
                    i += 1;
                }
                let group_id = work_group_id(&self.blocks[start]).unwrap_or(start);
                ranges.push((group_id, start, i));
            } else {
                i += 1;
            }
        }
        ranges
    }

    pub(super) fn toggle_all_tools(&mut self, cx: &mut Context<Self>) {
        let ranges = self.work_group_ranges();
        let mut tool_groups = Vec::new();
        let mut cli_groups = Vec::new();
        for (gid, start, end) in &ranges {
            let slice = &self.blocks[*start..*end];
            if slice.iter().any(|b| matches!(b, ChatBlock::ToolCall(_))) {
                tool_groups.push(*gid);
                for (cid, _, _) in cli_sub_group_ranges(slice) {
                    cli_groups.push(cid);
                }
            }
        }
        let any_closed = tool_groups
            .iter()
            .any(|gid| !self.expanded_work_groups.contains(gid))
            || cli_groups
                .iter()
                .any(|cid| !self.expanded_cli_groups.contains(cid))
            || self
                .blocks
                .iter()
                .any(|b| matches!(b, ChatBlock::ToolCall(tc) if !tc.open));

        if any_closed {
            for gid in tool_groups {
                self.expanded_work_groups.insert(gid);
            }
            for cid in cli_groups {
                self.expanded_cli_groups.insert(cid);
            }
            for block in &mut self.blocks {
                if let ChatBlock::ToolCall(tc) = block {
                    tc.open = true;
                }
            }
        } else {
            for block in &mut self.blocks {
                if let ChatBlock::ToolCall(tc) = block {
                    tc.open = false;
                }
            }
            for cid in cli_groups {
                self.expanded_cli_groups.remove(&cid);
            }
            for (gid, start, end) in ranges {
                let has_open_thought = self.blocks[start..end]
                    .iter()
                    .any(|b| matches!(b, ChatBlock::Thinking { open: true, .. }));
                if !has_open_thought {
                    self.expanded_work_groups.remove(&gid);
                }
            }
        }
        cx.notify();
    }

    pub(super) fn toggle_all_thinking(&mut self, cx: &mut Context<Self>) {
        let ranges = self.work_group_ranges();
        let mut thought_groups = Vec::new();
        for (gid, start, end) in &ranges {
            if self.blocks[*start..*end]
                .iter()
                .any(|b| matches!(b, ChatBlock::Thinking { .. }))
            {
                thought_groups.push(*gid);
            }
        }
        let any_closed = thought_groups
            .iter()
            .any(|gid| !self.expanded_work_groups.contains(gid))
            || self
                .blocks
                .iter()
                .any(|b| matches!(b, ChatBlock::Thinking { open, .. } if !*open));

        if any_closed {
            for gid in thought_groups {
                self.expanded_work_groups.insert(gid);
            }
            for block in &mut self.blocks {
                if let ChatBlock::Thinking { open, .. } = block {
                    *open = true;
                }
            }
        } else {
            for block in &mut self.blocks {
                if let ChatBlock::Thinking { open, .. } = block {
                    *open = false;
                }
            }
            for (gid, start, end) in ranges {
                let has_open_tool = self.blocks[start..end]
                    .iter()
                    .any(|b| matches!(b, ChatBlock::ToolCall(tc) if tc.open));
                if !has_open_tool {
                    self.expanded_work_groups.remove(&gid);
                }
            }
        }
        cx.notify();
    }

    pub(super) fn toggle_transcript_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.show_transcript_find = !self.show_transcript_find;
        if self.show_transcript_find {
            self.transcript_find_idx = 0;
            self.transcript_find_input
                .update(cx, |s, cx| s.focus(window, cx));
        } else {
            self.transcript_find_input
                .update(cx, |s, cx| s.set_value("", window, cx));
            self.focus_composer(window, cx);
        }
        cx.notify();
    }

    pub(super) fn transcript_find_matches(&self, query: &str) -> Vec<usize> {
        let q = query.trim().to_ascii_lowercase();
        if q.is_empty() {
            return Vec::new();
        }
        self.blocks
            .iter()
            .enumerate()
            .filter_map(|(i, b)| {
                let hay = match b {
                    ChatBlock::User { text, .. } => text.as_str(),
                    ChatBlock::Assistant { text, .. } => text.as_str(),
                    ChatBlock::Thinking { text, .. } => text.as_str(),
                    ChatBlock::ToolCall(tc) => tc.subject.as_str(),
                    ChatBlock::Compaction { summary, .. } => summary.as_str(),
                    ChatBlock::StatusNote { text, .. } => text.as_str(),
                };
                hay.to_ascii_lowercase().contains(&q).then_some(i)
            })
            .collect()
    }

    pub(super) fn step_transcript_find(&mut self, forward: bool, cx: &mut Context<Self>) {
        let query = self.transcript_find_input.read(cx).value().to_string();
        let matches = self.transcript_find_matches(&query);
        if matches.is_empty() {
            return;
        }
        let len = matches.len();
        let cur = self.transcript_find_idx % len;
        self.transcript_find_idx = if forward {
            (cur + 1) % len
        } else if cur == 0 {
            len - 1
        } else {
            cur - 1
        };
        let block_idx = matches[self.transcript_find_idx];
        for (gid, start, end) in self.work_group_ranges() {
            if block_idx >= start && block_idx < end {
                self.expanded_work_groups.insert(gid);
                let rel = block_idx - start;
                for (cid, cstart, cend) in cli_sub_group_ranges(&self.blocks[start..end]) {
                    if rel >= cstart && rel < cend {
                        self.expanded_cli_groups.insert(cid);
                    }
                }
                match &mut self.blocks[block_idx] {
                    ChatBlock::Thinking { open, .. } => *open = true,
                    ChatBlock::ToolCall(tc) => tc.open = true,
                    _ => {}
                }
                break;
            }
        }
        let max_y = self.scroll_handle.max_offset().y.as_f32();
        if max_y > 0.0 && !self.blocks.is_empty() {
            let ratio = (block_idx as f32) / (self.blocks.len() as f32);
            self.auto_scroll = false;
            self.scroll_handle
                .set_offset(point(px(0.0), px(-(ratio * max_y))));
        }
        cx.notify();
    }

    pub(super) fn render_transcript_find_bar(
        &self,
        p: crate::theme::Palette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let query = self.transcript_find_input.read(cx).value().to_string();
        let matches = self.transcript_find_matches(&query);
        let status = if query.trim().is_empty() {
            String::new()
        } else if matches.is_empty() {
            "0 matches".into()
        } else {
            format!(
                "{} / {}",
                (self.transcript_find_idx % matches.len()) + 1,
                matches.len()
            )
        };
        h_flex()
            .flex_shrink_0()
            .px_4()
            .py_1p5()
            .gap_2()
            .items_center()
            .bg(p.panel)
            .border_b_1()
            .border_color(p.line)
            .child(
                div()
                    .w(px(260.0))
                    .child(Input::new(&self.transcript_find_input).small()),
            )
            .child(div().text_xs().text_color(p.muted).child(status))
            .child(
                Button::new("find-prev")
                    .xsmall()
                    .ghost()
                    .disabled(matches.is_empty())
                    .label("↑")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.step_transcript_find(false, cx);
                    })),
            )
            .child(
                Button::new("find-next")
                    .xsmall()
                    .ghost()
                    .disabled(matches.is_empty())
                    .label("↓")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.step_transcript_find(true, cx);
                    })),
            )
            .child(
                Button::new("find-close")
                    .xsmall()
                    .ghost()
                    .label("×")
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.toggle_transcript_find(window, cx);
                    })),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diff_drawer_width_bounds_preserves_composer_room() {
        // Default 1080px window: reserves ~288px sidebar + ~372px+ chat column
        let (min_w, max_w) = ChatWindow::diff_drawer_width_bounds(1080.0);
        assert_eq!(min_w, 240.0);
        assert_eq!(max_w, 420.0);
        assert!((min_w..=max_w).contains(&340.0));

        // Narrow minimum window (720px): clamps safely with min <= max
        let (min_n, max_n) = ChatWindow::diff_drawer_width_bounds(720.0);
        assert_eq!(min_n, 240.0);
        assert_eq!(max_n, 260.0);
        assert!(min_n <= max_n);

        // Ultrawide window: caps at 820px
        let (min_w_big, max_w_big) = ChatWindow::diff_drawer_width_bounds(2200.0);
        assert_eq!(min_w_big, 240.0);
        assert_eq!(max_w_big, 820.0);
    }
}
