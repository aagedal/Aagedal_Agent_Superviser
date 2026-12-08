//! Model/reasoning pickers, context window breakdown & popovers, and scroll helpers.

use super::*;

impl ChatWindow {
    pub(super) fn select_model(&mut self, model_id: String, cx: &mut Context<Self>) {
        if model_id.is_empty() {
            return;
        }
        let prev_id = self.selected_model.clone();
        let changed = prev_id.as_deref() != Some(model_id.as_str());
        let has_messages = self.active_session.is_some()
            && self
                .blocks
                .iter()
                .any(|b| matches!(b, ChatBlock::User { .. } | ChatBlock::Assistant { .. }));
        if changed && has_messages && !self.engine.is_subscription() {
            let from_name = prev_id
                .as_deref()
                .map(|id| self.model_name(id))
                .unwrap_or_else(|| "previous model".into());
            let to_name = self.model_name(&model_id);
            self.mid_thread_model_warning = Some(MidThreadModelWarning {
                engine: self.engine,
                from_id: prev_id,
                from_name,
                to_name,
            });
        } else if !changed {
            self.mid_thread_model_warning = None;
        }
        self.selected_model = Some(model_id.clone());
        if let (Some(pid), Some(sid)) = (&self.selected_project, &self.active_session)
            && let Err(e) = self.backend.app.set_chat_model(pid, sid, Some(model_id))
        {
            tracing::warn!("saving chat model: {e:#}");
        }
        cx.notify();
    }

    pub(super) fn select_subscription_model(
        &mut self,
        provider: SubscriptionProvider,
        model_id: String,
        cx: &mut Context<Self>,
    ) {
        if model_id.is_empty() {
            return;
        }
        let prev_id = self.provider_selected_model.get(&provider).cloned();
        let changed = prev_id.as_deref() != Some(model_id.as_str());
        let has_messages = self.active_session.is_some()
            && self.engine == ChatEngine::Subscription(provider)
            && self
                .blocks
                .iter()
                .any(|b| matches!(b, ChatBlock::User { .. } | ChatBlock::Assistant { .. }));
        let lookup_name = |id: &str| -> String {
            self.provider_models
                .get(&provider)
                .and_then(|list| list.iter().find(|m| m.id == id))
                .map(|m| m.name.clone())
                .unwrap_or_else(|| id.to_string())
        };
        if changed && has_messages {
            let from_name = prev_id
                .as_deref()
                .map(lookup_name)
                .unwrap_or_else(|| format!("{} default", provider.label()));
            let to_name = lookup_name(&model_id);
            self.mid_thread_model_warning = Some(MidThreadModelWarning {
                engine: ChatEngine::Subscription(provider),
                from_id: prev_id,
                from_name,
                to_name,
            });
        } else if !changed {
            self.mid_thread_model_warning = None;
        }
        self.provider_selected_model
            .insert(provider, model_id.clone());
        if let Err(e) = self
            .backend
            .app
            .set_subscription_model(provider, Some(model_id.clone()))
        {
            tracing::warn!("saving subscription model: {e:#}");
        }
        if let (Some(pid), Some(sid)) = (&self.selected_project, &self.active_session)
            && self.engine == ChatEngine::Subscription(provider)
            && let Err(e) = self.backend.app.set_chat_model(pid, sid, Some(model_id))
        {
            tracing::warn!("saving chat model: {e:#}");
        }
        cx.notify();
    }

    pub(super) fn revert_mid_thread_model_change(&mut self, cx: &mut Context<Self>) {
        let Some(warn) = self.mid_thread_model_warning.take() else {
            return;
        };
        match warn.engine {
            ChatEngine::Subscription(provider) => {
                if let Some(prev) = warn.from_id {
                    self.provider_selected_model.insert(provider, prev.clone());
                    if let Err(e) = self
                        .backend
                        .app
                        .set_subscription_model(provider, Some(prev.clone()))
                    {
                        tracing::warn!("reverting subscription model: {e:#}");
                    }
                    if let (Some(pid), Some(sid)) = (&self.selected_project, &self.active_session)
                        && let Err(e) = self.backend.app.set_chat_model(pid, sid, Some(prev))
                    {
                        tracing::warn!("reverting chat model: {e:#}");
                    }
                } else {
                    self.provider_selected_model.remove(&provider);
                    if let Err(e) = self.backend.app.set_subscription_model(provider, None) {
                        tracing::warn!("clearing subscription model: {e:#}");
                    }
                }
            }
            ChatEngine::Builtin | ChatEngine::OpenCode => {
                if let Some(prev) = warn.from_id {
                    self.selected_model = Some(prev.clone());
                    if let (Some(pid), Some(sid)) = (&self.selected_project, &self.active_session)
                        && let Err(e) = self.backend.app.set_chat_model(pid, sid, Some(prev))
                    {
                        tracing::warn!("reverting chat model: {e:#}");
                    }
                }
            }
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
        if let Some(last) = backend.app.settings.lock_or_recover().last_model.clone()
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
        if let Some(u) = self.usage.filter(|u| u.size > 0) {
            return Some(u.size);
        }
        if self.engine.is_subscription() {
            return None;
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

    pub(super) fn selected_model_name(&self) -> Option<String> {
        if let Some(provider) = self.engine.subscription() {
            let models = self.provider_models.get(&provider);
            return self
                .provider_selected_model
                .get(&provider)
                .map(|id| {
                    models
                        .and_then(|list| list.iter().find(|m| &m.id == id))
                        .map(|m| m.name.clone())
                        .unwrap_or_else(|| id.clone())
                })
                .or_else(|| Some(provider.label().into()));
        }
        let mid = self.selected_model.as_deref()?;
        self.backend
            .app
            .find_installed(mid)
            .map(|m| m.model.name)
            .or_else(|| Some(mid.to_string()))
    }

    pub(super) fn estimate_attached_image_tokens(&self, img: &AttachedImage) -> u64 {
        let model_name = self.selected_model_name();
        attachments::estimate_image_tokens(img.dimensions, model_name.as_deref())
    }

    pub(super) fn context_breakdown(&self) -> Option<ContextBreakdown> {
        use std::hash::{Hash, Hasher};

        let size = self.selected_context_window()?;
        if size == 0 {
            return None;
        }
        let model_name = self.selected_model_name();

        // Only count blocks from the latest compaction checkpoint onward so the breakdown
        // reflects what is currently inside the model's context window.
        let start = self
            .blocks
            .iter()
            .rposition(|b| matches!(b, ChatBlock::Compaction { .. }))
            .unwrap_or(0);

        // Build an allocation-free integer fingerprint so hover/scroll/resize frames hit cache
        // instead of re-serializing `tc.raw["rawInput"]` JSON across the entire chat.
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        start.hash(&mut hasher);
        for block in &self.blocks[start..] {
            match block {
                ChatBlock::Compaction { summary, .. } => {
                    0u8.hash(&mut hasher);
                    summary.len().hash(&mut hasher);
                }
                ChatBlock::User { text, images, .. } => {
                    1u8.hash(&mut hasher);
                    text.len().hash(&mut hasher);
                    images.len().hash(&mut hasher);
                }
                ChatBlock::Thinking { text, .. } => {
                    2u8.hash(&mut hasher);
                    text.len().hash(&mut hasher);
                }
                ChatBlock::Assistant { raw_text, .. } => {
                    3u8.hash(&mut hasher);
                    raw_text.len().hash(&mut hasher);
                }
                ChatBlock::ToolCall(tc) => {
                    4u8.hash(&mut hasher);
                    tc.call_id.len().hash(&mut hasher);
                    tc.status.len().hash(&mut hasher);
                    tc.output.as_ref().map_or(0usize, String::len).hash(&mut hasher);
                }
                ChatBlock::StatusNote { .. } => {}
            }
        }
        let key = ContextBreakdownKey {
            chat_gen: self.chat_gen,
            blocks_len: self.blocks.len(),
            blocks_fingerprint: hasher.finish(),
            usage: self.usage,
            size,
            model_name: model_name.clone(),
        };
        if let Some((cached_key, cached_bd)) = self.context_breakdown_cache.borrow().as_ref()
            && *cached_key == key
        {
            return Some(cached_bd.clone());
        }

        let mut input_tokens = 0u64;
        let mut image_tokens = 0u64;
        let mut image_count = 0usize;
        let mut output_tokens = 0u64;
        let mut thinking_tokens = 0u64;

        for block in &self.blocks[start..] {
            match block {
                ChatBlock::Compaction { summary, .. } => {
                    input_tokens += est_str_tokens(summary);
                }
                ChatBlock::User { text, images, .. } => {
                    input_tokens += est_str_tokens(text);
                    image_count += images.len();
                    for img in images {
                        image_tokens +=
                            attachments::estimate_image_tokens(img.dimensions, model_name.as_deref());
                    }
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

        let (
            used,
            prompt_tokens,
            cached_tokens,
            cache_write_tokens,
            session_prompt_tokens,
            session_cached_tokens,
            session_turns,
            estimated,
        ) = match self.usage {
            Some(u) => {
                // Account for system prompt, tool schemas, and server tokenization overhead
                // under Text input so the breakdown aligns with the real reported context fill.
                let active_est = input_tokens
                    .saturating_add(image_tokens)
                    .saturating_add(output_tokens);
                if u.used >= active_est {
                    input_tokens += u.used - active_est;
                } else if image_tokens > 0 {
                    // Never show more estimated image tokens than the real total minus text & output.
                    let headroom = u.used.saturating_sub(output_tokens.saturating_add(input_tokens));
                    image_tokens = image_tokens.min(headroom.max(u.used.saturating_sub(output_tokens)));
                }
                let kv_prompt = if !u.estimated && u.prompt > 0 {
                    u.prompt
                } else {
                    u.last_real_prompt
                };
                (
                    u.used,
                    kv_prompt,
                    u.cached,
                    u.cache_write,
                    u.session_prompt,
                    u.session_cached,
                    u.session_turns,
                    u.estimated,
                )
            }
            None => (
                input_tokens
                    .saturating_add(image_tokens)
                    .saturating_add(output_tokens),
                0,
                0,
                0,
                0,
                0,
                0,
                true,
            ),
        };

        let bd = ContextBreakdown {
            used,
            size,
            input_tokens,
            image_tokens,
            image_count,
            output_tokens,
            thinking_tokens,
            prompt_tokens,
            cached_tokens,
            cache_write_tokens,
            session_prompt_tokens,
            session_cached_tokens,
            session_turns,
            estimated,
        };
        *self.context_breakdown_cache.borrow_mut() = Some((key, bd.clone()));
        Some(bd)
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
        let cache_hit_pct = if bd.prompt_tokens > 0 {
            Some(((bd.cached_tokens as f64 / bd.prompt_tokens as f64) * 100.0).clamp(0.0, 100.0))
        } else {
            None
        };
        let last_metrics = self.last_turn_metrics.clone();
        let session_metrics = self.session_metrics.clone();
        let approx = if bd.estimated { "~" } else { "" };
        let metrics_tip_suffix = last_metrics
            .as_ref()
            .and_then(format_turn_metrics_pill)
            .map(|s| format!(" · Last turn: {s}"))
            .unwrap_or_default();
        let tooltip: SharedString = match cache_hit_pct {
            Some(hit) => format!(
                "Context: {approx}{} / {} tokens ({:.0}%) · KV cache: {:.0}% hit{metrics_tip_suffix} — click for breakdown",
                format_tokens(bd.used),
                format_tokens(bd.size),
                pct,
                hit
            )
            .into(),
            None => format!(
                "Context: {approx}{} / {} tokens ({:.0}%){metrics_tip_suffix} — click for breakdown",
                format_tokens(bd.used),
                format_tokens(bd.size),
                pct
            )
            .into(),
        };

        let input_color: Hsla = rgb(if is_dark { 0x60a5fa } else { 0x2563eb }).into();
        let image_color: Hsla = rgb(if is_dark { 0xf59e0b } else { 0xd97706 }).into();
        let output_color: Hsla = rgb(if is_dark { 0x4ade80 } else { 0x16a34a }).into();
        let thinking_color: Hsla = rgb(if is_dark { 0xc084fc } else { 0x9333ea }).into();

        let mut all_slices = vec![ContextSlice {
            label: if bd.image_count > 0 { "Text input" } else { "Input" },
            detail: "prompts, files & tool outputs".into(),
            tokens: bd.input_tokens,
            color: input_color,
        }];
        if bd.image_count > 0 {
            let img_detail: SharedString = format!(
                "{} image{} · est. by dimensions & model",
                bd.image_count,
                if bd.image_count == 1 { "" } else { "s" }
            )
            .into();
            all_slices.push(ContextSlice {
                label: "Images",
                detail: img_detail,
                tokens: bd.image_tokens,
                color: image_color,
            });
        }
        all_slices.push(ContextSlice {
            label: "Output",
            detail: "replies & tool calls".into(),
            tokens: bd.output_tokens,
            color: output_color,
        });
        all_slices.push(ContextSlice {
            label: "Thinking",
            detail: "model reasoning steps".into(),
            tokens: bd.thinking_tokens,
            color: thinking_color,
        });
        let chart_slices: Vec<ContextSlice> = all_slices
            .iter()
            .filter(|s| s.tokens > 0)
            .cloned()
            .collect();
        let slice_total: u64 = all_slices.iter().map(|s| s.tokens).sum();
        let has_images = bd.image_count > 0;

        let used_fmt = format!("{approx}{}", format_tokens(bd.used));
        let size_fmt = format_tokens(bd.size);
        let left_fmt = format_tokens(remaining);
        let cached_tokens = bd.cached_tokens;
        let cache_write_tokens = bd.cache_write_tokens;
        let prompt_tokens = bd.prompt_tokens;
        let session_prompt_tokens = bd.session_prompt_tokens;
        let session_cached_tokens = bd.session_cached_tokens;
        let session_turns = bd.session_turns;
        let estimated = bd.estimated;
        let can_compact = self.engine == ChatEngine::Builtin
            && self.active_session.is_some()
            && selected_is_running
            && !self.busy
            && !self.compacting
            && !self.blocks.is_empty();
        let compacting = self.compacting;
        let has_turns = self
            .blocks
            .iter()
            .any(|b| matches!(b, ChatBlock::Assistant { .. } | ChatBlock::ToolCall(_)));
        let runtime_profile_line = (self.show_context_popover && self.engine == ChatEngine::Builtin)
            .then(|| superviser_backend::agent::detect_local_runtime_profile(bd.size).summary());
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
                            this.show_spec_popover = false;
                        } else {
                            this.show_kv_cache_explainer = false;
                            this.show_tokens_explainer = false;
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
                let view_for_kv = view.clone();
                let view_for_tok = view.clone();
                let pop_for_kv = pop_state.clone();
                let pop_for_tok = pop_state.clone();
                let (show_kv_explainer, show_tokens_explainer) = view
                    .upgrade()
                    .map(|v| {
                        let r = v.read(cx);
                        (r.show_kv_cache_explainer, r.show_tokens_explainer)
                    })
                    .unwrap_or((false, false));
                let _ = state;

                let kv_ratio = if prompt_tokens > 0 {
                    (cached_tokens as f64 / prompt_tokens as f64).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                let kv_pct = kv_ratio * 100.0;
                let (kv_badge, kv_color) = if prompt_tokens > 0 {
                    if cached_tokens == 0 {
                        ("0% hit (cold)".to_string(), p.muted)
                    } else if kv_pct >= 50.0 {
                        (format!("{kv_pct:.0}% hit"), p.good)
                    } else {
                        (format!("{kv_pct:.0}% hit"), p.warn)
                    }
                } else if cached_tokens > 0 {
                    (format!("{} cached", format_tokens(cached_tokens)), p.good)
                } else if cache_write_tokens > 0 {
                    (format!("{} written", format_tokens(cache_write_tokens)), p.accent)
                } else if has_turns {
                    ("Not reported".to_string(), p.muted)
                } else {
                    ("No turns yet".to_string(), p.muted)
                };
                let kv_detail = if prompt_tokens > 0 {
                    let fresh = prompt_tokens.saturating_sub(cached_tokens);
                    let mut s = format!(
                        "{} reused · {} new of {} prompt tok",
                        format_tokens(cached_tokens),
                        format_tokens(fresh),
                        format_tokens(prompt_tokens),
                    );
                    if cache_write_tokens > 0 {
                        s.push_str(&format!(" · {} written", format_tokens(cache_write_tokens)));
                    }
                    s
                } else if cached_tokens > 0 {
                    format!("{} cached prompt tokens reused", format_tokens(cached_tokens))
                } else if cache_write_tokens > 0 {
                    format!("{} tokens written to prompt cache", format_tokens(cache_write_tokens))
                } else if has_turns {
                    "Send a new turn to capture prompt-cache stats from this harness.".to_string()
                } else {
                    "Send a message to measure KV-cache reuse.".to_string()
                };
                let session_avg_line = if session_turns >= 2 && session_prompt_tokens > 0 {
                    let avg = ((session_cached_tokens as f64 / session_prompt_tokens as f64)
                        * 100.0)
                        .clamp(0.0, 100.0);
                    Some(format!(
                        "Session avg: {avg:.0}% hit across {session_turns} requests ({} / {} tok)",
                        format_tokens(session_cached_tokens),
                        format_tokens(session_prompt_tokens),
                    ))
                } else {
                    None
                };

                v_flex()
                    .w(px(348.0))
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
                                            .child(if estimated {
                                                format!("{used_fmt} / {size_fmt} tokens (est.)")
                                            } else {
                                                format!("{used_fmt} / {size_fmt} tokens")
                                            }),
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
                            )
                            .child(
                                v_flex()
                                    .mt_1()
                                    .p_2()
                                    .gap_1p5()
                                    .rounded(px(7.0))
                                    .bg(p.chip.opacity(0.65))
                                    .border_1()
                                    .border_color(if show_kv_explainer {
                                        p.accent.opacity(0.45)
                                    } else {
                                        p.line
                                    })
                                    .child(
                                        h_flex()
                                            .items_center()
                                            .justify_between()
                                            .gap_2()
                                            .child(
                                                h_flex()
                                                    .id("ctx-kv-cache-learn")
                                                    .cursor_pointer()
                                                    .items_center()
                                                    .gap_1p5()
                                                    .rounded(px(4.0))
                                                    .px(px(2.0))
                                                    .hover(|d| d.bg(p.chip))
                                                    .on_click(move |_, _, cx| {
                                                        if let Some(v) = view_for_kv.upgrade() {
                                                            v.update(cx, |this, cx| {
                                                                this.show_kv_cache_explainer =
                                                                    !this.show_kv_cache_explainer;
                                                                cx.notify();
                                                            });
                                                        }
                                                        if let Some(pop) = pop_for_kv.upgrade() {
                                                            pop.update(cx, |_, cx| cx.notify());
                                                        }
                                                    })
                                                    .child(
                                                        div()
                                                            .border_b_1()
                                                            .border_dashed()
                                                            .border_color(p.accent.opacity(0.75))
                                                            .text_xs()
                                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                            .text_color(p.accent)
                                                            .child("KV cache"),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_size(px(10.0))
                                                            .text_color(p.muted)
                                                            .child(if show_kv_explainer {
                                                                "Hide info"
                                                            } else {
                                                                "What is this?"
                                                            }),
                                                    ),
                                            )
                                            .child(
                                                div()
                                                    .px_1p5()
                                                    .py(px(1.0))
                                                    .rounded(px(4.0))
                                                    .bg(kv_color.opacity(0.16))
                                                    .text_xs()
                                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                    .text_color(kv_color)
                                                    .child(kv_badge),
                                            ),
                                    )
                                    .when(prompt_tokens > 0, |card| {
                                        card.child(
                                            div()
                                                .w_full()
                                                .h(px(4.0))
                                                .rounded_full()
                                                .bg(p.bg)
                                                .overflow_hidden()
                                                .child(
                                                    div()
                                                        .h_full()
                                                        .w(gpui_kit::relative(kv_ratio as f32))
                                                        .bg(kv_color),
                                                ),
                                        )
                                    })
                                    .child(
                                        div()
                                            .text_size(px(11.0))
                                            .text_color(p.muted)
                                            .child(kv_detail),
                                    )
                                    .when_some(session_avg_line, |card, avg| {
                                        card.child(
                                            div()
                                                .text_size(px(10.5))
                                                .text_color(p.muted.opacity(0.85))
                                                .child(avg),
                                        )
                                    })
                                    .when(show_kv_explainer, |card| {
                                        card.child(crate::learn::render_concept_card(
                                            &crate::learn::KV_CACHE_CONCEPT,
                                            p,
                                        ))
                                    }),
                            )
                            .when_some(last_metrics.clone(), |col, m| {
                                let tps_badge = m
                                    .tokens_per_sec()
                                    .map(|t| format!("{t:.1} tok/s"))
                                    .unwrap_or_else(|| format_duration_ms(m.elapsed_ms));
                                let mut detail_parts = vec![
                                    format!("Total {}", format_duration_ms(m.elapsed_ms)),
                                    format!("LLM {}", format_duration_ms(m.llm_ms)),
                                ];
                                if m.tool_ms > 0 || m.tool_calls > 0 {
                                    detail_parts
                                        .push(format!("Tools {}", format_duration_ms(m.tool_ms)));
                                }
                                let mut counts_parts = vec![format!(
                                    "{} step{}",
                                    m.steps,
                                    if m.steps == 1 { "" } else { "s" }
                                )];
                                if m.tool_calls > 0 {
                                    counts_parts.push(format!(
                                        "{} tool{}",
                                        m.tool_calls,
                                        if m.tool_calls == 1 { "" } else { "s" }
                                    ));
                                }
                                if let Some(hit) = m.cache_hit_percent() {
                                    counts_parts.push(format!("{hit}% cached"));
                                }
                                if let Some(cost) = m.estimated_cost_usd.filter(|c| *c > 0.0) {
                                    counts_parts.push(entropy::format_usd(cost));
                                }
                                let session_line = if session_metrics.steps > m.steps {
                                    let mut s_parts = vec![
                                        format!("{} steps", session_metrics.steps),
                                        format!("{} tools", session_metrics.tool_calls),
                                        format!(
                                            "{} total",
                                            format_duration_ms(session_metrics.elapsed_ms)
                                        ),
                                    ];
                                    if let Some(avg_tps) = session_metrics.tokens_per_sec() {
                                        s_parts.push(format!("{avg_tps:.1} tok/s"));
                                    }
                                    if let Some(scost) =
                                        session_metrics.estimated_cost_usd.filter(|c| *c > 0.0)
                                    {
                                        s_parts.push(entropy::format_usd(scost));
                                    }
                                    Some(format!("Session: {}", s_parts.join(" · ")))
                                } else {
                                    None
                                };

                                col.child(
                                    v_flex()
                                        .mt_1()
                                        .p_2()
                                        .gap_1()
                                        .rounded(px(7.0))
                                        .bg(p.chip.opacity(0.65))
                                        .border_1()
                                        .border_color(p.line)
                                        .child(
                                            h_flex()
                                                .items_center()
                                                .justify_between()
                                                .gap_2()
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                        .text_color(p.text)
                                                        .child("Last turn"),
                                                )
                                                .child(
                                                    div()
                                                        .px_1p5()
                                                        .py(px(1.0))
                                                        .rounded(px(4.0))
                                                        .bg(p.accent.opacity(0.16))
                                                        .text_xs()
                                                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                        .text_color(p.accent)
                                                        .child(tps_badge),
                                                ),
                                        )
                                        .child(
                                            div()
                                                .text_size(px(11.0))
                                                .text_color(p.muted)
                                                .child(detail_parts.join(" · ")),
                                        )
                                        .child(
                                            div()
                                                .text_size(px(11.0))
                                                .text_color(p.muted)
                                                .child(counts_parts.join(" · ")),
                                        )
                                        .when_some(session_line, |card, sl| {
                                            card.child(
                                                div()
                                                    .text_size(px(10.5))
                                                    .text_color(p.muted.opacity(0.85))
                                                    .child(sl),
                                            )
                                        }),
                                )
                            })
                            .when_some(runtime_profile_line.clone(), |col, summary| {
                                col.child(
                                    div()
                                        .mt_0p5()
                                        .px_2()
                                        .py_1()
                                        .rounded(px(6.0))
                                        .bg(p.chip.opacity(0.45))
                                        .text_size(px(10.5))
                                        .text_color(p.muted)
                                        .child(format!("Runtime profile: {summary}")),
                                )
                            }),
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
                                                .child(s.detail.clone()),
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
                                h_flex()
                                    .id("ctx-tokens-learn")
                                    .cursor_pointer()
                                    .items_center()
                                    .gap_1p5()
                                    .rounded(px(4.0))
                                    .py(px(2.0))
                                    .hover(|d| d.bg(p.chip))
                                    .on_click(move |_, _, cx| {
                                        if let Some(v) = view_for_tok.upgrade() {
                                            v.update(cx, |this, cx| {
                                                this.show_tokens_explainer =
                                                    !this.show_tokens_explainer;
                                                cx.notify();
                                            });
                                        }
                                        if let Some(pop) = pop_for_tok.upgrade() {
                                            pop.update(cx, |_, cx| cx.notify());
                                        }
                                    })
                                    .child(
                                        Icon::new(if show_tokens_explainer {
                                            IconName::ChevronDown
                                        } else {
                                            IconName::ChevronRight
                                        })
                                        .size(px(12.0))
                                        .text_color(p.muted),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                            .text_color(p.text)
                                            .child("What are tokens & the context window?"),
                                    ),
                            )
                            .when(show_tokens_explainer, |col| {
                                col.child(
                                    div()
                                        .text_xs()
                                        .text_color(p.muted)
                                        .child(if has_images {
                                            "A token is a small piece of text — roughly ¾ of a word, or a few characters of code. Images are encoded into vision patches (estimated here from pixel dimensions and the active model, since local servers report a combined prompt total)."
                                        } else {
                                            "A token is a small piece of text — roughly ¾ of a word, or a few characters of code. Images and tool outputs also count as tokens."
                                        }),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(p.muted)
                                        .child("The context window is the model's working memory for this chat. Everything it reads (input) and writes (output & thinking) shares this budget; older turns are compacted when it gets full."),
                                )
                            }),
                    )
            })
    }

    pub(super) fn render_speculative_popover(
        &self,
        spec: String,
        p: crate::theme::Palette,
        is_dark: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let view = cx.entity().downgrade();
        let view_for_open = view.clone();
        let active_color: Hsla = rgb(if is_dark { 0x4ade80 } else { 0x16a34a }).into();
        let tooltip: SharedString = format!(
            "Speculative decoding active ({spec}) — click to learn how it works"
        )
        .into();

        Popover::new("header-spec-popover")
            .anchor(Anchor::TopRight)
            .arrow(true)
            .open(self.show_spec_popover)
            .on_open_change(move |open, _window, cx| {
                let open = *open;
                if let Some(view) = view_for_open.upgrade() {
                    view.update(cx, |this, cx| {
                        this.show_spec_popover = open;
                        if open {
                            this.show_context_popover = false;
                            this.show_model_popover = false;
                        } else {
                            this.show_spec_how_explainer = false;
                        }
                        cx.notify();
                    });
                }
            })
            .trigger(
                Button::new("toolbar-spec-badge")
                    .ghost()
                    .xsmall()
                    .icon(IconName::Zap)
                    .tooltip(tooltip),
            )
            .content(move |_state, _window, cx| {
                let pop_state = cx.entity().downgrade();
                let view_for_how = view.clone();
                let pop_for_how = pop_state.clone();
                let show_how = view
                    .upgrade()
                    .map(|v| v.read(cx).show_spec_how_explainer)
                    .unwrap_or(false);
                let active_guides = crate::learn::active_speculative_concepts(&spec);
                let has_neural_drafter = active_guides
                    .iter()
                    .any(|g| g.title != crate::learn::NGRAM_CONCEPT.title);

                v_flex()
                    .w(px(360.0))
                    .gap_2p5()
                    .child(
                        v_flex()
                            .gap_1()
                            .child(
                                h_flex()
                                    .justify_between()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        h_flex()
                                            .gap_1p5()
                                            .items_center()
                                            .child(
                                                Icon::new(IconName::Zap)
                                                    .size(px(14.0))
                                                    .text_color(active_color),
                                            )
                                            .child(
                                                div()
                                                    .text_sm()
                                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                    .child("Speculative Decoding"),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .px_1p5()
                                            .py(px(1.0))
                                            .rounded(px(4.0))
                                            .bg(active_color.opacity(0.16))
                                            .text_xs()
                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                            .text_color(active_color)
                                            .child(spec.clone()),
                                    ),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(p.muted)
                                    .child("Drafts upcoming tokens cheaply and lets the main model verify them all at once — faster replies with identical output."),
                            ),
                    )
                    .child(
                        v_flex()
                            .gap_2()
                            .children(active_guides.into_iter().map(|guide| {
                                v_flex()
                                    .p_2p5()
                                    .gap_1p5()
                                    .rounded(px(7.0))
                                    .bg(p.chip.opacity(0.65))
                                    .border_1()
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
                                                    .text_color(p.text)
                                                    .child(guide.title),
                                            )
                                            .child(
                                                h_flex()
                                                    .gap_1()
                                                    .items_center()
                                                    .child(Tag::secondary().small().child(guide.badge))
                                                    .child(
                                                        div()
                                                            .px_1p5()
                                                            .py(px(1.0))
                                                            .rounded(px(4.0))
                                                            .bg(active_color.opacity(0.16))
                                                            .text_size(px(10.0))
                                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                            .text_color(active_color)
                                                            .child("Active"),
                                                    ),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(p.text)
                                            .child(guide.summary),
                                    )
                                    .when(!guide.details.is_empty(), |card| {
                                        card.child(
                                            v_flex()
                                                .gap_1()
                                                .pl_2()
                                                .border_l_2()
                                                .border_color(p.line)
                                                .children(guide.details.iter().map(|line| {
                                                    div()
                                                        .text_size(px(11.0))
                                                        .text_color(p.muted)
                                                        .child(*line)
                                                })),
                                        )
                                    })
                            }))
                            .when(!has_neural_drafter, |col| {
                                let mtp = &crate::learn::MTP_CONCEPT;
                                col.child(
                                    v_flex()
                                        .p_2()
                                        .gap_1()
                                        .rounded(px(7.0))
                                        .bg(p.bg)
                                        .border_1()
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
                                                        .child(mtp.title),
                                                )
                                                .child(
                                                    Tag::secondary()
                                                        .small()
                                                        .child("Not on this model"),
                                                ),
                                        )
                                        .child(
                                            div()
                                                .text_size(px(11.0))
                                                .text_color(p.muted)
                                                .child(mtp.summary),
                                        )
                                        .child(
                                            div()
                                                .text_size(px(10.5))
                                                .text_color(p.muted.opacity(0.85))
                                                .child("Models with embedded MTP layers or a companion mtp-*.gguf / dspark file stack it automatically on top of n-gram."),
                                        ),
                                )
                            }),
                    )
                    .child(
                        v_flex()
                            .pt_2()
                            .gap_1p5()
                            .border_t_1()
                            .border_color(p.line)
                            .child(
                                h_flex()
                                    .id("spec-how-learn")
                                    .cursor_pointer()
                                    .items_center()
                                    .gap_1p5()
                                    .rounded(px(4.0))
                                    .py(px(2.0))
                                    .hover(|d| d.bg(p.chip))
                                    .on_click(move |_, _, cx| {
                                        if let Some(v) = view_for_how.upgrade() {
                                            v.update(cx, |this, cx| {
                                                this.show_spec_how_explainer =
                                                    !this.show_spec_how_explainer;
                                                cx.notify();
                                            });
                                        }
                                        if let Some(pop) = pop_for_how.upgrade() {
                                            pop.update(cx, |_, cx| cx.notify());
                                        }
                                    })
                                    .child(
                                        Icon::new(if show_how {
                                            IconName::ChevronDown
                                        } else {
                                            IconName::ChevronRight
                                        })
                                        .size(px(12.0))
                                        .text_color(p.muted),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                            .text_color(p.text)
                                            .child("How does speculative decoding stay lossless?"),
                                    ),
                            )
                            .when(show_how, |col| {
                                col.child(crate::learn::render_concept_card(
                                    &crate::learn::SPECULATIVE_DECODING_CONCEPT,
                                    p,
                                ))
                            }),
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
            format: superviser_core::catalog::ModelFormat,
            meta: String,
            running: bool,
            loading: bool,
            progress: Option<f32>,
            failed_error: Option<String>,
            selected: bool,
        }

        let active_sub = self.engine.subscription();
        let is_subscription = active_sub.is_some();
        let in_active_thread = self.active_session.is_some()
            && self
                .blocks
                .iter()
                .any(|b| matches!(b, ChatBlock::User { .. } | ChatBlock::Assistant { .. }));
        let enabled_providers = self.backend.app.enabled_subscription_providers();
        let provider_launchable: HashMap<SubscriptionProvider, bool> = SubscriptionProvider::ALL
            .iter()
            .map(|&pr| {
                let ok = self
                    .provider_probes
                    .get(&pr)
                    .is_some_and(ProviderProbe::can_launch);
                (pr, ok)
            })
            .collect();
        let sub_auth_needed = active_sub
            .and_then(|pr| self.provider_auth_needed.get(&pr).copied())
            .unwrap_or(false);
        let sub_models = active_sub
            .and_then(|pr| self.provider_models.get(&pr).cloned())
            .unwrap_or_default();
        let sub_selected = active_sub
            .and_then(|pr| self.provider_selected_model.get(&pr).cloned());
        let now_unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs() as i64);
        let provider_usage_map: HashMap<SubscriptionProvider, ProviderUsageLimits> = self
            .provider_usage
            .iter()
            .filter(|(pr, _)| !self.provider_auth_needed.get(pr).copied().unwrap_or(false))
            .map(|(&pr, u)| (pr, u.clone()))
            .collect();
        let active_sub_usage = if sub_auth_needed {
            None
        } else {
            active_sub.and_then(|pr| provider_usage_map.get(&pr).cloned())
        };
        let active_sub_usage_loading = active_sub
            .is_some_and(|pr| self.provider_usage_loading.contains(&pr));
        let active_sub_usage_failed = active_sub
            .is_some_and(|pr| self.provider_usage_last_failed.contains_key(&pr));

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
                let progress = match state {
                    Some(LoadState::Loading { progress, .. }) => *progress,
                    _ => None,
                };
                let failed_error = match state {
                    Some(LoadState::Failed { error }) => Some(error.clone()),
                    _ => None,
                };
                let ctx_k = match state {
                    Some(LoadState::Running { context }) => context / 1024,
                    _ => fit.context / 1024,
                };
                let meta = format!("{} · {}k", m.model.quant.label, ctx_k);
                let selected = selected_id.as_deref() == Some(m.id.as_str());
                Some(ModelRow {
                    id: m.id,
                    name: m.model.name,
                    format: m.model.format,
                    meta,
                    running,
                    loading,
                    progress,
                    failed_error,
                    selected,
                })
            })
            .collect();

        let active_row = rows.iter().find(|r| r.selected);
        let trigger_label: SharedString = if let Some(provider) = active_sub {
            let model_name = sub_selected.as_deref().and_then(|id| {
                sub_models
                    .iter()
                    .find(|m| m.id == id)
                    .map(|m| m.name.as_str())
                    .or(Some(id))
            });
            match model_name {
                Some(name) if !name.is_empty() => format!("{} · {name}", provider.label()).into(),
                _ => provider.label().into(),
            }
        } else {
            match active_row {
                Some(r) if r.loading => {
                    let pct = (r.progress.unwrap_or(0.04) * 100.0).round() as u32;
                    format!("{} · {pct}%", r.name).into()
                }
                Some(r) => r.name.clone().into(),
                None => "No models yet".into(),
            }
        };
        let dot_color = if is_subscription {
            if sub_auth_needed {
                p.warn
            } else if let Some(min_pct) = active_sub_usage
                .as_ref()
                .and_then(ProviderUsageLimits::lowest_remaining_pct)
            {
                if min_pct < 10.0 {
                    p.bad
                } else if min_pct < 25.0 {
                    p.warn
                } else {
                    p.good
                }
            } else {
                p.good
            }
        } else {
            match active_row {
                Some(r) if r.running => p.good,
                Some(r) if r.loading => p.accent,
                Some(r) if r.failed_error.is_some() => p.bad,
                _ => p.muted.opacity(0.45),
            }
        };
        let current_reasoning = selected_id
            .as_deref()
            .map(|id| self.backend.app.model_reasoning(id))
            .unwrap_or_default();
        let thinking_suffix: Option<SharedString> = if is_subscription {
            active_sub_usage
                .as_ref()
                .and_then(ProviderUsageLimits::compact_toolbar_summary)
                .map(|summary| format!("· {summary}").into())
        } else {
            match current_reasoning {
                ReasoningLevel::Default => None,
                ReasoningLevel::Off => Some("· Off".into()),
                ReasoningLevel::Low => Some("· Low".into()),
                ReasoningLevel::Medium => Some("· Med".into()),
                ReasoningLevel::High => Some("· High".into()),
            }
        };
        let trigger_tooltip: SharedString = if is_subscription {
            match active_sub_usage
                .as_ref()
                .and_then(|u| u.tooltip_summary(now_unix))
            {
                Some(summary) => format!("{summary} — Harness & model selector (⌘⇧M)").into(),
                None => "Harness, model & usage limits (⌘⇧M)".into(),
            }
        } else {
            "Harness, model & thinking settings (⌘⇧M)".into()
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
                            this.show_spec_popover = false;
                            this.refresh_enabled_provider_usage(false, cx);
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
                tooltip: trigger_tooltip,
                selected: self.show_model_popover,
            })
            .content(move |_state, _window, cx| {
                let pop_state = cx.entity().downgrade();
                let view_harness = view.clone();
                let view_models = view.clone();
                let view_sub = view.clone();
                let view_think = view.clone();
                v_flex()
                    .w(px(332.0))
                    .gap_2p5()
                    // Section 0: Model source switcher (Local on this Mac vs added Subscription harnesses)
                    .child(
                        v_flex()
                            .pb_2()
                            .gap_1p5()
                            .border_b_1()
                            .border_color(p.line)
                            .child(
                                h_flex()
                                    .justify_between()
                                    .items_center()
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                            .text_color(p.muted)
                                            .child("MODEL SOURCE"),
                                    )
                                    .child({
                                        let pop_s = pop_state.clone();
                                        let view_s = view_harness.clone();
                                        Button::new("pop-manage-subscriptions")
                                            .ghost()
                                            .xsmall()
                                            .label("+ Subscriptions…")
                                            .tooltip("Add or configure Antigravity, Claude, Codex, and OpenCode Go in Settings → Models → Subscriptions")
                                            .on_click(move |_, window, cx| {
                                                if let Some(pop) = pop_s.upgrade() {
                                                    pop.update(cx, |s, cx| s.dismiss(window, cx));
                                                }
                                                if let Some(v) = view_s.upgrade() {
                                                    v.update(cx, |this, _| {
                                                        this.show_model_popover = false;
                                                    });
                                                }
                                                open_settings_subscriptions(cx);
                                            })
                                    }),
                            )
                            .child(
                                h_flex()
                                    .w_full()
                                    .flex_wrap()
                                    .gap_1()
                                    .child({
                                        let view_l = view_harness.clone();
                                        let pop_l = pop_state.clone();
                                        Button::new("pop-harness-local")
                                            .xsmall()
                                            .when(!is_subscription, |b| b.primary())
                                            .label("Local (This Mac)")
                                            .on_click(move |_, window, cx| {
                                                if let Some(v) = view_l.upgrade() {
                                                    v.update(cx, |this, cx| {
                                                        this.request_switch_engine(
                                                            ChatEngine::Builtin,
                                                            window,
                                                            cx,
                                                        );
                                                        this.show_model_popover = false;
                                                    });
                                                }
                                                if let Some(pop) = pop_l.upgrade() {
                                                    pop.update(cx, |s, cx| s.dismiss(window, cx));
                                                }
                                            })
                                    })
                                    .children(enabled_providers.iter().enumerate().map(
                                        |(ix, &provider)| {
                                            let view_p = view_harness.clone();
                                            let pop_p = pop_state.clone();
                                            let launchable = provider_launchable
                                                .get(&provider)
                                                .copied()
                                                .unwrap_or(false);
                                            let selected = active_sub == Some(provider);
                                            let pill_usage = provider_usage_map.get(&provider);
                                            let pill_label: String = match pill_usage
                                                .and_then(ProviderUsageLimits::lowest_remaining_pct)
                                            {
                                                Some(pct) => {
                                                    format!("{} · {}%", provider.label(), pct.round() as u8)
                                                }
                                                None => provider.label().to_string(),
                                            };
                                            let pill_tooltip: String = if launchable {
                                                match pill_usage.and_then(|u| u.tooltip_summary(now_unix)) {
                                                    Some(summary) => {
                                                        format!("{summary}\n{}", provider.description())
                                                    }
                                                    None => provider.description().to_string(),
                                                }
                                            } else {
                                                provider.install_hint().to_string()
                                            };
                                            Button::new(("pop-harness-sub", ix))
                                                .xsmall()
                                                .disabled(!launchable)
                                                .when(selected, |b| b.primary())
                                                .label(pill_label)
                                                .tooltip(pill_tooltip)
                                                .on_click(move |_, window, cx| {
                                                    let mut should_dismiss = false;
                                                    if let Some(v) = view_p.upgrade() {
                                                        v.update(cx, |this, cx| {
                                                            this.request_switch_engine(
                                                                ChatEngine::Subscription(provider),
                                                                window,
                                                                cx,
                                                            );
                                                            should_dismiss =
                                                                this.pending_harness_switch.is_some();
                                                        });
                                                    }
                                                    if should_dismiss
                                                        && let Some(pop) = pop_p.upgrade()
                                                    {
                                                        pop.update(cx, |s, cx| s.dismiss(window, cx));
                                                    }
                                                })
                                        },
                                    )),
                            )
                            .child(div().text_size(px(10.0)).text_color(p.muted).child(
                                match active_sub {
                                    Some(provider) => provider.description(),
                                    None if enabled_providers.is_empty() => {
                                        "Kernel sandbox for local GGUF/MLX models. Click “+ Subscriptions…” to add Antigravity, Claude, Codex, or OpenCode Go."
                                    }
                                    None => {
                                        "Kernel sandbox: runs local GGUF/MLX models behind Seatbelt or Linux VM."
                                    }
                                },
                            ))
                            .when(in_active_thread, |col| {
                                col.child(
                                    div()
                                        .px_2()
                                        .py_1()
                                        .rounded(px(5.0))
                                        .bg(p.warn.opacity(0.12))
                                        .text_size(px(10.0))
                                        .text_color(p.warn)
                                        .child(
                                            "Mid-thread changes reset prompt/KV cache. Switching harness starts a new backend session via text handoff.",
                                        ),
                                )
                            }),
                    )
                    // External subscription usage limits card (5-hour & weekly remaining allowance)
                    .when_some(active_sub, |col, provider| {
                        let usage_opt = active_sub_usage.clone();
                        let view_refresh = view_sub.clone();
                        let loading_usage = active_sub_usage_loading;
                        let failed_usage = active_sub_usage_failed;
                        let show_card = !sub_auth_needed
                            && (usage_opt.is_some() || loading_usage || failed_usage);
                        col.when(show_card, |col| {
                            let plan_badge = usage_opt
                                .as_ref()
                                .and_then(|u| u.plan_label.clone());
                            let no_five_hour = usage_opt
                                .as_ref()
                                .is_some_and(|u| u.no_five_hour_limit && u.five_hour.is_none());
                            let is_claude_ultra = plan_badge
                                .as_deref()
                                .is_some_and(|s| s.to_ascii_lowercase().contains("ultra"));
                            let usage_note = usage_opt
                                .as_ref()
                                .and_then(|u| u.note.clone());

                            let mut rows_to_render: Vec<(String, superviser_core::providers::UsageWindow)> =
                                Vec::new();
                            if let Some(ref u) = usage_opt {
                                if let Some(ref h) = u.five_hour {
                                    rows_to_render.push(("5-hour limit".into(), h.clone()));
                                }
                                if let Some(ref w) = u.weekly {
                                    rows_to_render.push(("Weekly limit".into(), w.clone()));
                                }
                                if u.five_hour.is_none() && u.weekly.is_none() {
                                    for extra in &u.extra_windows {
                                        rows_to_render.push((extra.label.clone(), extra.clone()));
                                    }
                                }
                            }

                            col.child(
                                v_flex()
                                    .pb_2()
                                    .gap_1p5()
                                    .border_b_1()
                                    .border_color(p.line)
                                    .child(
                                        h_flex()
                                            .justify_between()
                                            .items_center()
                                            .gap_1p5()
                                            .child(
                                                h_flex()
                                                    .gap_1p5()
                                                    .items_center()
                                                    .child(
                                                        div()
                                                            .text_xs()
                                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                            .text_color(p.muted)
                                                            .child("USAGE LIMITS"),
                                                    )
                                                    .when_some(plan_badge, |row, badge| {
                                                        row.child(Tag::secondary().small().child(badge))
                                                    }),
                                            )
                                            .child(
                                                Button::new("pop-sub-usage-refresh")
                                                    .ghost()
                                                    .xsmall()
                                                    .disabled(loading_usage)
                                                    .label(if loading_usage { "Checking…" } else { "Refresh" })
                                                    .on_click(move |_, _, cx| {
                                                        if let Some(v) = view_refresh.upgrade() {
                                                            v.update(cx, |this, cx| {
                                                                this.refresh_provider_usage(
                                                                    provider,
                                                                    true,
                                                                    cx,
                                                                );
                                                            });
                                                        }
                                                    }),
                                            ),
                                    )
                                    .when(rows_to_render.is_empty() && loading_usage, |card| {
                                        card.child(
                                            div()
                                                .text_xs()
                                                .text_color(p.muted)
                                                .child("Checking remaining subscription limits…"),
                                        )
                                    })
                                    .when(
                                        rows_to_render.is_empty()
                                            && !loading_usage
                                            && usage_note.is_none(),
                                        |card| {
                                            card.child(
                                                div()
                                                    .text_xs()
                                                    .text_color(p.muted)
                                                    .child("Quota unavailable — click Refresh to retry."),
                                            )
                                        },
                                    )
                                    .children(rows_to_render.into_iter().map(|(title, win)| {
                                        let pct = win.remaining_rounded();
                                        let ratio = (win.remaining_pct / 100.0).clamp(0.0, 1.0);
                                        let bar_color = if pct < 10 {
                                            p.bad
                                        } else if pct < 25 {
                                            p.warn
                                        } else {
                                            p.good
                                        };
                                        let reset_str = win.format_reset(now_unix);
                                        v_flex()
                                            .gap_1()
                                            .child(
                                                h_flex()
                                                    .justify_between()
                                                    .items_center()
                                                    .gap_2()
                                                    .child(
                                                        div()
                                                            .text_xs()
                                                            .font_weight(gpui_kit::FontWeight::MEDIUM)
                                                            .text_color(p.text)
                                                            .child(title),
                                                    )
                                                    .child(
                                                        h_flex()
                                                            .gap_1p5()
                                                            .items_center()
                                                            .child(
                                                                div()
                                                                    .text_xs()
                                                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                                    .text_color(bar_color)
                                                                    .child(format!("{pct}% left")),
                                                            )
                                                            .when_some(reset_str, |r, txt| {
                                                                r.child(
                                                                    div()
                                                                        .text_size(px(10.0))
                                                                        .text_color(p.muted)
                                                                        .child(format!("· {txt}")),
                                                                )
                                                            }),
                                                    ),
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
                                                            .rounded_full()
                                                            .bg(bar_color)
                                                            .w(gpui_kit::relative(ratio)),
                                                    ),
                                            )
                                    }))
                                    .when(no_five_hour, |card| {
                                        card.child(
                                            div()
                                                .text_size(px(10.0))
                                                .text_color(p.muted)
                                                .child(if is_claude_ultra {
                                                    "Claude Ultra has no 5-hour cap — weekly limit only."
                                                } else {
                                                    "No 5-hour cap on this plan — weekly limit only."
                                                }),
                                        )
                                    })
                                    .when_some(usage_note, |card, note| {
                                        card.child(
                                            div()
                                                .text_size(px(10.0))
                                                .text_color(p.muted)
                                                .child(note),
                                        )
                                    }),
                            )
                        })
                    })
                    // External subscription model list & login section
                    .when_some(active_sub, |col, provider| {
                        let view_login = view_sub.clone();
                        let pop_login = pop_state.clone();
                        let heading = format!("{} MODELS", provider.label().to_ascii_uppercase());
                        col.child(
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
                                                .child(heading),
                                        )
                                        .child(
                                            Button::new("pop-sub-login")
                                                .ghost()
                                                .xsmall()
                                                .label(if sub_auth_needed { "Log in…" } else { "Sign in / Switch" })
                                                .on_click(move |_, window, cx| {
                                                    if let Some(v) = view_login.upgrade() {
                                                        v.update(cx, |this, cx| {
                                                            this.launch_provider_login(provider, cx);
                                                            this.show_model_popover = false;
                                                        });
                                                    }
                                                    if let Some(pop) = pop_login.upgrade() {
                                                        pop.update(cx, |s, cx| s.dismiss(window, cx));
                                                    }
                                                }),
                                        ),
                                )
                                .child(if sub_models.is_empty() {
                                    div()
                                        .px_2()
                                        .py_2()
                                        .rounded(px(6.0))
                                        .bg(p.chip)
                                        .text_xs()
                                        .text_color(p.muted)
                                        .child(if sub_auth_needed {
                                            format!(
                                                "Sign in to {} to load your {} models.",
                                                provider.label(),
                                                provider.account_label()
                                            )
                                        } else {
                                            format!(
                                                "Using {}'s default model. Available subscription models appear automatically once a session starts.",
                                                provider.label()
                                            )
                                        })
                                        .into_any_element()
                                } else {
                                    v_flex()
                                        .id("pop-sub-model-list")
                                        .max_h(px(210.0))
                                        .overflow_y_scroll()
                                        .gap_0p5()
                                        .children(sub_models.iter().enumerate().map(|(i, m)| {
                                            let mid = m.id.clone();
                                            let selected = sub_selected.as_deref() == Some(m.id.as_str());
                                            let view_pick = view_sub.clone();
                                            let pop_pick = pop_state.clone();
                                            h_flex()
                                                .id(("pop-sub-model-row", i))
                                                .cursor_pointer()
                                                .px_2()
                                                .py_1p5()
                                                .gap_2()
                                                .items_center()
                                                .rounded(px(6.0))
                                                .when(selected, |d| d.bg(p.chip))
                                                .hover(|d| d.bg(p.chip))
                                                .on_click(move |_, window, cx| {
                                                    if let Some(v) = view_pick.upgrade() {
                                                        v.update(cx, |this, cx| {
                                                            this.select_subscription_model(
                                                                provider,
                                                                mid.clone(),
                                                                cx,
                                                            );
                                                            this.show_model_popover = false;
                                                        });
                                                    }
                                                    if let Some(pop) = pop_pick.upgrade() {
                                                        pop.update(cx, |s, cx| s.dismiss(window, cx));
                                                    }
                                                })
                                                .child(
                                                    v_flex()
                                                        .flex_1()
                                                        .min_w_0()
                                                        .child(
                                                            div()
                                                                .text_xs()
                                                                .font_weight(if selected {
                                                                    gpui_kit::FontWeight::SEMIBOLD
                                                                } else {
                                                                    gpui_kit::FontWeight::MEDIUM
                                                                })
                                                                .text_color(p.text)
                                                                .truncate()
                                                                .child(m.name.clone()),
                                                        )
                                                        .when_some(m.description.clone(), |c, desc| {
                                                            c.child(
                                                                div()
                                                                    .text_size(px(10.0))
                                                                    .text_color(p.muted)
                                                                    .truncate()
                                                                    .child(desc),
                                                            )
                                                        }),
                                                )
                                                .when(selected, |d| {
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
                    })
                    // Section 1: Local model selection (Entropy)
                    .when(!is_subscription, |col| {
                        col.child(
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
                                        let row_id_load = row.id.clone();
                                        let row_dot = if row.running {
                                            p.good
                                        } else if row.loading {
                                            p.accent
                                        } else if row.failed_error.is_some() {
                                            p.bad
                                        } else {
                                            p.muted.opacity(0.4)
                                        };
                                        let view_pick = view_models.clone();
                                        let view_load = view_models.clone();
                                        let pop_pick = pop_state.clone();
                                        let pop_load = pop_state.clone();
                                        let sub_text = if row.running {
                                            format!("{} · loaded", row.meta)
                                        } else if row.loading {
                                            let pct = (row.progress.unwrap_or(0.04) * 100.0).round() as u32;
                                            format!("{} · loading {pct}%…", row.meta)
                                        } else if let Some(err) = &row.failed_error {
                                            let short: String = err.chars().take(64).collect();
                                            format!("Failed: {short}")
                                        } else {
                                            row.meta.clone()
                                        };
                                        let sub_color = if row.failed_error.is_some() {
                                            p.bad
                                        } else {
                                            p.muted
                                        };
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
                                            .on_click(move |_, window, cx| {
                                                if let Some(v) = view_pick.upgrade() {
                                                    v.update(cx, |this, cx| {
                                                        this.select_model(row_id.clone(), cx);
                                                        this.show_model_popover = false;
                                                    });
                                                }
                                                if let Some(pop) = pop_pick.upgrade() {
                                                    pop.update(cx, |s, cx| s.dismiss(window, cx));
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
                                                        h_flex()
                                                            .gap_1p5()
                                                            .items_center()
                                                            .child(
                                                                div()
                                                                    .min_w_0()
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
                                                            .child(crate::learn::format_badge(
                                                                ("pop-model-fmt", i),
                                                                row.format,
                                                                p,
                                                            )),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_size(px(10.0))
                                                            .text_color(sub_color)
                                                            .truncate()
                                                            .child(sub_text),
                                                    ),
                                            )
                                            .when(!row.running && !row.loading, |d| {
                                                d.child(
                                                    Button::new(("pop-model-load", i))
                                                        .ghost()
                                                        .xsmall()
                                                        .label("Load")
                                                        .on_click(move |_, window, cx| {
                                                            cx.stop_propagation();
                                                            if let Some(v) = view_load.upgrade() {
                                                                v.update(cx, |this, cx| {
                                                                    this.select_model(row_id_load.clone(), cx);
                                                                    match this.backend.app.room_for(&row_id_load) {
                                                                        Ok(room) => {
                                                                            this.backend.spawn_load_model(
                                                                                row_id_load.clone(),
                                                                                room.unload,
                                                                            );
                                                                        }
                                                                        Err(e) => {
                                                                            this.blocks.push(ChatBlock::StatusNote {
                                                                                text: format!("Cannot load model: {e:#}"),
                                                                                is_error: true,
                                                                            });
                                                                        }
                                                                    }
                                                                    this.show_model_popover = false;
                                                                    cx.notify();
                                                                });
                                                            }
                                                            if let Some(pop) = pop_load.upgrade() {
                                                                pop.update(cx, |s, cx| s.dismiss(window, cx));
                                                            }
                                                        }),
                                                )
                                            })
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
                    })
                    // Section 2: Thinking / Reasoning level (local models)
                    .when(!is_subscription && has_selected, |col| {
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
        let projects = self.backend.app.settings.lock_or_recover().projects.clone();
        let prev = self.selected_project.clone();
        let next = if self
            .selected_project
            .as_ref()
            .is_none_or(|id| !projects.iter().any(|p| &p.id == id))
        {
            projects.first().map(|p| p.id.clone())
        } else {
            self.selected_project.clone()
        };
        if next != prev {
            self.stash_busy_acp_blocks();
            self.selected_project = next;
        }
        if self
            .filter_project
            .as_ref()
            .is_some_and(|id| !projects.iter().any(|p| &p.id == id))
        {
            self.filter_project = None;
            self.refresh_sidebar_search(cx);
        }
        if self.selected_project != prev {
            self.post_edit_check_override = None;
            self.draft_persistent_shell_override = None;
            self.git_panel = None;
            self.git_notice = None;
            self.git_status = None;
            self.git_branches.clear();
            self.draft_use_worktree = false;
            self.show_diff_drawer = false;
            self.diff_report = None;
            self.refresh_workspace_trust();
            self.refresh_skills();
            self.refresh_post_edit_check();
            self.refresh_persistent_shell();
            self.refresh_project_memory();
            self.refresh_workspace_files(cx);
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
