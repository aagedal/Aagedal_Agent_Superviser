//! @file workspace autocomplete, follow-up queue, rewind checkpoints, diff drawer, and find.

use super::*;

#[derive(Clone)]
pub(super) enum AtMentionItem {
    Context {
        token: &'static str,
        desc: &'static str,
    },
    Skill(Skill),
    Thread(ReferencedThread),
    File(String),
}

impl ChatWindow {
    // --- @file / @context / @thread fuzzy workspace autocomplete ---

    /// Refreshes the `@file` workspace index only when the selected project or effective worktree
    /// root actually changed (avoiding redundant full-tree walks when switching threads within the
    /// same project/worktree).
    pub(super) fn refresh_workspace_files_if_needed(&mut self, cx: &mut Context<Self>) {
        let Some(pid) = self.selected_project.as_deref() else {
            self.refresh_workspace_files(cx);
            return;
        };
        let Some(main_root) = self.project_root() else {
            return;
        };
        if self.workspace_files_loaded
            && self.workspace_files_project.as_deref() == Some(pid)
            && self.workspace_files_root.as_deref() == Some(main_root.as_path())
        {
            return;
        }
        self.refresh_workspace_files(cx);
    }

    pub(super) fn refresh_workspace_files(&mut self, cx: &mut Context<Self>) {
        self.workspace_files_gen += 1;
        let mine = self.workspace_files_gen;
        let Some(pid) = self.selected_project.clone() else {
            self.workspace_files.clear();
            self.workspace_files_project = None;
            self.workspace_files_root = None;
            self.workspace_files_loaded = false;
            self.project_apps.clear();
            return;
        };
        let Some(main_root) = self.project_root() else {
            return;
        };
        self.refresh_project_apps(cx);
        if self.workspace_files_project.as_deref() != Some(pid.as_str())
            || self.workspace_files_root.as_deref() != Some(main_root.as_path())
        {
            self.workspace_files.clear();
            self.workspace_files_loaded = false;
        }
        self.workspace_files_project = Some(pid.clone());
        self.workspace_files_root = Some(main_root.clone());
        let expected_root = main_root.clone();
        let proj_hidden = self
            .backend
            .app
            .project(&pid)
            .map(|p| p.hidden_paths)
            .unwrap_or_default();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let indexed = tokio::task::spawn_blocking(move || {
                let mut hidden_paths =
                    superviser_backend::agent::load_project_entropy_config(&main_root)
                        .config
                        .permissions
                        .hidden_paths;
                for rule in proj_hidden {
                    if !hidden_paths.contains(&rule) {
                        hidden_paths.push(rule);
                    }
                }
                let mut files = entropy::files::index_workspace_files(&main_root);
                if !hidden_paths.is_empty() {
                    files.retain(|rel| {
                        superviser_core::project::matching_path_rule(rel, &hidden_paths).is_none()
                    });
                }
                files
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
                    && this.workspace_files_root.as_deref() == Some(expected_root.as_path())
                {
                    this.workspace_files = files;
                    this.workspace_files_loaded = true;
                    if this.is_right_dock_visible()
                        && this.active_right_dock_tab() == file_viewer::RightDockTab::Preview
                    {
                        this.maybe_auto_open_index_preview(cx);
                    }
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
            || self.selected_project.is_none()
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

    pub(super) fn at_mention_matches(&self, token: &str) -> Vec<AtMentionItem> {
        let q = token.strip_prefix('@').unwrap_or(token).trim();
        let q_lower = q.to_ascii_lowercase();
        let mut out: Vec<AtMentionItem> = Vec::new();

        const SPECIAL_CONTEXTS: &[(&str, &str)] = &[
            ("diff", "Unstaged working-tree git diff"),
            ("staged", "Staged git diff (--cached)"),
            ("problems", "Cached LSP diagnostics & errors"),
            ("git:HEAD", "Latest commit patch (or @git:<ref>)"),
        ];
        for &(tok, desc) in SPECIAL_CONTEXTS {
            if q_lower.is_empty()
                || tok.to_ascii_lowercase().contains(&q_lower)
                || desc.to_ascii_lowercase().contains(&q_lower)
            {
                out.push(AtMentionItem::Context { token: tok, desc });
            }
        }

        // Skills via `@<skill>` or `@skill:<name>`
        let skill_q = q_lower
            .strip_prefix("skill:")
            .or_else(|| q_lower.strip_prefix("skill"))
            .map(str::trim)
            .unwrap_or(q_lower.as_str());
        let mut added_skills = 0usize;
        for skill in &self.skills {
            if added_skills >= 3 {
                break;
            }
            let hay = format!("{} {}", skill.name, skill.description).to_ascii_lowercase();
            if skill_q.is_empty() || hay.contains(skill_q) {
                out.push(AtMentionItem::Skill(skill.clone()));
                added_skills += 1;
            }
        }

        // Workspace files (fuzzy match via entropy)
        if !self.workspace_files.is_empty() {
            let file_limit = if q_lower.is_empty() { 5 } else { 7 };
            for path in entropy::files::match_files(&self.workspace_files, q, file_limit) {
                out.push(AtMentionItem::File(path));
            }
        }

        // Recent threads for cross-thread `@thread` referencing
        let thread_q = q_lower
            .strip_prefix("thread:")
            .or_else(|| q_lower.strip_prefix("thread"))
            .map(str::trim)
            .unwrap_or(q_lower.as_str());
        let include_threads = q_lower.is_empty()
            || q_lower.starts_with("thread")
            || out.len() < 8;
        if include_threads {
            let mut added_threads = 0usize;
            for s in &self.sessions {
                if added_threads >= 3 {
                    break;
                }
                if self.is_archived(&s.project_id, &s.id) {
                    continue;
                }
                if self.active_session.as_deref() == Some(s.id.as_str())
                    && self.selected_project.as_deref() == Some(s.project_id.as_str())
                {
                    continue;
                }
                let title = self.display_session_title(s);
                let hay = format!("{} {}", title, s.project_name).to_ascii_lowercase();
                if !thread_q.is_empty() && !hay.contains(thread_q) {
                    continue;
                }
                out.push(AtMentionItem::Thread(ReferencedThread {
                    project_id: s.project_id.clone(),
                    project_name: s.project_name.clone(),
                    session_id: s.id.clone(),
                    title,
                    harness: s.engine.harness_key().to_string(),
                    worktree_branch: s.worktree_branch.clone(),
                }));
                added_threads += 1;
            }
        }

        out.truncate(10);
        out
    }

    pub(super) fn apply_at_mention(
        &mut self,
        start_byte: usize,
        item: AtMentionItem,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let current = self.composer.read(cx).value().to_string();
        match item {
            AtMentionItem::Context { token, .. } => {
                if start_byte <= current.len() && current.is_char_boundary(start_byte) {
                    let replaced = format!("{}@{} ", &current[..start_byte], token);
                    self.composer
                        .update(cx, |s, cx| s.set_value(replaced, window, cx));
                }
            }
            AtMentionItem::File(path) => {
                if start_byte <= current.len() && current.is_char_boundary(start_byte) {
                    let replaced = format!("{}@{} ", &current[..start_byte], path);
                    self.composer
                        .update(cx, |s, cx| s.set_value(replaced, window, cx));
                }
            }
            AtMentionItem::Skill(skill) => {
                if start_byte <= current.len() && current.is_char_boundary(start_byte) {
                    let trimmed_prefix = current[..start_byte].to_string();
                    self.composer
                        .update(cx, |s, cx| s.set_value(trimmed_prefix, window, cx));
                }
                self.active_skill = Some(skill);
            }
            AtMentionItem::Thread(thread) => {
                if start_byte <= current.len() && current.is_char_boundary(start_byte) {
                    let trimmed_prefix = current[..start_byte].to_string();
                    self.composer
                        .update(cx, |s, cx| s.set_value(trimmed_prefix, window, cx));
                }
                self.attach_referenced_thread(thread, cx);
            }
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
        let matches = self.at_mention_matches(token);
        if matches.is_empty() {
            return None;
        }
        let is_dark = cx.theme().mode == ThemeMode::Dark;
        let selected = self.at_file_selected.min(matches.len().saturating_sub(1));
        Some(
            v_flex()
                .flex_shrink_0()
                .mx_4()
                .mb_1()
                .p_1p5()
                .gap_0p5()
                .rounded(crate::design::radius::LG)
                .bg(p.panel)
                .shadow(crate::design::shadow::popover(is_dark))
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
                                .child("Reference context, skill, file, or thread"),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(p.muted)
                                .child("↑/↓ select · Tab/↵ insert · Esc dismiss"),
                        ),
                )
                .children(matches.into_iter().enumerate().map(|(i, item)| {
                    let is_sel = i == selected;
                    let chosen = item.clone();
                    let (badge, primary, secondary, is_mono) = match &item {
                        AtMentionItem::Context { token, desc } => (
                            "Context",
                            format!("@{token}"),
                            Some((*desc).to_string()),
                            true,
                        ),
                        AtMentionItem::Skill(skill) => (
                            "Skill",
                            format!("@{}", skill.name),
                            (!skill.description.is_empty()).then(|| skill.description.clone()),
                            true,
                        ),
                        AtMentionItem::File(path) => (
                            "File",
                            format!("@{path}"),
                            None,
                            true,
                        ),
                        AtMentionItem::Thread(t) => (
                            "Thread",
                            t.title.clone(),
                            Some(t.project_name.clone()),
                            false,
                        ),
                    };
                    h_flex()
                        .id(("at-file-item", i))
                        .cursor_pointer()
                        .px_2()
                        .py_1()
                        .gap_2()
                        .items_center()
                        .rounded(crate::design::radius::SM)
                        .bg(if is_sel { p.accent.opacity(0.14) } else { p.panel })
                        .hover(move |d| d.bg(p.hover))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.apply_at_mention(start_byte, chosen.clone(), window, cx);
                        }))
                        .child(
                            div()
                                .flex_shrink_0()
                                .px_1p5()
                                .py(px(1.0))
                                .rounded(crate::design::radius::XS)
                                .bg(p.chip)
                                .text_size(px(10.0))
                                .font_weight(gpui_kit::FontWeight::MEDIUM)
                                .text_color(p.muted)
                                .child(badge),
                        )
                        .child(
                            div()
                                .min_w_0()
                                .when(secondary.is_none(), |d| d.flex_1())
                                .text_xs()
                                .when(is_mono, |d| d.font_family(crate::design::font::MONO))
                                .font_weight(if is_sel {
                                    gpui_kit::FontWeight::SEMIBOLD
                                } else {
                                    gpui_kit::FontWeight::MEDIUM
                                })
                                .text_color(if is_sel { p.accent } else { p.text })
                                .truncate()
                                .child(primary),
                        )
                        .when_some(secondary, |row, desc| {
                            row.child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_xs()
                                    .text_color(p.muted)
                                    .truncate()
                                    .child(desc),
                            )
                        })
                })),
        )
    }

    // --- Follow-up queue (distinct from mid-turn steering) ---

    pub(super) fn queue_followup_current(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let raw = self.composer.read(cx).value().trim().to_string();
        if raw.is_empty()
            && self.pending_images.is_empty()
            && self.pending_pasted_texts.is_empty()
            && self.pending_quotes.is_empty()
            && self.active_skill.is_none()
        {
            return;
        }
        let model_id = if let Some(provider) = self.engine.subscription() {
            self.resolved_cloud_model(provider)
                .map(|r| r.raw_model_id)
                .or_else(|| self.provider_selected_model.get(&provider).cloned())
                .unwrap_or_default()
        } else {
            let Some(mid) = self.selected_model.clone() else {
                return;
            };
            mid
        };
        let active_skill = self.active_skill.take();
        let (display_text, prompt_text) = if let Some(skill) = active_skill.as_ref() {
            let display = if raw.is_empty() {
                format!("/{}", skill.name)
            } else {
                format!("/{} {raw}", skill.name)
            };
            let prompt = skills::format_skill_prompt(skill, &raw);
            (display, prompt)
        } else {
            (raw.clone(), raw.clone())
        };
        let images = std::mem::take(&mut self.pending_images);
        let referenced_threads = std::mem::take(&mut self.pending_referenced_threads);
        let pasted_texts = std::mem::take(&mut self.pending_pasted_texts);
        let quotes = std::mem::take(&mut self.pending_quotes);
        let secrets = std::mem::take(&mut self.pending_secrets);
        let (display_text, prompt_text) =
            side_chat::prepend_assistant_quotes(&display_text, &prompt_text, &quotes);
        let (display_text, prompt_text) =
            composer_ux::append_pasted_attachments(&display_text, &prompt_text, &pasted_texts);
        let (display_text, prompt_text) =
            composer_ux::append_secret_markers(&display_text, &prompt_text, &secrets);
        self.composer
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.attach_notice = None;
        self.queue_paused = false;
        self.queued_followups.push(QueuedFollowup {
            raw_text: raw,
            display_text,
            prompt_text,
            images,
            referenced_threads,
            pasted_texts,
            quotes,
            secrets,
            active_skill,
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
                            .text_color(if paused || !self.busy { p.warn } else { p.accent })
                            .child(if paused {
                                format!("Queued follow-ups ({count}) — paused after stop")
                            } else if !self.busy {
                                format!("Queued follow-ups ({count}) — ready to send")
                            } else {
                                format!("Queued follow-ups ({count}) — will run after this turn")
                            }),
                    )
                    .child(
                        h_flex()
                            .gap_1()
                            .when(!self.busy, |row| {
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
                                                this.queued_dispatch_secrets = Some(next.secrets);
                                                if !this.send_or_prompt_room(
                                                    next.raw_text,
                                                    next.display_text,
                                                    next.prompt_text,
                                                    next.images,
                                                    next.referenced_threads,
                                                    next.pasted_texts,
                                                    next.quotes,
                                                    next.active_skill,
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
                                    if this.queued_followups.is_empty() {
                                        this.queue_paused = false;
                                    }
                                    let restored_text = if popped.pasted_texts.is_empty()
                                        && popped.quotes.is_empty()
                                    {
                                        if !popped.raw_text.is_empty() {
                                            popped.raw_text
                                        } else {
                                            popped.display_text
                                        }
                                    } else {
                                        popped.raw_text
                                    };
                                    this.composer.update(cx, |s, cx| {
                                        s.set_value(restored_text, window, cx)
                                    });
                                    this.pending_images = popped.images;
                                    this.pending_referenced_threads = popped.referenced_threads;
                                    this.pending_pasted_texts = popped.pasted_texts;
                                    this.pending_quotes = popped.quotes;
                                    this.active_skill = popped.active_skill;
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
        if self.chat_mode.is_plan() {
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
        self.invalidate_session_snapshot(&sid);
        self.checkpoint_busy = true;
        cx.notify();
        let mine = self.chat_gen;
        let app = self.backend.app.clone();
        let sid_done = sid.clone();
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
                this.invalidate_session_snapshot(&sid_done);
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
        if self.chat_mode.is_plan() {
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
        self.invalidate_session_snapshot(&sid);
        self.checkpoint_busy = true;
        cx.notify();
        let mine = self.chat_gen;
        let app = self.backend.app.clone();
        let sid_done = sid.clone();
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
                this.invalidate_session_snapshot(&sid_done);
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
        self.rewind_to_checkpoint_with_draft(msg_index, restore_code, branch_chat, None, window, cx);
    }

    pub(super) fn rewind_to_checkpoint_with_draft(
        &mut self,
        msg_index: usize,
        restore_code: bool,
        branch_chat: bool,
        initial_draft: Option<String>,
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
        self.invalidate_session_snapshot(&sid);
        if restore_code {
            let Some(root) = self.project_root() else {
                return;
            };
            self.invalidate_session_snapshot(&sid);
        self.checkpoint_busy = true;
            cx.notify();
            let mine = self.chat_gen;
            let app = self.backend.app.clone();
            let sid_done = sid.clone();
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
                    this.invalidate_session_snapshot(&sid_done);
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
                                    if let Some(draft) = initial_draft {
                                        this.stash_current_composer_if_non_empty(cx);
                                        this.prompt_history_idx = None;
                                        this.prompt_history_draft = None;
                                        this.composer.update(cx, |s, cx| {
                                            s.set_value(draft, window, cx);
                                            s.focus(window, cx);
                                        });
                                        this.show_toast(
                                            "Rewound & loaded prompt into composer.".into(),
                                            None,
                                            cx,
                                        );
                                    }
                                    cx.notify();
                                } else {
                                    this.fork_at_with_draft(msg_index, initial_draft, window, cx);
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
                if let Some(draft) = initial_draft {
                    self.stash_current_composer_if_non_empty(cx);
                    self.prompt_history_idx = None;
                    self.prompt_history_draft = None;
                    self.composer.update(cx, |s, cx| {
                        s.set_value(draft, window, cx);
                        s.focus(window, cx);
                    });
                    self.show_toast(
                        "Branched from here & loaded prompt into composer.".into(),
                        None,
                        cx,
                    );
                }
                cx.notify();
            } else {
                self.fork_at_with_draft(msg_index, initial_draft, window, cx);
            }
        }
    }

    // --- Multi-scope Diff Review Drawer (Working Tree vs This Chat) ---

    pub(super) fn toggle_diff_drawer(&mut self, scope: Option<DiffScope>, cx: &mut Context<Self>) {
        if self.chat_mode.is_desk() {
            if scope.is_some() {
                self.chat_mode = ChatMode::Build;
                self.pause_desk_audio();
            } else {
                return;
            }
        }
        if let Some(sc) = scope {
            self.diff_scope = sc;
            self.show_diff_drawer = true;
            self.right_dock_tab = file_viewer::RightDockTab::Diff;
            self.show_desk_drawer = false;
            self.subagent_full_view = false;
            self.refresh_diff_drawer(cx);
            cx.notify();
            return;
        }
        if self.is_right_dock_visible()
            && self.active_right_dock_tab() == file_viewer::RightDockTab::Diff
        {
            self.show_diff_drawer = false;
            self.show_info_panel = false;
            self.show_files_viewer = false;
            self.show_preview_panel = false;
            self.show_side_chat = false;
            self.inspected_subagent = None;
            cx.notify();
            return;
        }
        self.show_diff_drawer = true;
        self.right_dock_tab = file_viewer::RightDockTab::Diff;
        self.show_desk_drawer = false;
        self.subagent_full_view = false;
        self.refresh_diff_drawer(cx);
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
        let proj_hidden = pid
            .as_deref()
            .and_then(|id| self.backend.app.project(id))
            .map(|p| p.hidden_paths)
            .unwrap_or_default();
        self.diff_gen += 1;
        let mine = self.diff_gen;
        self.diff_loading = true;
        self.diff_error = None;
        cx.notify();

        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let root_for_cfg = root.clone();
            let hidden_paths = tokio::task::spawn_blocking(move || {
                let mut rules =
                    superviser_backend::agent::load_project_entropy_config(&root_for_cfg)
                        .config
                        .permissions
                        .hidden_paths;
                for rule in proj_hidden {
                    if !rules.contains(&rule) {
                        rules.push(rule);
                    }
                }
                rules
            })
            .await
            .unwrap_or_default();

            let res: Result<DiffReport, String> = match scope {
                DiffScope::WorkingTree => git::working_tree_diff(&root)
                    .await
                    .map(|mut report| {
                        if !hidden_paths.is_empty() {
                            report.files.retain(|f| {
                                superviser_core::project::matching_path_rule(&f.path, &hidden_paths)
                                    .is_none()
                            });
                            report.total_added = report.files.iter().map(|f| f.added).sum();
                            report.total_removed = report.files.iter().map(|f| f.removed).sum();
                        }
                        report
                    })
                    .map_err(|e| format!("{e:#}")),
                DiffScope::ThisChat => match (pid, sid) {
                    (Some(p), Some(s)) => {
                        tokio::task::spawn_blocking(move || {
                            checkpoints.diff_since_chat_start_filtered(&root, &p, &s, &hidden_paths)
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
                DiffScope::Turn(turn_msg_idx) => match (pid, sid) {
                    (Some(p), Some(s)) => {
                        tokio::task::spawn_blocking(move || {
                            checkpoints.diff_for_turn_filtered(
                                &root,
                                &p,
                                &s,
                                turn_msg_idx,
                                &hidden_paths,
                            )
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
                        this.diff_expanded_context.clear();
                        this.diff_expanded_files
                            .retain(|path| report.files.iter().any(|f| &f.path == path));
                        if this.diff_expanded_files.is_empty()
                            && report.files.len() <= 6
                            && let Some(first) = report.files.first()
                        {
                            this.diff_expanded_files.insert(first.path.clone());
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

    /// Opens the Diff Review Drawer directly focused on `path`.
    pub(super) fn open_diff_drawer_for_file(&mut self, path: String, cx: &mut Context<Self>) {
        self.diff_expanded_files.insert(path);
        self.show_diff_drawer = true;
        self.right_dock_tab = file_viewer::RightDockTab::Diff;
        self.show_desk_drawer = false;
        self.subagent_full_view = false;
        self.refresh_diff_drawer(cx);
        cx.notify();
    }

    #[cfg(test)]
    pub(super) fn diff_drawer_width_bounds(viewport_w: f32) -> (f32, f32) {
        Self::diff_drawer_width_bounds_for(viewport_w, 308.0)
    }

    pub(super) fn diff_drawer_width_bounds_for(viewport_w: f32, sidebar_w: f32) -> (f32, f32) {
        // Reserve room for the active sidebar (308px when open, 0 when collapsed) plus a
        // comfortable chat column (~352px+, 660px total when sidebar is open) so opening
        // Diff/Desk on the default 1080px window leaves a usable composer without cramping.
        let max_w = (viewport_w - sidebar_w - 352.0).clamp(260.0, 820.0);
        let min_w = 240.0_f32.min(max_w);
        (min_w, max_w)
    }

    pub(super) fn active_drawer_width_bounds(&self, viewport_w: f32) -> (f32, f32) {
        let sidebar_w = if self.sidebar_collapsed {
            0.0
        } else {
            self.sidebar_width
        };
        let split_w = if self.split_thread_pane.is_some() {
            390.0
        } else {
            0.0
        };
        Self::diff_drawer_width_bounds_for(viewport_w, sidebar_w + split_w)
    }

    /// Renders the Diff Review tab content inside the unified right-hand Workspace Dock.
    pub(super) fn render_diff_drawer_body(
        &self,
        p: crate::theme::Palette,
        _window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let is_dark = cx.theme().mode == ThemeMode::Dark;
        let scope = self.diff_scope;
        let report = self.diff_report.as_ref();
        let filter_query = self.diff_filter_input.read(cx).value().trim().to_lowercase();
        let visible_files: Vec<&git::DiffFile> = report
            .map(|r| {
                r.files
                    .iter()
                    .filter(|f| {
                        filter_query.is_empty()
                            || f.path.to_lowercase().contains(&filter_query)
                    })
                    .collect()
            })
            .unwrap_or_default();
        let total_files = report.map_or(0, |r| r.files.len());
        let any_expanded = visible_files
            .iter()
            .any(|f| self.diff_expanded_files.contains(&f.path));
        let visible_paths_for_toggle: Vec<String> =
            visible_files.iter().map(|f| f.path.clone()).collect();
        let modified_blue = p.info;
        let ed_lbl = self.effective_editor_label();

        v_flex()
            .size_full()
            .min_w_0()
            .min_h_0()
            .bg(p.panel)
            // Compact T3-style top bar: scope switcher + diff summary + icon controls
            .child(
                        v_flex()
                            .flex_shrink_0()
                            .px_3()
                            .py_2()
                            .gap_1p5()
                            .bg(p.panel)
                            .border_b_1()
                            .border_color(p.line.opacity(0.7))
                            .child(
                                h_flex()
                                    .w_full()
                                    .justify_between()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        h_flex()
                                            .min_w_0()
                                            .gap_2()
                                            .items_center()
                                            .child(
                                                h_flex()
                                                    .flex_shrink_0()
                                                    .p_0p5()
                                                    .gap_0p5()
                                                    .items_center()
                                                    .rounded(crate::design::radius::SM)
                                                    .bg(p.chip)
                                                    .child({
                                                        let btn = Button::new("diff-scope-wt")
                                                            .xsmall()
                                                            .label("Changes");
                                                        let btn = if scope == DiffScope::WorkingTree
                                                        {
                                                            btn.primary()
                                                        } else {
                                                            btn.ghost()
                                                        };
                                                        btn.tooltip(
                                                            "Show all uncommitted Git changes in the workspace",
                                                        )
                                                        .on_click(cx.listener(|this, _, _, cx| {
                                                            if this.diff_scope
                                                                != DiffScope::WorkingTree
                                                            {
                                                                this.diff_scope =
                                                                    DiffScope::WorkingTree;
                                                                this.diff_expanded_files.clear();
                                                            }
                                                            this.refresh_diff_drawer(cx);
                                                        }))
                                                    })
                                                    .child({
                                                        let btn = Button::new("diff-scope-chat")
                                                            .xsmall()
                                                            .label("This Chat");
                                                        let btn = if scope == DiffScope::ThisChat {
                                                            btn.primary()
                                                        } else {
                                                            btn.ghost()
                                                        };
                                                        btn.tooltip(
                                                            "Show only changes made during the current chat",
                                                        )
                                                        .on_click(cx.listener(|this, _, _, cx| {
                                                            if this.diff_scope
                                                                != DiffScope::ThisChat
                                                            {
                                                                this.diff_scope =
                                                                    DiffScope::ThisChat;
                                                                this.diff_expanded_files.clear();
                                                            }
                                                            this.refresh_diff_drawer(cx);
                                                        }))
                                                    }),
                                            )
                                            .when_some(
                                                match scope {
                                                    DiffScope::Turn(m) => Some(m),
                                                    _ => None,
                                                },
                                                |row, turn_msg| {
                                                    let mut sorted_cps: Vec<usize> =
                                                        self.checkpoints.iter().copied().collect();
                                                    sorted_cps.sort_unstable();
                                                    let pos = sorted_cps
                                                        .iter()
                                                        .rposition(|&c| c <= turn_msg);
                                                    let total_turns = sorted_cps.len();
                                                    let turn_label = pos
                                                        .map(|i| format!("Turn {}/{total_turns}", i + 1))
                                                        .unwrap_or_else(|| "Turn".into());
                                                    let prev_msg = pos
                                                        .and_then(|i| i.checked_sub(1))
                                                        .and_then(|i| sorted_cps.get(i).copied());
                                                    let next_msg = pos
                                                        .and_then(|i| sorted_cps.get(i + 1).copied());
                                                    row.child(
                                                        h_flex()
                                                            .flex_shrink_0()
                                                            .px_1()
                                                            .gap(px(2.0))
                                                            .items_center()
                                                            .rounded(crate::design::radius::SM)
                                                            .bg(p.accent.opacity(0.12))
                                                            .border_1()
                                                            .border_color(p.accent.opacity(0.35))
                                                            .child(
                                                                Button::new("diff-turn-prev")
                                                                    .ghost()
                                                                    .xsmall()
                                                                    .disabled(prev_msg.is_none())
                                                                    .label("‹")
                                                                    .tooltip("Previous turn checkpoint")
                                                                    .on_click(cx.listener(
                                                                        move |this, _, _, cx| {
                                                                            if let Some(m) = prev_msg {
                                                                                this.diff_scope =
                                                                                    DiffScope::Turn(m);
                                                                                this.diff_expanded_files
                                                                                    .clear();
                                                                                this.refresh_diff_drawer(
                                                                                    cx,
                                                                                );
                                                                            }
                                                                        },
                                                                    )),
                                                            )
                                                            .child(
                                                                div()
                                                                    .px_1()
                                                                    .text_size(px(10.5))
                                                                    .font_weight(
                                                                        gpui_kit::FontWeight::SEMIBOLD,
                                                                    )
                                                                    .text_color(p.accent)
                                                                    .child(turn_label),
                                                            )
                                                            .child(
                                                                Button::new("diff-turn-next")
                                                                    .ghost()
                                                                    .xsmall()
                                                                    .disabled(next_msg.is_none())
                                                                    .label("›")
                                                                    .tooltip("Next turn checkpoint")
                                                                    .on_click(cx.listener(
                                                                        move |this, _, _, cx| {
                                                                            if let Some(m) = next_msg {
                                                                                this.diff_scope =
                                                                                    DiffScope::Turn(m);
                                                                                this.diff_expanded_files
                                                                                    .clear();
                                                                                this.refresh_diff_drawer(
                                                                                    cx,
                                                                                );
                                                                            }
                                                                        },
                                                                    )),
                                                            ),
                                                    )
                                                },
                                            )
                                            .when_some(report, |row, r| {
                                                row.child(
                                                    h_flex()
                                                        .flex_shrink_0()
                                                        .gap_1()
                                                        .items_center()
                                                        .font_family(crate::design::font::MONO)
                                                        .text_xs()
                                                        .child(
                                                            div()
                                                                .text_color(p.good)
                                                                .child(format!(
                                                                    "+{}",
                                                                    r.total_added
                                                                )),
                                                        )
                                                        .child(
                                                            div()
                                                                .text_color(p.bad)
                                                                .child(format!(
                                                                    "-{}",
                                                                    r.total_removed
                                                                )),
                                                        ),
                                                )
                                            }),
                                    )
                                    .child(
                                        h_flex()
                                            .flex_shrink_0()
                                            .gap_0p5()
                                            .items_center()
                                            .when(total_files > 0, |row| {
                                                let filter_active =
                                                    self.diff_show_filter || !filter_query.is_empty();
                                                let is_split = self.diff_split_view;
                                                row.child(
                                                    Button::new("diff-toggle-split")
                                                        .xsmall()
                                                        .when(is_split, |b| b.primary())
                                                        .when(!is_split, |b| b.ghost())
                                                        .label(if is_split { "Split" } else { "Unified" })
                                                        .tooltip("Toggle Unified vs. Side-by-side Split diff view")
                                                        .on_click(cx.listener(|this, _, _, cx| {
                                                            this.diff_split_view = !this.diff_split_view;
                                                            if this.diff_split_view && this.diff_drawer_width < 560.0 {
                                                                this.diff_drawer_width = 620.0;
                                                            }
                                                            cx.notify();
                                                        })),
                                                )
                                                .child(
                                                    Button::new("diff-review-ai")
                                                        .xsmall()
                                                        .ghost()
                                                        .icon(IconName::Sparkles)
                                                        .tooltip("Draft a code review prompt for @diff in composer")
                                                        .on_click(cx.listener(|this, _, window, cx| {
                                                            let prompt = "Please review @diff for bugs, edge cases, security issues, and regressions.";
                                                            this.composer.update(cx, |s, cx| {
                                                                s.set_value(prompt, window, cx);
                                                                s.focus(window, cx);
                                                            });
                                                            this.show_toast("Review prompt ready in composer — press Enter to send.".into(), None, cx);
                                                            cx.notify();
                                                        })),
                                                )
                                                .child(
                                                    Button::new("diff-copy-all-patch")
                                                        .xsmall()
                                                        .ghost()
                                                        .icon(IconName::Copy)
                                                        .tooltip("Copy full unified diff to clipboard")
                                                        .on_click(cx.listener(|this, _, _, cx| {
                                                            let fq = this
                                                                .diff_filter_input
                                                                .read(cx)
                                                                .value()
                                                                .trim()
                                                                .to_lowercase();
                                                            let patch_copy = this
                                                                .diff_report
                                                                .as_ref()
                                                                .map(|r| {
                                                                    r.files
                                                                        .iter()
                                                                        .filter(|f| {
                                                                            fq.is_empty()
                                                                                || f.path
                                                                                    .to_lowercase()
                                                                                    .contains(&fq)
                                                                        })
                                                                        .map(|f| f.patch.as_str())
                                                                        .collect::<Vec<_>>()
                                                                        .join("\n")
                                                                })
                                                                .unwrap_or_default();
                                                            cx.write_to_clipboard(ClipboardItem::new_string(patch_copy));
                                                            this.show_toast("Copied unified diff to clipboard.".into(), None, cx);
                                                        })),
                                                )
                                                .child({
                                                    let btn = Button::new("diff-toggle-filter")
                                                        .xsmall()
                                                        .icon(IconName::Search);
                                                    let btn = if filter_active {
                                                        btn.primary()
                                                    } else {
                                                        btn.ghost()
                                                    };
                                                    btn.tooltip("Filter changed files")
                                                        .on_click(cx.listener(
                                                            |this, _, window, cx| {
                                                                this.diff_show_filter =
                                                                    !this.diff_show_filter;
                                                                if this.diff_show_filter {
                                                                    this.diff_filter_input.update(
                                                                        cx,
                                                                        |s, cx| s.focus(window, cx),
                                                                    );
                                                                } else {
                                                                    this.diff_filter_input.update(
                                                                        cx,
                                                                        |s, cx| {
                                                                            s.set_value(
                                                                                "", window, cx,
                                                                            )
                                                                        },
                                                                    );
                                                                }
                                                                cx.notify();
                                                            },
                                                        ))
                                                })
                                                .child(
                                                    Button::new("diff-toggle-expand-all")
                                                        .xsmall()
                                                        .ghost()
                                                        .icon(if any_expanded {
                                                            IconName::ChevronsDownUp
                                                        } else {
                                                            IconName::ChevronsUpDown
                                                        })
                                                        .tooltip(if any_expanded {
                                                            "Collapse all files"
                                                        } else {
                                                            "Expand all files"
                                                        })
                                                        .on_click(cx.listener(
                                                            move |this, _, _, cx| {
                                                                if any_expanded {
                                                                    this.diff_expanded_files
                                                                        .clear();
                                                                } else {
                                                                    for path in
                                                                        &visible_paths_for_toggle
                                                                    {
                                                                        this.diff_expanded_files
                                                                            .insert(path.clone());
                                                                    }
                                                                }
                                                                cx.notify();
                                                            },
                                                        )),
                                                )
                                            })
                                            .child(
                                                Button::new("diff-refresh")
                                                    .xsmall()
                                                    .ghost()
                                                    .icon(IconName::RefreshCw)
                                                    .tooltip("Refresh diff")
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.refresh_diff_drawer(cx);
                                                    })),
                                            ),
                                    ),
                            )
                            .when(!self.diff_review_comments.is_empty(), |hdr| {
                                let count = self.diff_review_comments.len();
                                hdr.child(
                                    h_flex()
                                        .w_full()
                                        .px_2()
                                        .py_1()
                                        .gap_2()
                                        .items_center()
                                        .justify_between()
                                        .rounded(crate::design::radius::SM)
                                        .bg(p.accent.opacity(0.11))
                                        .border_1()
                                        .border_color(p.accent.opacity(0.32))
                                        .child(
                                            div()
                                                .text_xs()
                                                .font_weight(gpui_kit::FontWeight::MEDIUM)
                                                .text_color(p.text)
                                                .child(format!(
                                                    "{count} inline comment{} queued",
                                                    if count == 1 { "" } else { "s" }
                                                )),
                                        )
                                        .child(
                                            h_flex()
                                                .gap_1()
                                                .items_center()
                                                .child(
                                                    Button::new("diff-clear-review-comments")
                                                        .ghost()
                                                        .xsmall()
                                                        .label("Clear")
                                                        .on_click(cx.listener(|this, _, _, cx| {
                                                            this.diff_review_comments.clear();
                                                            this.diff_comment_draft_target = None;
                                                            cx.notify();
                                                        })),
                                                )
                                                .child(
                                                    Button::new("diff-send-batched-review")
                                                        .primary()
                                                        .xsmall()
                                                        .label(format!("Send Review ({count})"))
                                                        .on_click(cx.listener(
                                                            |this, _, window, cx| {
                                                                this.submit_batched_diff_review(
                                                                    window, cx,
                                                                );
                                                            },
                                                        )),
                                                ),
                                        ),
                                )
                            })
                            .when(self.diff_show_filter, |hdr| {
                                let count_label = if filter_query.is_empty() {
                                    format!(
                                        "{total_files} file{}",
                                        if total_files == 1 { "" } else { "s" }
                                    )
                                } else {
                                    format!("{} / {total_files}", visible_files.len())
                                };
                                hdr.child(
                                    h_flex()
                                        .w_full()
                                        .gap_1p5()
                                        .items_center()
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w_0()
                                                .child(Input::new(&self.diff_filter_input).xsmall()),
                                        )
                                        .child(
                                            div()
                                                .flex_shrink_0()
                                                .text_size(px(10.5))
                                                .text_color(p.muted)
                                                .child(count_label),
                                        ),
                                )
                            }),
                    )
                    // Unified scrollable file accordion (scales cleanly to large diffs)
                    .child(
                        div()
                            .relative()
                            .flex_1()
                            .min_h_0()
                            .w_full()
                            .child(
                                div()
                                    .id("diff-drawer-body")
                                    .track_scroll(&self.diff_scroll_handle)
                                    .size_full()
                                    .overflow_y_scroll()
                                    .when(self.diff_loading, |d| {
                                        d.child(
                                            div()
                                                .p_3()
                                                .text_xs()
                                                .text_color(p.muted)
                                                .child("Loading diff…"),
                                        )
                                    })
                                    .when_some(self.diff_error.clone(), |d, err| {
                                        d.child(
                                            div()
                                                .p_3()
                                                .text_xs()
                                                .text_color(p.bad)
                                                .child(err),
                                        )
                                    })
                                    .when(!self.diff_loading && self.diff_error.is_none(), |d| {
                                        if visible_files.is_empty() {
                                            let empty_msg = if total_files > 0 {
                                                "No changed files match the filter."
                                            } else {
                                                match scope {
                                                    DiffScope::WorkingTree => {
                                                        "No uncommitted changes in the working tree."
                                                    }
                                                    DiffScope::ThisChat => {
                                                        "No changes recorded since this chat started."
                                                    }
                                                    DiffScope::Turn(_) => {
                                                        "No file changes recorded during this turn."
                                                    }
                                                }
                                            };
                                            d.child(
                                                div()
                                                    .p_3()
                                                    .text_xs()
                                                    .text_color(p.muted)
                                                    .child(empty_msg),
                                            )
                                        } else {
                                            d.child(v_flex().w_full().children(
                                                visible_files.into_iter().enumerate().map(
                                                    |(fi, file)| {
                                                        self.render_diff_accordion_file(
                                                            fi,
                                                            file,
                                                            modified_blue,
                                                            ed_lbl.clone(),
                                                            p,
                                                            is_dark,
                                                            cx,
                                                        )
                                                    },
                                                ),
                                            ))
                                        }
                                    }),
                            )
                            .vertical_scrollbar(&self.diff_scroll_handle),
                    )
    }

    #[allow(clippy::too_many_arguments)]
    fn render_diff_accordion_file(
        &self,
        fi: usize,
        file: &git::DiffFile,
        modified_blue: Hsla,
        ed_lbl: Option<String>,
        p: crate::theme::Palette,
        is_dark: bool,
        cx: &mut Context<Self>,
    ) -> Div {
        let expanded = self.diff_expanded_files.contains(&file.path);
        let kind = infer_diff_file_kind(&file.patch, file.added, file.removed);
        let (status_icon, status_color, status_tip) = match kind {
            DiffFileKind::Added => (IconName::SquarePlus, p.good, "Added file"),
            DiffFileKind::Deleted => (IconName::SquareMinus, p.bad, "Deleted file"),
            DiffFileKind::Renamed => (IconName::FilePen, p.warn, "Renamed file"),
            DiffFileKind::Modified => (IconName::CircleDot, modified_blue, "Modified file"),
        };
        let path_toggle = file.path.clone();
        let path_copy = file.path.clone();
        let path_tip: SharedString = file.path.clone().into();
        let copied = self.diff_copied_path.as_deref() == Some(file.path.as_str());

        let header = h_flex()
            .id(("diff-file-row", fi))
            .w_full()
            .cursor_pointer()
            .px_2p5()
            .py_1p5()
            .gap_1p5()
            .items_center()
            .bg(if expanded { p.surface_subtle } else { p.panel })
            .border_b_1()
            .border_color(p.line.opacity(if expanded { 0.7 } else { 0.45 }))
            .hover(|d| d.bg(p.hover))
            .on_click(cx.listener(move |this, _, _, cx| {
                if !this.diff_expanded_files.remove(&path_toggle) {
                    this.diff_expanded_files.insert(path_toggle.clone());
                }
                cx.notify();
            }))
            .child(
                Icon::new(if expanded {
                    IconName::ChevronDown
                } else {
                    IconName::ChevronRight
                })
                .size(px(12.0))
                .flex_shrink_0()
                .text_color(p.muted),
            )
            .child(
                div()
                    .id(("diff-file-status", fi))
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .tooltip(move |w, cx| Tooltip::new(status_tip).build(w, cx))
                    .child(Icon::new(status_icon).size(px(13.0)).text_color(status_color)),
            )
            .child(
                div()
                    .id(("diff-file-path", fi))
                    .flex_1()
                    .min_w_0()
                    .font_family(crate::design::font::MONO)
                    .text_size(px(11.5))
                    .font_weight(if expanded {
                        gpui_kit::FontWeight::MEDIUM
                    } else {
                        gpui_kit::FontWeight::NORMAL
                    })
                    .text_color(p.text)
                    .truncate()
                    .tooltip(move |w, cx| Tooltip::new(path_tip.clone()).build(w, cx))
                    .child(file.path.clone()),
            )
            .when(expanded, |row| {
                row.child(
                    Button::new(("diff-copy-path", fi))
                        .xsmall()
                        .ghost()
                        .icon(if copied {
                            IconName::Check
                        } else {
                            IconName::Copy
                        })
                        .tooltip(if copied {
                            "Copied path"
                        } else {
                            "Copy file path"
                        })
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            cx.write_to_clipboard(ClipboardItem::new_string(path_copy.clone()));
                            this.diff_copied_path = Some(path_copy.clone());
                            cx.notify();
                            let expected = path_copy.clone();
                            cx.spawn(async move |this, cx| {
                                cx.background_executor()
                                    .timer(Duration::from_secs(2))
                                    .await;
                                let _ = this.update(cx, |this, cx| {
                                    if this.diff_copied_path.as_deref() == Some(expected.as_str()) {
                                        this.diff_copied_path = None;
                                        cx.notify();
                                    }
                                });
                            })
                            .detach();
                        })),
                )
            })
            .child(
                h_flex()
                    .flex_shrink_0()
                    .gap_1p5()
                    .items_center()
                    .font_family(crate::design::font::MONO)
                    .text_size(px(11.0))
                    .child(
                        div()
                            .text_color(if file.added > 0 {
                                p.good
                            } else {
                                p.muted.opacity(0.6)
                            })
                            .child(format!("+{}", file.added)),
                    )
                    .child(
                        div()
                            .text_color(if file.removed > 0 {
                                p.bad
                            } else {
                                p.muted.opacity(0.6)
                            })
                            .child(format!("-{}", file.removed)),
                    ),
            );

        let mut section = v_flex().w_full().child(header);
        if !expanded {
            return section;
        }

        let p_open = file.path.clone();
        let p_ed = file.path.clone();
        let p_finder = file.path.clone();
        let p_ask = file.path.clone();
        let p_discard = file.path.clone();
        let p_discard_confirm = file.path.clone();
        let p_hunk_base = file.path.clone();
        let p_expand_lines = file.path.clone();
        let is_confirming_discard =
            self.diff_confirm_discard.as_deref() == Some(file.path.as_str());
        let can_discard = self.diff_scope == DiffScope::WorkingTree;
        let diff_runs_code = self
            .selected_project
            .as_deref()
            .and_then(|pid| self.cached_project_file(pid, &file.path))
            .is_some_and(|f| f.runs_code);

        let actions_bar = h_flex()
            .w_full()
            .px_2p5()
            .py(px(3.0))
            .gap_1()
            .items_center()
            .justify_between()
            .bg(p.bg.opacity(0.55))
            .border_b_1()
            .border_color(p.line.opacity(0.45))
            .child(
                h_flex()
                    .gap_1()
                    .items_center()
                    .child(
                        Button::new(("diff-file-ask", fi))
                            .xsmall()
                            .ghost()
                            .icon(IconName::MessageSquareDiff)
                            .label("Ask")
                            .tooltip("Reference this file in the composer to ask or request changes")
                            .on_click(cx.listener(move |this, _, window, cx| {
                                cx.stop_propagation();
                                let cur = this.composer.read(cx).value().to_string();
                                let mention = format!("@{p_ask} ");
                                let next = if cur.trim().is_empty() {
                                    mention
                                } else if cur.ends_with(char::is_whitespace) {
                                    format!("{cur}{mention}")
                                } else {
                                    format!("{cur} {mention}")
                                };
                                this.composer.update(cx, |s, cx| {
                                    s.set_value(next, window, cx);
                                    s.focus(window, cx);
                                });
                                cx.notify();
                            })),
                    )
                    .when(can_discard && !is_confirming_discard, |row| {
                        row.child(
                            Button::new(("diff-file-revert", fi))
                                .xsmall()
                                .ghost()
                                .icon(IconName::RotateCcw)
                                .label("Revert")
                                .tooltip("Discard uncommitted changes to this file")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.diff_confirm_discard = Some(p_discard.clone());
                                    cx.notify();
                                })),
                        )
                    })
                    .when(can_discard && is_confirming_discard, |row| {
                        row.child(
                            h_flex()
                                .gap_1()
                                .items_center()
                                .child(
                                    Button::new(("diff-file-revert-yes", fi))
                                        .xsmall()
                                        .danger()
                                        .label("Discard file?")
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            cx.stop_propagation();
                                            this.diff_confirm_discard = None;
                                            this.discard_diff_drawer_file(
                                                p_discard_confirm.clone(),
                                                cx,
                                            );
                                        })),
                                )
                                .child(
                                    Button::new(("diff-file-revert-no", fi))
                                        .xsmall()
                                        .ghost()
                                        .label("Cancel")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            cx.stop_propagation();
                                            this.diff_confirm_discard = None;
                                            cx.notify();
                                        })),
                                ),
                        )
                    }),
            )
            .child(
                h_flex()
                    .gap_1()
                    .items_center()
                    .when(diff_runs_code, |row| {
                        let p_view = p_open.clone();
                        row.child(
                            Button::new(("diff-file-view", fi))
                                .xsmall()
                                .ghost()
                                .icon(IconName::FileCode)
                                .label("View")
                                .tooltip("Open file in built-in Files viewer")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.open_file_in_viewer(p_view.clone(), None, cx);
                                })),
                        )
                    })
                    .child(self.render_open_file_button(
                        format!("diff-file-open-{fi}"),
                        p_open,
                        diff_runs_code,
                        ed_lbl.clone(),
                        p,
                        cx,
                    ))
                    .when_some(ed_lbl, |row, ed| {
                        row.child(
                            Button::new(("diff-file-ed", fi))
                                .xsmall()
                                .ghost()
                                .label(ed.clone())
                                .tooltip(format!("Open in default code editor ({ed})"))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.open_project_file(p_ed.clone(), "editor", cx);
                                })),
                        )
                    })
                    .child(
                        Button::new(("diff-file-finder", fi))
                            .xsmall()
                            .ghost()
                            .icon(IconName::FolderOpen)
                            .tooltip("Reveal in Finder")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                this.open_project_file(p_finder.clone(), "finder", cx);
                            })),
                    ),
            );

        const MAX_PATCH_LINES_PER_FILE: usize = 400;
        let show_all_lines = self.diff_untruncated_files.contains(&file.path);
        let parsed_rows = parse_file_patch(&file.patch);
        let allow_context_expand = !matches!(self.diff_scope, DiffScope::Turn(_));
        let lang = super::file_viewer::detect_syntax_lang(&file.path);
        let mono_font = crate::design::font::mono();
        let added_bg = p.good.opacity(if is_dark { 0.13 } else { 0.11 });
        let removed_bg = p.bad.opacity(if is_dark { 0.14 } else { 0.11 });
        let added_emph = p.good.opacity(if is_dark { 0.30 } else { 0.24 });
        let removed_emph = p.bad.opacity(if is_dark { 0.32 } else { 0.24 });
        let hunk_bg = p.bg.opacity(if is_dark { 0.65 } else { 0.7 });
        let file_comments: Vec<&super::diff_review::DiffReviewComment> = self
            .diff_review_comments
            .iter()
            .filter(|c| c.path == file.path)
            .collect();

        let render_inline_comments_for_line =
            |line_no: Option<usize>,
             is_old: bool,
             row_key: SharedString,
             cx: &mut Context<Self>|
             -> Vec<gpui_kit::AnyElement> {
                let mut extras: Vec<gpui_kit::AnyElement> = Vec::new();
                let Some(lno) = line_no else {
                    return extras;
                };
                let side_prefix = if is_old { "Old line" } else { "Line" };
                for c in file_comments
                    .iter()
                    .filter(|c| c.line_no == lno && c.is_old == is_old)
                {
                    let cid = c.id;
                    extras.push(
                        h_flex()
                            .w_full()
                            .px_3()
                            .py_1()
                            .gap_2()
                            .items_center()
                            .justify_between()
                            .bg(p.accent.opacity(0.09))
                            .border_t_1()
                            .border_b_1()
                            .border_color(p.accent.opacity(0.28))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_xs()
                                    .text_color(p.text)
                                    .child(format!("{side_prefix} {lno}: {}", c.comment)),
                            )
                            .child(
                                Button::new(("diff-rm-comment", cid))
                                    .ghost()
                                    .xsmall()
                                    .icon(IconName::Close)
                                    .tooltip("Remove comment")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.diff_review_comments.retain(|x| x.id != cid);
                                        cx.notify();
                                    })),
                            )
                            .into_any_element(),
                    );
                }
                if self.diff_comment_draft_target.as_ref().is_some_and(
                    |(tp, tl, to, _)| tp == &file.path && *tl == lno && *to == is_old,
                ) {
                    extras.push(
                        h_flex()
                            .id(SharedString::from(format!("diff-comment-draft-{row_key}")))
                            .w_full()
                            .px_3()
                            .py_1p5()
                            .gap_1p5()
                            .items_center()
                            .bg(p.surface_subtle)
                            .border_t_1()
                            .border_b_1()
                            .border_color(p.accent.opacity(0.5))
                            .on_click(|_, _, cx| cx.stop_propagation())
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .child(Input::new(&self.diff_comment_input).xsmall()),
                            )
                            .child(
                                Button::new(SharedString::from(format!(
                                    "diff-comment-add-{row_key}"
                                )))
                                .primary()
                                .xsmall()
                                .label("Add")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    cx.stop_propagation();
                                    this.commit_diff_line_comment(window, cx);
                                })),
                            )
                            .child(
                                Button::new(SharedString::from(format!(
                                    "diff-comment-cancel-{row_key}"
                                )))
                                .ghost()
                                .xsmall()
                                .label("Cancel")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    cx.stop_propagation();
                                    this.diff_comment_draft_target = None;
                                    this.diff_comment_input
                                        .update(cx, |s, cx| s.set_value("", window, cx));
                                    cx.notify();
                                })),
                            )
                            .into_any_element(),
                    );
                }
                extras
            };

        let mut diff_lines: Vec<gpui_kit::AnyElement> = Vec::new();
        let total_rows: usize;
        if self.diff_split_view {
            let split_rows = super::diff_review::build_split_diff_rows(&parsed_rows);
            total_rows = split_rows.len();
            let row_limit = if show_all_lines {
                total_rows
            } else {
                MAX_PATCH_LINES_PER_FILE
            };
            for (ri, srow) in split_rows.into_iter().take(row_limit).enumerate() {
                match srow {
                    super::diff_review::SplitDiffRow::HunkSeparator {
                        hunk_index,
                        skipped_lines,
                        gap_start_new,
                        gap_end_new,
                        is_first,
                        context,
                        header,
                    } => {
                        let expanded_lines = self
                            .diff_expanded_context
                            .get(&(file.path.clone(), hunk_index));
                        if let Some(ctx_lines) = expanded_lines {
                            if allow_context_expand
                                && let Some(gs) = gap_start_new
                                && let Some(&(first_lno, _)) = ctx_lines.first()
                                && first_lno > gs
                            {
                                let rem_n = first_lno - gs;
                                let p_exp = file.path.clone();
                                diff_lines.push(
                                    h_flex()
                                        .w_full()
                                        .px_2p5()
                                        .py(px(3.0))
                                        .gap_2()
                                        .items_center()
                                        .justify_between()
                                        .bg(hunk_bg)
                                        .border_t_1()
                                        .border_b_1()
                                        .border_color(p.line.opacity(0.45))
                                        .child(
                                            div()
                                                .font_family(mono_font)
                                                .text_size(px(10.5))
                                                .text_color(p.muted)
                                                .child(format!(
                                                    "⌃ {rem_n} earlier unmodified line{}",
                                                    if rem_n == 1 { "" } else { "s" }
                                                )),
                                        )
                                        .child(
                                            Button::new(SharedString::from(format!(
                                                "diff-split-expand-more-{fi}-{ri}"
                                            )))
                                            .xsmall()
                                            .ghost()
                                            .label("Expand")
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                cx.stop_propagation();
                                                this.expand_diff_hunk_context(
                                                    p_exp.clone(),
                                                    hunk_index,
                                                    gs,
                                                    first_lno,
                                                    cx,
                                                );
                                            })),
                                        )
                                        .into_any_element(),
                                );
                            }
                            for (lno, text) in ctx_lines {
                                let render_ctx_half = || {
                                    h_flex()
                                        .flex_1()
                                        .min_w_0()
                                        .items_stretch()
                                        .bg(p.panel)
                                        .child(div().w(px(2.0)).flex_shrink_0())
                                        .child(
                                            div()
                                                .w(px(34.0))
                                                .flex_shrink_0()
                                                .pr_1p5()
                                                .py(px(0.5))
                                                .text_right()
                                                .font_family(mono_font)
                                                .text_size(px(10.0))
                                                .line_height(px(16.5))
                                                .text_color(p.muted.opacity(0.65))
                                                .child(lno.to_string()),
                                        )
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w_0()
                                                .pr_1p5()
                                                .py(px(0.5))
                                                .font_family(mono_font)
                                                .text_size(px(10.5))
                                                .line_height(px(16.5))
                                                .child(
                                                    super::diff_review::render_highlighted_diff_line(
                                                        text, None, lang, added_emph, p, is_dark,
                                                    ),
                                                ),
                                        )
                                };
                                diff_lines.push(
                                    h_flex()
                                        .w_full()
                                        .min_w_0()
                                        .items_stretch()
                                        .child(render_ctx_half())
                                        .child(
                                            div()
                                                .w(px(1.0))
                                                .flex_shrink_0()
                                                .bg(p.line.opacity(0.5)),
                                        )
                                        .child(render_ctx_half())
                                        .into_any_element(),
                                );
                            }
                        } else {
                            let can_expand = allow_context_expand
                                && matches!((gap_start_new, gap_end_new), (Some(s), Some(e)) if e > s);
                            let label = match skipped_lines {
                                Some(n) if n > 0 => format!(
                                    "{} {n} unmodified line{}",
                                    if is_first { "⌃" } else { "↕" },
                                    if n == 1 { "" } else { "s" }
                                ),
                                _ => header,
                            };
                            let p_exp = file.path.clone();
                            diff_lines.push(
                                h_flex()
                                    .w_full()
                                    .px_2p5()
                                    .py(px(3.0))
                                    .gap_2()
                                    .items_center()
                                    .justify_between()
                                    .bg(hunk_bg)
                                    .border_t_1()
                                    .border_b_1()
                                    .border_color(p.line.opacity(0.45))
                                    .child(
                                        h_flex()
                                            .flex_1()
                                            .min_w_0()
                                            .gap_2()
                                            .items_center()
                                            .child(
                                                div()
                                                    .flex_shrink_0()
                                                    .font_family(mono_font)
                                                    .text_size(px(10.5))
                                                    .text_color(p.muted)
                                                    .child(label),
                                            )
                                            .when_some(context, |bar, ctx| {
                                                bar.child(
                                                    div()
                                                        .flex_1()
                                                        .min_w_0()
                                                        .font_family(mono_font)
                                                        .text_size(px(10.5))
                                                        .text_color(p.muted.opacity(0.75))
                                                        .truncate()
                                                        .child(ctx),
                                                )
                                            }),
                                    )
                                    .when(can_expand, |bar| {
                                        let gs = gap_start_new.unwrap_or(1);
                                        let ge = gap_end_new.unwrap_or(1);
                                        bar.child(
                                            Button::new(SharedString::from(format!(
                                                "diff-split-expand-{fi}-{ri}"
                                            )))
                                            .xsmall()
                                            .ghost()
                                            .label("Expand")
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                cx.stop_propagation();
                                                this.expand_diff_hunk_context(
                                                    p_exp.clone(),
                                                    hunk_index,
                                                    gs,
                                                    ge,
                                                    cx,
                                                );
                                            })),
                                        )
                                    })
                                    .into_any_element(),
                            );
                        }
                    }
                    super::diff_review::SplitDiffRow::Pair { left, right } => {
                        let intraline = match (&left, &right) {
                            (
                                Some((_, PatchLineKind::Removed, old_t)),
                                Some((_, PatchLineKind::Added, new_t)),
                            ) => Some(super::diff_review::compute_intraline_diff(old_t, new_t)),
                            _ => None,
                        };
                        let left_removed_lno = left
                            .as_ref()
                            .filter(|(_, k, _)| *k == PatchLineKind::Removed)
                            .and_then(|(n, _, _)| *n);
                        let right_lno = right.as_ref().and_then(|(n, _, _)| *n);
                        let render_half = |side: Option<(Option<usize>, PatchLineKind, String)>,
                                           spans: Option<&[(String, bool)]>,
                                           is_right: bool,
                                           cx: &mut Context<Self>| {
                            let Some((lno, kind, text)) = side else {
                                return h_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .bg(p.bg.opacity(0.35))
                                    .child(div().child(" "));
                            };
                            let (bar_col, row_bg, gutter_col, emph) = match kind {
                                PatchLineKind::Added => (p.good, added_bg, p.good, added_emph),
                                PatchLineKind::Removed => (p.bad, removed_bg, p.bad, removed_emph),
                                PatchLineKind::Context => {
                                    (hsla(0.0, 0.0, 0.0, 0.0), p.panel, p.muted.opacity(0.7), added_emph)
                                }
                            };
                            let p_c = file.path.clone();
                            let prev_c = text.clone();
                            let comment_is_old = kind == PatchLineKind::Removed;
                            let target_lno = if comment_is_old { lno } else { right_lno.or(lno) };
                            let gutter_id = SharedString::from(format!(
                                "diff-s-lno-{fi}-{ri}-{}",
                                usize::from(is_right)
                            ));
                            h_flex()
                                .flex_1()
                                .min_w_0()
                                .items_stretch()
                                .bg(row_bg)
                                .child(div().w(px(2.0)).flex_shrink_0().bg(bar_col))
                                .child(
                                    div()
                                        .id(gutter_id)
                                        .w(px(34.0))
                                        .flex_shrink_0()
                                        .pr_1p5()
                                        .py(px(0.5))
                                        .text_right()
                                        .cursor_pointer()
                                        .font_family(mono_font)
                                        .text_size(px(10.0))
                                        .line_height(px(16.5))
                                        .text_color(gutter_col)
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            cx.stop_propagation();
                                            if let Some(n) = target_lno {
                                                this.diff_comment_draft_target = Some((
                                                    p_c.clone(),
                                                    n,
                                                    comment_is_old,
                                                    prev_c.clone(),
                                                ));
                                                this.diff_comment_input
                                                    .update(cx, |s, cx| s.focus(window, cx));
                                                cx.notify();
                                            }
                                        }))
                                        .child(lno.map(|n| n.to_string()).unwrap_or_default()),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .pr_1p5()
                                        .py(px(0.5))
                                        .font_family(mono_font)
                                        .text_size(px(10.5))
                                        .line_height(px(16.5))
                                        .child(super::diff_review::render_highlighted_diff_line(
                                            &text, spans, lang, emph, p, is_dark,
                                        )),
                                )
                        };
                        let left_half = render_half(
                            left,
                            intraline.as_ref().map(|(o, _)| o.as_slice()),
                            false,
                            cx,
                        );
                        let right_half = render_half(
                            right,
                            intraline.as_ref().map(|(_, n)| n.as_slice()),
                            true,
                            cx,
                        );
                        diff_lines.push(
                            h_flex()
                                .w_full()
                                .min_w_0()
                                .items_stretch()
                                .child(left_half)
                                .child(div().w(px(1.0)).flex_shrink_0().bg(p.line.opacity(0.5)))
                                .child(right_half)
                                .into_any_element(),
                        );
                        if left_removed_lno.is_some() {
                            diff_lines.extend(render_inline_comments_for_line(
                                left_removed_lno,
                                true,
                                SharedString::from(format!("s-{fi}-{ri}-old")),
                                cx,
                            ));
                        }
                        diff_lines.extend(render_inline_comments_for_line(
                            right_lno,
                            false,
                            SharedString::from(format!("s-{fi}-{ri}-new")),
                            cx,
                        ));
                    }
                    super::diff_review::SplitDiffRow::Meta(note) => {
                        diff_lines.push(
                            div()
                                .w_full()
                                .px_3()
                                .py_1()
                                .font_family(mono_font)
                                .text_size(px(10.5))
                                .text_color(p.muted)
                                .child(note)
                                .into_any_element(),
                        );
                    }
                }
            }
        } else {
            total_rows = parsed_rows.len();
            let row_limit = if show_all_lines {
                total_rows
            } else {
                MAX_PATCH_LINES_PER_FILE.min(total_rows)
            };
            let visible_rows = &parsed_rows[..row_limit];
            let intraline_map = super::diff_review::compute_unified_intraline_map(visible_rows);
            let mut hunk_counter = 0usize;
            for (ri, row) in parsed_rows.into_iter().take(row_limit).enumerate() {
                match row {
                    ParsedDiffRow::HunkSeparator {
                        skipped_lines,
                        is_first,
                        context,
                        header,
                        gap_start_new,
                        gap_end_new,
                    } => {
                        let this_hunk = hunk_counter;
                        hunk_counter += 1;
                        let hunk_header_for_comment = header.clone();
                        let path_for_comment = p_hunk_base.clone();
                        if let Some(ctx_lines) =
                            self.diff_expanded_context.get(&(file.path.clone(), this_hunk))
                        {
                            if allow_context_expand
                                && let Some(gs) = gap_start_new
                                && let Some(&(first_lno, _)) = ctx_lines.first()
                                && first_lno > gs
                            {
                                let rem_n = first_lno - gs;
                                let p_exp = file.path.clone();
                                diff_lines.push(
                                    h_flex()
                                        .w_full()
                                        .px_2p5()
                                        .py(px(3.0))
                                        .gap_2()
                                        .items_center()
                                        .justify_between()
                                        .bg(hunk_bg)
                                        .border_t_1()
                                        .border_b_1()
                                        .border_color(p.line.opacity(0.45))
                                        .child(
                                            div()
                                                .font_family(mono_font)
                                                .text_size(px(10.5))
                                                .text_color(p.muted)
                                                .child(format!(
                                                    "⌃ {rem_n} earlier unmodified line{}",
                                                    if rem_n == 1 { "" } else { "s" }
                                                )),
                                        )
                                        .child(
                                            Button::new(SharedString::from(format!(
                                                "diff-hunk-expand-more-{fi}-{ri}"
                                            )))
                                            .xsmall()
                                            .ghost()
                                            .label("Expand")
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                cx.stop_propagation();
                                                this.expand_diff_hunk_context(
                                                    p_exp.clone(),
                                                    this_hunk,
                                                    gs,
                                                    first_lno,
                                                    cx,
                                                );
                                            })),
                                        )
                                        .into_any_element(),
                                );
                            }
                            for (lno, text) in ctx_lines {
                                diff_lines.push(
                                    h_flex()
                                        .w_full()
                                        .min_w_0()
                                        .items_stretch()
                                        .bg(p.panel)
                                        .child(div().w(px(2.5)).flex_shrink_0())
                                        .child(
                                            div()
                                                .w(px(40.0))
                                                .flex_shrink_0()
                                                .pr_2()
                                                .py(px(0.5))
                                                .text_right()
                                                .font_family(mono_font)
                                                .text_size(px(10.5))
                                                .line_height(px(16.5))
                                                .text_color(p.muted.opacity(0.65))
                                                .child(lno.to_string()),
                                        )
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w_0()
                                                .pr_2p5()
                                                .py(px(0.5))
                                                .font_family(mono_font)
                                                .text_size(px(11.0))
                                                .line_height(px(16.5))
                                                .child(super::diff_review::render_highlighted_diff_line(
                                                    text, None, lang, added_emph, p, is_dark,
                                                )),
                                        )
                                        .into_any_element(),
                                );
                            }
                            continue;
                        }
                        let can_expand = allow_context_expand
                            && matches!((gap_start_new, gap_end_new), (Some(s), Some(e)) if e > s);
                        let label = match skipped_lines {
                            Some(n) if n > 0 => format!(
                                "{} {n} unmodified line{}",
                                if is_first { "⌃" } else { "↕" },
                                if n == 1 { "" } else { "s" }
                            ),
                            _ => header,
                        };
                        let p_exp = file.path.clone();
                        diff_lines.push(
                            h_flex()
                                .w_full()
                                .px_2p5()
                                .py(px(3.0))
                                .gap_2()
                                .items_center()
                                .justify_between()
                                .bg(hunk_bg)
                                .border_t_1()
                                .border_b_1()
                                .border_color(p.line.opacity(0.45))
                                .child(
                                    h_flex()
                                        .flex_1()
                                        .min_w_0()
                                        .gap_2()
                                        .items_center()
                                        .child(
                                            div()
                                                .flex_shrink_0()
                                                .font_family(mono_font)
                                                .text_size(px(10.5))
                                                .text_color(p.muted)
                                                .child(label),
                                        )
                                        .when_some(context, |bar, ctx| {
                                            bar.child(
                                                div()
                                                    .flex_1()
                                                    .min_w_0()
                                                    .font_family(mono_font)
                                                    .text_size(px(10.5))
                                                    .text_color(p.muted.opacity(0.75))
                                                    .truncate()
                                                    .child(ctx),
                                            )
                                        }),
                                )
                                .child(
                                    h_flex()
                                        .flex_shrink_0()
                                        .gap_1()
                                        .items_center()
                                        .when(can_expand, |bar| {
                                            let gs = gap_start_new.unwrap_or(1);
                                            let ge = gap_end_new.unwrap_or(1);
                                            bar.child(
                                                Button::new(SharedString::from(format!(
                                                    "diff-hunk-expand-{fi}-{ri}"
                                                )))
                                                .xsmall()
                                                .ghost()
                                                .label("Expand")
                                                .tooltip("Expand unmodified context lines")
                                                .on_click(cx.listener(
                                                    move |this, _, _, cx| {
                                                        cx.stop_propagation();
                                                        this.expand_diff_hunk_context(
                                                            p_exp.clone(),
                                                            this_hunk,
                                                            gs,
                                                            ge,
                                                            cx,
                                                        );
                                                    },
                                                )),
                                            )
                                        })
                                        .child(
                                            Button::new(SharedString::from(format!(
                                                "diff-hunk-comment-{fi}-{ri}"
                                            )))
                                            .xsmall()
                                            .ghost()
                                            .label("Comment")
                                            .tooltip("Comment on this hunk in chat")
                                            .on_click(cx.listener(
                                                move |this, _, window, cx| {
                                                    cx.stop_propagation();
                                                    let snippet = format!(
                                                        "Regarding @{path_for_comment} (`{hunk_header_for_comment}`): "
                                                    );
                                                    let cur = this
                                                        .composer
                                                        .read(cx)
                                                        .value()
                                                        .to_string();
                                                    let next = if cur.trim().is_empty() {
                                                        snippet
                                                    } else {
                                                        format!("{cur}\n{snippet}")
                                                    };
                                                    this.composer.update(cx, |s, cx| {
                                                        s.set_value(next, window, cx);
                                                        s.focus(window, cx);
                                                    });
                                                    cx.notify();
                                                },
                                            )),
                                        ),
                                )
                                .into_any_element(),
                        );
                    }
                    ParsedDiffRow::Line {
                        kind,
                        old_line_no,
                        new_line_no,
                        text,
                    } => {
                        let is_old = kind == PatchLineKind::Removed;
                        let line_no = if is_old { old_line_no } else { new_line_no };
                        let (bar_col, row_bg, gutter_col, emph) = match kind {
                            PatchLineKind::Added => (p.good, added_bg, p.good, added_emph),
                            PatchLineKind::Removed => (p.bad, removed_bg, p.bad, removed_emph),
                            PatchLineKind::Context => (
                                hsla(0.0, 0.0, 0.0, 0.0),
                                p.panel,
                                p.muted.opacity(0.72),
                                added_emph,
                            ),
                        };
                        let num_str = line_no.map(|n| n.to_string()).unwrap_or_default();
                        let p_c = file.path.clone();
                        let prev_c = text.clone();
                        let spans = intraline_map.get(ri).and_then(|o| o.as_deref());
                        diff_lines.push(
                            h_flex()
                                .w_full()
                                .min_w_0()
                                .items_stretch()
                                .bg(row_bg)
                                .child(div().w(px(2.5)).flex_shrink_0().bg(bar_col))
                                .child(
                                    div()
                                        .id(SharedString::from(format!("diff-u-lno-{fi}-{ri}")))
                                        .w(px(40.0))
                                        .flex_shrink_0()
                                        .pr_2()
                                        .py(px(0.5))
                                        .text_right()
                                        .cursor_pointer()
                                        .font_family(mono_font)
                                        .text_size(px(10.5))
                                        .line_height(px(16.5))
                                        .text_color(gutter_col)
                                        .hover(move |d| d.text_color(p.accent))
                                        .tooltip(|w, cx| {
                                            Tooltip::new("Click line number to add inline review comment")
                                                .build(w, cx)
                                        })
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            cx.stop_propagation();
                                            if let Some(n) = line_no {
                                                this.diff_comment_draft_target = Some((
                                                    p_c.clone(),
                                                    n,
                                                    is_old,
                                                    prev_c.clone(),
                                                ));
                                                this.diff_comment_input
                                                    .update(cx, |s, cx| s.focus(window, cx));
                                                cx.notify();
                                            }
                                        }))
                                        .child(num_str),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .pr_2p5()
                                        .py(px(0.5))
                                        .font_family(mono_font)
                                        .text_size(px(11.0))
                                        .line_height(px(16.5))
                                        .child(super::diff_review::render_highlighted_diff_line(
                                            &text, spans, lang, emph, p, is_dark,
                                        )),
                                )
                                .into_any_element(),
                        );
                        diff_lines.extend(render_inline_comments_for_line(
                            line_no,
                            is_old,
                            SharedString::from(format!("u-{fi}-{ri}")),
                            cx,
                        ));
                    }
                    ParsedDiffRow::Meta(note) => {
                        diff_lines.push(
                            div()
                                .w_full()
                                .px_3()
                                .py_1()
                                .font_family(mono_font)
                                .text_size(px(10.5))
                                .text_color(p.muted)
                                .child(note)
                                .into_any_element(),
                        );
                    }
                }
            }
        }

        if total_rows > MAX_PATCH_LINES_PER_FILE {
            let remaining = total_rows - MAX_PATCH_LINES_PER_FILE;
            diff_lines.push(
                h_flex()
                    .w_full()
                    .px_3()
                    .py_1p5()
                    .justify_between()
                    .items_center()
                    .bg(hunk_bg)
                    .child(
                        div()
                            .text_xs()
                            .text_color(p.muted)
                            .child(if show_all_lines {
                                format!("Showing all {total_rows} lines")
                            } else {
                                format!("… {remaining} more lines hidden")
                            }),
                    )
                    .child(
                        Button::new(("diff-show-all-lines", fi))
                            .xsmall()
                            .ghost()
                            .label(if show_all_lines {
                                "Collapse to 400 lines"
                            } else {
                                "Show all lines"
                            })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                if !this.diff_untruncated_files.remove(&p_expand_lines) {
                                    this.diff_untruncated_files.insert(p_expand_lines.clone());
                                }
                                cx.notify();
                            })),
                    )
                    .into_any_element(),
            );
        }

        section = section.child(
            v_flex()
                .w_full()
                .bg(p.panel)
                .border_b_1()
                .border_color(p.line.opacity(0.75))
                .child(actions_bar)
                .children(diff_lines),
        );
        section
    }

    fn discard_diff_drawer_file(&mut self, rel_path: String, cx: &mut Context<Self>) {
        let Some(root) = self.project_root() else {
            return;
        };
        let root_check = root.clone();
        let path_for_task = rel_path.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let res = git::discard_file(&root, &path_for_task)
                .await
                .map_err(|e| format!("{e:#}"));
            let _ = tx.send(res);
        });
        cx.spawn(async move |this, cx| {
            let Ok(res) = rx.await else {
                return;
            };
            let _ = this.update(cx, |this, cx| match res {
                Ok(()) => {
                    if this.project_root().as_deref() == Some(root_check.as_path()) {
                        this.diff_expanded_files.remove(&rel_path);
                        this.diff_untruncated_files.remove(&rel_path);
                        this.refresh_git(true, cx);
                        this.refresh_diff_drawer(cx);
                        if this
                            .viewed_file
                            .as_ref()
                            .is_some_and(|vf| vf.path == rel_path)
                        {
                            this.open_file_in_viewer(rel_path.clone(), None, cx);
                        }
                    }
                    this.show_toast(format!("Reverted {rel_path}."), None, cx);
                }
                Err(err) => {
                    this.show_toast(format!("Revert failed: {err}"), None, cx);
                }
            });
        })
        .detach();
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
        let p_in_app = path.clone();
        if !runs_code {
            return h_flex()
                .flex_shrink_0()
                .gap_0p5()
                .items_center()
                .child(
                    Button::new(SharedString::from(format!("{id_str}-view")))
                        .ghost()
                        .xsmall()
                        .label("View")
                        .tooltip("Inspect file inside Agent Superviser's built-in Files viewer")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.open_file_in_viewer(p_in_app.clone(), None, cx);
                        })),
                )
                .child(
                    Button::new(id_str)
                        .ghost()
                        .xsmall()
                        .label("Open")
                        .tooltip("Open in default system app")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.open_project_file(path.clone(), "default", cx);
                        })),
                )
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
                    .content(move |_, _, cx| {
                        let pop_state = cx.entity().downgrade();
                        let pop_force = pop_state.clone();
                        let pop_ed = pop_state.clone();
                        let pop_finder = pop_state;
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
                                            .on_click(move |_, window, cx| {
                                                if let Some(pop) = pop_force.upgrade() {
                                                    pop.update(cx, |s, cx| s.dismiss(window, cx));
                                                }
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
                                                .on_click(move |_, window, cx| {
                                                    if let Some(pop) = pop_ed.upgrade() {
                                                        pop.update(cx, |s, cx| {
                                                            s.dismiss(window, cx)
                                                        });
                                                    }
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
                                            .on_click(move |_, window, cx| {
                                                if let Some(pop) = pop_finder.upgrade() {
                                                    pop.update(cx, |s, cx| s.dismiss(window, cx));
                                                }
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
        let turn_folds =
            turn_folding::derive_turn_folds(&self.blocks, self.busy, self.tool_visibility);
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
        let tool_folds: Vec<usize> = turn_folds
            .iter()
            .filter(|f| {
                self.blocks[f.start..f.end]
                    .iter()
                    .any(|b| matches!(b, ChatBlock::ToolCall(_)))
            })
            .map(|f| f.turn_key)
            .collect();
        let any_closed = tool_folds
            .iter()
            .any(|k| !self.expanded_turn_folds.contains(k))
            || tool_groups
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
            for k in tool_folds {
                self.expanded_turn_folds.insert(k);
            }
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
            for fold in &turn_folds {
                let has_open_thought = self.blocks[fold.start..fold.end]
                    .iter()
                    .any(|b| matches!(b, ChatBlock::Thinking { open: true, .. }));
                if !has_open_thought {
                    self.expanded_turn_folds.remove(&fold.turn_key);
                }
            }
        }
        self.block_content_tops.borrow_mut().clear();
        cx.notify();
    }

    pub(super) fn toggle_all_thinking(&mut self, cx: &mut Context<Self>) {
        let ranges = self.work_group_ranges();
        let turn_folds =
            turn_folding::derive_turn_folds(&self.blocks, self.busy, self.tool_visibility);
        let mut thought_groups = Vec::new();
        for (gid, start, end) in &ranges {
            if self.blocks[*start..*end]
                .iter()
                .any(|b| matches!(b, ChatBlock::Thinking { .. }))
            {
                thought_groups.push(*gid);
            }
        }
        let thought_folds: Vec<usize> = turn_folds
            .iter()
            .filter(|f| {
                self.blocks[f.start..f.end]
                    .iter()
                    .any(|b| matches!(b, ChatBlock::Thinking { .. }))
            })
            .map(|f| f.turn_key)
            .collect();
        let any_closed = thought_folds
            .iter()
            .any(|k| !self.expanded_turn_folds.contains(k))
            || thought_groups
                .iter()
                .any(|gid| !self.expanded_work_groups.contains(gid))
            || self
                .blocks
                .iter()
                .any(|b| matches!(b, ChatBlock::Thinking { open, .. } if !*open));

        if any_closed {
            for k in thought_folds {
                self.expanded_turn_folds.insert(k);
            }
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
            for fold in &turn_folds {
                let has_open_tool = self.blocks[fold.start..fold.end]
                    .iter()
                    .any(|b| matches!(b, ChatBlock::ToolCall(tc) if tc.open));
                if !has_open_tool {
                    self.expanded_turn_folds.remove(&fold.turn_key);
                }
            }
        }
        self.block_content_tops.borrow_mut().clear();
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
        let q = query.trim();
        if q.is_empty() {
            return Vec::new();
        }
        let is_ascii = q.is_ascii();
        let q_lower = if is_ascii {
            q.to_ascii_lowercase()
        } else {
            q.to_lowercase()
        };
        let needle = q_lower.as_bytes();
        // Zero-allocation ASCII case-insensitive substring check (falls back to UTF-8
        // lowercasing only when the query contains non-ASCII characters).
        let contains_ci = |haystack: &str| -> bool {
            if !is_ascii {
                return haystack.to_lowercase().contains(&q_lower);
            }
            let hay = haystack.as_bytes();
            if needle.len() > hay.len() {
                return false;
            }
            hay.windows(needle.len())
                .any(|w| w.iter().zip(needle).all(|(&a, &b)| a.to_ascii_lowercase() == b))
        };
        self.blocks
            .iter()
            .enumerate()
            .filter_map(|(i, b)| {
                let matched = match b {
                    ChatBlock::User { text, .. } => contains_ci(text),
                    ChatBlock::Assistant { text, .. } => contains_ci(text),
                    ChatBlock::Thinking { text, .. } => contains_ci(text),
                    ChatBlock::ToolCall(tc) => {
                        contains_ci(&tc.subject)
                            || tc.output.as_deref().is_some_and(contains_ci)
                            || tc.diff.iter().any(|l| contains_ci(&l.text))
                    }
                    ChatBlock::Compaction { summary, .. } => contains_ci(summary),
                    ChatBlock::StatusNote { text, .. } => contains_ci(text),
                    ChatBlock::SessionDivider { label, .. } => contains_ci(label),
                };
                matched.then_some(i)
            })
            .collect()
    }

    pub(super) fn jump_to_transcript_find_match(
        &mut self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let query = self.transcript_find_input.read(cx).value().to_string();
        let matches = self.transcript_find_matches(&query);
        if matches.is_empty() {
            cx.notify();
            return;
        }
        let idx = self.transcript_find_idx % matches.len();
        self.transcript_find_idx = idx;
        let block_idx = matches[idx];
        let mut expanded = false;
        let expanded_window =
            turn_folding::window_for_block_idx(&self.blocks, self.visible_turn_window, block_idx);
        if expanded_window != self.visible_turn_window {
            self.visible_turn_window = expanded_window;
            self.block_content_tops.borrow_mut().clear();
            expanded = true;
        }
        // Expand standalone Compaction blocks directly (they are outside `work_group_ranges`).
        if let Some(ChatBlock::Compaction { open, .. }) = self.blocks.get_mut(block_idx)
            && !*open
        {
            *open = true;
            expanded = true;
        }
        // Auto-expand folded user prompts and whole-turn folds containing the match.
        if self.expanded_user_prompts.insert(block_idx) {
            expanded = true;
        }
        let folds = self.turn_folds_cached();
        for fold in folds.iter() {
            if block_idx >= fold.start
                && block_idx < fold.end
                && self.expanded_turn_folds.insert(fold.turn_key)
            {
                expanded = true;
            }
        }
        for (gid, start, end) in self.work_group_ranges() {
            if block_idx >= start && block_idx < end {
                if self.expanded_work_groups.insert(gid) {
                    expanded = true;
                }
                let rel = block_idx - start;
                for (cid, cstart, cend) in cli_sub_group_ranges(&self.blocks[start..end]) {
                    if rel >= cstart
                        && rel < cend
                        && self.expanded_cli_groups.insert(cid)
                    {
                        expanded = true;
                    }
                }
                match &mut self.blocks[block_idx] {
                    ChatBlock::Thinking { open, .. } if !*open => {
                        *open = true;
                        expanded = true;
                    }
                    ChatBlock::ToolCall(tc) if !tc.open => {
                        tc.open = true;
                        expanded = true;
                    }
                    _ => {}
                }
                break;
            }
        }
        if expanded {
            self.block_content_tops.borrow_mut().clear();
            self.pending_jump_block = Some((self.chat_gen, block_idx));
            cx.notify();
        } else {
            self.jump_to_block(block_idx, cx);
        }
    }

    pub(super) fn step_transcript_find(
        &mut self,
        forward: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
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
        self.jump_to_transcript_find_match(window, cx);
    }

    pub(super) fn render_transcript_find_bar(
        &self,
        matches: &[usize],
        p: crate::theme::Palette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let query = self.transcript_find_input.read(cx).value().to_string();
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
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.step_transcript_find(false, window, cx);
                    })),
            )
            .child(
                Button::new("find-next")
                    .xsmall()
                    .ghost()
                    .disabled(matches.is_empty())
                    .label("↓")
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.step_transcript_find(true, window, cx);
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DiffFileKind {
    Added,
    Deleted,
    Renamed,
    Modified,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PatchLineKind {
    Context,
    Added,
    Removed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ParsedDiffRow {
    HunkSeparator {
        skipped_lines: Option<usize>,
        gap_start_new: Option<usize>,
        gap_end_new: Option<usize>,
        is_first: bool,
        context: Option<String>,
        header: String,
    },
    Line {
        kind: PatchLineKind,
        old_line_no: Option<usize>,
        new_line_no: Option<usize>,
        text: String,
    },
    Meta(String),
}

fn infer_diff_file_kind(patch: &str, _added: usize, _removed: usize) -> DiffFileKind {
    for line in patch.lines() {
        if line.starts_with("@@ ") {
            break;
        }
        if line.starts_with("new file mode") || line == "--- /dev/null" {
            return DiffFileKind::Added;
        }
        if line.starts_with("deleted file mode") || line == "+++ /dev/null" {
            return DiffFileKind::Deleted;
        }
        if line.starts_with("rename from ") {
            return DiffFileKind::Renamed;
        }
    }
    DiffFileKind::Modified
}

/// Parses `@@ -old_start[,old_count] +new_start[,new_count] @@[ context]` into
/// `(old_start, new_start, optional_context)`.
fn parse_hunk_header(line: &str) -> Option<(usize, usize, Option<String>)> {
    let rest = line.strip_prefix("@@ ")?;
    let end = rest.find(" @@")?;
    let range_spec = &rest[..end];
    let context = rest[end + 3..].trim();
    let context = (!context.is_empty()).then(|| context.to_string());

    let mut old_start = None;
    let mut new_start = None;
    for part in range_spec.split_whitespace() {
        if let Some(old) = part.strip_prefix('-') {
            let start_str = old.split(',').next().unwrap_or(old);
            old_start = start_str.parse::<usize>().ok();
        } else if let Some(new) = part.strip_prefix('+') {
            let start_str = new.split(',').next().unwrap_or(new);
            new_start = start_str.parse::<usize>().ok();
        }
    }
    Some((old_start?, new_start?, context))
}

fn parse_file_patch(patch: &str) -> Vec<ParsedDiffRow> {
    let mut rows = Vec::new();
    let mut in_hunk = false;
    let mut old_line: usize = 0;
    let mut new_line: usize = 0;
    let mut prev_new_end: Option<usize> = None;
    let mut hunk_index: usize = 0;

    for line in patch.lines() {
        if line.starts_with("@@ ") {
            in_hunk = true;
            if let Some((old_s, new_s, ctx)) = parse_hunk_header(line) {
                let is_first = hunk_index == 0;
                let (skipped, gap_start_new, gap_end_new) = if is_first {
                    if new_s > 1 {
                        (Some(new_s - 1), Some(1), Some(new_s))
                    } else {
                        (None, None, None)
                    }
                } else if let Some(end) = prev_new_end
                    && let Some(n) = new_s.checked_sub(end).filter(|&n| n > 0)
                {
                    (Some(n), Some(end), Some(new_s))
                } else {
                    (None, None, None)
                };
                if skipped.is_some() || ctx.is_some() || !is_first {
                    rows.push(ParsedDiffRow::HunkSeparator {
                        skipped_lines: skipped,
                        gap_start_new,
                        gap_end_new,
                        is_first,
                        context: ctx,
                        header: line.to_string(),
                    });
                }
                old_line = old_s;
                new_line = new_s;
                if new_s > 0 {
                    prev_new_end = Some(new_s);
                }
                hunk_index += 1;
            } else {
                rows.push(ParsedDiffRow::HunkSeparator {
                    skipped_lines: None,
                    gap_start_new: None,
                    gap_end_new: None,
                    is_first: hunk_index == 0,
                    context: None,
                    header: line.to_string(),
                });
                hunk_index += 1;
            }
            continue;
        }

        if !in_hunk {
            if line.starts_with("Binary files ") || line.starts_with("GIT binary patch") {
                rows.push(ParsedDiffRow::Meta(line.to_string()));
            }
            continue;
        }

        if let Some(rest) = line.strip_prefix('+') {
            rows.push(ParsedDiffRow::Line {
                kind: PatchLineKind::Added,
                old_line_no: None,
                new_line_no: Some(new_line),
                text: rest.to_string(),
            });
            new_line = new_line.saturating_add(1);
            prev_new_end = Some(new_line);
        } else if let Some(rest) = line.strip_prefix('-') {
            rows.push(ParsedDiffRow::Line {
                kind: PatchLineKind::Removed,
                old_line_no: Some(old_line),
                new_line_no: None,
                text: rest.to_string(),
            });
            old_line = old_line.saturating_add(1);
        } else if let Some(rest) = line.strip_prefix(' ') {
            rows.push(ParsedDiffRow::Line {
                kind: PatchLineKind::Context,
                old_line_no: Some(old_line),
                new_line_no: Some(new_line),
                text: rest.to_string(),
            });
            old_line = old_line.saturating_add(1);
            new_line = new_line.saturating_add(1);
            prev_new_end = Some(new_line);
        } else if line.is_empty() {
            rows.push(ParsedDiffRow::Line {
                kind: PatchLineKind::Context,
                old_line_no: Some(old_line),
                new_line_no: Some(new_line),
                text: String::new(),
            });
            old_line = old_line.saturating_add(1);
            new_line = new_line.saturating_add(1);
            prev_new_end = Some(new_line);
        } else if line.starts_with('\\') {
            rows.push(ParsedDiffRow::Meta(line.to_string()));
        }
    }

    rows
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

    #[test]
    fn infers_added_deleted_renamed_and_modified_diff_kinds() {
        let added = "diff --git a/a.rs b/a.rs\nnew file mode 100644\n--- /dev/null\n+++ b/a.rs\n@@ -0,0 +1,2 @@\n+hi\n";
        assert_eq!(infer_diff_file_kind(added, 2, 0), DiffFileKind::Added);

        let deleted = "diff --git a/a.rs b/a.rs\ndeleted file mode 100644\n--- a/a.rs\n+++ /dev/null\n@@ -1,2 +0,0 @@\n-hi\n";
        assert_eq!(infer_diff_file_kind(deleted, 0, 2), DiffFileKind::Deleted);

        let renamed = "diff --git a/old.rs b/new.rs\nrename from old.rs\nrename to new.rs\n";
        assert_eq!(infer_diff_file_kind(renamed, 0, 0), DiffFileKind::Renamed);

        let modified = "diff --git a/a.rs b/a.rs\n--- a/a.rs\n+++ b/a.rs\n@@ -1,2 +1,2 @@\n-old\n+new\n";
        assert_eq!(infer_diff_file_kind(modified, 1, 1), DiffFileKind::Modified);
    }

    #[test]
    fn parses_hunk_unmodified_gaps_and_line_numbers() {
        let patch = "\
diff --git a/app.rs b/app.rs
index 111..222 100644
--- a/app.rs
+++ b/app.rs
@@ -10,3 +10,3 @@ fn demo()
 context_10
-old_11
+new_11
 context_12
@@ -30,2 +30,2 @@ fn second()
-old_30
+new_30
 context_31
";
        let rows = parse_file_patch(patch);
        assert_eq!(
            rows[0],
            ParsedDiffRow::HunkSeparator {
                skipped_lines: Some(9),
                gap_start_new: Some(1),
                gap_end_new: Some(10),
                is_first: true,
                context: Some("fn demo()".into()),
                header: "@@ -10,3 +10,3 @@ fn demo()".into(),
            }
        );
        assert_eq!(
            rows[1],
            ParsedDiffRow::Line {
                kind: PatchLineKind::Context,
                old_line_no: Some(10),
                new_line_no: Some(10),
                text: "context_10".into(),
            }
        );
        assert_eq!(
            rows[2],
            ParsedDiffRow::Line {
                kind: PatchLineKind::Removed,
                old_line_no: Some(11),
                new_line_no: None,
                text: "old_11".into(),
            }
        );
        assert_eq!(
            rows[3],
            ParsedDiffRow::Line {
                kind: PatchLineKind::Added,
                old_line_no: None,
                new_line_no: Some(11),
                text: "new_11".into(),
            }
        );
        assert_eq!(
            rows[5],
            ParsedDiffRow::HunkSeparator {
                skipped_lines: Some(17),
                gap_start_new: Some(13),
                gap_end_new: Some(30),
                is_first: false,
                context: Some("fn second()".into()),
                header: "@@ -30,2 +30,2 @@ fn second()".into(),
            }
        );
    }
}
