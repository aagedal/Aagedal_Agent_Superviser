//! Assistant Quote/Cite chips, lightweight `/btw` Side Chat pane, and `/clear` session divider.

use super::*;

#[derive(Clone, Debug)]
pub(super) struct AssistantQuote {
    pub(super) id: usize,
    pub(super) source_block_idx: usize,
    pub(super) source_project_id: Option<String>,
    pub(super) source_session_id: Option<String>,
    /// When set, this quote originates from a workspace file selection `(rel_path, start_line, end_line)`.
    pub(super) source_file: Option<(String, usize, usize)>,
    pub(super) label: String,
    pub(super) excerpt: String,
}

impl AssistantQuote {
    pub(super) fn from_reply(
        id: usize,
        source_block_idx: usize,
        source_project_id: Option<String>,
        source_session_id: Option<String>,
        raw_text: &str,
    ) -> Self {
        let clean = minimap::strip_markdown_preview(raw_text, 480);
        let label = minimap::strip_markdown_preview(raw_text, 44);
        Self {
            id,
            source_block_idx,
            source_project_id,
            source_session_id,
            source_file: None,
            label: if label.is_empty() {
                "Quoted reply".into()
            } else {
                label
            },
            excerpt: clean,
        }
    }

    pub(super) fn from_file_selection(
        id: usize,
        rel_path: &str,
        start_line: usize,
        end_line: usize,
        snippet: &str,
    ) -> Self {
        let file_name = rel_path.rsplit('/').next().unwrap_or(rel_path);
        let label = if start_line == end_line {
            format!("{file_name}:{start_line}")
        } else {
            format!("{file_name}:{start_line}-{end_line}")
        };
        let excerpt: String = snippet.chars().take(1_600).collect();
        Self {
            id,
            source_block_idx: usize::MAX,
            source_project_id: None,
            source_session_id: None,
            source_file: Some((rel_path.to_string(), start_line, end_line)),
            label,
            excerpt,
        }
    }
}

/// Prepends quoted assistant passages and file selections cleanly to both display and wire prompt text.
pub(super) fn prepend_assistant_quotes(
    base_display: &str,
    base_prompt: &str,
    quotes: &[AssistantQuote],
) -> (String, String) {
    if quotes.is_empty() {
        return (base_display.to_string(), base_prompt.to_string());
    }
    let mut quote_lines = Vec::with_capacity(quotes.len());
    for q in quotes {
        if let Some((path, start, end)) = q.source_file.as_ref() {
            let ext = path
                .rsplit('.')
                .next()
                .filter(|e| e.len() <= 10 && e.chars().all(|c| c.is_ascii_alphanumeric()))
                .unwrap_or("");
            let range_lbl = if start == end {
                format!("{path}:{start}")
            } else {
                format!("{path}:{start}-{end}")
            };
            quote_lines.push(format!(
                "From `{range_lbl}`:\n```{ext}\n{}\n```",
                q.excerpt.trim_end_matches('\n')
            ));
        } else {
            quote_lines.push(format!("> {}", q.excerpt));
        }
    }
    let prefix = quote_lines.join("\n\n");
    let display = if base_display.trim().is_empty() {
        prefix.clone()
    } else {
        format!("{prefix}\n\n{base_display}")
    };
    let prompt = if base_prompt.trim().is_empty() {
        prefix
    } else {
        format!("{prefix}\n\n{base_prompt}")
    };
    (display, prompt)
}

#[derive(Clone, Debug)]
pub(super) struct SideChatMessage {
    pub(super) id: usize,
    pub(super) is_user: bool,
    pub(super) text: String,
    pub(super) is_error: bool,
}

/// Builds a compact context digest of the main thread (up to ~3,500 chars) to seed `/btw` side chats.
pub(super) fn build_side_chat_context(blocks: &[ChatBlock], focus_excerpt: Option<&str>) -> String {
    let mut sections = Vec::new();
    if let Some(ex) = focus_excerpt.filter(|s| !s.trim().is_empty()) {
        sections.push(format!("Focused passage:\n{}", ex.trim()));
    }
    let clamp_text = |s: &str, max_chars: usize| -> String {
        let trimmed = s.trim();
        if trimmed.chars().count() <= max_chars {
            trimmed.to_string()
        } else {
            let cut: String = trimmed.chars().take(max_chars.saturating_sub(1)).collect();
            format!("{}…", cut.trim_end())
        }
    };
    let mut recent: Vec<String> = Vec::new();
    for b in blocks.iter().rev() {
        match b {
            ChatBlock::SessionDivider { .. } => break,
            ChatBlock::User { text, .. } if !text.trim().is_empty() => {
                recent.push(format!("User: {}", clamp_text(text, 420)));
            }
            ChatBlock::Assistant { text, .. } if !text.trim().is_empty() => {
                recent.push(format!("Assistant: {}", clamp_text(text, 620)));
            }
            _ => {}
        }
        if recent.len() >= 6 {
            break;
        }
    }
    recent.reverse();
    if !recent.is_empty() {
        sections.push(recent.join("\n\n"));
    }
    sections.join("\n\n")
}

/// If the user recently copied a passage from `reply_text` (e.g. highlighted text + `⌘C`),
/// prefers that exact excerpt over quoting the entire reply.
fn preferred_passage_from_clipboard(reply_text: &str, cx: &App) -> Option<String> {
    let clip = cx.read_from_clipboard()?.text()?;
    let trimmed = clip.trim();
    if trimmed.len() < 4 || trimmed.len() > 2000 {
        return None;
    }
    let norm_clip: String = trimmed.split_whitespace().collect::<Vec<_>>().join(" ");
    let norm_reply: String = reply_text.split_whitespace().collect::<Vec<_>>().join(" ");
    (norm_clip.len() < norm_reply.len() && norm_reply.contains(&norm_clip)).then_some(trimmed.to_string())
}

impl ChatWindow {
    /// Attaches an assistant reply (or its copied highlighted selection) as a clickable quote chip
    /// in the composer.
    pub(super) fn quote_assistant_block(
        &mut self,
        block_idx: usize,
        reply_text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let passage = preferred_passage_from_clipboard(reply_text, cx);
        let effective = passage.as_deref().unwrap_or(reply_text);
        if passage.is_none()
            && self.pending_quotes.iter().any(|q| {
                q.source_block_idx == block_idx
                    && q.source_project_id == self.selected_project
                    && q.source_session_id == self.active_session
            })
        {
            self.focus_composer(window, cx);
            return;
        }
        let id = self.alloc_image_id();
        self.pending_quotes.push(AssistantQuote::from_reply(
            id,
            block_idx,
            self.selected_project.clone(),
            self.active_session.clone(),
            effective,
        ));
        self.focus_composer(window, cx);
        cx.notify();
    }

    /// Opens the right-side `/btw` side chat pane, optionally seeded with a focused passage and/or
    /// an initial question to send immediately.
    pub(super) fn open_side_chat(
        &mut self,
        focus_excerpt: Option<String>,
        initial_question: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.show_side_chat = true;
        self.right_dock_tab = file_viewer::RightDockTab::SideChat;
        if let Some(ex) = focus_excerpt {
            let narrowed = preferred_passage_from_clipboard(&ex, cx).unwrap_or(ex);
            self.side_chat_focus = Some(minimap::strip_markdown_preview(&narrowed, 480));
        }
        if let Some(q) = initial_question.filter(|s| !s.trim().is_empty()) {
            if self.side_chat_busy {
                self.side_chat_input.update(cx, |s, cx| {
                    s.set_value(q, window, cx);
                    s.focus(window, cx);
                });
            } else {
                self.send_side_chat_question(q, cx);
                self.side_chat_input.update(cx, |s, cx| s.focus(window, cx));
            }
        } else {
            self.side_chat_input.update(cx, |s, cx| s.focus(window, cx));
        }
        cx.notify();
    }

    pub(super) fn close_side_chat(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.show_side_chat = false;
        self.focus_composer(window, cx);
        cx.notify();
    }

    pub(super) fn submit_side_chat_input(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let q = self.side_chat_input.read(cx).value().trim().to_string();
        if q.is_empty() || self.side_chat_busy {
            return;
        }
        self.side_chat_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.send_side_chat_question(q, cx);
    }

    pub(super) fn send_side_chat_question(&mut self, question: String, cx: &mut Context<Self>) {
        let uid = self.alloc_image_id();
        let history: Vec<(String, String)> = self
            .side_chat_messages
            .iter()
            .filter(|m| !m.is_error)
            .map(|m| {
                (
                    if m.is_user {
                        "user".to_string()
                    } else {
                        "assistant".to_string()
                    },
                    m.text.clone(),
                )
            })
            .collect();
        self.side_chat_messages.push(SideChatMessage {
            id: uid,
            is_user: true,
            text: question.clone(),
            is_error: false,
        });
        self.side_chat_busy = true;
        self.side_chat_gen = self.side_chat_gen.wrapping_add(1);
        let req_gen = self.side_chat_gen;
        let thread_context =
            build_side_chat_context(&self.blocks, self.side_chat_focus.as_deref());
        let preferred_model = self.loaded_explain_model().map(|(id, _)| id);
        let app = self.backend.app.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let res = explain::ask_side_chat(
                &app,
                &thread_context,
                &history,
                &question,
                preferred_model.as_deref(),
            )
            .await
            .map_err(|e| format!("{e:#}"));
            let _ = tx.send(res);
        });
        cx.spawn(async move |this, cx| {
            let res = match rx.await {
                Ok(r) => r,
                Err(_) => Err("Side chat request was interrupted.".into()),
            };
            let _ = this.update(cx, |this, cx| {
                if this.side_chat_gen != req_gen {
                    return;
                }
                this.side_chat_busy = false;
                let aid = this.alloc_image_id();
                match res {
                    Ok(reply) => this.side_chat_messages.push(SideChatMessage {
                        id: aid,
                        is_user: false,
                        text: reply,
                        is_error: false,
                    }),
                    Err(err) => this.side_chat_messages.push(SideChatMessage {
                        id: aid,
                        is_user: false,
                        text: err,
                        is_error: true,
                    }),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// Inserts a side-chat takeaway into the main composer without wiping an existing draft.
    pub(super) fn add_side_chat_reply_to_main(
        &mut self,
        reply: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let cur = self.composer.read(cx).value().to_string();
        let snippet = format!("From side chat:\n> {}", minimap::strip_markdown_preview(reply, 600));
        let next = if cur.trim().is_empty() {
            format!("{snippet}\n\n")
        } else {
            format!("{cur}\n\n{snippet}\n\n")
        };
        self.composer.update(cx, |s, cx| {
            s.set_value(next, window, cx);
            s.focus(window, cx);
        });
        self.show_toast("Added side-chat takeaway to main composer.".into(), None, cx);
        cx.notify();
    }

    /// Promotes the active `/btw` side-chat conversation into a full forked thread in the same
    /// project (preserving parent thread context + checkpoints when applicable) and opens it.
    pub(super) fn fork_side_chat_to_thread(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(pid) = self.selected_project.clone() else {
            self.show_toast("Select a project first to fork side chat.".into(), None, cx);
            return;
        };
        let side_messages: Vec<(bool, String)> = self
            .side_chat_messages
            .iter()
            .filter(|m| !m.is_error && !m.text.trim().is_empty())
            .map(|m| (m.is_user, m.text.clone()))
            .collect();
        if side_messages.is_empty() {
            return;
        }
        let parent_sid = if self.engine == ChatEngine::Builtin {
            self.active_session.clone()
        } else {
            None
        };
        let focus = self.side_chat_focus.clone();
        match superviser_backend::agent::fork_from_side_chat(
            &self.backend.app,
            &pid,
            parent_sid.as_deref(),
            &side_messages,
            focus.as_deref(),
        ) {
            Ok(forked) => {
                self.side_chat_gen = self.side_chat_gen.wrapping_add(1);
                self.side_chat_messages.clear();
                self.side_chat_focus = None;
                self.side_chat_busy = false;
                self.show_side_chat = false;
                let new_id = forked.id.clone();
                self.refresh_sessions(cx);
                self.open_session(pid, new_id, ChatEngine::Builtin, window, cx);
                self.show_toast("Forked side chat into a new thread.".into(), None, cx);
            }
            Err(e) => {
                self.show_toast(format!("Could not fork side chat: {e:#}"), None, cx);
            }
        }
    }

    /// Handles `/clear`: inserts a visual "New session" divider while keeping earlier messages
    /// visible above it for reference, and starts a clean fresh context on the next message.
    pub(super) fn handle_clear_session_divider(
        &mut self,
        cx: &mut Context<Self>,
    ) {
        if self.busy || self.compacting {
            self.show_toast("Wait for the current turn to finish before /clear.".into(), None, cx);
            return;
        }
        if self.blocks.is_empty()
            || matches!(self.blocks.last(), Some(ChatBlock::SessionDivider { .. }))
        {
            return;
        }
        // Detach prior session state cleanly (mirroring harness-switch detachment) so checkpoints,
        // citations, and msg_index values for the new session start cleanly at 0 without colliding
        // with pre-divider blocks.
        self.chat_gen += 1;
        self.loading_chat_gen = None;
        self.loading_chat_events.clear();
        self.builtin_msg_count = 0;
        self.seal_live_blocks();
        for block in &mut self.blocks {
            match block {
                ChatBlock::User { key, msg_index, .. } => {
                    *key = None;
                    *msg_index = None;
                }
                ChatBlock::Assistant { msg_index, .. } => {
                    *msg_index = None;
                }
                ChatBlock::ToolCall(tc) => {
                    tc.approval = None;
                    if matches!(tc.status.as_str(), "waiting for you" | "running…") {
                        tc.status.clear();
                    }
                }
                _ => {}
            }
        }
        let id = self.next_id();
        self.blocks.push(ChatBlock::SessionDivider {
            id,
            label: "New session".into(),
        });
        self.active_session = None;
        self.active_parent_id = None;
        self.usage = None;
        self.checkpoints.clear();
        self.can_redo = false;
        self.rewind_menu_msg = None;
        self.citations_by_msg.clear();
        self.expanded_citation = None;
        self.expanded_citation_full = None;
        self.loading_citation_full = None;
        self.expanded_consulted_msgs.clear();
        self.tasks.clear();
        self.tasks_expanded = false;
        self.subagents.clear();
        self.inspected_subagent = None;
        self.subagent_full_view = false;
        self.subagent_followup_error = None;
        self.patch_previews.clear();
        self.patch_busy.clear();
        self.patch_three_way_ready.clear();
        self.patch_notice.clear();
        self.expanded_patch_preview.clear();
        self.confirm_discard_subagent_patch = None;
        self.active_goal = None;
        self.goal_interrupted_recovery = false;
        self.pending_send = None;
        self.queued_followups.clear();
        self.queue_paused = false;
        self.pending_harness_switch = None;
        self.mid_thread_model_warning = None;
        self.pending_handoff = None;
        self.prompt_context_breakdown = None;
        self.last_turn_metrics = None;
        self.session_metrics = TurnMetrics::default();
        self.timeline_minimap_view
            .update(cx, |m, cx| m.reset_hover(cx));
        self.side_chat_focus = None;
        self.show_toast(
            "Started a fresh context — earlier messages stay visible above the divider.".into(),
            None,
            cx,
        );
        self.jump_to_bottom();
        cx.notify();
    }

    pub(super) fn render_side_chat_drawer(
        &self,
        p: crate::theme::Palette,
        is_dark: bool,
        cx: &mut Context<Self>,
    ) -> Div {
        let model_label = self
            .loaded_explain_model()
            .map(|(_, name)| name)
            .unwrap_or_else(|| "No local model loaded".into());

        v_flex()
            .size_full()
            .min_h_0()
            .bg(if is_dark { p.surface_subtle } else { p.panel })
            .child(
                h_flex()
                    .h(px(40.0))
                    .flex_shrink_0()
                    .px_3()
                    .gap_2()
                    .items_center()
                    .justify_between()
                    .border_b_1()
                    .border_color(p.line.opacity(0.75))
                    .child(
                        h_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_1p5()
                            .items_center()
                            .child(
                                Icon::new(IconName::MessagesSquare)
                                    .size(px(13.5))
                                    .flex_shrink_0()
                                    .text_color(p.accent),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .text_color(p.text)
                                    .truncate()
                                    .child("Side chat (/btw)"),
                            ),
                    )
                    .child(
                        h_flex()
                            .flex_shrink_0()
                            .gap_1()
                            .items_center()
                            .when(!self.side_chat_messages.is_empty(), |row| {
                                row.when(self.selected_project.is_some(), |r| {
                                    r.child(
                                        Button::new("side-chat-fork")
                                            .ghost()
                                            .xsmall()
                                            .icon(IconName::GitBranch)
                                            .label("Fork")
                                            .tooltip("Fork this side chat into a full thread with parent context")
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.fork_side_chat_to_thread(window, cx);
                                            })),
                                    )
                                })
                                .child(
                                    Button::new("side-chat-clear")
                                        .ghost()
                                        .xsmall()
                                        .label("Clear")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.side_chat_gen =
                                                this.side_chat_gen.wrapping_add(1);
                                            this.side_chat_messages.clear();
                                            this.side_chat_focus = None;
                                            this.side_chat_busy = false;
                                            cx.notify();
                                        })),
                                )
                            })
                            .child(
                                Button::new("side-chat-close")
                                    .ghost()
                                    .xsmall()
                                    .icon(IconName::Close)
                                    .tooltip("Close side chat")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.close_side_chat(window, cx);
                                    })),
                            ),
                    ),
            )
            // Context subtitle / focused passage
            .child(
                v_flex()
                    .flex_shrink_0()
                    .px_3()
                    .py_1p5()
                    .gap_1()
                    .border_b_1()
                    .border_color(p.line.opacity(0.55))
                    .child(
                        div()
                            .text_size(px(10.5))
                            .text_color(p.muted)
                            .truncate()
                            .child(format!(
                                "Separate from main history · {model_label}"
                            )),
                    )
                    .when_some(self.side_chat_focus.clone(), |col, focus| {
                        col.child(
                            h_flex()
                                .px_2()
                                .py_1()
                                .gap_1p5()
                                .items_center()
                                .justify_between()
                                .rounded(crate::design::radius::SM)
                                .bg(p.accent.opacity(0.09))
                                .border_1()
                                .border_color(p.accent.opacity(0.28))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .text_size(px(11.0))
                                        .text_color(p.text.opacity(0.9))
                                        .truncate()
                                        .child(format!("“{focus}”")),
                                )
                                .child(
                                    Button::new("side-chat-clear-focus")
                                        .ghost()
                                        .xsmall()
                                        .label("×")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.side_chat_focus = None;
                                            cx.notify();
                                        })),
                                ),
                        )
                    }),
            )
            // Message list
            .child(
                div()
                    .id("side-chat-messages")
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .overflow_y_scrollbar()
                    .p_3()
                    .child(
                        v_flex()
                            .w_full()
                            .gap_2p5()
                            .when(self.side_chat_messages.is_empty(), |col| {
                                col.child(
                                    div()
                                        .py_4()
                                        .text_xs()
                                        .text_color(p.muted)
                                        .child("Ask a quick side question about this thread without adding to its history. Use “Add to chat” on any reply to bring conclusions back."),
                                )
                            })
                            .children(self.side_chat_messages.iter().cloned().map(|msg| {
                                if msg.is_user {
                                    v_flex()
                                        .w_full()
                                        .items_end()
                                        .child(
                                            div()
                                                .max_w(px(280.0))
                                                .px_2p5()
                                                .py_1p5()
                                                .rounded(crate::design::radius::LG)
                                                .bg(p.user_bubble_bg)
                                                .border_1()
                                                .border_color(p.user_bubble_border)
                                                .text_xs()
                                                .text_color(p.user_bubble_text)
                                                .child(msg.text),
                                        )
                                        .into_any_element()
                                } else {
                                    let reply_for_add = msg.text.clone();
                                    let reply_id = msg.id;
                                    v_flex()
                                        .w_full()
                                        .gap_1()
                                        .child(
                                            div()
                                                .w_full()
                                                .text_xs()
                                                .text_color(if msg.is_error { p.bad } else { p.text })
                                                .child(
                                                    TextView::markdown(
                                                        ("side-chat-md", reply_id),
                                                        msg.text,
                                                    )
                                                    .selectable(true),
                                                ),
                                        )
                                        .when(!msg.is_error, |col| {
                                            col.child(
                                                h_flex().gap_1().child(
                                                    Button::new(("side-add-main", reply_id))
                                                        .ghost()
                                                        .xsmall()
                                                        .icon(IconName::Plus)
                                                        .label("Add to chat")
                                                        .tooltip("Insert this takeaway into the main composer")
                                                        .on_click(cx.listener(
                                                            move |this, _, window, cx| {
                                                                this.add_side_chat_reply_to_main(
                                                                    &reply_for_add,
                                                                    window,
                                                                    cx,
                                                                );
                                                            },
                                                        )),
                                                ),
                                            )
                                        })
                                        .into_any_element()
                                }
                            }))
                            .when(self.side_chat_busy, |col| {
                                col.child(
                                    h_flex()
                                        .gap_1p5()
                                        .items_center()
                                        .child(
                                            div()
                                                .size(px(6.5))
                                                .rounded_full()
                                                .bg(p.accent),
                                        )
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(p.muted)
                                                .child("Thinking…"),
                                        ),
                                )
                            }),
                    ),
            )
            // Side chat input bar
            .child(
                h_flex()
                    .flex_shrink_0()
                    .p_2p5()
                    .gap_1p5()
                    .items_center()
                    .border_t_1()
                    .border_color(p.line.opacity(0.75))
                    .child(div().flex_1().min_w_0().child(Input::new(&self.side_chat_input).small()))
                    .child(
                        Button::new("side-chat-send")
                            .primary()
                            .small()
                            .disabled(self.side_chat_busy)
                            .label("Ask")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.submit_side_chat_input(window, cx);
                            })),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn assistant_quote_formats_clean_blockquote_prefix() {
        let q = AssistantQuote::from_reply(
            1,
            3,
            Some("proj-1".into()),
            Some("sess-1".into()),
            "## Note\nUse **atomic** writes here.",
        );
        assert_eq!(q.label, "Note Use atomic writes here.");
        assert_eq!(q.source_project_id.as_deref(), Some("proj-1"));
        assert_eq!(q.source_session_id.as_deref(), Some("sess-1"));
        let (disp, prompt) = prepend_assistant_quotes("Why atomic?", "Why atomic?", &[q]);
        assert!(disp.starts_with("> Note Use atomic writes here."));
        assert!(prompt.ends_with("Why atomic?"));
    }

    #[test]
    fn side_chat_context_stops_at_session_divider() {
        let blocks = vec![
            ChatBlock::User {
                key: None,
                text: "Old question before clear".into(),
                images: Vec::new(),
                msg_index: None,
                steered: false,
            },
            ChatBlock::SessionDivider {
                id: 10,
                label: "New session".into(),
            },
            ChatBlock::User {
                key: None,
                text: "Fresh question".into(),
                images: Vec::new(),
                msg_index: None,
                steered: false,
            },
        ];
        let ctx = build_side_chat_context(&blocks, Some("Focused snippet"));
        assert!(ctx.contains("Focused snippet"));
        assert!(ctx.contains("Fresh question"));
        assert!(!ctx.contains("Old question before clear"));
    }

    #[test]
    fn file_selection_quote_formats_fenced_code_with_line_range() {
        let q = AssistantQuote::from_file_selection(
            2,
            "src/chat/mod.rs",
            12,
            14,
            "let x = 1;\nlet y = 2;\nlet z = 3;",
        );
        assert_eq!(q.label, "mod.rs:12-14");
        assert_eq!(
            q.source_file,
            Some(("src/chat/mod.rs".to_string(), 12, 14))
        );
        let (disp, prompt) = prepend_assistant_quotes("Explain this", "Explain this", &[q]);
        assert!(disp.contains("From `src/chat/mod.rs:12-14`:"));
        assert!(disp.contains("```rs\nlet x = 1;\nlet y = 2;\nlet z = 3;\n```"));
        assert!(prompt.ends_with("Explain this"));
    }
}
