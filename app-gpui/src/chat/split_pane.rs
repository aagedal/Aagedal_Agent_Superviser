//! Single-window side-by-side Split Thread View (`⌘\`) so you can monitor or reference a
//! secondary thread (e.g. a background agent running in another worktree) while working in the
//! primary thread, with 1-click Swap and Open-in-full controls.

use super::*;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct SplitTurnItem {
    pub(super) is_user: bool,
    pub(super) text: String,
}

#[derive(Clone, Debug)]
pub(super) struct SplitThreadPane {
    pub(super) project_id: String,
    pub(super) project_name: String,
    pub(super) session_id: String,
    pub(super) engine: ChatEngine,
    pub(super) title: String,
    pub(super) worktree_branch: Option<String>,
    pub(super) turns: Vec<SplitTurnItem>,
    pub(super) loading: bool,
    pub(super) error: Option<String>,
}

/// Extracts compact user/assistant turn summaries from an Entropy `Chat` transcript.
pub(super) fn extract_split_turns_from_chat(chat: &Chat, max_turns: usize) -> Vec<SplitTurnItem> {
    let mut out = Vec::new();
    for msg in &chat.messages {
        let role = msg.get("role").and_then(|r| r.as_str()).unwrap_or("");
        let is_user = match role {
            "user" => true,
            "assistant" => false,
            _ => continue,
        };
        let text = match msg.get("content") {
            Some(Value::String(s)) => s.trim().to_string(),
            Some(Value::Array(parts)) => parts
                .iter()
                .filter_map(|p| {
                    if p.get("superviser_meta").and_then(|v| v.as_bool()) == Some(true) {
                        return None;
                    }
                    let ty = p.get("type").and_then(|t| t.as_str());
                    matches!(ty, Some("text" | "input_text"))
                        .then(|| p.get("text").and_then(|t| t.as_str()))
                        .flatten()
                })
                .collect::<Vec<_>>()
                .join("\n")
                .trim()
                .to_string(),
            _ => String::new(),
        };
        if text.is_empty() {
            continue;
        }
        out.push(SplitTurnItem { is_user, text });
    }
    if out.len() > max_turns {
        out.drain(..out.len() - max_turns);
    }
    out
}

/// Extracts compact user/assistant turns from cached GPUI `ChatBlock`s (used for live ACP/cloud threads).
pub(super) fn extract_split_turns_from_blocks(
    blocks: &[ChatBlock],
    max_turns: usize,
) -> Vec<SplitTurnItem> {
    let mut out = Vec::new();
    for b in blocks {
        match b {
            ChatBlock::User { text, .. } if !text.trim().is_empty() => out.push(SplitTurnItem {
                is_user: true,
                text: text.trim().to_string(),
            }),
            ChatBlock::Assistant { text, .. } if !text.trim().is_empty() => {
                out.push(SplitTurnItem {
                    is_user: false,
                    text: text.trim().to_string(),
                })
            }
            _ => {}
        }
    }
    if out.len() > max_turns {
        out.drain(..out.len() - max_turns);
    }
    out
}

impl ChatWindow {
    /// Toggles the side-by-side Split Thread View (`⌘\`). When opening, picks the most recent
    /// non-archived thread different from the active thread.
    pub(super) fn toggle_split_thread_view(&mut self, cx: &mut Context<Self>) {
        if self.split_thread_pane.is_some() {
            self.split_pane_gen = self.split_pane_gen.wrapping_add(1);
            self.split_thread_pane = None;
            cx.notify();
            return;
        }
        let candidate = self
            .mru_sessions
            .iter()
            .find_map(|(pid, sid, eng)| {
                let is_active = self.selected_project.as_deref() == Some(pid.as_str())
                    && self.active_session.as_deref() == Some(sid.as_str());
                if is_active || self.is_archived(pid, sid) {
                    return None;
                }
                self.sessions
                    .iter()
                    .find(|s| &s.project_id == pid && &s.id == sid && s.engine == *eng)
                    .cloned()
            })
            .or_else(|| {
                self.sessions
                    .iter()
                    .find(|s| {
                        !(self.selected_project.as_deref() == Some(s.project_id.as_str())
                            && self.active_session.as_deref() == Some(s.id.as_str()))
                            && !self.is_archived(&s.project_id, &s.id)
                    })
                    .cloned()
            });
        let Some(meta) = candidate else {
            self.show_toast(
                "Need at least two active threads to open Split Thread View.".into(),
                None,
                cx,
            );
            return;
        };
        self.open_thread_in_split(&meta, cx);
    }

    /// Opens `meta` in the secondary side-by-side split pane and loads its recent transcript.
    pub(super) fn open_thread_in_split(&mut self, meta: &SessionMeta, cx: &mut Context<Self>) {
        self.split_pane_gen = self.split_pane_gen.wrapping_add(1);
        let title = self.display_session_title(meta);
        let cached_turns = self
            .acp_live_blocks
            .get(&(meta.project_id.clone(), meta.id.clone()))
            .or_else(|| {
                self.session_snapshot_cache
                    .get(&(
                        meta.project_id.clone(),
                        meta.id.clone(),
                        meta.engine.harness_key(),
                    ))
                    .map(|s| &s.blocks)
            })
            .map(|b| extract_split_turns_from_blocks(b, 24));
        self.split_thread_pane = Some(SplitThreadPane {
            project_id: meta.project_id.clone(),
            project_name: meta.project_name.clone(),
            session_id: meta.id.clone(),
            engine: meta.engine,
            title,
            worktree_branch: meta.worktree_branch.clone(),
            turns: cached_turns.clone().unwrap_or_default(),
            loading: meta.engine == ChatEngine::Builtin && cached_turns.is_none(),
            error: None,
        });
        if meta.engine == ChatEngine::Builtin {
            self.refresh_split_thread_pane(cx);
        } else {
            cx.notify();
        }
    }

    /// Coalesces high-frequency ACP streaming updates for the secondary split pane through
    /// `schedule_stream_notify` (~30fps) instead of rebuilding turns and repainting on every delta.
    pub(super) fn schedule_split_pane_refresh(&mut self, cx: &mut Context<Self>) {
        if self
            .split_thread_pane
            .as_ref()
            .is_some_and(|p| p.engine != ChatEngine::Builtin)
        {
            self.split_pane_refresh_pending = true;
            self.schedule_stream_notify(cx);
        }
    }

    /// Rebuilds the split pane's turns from cached ACP/live blocks in place (invoked from the
    /// coalesced `schedule_stream_notify` tick).
    pub(super) fn sync_split_pane_from_live_blocks(&mut self) {
        let Some(pane) = self.split_thread_pane.as_mut() else {
            return;
        };
        if pane.engine == ChatEngine::Builtin {
            return;
        }
        let pid = pane.project_id.clone();
        let sid = pane.session_id.clone();
        let eng = pane.engine;
        let live = self.acp_live_blocks.get(&(pid.clone(), sid.clone()));
        let cached = self
            .session_snapshot_cache
            .get(&(pid, sid, eng.harness_key()))
            .map(|s| &s.blocks);
        if let Some(blocks) = live.or(cached) {
            pane.turns = extract_split_turns_from_blocks(blocks, 24);
        }
        pane.loading = false;
    }

    /// Reloads the split pane's transcript from disk (for Builtin threads) or cached live blocks.
    pub(super) fn refresh_split_thread_pane(&mut self, cx: &mut Context<Self>) {
        self.split_pane_refresh_pending = false;
        let Some(pane) = self.split_thread_pane.as_mut() else {
            return;
        };
        let pid = pane.project_id.clone();
        let sid = pane.session_id.clone();
        let eng = pane.engine;
        if eng != ChatEngine::Builtin {
            self.sync_split_pane_from_live_blocks();
            cx.notify();
            return;
        }
        pane.loading = true;
        pane.error = None;
        self.split_pane_gen = self.split_pane_gen.wrapping_add(1);
        let mine = self.split_pane_gen;
        let data_dir = self.backend.app.paths.data.clone();
        let pid_bg = pid.clone();
        let sid_bg = sid.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let res = tokio::task::spawn_blocking(move || {
                let store = entropy::ChatStore::in_data_dir(&data_dir);
                store
                    .load(&pid_bg, &sid_bg)
                    .map(|chat| extract_split_turns_from_chat(&chat, 24))
                    .map_err(|e| format!("{e:#}"))
            })
            .await
            .map_err(|e| format!("{e}"))
            .and_then(|r| r);
            let _ = tx.send(res);
        });
        cx.spawn(async move |this, cx| {
            let Ok(res) = rx.await else { return };
            let _ = this.update(cx, |this, cx| {
                if this.split_pane_gen != mine {
                    return;
                }
                if let Some(pane) = this.split_thread_pane.as_mut()
                    && pane.project_id == pid
                    && pane.session_id == sid
                    && pane.engine == ChatEngine::Builtin
                {
                    pane.loading = false;
                    match res {
                        Ok(turns) => {
                            pane.turns = turns;
                            pane.error = None;
                        }
                        Err(err) => {
                            pane.error = Some(err);
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// Swaps the primary thread and the split thread pane cleanly in place.
    pub(super) fn swap_split_thread_pane(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(split) = self.split_thread_pane.clone() else {
            return;
        };
        let prev_meta = self
            .selected_project
            .as_deref()
            .zip(self.active_session.as_deref())
            .and_then(|(pid, sid)| {
                self.sessions
                    .iter()
                    .find(|s| s.project_id == pid && s.id == sid && s.engine == self.engine)
                    .cloned()
            });
        self.open_session(split.project_id, split.session_id, split.engine, window, cx);
        if let Some(prev) = prev_meta {
            self.open_thread_in_split(&prev, cx);
        } else {
            self.split_thread_pane = None;
            cx.notify();
        }
    }

    /// Renders the secondary side-by-side Split Thread Pane inside the chat canvas.
    pub(super) fn render_split_thread_pane(
        &self,
        pane: &SplitThreadPane,
        p: crate::theme::Palette,
        is_dark: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let live_title = self
            .sessions
            .iter()
            .find(|s| {
                s.project_id == pane.project_id
                    && s.id == pane.session_id
                    && s.engine == pane.engine
            })
            .map(|s| self.display_session_title(s))
            .unwrap_or_else(|| pane.title.clone());
        let is_busy = self.working_since_by_session.contains_key(&pane.session_id);
        let mono_font = crate::design::font::mono();
        let (badge_bg, badge_fg) = project_badge_colors(&pane.project_id, is_dark);
        let monogram = project_monogram(&pane.project_name);
        let pid_open = pane.project_id.clone();
        let sid_open = pane.session_id.clone();
        let eng_open = pane.engine;

        v_flex()
            .w(px(390.0))
            .flex_shrink_0()
            .h_full()
            .min_h_0()
            .bg(if is_dark { p.bg } else { p.surface_subtle })
            .border_l_1()
            .border_color(p.line.opacity(0.75))
            // Calm split-pane header
            .child(
                h_flex()
                    .w_full()
                    .h(px(36.0))
                    .flex_shrink_0()
                    .px_2p5()
                    .gap_1p5()
                    .items_center()
                    .justify_between()
                    .border_b_1()
                    .border_color(p.line.opacity(0.65))
                    .child(
                        h_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_1p5()
                            .items_center()
                            .child(
                                h_flex()
                                    .size(px(16.0))
                                    .flex_shrink_0()
                                    .rounded(crate::design::radius::XS)
                                    .items_center()
                                    .justify_center()
                                    .bg(badge_bg)
                                    .text_color(badge_fg)
                                    .text_size(px(8.0))
                                    .font_weight(gpui_kit::FontWeight::BOLD)
                                    .child(monogram),
                            )
                            .when(is_busy, |row| {
                                row.child(
                                    div()
                                        .size(px(6.0))
                                        .flex_shrink_0()
                                        .rounded_full()
                                        .bg(p.accent),
                                )
                            })
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_xs()
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .text_color(p.text)
                                    .truncate()
                                    .child(live_title),
                            )
                            .when_some(pane.worktree_branch.clone(), |row, br| {
                                let short = br.strip_prefix("as/").unwrap_or(&br).to_string();
                                row.child(
                                    div()
                                        .flex_shrink_0()
                                        .max_w(px(74.0))
                                        .px_1()
                                        .rounded(crate::design::radius::XS)
                                        .bg(p.accent.opacity(0.12))
                                        .font_family(mono_font)
                                        .text_size(px(9.5))
                                        .text_color(p.accent)
                                        .truncate()
                                        .child(short),
                                )
                            }),
                    )
                    .child(
                        h_flex()
                            .flex_shrink_0()
                            .gap_0p5()
                            .items_center()
                            .child(
                                Button::new("split-pane-swap")
                                    .ghost()
                                    .xsmall()
                                    .label("Swap")
                                    .tooltip("Swap primary and split threads")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.swap_split_thread_pane(window, cx);
                                    })),
                            )
                            .child(
                                Button::new("split-pane-open-full")
                                    .ghost()
                                    .xsmall()
                                    .icon(IconName::Maximize2)
                                    .tooltip("Open this thread in primary pane")
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.split_pane_gen = this.split_pane_gen.wrapping_add(1);
                                        this.split_thread_pane = None;
                                        this.open_session(
                                            pid_open.clone(),
                                            sid_open.clone(),
                                            eng_open,
                                            window,
                                            cx,
                                        );
                                    })),
                            )
                            .child(
                                Button::new("split-pane-refresh")
                                    .ghost()
                                    .xsmall()
                                    .icon(IconName::RefreshCw)
                                    .tooltip("Refresh split transcript")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.refresh_split_thread_pane(cx);
                                    })),
                            )
                            .child(
                                Button::new("split-pane-close")
                                    .ghost()
                                    .xsmall()
                                    .icon(IconName::Close)
                                    .tooltip("Close split view (⌘\\)")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.split_pane_gen = this.split_pane_gen.wrapping_add(1);
                                        this.split_thread_pane = None;
                                        cx.notify();
                                    })),
                            ),
                    ),
            )
            // Scrollable transcript
            .child(
                div()
                    .id("split-thread-scroll")
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .overflow_y_scroll()
                    .p_3()
                    .child(
                        v_flex()
                            .w_full()
                            .gap_2p5()
                            .when(pane.loading, |col| {
                                col.child(
                                    div()
                                        .text_xs()
                                        .text_color(p.muted)
                                        .child("Loading thread…"),
                                )
                            })
                            .when_some(pane.error.clone(), |col, err| {
                                col.child(div().text_xs().text_color(p.bad).child(err))
                            })
                            .when(
                                !pane.loading && pane.error.is_none() && pane.turns.is_empty(),
                                |col| {
                                    col.child(
                                        div()
                                            .text_xs()
                                            .text_color(p.muted)
                                            .child("No messages cached yet — click Swap or Open to view live."),
                                    )
                                },
                            )
                            .children(pane.turns.iter().enumerate().map(|(ti, turn)| {
                                if turn.is_user {
                                    div()
                                        .w_full()
                                        .px_2p5()
                                        .py_1p5()
                                        .rounded(crate::design::radius::MD)
                                        .bg(p.user_bubble_bg)
                                        .border_1()
                                        .border_color(p.user_bubble_border)
                                        .text_xs()
                                        .text_color(p.user_bubble_text)
                                        .child(turn.text.clone())
                                        .into_any_element()
                                } else {
                                    div()
                                        .w_full()
                                        .text_xs()
                                        .text_color(p.text)
                                        .child(
                                            TextView::markdown(
                                                ("split-md", ti),
                                                turn.text.clone(),
                                            )
                                            .selectable(true),
                                        )
                                        .into_any_element()
                                }
                            })),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_bounded_turns_from_blocks() {
        let blocks = vec![
            ChatBlock::User {
                key: Some("u1".into()),
                text: "First prompt".into(),
                images: Vec::new(),
                msg_index: Some(0),
                steered: false,
            },
            ChatBlock::Assistant {
                id: 2,
                key: "a1".into(),
                raw_text: "First reply".into(),
                text: "First reply".into(),
                guard_notes: Vec::new(),
                msg_index: Some(1),
            },
            ChatBlock::StatusNote {
                text: "ignored".into(),
                is_error: false,
            },
        ];
        let turns = extract_split_turns_from_blocks(&blocks, 10);
        assert_eq!(
            turns,
            vec![
                SplitTurnItem {
                    is_user: true,
                    text: "First prompt".into(),
                },
                SplitTurnItem {
                    is_user: false,
                    text: "First reply".into(),
                },
            ]
        );
    }
}
