//! Command explainer, work groups, tool calls, message blocks, and session rows.

use super::*;

impl ChatWindow {
    pub(super) fn loaded_explain_model(&self) -> Option<(String, String)> {
        let loaded = self.backend.app.models();
        if let Some(sel) = self.selected_model.as_deref()
            && let Some(m) = loaded
                .iter()
                .find(|m| m.id == sel && matches!(m.state, LoadState::Running { .. }))
        {
            return Some((m.id.clone(), m.name.clone()));
        }
        loaded
            .into_iter()
            .find(|m| matches!(m.state, LoadState::Running { .. }))
            .map(|m| (m.id, m.name))
    }

    pub(super) fn ask_model_explain(
        &mut self,
        cache_key: String,
        command: String,
        focus_token: Option<String>,
        cx: &mut Context<Self>,
    ) {
        if matches!(
            self.model_explanations.get(&cache_key),
            Some(ModelExplainState::Loading { .. })
        ) {
            return;
        }
        let Some((model_id, model_name)) = self.loaded_explain_model() else {
            self.model_explanations.insert(
                cache_key,
                ModelExplainState::Error(
                    "Load a model first to ask what this command means.".into(),
                ),
            );
            cx.notify();
            return;
        };

        if self.model_explanations.len() >= 64 {
            self.model_explanations
                .retain(|_, v| matches!(v, ModelExplainState::Loading { .. }));
        }
        self.model_explanations.insert(
            cache_key.clone(),
            ModelExplainState::Loading {
                model_name: model_name.clone(),
            },
        );
        cx.notify();

        let app = self.backend.app.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let res = explain::ask_model_to_explain(
                &app,
                &command,
                focus_token.as_deref(),
                Some(&model_id),
            )
            .await
            .map_err(|e| format!("{e:#}"));
            let _ = tx.send(res);
        });

        cx.spawn(async move |this, cx| {
            let result = match rx.await {
                Ok(res) => res,
                Err(_) => Err("Explanation request was interrupted.".into()),
            };
            let _ = this.update(cx, |this, cx| {
                let state = match result {
                    Ok(text) => ModelExplainState::Ready { model_name, text },
                    Err(err) => ModelExplainState::Error(err),
                };
                this.model_explanations.insert(cache_key, state);
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn render_explained_command(
        &self,
        block_id: usize,
        command: &str,
        loaded_model_name: Option<&str>,
        p: crate::theme::Palette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let tokens = self.cached_explained_command(command);
        let full_command = command.to_string();
        let chat_entity = cx.entity().clone();
        let loaded_model_name = loaded_model_name.map(str::to_string);

        h_flex()
            .flex_1()
            .min_w_0()
            .flex_wrap()
            .items_center()
            .gap_y(px(2.0))
            .children(tokens.iter().enumerate().map(move |(tok_idx, tok)| {
                let space_left = if tok.space_before { px(5.0) } else { px(0.0) };
                let is_interactive =
                    tok.explanation.is_some() || tok.kind == TokenKind::Command;

                if !is_interactive {
                    return div()
                        .ml(space_left)
                        .text_xs()
                        .text_color(p.accent)
                        .child(tok.text.clone())
                        .into_any_element();
                }

                let is_known = tok.explanation.is_some();
                let is_operator = tok.kind == TokenKind::Operator;
                let text_color = if is_operator {
                    p.warn
                } else if is_known {
                    p.accent
                } else {
                    p.text
                };
                let underline_color = if is_operator {
                    p.warn.opacity(0.75)
                } else if is_known {
                    p.accent.opacity(0.75)
                } else {
                    p.muted.opacity(0.85)
                };

                let tok_text = tok.text.clone();
                let tok_kind = tok.kind;
                let explanation = tok.explanation.clone();
                let full_cmd = full_command.clone();
                let entity = chat_entity.clone();
                let model_label = loaded_model_name.clone();
                let focus_for_model = (!is_known).then(|| tok_text.clone());
                let cache_key = match &focus_for_model {
                    Some(f) => format!("{full_cmd}\n{f}"),
                    None => full_cmd.clone(),
                };
                let popover_uid = block_id.saturating_mul(1024).saturating_add(tok_idx);

                let trigger = CommandTokenTrigger {
                    id: popover_uid,
                    text: tok_text.clone(),
                    space_left,
                    text_color,
                    underline_color,
                    hover_bg: p.chip,
                    selected: false,
                };

                Popover::new(("cmd-tok-pop", popover_uid))
                    .anchor(Anchor::BottomLeft)
                    .arrow(true)
                    .trigger(trigger)
                    .content(move |_, _, cx| {
                        let model_state = entity
                            .read(cx)
                            .model_explanations
                            .get(&cache_key)
                            .cloned();

                        let title = explanation
                            .as_ref()
                            .map(|e| e.title.clone())
                            .unwrap_or_else(|| tok_text.clone());
                        let badge = if is_known {
                            tok_kind.label()
                        } else {
                            "Unknown command"
                        };

                        let entity_for_btn = entity.clone();
                        let cache_key_btn = cache_key.clone();
                        let full_cmd_btn = full_cmd.clone();
                        let focus_btn = focus_for_model.clone();
                        let ask_label = match (&model_label, &focus_for_model) {
                            (Some(m), Some(f)) => format!("Ask {m} what `{f}` means"),
                            (Some(m), None) => format!("Ask {m} to explain full command"),
                            (None, _) => "Load a model to ask AI".into(),
                        };

                        v_flex()
                            .id(("cmd-explain-pop", block_id))
                            .w(px(320.0))
                            .max_h(px(380.0))
                            .overflow_y_scrollbar()
                            .gap_2()
                            .child(
                                h_flex()
                                    .justify_between()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        div()
                                            .text_sm()
                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                            .child(title),
                                    )
                                    .child(Tag::secondary().small().child(badge)),
                            )
                            .when_some(explanation.clone(), |col, exp| {
                                col.child(
                                    div().text_xs().text_color(p.text).child(exp.summary),
                                )
                                .when(!exp.details.is_empty(), |col| {
                                    col.child(
                                        v_flex()
                                            .gap_1()
                                            .pl_2()
                                            .border_l_2()
                                            .border_color(p.line)
                                            .children(exp.details.into_iter().map(|d| {
                                                div().text_xs().text_color(p.muted).child(d)
                                            })),
                                    )
                                })
                                .when_some(exp.note, |col, note| {
                                    col.child(
                                        div()
                                            .px_2()
                                            .py_1()
                                            .rounded(px(4.0))
                                            .bg(p.warn.opacity(0.14))
                                            .text_xs()
                                            .text_color(p.warn)
                                            .child(note),
                                    )
                                })
                            })
                            .when(!is_known, |col| {
                                col.child(
                                    div().text_xs().text_color(p.muted).child(
                                        "Not in the built-in command guide yet. You can ask your local model in a separate side request without interrupting this chat.",
                                    ),
                                )
                            })
                            .child(
                                v_flex()
                                    .pt_2()
                                    .gap_1()
                                    .border_t_1()
                                    .border_color(p.line)
                                    .map(|col| match model_state {
                                        Some(ModelExplainState::Loading { model_name }) => col
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(p.muted)
                                                    .child(format!(
                                                        "Asking {model_name} in a separate request…"
                                                    )),
                                            ),
                                        Some(ModelExplainState::Ready { model_name, text }) => col
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                                                    .text_color(p.muted)
                                                    .child(format!("Explained by {model_name}")),
                                            )
                                            .child(
                                                div()
                                                    .p_2()
                                                    .rounded(px(6.0))
                                                    .bg(p.chip)
                                                    .text_xs()
                                                    .text_color(p.text)
                                                    .child(text),
                                            ),
                                        Some(ModelExplainState::Error(err)) => {
                                            let ent = entity_for_btn.clone();
                                            let ck = cache_key_btn.clone();
                                            let cmd = full_cmd_btn.clone();
                                            let foc = focus_btn.clone();
                                            col.child(
                                                div()
                                                    .text_xs()
                                                    .text_color(p.bad)
                                                    .child(err),
                                            )
                                            .child(
                                                Button::new(("cmd-ask-retry", popover_uid))
                                                    .xsmall()
                                                    .label("Try again")
                                                    .on_click(move |_, _, cx| {
                                                        ent.update(cx, |this, cx| {
                                                            this.ask_model_explain(
                                                                ck.clone(),
                                                                cmd.clone(),
                                                                foc.clone(),
                                                                cx,
                                                            );
                                                        });
                                                    }),
                                            )
                                        }
                                        None => {
                                            let ent = entity_for_btn.clone();
                                            let ck = cache_key_btn.clone();
                                            let cmd = full_cmd_btn.clone();
                                            let foc = focus_btn.clone();
                                            let has_loaded = model_label.is_some();
                                            col.child(
                                                Button::new(("cmd-ask-ai", popover_uid))
                                                    .when(!is_known && has_loaded, |b| b.primary())
                                                    .when(is_known || !has_loaded, |b| b.ghost())
                                                    .xsmall()
                                                    .disabled(!has_loaded)
                                                    .label(ask_label)
                                                    .on_click(move |_, _, cx| {
                                                        ent.update(cx, |this, cx| {
                                                            this.ask_model_explain(
                                                                ck.clone(),
                                                                cmd.clone(),
                                                                foc.clone(),
                                                                cx,
                                                            );
                                                        });
                                                    }),
                                            )
                                        }
                                    }),
                            )
                    })
                    .into_any_element()
            }))
    }

    /// Collapsible shared task checklist strip populated by Entropy v0.8's `tasks` tool.
    pub(super) fn render_tasks_strip(
        &self,
        p: crate::theme::Palette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let total = self.tasks.len();
        let done = self
            .tasks
            .iter()
            .filter(|t| t.status == TaskStatus::Done)
            .count();
        let active_title = self
            .tasks
            .iter()
            .find(|t| t.status == TaskStatus::InProgress)
            .or_else(|| self.tasks.iter().find(|t| t.status == TaskStatus::Pending))
            .map(|t| t.title.clone());
        let expanded = self.tasks_expanded;
        let all_done = total > 0 && done == total;

        v_flex()
            .w_full()
            .rounded(px(10.0))
            .bg(p.panel)
            .border_1()
            .border_color(if all_done { p.good.opacity(0.45) } else { p.line })
            .overflow_hidden()
            .child(
                h_flex()
                    .id("tasks-strip-header")
                    .cursor_pointer()
                    .px_3()
                    .py_1p5()
                    .gap_2()
                    .items_center()
                    .justify_between()
                    .hover(move |d| d.bg(p.chip.opacity(0.6)))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.tasks_expanded = !this.tasks_expanded;
                        cx.notify();
                    }))
                    .child(
                        h_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_2()
                            .items_center()
                            .child(
                                Icon::new(IconName::Check)
                                    .size(px(12.0))
                                    .text_color(if all_done { p.good } else { p.accent }),
                            )
                            .child(
                                h_flex()
                                    .flex_shrink_0()
                                    .gap_1()
                                    .items_center()
                                    .child(crate::learn::inline_explainer_popover(
                                        "tasks-strip-exp",
                                        "Tasks",
                                        &crate::learn::TOOL_TASKS_GUIDE,
                                        None,
                                        px(12.0),
                                        gpui_kit::FontWeight::SEMIBOLD,
                                        p.text,
                                        p.muted.opacity(0.55),
                                        p,
                                    ))
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                            .text_color(p.text)
                                            .child(format!("· {done}/{total}")),
                                    ),
                            )
                            .when(!expanded, |row| {
                                row.when_some(active_title, |row, title| {
                                    row.child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .text_xs()
                                            .text_color(p.muted)
                                            .truncate()
                                            .child(title),
                                    )
                                })
                            }),
                    )
                    .child(
                        Icon::new(if expanded {
                            IconName::ChevronDown
                        } else {
                            IconName::ChevronRight
                        })
                        .size(px(12.0))
                        .text_color(p.muted),
                    ),
            )
            .when(expanded, |card| {
                card.child(
                    v_flex()
                        .px_3()
                        .pb_2()
                        .pt_1()
                        .gap_1()
                        .border_t_1()
                        .border_color(p.line.opacity(0.6))
                        .children(self.tasks.iter().map(|item| {
                            let (glyph, glyph_color, title_color) = match item.status {
                                TaskStatus::Done => ("✓", p.good, p.muted),
                                TaskStatus::InProgress => ("●", p.accent, p.text),
                                TaskStatus::Blocked => ("!", p.warn, p.warn),
                                TaskStatus::Pending => ("○", p.muted.opacity(0.75), p.text.opacity(0.85)),
                            };
                            h_flex()
                                .w_full()
                                .gap_2()
                                .items_start()
                                .child(
                                    div()
                                        .w(px(12.0))
                                        .flex_shrink_0()
                                        .text_xs()
                                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                        .text_color(glyph_color)
                                        .child(glyph),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .text_xs()
                                        .when(item.status == TaskStatus::InProgress, |d| {
                                            d.font_weight(gpui_kit::FontWeight::MEDIUM)
                                        })
                                        .text_color(title_color)
                                        .child(item.title.clone()),
                                )
                        })),
                )
            })
    }

    pub(super) fn render_empty_state(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let is_dark = cx.theme().mode == ThemeMode::Dark;
        let p = palette(is_dark);

        v_flex()
            .mx_auto()
            .max_w(px(480.0))
            .items_center()
            .gap_3()
            .child(
                div()
                    .text_size(px(22.0))
                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                    .child("Set up a project to get started"),
            )
            .child(
                div()
                    .text_sm()
                    .text_color(p.muted)
                    .text_center()
                    .child("Choose a project folder so the agent knows where it may work safely inside its sandbox."),
            )
            .child(
                div().mt_2().child(
                    Button::new("empty-new-proj")
                        .primary()
                        .label("Create or choose project…")
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.open_new_project_modal(window, cx);
                        })),
                ),
            )
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn render_work_group(
        &self,
        group_id: usize,
        block_indices: &[usize],
        blocks: &[ChatBlock],
        is_live: bool,
        loaded_model_name: Option<&str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let is_dark = cx.theme().mode == ThemeMode::Dark;
        let p = palette(is_dark);

        let has_pending_approval = blocks
            .iter()
            .any(|b| matches!(b, ChatBlock::ToolCall(tc) if tc.approval.is_some()));
        let failed_count = blocks
            .iter()
            .filter(|b| matches!(b, ChatBlock::ToolCall(tc) if tc.status == "failed"))
            .count();
        let active_subagents = blocks
            .iter()
            .filter(|b| {
                matches!(b, ChatBlock::ToolCall(tc)
                    if self.subagents.iter().any(|s| s.id == tc.call_id && s.state.is_active()))
            })
            .count();
        let group_open = self.expanded_work_groups.contains(&group_id) || has_pending_approval;

        let pure_cli = all_same_cli(blocks);
        let any_running = blocks
            .iter()
            .any(|b| matches!(b, ChatBlock::ToolCall(tc) if tc.status == "running…"));

        let header_icon = if pure_cli.is_some() {
            IconName::Terminal
        } else {
            IconName::Hammer
        };
        let summary = if let Some(cli) = &pure_cli {
            if is_live || any_running {
                format!("Running {cli}")
            } else {
                format!("Ran {} {cli} commands", blocks.len())
            }
        } else {
            format_work_group_summary(blocks, &self.subagents)
        };

        let live_hint = if is_live && !group_open && !has_pending_approval {
            work_group_live_hint(blocks, &self.subagents)
        } else {
            None
        };

        let focus_handle = window
            .use_keyed_state(("work-group-focus", group_id), cx, |_, cx| cx.focus_handle())
            .read(cx)
            .clone();
        let is_focused = focus_handle.is_focused(window);
        let icon_color = if has_pending_approval {
            p.warn
        } else if failed_count > 0 {
            p.bad
        } else if is_live {
            p.accent
        } else {
            p.muted
        };

        let has_live_hint = live_hint.is_some();
        let header = h_flex()
            .id(("work-group-head", group_id))
            .track_focus(&focus_handle)
            .tab_stop(true)
            .tab_index(0)
            .w_full()
            .cursor_pointer()
            .px_1p5()
            .py_1()
            .gap_2()
            .items_center()
            .rounded(px(6.0))
            .border_1()
            .border_color(if is_focused {
                p.accent
            } else if has_pending_approval {
                p.warn.opacity(0.6)
            } else {
                hsla(0.0, 0.0, 0.0, 0.0)
            })
            .hover(|s| s.bg(p.hover))
            .on_click(cx.listener(move |this, _, _, cx| {
                this.toggle_work_group(group_id, cx);
            }))
            .on_key_down(cx.listener(move |this, ev: &KeyDownEvent, _, cx| {
                let mods = &ev.keystroke.modifiers;
                if !mods.platform
                    && !mods.control
                    && !mods.alt
                    && matches!(ev.keystroke.key.as_str(), "enter" | "space")
                {
                    cx.stop_propagation();
                    this.toggle_work_group(group_id, cx);
                }
            }))
            .child(
                Icon::new(header_icon)
                    .size(px(13.0))
                    .flex_shrink_0()
                    .text_color(icon_color),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .text_xs()
                    .font_weight(if group_open {
                        gpui_kit::FontWeight::MEDIUM
                    } else {
                        gpui_kit::FontWeight::NORMAL
                    })
                    .text_color(if group_open {
                        p.text.opacity(0.88)
                    } else {
                        p.muted
                    })
                    .child(summary),
            )
            .when_some(live_hint, |row, hint| {
                row.child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_xs()
                        .text_color(p.muted.opacity(0.85))
                        .truncate()
                        .child(format!("· {hint}")),
                )
            })
            .when(!has_live_hint, |row| {
                row.child(div().flex_1())
            })
            .when(active_subagents > 0 && !group_open, |row| {
                row.child(
                    div()
                        .flex_shrink_0()
                        .text_xs()
                        .text_color(p.accent)
                        .child(format!(
                            "● {active_subagents} agent{}",
                            if active_subagents == 1 { "" } else { "s" }
                        )),
                )
            })
            .when(has_pending_approval, |row| {
                row.child(
                    div()
                        .flex_shrink_0()
                        .text_xs()
                        .text_color(p.warn)
                        .child("waiting for you"),
                )
            })
            .when(failed_count > 0, |row| {
                row.child(
                    div()
                        .flex_shrink_0()
                        .text_xs()
                        .text_color(p.bad)
                        .child(format!("{failed_count} failed")),
                )
            })
            .child(
                Icon::new(if group_open {
                    IconName::ChevronDown
                } else {
                    IconName::ChevronRight
                })
                .size(px(12.0))
                .flex_shrink_0()
                .text_color(p.muted.opacity(0.75)),
            );

        let _ = block_indices;
        let mut items: Vec<gpui_kit::AnyElement> = Vec::new();
        if group_open {
            if pure_cli.is_some() {
                for block in blocks {
                    items.push(
                        self.render_work_item(block, loaded_model_name, p, window, cx)
                            .into_any_element(),
                    );
                }
            } else {
                let sub_ranges = cli_sub_group_ranges(blocks);
                let mut idx = 0;
                while idx < blocks.len() {
                    if let Some((cid, cstart, cend)) =
                        sub_ranges.iter().find(|(_, s, _)| *s == idx).copied()
                    {
                        let cli_name = match &blocks[cstart] {
                            ChatBlock::ToolCall(tc) => {
                                extract_command_cli(&tc.subject).unwrap_or_else(|| "shell".into())
                            }
                            _ => "shell".into(),
                        };
                        let sub_el = self.render_cli_sub_group(
                            cid,
                            &cli_name,
                            &blocks[cstart..cend],
                            is_live && cend == blocks.len(),
                            loaded_model_name,
                            window,
                            cx,
                        );
                        items.push(sub_el.into_any_element());
                        idx = cend;
                    } else {
                        items.push(
                            self.render_work_item(&blocks[idx], loaded_model_name, p, window, cx)
                                .into_any_element(),
                        );
                        idx += 1;
                    }
                }
            }
        }

        v_flex()
            .relative()
            .w_full()
            .flex_shrink_0()
            .gap(px(2.0))
            .child(header)
            .when(group_open, |col| {
                col.child(
                    v_flex()
                        .w_full()
                        .ml(px(7.0))
                        .pl(px(12.0))
                        .pt(px(2.0))
                        .gap(px(2.0))
                        .border_l_1()
                        .border_color(p.line.opacity(0.65))
                        .children(items),
                )
            })
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn render_cli_sub_group(
        &self,
        cli_group_id: usize,
        cli: &str,
        blocks: &[ChatBlock],
        is_live: bool,
        loaded_model_name: Option<&str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let p = palette(cx.theme().mode == ThemeMode::Dark);
        let has_pending_approval = blocks
            .iter()
            .any(|b| matches!(b, ChatBlock::ToolCall(tc) if tc.approval.is_some()));
        let failed_count = blocks
            .iter()
            .filter(|b| matches!(b, ChatBlock::ToolCall(tc) if tc.status == "failed"))
            .count();
        let any_running = blocks
            .iter()
            .any(|b| matches!(b, ChatBlock::ToolCall(tc) if tc.status == "running…"));
        let open = self.expanded_cli_groups.contains(&cli_group_id) || has_pending_approval;

        let label = if is_live || any_running {
            format!("Running {cli}")
        } else {
            format!("Ran {} {cli} commands", blocks.len())
        };

        let focus_handle = window
            .use_keyed_state(("cli-group-focus", cli_group_id), cx, |_, cx| {
                cx.focus_handle()
            })
            .read(cx)
            .clone();
        let is_focused = focus_handle.is_focused(window);

        let header = h_flex()
            .id(("cli-group-head", cli_group_id))
            .track_focus(&focus_handle)
            .tab_stop(true)
            .tab_index(0)
            .w_full()
            .cursor_pointer()
            .px_1p5()
            .py_1()
            .gap_2()
            .items_center()
            .rounded(px(6.0))
            .border_1()
            .border_color(if is_focused {
                p.accent
            } else if has_pending_approval {
                p.warn.opacity(0.6)
            } else {
                hsla(0.0, 0.0, 0.0, 0.0)
            })
            .hover(|s| s.bg(p.hover))
            .on_click(cx.listener(move |this, _, _, cx| {
                this.toggle_cli_group(cli_group_id, cx);
            }))
            .on_key_down(cx.listener(move |this, ev: &KeyDownEvent, _, cx| {
                let mods = &ev.keystroke.modifiers;
                if !mods.platform
                    && !mods.control
                    && !mods.alt
                    && matches!(ev.keystroke.key.as_str(), "enter" | "space")
                {
                    cx.stop_propagation();
                    this.toggle_cli_group(cli_group_id, cx);
                }
            }))
            .child(
                Icon::new(IconName::Terminal)
                    .size(px(13.0))
                    .flex_shrink_0()
                    .text_color(if failed_count > 0 {
                        p.bad
                    } else if has_pending_approval {
                        p.warn
                    } else if is_live || any_running {
                        p.accent
                    } else {
                        p.muted
                    }),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_xs()
                    .text_color(if open {
                        p.text.opacity(0.88)
                    } else {
                        p.muted
                    })
                    .truncate()
                    .child(label),
            )
            .when(has_pending_approval, |row| {
                row.child(
                    div()
                        .flex_shrink_0()
                        .text_xs()
                        .text_color(p.warn)
                        .child("waiting for you"),
                )
            })
            .when(failed_count > 0, |row| {
                row.child(
                    div()
                        .flex_shrink_0()
                        .text_xs()
                        .text_color(p.bad)
                        .child(format!("{failed_count} failed")),
                )
            })
            .child(
                Icon::new(if open {
                    IconName::ChevronDown
                } else {
                    IconName::ChevronRight
                })
                .size(px(12.0))
                .flex_shrink_0()
                .text_color(p.muted.opacity(0.75)),
            );

        v_flex()
            .w_full()
            .flex_shrink_0()
            .gap(px(2.0))
            .child(header)
            .when(open, |col| {
                col.child(
                    v_flex()
                        .w_full()
                        .ml(px(7.0))
                        .pl(px(12.0))
                        .pt(px(2.0))
                        .gap(px(2.0))
                        .border_l_1()
                        .border_color(p.line.opacity(0.55))
                        .children(
                            blocks
                                .iter()
                                .map(|b| self.render_work_item(b, loaded_model_name, p, window, cx).into_any_element()),
                        ),
                )
            })
    }

    pub(super) fn render_work_item(
        &self,
        block: &ChatBlock,
        loaded_model_name: Option<&str>,
        p: crate::theme::Palette,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        match block {
            ChatBlock::Thinking { id, text, open, .. } => {
                self.render_work_thinking(*id, text, *open, p, window, cx)
            }
            ChatBlock::ToolCall(tc) => self.render_work_tool_call(tc, loaded_model_name, p, window, cx),
            _ => div(),
        }
    }

    pub(super) fn render_work_thinking(
        &self,
        block_id: usize,
        text: &str,
        open: bool,
        p: crate::theme::Palette,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let focus_handle = window
            .use_keyed_state(("thinking-focus", block_id), cx, |_, cx| cx.focus_handle())
            .read(cx)
            .clone();
        let is_focused = focus_handle.is_focused(window);
        let preview_snippet = (!open).then(|| thought_preview(text)).filter(|s| s != "Thought");
        let has_preview = preview_snippet.is_some();
        let label_color = if open { p.text.opacity(0.88) } else { p.muted };
        let underline_color = if open {
            p.accent.opacity(0.6)
        } else {
            p.muted.opacity(0.55)
        };

        v_flex()
            .w_full()
            .flex_shrink_0()
            .gap(px(2.0))
            .child(
                h_flex()
                    .id(("thinking-toggle", block_id))
                    .track_focus(&focus_handle)
                    .tab_stop(true)
                    .tab_index(0)
                    .w_full()
                    .cursor_pointer()
                    .px_1p5()
                    .py_1()
                    .gap_2()
                    .items_center()
                    .rounded(px(6.0))
                    .border_1()
                    .border_color(if is_focused {
                        p.accent
                    } else {
                        hsla(0.0, 0.0, 0.0, 0.0)
                    })
                    .hover(|s| s.bg(p.hover))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.toggle_block_open(block_id, cx);
                    }))
                    .on_key_down(cx.listener(move |this, ev: &KeyDownEvent, _, cx| {
                        let mods = &ev.keystroke.modifiers;
                        if !mods.platform
                            && !mods.control
                            && !mods.alt
                            && matches!(ev.keystroke.key.as_str(), "enter" | "space")
                        {
                            cx.stop_propagation();
                            this.toggle_block_open(block_id, cx);
                        }
                    }))
                    .child(
                        Icon::new(IconName::Brain)
                            .size(px(13.0))
                            .flex_shrink_0()
                            .text_color(p.muted),
                    )
                    .child(crate::learn::inline_explainer_popover(
                        format!("thought-exp-{block_id}"),
                        "Thought",
                        &crate::learn::THOUGHT_CONCEPT,
                        None,
                        px(12.0),
                        if open {
                            gpui_kit::FontWeight::MEDIUM
                        } else {
                            gpui_kit::FontWeight::NORMAL
                        },
                        label_color,
                        underline_color,
                        p,
                    ))
                    .when_some(preview_snippet, |row, preview| {
                        row.child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_xs()
                                .text_color(p.muted.opacity(0.85))
                                .truncate()
                                .child(preview),
                        )
                    })
                    .when(!has_preview, |row| row.child(div().flex_1()))
                    .child(
                        Icon::new(if open {
                            IconName::ChevronDown
                        } else {
                            IconName::ChevronRight
                        })
                        .size(px(12.0))
                        .flex_shrink_0()
                        .text_color(p.muted.opacity(0.7)),
                    ),
            )
            .when(open, |col| {
                col.child(
                    div()
                        .w_full()
                        .pl(px(22.0))
                        .pr_2()
                        .py_1()
                        .text_xs()
                        .text_color(p.text.opacity(0.88))
                        .child(
                            self.cached_markdown_text_view(
                                transcript_list::MarkdownCacheKey::Thought(block_id),
                                text,
                                cx,
                            )
                            .selectable(true),
                        ),
                )
            })
    }

    pub(super) fn render_work_subagent_row(
        &self,
        block_id: usize,
        rec: &SubagentRecord,
        p: crate::theme::Palette,
        cx: &mut Context<Self>,
    ) -> Div {
        let (_, color) = Self::subagent_status_visual(rec.state, p);
        let elapsed = Self::subagent_elapsed(rec);
        let inspected = self.inspected_subagent.as_deref() == Some(rec.id.as_str());
        let step_count = rec.steps.len();
        let sub_id_row = rec.id.clone();
        let sub_id_inspect = rec.id.clone();
        let sub_id_stop = rec.id.clone();

        let ctx_badge = Self::subagent_context_meter(rec, p).and_then(|(used, _, ratio, col)| {
            (used > 0 || rec.state.is_active()).then(|| {
                let prefix = if rec.context_estimated && used > 0 { "~" } else { "" };
                (format!("{prefix}{:.0}% ctx", ratio * 100.0), col)
            })
        });
        let step_meta = if let Some(err) = &rec.error {
            Some((err.lines().next().unwrap_or(err).to_string(), true))
        } else if step_count > 0 {
            Some((
                format!(
                    "{step_count} step{}",
                    if step_count == 1 { "" } else { "s" }
                ),
                false,
            ))
        } else {
            None
        };

        div().w_full().flex_shrink_0().child(
            h_flex()
                .id(("work-subagent", block_id))
                .w_full()
                .flex_shrink_0()
                .cursor_pointer()
                .px_1p5()
                .py_1()
                .gap_2()
                .items_center()
                .rounded(px(6.0))
                .border_1()
                .border_color(if inspected {
                    p.accent
                } else {
                    hsla(0.0, 0.0, 0.0, 0.0)
                })
                .when(inspected, |d| d.bg(p.selected))
                .hover(|s| s.bg(p.hover))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.toggle_inspect_subagent(sub_id_row.clone(), cx);
                }))
                .child(
                    Icon::new(IconName::Bot)
                        .size(px(13.0))
                        .flex_shrink_0()
                        .text_color(color),
                )
                .child(
                    h_flex()
                        .flex_shrink_0()
                        .gap_1()
                        .items_center()
                        .child(crate::learn::inline_explainer_popover(
                            format!("subagent-exp-{block_id}"),
                            "Sub-agent",
                            &crate::learn::SUBAGENTS_CONCEPT,
                            None,
                            px(12.0),
                            gpui_kit::FontWeight::MEDIUM,
                            p.text.opacity(0.88),
                            p.muted.opacity(0.55),
                            p,
                        ))
                        .child(
                            div()
                                .text_xs()
                                .font_weight(gpui_kit::FontWeight::MEDIUM)
                                .text_color(p.text.opacity(0.88))
                                .child(format!("· {}", rec.role)),
                        ),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_xs()
                        .text_color(p.muted)
                        .truncate()
                        .child(rec.title.clone()),
                )
                .when_some(step_meta, |row, (note, is_err)| {
                    row.child(
                        div()
                            .flex_shrink_0()
                            .text_xs()
                            .text_color(if is_err { p.bad } else { p.muted.opacity(0.85) })
                            .child(note),
                    )
                })
                .when_some(ctx_badge, |row, (ctx_lbl, ctx_col)| {
                    row.child(
                        div()
                            .flex_shrink_0()
                            .px_1()
                            .py(px(0.5))
                            .rounded(px(4.0))
                            .bg(ctx_col.opacity(0.14))
                            .text_size(px(10.0))
                            .font_weight(gpui_kit::FontWeight::MEDIUM)
                            .text_color(ctx_col)
                            .child(ctx_lbl),
                    )
                })
                .child(
                    div()
                        .flex_shrink_0()
                        .text_xs()
                        .text_color(color)
                        .child(format!("{} · {elapsed}", rec.state.label())),
                )
                .when(rec.state.is_active() && rec.cancellable, |row| {
                    row.child(
                        Button::new(("inline-sub-stop", block_id))
                            .xsmall()
                            .danger()
                            .label("Stop")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                this.cancel_subagent(sub_id_stop.clone(), cx);
                            })),
                    )
                })
                .child(
                    Button::new(("inline-sub-inspect", block_id))
                        .ghost()
                        .xsmall()
                        .when(inspected, |b| b.primary())
                        .label(if inspected { "Inspecting" } else { "Inspect" })
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.toggle_inspect_subagent(sub_id_inspect.clone(), cx);
                        })),
                ),
        )
    }

    pub(super) fn render_work_tool_call(
        &self,
        tc: &ToolCallBlock,
        loaded_model_name: Option<&str>,
        p: crate::theme::Palette,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        if let Some(sub) = self.subagents.iter().find(|s| s.id == tc.call_id).cloned() {
            return self.render_work_subagent_row(tc.id, &sub, p, cx);
        }
        let ToolCallBlock {
            id,
            kind,
            verb,
            subject,
            status,
            open,
            diff,
            output,
            approval,
            ..
        } = tc;
        let block_id = *id;
        let is_open = *open;
        let is_execute = kind == "execute" && !subject.is_empty();
        let state_color = match status.as_str() {
            "failed" | "blocked" | "blocked by guard" => p.bad,
            "declined" | "waiting for you" => p.warn,
            "running…" => p.accent,
            _ => p.muted,
        };
        let icon_color = match status.as_str() {
            "failed" | "blocked" | "blocked by guard" => p.bad,
            "declined" | "waiting for you" => p.warn,
            "running…" => p.accent,
            _ => p.muted,
        };

        let selected_proj = self
            .selected_project
            .as_deref()
            .and_then(|pid| self.backend.app.project(pid));
        let project_name = selected_proj
            .as_ref()
            .map(|pr| pr.name.clone())
            .unwrap_or_else(|| "the project".into());
        let tool_guide = crate::learn::resolve_tool_guide(
            kind,
            tc.raw["name"].as_str(),
            tc.raw["title"].as_str(),
        );
        let tool_context_note: Option<SharedString> =
            if tool_guide.id == crate::learn::TOOL_WEB_SEARCH_GUIDE.id {
                if self.engine == ChatEngine::Builtin {
                    Some(
                        format!(
                            "Active search provider: {} · switch with /web-search <provider>",
                            self.effective_web_search_provider().as_str()
                        )
                        .into(),
                    )
                } else {
                    Some(
                        format!(
                            "Executed by {} behind Agent Superviser's tool guard.",
                            self.engine.short_label()
                        )
                        .into(),
                    )
                }
            } else if tool_guide.id == crate::learn::TOOL_EXECUTE_GUIDE.id {
                selected_proj.as_ref().map(|pr| {
                    let iso = match pr.isolation {
                        Isolation::MacosSandbox => "macOS Seatbelt sandbox",
                        Isolation::LinuxVm => "Linux VM container",
                    };
                    let net = match pr.network {
                        Network::LocalOnly => "Offline (LocalOnly)",
                        Network::Internet => "Internet allowed",
                    };
                    format!("Current project: {iso} · {net}").into()
                })
            } else {
                None
            };
        let verb_text_color = if is_open { p.text } else { p.muted };
        let verb_underline_color = if is_open {
            p.accent.opacity(0.6)
        } else {
            p.muted.opacity(0.55)
        };
        let question = match kind.as_str() {
            "execute" => "Run this command?",
            "edit" => "Make this change?",
            "delete" => "Delete this?",
            "fetch" => "Fetch this page?",
            _ => "Allow this?",
        };
        let why = match kind.as_str() {
            "execute" => Some(format!(
                "It runs in the sandbox: it can change files only in {project_name}, and the guard has checked it."
            )),
            "edit" => Some(format!("Only files in {project_name} can change.")),
            "delete" => Some(format!("Only files in {project_name} can be deleted.")),
            "fetch" => Some("The guard has checked the address.".into()),
            _ => None,
        };

        let tool_focus = window
            .use_keyed_state(("tool-focus", block_id), cx, |_, cx| cx.focus_handle())
            .read(cx)
            .clone();
        let tool_focused = tool_focus.is_focused(window);

        let resolved_file = (!is_execute)
            .then(|| {
                self.selected_project.as_deref().and_then(|pid| {
                    let clean = subject.trim();
                    (!clean.is_empty())
                        .then(|| self.cached_project_file(pid, clean))
                        .flatten()
                })
            })
            .flatten()
            .filter(|info| !info.is_dir);
        let ed_label = resolved_file
            .as_ref()
            .and_then(|_| self.effective_editor_label());
        let file_path_open = subject.clone();
        let file_path_ed = subject.clone();
        let file_path_finder = subject.clone();

        let row_border = if tool_focused {
            p.accent
        } else if matches!(status.as_str(), "failed" | "blocked" | "blocked by guard") {
            p.bad.opacity(0.75)
        } else if approval.is_some() {
            p.warn.opacity(0.75)
        } else if is_open {
            p.line
        } else {
            hsla(0.0, 0.0, 0.0, 0.0)
        };

        let header = h_flex()
            .w_full()
            .px_1p5()
            .py_1()
            .gap_2()
            .items_center()
            .rounded(px(6.0))
            .border_1()
            .border_color(row_border)
            .when(is_open, |d| d.bg(p.surface_subtle))
            .hover(|s| s.bg(p.hover))
            .child(
                h_flex()
                    .id(("tool-head", block_id))
                    .track_focus(&tool_focus)
                    .tab_stop(true)
                    .tab_index(0)
                    .flex_1()
                    .min_w_0()
                    .cursor_pointer()
                    .gap_2()
                    .items_center()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.toggle_block_open(block_id, cx);
                    }))
                    .on_key_down(cx.listener(move |this, ev: &KeyDownEvent, _, cx| {
                        let mods = &ev.keystroke.modifiers;
                        if !mods.platform
                            && !mods.control
                            && !mods.alt
                            && matches!(ev.keystroke.key.as_str(), "enter" | "space")
                        {
                            cx.stop_propagation();
                            this.toggle_block_open(block_id, cx);
                        }
                    }))
                    .child(
                        Icon::new(tool_kind_icon(kind))
                            .size(px(13.0))
                            .flex_shrink_0()
                            .text_color(icon_color),
                    )
                    .when(is_execute, |row| {
                        row.child(
                            div()
                                .flex_shrink_0()
                                .text_xs()
                                .font_weight(gpui_kit::FontWeight::MEDIUM)
                                .text_color(verb_text_color)
                                .child("Run"),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .font_family(crate::design::font::MONO)
                                .text_xs()
                                .text_color(if is_open { p.text } else { p.muted })
                                .truncate()
                                .child(thought_preview(subject)),
                        )
                    })
                    .when(is_open, |row| {
                        row.child(crate::learn::inline_explainer_popover(
                            format!("tool-exp-{block_id}"),
                            "?",
                            tool_guide,
                            tool_context_note.clone(),
                            px(11.0),
                            gpui_kit::FontWeight::MEDIUM,
                            p.muted,
                            verb_underline_color,
                            p,
                        ))
                    })
                    .when(!is_execute, |row| {
                        row.child(
                            div()
                                .flex_shrink_0()
                                .text_xs()
                                .font_weight(gpui_kit::FontWeight::MEDIUM)
                                .text_color(verb_text_color)
                                .child(verb.clone()),
                        )
                        .when(!subject.is_empty(), |row| {
                            row.child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .font_family(crate::design::font::MONO)
                                    .text_xs()
                                    .text_color(p.accent.opacity(if is_open { 1.0 } else { 0.85 }))
                                    .truncate()
                                    .child(subject.clone()),
                            )
                        })
                        .when(subject.is_empty(), |row| row.child(div().flex_1()))
                    }),
            )
            .when_some(resolved_file, |row, file_info| {
                row.child(
                    h_flex()
                        .flex_shrink_0()
                        .gap_1()
                        .items_center()
                        .child(self.render_open_file_button(
                            format!("tool-open-default-{block_id}"),
                            file_path_open.clone(),
                            file_info.runs_code,
                            ed_label.clone(),
                            p,
                            cx,
                        ))
                        .when_some(ed_label.clone(), |btns, ed| {
                            btns.child(
                                Button::new(("tool-open-editor", block_id))
                                    .ghost()
                                    .xsmall()
                                    .label(ed.clone())
                                    .tooltip(format!(
                                        "Open in default code editor ({ed}) — change in Settings → Projects"
                                    ))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.open_project_file(
                                            file_path_ed.clone(),
                                            "editor",
                                            cx,
                                        );
                                    })),
                            )
                        })
                        .child(
                            Button::new(("tool-open-finder", block_id))
                                .ghost()
                                .xsmall()
                                .icon(IconName::FolderOpen)
                                .tooltip("Reveal in Finder")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.open_project_file(
                                        file_path_finder.clone(),
                                        "finder",
                                        cx,
                                    );
                                })),
                        ),
                )
            })
            .when(!status.is_empty(), |row| {
                row.child(
                    div()
                        .flex_shrink_0()
                        .text_xs()
                        .text_color(state_color)
                        .child(status.clone()),
                )
            })
            .child(
                div()
                    .id(("tool-chev", block_id))
                    .flex_shrink_0()
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.toggle_block_open(block_id, cx);
                    }))
                    .child(
                        Icon::new(if is_open {
                            IconName::ChevronDown
                        } else {
                            IconName::ChevronRight
                        })
                        .size(px(12.0))
                        .text_color(p.muted.opacity(0.7)),
                    ),
            );

        v_flex()
            .w_full()
            .flex_shrink_0()
            .gap(px(2.0))
            .child(header)
            .when(is_open, |card| {
                card.child(
                    v_flex()
                        .w_full()
                        .pl(px(22.0))
                        .pr_1()
                        .pt_1()
                        .pb_1p5()
                        .gap_2()
                        .when(is_execute, |body| {
                            body.child(
                                div()
                                    .w_full()
                                    .px_2()
                                    .py_1p5()
                                    .rounded(px(6.0))
                                    .bg(p.panel)
                                    .border_1()
                                    .border_color(p.line)
                                    .font_family(crate::design::font::MONO)
                                    .child(self.render_explained_command(
                                        block_id,
                                        subject,
                                        loaded_model_name,
                                        p,
                                        cx,
                                    )),
                            )
                        })
                        .when(!diff.is_empty(), |body| {
                            const MAX_INLINE_DIFF_LINES: usize = 400;
                            let show_all = self.expanded_full_diffs.contains(&block_id);
                            let limit = if show_all { diff.len() } else { MAX_INLINE_DIFF_LINES };
                            let omitted = diff.len().saturating_sub(limit);
                            let can_open_diff_drawer = approval.is_none()
                                && !self.chat_mode.is_desk()
                                && self.git_status.as_ref().is_some_and(|s| s.is_repo);
                            body.child(
                                div()
                                    .id(("tool-diff", block_id))
                                    .max_h(px(320.0))
                                    .overflow_y_scrollbar()
                                    .rounded(crate::design::radius::SM)
                                    .border_1()
                                    .border_color(p.line)
                                    .bg(p.bg)
                                    .font_family(crate::design::font::MONO)
                                    .child(
                                        v_flex()
                                            .w_full()
                                            .children(diff.iter().take(limit).map(|line| {
                                                let (prefix, bg, fg) = match line.kind {
                                                    DiffKind::Same => (" ", p.bg, p.muted),
                                                    DiffKind::Del => ("-", p.bad.opacity(0.14), p.text),
                                                    DiffKind::Add => ("+", p.good.opacity(0.14), p.text),
                                                    DiffKind::Hunk => ("", p.chip, p.accent),
                                                };
                                                let rendered = if prefix.is_empty() {
                                                    line.text.clone()
                                                } else {
                                                    format!("{prefix} {}", line.text)
                                                };
                                                div()
                                                    .flex_shrink_0()
                                                    .px_2()
                                                    .py(px(2.0))
                                                    .bg(bg)
                                                    .text_color(fg)
                                                    .text_xs()
                                                    .child(rendered)
                                            }))
                                            .when(omitted > 0, |col| {
                                                let diff_target = subject.to_string();
                                                let total_lines = diff.len();
                                                col.child(
                                                    h_flex()
                                                        .flex_shrink_0()
                                                        .px_2()
                                                        .py_1()
                                                        .gap_2()
                                                        .items_center()
                                                        .justify_between()
                                                        .flex_wrap()
                                                        .border_t_1()
                                                        .border_color(p.line)
                                                        .child(
                                                            h_flex()
                                                                .id(("expand-full-diff", block_id))
                                                                .cursor_pointer()
                                                                .px_1p5()
                                                                .py(px(2.0))
                                                                .rounded(crate::design::radius::XS)
                                                                .text_xs()
                                                                .text_color(p.accent)
                                                                .hover(move |d| d.bg(p.hover))
                                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                                    cx.stop_propagation();
                                                                    this.expanded_full_diffs.insert(block_id);
                                                                    cx.notify();
                                                                }))
                                                                .child(format!(
                                                                    "… {omitted} more lines — Show all {total_lines} lines"
                                                                )),
                                                        )
                                                        .when(can_open_diff_drawer, |row| {
                                                            row.child(
                                                                h_flex()
                                                                    .id(("open-full-diff", block_id))
                                                                    .cursor_pointer()
                                                                    .px_1p5()
                                                                    .py(px(2.0))
                                                                    .rounded(crate::design::radius::XS)
                                                                    .text_xs()
                                                                    .text_color(p.muted)
                                                                    .hover(move |d| d.bg(p.hover).text_color(p.text))
                                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                                        cx.stop_propagation();
                                                                        this.open_diff_drawer_for_file(
                                                                            diff_target.clone(),
                                                                            cx,
                                                                        );
                                                                    }))
                                                                    .child("Open in Diff Review →"),
                                                            )
                                                        }),
                                                )
                                            }),
                                    ),
                            )
                        })
                        .when_some(output.clone(), |body, out| {
                            let out_copy_id = 700_000 + block_id;
                            let copied_out = self.copied_block == Some(out_copy_id);
                            let out_for_clip = out.clone();
                            body.child(
                                v_flex()
                                    .rounded(crate::design::radius::SM)
                                    .bg(p.chip)
                                    .overflow_hidden()
                                    .child(
                                        h_flex()
                                            .px_2()
                                            .py(px(2.0))
                                            .justify_between()
                                            .items_center()
                                            .border_b_1()
                                            .border_color(p.line.opacity(0.6))
                                            .child(
                                                div()
                                                    .text_size(px(10.0))
                                                    .text_color(p.muted)
                                                    .child("Output"),
                                            )
                                            .child(
                                                Button::new(("tool-out-copy", block_id))
                                                    .ghost()
                                                    .xsmall()
                                                    .icon(if copied_out {
                                                        IconName::Check
                                                    } else {
                                                        IconName::Copy
                                                    })
                                                    .label(if copied_out { "Copied" } else { "Copy" })
                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                        cx.stop_propagation();
                                                        cx.write_to_clipboard(
                                                            ClipboardItem::new_string(
                                                                out_for_clip.clone(),
                                                            ),
                                                        );
                                                        this.copied_block = Some(out_copy_id);
                                                        cx.notify();
                                                        cx.spawn(async move |this, cx| {
                                                            cx.background_executor()
                                                                .timer(Duration::from_secs(2))
                                                                .await;
                                                            let _ = this.update(cx, |this, cx| {
                                                                if this.copied_block == Some(out_copy_id) {
                                                                    this.copied_block = None;
                                                                    cx.notify();
                                                                }
                                                            });
                                                        })
                                                        .detach();
                                                    })),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .id(("tool-out", block_id))
                                            .max_h(px(260.0))
                                            .overflow_y_scrollbar()
                                            .px_2()
                                            .py_1p5()
                                            .font_family(crate::design::font::MONO)
                                            .text_xs()
                                            .text_color(p.muted)
                                            .child(out),
                                    ),
                            )
                        })
                        .when_some(approval.clone(), |body, pending| {
                            let req_id = pending.request_id.clone();
                            let first_allow_always_idx = pending
                                .options
                                .iter()
                                .position(|o| o.kind == "allow_always");
                            let first_reject_idx = pending
                                .options
                                .iter()
                                .position(|o| o.kind.starts_with("reject"));
                            body.child(
                                v_flex()
                                    .px_3()
                                    .py_2()
                                    .rounded(crate::design::radius::SM)
                                    .bg(p.chip)
                                    .border_1()
                                    .border_color(p.warn.opacity(0.6))
                                    .gap_2()
                                    .child(
                                        v_flex()
                                            .child(
                                                div()
                                                    .text_sm()
                                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                    .child(question),
                                            )
                                            .when_some(why.clone(), |col, w| {
                                                col.child(
                                                    div()
                                                        .text_xs()
                                                        .text_color(p.muted)
                                                        .child(w),
                                                )
                                            }),
                                    )
                                    .child(
                                        h_flex()
                                            .flex_wrap()
                                            .gap_1p5()
                                            .items_center()
                                            .children(pending.options.into_iter().enumerate().map(
                                                |(i, opt)| {
                                                    let is_primary = opt.kind == "allow_once";
                                                    let is_reject = opt.kind.starts_with("reject");
                                                    let is_session_auto = opt.option_id == "allow_session";
                                                    let is_first_always = first_allow_always_idx == Some(i);
                                                    let is_first_reject = first_reject_idx == Some(i);
                                                    let tip: Option<&'static str> = if is_primary {
                                                        Some("Allow this single request (⌘↵)")
                                                    } else if is_session_auto && is_first_always {
                                                        Some("Auto-allow remaining requests in this session — hard denylist stays active, resettable from composer (⌘⇧↵)")
                                                    } else if is_session_auto {
                                                        Some("Auto-allow remaining requests in this session — hard denylist stays active, resettable from composer")
                                                    } else if is_first_always {
                                                        Some("Allow matching requests for this session (⌘⇧↵)")
                                                    } else if is_first_reject {
                                                        Some("Deny this request (⌘⇧⌫)")
                                                    } else {
                                                        None
                                                    };
                                                    let req = req_id.clone();
                                                    let opt_clone = opt.clone();
                                                    let mut btn = Button::new((
                                                        "perm-opt",
                                                        block_id.saturating_mul(16).saturating_add(i),
                                                    ))
                                                    .when(is_primary, |b| b.primary())
                                                    .when(is_reject, |b| b.ghost())
                                                    .small()
                                                    .label(opt.label)
                                                    .on_click(cx.listener(
                                                        move |this, _, _, cx| {
                                                            this.answer_permission(
                                                                block_id,
                                                                req.clone(),
                                                                opt_clone.clone(),
                                                                cx,
                                                            );
                                                        },
                                                    ));
                                                    if let Some(t) = tip {
                                                        btn = btn.tooltip(t);
                                                    }
                                                    btn
                                                },
                                            )),
                                    ),
                            )
                        }),
                )
            })
    }

    /// Precomputes per-assistant-block edit summaries `(unique_files, added_lines, deleted_lines,
    /// is_latest_edit_turn)` across `blocks` in a single $O(N)$ pass instead of rescanning the
    /// transcript per rendered assistant block.
    pub(super) fn compute_turn_edit_summaries(
        blocks: &[ChatBlock],
    ) -> HashMap<usize, (usize, usize, usize, bool)> {
        let is_successful_edit = |tc: &ToolCallBlock| -> bool {
            (matches!(tc.kind.as_str(), "edit" | "delete" | "move") || !tc.diff.is_empty())
                && !matches!(
                    tc.status.as_str(),
                    "declined"
                        | "failed"
                        | "blocked"
                        | "blocked by guard"
                        | "running…"
                        | "waiting for you"
                )
        };
        let last_edit_idx = blocks
            .iter()
            .rposition(|b| matches!(b, ChatBlock::ToolCall(tc) if is_successful_edit(tc)));
        let Some(last_edit_idx) = last_edit_idx else {
            return HashMap::new();
        };
        let mut out = HashMap::new();
        let mut files: HashSet<&str> = HashSet::new();
        let mut adds = 0usize;
        let mut dels = 0usize;
        let mut count = 0usize;
        for (pos, b) in blocks.iter().enumerate() {
            match b {
                ChatBlock::User { .. } => {
                    files.clear();
                    adds = 0;
                    dels = 0;
                    count = 0;
                }
                ChatBlock::ToolCall(tc) if is_successful_edit(tc) => {
                    count += 1;
                    let subj = tc.subject.trim();
                    if !subj.is_empty() {
                        files.insert(subj);
                    }
                    for line in &tc.diff {
                        match line.kind {
                            DiffKind::Add => adds += 1,
                            DiffKind::Del => dels += 1,
                            _ => {}
                        }
                    }
                }
                ChatBlock::Assistant { id, .. } if count > 0 => {
                    let is_latest = last_edit_idx <= pos;
                    out.insert(*id, (files.len().max(1), adds, dels, is_latest));
                }
                _ => {}
            }
        }
        out
    }

    /// Computes per-turn edit summaries for turns that ended in a `StatusNote` (stopped or
    /// errored) after modifying files without a subsequent non-empty `Assistant` reply.
    /// Returns `status_block_idx -> (file_count, adds, dels, is_latest_edit_turn, user_msg_index)`.
    pub(super) fn compute_failed_turn_edit_summaries(
        blocks: &[ChatBlock],
    ) -> HashMap<usize, (usize, usize, usize, bool, Option<usize>)> {
        let is_successful_edit = |tc: &ToolCallBlock| -> bool {
            (matches!(tc.kind.as_str(), "edit" | "delete" | "move") || !tc.diff.is_empty())
                && !matches!(
                    tc.status.as_str(),
                    "declined"
                        | "failed"
                        | "blocked"
                        | "blocked by guard"
                        | "running…"
                        | "waiting for you"
                )
        };
        let last_edit_idx = blocks
            .iter()
            .rposition(|b| matches!(b, ChatBlock::ToolCall(tc) if is_successful_edit(tc)));
        let Some(last_edit_idx) = last_edit_idx else {
            return HashMap::new();
        };
        let mut out = HashMap::new();
        let mut files: HashSet<&str> = HashSet::new();
        let mut adds = 0usize;
        let mut dels = 0usize;
        let mut count = 0usize;
        let mut turn_user_msg_idx: Option<usize> = None;
        let mut had_assistant_after_edits = false;

        for (pos, b) in blocks.iter().enumerate() {
            match b {
                ChatBlock::User { msg_index, .. } => {
                    files.clear();
                    adds = 0;
                    dels = 0;
                    count = 0;
                    turn_user_msg_idx = *msg_index;
                    had_assistant_after_edits = false;
                }
                ChatBlock::ToolCall(tc) if is_successful_edit(tc) => {
                    count += 1;
                    had_assistant_after_edits = false;
                    let subj = tc.subject.trim();
                    if !subj.is_empty() {
                        files.insert(subj);
                    }
                    for line in &tc.diff {
                        match line.kind {
                            DiffKind::Add => adds += 1,
                            DiffKind::Del => dels += 1,
                            _ => {}
                        }
                    }
                }
                ChatBlock::Assistant { text, .. } if !text.trim().is_empty() => {
                    had_assistant_after_edits = true;
                }
                ChatBlock::StatusNote { text, is_error }
                    if count > 0
                        && !had_assistant_after_edits
                        && (*is_error || text == "Stopped.") =>
                {
                    let is_latest = last_edit_idx <= pos;
                    out.insert(
                        pos,
                        (files.len().max(1), adds, dels, is_latest, turn_user_msg_idx),
                    );
                }
                _ => {}
            }
        }
        out
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn render_block(
        &self,
        block_idx: usize,
        block: &ChatBlock,
        active_find_matches: &[usize],
        turn_edit_summaries: &HashMap<usize, (usize, usize, usize, bool)>,
        loaded_model_name: Option<&str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let is_dark = cx.theme().mode == ThemeMode::Dark;
        let p = palette(is_dark);

        let find_match_state: Option<(bool, usize, usize)> = if self.show_transcript_find {
            active_find_matches
                .binary_search(&block_idx)
                .ok()
                .map(|pos| {
                    let active_pos =
                        self.transcript_find_idx % active_find_matches.len().max(1);
                    (pos == active_pos, pos + 1, active_find_matches.len())
                })
        } else {
            None
        };

        let inner: Div = match block {
            ChatBlock::User {
                text,
                images,
                msg_index,
                steered,
                ..
            } => {
                let cp_idx = (*msg_index).filter(|idx| {
                    self.engine == ChatEngine::Builtin
                        && !self.busy
                        && !self.compacting
                        && self.checkpoints.contains(idx)
                });
                let rewind_open = cp_idx.is_some() && self.rewind_menu_msg == cp_idx;
                v_flex()
                    .w_full()
                    .flex_shrink_0()
                    .mt_1()
                    .items_end()
                    .gap_1()
                    .child(
                        v_flex()
                            .max_w(px(580.0))
                            .px_3p5()
                            .py_2p5()
                            .gap_2()
                            .rounded(crate::design::radius::XL)
                            .bg(p.user_bubble_bg)
                            .border_1()
                            .border_color(p.user_bubble_border)
                            .text_color(p.user_bubble_text)
                            .text_sm()
                            .when(*steered, |bubble| {
                                bubble.child(
                                    div()
                                        .text_size(px(10.0))
                                        .font_weight(gpui_kit::FontWeight::MEDIUM)
                                        .text_color(p.muted)
                                        .child("↳ Steered mid-turn"),
                                )
                            })
                            .when(!images.is_empty(), |bubble| {
                                bubble.child(
                                    h_flex()
                                        .flex_wrap()
                                        .gap_2()
                                        .children(images.iter().map(|attached| {
                                            let img_id = attached.id;
                                            let to_inspect = attached.clone();
                                            let est_tok = self.estimate_attached_image_tokens(attached);
                                            let mut tip = attached.attachment.name.clone();
                                            if let Some((w, h)) = attached.dimensions {
                                                tip.push_str(&format!(" · {w}×{h}"));
                                            }
                                            tip.push_str(&format!(
                                                " · ~{} tok · Click to view larger",
                                                format_tokens(est_tok)
                                            ));
                                            v_flex()
                                                .id(("chat-msg-img", img_id))
                                                .gap_1()
                                                .max_w(px(220.0))
                                                .cursor_pointer()
                                                .tooltip(move |w, cx| {
                                                    Tooltip::new(tip.clone()).build(w, cx)
                                                })
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.inspected_image = Some(to_inspect.clone());
                                                    cx.notify();
                                                }))
                                                .when_some(attached.preview.clone(), |card, preview| {
                                                    card.child(
                                                        div()
                                                            .rounded(crate::design::radius::SM)
                                                            .border_1()
                                                            .border_color(p.user_bubble_border)
                                                            .hover(|d| {
                                                                d.border_color(
                                                                    p.accent.opacity(0.65),
                                                                )
                                                            })
                                                            .overflow_hidden()
                                                            .child(
                                                                img(preview)
                                                                    .max_w(px(220.0))
                                                                    .max_h(px(160.0))
                                                                    .object_fit(ObjectFit::Contain),
                                                            ),
                                                    )
                                                })
                                                .child(
                                                    div()
                                                        .text_size(px(10.0))
                                                        .text_color(p.muted)
                                                        .truncate()
                                                        .child(attached.attachment.name.clone()),
                                                )
                                        })),
                                )
                            })
                            .when(!text.is_empty(), |bubble| {
                                let fold_lines = turn_folding::user_prompt_fold_lines(text);
                                let is_expanded = self.expanded_user_prompts.contains(&block_idx)
                                    || find_match_state.is_some();
                                let is_folded = fold_lines.is_some() && !is_expanded;
                                bubble
                                    .child(
                                        div()
                                            .w_full()
                                            .when(is_folded, |d| {
                                                d.max_h(px(176.0)).overflow_hidden()
                                            })
                                            .child(text.clone()),
                                    )
                                    .when_some(fold_lines, |bubble, est_lines| {
                                        bubble.child(
                                            h_flex()
                                                .w_full()
                                                .justify_end()
                                                .pt_0p5()
                                                .border_t_1()
                                                .border_color(p.user_bubble_border.opacity(0.6))
                                                .child(
                                                    Button::new(("toggle-user-fold", block_idx))
                                                        .ghost()
                                                        .xsmall()
                                                        .label(if is_folded {
                                                            format!("Show full message (~{est_lines} lines)")
                                                        } else {
                                                            "Show less".into()
                                                        })
                                                        .on_click(cx.listener(
                                                            move |this, _, _, cx| {
                                                                if !this
                                                                    .expanded_user_prompts
                                                                    .remove(&block_idx)
                                                                {
                                                                    this.expanded_user_prompts
                                                                        .insert(block_idx);
                                                                }
                                                                cx.notify();
                                                            },
                                                        )),
                                                ),
                                        )
                                    })
                            }),
                    )
                    .when(!text.is_empty() || cp_idx.is_some(), |col| {
                        let user_copy_id = 500_000 + block_idx;
                        let copied_user = self.copied_block == Some(user_copy_id);
                        let copy_text = text.clone();
                        let edit_text = text.clone();
                        let can_edit_user = !self.busy && !self.compacting && !text.is_empty();
                        col.child(
                            h_flex()
                                .justify_end()
                                .items_center()
                                .gap_1()
                                .opacity(if copied_user || rewind_open { 1.0 } else { 0.68 })
                                .hover(|s| s.opacity(1.0))
                                .when(can_edit_user, |row| {
                                    let rewind_cp = cp_idx;
                                    row.child(
                                        Button::new(("edit-user-msg", user_copy_id))
                                            .ghost()
                                            .xsmall()
                                            .icon(IconName::Pencil)
                                            .label(if rewind_cp.is_some() {
                                                "Edit from here"
                                            } else {
                                                "Edit"
                                            })
                                            .tooltip(if rewind_cp.is_some() {
                                                "Rewind chat to before this prompt and load it into the composer"
                                            } else {
                                                "Load this prompt into the composer to edit & resend"
                                            })
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                if let Some(cp) = rewind_cp {
                                                    this.rewind_to_checkpoint_with_draft(
                                                        cp,
                                                        false,
                                                        true,
                                                        Some(edit_text.clone()),
                                                        window,
                                                        cx,
                                                    );
                                                } else {
                                                    this.prompt_history_idx = None;
                                                    this.prompt_history_draft = None;
                                                    this.composer.update(cx, |s, cx| {
                                                        s.set_value(edit_text.clone(), window, cx);
                                                        s.focus(window, cx);
                                                    });
                                                    this.show_toast(
                                                        "Prompt loaded into composer — edit and send.".into(),
                                                        None,
                                                        cx,
                                                    );
                                                    cx.notify();
                                                }
                                            })),
                                    )
                                })
                                .when(!text.is_empty(), |row| {
                                    row.child(
                                        Button::new(("copy-user-msg", user_copy_id))
                                            .ghost()
                                            .xsmall()
                                            .icon(if copied_user {
                                                IconName::Check
                                            } else {
                                                IconName::Copy
                                            })
                                            .label(if copied_user { "Copied" } else { "Copy" })
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                cx.write_to_clipboard(ClipboardItem::new_string(
                                                    copy_text.clone(),
                                                ));
                                                this.copied_block = Some(user_copy_id);
                                                cx.notify();
                                                cx.spawn(async move |this, cx| {
                                                    cx.background_executor()
                                                        .timer(Duration::from_secs(2))
                                                        .await;
                                                    let _ = this.update(cx, |this, cx| {
                                                        if this.copied_block == Some(user_copy_id) {
                                                            this.copied_block = None;
                                                            cx.notify();
                                                        }
                                                    });
                                                })
                                                .detach();
                                            })),
                                    )
                                })
                                .when_some(cp_idx, |row, idx| {
                                    row.child(
                                        Button::new(("rewind-toggle", idx))
                                            .ghost()
                                            .xsmall()
                                            .label(if rewind_open { "Rewind ▾" } else { "↺ Rewind" })
                                            .tooltip("Restore workspace files and/or chat to before this message")
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.rewind_menu_msg = if this.rewind_menu_msg == Some(idx) {
                                                    None
                                                } else {
                                                    Some(idx)
                                                };
                                                cx.notify();
                                            })),
                                    )
                                }),
                        )
                    })
                    .when_some(cp_idx.filter(|_| rewind_open), |col, idx| {
                        col.child(
                            h_flex()
                                .px_2()
                                .py_1p5()
                                .gap_1p5()
                                .items_center()
                                .rounded(crate::design::radius::MD)
                                .bg(p.surface_subtle)
                                .border_1()
                                .border_color(p.accent.opacity(0.45))
                                .child(
                                    Button::new(("rewind-both", idx))
                                        .primary()
                                        .xsmall()
                                        .label("Restore code & chat")
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.rewind_to_checkpoint(idx, true, true, window, cx);
                                        })),
                                )
                                .child(
                                    Button::new(("rewind-code", idx))
                                        .xsmall()
                                        .label("Restore code only")
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.rewind_to_checkpoint(idx, true, false, window, cx);
                                        })),
                                )
                                .child(
                                    Button::new(("rewind-chat", idx))
                                        .xsmall()
                                        .ghost()
                                        .label("Branch chat only")
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.rewind_to_checkpoint(idx, false, true, window, cx);
                                        })),
                                ),
                        )
                    })
            }
            ChatBlock::Thinking { id, text, open, .. } => {
                self.render_work_thinking(*id, text, *open, p, window, cx)
            }
            ChatBlock::Assistant {
                id,
                key,
                text,
                guard_notes,
                msg_index,
                ..
            } => {
                let block_id = *id;
                let has_text = !text.trim().is_empty();
                let is_trailing_streaming = self.busy
                    && matches!(
                        self.blocks.last(),
                        Some(ChatBlock::Assistant { id: last_id, .. }) if *last_id == block_id
                    );
                let is_live = key == "live-text" || key == "current" || is_trailing_streaming;
                let show_actions = has_text && !is_live;
                let copied = self.copied_block == Some(block_id);
                let copy_text = text.clone();
                let fork_keep = (self.engine == ChatEngine::Builtin
                    && self.active_session.is_some()
                    && !self.busy
                    && !self.compacting)
                    .then(|| msg_index.map(|i| i + 1))
                    .flatten();
                let turn_citations = (*msg_index)
                    .and_then(|idx| self.citations_by_msg.get(&idx))
                    .cloned();
                let turn_edits = show_actions
                    .then(|| turn_edit_summaries.get(&block_id).copied())
                    .flatten();
                let can_undo_latest = turn_edits.is_some_and(|(_, _, _, is_latest)| is_latest)
                    && self.engine == ChatEngine::Builtin
                    && !self.busy
                    && !self.compacting
                    && !self.chat_mode.is_plan()
                    && !self.checkpoint_busy
                    && !self.checkpoints.is_empty();
                let review_scope = if self.engine == ChatEngine::Builtin && !self.checkpoints.is_empty()
                {
                    DiffScope::ThisChat
                } else {
                    DiffScope::WorkingTree
                };
                v_flex()
                    .w_full()
                    .flex_shrink_0()
                    .gap_2()
                    .when(has_text, |col| {
                        let chat_entity = cx.entity().clone();
                        let loaded_model_name = loaded_model_name.map(str::to_string);
                        // Fast-path during live streaming: skip hashing/splitting visual fences
                        // when the partial reply contains no chart/dashboard visual fences yet.
                        let may_have_visual = visuals::may_contain_visuals(text);
                        let parts = if may_have_visual {
                            Some(self.cached_visual_parts(block_id, text))
                        } else {
                            None
                        };
                        let has_visual = parts.as_ref().is_some_and(|ps| {
                            ps.iter()
                                .any(|part| matches!(part, visuals::MarkdownPart::Visual { .. }))
                        });
                        if !has_visual {
                            col.child(
                                div()
                                    .w_full()
                                    .text_sm()
                                    .child(
                                        self.cached_markdown_text_view(
                                            transcript_list::MarkdownCacheKey::Message(block_id),
                                            text,
                                            cx,
                                        )
                                        .selectable(true)
                                        .code_block_actions(make_code_block_actions(
                                            block_id,
                                            None,
                                            chat_entity,
                                            p,
                                            loaded_model_name,
                                        )),
                                    ),
                            )
                        } else {
                            let parts = parts.expect("has_visual implies parts is Some");
                            col.child(
                                v_flex()
                                    .w_full()
                                    .gap_2p5()
                                    .children(parts.iter().enumerate().map(|(seg_ix, part)| {
                                        let seg_seed =
                                            visual_segment_seed(block_id, seg_ix);
                                        match part {
                                            visuals::MarkdownPart::Markdown(md) => div()
                                                .w_full()
                                                .text_sm()
                                                .child(
                                                    self.cached_markdown_text_view(
                                                        transcript_list::MarkdownCacheKey::MessageSegment(seg_seed),
                                                        md,
                                                        cx,
                                                    )
                                                    .selectable(true)
                                                    .code_block_actions(
                                                        make_code_block_actions(
                                                            block_id,
                                                            Some(seg_ix),
                                                            chat_entity.clone(),
                                                            p,
                                                            loaded_model_name.clone(),
                                                        ),
                                                    ),
                                                )
                                                .into_any_element(),
                                            visuals::MarkdownPart::Visual { raw, spec } => {
                                                visuals::render_visual_card(
                                                    seg_seed,
                                                    raw.clone(),
                                                    spec,
                                                    p,
                                                    is_dark,
                                                )
                                            }
                                        }
                                    })),
                            )
                        }
                    })
                    .when_some(turn_citations, |col, citations| {
                        col.child(self.render_offline_sources_card(block_id, citations, cx))
                    })
                    .when(has_text && !self.desk_presentations.is_empty(), |col| {
                        let matched_decks: Vec<superviser_backend::ProjectPresentationSummary> = self
                            .desk_presentations
                            .iter()
                            .filter(|d| {
                                text.contains(&d.filename)
                                    || d.pdf_path
                                        .as_ref()
                                        .and_then(|p| p.file_name())
                                        .and_then(|n| n.to_str())
                                        .is_some_and(|pdf| text.contains(pdf))
                            })
                            .cloned()
                            .collect();
                        col.when(!matched_decks.is_empty(), |col| {
                            col.children(matched_decks.into_iter().enumerate().map(|(di, deck)| {
                                let present_path = deck.path.clone();
                                let pdf_deck_path = deck.path.clone();
                                let has_pdf = deck.pdf_path.is_some();
                                let id_base = block_id.saturating_mul(16).saturating_add(di);
                                h_flex()
                                    .w_full()
                                    .p_3()
                                    .gap_3()
                                    .items_center()
                                    .justify_between()
                                    .rounded(crate::design::radius::MD)
                                    .bg(p.surface_subtle)
                                    .border_1()
                                    .border_color(p.accent.opacity(0.4))
                                    .child(
                                        h_flex()
                                            .flex_1()
                                            .min_w_0()
                                            .gap_2p5()
                                            .items_center()
                                            .child(
                                                h_flex()
                                                    .size(px(34.0))
                                                    .flex_shrink_0()
                                                    .items_center()
                                                    .justify_center()
                                                    .rounded(crate::design::radius::SM)
                                                    .bg(p.accent.opacity(0.14))
                                                    .child(
                                                        Icon::new(IconName::Presentation)
                                                            .size(px(16.0))
                                                            .text_color(p.accent),
                                                    ),
                                            )
                                            .child(
                                                v_flex()
                                                    .flex_1()
                                                    .min_w_0()
                                                    .gap_0p5()
                                                    .child(
                                                        div()
                                                            .text_xs()
                                                            .font_weight(
                                                                gpui_kit::FontWeight::SEMIBOLD,
                                                            )
                                                            .text_color(p.text)
                                                            .truncate()
                                                            .child(deck.title.clone()),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_xs()
                                                            .text_color(p.muted)
                                                            .truncate()
                                                            .child(format!(
                                                                "{} slides  ·  {} theme  ·  presentations/{}",
                                                                deck.slide_count,
                                                                deck.theme.label(),
                                                                deck.filename
                                                            )),
                                                    ),
                                            ),
                                    )
                                    .child(
                                        h_flex()
                                            .gap_1p5()
                                            .items_center()
                                            .flex_shrink_0()
                                            .child(
                                                Button::new(("chat-deck-present", id_base))
                                                    .small()
                                                    .primary()
                                                    .icon(IconName::Play)
                                                    .label("Present")
                                                    .on_click(cx.listener(
                                                        move |this, _, window, cx| {
                                                            this.open_presentation_deck(
                                                                present_path.clone(),
                                                                window,
                                                                cx,
                                                            );
                                                        },
                                                    )),
                                            )
                                            .child(
                                                Button::new(("chat-deck-pdf", id_base))
                                                    .small()
                                                    .icon(IconName::Download)
                                                    .label(if has_pdf {
                                                        "Open PDF"
                                                    } else {
                                                        "Export PDF"
                                                    })
                                                    .on_click(cx.listener(
                                                        move |this, _, _, cx| {
                                                            this.export_desk_deck_pdf(
                                                                pdf_deck_path.clone(),
                                                                cx,
                                                            );
                                                        },
                                                    )),
                                            ),
                                    )
                            }))
                        })
                    })
                    .when(show_actions, |col| {
                        let mentioned = self
                            .selected_project
                            .as_deref()
                            .map(|pid| self.cached_mentioned_files(pid, block_id, text))
                            .unwrap_or_default();
                        col.when(!mentioned.is_empty(), |col| {
                            let ed_label = self.effective_editor_label();
                            col.child(
                                h_flex()
                                    .flex_wrap()
                                    .gap_1p5()
                                    .items_center()
                                    .children(mentioned.into_iter().enumerate().map(|(fi, (label, info))| {
                                        let id_base = block_id.saturating_mul(16).saturating_add(fi);
                                        let p_default = label.clone();
                                        let p_editor = label.clone();
                                        let p_finder = label.clone();
                                        h_flex()
                                            .px_2()
                                            .py(px(2.0))
                                            .gap_1()
                                            .items_center()
                                            .rounded(crate::design::radius::SM)
                                            .bg(p.surface_subtle)
                                            .border_1()
                                            .border_color(p.line.opacity(0.75))
                                            .child({
                                                let p_view = label.clone();
                                                div()
                                                    .id(("msg-file-lbl", id_base))
                                                    .cursor_pointer()
                                                    .text_xs()
                                                    .font_family(crate::design::font::mono())
                                                    .text_color(p.accent)
                                                    .hover(|d| d.underline())
                                                    .tooltip(|w, cx| {
                                                        Tooltip::new("Open in built-in Files viewer")
                                                            .build(w, cx)
                                                    })
                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                        this.open_file_in_viewer(p_view.clone(), None, cx);
                                                    }))
                                                    .child(label)
                                            })
                                            .child(self.render_open_file_button(
                                                format!("msg-file-open-{id_base}"),
                                                p_default,
                                                info.runs_code,
                                                ed_label.clone(),
                                                p,
                                                cx,
                                            ))
                                            .when_some(ed_label.clone(), |chip, ed| {
                                                chip.child(
                                                    Button::new(("msg-file-ed", id_base))
                                                        .ghost()
                                                        .xsmall()
                                                        .label(ed.clone())
                                                        .tooltip(format!("Open in default code editor ({ed})"))
                                                        .on_click(cx.listener(move |this, _, _, cx| {
                                                            this.open_project_file(p_editor.clone(), "editor", cx);
                                                        })),
                                                )
                                            })
                                            .child(
                                                Button::new(("msg-file-finder", id_base))
                                                    .ghost()
                                                    .xsmall()
                                                    .icon(IconName::FolderOpen)
                                                    .tooltip("Reveal in Finder")
                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                        this.open_project_file(p_finder.clone(), "finder", cx);
                                                    })),
                                            )
                                    })),
                            )
                        })
                    })
                    .children(guard_notes.iter().map(|note| {
                        h_flex()
                            .w_full()
                            .rounded(crate::design::radius::SM)
                            .bg(p.warn.opacity(0.12))
                            .border_1()
                            .border_color(p.warn.opacity(0.35))
                            .overflow_hidden()
                            .child(div().w(px(3.0)).flex_shrink_0().bg(p.warn))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .px_3()
                                    .py_2()
                                    .text_color(p.text)
                                    .text_xs()
                                    .child(format_guard_note(note)),
                            )
                    }))
                    .when(show_actions, |col| {
                        let copy_tip: SharedString = if copied {
                            "Copied reply markdown".into()
                        } else {
                            "Copy reply markdown".into()
                        };
                        let docx_text = copy_text.clone();
                        let quote_src_text = copy_text.clone();
                        let side_src_text = copy_text.clone();
                        let save_meeting_text = copy_text.clone();
                        let has_project = self.selected_project.is_some();
                        let can_save_meeting = self.desk_selected_meeting.is_some()
                            || (self.chat_mode.is_desk() && !self.desk_meetings.is_empty());
                        let meeting_tip: SharedString = self
                            .desk_selected_meeting
                            .as_ref()
                            .map(|m| format!("Save as ## Summary in \"{}\"", m.title).into())
                            .unwrap_or_else(|| {
                                "Save reply into latest meeting's ## Summary section".into()
                            });
                        let is_latest_assistant = !self.blocks[block_idx + 1..].iter().any(|b| {
                            matches!(b, ChatBlock::Assistant { text, .. } if !text.trim().is_empty())
                        });
                        let can_regenerate = is_latest_assistant && !self.busy && !self.compacting;
                        col.child(
                            h_flex()
                                .mt_0p5()
                                .gap_1()
                                .items_center()
                                .when(can_regenerate, |row| {
                                    row.child(
                                        div()
                                            .id(("regen-msg", block_id))
                                            .size(px(24.0))
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .rounded(crate::design::radius::SM)
                                            .cursor_pointer()
                                            .text_color(p.muted.opacity(0.78))
                                            .hover(move |s| s.bg(p.hover).text_color(p.text))
                                            .active(move |s| s.bg(p.selected))
                                            .tooltip(|window, cx| {
                                                Tooltip::new("Regenerate response").build(window, cx)
                                            })
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.retry_last_turn(window, cx);
                                            }))
                                            .child(Icon::new(IconName::RefreshCw).size(px(13.0))),
                                    )
                                })
                                .child(
                                    div()
                                        .id(("copy-msg", block_id))
                                        .size(px(24.0))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .rounded(crate::design::radius::SM)
                                        .cursor_pointer()
                                        .bg(if copied {
                                            p.good.opacity(0.12)
                                        } else {
                                            hsla(0.0, 0.0, 0.0, 0.0)
                                        })
                                        .text_color(if copied {
                                            p.good
                                        } else {
                                            p.muted.opacity(0.78)
                                        })
                                        .hover(move |s| {
                                            if copied {
                                                s.bg(p.good.opacity(0.18))
                                            } else {
                                                s.bg(p.hover).text_color(p.text)
                                            }
                                        })
                                        .active(move |s| s.bg(p.selected))
                                        .tooltip(move |window, cx| {
                                            Tooltip::new(copy_tip.clone()).build(window, cx)
                                        })
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            cx.write_to_clipboard(ClipboardItem::new_string(
                                                copy_text.clone(),
                                            ));
                                            this.mark_block_copied(block_id, cx);
                                        }))
                                        .child(
                                            Icon::new(if copied {
                                                IconName::Check
                                            } else {
                                                IconName::Copy
                                            })
                                            .size(px(13.0)),
                                        ),
                                )
                                .child({
                                    let quote_text = quote_src_text.clone();
                                    div()
                                        .id(("quote-msg", block_id))
                                        .size(px(24.0))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .rounded(crate::design::radius::SM)
                                        .cursor_pointer()
                                        .text_color(p.muted.opacity(0.78))
                                        .hover(move |s| s.bg(p.hover).text_color(p.text))
                                        .active(move |s| s.bg(p.selected))
                                        .tooltip(|window, cx| {
                                            Tooltip::new("Quote / cite this reply in composer")
                                                .build(window, cx)
                                        })
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.quote_assistant_block(
                                                block_idx,
                                                &quote_text,
                                                window,
                                                cx,
                                            );
                                        }))
                                        .child(Icon::new(IconName::MessageSquare).size(px(13.0)))
                                })
                                .child({
                                    let side_text = side_src_text.clone();
                                    div()
                                        .id(("side-chat-msg", block_id))
                                        .size(px(24.0))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .rounded(crate::design::radius::SM)
                                        .cursor_pointer()
                                        .text_color(p.muted.opacity(0.78))
                                        .hover(move |s| s.bg(p.hover).text_color(p.text))
                                        .active(move |s| s.bg(p.selected))
                                        .tooltip(|window, cx| {
                                            Tooltip::new("Ask about this reply in Side chat (/btw)")
                                                .build(window, cx)
                                        })
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.open_side_chat(
                                                Some(side_text.clone()),
                                                None,
                                                window,
                                                cx,
                                            );
                                        }))
                                        .child(Icon::new(IconName::MessagesSquare).size(px(13.0)))
                                })
                                .child({
                                    let speak_text = side_src_text.clone();
                                    let speaking = self
                                        .tts_child
                                        .as_ref()
                                        .is_some_and(|(id, _)| *id == block_id);
                                    div()
                                        .id(("speak-msg", block_id))
                                        .size(px(24.0))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .rounded(crate::design::radius::SM)
                                        .cursor_pointer()
                                        .text_color(if speaking {
                                            p.accent
                                        } else {
                                            p.muted.opacity(0.78)
                                        })
                                        .hover(move |s| s.bg(p.hover).text_color(p.text))
                                        .active(move |s| s.bg(p.selected))
                                        .tooltip(move |window, cx| {
                                            Tooltip::new(if speaking {
                                                "Stop reading aloud"
                                            } else {
                                                "Read reply aloud (macOS speech)"
                                            })
                                            .build(window, cx)
                                        })
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.toggle_read_aloud(block_id, &speak_text, cx);
                                        }))
                                        .child(
                                            Icon::new(if speaking {
                                                IconName::Square
                                            } else {
                                                IconName::AudioLines
                                            })
                                            .size(px(13.0)),
                                        )
                                })
                                .when(has_project, |row| {
                                    row.child(
                                        div()
                                            .id(("docx-msg", block_id))
                                            .size(px(24.0))
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .rounded(crate::design::radius::SM)
                                            .cursor_pointer()
                                            .text_color(p.muted.opacity(0.78))
                                            .hover(move |s| s.bg(p.hover).text_color(p.text))
                                            .active(move |s| s.bg(p.selected))
                                            .tooltip(|window, cx| {
                                                Tooltip::new("Export reply to Word (.docx)")
                                                    .build(window, cx)
                                            })
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.export_markdown_reply_to_docx(
                                                    docx_text.clone(),
                                                    cx,
                                                );
                                            }))
                                            .child(Icon::new(IconName::FileText).size(px(13.0))),
                                    )
                                })
                                .when(can_save_meeting, |row| {
                                    row.child(
                                        div()
                                            .id(("save-meeting-sum-msg", block_id))
                                            .size(px(24.0))
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .rounded(crate::design::radius::SM)
                                            .cursor_pointer()
                                            .text_color(p.muted.opacity(0.78))
                                            .hover(move |s| s.bg(p.hover).text_color(p.accent))
                                            .active(move |s| s.bg(p.selected))
                                            .tooltip(move |window, cx| {
                                                Tooltip::new(meeting_tip.clone()).build(window, cx)
                                            })
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                this.save_text_as_desk_meeting_summary(
                                                    save_meeting_text.clone(),
                                                    window,
                                                    cx,
                                                );
                                            }))
                                            .child(Icon::new(IconName::Sparkles).size(px(13.0))),
                                    )
                                })
                                .when_some(fork_keep, |row, keep| {
                                    row.child(
                                        div()
                                            .id(("fork-msg", block_id))
                                            .size(px(24.0))
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .rounded(crate::design::radius::SM)
                                            .cursor_pointer()
                                            .text_color(p.muted.opacity(0.78))
                                            .hover(move |s| s.bg(p.hover).text_color(p.text))
                                            .active(move |s| s.bg(p.selected))
                                            .tooltip(|window, cx| {
                                                Tooltip::new("Branch a new chat from this reply")
                                                    .build(window, cx)
                                            })
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                this.fork_at(keep, window, cx);
                                            }))
                                            .child(Icon::new(IconName::GitBranch).size(px(13.0))),
                                    )
                                })
                                .when_some(turn_edits, |row, (file_count, adds, dels, _)| {
                                    let turn_scope = msg_index
                                        .and_then(|mi| {
                                            self.checkpoints
                                                .iter()
                                                .copied()
                                                .filter(|&c| c <= mi)
                                                .max()
                                                .map(DiffScope::Turn)
                                        })
                                        .unwrap_or(review_scope);
                                    let review_tip = if matches!(turn_scope, DiffScope::Turn(_)) {
                                        format!(
                                            "Inspect this turn's checkpoint diff across {file_count} file{}",
                                            if file_count == 1 { "" } else { "s" }
                                        )
                                    } else if file_count == 1 {
                                        "Review the file changes made in this chat (⌘⇧D)".to_string()
                                    } else {
                                        format!("Review changes across {file_count} files (⌘⇧D)")
                                    };
                                    row.child(
                                        h_flex()
                                            .id(("review-turn-edits", block_id))
                                            .h(px(24.0))
                                            .px_2()
                                            .gap_1p5()
                                            .items_center()
                                            .rounded(crate::design::radius::SM)
                                            .cursor_pointer()
                                            .border_1()
                                            .bg(p.surface_subtle)
                                            .border_color(p.line.opacity(0.8))
                                            .hover(move |s| {
                                                s.bg(p.hover)
                                                    .border_color(p.accent.opacity(0.5))
                                            })
                                            .tooltip(move |w, cx| {
                                                Tooltip::new(review_tip.clone()).build(w, cx)
                                            })
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.toggle_diff_drawer(Some(turn_scope), cx);
                                            }))
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                                                    .text_color(p.text)
                                                    .child("Review changes"),
                                            )
                                            .when(adds > 0 || dels > 0, |pill| {
                                                pill.child(
                                                    h_flex()
                                                        .gap_1()
                                                        .font_family(crate::design::font::MONO)
                                                        .text_size(px(10.5))
                                                        .child(
                                                            div()
                                                                .text_color(p.good)
                                                                .child(format!("+{adds}")),
                                                        )
                                                        .child(
                                                            div()
                                                                .text_color(p.bad)
                                                                .child(format!("-{dels}")),
                                                        ),
                                                )
                                            })
                                            .when(adds == 0 && dels == 0, |pill| {
                                                pill.child(
                                                    div()
                                                        .text_size(px(10.5))
                                                        .text_color(p.muted)
                                                        .child(if file_count == 1 {
                                                            "1 file".to_string()
                                                        } else {
                                                            format!("{file_count} files")
                                                        }),
                                                )
                                            }),
                                    )
                                    .when(can_undo_latest, |row| {
                                        row.child(
                                            h_flex()
                                                .id(("undo-turn-edits", block_id))
                                                .h(px(24.0))
                                                .px_2()
                                                .gap_1()
                                                .items_center()
                                                .rounded(crate::design::radius::SM)
                                                .cursor_pointer()
                                                .text_xs()
                                                .text_color(p.muted.opacity(0.8))
                                                .hover(move |s| {
                                                    s.bg(p.hover).text_color(p.text)
                                                })
                                                .tooltip(|w, cx| {
                                                    Tooltip::new(
                                                        "Undo the agent's latest file changes (/undo)",
                                                    )
                                                    .build(w, cx)
                                                })
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.undo_latest_checkpoint(cx);
                                                }))
                                                .child("↩ Undo"),
                                        )
                                    })
                                }),
                        )
                    })
            }
            ChatBlock::ToolCall(tc) => {
                self.render_work_tool_call(tc, loaded_model_name, p, window, cx)
            }
            ChatBlock::Compaction {
                id,
                before_index,
                summary,
                open,
            } => {
                let block_id = *id;
                let count_prefix = if *before_index == 1 {
                    "1 earlier message".to_string()
                } else {
                    format!("{before_index} earlier messages")
                };
                v_flex()
                    .w_full()
                    .flex_shrink_0()
                    .rounded(crate::design::radius::MD)
                    .border_1()
                    .border_color(p.line.opacity(0.75))
                    .bg(p.surface_subtle)
                    .child(
                        h_flex()
                            .id(("compaction-head", block_id))
                            .cursor_pointer()
                            .px_3()
                            .py_1p5()
                            .gap_2()
                            .items_center()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.toggle_block_open(block_id, cx);
                            }))
                            .child(
                                Icon::new(if *open {
                                    IconName::ChevronDown
                                } else {
                                    IconName::ChevronRight
                                })
                                .size(px(12.0))
                                .flex_shrink_0()
                                .text_color(p.muted.opacity(0.8)),
                            )
                            .child(
                                h_flex()
                                    .gap_1()
                                    .items_center()
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_weight(gpui_kit::FontWeight::MEDIUM)
                                            .text_color(p.muted)
                                            .child(count_prefix),
                                    )
                                    .child(crate::learn::inline_explainer_popover(
                                        format!("compact-exp-{block_id}"),
                                        "compacted",
                                        &crate::learn::COMPACTION_CONCEPT,
                                        None,
                                        px(12.0),
                                        gpui_kit::FontWeight::MEDIUM,
                                        p.muted,
                                        p.muted.opacity(0.55),
                                        p,
                                    )),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .text_xs()
                                    .text_color(p.muted.opacity(0.75))
                                    .child(if *open {
                                        "Click to hide summary"
                                    } else {
                                        "Click to view summary"
                                    }),
                            ),
                    )
                    .when(*open, |card| {
                        card.child(
                            div()
                                .px_3()
                                .pb_2()
                                .pt_1()
                                .border_t_1()
                                .border_color(p.line)
                                .text_xs()
                                .text_color(p.muted)
                                .child(
                                    self.cached_markdown_text_view(
                                        transcript_list::MarkdownCacheKey::Compaction(block_id),
                                        summary,
                                        cx,
                                    )
                                    .selectable(true)
                                    .code_block_actions(make_code_block_actions(
                                        block_id,
                                        None,
                                        cx.entity().clone(),
                                        p,
                                        self.loaded_explain_model().map(|(_, name)| name),
                                    )),
                                ),
                        )
                    })
            }
            ChatBlock::StatusNote { text, is_error } => {
                let status_idx = block_idx;
                let is_trailing = status_idx + 1 == self.blocks.len();
                let can_retry = *is_error
                    && is_trailing
                    && !self.busy
                    && !self.compacting
                    && self.blocks.iter().rev().any(|b| {
                        matches!(
                            b,
                            ChatBlock::User { text, images, .. }
                                if !text.trim().is_empty() || !images.is_empty()
                        )
                    });
                let status_copy_id = 900_000 + status_idx;
                let copied_status = self.copied_block == Some(status_copy_id);
                let copy_text = text.clone();
                let status_md = if *is_error {
                    escape_markdown_literal(text)
                } else {
                    text.clone()
                };
                let failed_edits = (!self.busy
                    && !self.compacting
                    && status_idx > 0
                    && (*is_error || text == "Stopped."))
                    .then(|| {
                        Self::compute_failed_turn_edit_summaries(&self.blocks)
                            .get(&status_idx)
                            .copied()
                    })
                    .flatten();
                let failed_review_scope =
                    if self.engine == ChatEngine::Builtin && !self.checkpoints.is_empty() {
                        DiffScope::ThisChat
                    } else {
                        DiffScope::WorkingTree
                    };
                v_flex()
                    .w_full()
                    .flex_shrink_0()
                    .gap_1p5()
                    .child(
                        h_flex()
                            .w_full()
                            .flex_shrink_0()
                            .px_3()
                            .py_2()
                            .gap_2()
                            .items_center()
                            .justify_between()
                            .rounded(px(6.0))
                            .bg(if *is_error {
                                p.bad.opacity(0.14)
                            } else {
                                p.chip
                            })
                            .text_color(if *is_error { p.bad } else { p.muted })
                            .text_xs()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .child(
                                        self.cached_markdown_text_view(
                                            transcript_list::MarkdownCacheKey::StatusNote(
                                                status_idx,
                                            ),
                                            &status_md,
                                            cx,
                                        )
                                        .selectable(true),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .flex_shrink_0()
                                    .gap_1()
                                    .items_center()
                                    .when(*is_error, |row| {
                                        row.child(
                                            Button::new(("copy-status-note", status_idx))
                                                .xsmall()
                                                .ghost()
                                                .icon(if copied_status {
                                                    IconName::Check
                                                } else {
                                                    IconName::Copy
                                                })
                                                .label(if copied_status {
                                                    "Copied"
                                                } else {
                                                    "Copy"
                                                })
                                                .tooltip("Copy error message")
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    cx.write_to_clipboard(
                                                        ClipboardItem::new_string(
                                                            copy_text.clone(),
                                                        ),
                                                    );
                                                    this.copied_block = Some(status_copy_id);
                                                    cx.notify();
                                                    cx.spawn(async move |this, cx| {
                                                        cx.background_executor()
                                                            .timer(Duration::from_secs(2))
                                                            .await;
                                                        let _ = this.update(cx, |this, cx| {
                                                            if this.copied_block
                                                                == Some(status_copy_id)
                                                            {
                                                                this.copied_block = None;
                                                                cx.notify();
                                                            }
                                                        });
                                                    })
                                                    .detach();
                                                })),
                                        )
                                    })
                                    .when(can_retry, |row| {
                                        row.child(
                                            Button::new(("retry-last-turn", status_idx))
                                                .xsmall()
                                                .ghost()
                                                .label("Retry")
                                                .on_click(cx.listener(move |this, _, window, cx| {
                                                    this.retry_last_turn(window, cx);
                                                })),
                                        )
                                    }),
                            ),
                    )
                    .when_some(
                        failed_edits,
                        |col, (file_count, adds, dels, is_latest, turn_user_msg_idx)| {
                            let turn_scope = if self.engine == ChatEngine::Builtin
                                && let Some(u_idx) = turn_user_msg_idx
                                && self.checkpoints.contains(&u_idx)
                            {
                                DiffScope::Turn(u_idx)
                            } else {
                                failed_review_scope
                            };
                            let can_undo = is_latest
                                && self.engine == ChatEngine::Builtin
                                && !self.chat_mode.is_plan()
                                && !self.checkpoint_busy
                                && !self.checkpoints.is_empty();
                            col.child(
                                h_flex()
                                    .w_full()
                                    .px_3()
                                    .py_1p5()
                                    .gap_2()
                                    .items_center()
                                    .justify_between()
                                    .rounded(crate::design::radius::SM)
                                    .bg(p.surface_subtle)
                                    .border_1()
                                    .border_color(p.warn.opacity(0.4))
                                    .child(
                                        h_flex()
                                            .gap_2()
                                            .items_center()
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                                                    .text_color(p.text)
                                                    .child(format!(
                                                        "Partial edits left behind ({} {})",
                                                        file_count,
                                                        if file_count == 1 {
                                                            "file"
                                                        } else {
                                                            "files"
                                                        }
                                                    )),
                                            )
                                            .when(adds > 0 || dels > 0, |row| {
                                                row.child(
                                                    h_flex()
                                                        .gap_1()
                                                        .font_family(crate::design::font::MONO)
                                                        .text_size(px(10.5))
                                                        .child(
                                                            div()
                                                                .text_color(p.good)
                                                                .child(format!("+{adds}")),
                                                        )
                                                        .child(
                                                            div()
                                                                .text_color(p.bad)
                                                                .child(format!("-{dels}")),
                                                        ),
                                                )
                                            }),
                                    )
                                    .child(
                                        h_flex()
                                            .gap_1()
                                            .items_center()
                                            .child(
                                                Button::new(("failed-turn-diff", status_idx))
                                                    .ghost()
                                                    .xsmall()
                                                    .label("Review diff")
                                                    .on_click(cx.listener(
                                                        move |this, _, _, cx| {
                                                            this.toggle_diff_drawer(
                                                                Some(turn_scope),
                                                                cx,
                                                            );
                                                        },
                                                    )),
                                            )
                                            .when(can_undo, |row| {
                                                row.child(
                                                    Button::new(("failed-turn-undo", status_idx))
                                                        .ghost()
                                                        .xsmall()
                                                        .label("↩ Undo")
                                                        .on_click(cx.listener(
                                                            |this, _, _, cx| {
                                                                this.undo_latest_checkpoint(cx);
                                                            },
                                                        )),
                                                )
                                            }),
                                    ),
                            )
                        },
                    )
            }
            ChatBlock::SessionDivider { id, label } => div()
                .w_full()
                .flex_shrink_0()
                .child(
                    h_flex()
                        .id(("session-divider", *id))
                        .w_full()
                        .py_2()
                        .gap_3()
                        .items_center()
                        .child(div().flex_1().h(px(1.0)).bg(p.line.opacity(0.75)))
                        .child(
                            div()
                                .px_2p5()
                                .py(px(2.0))
                                .rounded_full()
                                .bg(p.chip)
                                .border_1()
                                .border_color(p.line.opacity(0.7))
                                .text_size(px(10.5))
                                .font_weight(gpui_kit::FontWeight::MEDIUM)
                                .text_color(p.muted)
                                .child(label.clone()),
                        )
                        .child(div().flex_1().h(px(1.0)).bg(p.line.opacity(0.75))),
                ),
        };

        let result = if let Some((is_active_match, match_no, match_total)) = find_match_state {
            v_flex()
                .w_full()
                .gap_1()
                .p_1p5()
                .rounded(crate::design::radius::LG)
                .bg(p.accent.opacity(if is_active_match { 0.09 } else { 0.04 }))
                .border_1()
                .border_color(p.accent.opacity(if is_active_match { 0.72 } else { 0.30 }))
                .child(
                    h_flex()
                        .items_center()
                        .gap_1p5()
                        .child(
                            div()
                                .px_1p5()
                                .py(px(1.0))
                                .rounded(crate::design::radius::XS)
                                .bg(if is_active_match {
                                    p.accent
                                } else {
                                    p.accent.opacity(0.16)
                                })
                                .text_size(px(10.0))
                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                .text_color(if is_active_match {
                                    p.accent_text
                                } else {
                                    p.accent
                                })
                                .child(format!("Match {match_no}/{match_total}")),
                        ),
                )
                .child(inner)
        } else {
            inner
        };
        result
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn render_session_row(
        &self,
        idx: usize,
        s: &SessionMeta,
        depth: usize,
        is_archived: bool,
        show_project_header: bool,
        search_empty: bool,
        any_subscription_session: bool,
        active_subagents: &HashMap<(String, String), usize>,
        active_pr_watches: &HashMap<String, PrWatchRecord>,
        chat_titles: &HashMap<String, String>,
        theme_cfg: &crate::theme::ThemeConfig,
        p: crate::theme::Palette,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let is_dark = cx.theme().mode == ThemeMode::Dark;
        let pid_open = s.project_id.clone();
        let pid_key = s.project_id.clone();
        let pid_arch = s.project_id.clone();
        let pid_del = s.project_id.clone();
        let sid_open = s.id.clone();
        let sid_key = s.id.clone();
        let sid_arch = s.id.clone();
        let sid_del = s.id.clone();
        let display_title = if chat_titles.is_empty() {
            s.title.clone()
        } else {
            chat_titles
                .get(&format!("{}/{}", s.project_id, s.id))
                .cloned()
                .unwrap_or_else(|| s.title.clone())
        };
        let title_del = display_title.clone();
        let engine_open = s.engine;
        let engine_key = s.engine;
        let engine_del = s.engine;
        let active = self.active_session.as_deref() == Some(s.id.as_str())
            && self.selected_project.as_deref() == Some(s.project_id.as_str())
            && self.engine == s.engine;
        let show_harness_badge = s.engine.is_subscription() || any_subscription_session;
        let harness_badge_label = s.engine.short_label();
        let harness_is_sub = s.engine.is_subscription();
        let focus_handle = self
            .session_focus_handles
            .get(&(s.project_id.clone(), s.id.clone()))
            .cloned()
            .unwrap_or_else(|| {
                window
                    .use_keyed_state(("session-focus", idx), cx, |_, cx| cx.focus_handle())
                    .read(cx)
                    .clone()
            });
        let is_focused = focus_handle.is_focused(window);
        let awaiting_approval = self
            .pending_approvals_by_session
            .get(&s.id)
            .is_some_and(|list| !list.is_empty())
            || self.pending_user_questions_by_session.contains_key(&s.id);
        let active_subagent_count = active_subagents
            .get(&(s.project_id.clone(), s.id.clone()))
            .copied()
            .unwrap_or(0);
        let working_elapsed = self
            .working_since_by_session
            .get(&s.id)
            .map(|since| format_working_compact(since.elapsed().as_secs()));
        let is_done = self.done_sessions.contains(&s.id);
        let is_errored = self.errored_sessions.contains(&s.id);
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

        let search_hit = if !search_empty {
            self.sidebar_search_hits
                .get(&(s.project_id.clone(), s.id.clone()))
                .cloned()
        } else {
            None
        };

        let confirming_del = self.confirm_delete_chat.as_ref().is_some_and(
            |(cpid, cid, _, ceng)| {
                cpid == &s.project_id && cid == &s.id && *ceng == s.engine
            },
        );
        let pid_confirm_del = s.project_id.clone();
        let sid_confirm_del = s.id.clone();
        let engine_confirm_del = s.engine;
        let has_worktree = s.worktree_branch.is_some();
        let worktree_badge = s.worktree_branch.clone();
        let pr_watch_badge = active_pr_watches
            .get(&s.id)
            .filter(|w| w.project_id == s.project_id)
            .cloned();

        let is_hovered = self
            .hovered_sidebar_session
            .as_ref()
            .is_some_and(|(hp, hs)| hp == &s.project_id && hs == &s.id);
        let show_row_actions = active || is_focused || confirming_del || is_hovered;
        let is_pinned = self.is_pinned(&s.project_id, &s.id);
        let has_unsent_draft = self.session_has_unsent_draft(&s.project_id, &s.id);
        let pid_pin = s.project_id.clone();
        let sid_pin = s.id.clone();
        let pid_drop = s.project_id.clone();
        let sid_drop = s.id.clone();
        let pid_hover = s.project_id.clone();
        let sid_hover = s.id.clone();
        let eng_drop = s.engine;
        let harness_key_for_drag = s.engine.harness_key().to_string();
        let is_renaming = self.renaming_session.as_ref()
            == Some(&(s.project_id.clone(), s.id.clone()));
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
            let hint: SharedString = if is_archived {
                "Archived · Click to view · a Restore · Drop files to attach".into()
            } else {
                "Click to open · a Archive · p Pin · r Rename · Drop files to attach".into()
            };
            (title, body, points, hint)
        });
        let drop_accent = p.accent;
        let drag_ref = ReferencedThread {
            project_id: s.project_id.clone(),
            project_name: s.project_name.clone(),
            session_id: s.id.clone(),
            title: display_title.clone(),
            harness: harness_key_for_drag,
            worktree_branch: s.worktree_branch.clone(),
        };
        let click_ref = drag_ref.clone();
        let compact_row = theme_cfg.sidebar_density == crate::theme::SidebarDensity::Compact
            && !is_renaming
            && !confirming_del
            && search_hit.is_none();
        let row_opts = theme_cfg.sidebar_rows;
        let card = v_flex()
            .id(("session-row", idx))
            .relative()
            .track_focus(&focus_handle)
            .tab_stop(true)
            .tab_index(0)
            .flex_1()
            .min_w_0()
            .cursor_pointer()
            .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                let target = (pid_hover.clone(), sid_hover.clone());
                if *hovered {
                    if this.hovered_sidebar_session.as_ref() != Some(&target) {
                        this.hovered_sidebar_session = Some(target);
                        cx.notify();
                    }
                } else if this.hovered_sidebar_session.as_ref() == Some(&target) {
                    this.hovered_sidebar_session = None;
                    cx.notify();
                }
            }))
            .when(!is_renaming, |card| {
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
            .on_drop(cx.listener(move |this, paths: &ExternalPaths, window, cx| {
                cx.stop_propagation();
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
                this.handle_dropped_external_paths(paths.paths(), window, cx);
            }))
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
            .when(active || is_focused, |d| d.bg(p.selected))
            .when(!active && !is_focused && has_unsent_draft, |d| {
                d.bg(p.warn.opacity(0.06))
            })
            .hover(|d| d.bg(p.hover))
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
            .on_click(cx.listener(move |this, _, window, cx| {
                if this.sidebar_click_guarded() {
                    return;
                }
                this.mark_sidebar_user_action();
                this.open_session(pid_open.clone(), sid_open.clone(), engine_open, window, cx);
            }))
            .on_key_down(cx.listener(move |this, ev: &KeyDownEvent, window, cx| {
                if this.renaming_session.is_some() {
                    return;
                }
                let mods = &ev.keystroke.modifiers;
                if mods.platform || mods.control || mods.alt {
                    return;
                }
                match ev.keystroke.key.as_str() {
                    "enter" | "space" => {
                        cx.stop_propagation();
                        this.open_session(pid_key.clone(), sid_key.clone(), engine_key, window, cx);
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
                    "a" => {
                        cx.stop_propagation();
                        let archived = this.is_archived(&pid_key, &sid_key);
                        this.archive_chat(pid_key.clone(), sid_key.clone(), !archived, window, cx);
                    }
                    "r" => {
                        cx.stop_propagation();
                        this.begin_rename_session(pid_key.clone(), sid_key.clone(), window, cx);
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
                            .is_some_and(|(p, s, _, _)| p == &pid_key && s == &sid_key);
                        if already_armed {
                            this.delete_chat(pid_key.clone(), sid_key.clone(), engine_key, window, cx);
                        } else {
                            let title = this
                                .sessions
                                .iter()
                                .find(|s| s.project_id == pid_key && s.id == sid_key)
                                .map(|s| this.display_session_title(s))
                                .unwrap_or_default();
                            this.confirm_delete_chat =
                                Some((pid_key.clone(), sid_key.clone(), title, engine_key));
                            cx.notify();
                        }
                    }
                    _ => {}
                }
            }))
            // Compact 1-line T3 Code–style thread row
            .when(compact_row, |card| {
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
                let pid_p_c = pid_pin.clone();
                let sid_p_c = sid_pin.clone();
                let pid_a_c = pid_arch.clone();
                let sid_a_c = sid_arch.clone();
                let pid_d_c = pid_del.clone();
                let sid_d_c = sid_del.clone();
                let title_d_c = title_del.clone();
                let wt_compact = row_opts.show_worktree.then(|| worktree_badge.clone()).flatten();
                let pr_compact = row_opts.show_pr.then(|| pr_watch_badge.clone()).flatten();
                let model_compact = row_opts
                    .show_model
                    .then(|| s.model_name.clone())
                    .flatten()
                    .filter(|m| !m.is_empty());

                card.child(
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
                                    row.child(render_isolation_icon(("session-iso-c", idx), s.isolation, p))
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
                                    Button::new(("session-c-pin", idx))
                                        .ghost()
                                        .xsmall()
                                        .icon(if is_pinned {
                                            IconName::PinOff
                                        } else {
                                            IconName::Pin
                                        })
                                        .tooltip(if is_pinned { "Unpin (p)" } else { "Pin (p)" })
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            cx.stop_propagation();
                                            if this.sidebar_click_guarded() {
                                                return;
                                            }
                                            this.toggle_pin_chat(
                                                pid_p_c.clone(),
                                                sid_p_c.clone(),
                                                cx,
                                            );
                                        })),
                                )
                            })
                            .child(
                                Button::new(("session-c-arch", idx))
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
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        cx.stop_propagation();
                                        if this.sidebar_click_guarded() {
                                            return;
                                        }
                                        this.archive_chat(
                                            pid_a_c.clone(),
                                            sid_a_c.clone(),
                                            !is_archived,
                                            window,
                                            cx,
                                        );
                                    })),
                            )
                            .child(
                                Button::new(("session-c-del", idx))
                                    .ghost()
                                    .xsmall()
                                    .icon(IconName::Trash)
                                    .tooltip("Delete chat")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        cx.stop_propagation();
                                        if this.sidebar_click_guarded() {
                                            return;
                                        }
                                        this.confirm_delete_chat = Some((
                                            pid_d_c.clone(),
                                            sid_d_c.clone(),
                                            title_d_c.clone(),
                                            engine_del,
                                        ));
                                        cx.notify();
                                    })),
                            ),
                    )
                })
            })
            // Comfortable multi-line layout (or when renaming / search-match / confirming delete)
            .when(!compact_row && show_project_header, |card| {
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
                    if let Some(t) = rel_time.clone() {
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
                card.child(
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
                .child(if is_renaming {
                    div()
                        .id(("rename-flat", idx))
                        .w_full()
                        .on_click(|_, _, cx| cx.stop_propagation())
                        .on_key_down(|_, _, cx| cx.stop_propagation())
                        .child(Input::new(&self.rename_session_input).small())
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
            })
            .when(!compact_row && !show_project_header, |card| {
                let status_right = if awaiting_approval {
                    div()
                        .flex_shrink_0()
                        .text_xs()
                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                        .text_color(p.warn)
                        .child("⚠ Approval")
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
                                .child(elapsed),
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
                        .child("✓")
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
                card.child(
                    h_flex()
                        .w_full()
                        .items_start()
                        .justify_between()
                        .gap_2()
                        .child(if is_renaming {
                            div()
                                .id(("rename-grp", idx))
                                .flex_1()
                                .min_w_0()
                                .on_click(|_, _, cx| cx.stop_propagation())
                                .on_key_down(|_, _, cx| cx.stop_propagation())
                                .child(Input::new(&self.rename_session_input).small())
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
                )
            })
            // Optional full-text search excerpt when matched via ChatStore::search
            .when_some(search_hit, |card, hit| {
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
                card.child(
                    div()
                        .w_full()
                        .px_1p5()
                        .py(px(2.0))
                        .rounded(px(4.0))
                        .bg(p.accent.opacity(0.09))
                        .text_size(px(11.0))
                        .line_height(px(14.0))
                        .max_h(px(32.0))
                        .overflow_hidden()
                        .text_color(p.muted)
                        .child(format!("{role_lbl}{count_suffix}: {}", hit.snippet)),
                )
            })
            // Row 3: Isolation icon + model metadata + Archive / Delete actions (Comfortable mode)
            .when(!compact_row, |card| {
                card.child(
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
                                row.child(render_isolation_icon(("session-iso", idx), s.isolation, p))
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
                                            .id(("session-wt", idx))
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
                                            .id(("session-pr-watch", idx))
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
                                        Button::new(("session-ref", idx))
                                            .ghost()
                                            .xsmall()
                                            .icon(IconName::Link2)
                                            .tooltip("Reference thread in current chat (or drag into chat)")
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                cx.stop_propagation();
                                                this.attach_referenced_thread(click_ref.clone(), cx);
                                            })),
                                    )
                                })
                                .when(!is_archived, |row| {
                                    let pid_p = pid_pin.clone();
                                    let sid_p = sid_pin.clone();
                                    row.child(
                                        Button::new(("session-pin", idx))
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
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                cx.stop_propagation();
                                                if this.sidebar_click_guarded() {
                                                    return;
                                                }
                                                this.toggle_pin_chat(pid_p.clone(), sid_p.clone(), cx);
                                            })),
                                    )
                                })
                                .child({
                                    let pid_ren = pid_arch.clone();
                                    let sid_ren = sid_arch.clone();
                                    Button::new(("session-rename", idx))
                                        .ghost()
                                        .xsmall()
                                        .icon(IconName::Pencil)
                                        .tooltip("Rename thread (⌘⇧U)")
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            cx.stop_propagation();
                                            if this.sidebar_click_guarded() {
                                                return;
                                            }
                                            this.begin_rename_session(
                                                pid_ren.clone(),
                                                sid_ren.clone(),
                                                window,
                                                cx,
                                            );
                                        }))
                                })
                                .child(
                                    Button::new(("session-arch", idx))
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
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            cx.stop_propagation();
                                            if this.sidebar_click_guarded() {
                                                return;
                                            }
                                            this.archive_chat(
                                                pid_arch.clone(),
                                                sid_arch.clone(),
                                                !is_archived,
                                                window,
                                                cx,
                                            );
                                        })),
                                )
                                .child(
                                    Button::new(("session-del", idx))
                                        .ghost()
                                        .xsmall()
                                        .icon(IconName::Trash)
                                        .tooltip("Delete chat")
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            cx.stop_propagation();
                                            if this.sidebar_click_guarded() {
                                                return;
                                            }
                                            this.confirm_delete_chat = Some((
                                                pid_del.clone(),
                                                sid_del.clone(),
                                                title_del.clone(),
                                                engine_del,
                                            ));
                                            cx.notify();
                                        })),
                                ),
                        )
                    }),
                )
            })
            .when(confirming_del, |card| {
                card.child(
                    h_flex()
                        .id(("session-del-bar", idx))
                        .mt_1()
                        .pt_1p5()
                        .border_t_1()
                        .border_color(p.bad.opacity(0.35))
                        .items_center()
                        .justify_between()
                        .gap_1p5()
                        .on_click(|_, _, cx| {
                            cx.stop_propagation();
                        })
                        .child(
                            div()
                                .text_xs()
                                .text_color(p.bad)
                                .child(if has_worktree {
                                    "Delete chat & worktree?"
                                } else {
                                    "Delete this chat?"
                                }),
                        )
                        .child(
                            h_flex()
                                .gap_1()
                                .items_center()
                                .child(
                                    Button::new(("confirm-del-chat", idx))
                                        .danger()
                                        .xsmall()
                                        .label("Delete")
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            cx.stop_propagation();
                                            this.delete_chat(
                                                pid_confirm_del.clone(),
                                                sid_confirm_del.clone(),
                                                engine_confirm_del,
                                                window,
                                                cx,
                                            );
                                        })),
                                )
                                .child(
                                    Button::new(("cancel-del-chat", idx))
                                        .ghost()
                                        .xsmall()
                                        .label("Cancel")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            cx.stop_propagation();
                                            this.confirm_delete_chat = None;
                                            cx.notify();
                                        })),
                                ),
                        ),
                )
            });

        h_flex()
            .flex_shrink_0()
            .w_full()
            .when(depth > 0, |row| {
                row.pl(px(10.0 * depth as f32))
                    .gap_1p5()
                    .items_stretch()
                    .child(
                        div()
                            .w(px(2.0))
                            .my_1()
                            .rounded_full()
                            .bg(if active { p.accent } else { p.line }),
                    )
            })
            .child(card)
    }

    /// Opens a citation source: local workspace documents open directly in the OS default viewer
    /// (jumping to the cited PDF page on macOS when available), while offline Kiwix ZIM articles
    /// lazily start `kiwix-serve`.
    pub(super) fn open_knowledge_citation(
        &mut self,
        book: String,
        path: String,
        section: Option<String>,
        local_file: Option<PathBuf>,
        cx: &mut Context<Self>,
    ) {
        if let Some(local) = local_file {
            let page = section
                .as_deref()
                .and_then(presenter::parse_cited_page_number)
                .or_else(|| presenter::parse_cited_page_number(&path));
            if let Err(err) = presenter::open_path_in_os_at_page(&local, page) {
                self.blocks.push(ChatBlock::StatusNote {
                    text: format!("Couldn't open document {}: {err}", local.display()),
                    is_error: true,
                });
                self.scroll_if_following();
                cx.notify();
            }
            return;
        }
        let origin_gen = self.chat_gen;
        let rx = self.backend.open_knowledge_article(book, path, section);
        cx.spawn(async move |this, cx| {
            if let Ok(Err(err)) = rx.await {
                let _ = this.update(cx, |this, cx| {
                    if this.chat_gen == origin_gen {
                        this.blocks.push(ChatBlock::StatusNote {
                            text: format!("Couldn't open offline article: {err}"),
                            is_error: true,
                        });
                        this.scroll_if_following();
                        cx.notify();
                    }
                });
            }
        })
        .detach();
    }

    /// Loads the full extracted text of a cited local document page/slide/sheet off the UI thread
    /// so the user can double-check claims inline without opening an external viewer.
    pub(super) fn toggle_full_citation_page(
        &mut self,
        msg_idx: usize,
        ref_id: u32,
        local_path: PathBuf,
        section: Option<String>,
        cx: &mut Context<Self>,
    ) {
        if self
            .expanded_citation_full
            .as_ref()
            .is_some_and(|(m, r, _)| *m == msg_idx && *r == ref_id)
        {
            self.expanded_citation_full = None;
            self.loading_citation_full = None;
            cx.notify();
            return;
        }
        self.citation_full_gen = self.citation_full_gen.wrapping_add(1);
        let req_gen = self.citation_full_gen;
        let origin_chat_gen = self.chat_gen;
        self.loading_citation_full = Some((msg_idx, ref_id));
        cx.notify();
        let selector = section
            .as_deref()
            .and_then(presenter::parse_cited_unit_selector);
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn_blocking(move || {
            let res = superviser_docs::read_document(&local_path, selector.as_deref(), 20_000)
                .map(|r| {
                    r.units
                        .into_iter()
                        .map(|u| {
                            if let Some(notes) = u.notes.filter(|n| !n.trim().is_empty()) {
                                format!("{}\n\n[Notes]\n{}", u.text, notes)
                            } else {
                                u.text
                            }
                        })
                        .collect::<Vec<_>>()
                        .join("\n\n---\n\n")
                })
                .map_err(|e| format!("{e:#}"));
            let _ = tx.send(res);
        });
        cx.spawn(async move |this, cx| {
            let Ok(res) = rx.await else {
                return;
            };
            let _ = this.update(cx, |this, cx| {
                if this.citation_full_gen != req_gen || this.chat_gen != origin_chat_gen {
                    return;
                }
                this.loading_citation_full = None;
                match res {
                    Ok(full_text) if !full_text.trim().is_empty() => {
                        this.expanded_citation_full = Some((msg_idx, ref_id, full_text));
                    }
                    Ok(_) => {
                        this.expanded_citation_full = Some((
                            msg_idx,
                            ref_id,
                            "(No extractable text found on this page.)".to_string(),
                        ));
                    }
                    Err(e) => {
                        this.expanded_citation_full =
                            Some((msg_idx, ref_id, format!("Could not load page: {e}")));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn render_offline_sources_card(
        &self,
        block_id: usize,
        turn: superviser_backend::TurnCitations,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let is_dark = cx.theme().mode == ThemeMode::Dark;
        let p = palette(is_dark);
        let msg_idx = turn.msg_index;
        let explicit = turn.has_explicit_citations();
        let primary: Vec<superviser_backend::KnowledgeCitation> = if explicit {
            turn.cited_sources().into_iter().cloned().collect()
        } else {
            turn.sources.clone()
        };
        let extra: Vec<superviser_backend::KnowledgeCitation> = if explicit {
            turn.uncited_sources().into_iter().cloned().collect()
        } else {
            Vec::new()
        };
        let extra_expanded = self.expanded_consulted_msgs.contains(&msg_idx);
        let selected_citation = self
            .expanded_citation
            .filter(|(m, _)| *m == msg_idx)
            .and_then(|(_, rid)| turn.sources.iter().find(|s| s.ref_id == rid))
            .cloned();

        let has_local_docs = turn.sources.iter().any(|s| s.local_file.is_some());
        let render_chip = |cite: superviser_backend::KnowledgeCitation,
                           is_extra: bool,
                           chip_id: usize,
                           cx: &mut Context<Self>| {
            let is_open = self.expanded_citation == Some((msg_idx, cite.ref_id));
            let ref_id = cite.ref_id;
            let is_doc = cite.local_file.is_some();
            let mut label = format!("[{}] {}", cite.ref_id, cite.article_title);
            if !is_doc
                && let Some(sec) = &cite.section
            {
                label.push_str(&format!(" § {sec}"));
            }
            let mut source_tag = cite.library_title.clone();
            if let Some(date) = &cite.release_date {
                source_tag.push_str(&format!(" · {date}"));
            }
            let book_open = cite.book.clone();
            let path_open = cite.path.clone();
            let sec_open = cite.section.clone();
            let local_open = cite.local_file.clone();
            let pill_prefix = if is_extra {
                "kcite-pill-extra"
            } else {
                "kcite-pill-primary"
            };
            let open_prefix = if is_extra {
                "kcite-open-extra"
            } else {
                "kcite-open-primary"
            };

            h_flex()
                .px_2()
                .py(px(2.0))
                .gap_1p5()
                .items_center()
                .rounded(crate::design::radius::SM)
                .bg(if is_open { p.selected } else { p.panel })
                .border_1()
                .border_color(if is_open {
                    p.accent.opacity(0.6)
                } else {
                    p.line.opacity(0.75)
                })
                .child(
                    Button::new((pill_prefix, chip_id))
                        .ghost()
                        .xsmall()
                        .label(if is_doc {
                            label
                        } else {
                            format!("{label} ({source_tag})")
                        })
                        .tooltip("Click to preview quoted page/article excerpt")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if this.expanded_citation == Some((msg_idx, ref_id)) {
                                this.expanded_citation = None;
                            } else {
                                this.expanded_citation = Some((msg_idx, ref_id));
                            }
                            this.expanded_citation_full = None;
                            this.loading_citation_full = None;
                            this.citation_full_gen = this.citation_full_gen.wrapping_add(1);
                            cx.notify();
                        })),
                )
                .child(
                    Button::new((open_prefix, chip_id))
                        .ghost()
                        .xsmall()
                        .label("Open ↗")
                        .tooltip(if is_doc {
                            "Open local document in default viewer"
                        } else {
                            "Open full offline article in default browser"
                        })
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.open_knowledge_citation(
                                book_open.clone(),
                                path_open.clone(),
                                sec_open.clone(),
                                local_open.clone(),
                                cx,
                            );
                        })),
                )
        };

        v_flex()
            .w_full()
            .p_2p5()
            .gap_1p5()
            .rounded(crate::design::radius::MD)
            .bg(p.surface_subtle)
            .border_1()
            .border_color(p.line.opacity(0.75))
            .child(
                h_flex()
                    .justify_between()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .text_xs()
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .text_color(p.accent)
                            .child(if has_local_docs {
                                if explicit {
                                    "Document & reference sources"
                                } else {
                                    "Consulted documents & pages"
                                }
                            } else if explicit {
                                "Offline sources"
                            } else {
                                "Consulted offline pages"
                            }),
                    )
                    .when(!extra.is_empty(), |row| {
                        let count = extra.len();
                        let arrow = if extra_expanded { "▾" } else { "▸" };
                        row.child(
                            Button::new(("kcite-extra-toggle", block_id))
                                .ghost()
                                .xsmall()
                                .label(format!("Also consulted ({count}) {arrow}"))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if !this.expanded_consulted_msgs.remove(&msg_idx) {
                                        this.expanded_consulted_msgs.insert(msg_idx);
                                    }
                                    cx.notify();
                                })),
                        )
                    }),
            )
            .when(!explicit, |col| {
                col.child(div().text_xs().text_color(p.muted).child(
                    "The agent visited these pages to find your answer, but the answer may draw from only some of them or from the model's own knowledge.",
                ))
            })
            .child(
                h_flex()
                    .flex_wrap()
                    .gap_1p5()
                    .items_center()
                    .children(primary.into_iter().enumerate().map(|(i, cite)| {
                        let chip_id = block_id.saturating_mul(1024).saturating_add(i);
                        render_chip(cite, false, chip_id, cx)
                    })),
            )
            .when(extra_expanded && !extra.is_empty(), |col| {
                col.child(
                    v_flex()
                        .pt_1()
                        .gap_1()
                        .border_t_1()
                        .border_color(p.line)
                        .child(div().text_xs().text_color(p.muted).child(
                            "Visited during research (not explicitly cited inline):",
                        ))
                        .child(
                            h_flex()
                                .flex_wrap()
                                .gap_1p5()
                                .items_center()
                                .children(extra.into_iter().enumerate().map(|(i, cite)| {
                                    let chip_id =
                                        block_id.saturating_mul(1024).saturating_add(i);
                                    render_chip(cite, true, chip_id, cx)
                                })),
                        ),
                )
            })
            .when_some(selected_citation, |col, cite| {
                let book_btn = cite.book.clone();
                let path_btn = cite.path.clone();
                let sec_btn = cite.section.clone();
                let sec_full = cite.section.clone();
                let local_btn = cite.local_file.clone();
                let local_full = cite.local_file.clone();
                let cite_ref_id = cite.ref_id;
                let is_doc = local_btn.is_some();
                let full_page_text = self
                    .expanded_citation_full
                    .as_ref()
                    .filter(|(m, r, _)| *m == msg_idx && *r == cite_ref_id)
                    .map(|(_, _, t)| t.clone());
                let showing_full = full_page_text.is_some();
                let mut meta = cite.library_title.clone();
                if let Some(d) = &cite.release_date {
                    meta.push_str(&format!(" · {d}"));
                }
                if let Some(sec) = &cite.section {
                    meta.push_str(&format!(" · {sec}"));
                }
                col.child(
                    v_flex()
                        .mt_1()
                        .p_2p5()
                        .gap_1p5()
                        .rounded(px(6.0))
                        .bg(p.bg)
                        .border_1()
                        .border_color(p.line)
                        .child(
                            h_flex()
                                .justify_between()
                                .items_center()
                                .gap_2()
                                .child(
                                    v_flex()
                                        .flex_1()
                                        .min_w_0()
                                        .child(
                                            div()
                                                .text_xs()
                                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                .truncate()
                                                .child(format!(
                                                    "[{}] {}",
                                                    cite.ref_id, cite.article_title
                                                )),
                                        )
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(p.muted)
                                                .truncate()
                                                .child(meta),
                                        ),
                                )
                                .child(
                                    h_flex()
                                        .gap_1()
                                        .items_center()
                                        .flex_shrink_0()
                                        .when_some(local_full, |row, lp| {
                                            let loading_full = self.loading_citation_full
                                                == Some((msg_idx, cite_ref_id));
                                            row.child(
                                                Button::new(("kcite-card-full", block_id))
                                                    .ghost()
                                                    .xsmall()
                                                    .disabled(loading_full)
                                                    .label(if loading_full {
                                                        "Loading…"
                                                    } else if showing_full {
                                                        "Show excerpt"
                                                    } else {
                                                        "Full page"
                                                    })
                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                        this.toggle_full_citation_page(
                                                            msg_idx,
                                                            cite_ref_id,
                                                            lp.clone(),
                                                            sec_full.clone(),
                                                            cx,
                                                        );
                                                    })),
                                            )
                                        })
                                        .child(
                                            Button::new(("kcite-card-open", block_id))
                                                .primary()
                                                .xsmall()
                                                .label(if is_doc {
                                                    "Open document ↗"
                                                } else {
                                                    "Open full article ↗"
                                                })
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.open_knowledge_citation(
                                                        book_btn.clone(),
                                                        path_btn.clone(),
                                                        sec_btn.clone(),
                                                        local_btn.clone(),
                                                        cx,
                                                    );
                                                })),
                                        )
                                        .child(
                                            Button::new(("kcite-card-close", block_id))
                                                .ghost()
                                                .xsmall()
                                                .icon(IconName::Close)
                                                .tooltip("Close citation preview (Esc)")
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.expanded_citation = None;
                                                    this.expanded_citation_full = None;
                                                    this.loading_citation_full = None;
                                                    cx.notify();
                                                })),
                                        ),
                                ),
                        )
                        .when_some(full_page_text, |card, full| {
                            card.child(
                                div()
                                    .id(("kcite-full-scroll", block_id))
                                    .max_h(px(260.0))
                                    .overflow_y_scrollbar()
                                    .p_2()
                                    .rounded(px(4.0))
                                    .bg(p.surface_subtle)
                                    .text_xs()
                                    .line_height(px(17.0))
                                    .text_color(p.text)
                                    .child(full),
                            )
                        })
                        .when(!showing_full && !cite.excerpt.is_empty(), |card| {
                            card.child(
                                div()
                                    .text_xs()
                                    .text_color(p.text)
                                    .child(cite.excerpt.clone()),
                            )
                        }),
                )
            })
    }
}

/// Returns `true` when a fenced Markdown code block language tag denotes a shell command snippet.
fn is_shell_fence_lang(lang: Option<&str>) -> bool {
    matches!(
        lang.map(|s| s.trim().to_ascii_lowercase()).as_deref(),
        Some("sh" | "bash" | "zsh" | "shell" | "console" | "shellsession" | "fish")
    )
}

/// Returns `true` when `s` ends with an unescaped line-continuation backslash (an odd count of
/// trailing `\` characters).
fn has_line_continuation(s: &str) -> bool {
    let trailing_backslashes = s.bytes().rev().take_while(|&b| b == b'\\').count();
    trailing_backslashes % 2 == 1
}

/// Extracts runnable shell command lines from a fenced shell code block:
/// joins trailing `\` continuations, ignores blank lines and `#` comments, and strips common
/// interactive prompt prefixes (`$ `, `% `, `❯ `).
fn extract_shell_commands(code: &str) -> Vec<String> {
    let mut joined_lines: Vec<String> = Vec::new();
    let mut current = String::new();
    for raw_line in code.lines() {
        let trimmed_end = raw_line.trim_end();
        let trimmed = trimmed_end.trim_start();
        // Skip standalone `#` comment lines before continuation joining so a comment ending in `\`
        // never swallows the following command line.
        if current.is_empty() && trimmed.starts_with('#') {
            continue;
        }
        if has_line_continuation(trimmed_end) {
            let without_slash = &trimmed_end[..trimmed_end.len() - 1];
            if !current.is_empty() {
                current.push(' ');
            }
            current.push_str(without_slash.trim());
        } else if !current.is_empty() {
            current.push(' ');
            current.push_str(trimmed_end.trim());
            joined_lines.push(std::mem::take(&mut current));
        } else {
            joined_lines.push(trimmed_end.to_string());
        }
    }
    if !current.is_empty() {
        joined_lines.push(current);
    }

    let mut commands = Vec::new();
    for line in joined_lines {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let cleaned = trimmed
            .strip_prefix("$ ")
            .or_else(|| trimmed.strip_prefix("% "))
            .or_else(|| trimmed.strip_prefix("❯ "))
            .unwrap_or(trimmed)
            .trim();
        if !cleaned.is_empty() && !cleaned.starts_with('#') {
            commands.push(cleaned.to_string());
        }
    }
    commands
}

/// Deterministic FNV-1a seed for a segmented assistant block `(block_id, seg_ix)`.
fn visual_segment_seed(block_id: usize, seg_ix: usize) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for byte in (block_id as u64).to_le_bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash ^= 0xa5;
    hash = hash.wrapping_mul(0x100000001b3);
    for byte in (seg_ix as u64).to_le_bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

/// Deterministic FNV-1a key identifying a fenced code block inside a message for copy feedback
/// and unique GPUI element IDs (including per-message `ordinal` and optional visual segment index
/// so identical code blocks never collide across messages or segments).
fn code_block_copy_key(
    block_id: usize,
    seg_ix: Option<usize>,
    ordinal: usize,
    lang: Option<&str>,
    code: &str,
) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for byte in (block_id as u64).to_le_bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    match seg_ix {
        Some(seg) => {
            hash ^= 0x01;
            hash = hash.wrapping_mul(0x100000001b3);
            for byte in (seg as u64).to_le_bytes() {
                hash ^= u64::from(byte);
                hash = hash.wrapping_mul(0x100000001b3);
            }
        }
        None => {
            hash ^= 0x00;
            hash = hash.wrapping_mul(0x100000001b3);
        }
    }
    for byte in (ordinal as u64).to_le_bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    if let Some(l) = lang {
        for byte in l.as_bytes() {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x100000001b3);
        }
    }
    hash ^= 0xff;
    hash = hash.wrapping_mul(0x100000001b3);
    for byte in code.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

/// Builds the top-right action strip rendered inside every fenced Markdown code block:
/// language badge, optional interactive **Explain** popover for shell snippets, and **Copy** button.
fn make_code_block_actions(
    block_id: usize,
    seg_ix: Option<usize>,
    chat_entity: Entity<ChatWindow>,
    p: crate::theme::Palette,
    loaded_model_name: Option<String>,
) -> impl Fn(&gpui_kit::base::text::CodeBlock, &mut Window, &mut App) -> gpui_kit::AnyElement
       + Send
       + Sync
       + 'static {
    move |code_block, _window, cx| {
        // Use the code block's byte offset in the Markdown source rather than a mutable counter:
        // `TextViewState` re-invokes this closure on independent re-renders (e.g. when opening the
        // Explain popover), so a mutating counter would change the Popover ElementId and close it.
        let ordinal = code_block.span.map(|s| s.start).unwrap_or(0);
        let lang_owned = code_block
            .lang()
            .map(|l| l.trim().to_string())
            .filter(|l| !l.is_empty());
        let code_str = code_block.code().to_string();
        let copy_key = code_block_copy_key(
            block_id,
            seg_ix,
            ordinal,
            lang_owned.as_deref(),
            &code_str,
        );
        let copied = chat_entity.read(cx).copied_code_key == Some(copy_key);

        let shell_cmds = if is_shell_fence_lang(lang_owned.as_deref()) {
            extract_shell_commands(&code_str)
        } else {
            Vec::new()
        };
        let has_shell_cmds = !shell_cmds.is_empty();

        let entity_for_copy = chat_entity.clone();
        let code_for_copy = code_str.clone();
        let copy_tip: SharedString = if copied {
            "Copied code block".into()
        } else {
            "Copy code block".into()
        };

        let mut bar = h_flex().gap_1().items_center().px_1().py(px(1.0));

        if let Some(lang) = lang_owned {
            bar = bar.child(
                div()
                    .px_1()
                    .text_size(px(11.0))
                    .text_color(p.muted)
                    .child(lang),
            );
        }

        if has_shell_cmds {
            let entity_for_pop = chat_entity.clone();
            let model_label = loaded_model_name.clone();
            let full_snippet = shell_cmds.join("\n");
            let cache_key = format!("codeblock:{copy_key}");

            bar = bar.child(
                Popover::new(("explain-code-pop", copy_key))
                    .anchor(Anchor::BottomRight)
                    .arrow(true)
                    .trigger(
                        Button::new(("explain-code-btn", copy_key))
                            .ghost()
                            .xsmall()
                            .label("Explain")
                            .tooltip("Break down each command, subcommand, flag, and operator"),
                    )
                    .content(move |_, _, cx| {
                        let model_state = entity_for_pop
                            .read(cx)
                            .model_explanations
                            .get(&cache_key)
                            .cloned();

                        let parsed_lines: Vec<Vec<explain::ExplainedToken>> = shell_cmds
                            .iter()
                            .take(8)
                            .map(|line| explain::parse_command(line))
                            .collect();
                        let total_explained: usize = parsed_lines
                            .iter()
                            .flat_map(|toks| toks.iter())
                            .filter(|t| t.explanation.is_some())
                            .count();
                        let omitted = shell_cmds.len().saturating_sub(8);

                        let entity_for_ask = entity_for_pop.clone();
                        let cache_key_ask = cache_key.clone();
                        let full_cmd_ask = full_snippet.clone();
                        let ask_label = match &model_label {
                            Some(m) => format!("Ask {m} to explain"),
                            None => "Ask local model to explain".to_string(),
                        };

                        v_flex()
                            .w(px(440.0))
                            .max_h(px(380.0))
                            .overflow_y_scrollbar()
                            .gap_2()
                            .child(
                                h_flex()
                                    .justify_between()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                            .text_color(p.text)
                                            .child("Shell command breakdown"),
                                    )
                                    .child(Tag::secondary().small().child(format!(
                                        "{total_explained} {} explained",
                                        if total_explained == 1 { "token" } else { "tokens" }
                                    ))),
                            )
                            .children(parsed_lines.into_iter().map(|tokens| {
                                let pills = h_flex()
                                    .flex_wrap()
                                    .gap_1()
                                    .p_1p5()
                                    .rounded(px(6.0))
                                    .bg(p.bg)
                                    .border_1()
                                    .border_color(p.line)
                                    .children(tokens.iter().map(|tok| {
                                        let (bg, col) = match tok.kind {
                                            TokenKind::Command => (p.accent.opacity(0.16), p.accent),
                                            TokenKind::Subcommand => (p.good.opacity(0.16), p.good),
                                            TokenKind::Flag => {
                                                if tok
                                                    .explanation
                                                    .as_ref()
                                                    .and_then(|e| e.note.as_ref())
                                                    .is_some()
                                                {
                                                    (p.warn.opacity(0.18), p.warn)
                                                } else {
                                                    (p.chip, p.text)
                                                }
                                            }
                                            TokenKind::Operator => (p.warn.opacity(0.14), p.warn),
                                            TokenKind::Arg => (p.panel, p.muted),
                                        };
                                        div()
                                            .px_1p5()
                                            .py(px(1.5))
                                            .rounded(px(4.0))
                                            .bg(bg)
                                            .font_family(crate::design::font::MONO)
                                            .text_size(px(11.0))
                                            .font_weight(if tok.kind == TokenKind::Arg {
                                                gpui_kit::FontWeight::NORMAL
                                            } else {
                                                gpui_kit::FontWeight::SEMIBOLD
                                            })
                                            .text_color(col)
                                            .child(tok.text.clone())
                                    }));

                                let cards: Vec<_> = tokens
                                    .into_iter()
                                    .filter_map(|tok| {
                                        let exp = tok.explanation?;
                                        Some(
                                            v_flex()
                                                .px_2()
                                                .py_1p5()
                                                .gap_0p5()
                                                .rounded(px(6.0))
                                                .bg(p.bg)
                                                .border_1()
                                                .border_color(p.line)
                                                .child(
                                                    h_flex()
                                                        .gap_1p5()
                                                        .items_center()
                                                        .flex_wrap()
                                                        .child(
                                                            div()
                                                                .text_xs()
                                                                .font_weight(
                                                                    gpui_kit::FontWeight::SEMIBOLD,
                                                                )
                                                                .text_color(p.text)
                                                                .child(exp.title),
                                                        )
                                                        .child(
                                                            Tag::secondary()
                                                                .small()
                                                                .child(tok.kind.label()),
                                                        ),
                                                )
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .text_color(p.muted)
                                                        .child(exp.summary),
                                                )
                                                .when(!exp.details.is_empty(), |box_| {
                                                    box_.child(
                                                        v_flex()
                                                            .pl_2()
                                                            .gap_0p5()
                                                            .border_l_2()
                                                            .border_color(p.line)
                                                            .children(exp.details.into_iter().map(
                                                                |d| {
                                                                    div()
                                                                        .text_size(px(11.0))
                                                                        .text_color(p.muted)
                                                                        .child(d)
                                                                },
                                                            )),
                                                    )
                                                })
                                                .when_some(exp.note, |box_, note| {
                                                    box_.child(
                                                        div()
                                                            .text_size(px(11.0))
                                                            .text_color(p.warn)
                                                            .child(format!("Note: {note}")),
                                                    )
                                                }),
                                        )
                                    })
                                    .collect();

                                v_flex().gap_1().child(pills).children(cards)
                            }))
                            .when(omitted > 0, |col| {
                                col.child(
                                    div()
                                        .text_size(px(11.0))
                                        .text_color(p.muted)
                                        .child(format!(
                                            "Showing first 8 commands ({omitted} more in snippet)."
                                        )),
                                )
                            })
                            .child(
                                v_flex()
                                    .pt_1()
                                    .border_t_1()
                                    .border_color(p.line)
                                    .gap_1p5()
                                    .child(match model_state {
                                        Some(ModelExplainState::Loading { model_name }) => div()
                                            .text_xs()
                                            .text_color(p.muted)
                                            .child(format!("Asking {model_name}…"))
                                            .into_any_element(),
                                        Some(ModelExplainState::Ready { model_name, text }) => {
                                            v_flex()
                                                .gap_1()
                                                .child(
                                                    div()
                                                        .text_size(px(10.5))
                                                        .font_weight(
                                                            gpui_kit::FontWeight::SEMIBOLD,
                                                        )
                                                        .text_color(p.muted)
                                                        .child(format!("Explained by {model_name}")),
                                                )
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .text_color(p.text)
                                                        .child(text),
                                                )
                                                .into_any_element()
                                        }
                                        Some(ModelExplainState::Error(err)) => {
                                            let has_loaded = model_label.is_some();
                                            v_flex()
                                                .gap_1p5()
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .text_color(p.bad)
                                                        .child(err),
                                                )
                                                .child(
                                                    Button::new(("explain-code-retry", copy_key))
                                                        .ghost()
                                                        .xsmall()
                                                        .disabled(!has_loaded)
                                                        .label("Try again")
                                                        .on_click(move |_, _, cx| {
                                                            entity_for_ask.update(cx, |this, cx| {
                                                                this.ask_model_explain(
                                                                    cache_key_ask.clone(),
                                                                    full_cmd_ask.clone(),
                                                                    None,
                                                                    cx,
                                                                );
                                                            });
                                                        }),
                                                )
                                                .into_any_element()
                                        }
                                        None => {
                                            let has_loaded = model_label.is_some();
                                            Button::new(("explain-code-ask", copy_key))
                                                .ghost()
                                                .xsmall()
                                                .disabled(!has_loaded)
                                                .label(ask_label)
                                                .on_click(move |_, _, cx| {
                                                    entity_for_ask.update(cx, |this, cx| {
                                                        this.ask_model_explain(
                                                            cache_key_ask.clone(),
                                                            full_cmd_ask.clone(),
                                                            None,
                                                            cx,
                                                        );
                                                    });
                                                })
                                                .into_any_element()
                                        }
                                    }),
                            )
                    }),
            );
        }

        bar = bar.child(
            Button::new(("copy-code-btn", copy_key))
                .ghost()
                .xsmall()
                .icon(if copied {
                    IconName::Check
                } else {
                    IconName::Copy
                })
                .label(if copied { "Copied" } else { "Copy" })
                .tooltip(copy_tip)
                .on_click(move |_, _, cx| {
                    cx.write_to_clipboard(ClipboardItem::new_string(code_for_copy.clone()));
                    entity_for_copy.update(cx, |this, cx| {
                        this.copied_code_key = Some(copy_key);
                        cx.notify();
                        cx.spawn(async move |this, cx| {
                            cx.background_executor()
                                .timer(Duration::from_secs(2))
                                .await;
                            let _ = this.update(cx, |this, cx| {
                                if this.copied_code_key == Some(copy_key) {
                                    this.copied_code_key = None;
                                    cx.notify();
                                }
                            });
                        })
                        .detach();
                    });
                }),
        );

        bar.into_any_element()
    }
}

#[cfg(test)]
mod code_block_tests {
    use super::*;

    #[test]
    fn recognizes_shell_fence_languages_case_insensitively() {
        for lang in ["bash", "SH", "zsh", " shell ", "console", "shellsession", "fish"] {
            assert!(is_shell_fence_lang(Some(lang)), "expected shell lang for {lang}");
        }
        for lang in ["rust", "python", "json", "toml", ""] {
            assert!(!is_shell_fence_lang(Some(lang)), "unexpected shell lang for {lang}");
        }
        assert!(!is_shell_fence_lang(None));
    }

    #[test]
    fn extracts_shell_commands_stripping_prompts_comments_and_continuations() {
        let snippet = r#"
# Build and test \
$ cargo test --workspace \
    --all-targets

echo foo \\
% git status -sb
"#;
        let cmds = extract_shell_commands(snippet);
        assert_eq!(
            cmds,
            vec![
                "cargo test --workspace --all-targets".to_string(),
                r#"echo foo \\"#.to_string(),
                "git status -sb".to_string(),
            ]
        );
    }

    #[test]
    fn code_block_copy_key_distinguishes_blocks_and_languages() {
        let k1 = code_block_copy_key(1, None, 0, Some("bash"), "ls -la");
        let k1_seg = code_block_copy_key(1, Some(0), 0, Some("bash"), "ls -la");
        let k1_dup = code_block_copy_key(1, None, 1, Some("bash"), "ls -la");
        let k2 = code_block_copy_key(2, None, 0, Some("bash"), "ls -la");
        let k3 = code_block_copy_key(1, None, 0, Some("rust"), "ls -la");
        assert_ne!(k1, k1_seg);
        assert_ne!(k1, k1_dup);
        assert_ne!(k1, k2);
        assert_ne!(k1, k3);
    }

    #[test]
    fn compute_turn_edit_summaries_tracks_files_lines_and_latest_turn() {
        let make_edit = |id: usize, subject: &str, status: &str, adds: usize, dels: usize| {
            let mut diff = Vec::new();
            for _ in 0..adds {
                diff.push(DiffLine {
                    kind: DiffKind::Add,
                    text: "a".into(),
                });
            }
            for _ in 0..dels {
                diff.push(DiffLine {
                    kind: DiffKind::Del,
                    text: "d".into(),
                });
            }
            ChatBlock::ToolCall(Box::new(ToolCallBlock {
                id,
                call_id: format!("c{id}"),
                kind: "edit".into(),
                verb: "Edit".into(),
                subject: subject.into(),
                status: status.into(),
                open: false,
                diff,
                output: None,
                approval: None,
                raw: Value::Null,
            }))
        };
        let blocks = vec![
            ChatBlock::User {
                key: None,
                text: "Turn 1".into(),
                images: Vec::new(),
                msg_index: Some(0),
                steered: false,
            },
            make_edit(1, "src/a.rs", "", 3, 1),
            make_edit(2, "src/a.rs", "failed", 99, 99),
            make_edit(3, "src/b.rs", "", 2, 0),
            ChatBlock::Assistant {
                id: 10,
                key: "m1".into(),
                raw_text: "done 1".into(),
                text: "done 1".into(),
                guard_notes: Vec::new(),
                msg_index: Some(1),
            },
            ChatBlock::User {
                key: None,
                text: "Turn 2".into(),
                images: Vec::new(),
                msg_index: Some(2),
                steered: false,
            },
            make_edit(4, "src/c.rs", "", 4, 2),
            ChatBlock::Assistant {
                id: 20,
                key: "m2".into(),
                raw_text: "done 2".into(),
                text: "done 2".into(),
                guard_notes: Vec::new(),
                msg_index: Some(3),
            },
            ChatBlock::User {
                key: None,
                text: "Turn 3 (read-only)".into(),
                images: Vec::new(),
                msg_index: Some(4),
                steered: false,
            },
            ChatBlock::Assistant {
                id: 30,
                key: "m3".into(),
                raw_text: "read only".into(),
                text: "read only".into(),
                guard_notes: Vec::new(),
                msg_index: Some(5),
            },
        ];

        let summaries = ChatWindow::compute_turn_edit_summaries(&blocks);
        assert_eq!(summaries.get(&10), Some(&(2, 5, 1, false)));
        assert_eq!(summaries.get(&20), Some(&(1, 4, 2, true)));
        assert_eq!(summaries.get(&30), None);
    }

    #[test]
    fn compute_failed_turn_edit_summaries_captures_stopped_and_errored_partial_edits() {
        let make_edit = |id: usize, subject: &str, adds: usize, dels: usize| {
            let mut diff = Vec::new();
            for _ in 0..adds {
                diff.push(DiffLine {
                    kind: DiffKind::Add,
                    text: "+line".into(),
                });
            }
            for _ in 0..dels {
                diff.push(DiffLine {
                    kind: DiffKind::Del,
                    text: "-line".into(),
                });
            }
            ChatBlock::ToolCall(Box::new(ToolCallBlock {
                id,
                call_id: format!("c{id}"),
                kind: "edit".into(),
                verb: "Edit".into(),
                subject: subject.into(),
                status: String::new(),
                open: false,
                diff,
                output: None,
                approval: None,
                raw: Value::Null,
            }))
        };
        let blocks = vec![
            ChatBlock::User {
                key: None,
                text: "Turn 1 (completed)".into(),
                images: Vec::new(),
                msg_index: Some(0),
                steered: false,
            },
            make_edit(1, "src/ok.rs", 2, 1),
            ChatBlock::Assistant {
                id: 10,
                key: "a1".into(),
                raw_text: "All done".into(),
                text: "All done".into(),
                guard_notes: Vec::new(),
                msg_index: Some(1),
            },
            ChatBlock::StatusNote {
                text: "Stopped.".into(),
                is_error: false,
            },
            ChatBlock::User {
                key: None,
                text: "Turn 2 (failed mid-edit)".into(),
                images: Vec::new(),
                msg_index: Some(2),
                steered: false,
            },
            make_edit(2, "src/partial.rs", 5, 2),
            ChatBlock::StatusNote {
                text: "Connection dropped".into(),
                is_error: true,
            },
        ];

        let failed = ChatWindow::compute_failed_turn_edit_summaries(&blocks);
        // StatusNote at idx 3 followed a completed assistant reply -> not a failed-turn edit.
        assert_eq!(failed.get(&3), None);
        // StatusNote at idx 6 followed an edit with no assistant reply -> captured with latest=true.
        assert_eq!(failed.get(&6), Some(&(1, 5, 2, true, Some(2))));
    }
}
