//! Model/reasoning pickers, context window breakdown & popovers, and scroll helpers.

use super::*;

impl ChatWindow {
    pub(super) fn select_model(&mut self, model_id: String, cx: &mut Context<Self>) {
        if model_id.is_empty() {
            return;
        }
        self.selected_model = Some(model_id.clone());
        if let (Some(pid), Some(sid)) = (&self.selected_project, &self.active_session) {
            let _ = self.backend.app.set_chat_model(pid, sid, Some(model_id));
        }
        cx.notify();
    }

    pub(super) fn set_reasoning_level(&mut self, level: ReasoningLevel, cx: &mut Context<Self>) {
        if let Some(model_id) = self.selected_model.clone() {
            if let Err(e) = self.backend.app.set_model_reasoning(&model_id, level) {
                tracing::warn!("saving reasoning level for {model_id}: {e:#}");
            }
            cx.notify();
        }
    }

    pub(super) fn default_model(backend: &Backend) -> Option<String> {
        let fit_ids: Vec<String> = backend
            .app
            .installed()
            .into_iter()
            .filter(|m| backend.app.fit(&m.model).is_some())
            .map(|m| m.id)
            .collect();
        if let Some(running) = backend
            .app
            .models()
            .into_iter()
            .find(|m| !matches!(m.state, LoadState::Failed { .. }) && fit_ids.contains(&m.id))
        {
            return Some(running.id);
        }
        if let Some(last) = backend.app.settings.lock().unwrap().last_model.clone()
            && fit_ids.contains(&last)
        {
            return Some(last);
        }
        fit_ids.into_iter().next()
    }

    pub(super) fn sync_selected_model(&mut self) {
        let valid_models: Vec<String> = self
            .backend
            .app
            .installed()
            .into_iter()
            .filter(|m| self.backend.app.fit(&m.model).is_some())
            .map(|m| m.id)
            .collect();
        if self
            .selected_model
            .as_ref()
            .is_none_or(|id| !valid_models.contains(id))
        {
            self.selected_model = Self::default_model(&self.backend);
        }
    }

    pub(super) fn selected_context_window(&self) -> Option<u64> {
        if let Some((_, size)) = self.usage.filter(|(_, size)| *size > 0) {
            return Some(size);
        }
        self.selected_model.as_deref().and_then(|mid| {
            self.backend.app.loaded(mid).map(|(_, ctx)| ctx).or_else(|| {
                self.backend
                    .app
                    .find_installed(mid)
                    .and_then(|m| self.backend.app.fit(&m.model).map(|f| f.context))
            })
        })
    }

    pub(super) fn context_breakdown(&self) -> Option<ContextBreakdown> {
        let size = self.selected_context_window()?;
        if size == 0 {
            return None;
        }
        let mut input_tokens = 0u64;
        let mut output_tokens = 0u64;
        let mut thinking_tokens = 0u64;

        // Only count blocks from the latest compaction checkpoint onward so the breakdown
        // reflects what is currently inside the model's context window.
        let start = self
            .blocks
            .iter()
            .rposition(|b| matches!(b, ChatBlock::Compaction { .. }))
            .unwrap_or(0);

        for block in &self.blocks[start..] {
            match block {
                ChatBlock::Compaction { summary, .. } => {
                    input_tokens += est_str_tokens(summary);
                }
                ChatBlock::User { text, images, .. } => {
                    input_tokens += est_str_tokens(text) + (images.len() as u64) * 1_024;
                }
                ChatBlock::Thinking { text, .. } => {
                    thinking_tokens += est_str_tokens(text);
                }
                ChatBlock::Assistant { raw_text, .. } => {
                    output_tokens += est_str_tokens(raw_text);
                }
                ChatBlock::ToolCall(tc) => {
                    let args_str = tc.raw["rawInput"].to_string();
                    if args_str != "null" && args_str != "{}" {
                        output_tokens += est_str_tokens(&args_str);
                    }
                    if let Some(out) = &tc.output {
                        input_tokens += est_str_tokens(out);
                    }
                }
                ChatBlock::StatusNote { .. } => {}
            }
        }

        let used = match self.usage {
            Some((reported_used, _)) => {
                // Account for system prompt, tool schemas, and server tokenization overhead
                // under Input so the breakdown aligns with the real reported context fill.
                let active_est = input_tokens.saturating_add(output_tokens);
                if reported_used > active_est {
                    input_tokens += reported_used - active_est;
                }
                reported_used
            }
            None => input_tokens.saturating_add(output_tokens),
        };

        Some(ContextBreakdown {
            used,
            size,
            input_tokens,
            output_tokens,
            thinking_tokens,
        })
    }

    pub(super) fn render_context_popover(
        &self,
        bd: &ContextBreakdown,
        selected_is_running: bool,
        p: crate::theme::Palette,
        is_dark: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let ratio = (bd.used as f64 / bd.size as f64).clamp(0.0, 1.0);
        let pct = ratio * 100.0;
        let ring_color = context_ring_color(ratio, is_dark);
        let remaining = bd.size.saturating_sub(bd.used);
        let tooltip: SharedString = format!(
            "Context: {} / {} tokens ({:.0}%) — click for breakdown",
            format_tokens(bd.used),
            format_tokens(bd.size),
            pct
        )
        .into();

        let input_color: Hsla = rgb(if is_dark { 0x60a5fa } else { 0x2563eb }).into();
        let output_color: Hsla = rgb(if is_dark { 0x4ade80 } else { 0x16a34a }).into();
        let thinking_color: Hsla = rgb(if is_dark { 0xc084fc } else { 0x9333ea }).into();

        let all_slices = [
            ContextSlice {
                label: "Input",
                detail: "prompts, files & tool outputs",
                tokens: bd.input_tokens,
                color: input_color,
            },
            ContextSlice {
                label: "Output",
                detail: "replies & tool calls",
                tokens: bd.output_tokens,
                color: output_color,
            },
            ContextSlice {
                label: "Thinking",
                detail: "model reasoning steps",
                tokens: bd.thinking_tokens,
                color: thinking_color,
            },
        ];
        let chart_slices: Vec<ContextSlice> = all_slices
            .iter()
            .filter(|s| s.tokens > 0)
            .cloned()
            .collect();
        let slice_total: u64 = all_slices.iter().map(|s| s.tokens).sum();

        let used_fmt = format_tokens(bd.used);
        let size_fmt = format_tokens(bd.size);
        let left_fmt = format_tokens(remaining);
        let can_compact = self.engine == ChatEngine::Builtin
            && self.active_session.is_some()
            && selected_is_running
            && !self.busy
            && !self.compacting
            && !self.blocks.is_empty();
        let compacting = self.compacting;
        let view = cx.entity().downgrade();
        let view_for_open = view.clone();

        Popover::new("header-context-popover")
            .anchor(Anchor::TopRight)
            .arrow(true)
            .open(self.show_context_popover)
            .on_open_change(move |open, _window, cx| {
                let open = *open;
                if let Some(view) = view_for_open.upgrade() {
                    view.update(cx, |this, cx| {
                        this.show_context_popover = open;
                        if open {
                            this.show_model_popover = false;
                        }
                        cx.notify();
                    });
                }
            })
            .trigger(ContextRingTrigger {
                pct,
                ring_color,
                track_color: ring_color.opacity(0.22),
                text_color: p.text,
                hover_bg: p.chip,
                tooltip,
                selected: self.show_context_popover,
            })
            .content(move |state, _window, cx| {
                let pop_state = cx.entity().downgrade();
                let view_for_compact = view.clone();
                let _ = state;
                v_flex()
                    .w(px(340.0))
                    .gap_3()
                    .child(
                        v_flex()
                            .gap_1p5()
                            .child(
                                h_flex()
                                    .justify_between()
                                    .items_center()
                                    .child(
                                        div()
                                            .text_sm()
                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                            .child("Context Window"),
                                    )
                                    .child(
                                        div()
                                            .px_1p5()
                                            .py(px(1.0))
                                            .rounded(px(4.0))
                                            .bg(ring_color.opacity(0.18))
                                            .text_xs()
                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                            .text_color(ring_color)
                                            .child(format!("{pct:.0}% used")),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .justify_between()
                                    .items_baseline()
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_weight(gpui_kit::FontWeight::MEDIUM)
                                            .text_color(p.text)
                                            .child(format!("{used_fmt} / {size_fmt} tokens")),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(p.muted)
                                            .child(format!("{left_fmt} remaining")),
                                    ),
                            )
                            .child(
                                div()
                                    .w_full()
                                    .h(px(6.0))
                                    .rounded_full()
                                    .bg(p.chip)
                                    .overflow_hidden()
                                    .child(
                                        div()
                                            .h_full()
                                            .w(gpui_kit::relative(ratio as f32))
                                            .bg(ring_color),
                                    ),
                            ),
                    )
                    .child(if chart_slices.is_empty() {
                        div()
                            .px_2()
                            .py_2()
                            .rounded(px(6.0))
                            .bg(p.chip)
                            .text_xs()
                            .text_color(p.muted)
                            .child("Send a message to see how input, output, and thinking tokens split up.")
                            .into_any_element()
                    } else {
                        h_flex()
                            .items_center()
                            .gap_3()
                            .child(
                                div().size(px(108.0)).flex_shrink_0().child(
                                    PieChart::new(chart_slices.clone())
                                        .id("context-breakdown-pie")
                                        .inner_radius_ratio(0.52)
                                        .outer_radius(46.0)
                                        .pad_angle(0.03)
                                        .appear(false)
                                        .value(|s: &ContextSlice| s.tokens as f32)
                                        .color(|s: &ContextSlice| s.color)
                                        .tooltip_name(|s: &ContextSlice| s.label.into())
                                        .tooltip_value(|s: &ContextSlice, _, share| {
                                            format!("{} ({share:.0}%)", format_tokens(s.tokens))
                                                .into()
                                        }),
                                ),
                            )
                            .child(v_flex().flex_1().min_w_0().gap_2().children(
                                all_slices.iter().map(|s| {
                                    let share = if slice_total > 0 {
                                        (s.tokens as f64 / slice_total as f64) * 100.0
                                    } else {
                                        0.0
                                    };
                                    v_flex()
                                        .gap(px(1.0))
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
                                                                .size(px(8.0))
                                                                .rounded_full()
                                                                .bg(s.color),
                                                        )
                                                        .child(
                                                            div()
                                                                .text_xs()
                                                                .font_weight(
                                                                    gpui_kit::FontWeight::MEDIUM,
                                                                )
                                                                .text_color(p.text)
                                                                .child(s.label),
                                                        ),
                                                )
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .text_color(p.muted)
                                                        .child(format!(
                                                            "{} ({share:.0}%)",
                                                            format_tokens(s.tokens)
                                                        )),
                                                ),
                                        )
                                        .child(
                                            div()
                                                .pl(px(14.0))
                                                .text_size(px(10.0))
                                                .text_color(p.muted.opacity(0.85))
                                                .child(s.detail),
                                        )
                                }),
                            ))
                            .into_any_element()
                    })
                    .when(can_compact, |col| {
                        let view_c = view_for_compact.clone();
                        let pop_c = pop_state.clone();
                        col.child(
                            h_flex()
                                .justify_between()
                                .items_center()
                                .gap_2()
                                .pt_1()
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(p.muted)
                                        .child("Free space by summarizing older turns:"),
                                )
                                .child(
                                    Button::new("ctx-pop-compact")
                                        .small()
                                        .disabled(compacting)
                                        .label(if compacting { "Compacting…" } else { "Compact" })
                                        .on_click(move |_, window, cx| {
                                            if let Some(pop) = pop_c.upgrade() {
                                                pop.update(cx, |s, cx| s.dismiss(window, cx));
                                            }
                                            if let Some(v) = view_c.upgrade() {
                                                v.update(cx, |this, cx| {
                                                    this.show_context_popover = false;
                                                    this.compact_current_chat(window, cx);
                                                });
                                            }
                                        }),
                                ),
                        )
                    })
                    .child(
                        v_flex()
                            .pt_2()
                            .gap_1p5()
                            .border_t_1()
                            .border_color(p.line)
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .text_color(p.text)
                                    .child("What are tokens & the context window?"),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(p.muted)
                                    .child("A token is a small piece of text — roughly ¾ of a word, or a few characters of code. Images and tool outputs also count as tokens."),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(p.muted)
                                    .child("The context window is the model's working memory for this chat. Everything it reads (input) and writes (output & thinking) shares this budget; older turns are compacted when it gets full."),
                            ),
                    )
            })
    }

    pub(super) fn render_model_thinking_popover(
        &self,
        loaded: &[superviser_backend::LoadedModel],
        p: crate::theme::Palette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        struct ModelRow {
            id: String,
            name: String,
            meta: String,
            running: bool,
            loading: bool,
            selected: bool,
        }

        let selected_id = self.selected_model.clone();
        let rows: Vec<ModelRow> = self
            .backend
            .app
            .installed()
            .into_iter()
            .filter_map(|m| {
                let fit = self.backend.app.fit(&m.model)?;
                let state = loaded.iter().find(|l| l.id == m.id).map(|l| &l.state);
                let running = matches!(state, Some(LoadState::Running { .. }));
                let loading = matches!(state, Some(LoadState::Loading { .. }));
                let ctx_k = match state {
                    Some(LoadState::Running { context }) => context / 1024,
                    _ => fit.context / 1024,
                };
                let meta = format!("{} · {}k", m.model.quant.label, ctx_k);
                let selected = selected_id.as_deref() == Some(m.id.as_str());
                Some(ModelRow {
                    id: m.id,
                    name: m.model.name,
                    meta,
                    running,
                    loading,
                    selected,
                })
            })
            .collect();

        let active_row = rows.iter().find(|r| r.selected);
        let trigger_label: SharedString = active_row
            .map(|r| r.name.clone())
            .unwrap_or_else(|| "No models yet".into())
            .into();
        let dot_color = match active_row {
            Some(r) if r.running => p.good,
            Some(r) if r.loading => p.accent,
            _ => p.muted.opacity(0.45),
        };
        let current_reasoning = selected_id
            .as_deref()
            .map(|id| self.backend.app.model_reasoning(id))
            .unwrap_or_default();
        let thinking_suffix: Option<SharedString> = match current_reasoning {
            ReasoningLevel::Default => None,
            ReasoningLevel::Off => Some("· Off".into()),
            ReasoningLevel::Low => Some("· Low".into()),
            ReasoningLevel::Medium => Some("· Med".into()),
            ReasoningLevel::High => Some("· High".into()),
        };
        let active_name_for_pop = active_row.map(|r| r.name.clone());
        let has_selected = selected_id.is_some();

        let view = cx.entity().downgrade();
        let view_for_open = view.clone();

        Popover::new("header-model-thinking-popover")
            .anchor(Anchor::TopRight)
            .arrow(true)
            .open(self.show_model_popover)
            .on_open_change(move |open, _window, cx| {
                let open = *open;
                if let Some(view) = view_for_open.upgrade() {
                    view.update(cx, |this, cx| {
                        this.show_model_popover = open;
                        if open {
                            this.show_context_popover = false;
                        }
                        cx.notify();
                    });
                }
            })
            .trigger(ModelThinkingTrigger {
                label: trigger_label,
                thinking_suffix,
                dot_color,
                text_color: p.text,
                muted_color: p.muted,
                bg_color: p.bg,
                border_color: p.line,
                hover_bg: p.chip,
                tooltip: "Model & thinking settings (⌘⇧M)".into(),
                selected: self.show_model_popover,
            })
            .content(move |_state, _window, cx| {
                let pop_state = cx.entity().downgrade();
                let view_models = view.clone();
                let view_think = view.clone();
                v_flex()
                    .w(px(308.0))
                    .gap_2p5()
                    // Section 1: Model selection
                    .child(
                        v_flex()
                            .gap_1p5()
                            .child(
                                h_flex()
                                    .justify_between()
                                    .items_center()
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                            .text_color(p.muted)
                                            .child("MODEL"),
                                    )
                                    .child({
                                        let pop_s = pop_state.clone();
                                        let view_s = view_models.clone();
                                        Button::new("pop-manage-models")
                                            .ghost()
                                            .xsmall()
                                            .label("Manage…")
                                            .on_click(move |_, window, cx| {
                                                if let Some(pop) = pop_s.upgrade() {
                                                    pop.update(cx, |s, cx| s.dismiss(window, cx));
                                                }
                                                if let Some(v) = view_s.upgrade() {
                                                    v.update(cx, |this, _| {
                                                        this.show_model_popover = false;
                                                    });
                                                }
                                                open_settings(Some(SettingsTab::Models), cx);
                                            })
                                    }),
                            )
                            .child(if rows.is_empty() {
                                div()
                                    .px_2()
                                    .py_2()
                                    .rounded(px(6.0))
                                    .bg(p.chip)
                                    .text_xs()
                                    .text_color(p.muted)
                                    .child("No compatible models installed yet.")
                                    .into_any_element()
                            } else {
                                v_flex()
                                    .id("pop-model-list")
                                    .max_h(px(210.0))
                                    .overflow_y_scroll()
                                    .gap_0p5()
                                    .children(rows.iter().enumerate().map(|(i, row)| {
                                        let row_id = row.id.clone();
                                        let row_dot = if row.running {
                                            p.good
                                        } else if row.loading {
                                            p.accent
                                        } else {
                                            p.muted.opacity(0.4)
                                        };
                                        let view_pick = view_models.clone();
                                        h_flex()
                                            .id(("pop-model-row", i))
                                            .cursor_pointer()
                                            .px_2()
                                            .py_1p5()
                                            .gap_2()
                                            .items_center()
                                            .rounded(px(6.0))
                                            .when(row.selected, |d| d.bg(p.chip))
                                            .hover(|d| d.bg(p.chip))
                                            .on_click(move |_, _window, cx| {
                                                if let Some(v) = view_pick.upgrade() {
                                                    v.update(cx, |this, cx| {
                                                        this.select_model(row_id.clone(), cx);
                                                    });
                                                }
                                            })
                                            .child(
                                                div()
                                                    .size(px(7.0))
                                                    .flex_shrink_0()
                                                    .rounded_full()
                                                    .bg(row_dot),
                                            )
                                            .child(
                                                v_flex()
                                                    .flex_1()
                                                    .min_w_0()
                                                    .child(
                                                        div()
                                                            .text_xs()
                                                            .font_weight(if row.selected {
                                                                gpui_kit::FontWeight::SEMIBOLD
                                                            } else {
                                                                gpui_kit::FontWeight::MEDIUM
                                                            })
                                                            .text_color(p.text)
                                                            .truncate()
                                                            .child(row.name.clone()),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_size(px(10.0))
                                                            .text_color(p.muted)
                                                            .child(if row.running {
                                                                format!("{} · loaded", row.meta)
                                                            } else if row.loading {
                                                                format!("{} · loading…", row.meta)
                                                            } else {
                                                                row.meta.clone()
                                                            }),
                                                    ),
                                            )
                                            .when(row.selected, |d| {
                                                d.child(
                                                    Icon::new(IconName::Check)
                                                        .size(px(13.0))
                                                        .text_color(p.accent),
                                                )
                                            })
                                    }))
                                    .into_any_element()
                            }),
                    )
                    // Section 2: Thinking / Reasoning level
                    .when(has_selected, |col| {
                        let heading_sub = active_name_for_pop.clone();
                        col.child(
                            v_flex()
                                .pt_2()
                                .gap_1p5()
                                .border_t_1()
                                .border_color(p.line)
                                .child(
                                    h_flex()
                                        .justify_between()
                                        .items_center()
                                        .gap_2()
                                        .child(
                                            div()
                                                .text_xs()
                                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                .text_color(p.muted)
                                                .child("THINKING"),
                                        )
                                        .when_some(heading_sub, |row, name| {
                                            row.child(
                                                div()
                                                    .text_size(px(10.0))
                                                    .text_color(p.muted)
                                                    .truncate()
                                                    .child(name),
                                            )
                                        }),
                                )
                                .child(
                                    h_flex()
                                        .w_full()
                                        .gap_1()
                                        .children(ReasoningLevel::ALL.iter().enumerate().map(
                                            |(i, &level)| {
                                                let active = level == current_reasoning;
                                                let lbl = match level {
                                                    ReasoningLevel::Default => "Auto",
                                                    ReasoningLevel::Off => "Off",
                                                    ReasoningLevel::Low => "Low",
                                                    ReasoningLevel::Medium => "Med",
                                                    ReasoningLevel::High => "High",
                                                };
                                                let view_r = view_think.clone();
                                                Button::new(("pop-think-level", i))
                                                    .flex_1()
                                                    .xsmall()
                                                    .when(active, |b| b.primary())
                                                    .label(lbl)
                                                    .on_click(move |_, _window, cx| {
                                                        if let Some(v) = view_r.upgrade() {
                                                            v.update(cx, |this, cx| {
                                                                this.set_reasoning_level(level, cx);
                                                            });
                                                        }
                                                    })
                                            },
                                        )),
                                )
                                .child(
                                    div()
                                        .text_size(px(10.0))
                                        .text_color(p.muted)
                                        .child("Saved per model. Controls how deeply the model reasons before replying."),
                                ),
                        )
                    })
            })
    }

    pub(super) fn rebuild_project_select(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let projects = self.backend.app.settings.lock().unwrap().projects.clone();
        let prev = self.selected_project.clone();
        if self
            .selected_project
            .as_ref()
            .is_none_or(|id| !projects.iter().any(|p| &p.id == id))
        {
            self.selected_project = projects.first().map(|p| p.id.clone());
        }
        if self
            .filter_project
            .as_ref()
            .is_some_and(|id| !projects.iter().any(|p| &p.id == id))
        {
            self.filter_project = None;
        }
        if self.selected_project != prev {
            self.git_panel = None;
            self.git_notice = None;
            self.git_status = None;
            self.refresh_skills();
            self.show_chat(None, window, cx);
            self.refresh_sessions(cx);
            self.refresh_git(true, cx);
        }
    }

    pub(super) fn next_id(&mut self) -> usize {
        self.next_block_id += 1;
        self.next_block_id
    }

    /// Detects user scroll-up vs returning to the bottom without being fooled by content growth.
    ///
    /// In GPUI, `offset.y` is `0` at the top and `-max_offset.y` at the bottom. Content
    /// growing at the bottom never increases `offset.y`; only the user scrolling up does.
    /// Checking upward movement first ensures even a gentle trackpad scroll-up during rapid
    /// token streaming releases auto-scroll immediately without tug-of-war.
    pub(super) fn sync_scroll_state(&mut self) {
        let cur_y = self.scroll_handle.offset().y;
        let max_y = self.scroll_handle.max_offset().y;
        let dist_from_bottom = max_y + cur_y;
        if max_y <= px(0.0) {
            self.auto_scroll = true;
        } else if cur_y > self.last_offset_y + px(1.0) && dist_from_bottom > px(2.0) {
            self.auto_scroll = false;
        } else if dist_from_bottom <= px(16.0) && cur_y <= self.last_offset_y {
            self.auto_scroll = true;
        }
        self.last_offset_y = cur_y;
    }

    /// Scrolls to the bottom only if the user hasn't scrolled up to read earlier messages.
    pub(super) fn scroll_if_following(&mut self) {
        self.sync_scroll_state();
        if self.auto_scroll {
            self.scroll_handle.scroll_to_bottom();
        }
    }

    /// Explicitly re-engages bottom-following (e.g. opening a chat, sending, or clicking Jump).
    pub(super) fn jump_to_bottom(&mut self) {
        self.auto_scroll = true;
        self.scroll_handle.scroll_to_bottom();
        self.last_offset_y = self.scroll_handle.offset().y;
    }

}
