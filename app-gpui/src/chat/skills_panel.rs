//! Project/global skill management, AI drafting, and slash-command / skills panels.

use super::*;

impl ChatWindow {
    pub(super) fn current_project_root(&self) -> Option<std::path::PathBuf> {
        self.selected_project
            .as_deref()
            .and_then(|id| self.backend.app.project(id))
            .map(|p| p.main().to_path_buf())
    }

    pub(super) fn refresh_skills(&mut self) {
        self.project_config_gen = self.project_config_gen.wrapping_add(1);
        let root = self.current_project_root();
        let project_trusted = matches!(
            self.workspace_trust,
            superviser_backend::agent::ProjectWorkspaceTrustStatus::Trusted { .. }
        );
        self.skills = skills::discover_with_trust(
            root.as_deref(),
            &self.backend.app.paths.data,
            project_trusted,
        );
        if let Some(active) = &self.active_skill
            && let Some(updated) = self.skills.iter().find(|s| s.name == active.name).cloned()
        {
            self.active_skill = Some(updated);
        } else if self.active_skill.is_some() {
            self.active_skill = None;
        }
    }

    pub(super) fn open_skill_editor(
        &mut self,
        existing: Option<Skill>,
        name_hint: &str,
        goal_hint: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let scope = existing
            .as_ref()
            .map(|s| s.scope)
            .unwrap_or_else(|| {
                if self.selected_project.is_some() {
                    SkillScope::Project
                } else {
                    SkillScope::Global
                }
            });
        let init_name = existing
            .as_ref()
            .map(|s| s.name.clone())
            .unwrap_or_else(|| skills::slugify(name_hint));
        let init_desc = existing
            .as_ref()
            .map(|s| s.description.clone())
            .unwrap_or_else(|| goal_hint.to_string());
        let init_body = existing
            .as_ref()
            .map(|s| s.instructions.clone())
            .unwrap_or_else(|| {
                if goal_hint.is_empty() {
                    String::new()
                } else {
                    goal_hint.to_string()
                }
            });

        let name_input = cx.new(|cx| {
            let mut s = InputState::new(window, cx).placeholder("e.g. code-review");
            s.set_value(init_name, window, cx);
            s
        });
        let desc_input = cx.new(|cx| {
            let mut s = InputState::new(window, cx)
                .placeholder("Short 1-line summary shown in the / menu");
            s.set_value(init_desc, window, cx);
            s
        });
        let body_input = cx.new(|cx| {
            let mut s = TextareaState::new(window, cx)
                .placeholder("Step-by-step instructions for the agent (or click Draft with AI)")
                .rows(4)
                .auto_grow(3, 8);
            s.set_value(init_body, window, cx);
            s
        });

        let desc_for_name = desc_input.clone();
        let name_sub = cx.subscribe_in(
            &name_input,
            window,
            move |_this, _, event: &InputEvent, window, cx| {
                if let InputEvent::PressEnter { .. } = event {
                    desc_for_name.update(cx, |s, cx| s.focus(window, cx));
                }
            },
        );
        let body_for_desc = body_input.clone();
        let desc_sub = cx.subscribe_in(
            &desc_input,
            window,
            move |_this, _, event: &InputEvent, window, cx| {
                if let InputEvent::PressEnter { .. } = event {
                    body_for_desc.update(cx, |s, cx| s.focus(window, cx));
                }
            },
        );

        name_input.update(cx, |s, cx| s.focus(window, cx));

        self.show_skills_panel = false;
        self.show_slash_menu = false;
        self.skill_notice = None;
        self.skill_editor = Some(SkillEditor {
            scope,
            name_input,
            desc_input,
            body_input,
            editing_original: existing,
            _subs: vec![name_sub, desc_sub],
        });
        cx.notify();
    }

    pub(super) fn save_skill_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(editor) = self.skill_editor.as_ref() else {
            return;
        };
        let scope = editor.scope;
        let name = editor.name_input.read(cx).value().to_string();
        let desc = editor.desc_input.read(cx).value().to_string();
        let body = editor.body_input.read(cx).value().to_string();
        let prev = editor.editing_original.clone();
        let root = self.current_project_root();

        match skills::save_edited_skill(
            prev.as_ref(),
            scope,
            root.as_deref(),
            &self.backend.app.paths.data,
            &name,
            &desc,
            &body,
        ) {
            Ok(saved) => {
                self.skill_editor = None;
                self.skill_notice = None;
                self.refresh_skills();
                self.active_skill = Some(saved.clone());
                self.blocks.push(ChatBlock::StatusNote {
                    text: format!(
                        "Saved {} skill `/{}`. Use `/{}` anytime to activate it.",
                        saved.scope.label().to_lowercase(),
                        saved.name,
                        saved.name
                    ),
                    is_error: false,
                });
                self.focus_composer(window, cx);
                cx.notify();
            }
            Err(e) => {
                self.skill_notice = Some((format!("{e:#}"), true));
                cx.notify();
            }
        }
    }

    pub(super) fn draft_skill_with_ai(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.skill_drafting {
            return;
        }
        let Some(editor) = self.skill_editor.as_ref() else {
            return;
        };
        let target_editor_id = editor.body_input.entity_id();
        let name_hint = editor.name_input.read(cx).value().trim().to_string();
        let desc_hint = editor.desc_input.read(cx).value().trim().to_string();
        let body_hint = editor.body_input.read(cx).value().trim().to_string();
        let goal = if !body_hint.is_empty() {
            body_hint
        } else if !desc_hint.is_empty() {
            desc_hint
        } else if !name_hint.is_empty() {
            name_hint.clone()
        } else {
            self.skill_notice = Some((
                "Type a skill name or a short idea first, then click Draft with AI.".into(),
                true,
            ));
            cx.notify();
            return;
        };
        let Some((model_id, _)) = self.loaded_explain_model() else {
            self.skill_notice = Some((
                "Load a model first to draft a skill with AI.".into(),
                true,
            ));
            cx.notify();
            return;
        };

        self.skill_drafting = true;
        self.skill_notice = Some(("Drafting skill instructions with your model…".into(), false));
        cx.notify();

        let app = self.backend.app.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let res = skills::draft_skill_with_model(&app, &name_hint, &goal, Some(&model_id))
                .await
                .map_err(|e| format!("{e:#}"));
            let _ = tx.send(res);
        });

        cx.spawn_in(window, async move |this, cx| {
            let result = rx.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.skill_drafting = false;
                let same_editor = this
                    .skill_editor
                    .as_ref()
                    .is_some_and(|e| e.body_input.entity_id() == target_editor_id);
                if same_editor {
                    match result {
                        Ok(Ok((slug, desc, body))) => {
                            if let Some(editor) = &this.skill_editor {
                                if editor.name_input.read(cx).value().trim().is_empty() && !slug.is_empty() {
                                    editor
                                        .name_input
                                        .update(cx, |s, cx| s.set_value(slug, window, cx));
                                }
                                if !desc.is_empty() {
                                    editor
                                        .desc_input
                                        .update(cx, |s, cx| s.set_value(desc, window, cx));
                                }
                                editor
                                    .body_input
                                    .update(cx, |s, cx| s.set_value(body, window, cx));
                            }
                            this.skill_notice =
                                Some(("Draft ready — review and click Save skill.".into(), false));
                        }
                        Ok(Err(err)) => {
                            this.skill_notice = Some((err, true));
                        }
                        Err(_) => {
                            this.skill_notice =
                                Some(("Skill drafting task failed unexpectedly.".into(), true));
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn delete_skill_entry(&mut self, skill: Skill, cx: &mut Context<Self>) {
        match skills::delete_skill(&skill) {
            Ok(()) => {
                if self
                    .active_skill
                    .as_ref()
                    .is_some_and(|a| a.name == skill.name)
                {
                    self.active_skill = None;
                }
                self.refresh_skills();
                self.skill_notice = None;
            }
            Err(e) => {
                self.skill_notice = Some((format!("{e:#}"), true));
            }
        }
        cx.notify();
    }

    pub(super) fn render_slash_menu(
        &self,
        query: &str,
        p: crate::theme::Palette,
        cx: &mut Context<Self>,
    ) -> Option<Stateful<Div>> {
        let items = self.slash_menu_items(query);
        if items.is_empty() {
            return None;
        }
        let selected_idx = self.slash_selected.min(items.len() - 1);
        let query_owned = query.to_string();
        let is_dark = cx.theme().mode == ThemeMode::Dark;

        Some(
            v_flex()
                .id("slash-menu-scroll")
                .track_scroll(&self.slash_menu_scroll)
                .flex_shrink_0()
                .mx_4()
                .mb_1()
                .p_2()
                .gap_1()
                .max_h(px(220.0))
                .overflow_y_scroll()
                .rounded(crate::design::radius::LG)
                .shadow(crate::design::shadow::popover(is_dark))
                .bg(p.panel)
                .child(
                    h_flex()
                        .justify_between()
                        .items_center()
                        .gap_2()
                        .px_2()
                        .pb_1()
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_xs()
                                .font_weight(gpui_kit::FontWeight::MEDIUM)
                                .text_color(p.muted)
                                .child("Slash commands & skills  ·  ↑↓ navigate  ·  Enter/Tab select  ·  Esc close"),
                        )
                        .child(
                            Button::new("slash-menu-close")
                                .ghost()
                                .xsmall()
                                .label("×")
                                .tooltip("Close (Esc)")
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.show_slash_menu = false;
                                    this.slash_dismissed_query = Some(query_owned.clone());
                                    this.focus_composer(window, cx);
                                    cx.notify();
                                })),
                        ),
                )
            .children(items.into_iter().enumerate().map(|(i, item)| {
                let is_selected = i == selected_idx;
                match item {
                    SlashMenuItem::Skill(skill) => {
                        let name = skill.name.clone();
                        let desc = skill.description.clone();
                        let scope_label = skill.scope.label();
                        h_flex()
                            .id(("slash-item", i))
                            .cursor_pointer()
                            .px_2()
                            .py(px(5.0))
                            .gap_2()
                            .items_center()
                            .rounded(px(6.0))
                            .border_1()
                            .border_color(if is_selected { p.accent } else { p.panel })
                            .when(is_selected, move |d| d.bg(p.chip))
                            .hover(move |d| d.bg(p.chip))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.activate_slash_item(
                                    SlashMenuItem::Skill(skill.clone()),
                                    window,
                                    cx,
                                );
                            }))
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .text_color(p.accent)
                                    .child(format!("/{name}")),
                            )
                            .child(Tag::secondary().small().child(scope_label))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_xs()
                                    .text_color(p.muted)
                                    .truncate()
                                    .child(desc),
                            )
                            .into_any_element()
                    }
                    SlashMenuItem::Plan => h_flex()
                        .id(("slash-item", i))
                        .cursor_pointer()
                        .px_2()
                        .py(px(5.0))
                        .gap_2()
                        .items_center()
                        .rounded(px(6.0))
                        .border_1()
                        .border_color(if is_selected { p.accent } else { p.panel })
                        .when(is_selected, move |d| d.bg(p.chip))
                        .hover(move |d| d.bg(p.chip))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.activate_slash_item(SlashMenuItem::Plan, window, cx);
                        }))
                        .child(
                            div()
                                .text_xs()
                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                .text_color(if self.chat_mode.is_plan() { p.warn } else { p.text })
                                .child("/plan"),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(p.muted)
                                .child(if self.chat_mode.is_plan() {
                                    "Switch back to Build mode (enable edits & commands)"
                                } else {
                                    "Switch to read-only Plan mode (no edits or shell commands)"
                                }),
                        )
                        .into_any_element(),
                    SlashMenuItem::Desk => h_flex()
                        .id(("slash-item", i))
                        .cursor_pointer()
                        .px_2()
                        .py(px(5.0))
                        .gap_2()
                        .items_center()
                        .rounded(crate::design::radius::SM)
                        .border_1()
                        .border_color(if is_selected { p.accent } else { p.panel })
                        .when(is_selected, move |d| d.bg(p.chip))
                        .hover(move |d| d.bg(p.chip))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.activate_slash_item(SlashMenuItem::Desk, window, cx);
                        }))
                        .child(
                            div()
                                .flex_shrink_0()
                                .text_xs()
                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                .text_color(if self.chat_mode.is_desk() { p.good } else { p.text })
                                .child("/desk"),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_xs()
                                .text_color(p.muted)
                                .child(if self.chat_mode.is_desk() {
                                    "Switch back to Build mode (show Git & code controls)"
                                } else {
                                    "Switch to Desk mode (meetings, audio transcription & documents)"
                                }),
                        )
                        .into_any_element(),
                    SlashMenuItem::Voice => {
                        let voice_active = self.is_voice_live_active();
                        h_flex()
                            .id(("slash-item", i))
                            .cursor_pointer()
                            .px_2()
                            .py(px(5.0))
                            .gap_2()
                            .items_center()
                            .rounded(crate::design::radius::SM)
                            .border_1()
                            .border_color(if is_selected { p.accent } else { p.panel })
                            .when(is_selected, move |d| d.bg(p.chip))
                            .hover(move |d| d.bg(p.chip))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.activate_slash_item(SlashMenuItem::Voice, window, cx);
                            }))
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .text_xs()
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .text_color(if voice_active { p.good } else { p.text })
                                    .child("/voice"),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_xs()
                                    .text_color(p.muted)
                                    .child(if voice_active {
                                        "Stop hands-free Voice Live listening (⌘⇧L)"
                                    } else {
                                        "Start hands-free Voice Live with Smart Listen & drag+speak (⌘⇧L)"
                                    }),
                            )
                            .into_any_element()
                    }
                    SlashMenuItem::Goal => {
                        let desc = if let Some(goal) = self.active_goal.as_deref() {
                            format!("Active goal: {goal} · `/goal clear` to exit")
                        } else {
                            format!(
                                "Start autonomous Goal mode (`/goal <objective>`, up to {GOAL_MAX_STEPS} steps)"
                            )
                        };
                        h_flex()
                            .id(("slash-item", i))
                            .cursor_pointer()
                            .px_2()
                            .py(px(5.0))
                            .gap_2()
                            .items_center()
                            .rounded(px(6.0))
                            .border_1()
                            .border_color(if is_selected { p.accent } else { p.panel })
                            .when(is_selected, move |d| d.bg(p.chip))
                            .hover(move |d| d.bg(p.chip))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.activate_slash_item(SlashMenuItem::Goal, window, cx);
                            }))
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .text_color(if self.active_goal.is_some() {
                                        p.accent
                                    } else {
                                        p.text
                                    })
                                    .child("/goal"),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_xs()
                                    .text_color(p.muted)
                                    .truncate()
                                    .child(desc),
                            )
                            .into_any_element()
                    }
                    SlashMenuItem::Tools => {
                        let ts = self.effective_toolset();
                        let label = ts.preset_label();
                        let count = ts.enabled_count();
                        let desc = format!(
                            "Active: {label} ({count} tools) · `/tools lean|all|read-only|chat-only|+apply_patch,+git_read`"
                        );
                        h_flex()
                            .id(("slash-item", i))
                            .cursor_pointer()
                            .px_2()
                            .py(px(5.0))
                            .gap_2()
                            .items_center()
                            .rounded(crate::design::radius::SM)
                            .border_1()
                            .border_color(if is_selected { p.accent } else { p.panel })
                            .when(is_selected, move |d| d.bg(p.chip))
                            .hover(move |d| d.bg(p.chip))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.activate_slash_item(SlashMenuItem::Tools, window, cx);
                            }))
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .text_color(if ts != ToolSet::default() { p.accent } else { p.text })
                                    .child("/tools"),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_xs()
                                    .text_color(p.muted)
                                    .truncate()
                                    .child(desc),
                            )
                            .into_any_element()
                    }
                    SlashMenuItem::Minimal => {
                        let min_on = self.minimal_context_enabled();
                        let desc = if min_on {
                            "Bash-only minimal context ON · `/minimal off` to restore full toolset"
                        } else {
                            "Toggle bash-only minimal context mode (minimal Step-0 prompt & tool tokens)"
                        };
                        h_flex()
                            .id(("slash-item", i))
                            .cursor_pointer()
                            .px_2()
                            .py(px(5.0))
                            .gap_2()
                            .items_center()
                            .rounded(crate::design::radius::SM)
                            .border_1()
                            .border_color(if is_selected { p.accent } else { p.panel })
                            .when(is_selected, move |d| d.bg(p.chip))
                            .hover(move |d| d.bg(p.chip))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.activate_slash_item(SlashMenuItem::Minimal, window, cx);
                            }))
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .text_color(if min_on { p.warn } else { p.text })
                                    .child("/minimal"),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_xs()
                                    .text_color(p.muted)
                                    .truncate()
                                    .child(desc),
                            )
                            .into_any_element()
                    }
                    SlashMenuItem::EditMode => {
                        let is_hashline = self.effective_edit_mode() == EditMode::Hashline;
                        let desc = if is_hashline {
                            "Hashline edit mode ON (content-hashed line anchors) · click to switch to Replace"
                        } else {
                            "Switch between Replace (default) and opt-in Hashline anchored editing"
                        };
                        h_flex()
                            .id(("slash-item", i))
                            .cursor_pointer()
                            .px_2()
                            .py(px(5.0))
                            .gap_2()
                            .items_center()
                            .rounded(crate::design::radius::SM)
                            .border_1()
                            .border_color(if is_selected { p.accent } else { p.panel })
                            .when(is_selected, move |d| d.bg(p.chip))
                            .hover(move |d| d.bg(p.chip))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.activate_slash_item(SlashMenuItem::EditMode, window, cx);
                            }))
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .text_color(if is_hashline { p.accent } else { p.text })
                                    .child("/edit-mode"),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_xs()
                                    .text_color(p.muted)
                                    .truncate()
                                    .child(desc),
                            )
                            .into_any_element()
                    }
                    SlashMenuItem::Handoff => h_flex()
                        .id(("slash-item", i))
                        .cursor_pointer()
                        .px_2()
                        .py(px(5.0))
                        .gap_2()
                        .items_center()
                        .rounded(crate::design::radius::SM)
                        .border_1()
                        .border_color(if is_selected { p.accent } else { p.panel })
                        .when(is_selected, move |d| d.bg(p.chip))
                        .hover(move |d| d.bg(p.chip))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.activate_slash_item(SlashMenuItem::Handoff, window, cx);
                        }))
                        .child(
                            div()
                                .text_xs()
                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                .text_color(p.text)
                                .child("/handoff"),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_xs()
                                .text_color(p.muted)
                                .truncate()
                                .child("Distill this thread into a clean linked child thread (`/handoff <next goal>`)"),
                        )
                        .into_any_element(),
                    SlashMenuItem::Agent => {
                        let count = self.custom_agents.len();
                        let desc = if count > 0 {
                            format!("Run a custom Markdown specialist agent ({count} found in .entropy/agents)")
                        } else {
                            "List or run custom Markdown agents (`.entropy/agents/*.md`)".into()
                        };
                        h_flex()
                            .id(("slash-item", i))
                            .cursor_pointer()
                            .px_2()
                            .py(px(5.0))
                            .gap_2()
                            .items_center()
                            .rounded(crate::design::radius::SM)
                            .border_1()
                            .border_color(if is_selected { p.accent } else { p.panel })
                            .when(is_selected, move |d| d.bg(p.chip))
                            .hover(move |d| d.bg(p.chip))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.activate_slash_item(SlashMenuItem::Agent, window, cx);
                            }))
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .text_color(p.text)
                                    .child("/agent"),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_xs()
                                    .text_color(p.muted)
                                    .truncate()
                                    .child(desc),
                            )
                            .into_any_element()
                    }
                    SlashMenuItem::Context => h_flex()
                        .id(("slash-item", i))
                        .cursor_pointer()
                        .px_2()
                        .py(px(5.0))
                        .gap_2()
                        .items_center()
                        .rounded(px(6.0))
                        .border_1()
                        .border_color(if is_selected { p.accent } else { p.panel })
                        .when(is_selected, move |d| d.bg(p.chip))
                        .hover(move |d| d.bg(p.chip))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.activate_slash_item(SlashMenuItem::Context, window, cx);
                        }))
                        .child(
                            div()
                                .text_xs()
                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                .text_color(p.text)
                                .child("/context"),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_xs()
                                .text_color(p.muted)
                                .truncate()
                                .child("Open visual context & prompt/tool token breakdown"),
                        )
                        .into_any_element(),
                    SlashMenuItem::Check => {
                        let (check_on, check_cmd) = self.post_edit_check_state();
                        let desc = match (check_on, check_cmd.as_deref()) {
                            (true, Some("lsp")) => {
                                "Disable LSP post-edit diagnostics (or use /check auto)".to_string()
                            }
                            (false, Some("lsp")) => {
                                "Enable lightweight stdio LSP diagnostics after edits (/check lsp)"
                                    .to_string()
                            }
                            (true, Some(cmd)) => format!("Disable post-edit check (`{cmd}`)"),
                            (false, Some(cmd)) => {
                                format!("Auto-run `{cmd}` after file edits (or `/check lsp`)")
                            }
                            (_, None) => {
                                "Toggle batched post-edit check (`/check lsp` or .entropy/config.toml)"
                                    .to_string()
                            }
                        };
                        h_flex()
                            .id(("slash-item", i))
                            .cursor_pointer()
                            .px_2()
                            .py(px(5.0))
                            .gap_2()
                            .items_center()
                            .rounded(px(6.0))
                            .border_1()
                            .border_color(if is_selected { p.accent } else { p.panel })
                            .when(is_selected, move |d| d.bg(p.chip))
                            .hover(move |d| d.bg(p.chip))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.activate_slash_item(SlashMenuItem::Check, window, cx);
                            }))
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .text_color(if check_on { p.good } else { p.text })
                                    .child("/check"),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_xs()
                                    .text_color(p.muted)
                                    .truncate()
                                    .child(desc),
                            )
                            .into_any_element()
                    }
                    SlashMenuItem::Review => h_flex()
                        .id(("slash-item", i))
                        .cursor_pointer()
                        .px_2()
                        .py(px(5.0))
                        .gap_2()
                        .items_center()
                        .rounded(px(6.0))
                        .border_1()
                        .border_color(if is_selected { p.accent } else { p.panel })
                        .when(is_selected, move |d| d.bg(p.chip))
                        .hover(move |d| d.bg(p.chip))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.activate_slash_item(SlashMenuItem::Review, window, cx);
                        }))
                        .child(
                            div()
                                .text_xs()
                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                .text_color(p.text)
                                .child("/review"),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_xs()
                                .text_color(p.muted)
                                .truncate()
                                .child("Fresh-context read-only diff review (strips author bias; optional ref/focus)"),
                        )
                        .into_any_element(),
                    SlashMenuItem::Doctor => h_flex()
                        .id(("slash-item", i))
                        .cursor_pointer()
                        .px_2()
                        .py(px(5.0))
                        .gap_2()
                        .items_center()
                        .rounded(px(6.0))
                        .border_1()
                        .border_color(if is_selected { p.accent } else { p.panel })
                        .when(is_selected, move |d| d.bg(p.chip))
                        .hover(move |d| d.bg(p.chip))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.activate_slash_item(SlashMenuItem::Doctor, window, cx);
                        }))
                        .child(
                            div()
                                .text_xs()
                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                .text_color(p.text)
                                .child("/doctor"),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_xs()
                                .text_color(p.muted)
                                .truncate()
                                .child("Audit CLAUDE.md/AGENTS.md, MEMORY.md, hidden paths, Stop gate & Auto+Judge setup"),
                        )
                        .into_any_element(),
                    SlashMenuItem::Shell => {
                        let shell_on = self.persistent_shell_enabled();
                        let desc = if shell_on {
                            "Persistent shell ON (`cwd` & env persist across turns · `/shell reset` or `/shell off`)"
                        } else {
                            "Enable persistent shell (`cwd` & exported env persist across `bash` turns)"
                        };
                        h_flex()
                            .id(("slash-item", i))
                            .cursor_pointer()
                            .px_2()
                            .py(px(5.0))
                            .gap_2()
                            .items_center()
                            .rounded(px(6.0))
                            .border_1()
                            .border_color(if is_selected { p.accent } else { p.panel })
                            .when(is_selected, move |d| d.bg(p.chip))
                            .hover(move |d| d.bg(p.chip))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.activate_slash_item(SlashMenuItem::Shell, window, cx);
                            }))
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .text_color(if shell_on { p.good } else { p.text })
                                    .child("/shell"),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_xs()
                                    .text_color(p.muted)
                                    .truncate()
                                    .child(desc),
                            )
                            .into_any_element()
                    }
                    SlashMenuItem::WebSearch => {
                        let avail = self.web_search_available();
                        let ws_on = avail && self.web_search_enabled();
                        let provider = self.effective_web_search_provider().as_str();
                        let desc = if !avail {
                            "Requires Internet & web tools enabled in Project settings".to_string()
                        } else if ws_on {
                            format!(
                                "Web search ON ({provider}) · `/web-search off` or switch provider (duckduckgo, searxng, firecrawl, kagi, brave, tavily, exa)"
                            )
                        } else {
                            format!(
                                "Enable opt-in web search ({provider}, 0 idle tokens when off)"
                            )
                        };
                        h_flex()
                            .id(("slash-item", i))
                            .cursor_pointer()
                            .px_2()
                            .py(px(5.0))
                            .gap_2()
                            .items_center()
                            .rounded(px(6.0))
                            .border_1()
                            .border_color(if is_selected { p.accent } else { p.panel })
                            .when(is_selected, move |d| d.bg(p.chip))
                            .hover(move |d| d.bg(p.chip))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.activate_slash_item(SlashMenuItem::WebSearch, window, cx);
                            }))
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .text_color(if ws_on { p.accent } else { p.text })
                                    .child("/web-search"),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_xs()
                                    .text_color(p.muted)
                                    .truncate()
                                    .child(desc),
                            )
                            .into_any_element()
                    }
                    SlashMenuItem::Tasks => {
                        let done = self
                            .tasks
                            .iter()
                            .filter(|t| t.status == TaskStatus::Done)
                            .count();
                        let total = self.tasks.len();
                        let desc = if total > 0 {
                            format!("Toggle shared task checklist ({done}/{total} done)")
                        } else {
                            "Show the chat's shared task checklist (populated by Entropy's `tasks` tool)".to_string()
                        };
                        h_flex()
                            .id(("slash-item", i))
                            .cursor_pointer()
                            .px_2()
                            .py(px(5.0))
                            .gap_2()
                            .items_center()
                            .rounded(px(6.0))
                            .border_1()
                            .border_color(if is_selected { p.accent } else { p.panel })
                            .when(is_selected, move |d| d.bg(p.chip))
                            .hover(move |d| d.bg(p.chip))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.activate_slash_item(SlashMenuItem::Tasks, window, cx);
                            }))
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .text_color(if total > 0 { p.accent } else { p.text })
                                    .child("/tasks"),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_xs()
                                    .text_color(p.muted)
                                    .truncate()
                                    .child(desc),
                            )
                            .into_any_element()
                    }
                    SlashMenuItem::PrWatch => {
                        let active_watch = self.active_pr_watch();
                        let desc = match &active_watch {
                            Some(w) => format!(
                                "PR #{} ({}) · toggle watch panel or `/watch-pr auto-fix|auto-merge|new-thread|unwatch`",
                                w.pr_number,
                                w.badge_label()
                            ),
                            None => "Watch the current branch's GitHub PR for CI failures, reviews, auto-fix, or auto-merge".to_string(),
                        };
                        h_flex()
                            .id(("slash-item", i))
                            .cursor_pointer()
                            .px_2()
                            .py(px(5.0))
                            .gap_2()
                            .items_center()
                            .rounded(px(6.0))
                            .border_1()
                            .border_color(if is_selected { p.accent } else { p.panel })
                            .when(is_selected, move |d| d.bg(p.chip))
                            .hover(move |d| d.bg(p.chip))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.activate_slash_item(SlashMenuItem::PrWatch, window, cx);
                            }))
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .text_color(if active_watch.is_some() { p.accent } else { p.text })
                                    .child("/watch-pr"),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_xs()
                                    .text_color(p.muted)
                                    .truncate()
                                    .child(desc),
                            )
                            .into_any_element()
                    }
                    SlashMenuItem::Memory => {
                        let count = self.project_memory_note_count();
                        let desc = if count > 0 {
                            format!(
                                "View or edit compact project memory (.entropy/MEMORY.md · {count} note{})",
                                if count == 1 { "" } else { "s" }
                            )
                        } else {
                            "Save durable project notes in .entropy/MEMORY.md (/memory add <note>)"
                                .to_string()
                        };
                        h_flex()
                            .id(("slash-item", i))
                            .cursor_pointer()
                            .px_2()
                            .py(px(5.0))
                            .gap_2()
                            .items_center()
                            .rounded(px(6.0))
                            .border_1()
                            .border_color(if is_selected { p.accent } else { p.panel })
                            .when(is_selected, move |d| d.bg(p.chip))
                            .hover(move |d| d.bg(p.chip))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.activate_slash_item(SlashMenuItem::Memory, window, cx);
                            }))
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .text_color(if count > 0 { p.accent } else { p.text })
                                    .child("/memory"),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_xs()
                                    .text_color(p.muted)
                                    .truncate()
                                    .child(desc),
                            )
                            .into_any_element()
                    }
                    SlashMenuItem::Learn => h_flex()
                        .id(("slash-item", i))
                        .cursor_pointer()
                        .px_2()
                        .py(px(5.0))
                        .gap_2()
                        .items_center()
                        .rounded(px(6.0))
                        .border_1()
                        .border_color(if is_selected { p.accent } else { p.panel })
                        .when(is_selected, move |d| d.bg(p.chip))
                        .hover(move |d| d.bg(p.chip))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.activate_slash_item(SlashMenuItem::Learn, window, cx);
                        }))
                        .child(
                            div()
                                .text_xs()
                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                .text_color(p.accent)
                                .child("/learn"),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(p.muted)
                                .child("Distill durable project lessons from this chat into .entropy/MEMORY.md"),
                        )
                        .into_any_element(),
                    SlashMenuItem::Undo => h_flex()
                        .id(("slash-item", i))
                        .cursor_pointer()
                        .px_2()
                        .py(px(5.0))
                        .gap_2()
                        .items_center()
                        .rounded(px(6.0))
                        .border_1()
                        .border_color(if is_selected { p.accent } else { p.panel })
                        .when(is_selected, move |d| d.bg(p.chip))
                        .hover(move |d| d.bg(p.chip))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.activate_slash_item(SlashMenuItem::Undo, window, cx);
                        }))
                        .child(
                            div()
                                .text_xs()
                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                .text_color(p.text)
                                .child("/undo"),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(p.muted)
                                .child("Restore workspace files to the previous turn checkpoint"),
                        )
                        .into_any_element(),
                    SlashMenuItem::Redo => h_flex()
                        .id(("slash-item", i))
                        .cursor_pointer()
                        .px_2()
                        .py(px(5.0))
                        .gap_2()
                        .items_center()
                        .rounded(px(6.0))
                        .border_1()
                        .border_color(if is_selected { p.accent } else { p.panel })
                        .when(is_selected, move |d| d.bg(p.chip))
                        .hover(move |d| d.bg(p.chip))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.activate_slash_item(SlashMenuItem::Redo, window, cx);
                        }))
                        .child(
                            div()
                                .text_xs()
                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                .text_color(if self.can_redo { p.accent } else { p.text })
                                .child("/redo"),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(p.muted)
                                .child("Re-apply the most recently undone workspace checkpoint"),
                        )
                        .into_any_element(),
                    SlashMenuItem::Trust => {
                        let desc = match &self.workspace_trust {
                            superviser_backend::agent::ProjectWorkspaceTrustStatus::Trusted { .. } => {
                                "Workspace .entropy/config.toml is trusted (`/trust revoke` to revoke)"
                            }
                            superviser_backend::agent::ProjectWorkspaceTrustStatus::Untrusted { .. } => {
                                "Inspect or trust project .entropy/config.toml (`/trust allow` | `/trust status`)"
                            }
                            superviser_backend::agent::ProjectWorkspaceTrustStatus::SafeOnly => {
                                "Project .entropy/config.toml has safe settings only (`/trust status`)"
                            }
                            superviser_backend::agent::ProjectWorkspaceTrustStatus::NoProjectConfig => {
                                "Inspect workspace trust status for .entropy/config.toml"
                            }
                        };
                        let tint = if matches!(
                            self.workspace_trust,
                            superviser_backend::agent::ProjectWorkspaceTrustStatus::Untrusted { .. }
                        ) {
                            p.warn
                        } else {
                            p.text
                        };
                        h_flex()
                            .id(("slash-item", i))
                            .cursor_pointer()
                            .px_2()
                            .py(px(5.0))
                            .gap_2()
                            .items_center()
                            .rounded(px(6.0))
                            .border_1()
                            .border_color(if is_selected { p.accent } else { p.panel })
                            .when(is_selected, move |d| d.bg(p.chip))
                            .hover(move |d| d.bg(p.chip))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.activate_slash_item(SlashMenuItem::Trust, window, cx);
                            }))
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .text_color(tint)
                                    .child("/trust"),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_xs()
                                    .text_color(p.muted)
                                    .truncate()
                                    .child(desc),
                            )
                            .into_any_element()
                    }
                    SlashMenuItem::Mcp => h_flex()
                        .id(("slash-item", i))
                        .cursor_pointer()
                        .px_2()
                        .py(px(5.0))
                        .gap_2()
                        .items_center()
                        .rounded(px(6.0))
                        .border_1()
                        .border_color(if is_selected { p.accent } else { p.panel })
                        .when(is_selected, move |d| d.bg(p.chip))
                        .hover(move |d| d.bg(p.chip))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.activate_slash_item(SlashMenuItem::Mcp, window, cx);
                        }))
                        .child(
                            div()
                                .text_xs()
                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                .text_color(p.text)
                                .child("/mcp"),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(p.muted)
                                .child("Inspect MCP servers, toggle tools (`/mcp tools <server>`), OAuth (`/mcp auth`), or `/mcp reconnect`"),
                        )
                        .into_any_element(),
                    SlashMenuItem::Import => h_flex()
                        .id(("slash-item", i))
                        .cursor_pointer()
                        .px_2()
                        .py(px(5.0))
                        .gap_2()
                        .items_center()
                        .rounded(px(6.0))
                        .border_1()
                        .border_color(if is_selected { p.accent } else { p.panel })
                        .when(is_selected, move |d| d.bg(p.chip))
                        .hover(move |d| d.bg(p.chip))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.activate_slash_item(SlashMenuItem::Import, window, cx);
                        }))
                        .child(
                            div()
                                .text_xs()
                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                .text_color(p.text)
                                .child("/import"),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(p.muted)
                                .child("Migrate MCP servers or skills (`/import skills`) from other harnesses (dry run)"),
                        )
                        .into_any_element(),
                    SlashMenuItem::Compact => h_flex()
                        .id(("slash-item", i))
                        .cursor_pointer()
                        .px_2()
                        .py(px(5.0))
                        .gap_2()
                        .items_center()
                        .rounded(px(6.0))
                        .border_1()
                        .border_color(if is_selected { p.accent } else { p.panel })
                        .when(is_selected, move |d| d.bg(p.chip))
                        .hover(move |d| d.bg(p.chip))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.activate_slash_item(SlashMenuItem::Compact, window, cx);
                        }))
                        .child(
                            div()
                                .text_xs()
                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                .text_color(p.text)
                                .child("/compact"),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(p.muted)
                                .child("Summarize earlier turns (`/compact [focus]`, queues while busy)"),
                        )
                        .into_any_element(),
                    SlashMenuItem::Export => h_flex()
                        .id(("slash-item", i))
                        .cursor_pointer()
                        .px_2()
                        .py(px(5.0))
                        .gap_2()
                        .items_center()
                        .rounded(px(6.0))
                        .border_1()
                        .border_color(if is_selected { p.accent } else { p.panel })
                        .when(is_selected, move |d| d.bg(p.chip))
                        .hover(move |d| d.bg(p.chip))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.activate_slash_item(SlashMenuItem::Export, window, cx);
                        }))
                        .child(
                            div()
                                .text_xs()
                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                .text_color(p.text)
                                .child("/export"),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(p.muted)
                                .child("Export secret-masked transcript (`/export [md|json] [path]`)"),
                        )
                        .into_any_element(),
                    SlashMenuItem::Fork => h_flex()
                        .id(("slash-item", i))
                        .cursor_pointer()
                        .px_2()
                        .py(px(5.0))
                        .gap_2()
                        .items_center()
                        .rounded(px(6.0))
                        .border_1()
                        .border_color(if is_selected { p.accent } else { p.panel })
                        .when(is_selected, move |d| d.bg(p.chip))
                        .hover(move |d| d.bg(p.chip))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.activate_slash_item(SlashMenuItem::Fork, window, cx);
                        }))
                        .child(
                            div()
                                .text_xs()
                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                .text_color(p.text)
                                .child("/fork"),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(p.muted)
                                .child("Branch this chat into a new copy from here"),
                        )
                        .into_any_element(),
                    SlashMenuItem::Secret => h_flex()
                        .id(("slash-item", i))
                        .cursor_pointer()
                        .px_2()
                        .py(px(5.0))
                        .gap_2()
                        .items_center()
                        .rounded(px(6.0))
                        .border_1()
                        .border_color(if is_selected { p.accent } else { p.panel })
                        .when(is_selected, move |d| d.bg(p.chip))
                        .hover(move |d| d.bg(p.chip))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.activate_slash_item(SlashMenuItem::Secret, window, cx);
                        }))
                        .child(
                            div()
                                .text_xs()
                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                .text_color(p.text)
                                .child("/secret"),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(p.muted)
                                .child("Attach masked env secret or 1Password ref (`/secret NAME=VALUE`)"),
                        )
                        .into_any_element(),
                    SlashMenuItem::SideChat => h_flex()
                        .id(("slash-item", i))
                        .cursor_pointer()
                        .px_2()
                        .py(px(5.0))
                        .gap_2()
                        .items_center()
                        .rounded(px(6.0))
                        .border_1()
                        .border_color(if is_selected { p.accent } else { p.panel })
                        .when(is_selected, move |d| d.bg(p.chip))
                        .hover(move |d| d.bg(p.chip))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.activate_slash_item(SlashMenuItem::SideChat, window, cx);
                        }))
                        .child(
                            div()
                                .text_xs()
                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                .text_color(p.text)
                                .child("/btw"),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(p.muted)
                                .child("Ask a quick side question without polluting this thread"),
                        )
                        .into_any_element(),
                    SlashMenuItem::Clear => h_flex()
                        .id(("slash-item", i))
                        .cursor_pointer()
                        .px_2()
                        .py(px(5.0))
                        .gap_2()
                        .items_center()
                        .rounded(px(6.0))
                        .border_1()
                        .border_color(if is_selected { p.accent } else { p.panel })
                        .when(is_selected, move |d| d.bg(p.chip))
                        .hover(move |d| d.bg(p.chip))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.activate_slash_item(SlashMenuItem::Clear, window, cx);
                        }))
                        .child(
                            div()
                                .text_xs()
                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                .text_color(p.text)
                                .child("/clear"),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(p.muted)
                                .child("Start a fresh context above a New session divider"),
                        )
                        .into_any_element(),
                    SlashMenuItem::NewSkill => h_flex()
                        .id(("slash-item", i))
                        .cursor_pointer()
                        .px_2()
                        .py(px(5.0))
                        .gap_2()
                        .items_center()
                        .rounded(px(6.0))
                        .border_1()
                        .border_color(if is_selected { p.accent } else { p.panel })
                        .when(is_selected, move |d| d.bg(p.chip))
                        .hover(move |d| d.bg(p.chip))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.activate_slash_item(SlashMenuItem::NewSkill, window, cx);
                        }))
                        .child(
                            div()
                                .text_xs()
                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                .text_color(p.text)
                                .child("/new-skill"),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(p.muted)
                                .child("Create a new reusable project or global skill"),
                        )
                        .into_any_element(),
                    SlashMenuItem::ListSkills => h_flex()
                        .id(("slash-item", i))
                        .cursor_pointer()
                        .px_2()
                        .py(px(5.0))
                        .gap_2()
                        .items_center()
                        .rounded(px(6.0))
                        .border_1()
                        .border_color(if is_selected { p.accent } else { p.panel })
                        .when(is_selected, move |d| d.bg(p.chip))
                        .hover(move |d| d.bg(p.chip))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.activate_slash_item(SlashMenuItem::ListSkills, window, cx);
                        }))
                        .child(
                            div()
                                .text_xs()
                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                .text_color(p.text)
                                .child("/skills"),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_xs()
                                .text_color(p.muted)
                                .child(format!(
                                    "Browse & manage saved skills ({})",
                                    self.skills.len()
                                )),
                        )
                        .into_any_element(),
                }
            }))
        )
    }

    pub(super) fn render_skills_panel(
        &self,
        p: crate::theme::Palette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        v_flex()
            .id("skills-panel-scroll")
            .flex_shrink_0()
            .mx_4()
            .mb_2()
            .p_3()
            .gap_2()
            .max_h(px(260.0))
            .overflow_y_scroll()
            .rounded(px(8.0))
            .border_1()
            .border_color(p.line)
            .bg(p.panel)
            .child(
                h_flex()
                    .justify_between()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .text_sm()
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .child("Skills"),
                    )
                    .child(
                        h_flex()
                            .gap_1()
                            .child(
                                Button::new("skills-panel-new")
                                    .primary()
                                    .xsmall()
                                    .label("+ New skill")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.open_skill_editor(None, "", "", window, cx);
                                    })),
                            )
                            .child(
                                Button::new("skills-panel-close")
                                    .ghost()
                                    .xsmall()
                                    .label("Close")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.show_skills_panel = false;
                                        this.focus_composer(window, cx);
                                        cx.notify();
                                    })),
                            ),
                    ),
            )
            .when_some(self.skill_notice.as_ref(), |col, (msg, is_err)| {
                col.child(
                    div()
                        .text_xs()
                        .text_color(if *is_err { p.bad } else { p.muted })
                        .child(msg.clone()),
                )
            })
            .when(self.skills.is_empty(), |col| {
                col.child(div().text_xs().text_color(p.muted).child(
                    "No skills yet. Click “+ New skill” or type /new-skill to save reusable instructions (stored in .entropy/skills/).",
                ))
            })
            .children(self.skills.iter().cloned().enumerate().map(|(i, skill)| {
                let s_use = skill.clone();
                let s_edit = skill.clone();
                let s_del = skill.clone();
                h_flex()
                    .px_2()
                    .py_1()
                    .gap_2()
                    .items_center()
                    .rounded(px(6.0))
                    .bg(p.bg)
                    .border_1()
                    .border_color(p.line)
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .child(
                                h_flex()
                                    .gap_2()
                                    .items_center()
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                            .text_color(p.accent)
                                            .child(format!("/{}", skill.name)),
                                    )
                                    .child(Tag::secondary().small().child(skill.scope.label())),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(p.muted)
                                    .truncate()
                                    .child(skill.description.clone()),
                            ),
                    )
                    .child(
                        Button::new(("skill-use", i))
                            .primary()
                            .xsmall()
                            .label("Use")
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.active_skill = Some(s_use.clone());
                                this.show_skills_panel = false;
                                this.focus_composer(window, cx);
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new(("skill-edit", i))
                            .xsmall()
                            .label("Edit")
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.open_skill_editor(Some(s_edit.clone()), "", "", window, cx);
                            })),
                    )
                    .child({
                        let confirming = self.confirm_delete_skill.as_deref() == Some(skill.name.as_str());
                        let name_confirm = skill.name.clone();
                        if confirming {
                            h_flex()
                                .gap_1()
                                .child(
                                    Button::new(("skill-del-confirm", i))
                                        .danger()
                                        .xsmall()
                                        .label("Delete")
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.confirm_delete_skill = None;
                                            this.delete_skill_entry(s_del.clone(), cx);
                                        })),
                                )
                                .child(
                                    Button::new(("skill-del-cancel", i))
                                        .ghost()
                                        .xsmall()
                                        .label("Cancel")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.confirm_delete_skill = None;
                                            cx.notify();
                                        })),
                                )
                                .into_any_element()
                        } else {
                            Button::new(("skill-del", i))
                                .ghost()
                                .xsmall()
                                .icon(IconName::Trash)
                                .tooltip("Delete skill")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.confirm_delete_skill = Some(name_confirm.clone());
                                    cx.notify();
                                }))
                                .into_any_element()
                        }
                    })
            }))
    }

    pub(super) fn render_skill_editor(
        &self,
        editor: &SkillEditor,
        p: crate::theme::Palette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let has_project = self.selected_project.is_some();
        let has_loaded_model = self.loaded_explain_model().is_some();
        let title = if editor.editing_original.is_some() {
            "Edit skill"
        } else {
            "New skill"
        };

        v_flex()
            .id("skill-editor-scroll")
            .flex_shrink_0()
            .mx_4()
            .mb_2()
            .p_3()
            .gap_2()
            .max_h(px(360.0))
            .overflow_y_scrollbar()
            .rounded(crate::design::radius::MD)
            .border_1()
            .border_color(p.accent.opacity(0.6))
            .bg(p.panel)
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
                    .child(
                        h_flex()
                            .gap_1()
                            .items_center()
                            .child(
                                Button::new("skill-scope-project")
                                    .when(editor.scope == SkillScope::Project, |b| b.primary())
                                    .xsmall()
                                    .disabled(!has_project)
                                    .label("Project")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        if let Some(ed) = &mut this.skill_editor {
                                            ed.scope = SkillScope::Project;
                                            cx.notify();
                                        }
                                    })),
                            )
                            .child(
                                Button::new("skill-scope-global")
                                    .when(editor.scope == SkillScope::Global, |b| b.primary())
                                    .xsmall()
                                    .label("Global")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        if let Some(ed) = &mut this.skill_editor {
                                            ed.scope = SkillScope::Global;
                                            cx.notify();
                                        }
                                    })),
                            ),
                    ),
            )
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        v_flex()
                            .w(px(190.0))
                            .gap_1()
                            .child(div().text_xs().text_color(p.muted).child("Slash name"))
                            .child(Input::new(&editor.name_input).small()),
                    )
                    .child(
                        v_flex()
                            .flex_1()
                            .gap_1()
                            .child(div().text_xs().text_color(p.muted).child("Description"))
                            .child(Input::new(&editor.desc_input).small()),
                    ),
            )
            .child(
                v_flex()
                    .gap_1()
                    .child(
                        div()
                            .text_xs()
                            .text_color(p.muted)
                            .child("Instructions (saved as SKILL.md)"),
                    )
                    .child(Textarea::new(&editor.body_input)),
            )
            .when_some(self.skill_notice.as_ref(), |col, (msg, is_err)| {
                col.child(
                    div()
                        .text_xs()
                        .text_color(if *is_err { p.bad } else { p.muted })
                        .child(msg.clone()),
                )
            })
            .child(
                h_flex()
                    .justify_between()
                    .items_center()
                    .gap_2()
                    .child(
                        Button::new("skill-draft-ai")
                            .xsmall()
                            .disabled(self.skill_drafting || !has_loaded_model)
                            .label(if self.skill_drafting {
                                "Drafting…"
                            } else if has_loaded_model {
                                "Draft with AI"
                            } else {
                                "Load a model to draft with AI"
                            })
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.draft_skill_with_ai(window, cx);
                            })),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .child(
                                Button::new("skill-cancel")
                                    .small()
                                    .label("Cancel")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.skill_editor = None;
                                        this.skill_notice = None;
                                        this.focus_composer(window, cx);
                                        cx.notify();
                                    })),
                            )
                            .child(
                                Button::new("skill-save")
                                    .primary()
                                    .small()
                                    .label("Save skill")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.save_skill_editor(window, cx);
                                    })),
                            ),
                    ),
            )
    }

    // --- Compact Project Memory (.entropy/MEMORY.md) ---

    pub(super) fn refresh_project_memory(&mut self, cx: &mut Context<Self>) {
        let origin_project = self.selected_project.clone();
        self.memory_load_gen = self.memory_load_gen.wrapping_add(1);
        let req_gen = self.memory_load_gen;
        let Some(root) = self.current_project_root() else {
            self.cached_project_memory = None;
            return;
        };
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn_blocking(move || {
            let loaded = superviser_backend::agent::load_project_memory(&root);
            let _ = tx.send(loaded);
        });
        cx.spawn(async move |this, cx| {
            let Ok(loaded) = rx.await else {
                return;
            };
            let _ = this.update(cx, |this, cx| {
                if this.memory_load_gen != req_gen || this.selected_project != origin_project {
                    return;
                }
                this.cached_project_memory = loaded;
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn project_memory_note_count(&self) -> usize {
        self.cached_project_memory
            .as_deref()
            .map(|text| {
                text.lines()
                    .map(str::trim)
                    .filter(|l| !l.is_empty() && !l.starts_with('#'))
                    .count()
            })
            .unwrap_or(0)
    }

    pub(super) fn toggle_memory_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.refresh_project_memory(cx);
        self.show_memory_panel = !self.show_memory_panel;
        self.confirm_clear_memory = false;
        self.memory_notice = None;
        if self.show_memory_panel {
            self.show_skills_panel = false;
            self.skill_editor = None;
            self.memory_input.update(cx, |s, cx| s.focus(window, cx));
        } else {
            self.focus_composer(window, cx);
        }
        cx.notify();
    }

    pub(super) fn handle_memory_command(
        &mut self,
        arg: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let trimmed = arg.trim();
        if trimmed.is_empty() {
            self.toggle_memory_panel(window, cx);
            return;
        }
        let Some(root) = self.current_project_root() else {
            self.blocks.push(ChatBlock::StatusNote {
                text: "Select a project first to manage `.entropy/MEMORY.md`.".into(),
                is_error: true,
            });
            cx.notify();
            return;
        };
        let origin_project = self.selected_project.clone();
        let origin_chat = self.chat_gen;
        self.memory_load_gen = self.memory_load_gen.wrapping_add(1);
        let req_gen = self.memory_load_gen;
        if trimmed.eq_ignore_ascii_case("clear") {
            let (tx, rx) = tokio::sync::oneshot::channel();
            self.backend.tokio.spawn_blocking(move || {
                let res = superviser_backend::agent::clear_project_memory(&root)
                    .map(|removed| {
                        let fresh = superviser_backend::agent::load_project_memory(&root);
                        (removed, fresh)
                    })
                    .map_err(|e| format!("{e:#}"));
                let _ = tx.send(res);
            });
            cx.spawn(async move |this, cx| {
                let Ok(res) = rx.await else {
                    return;
                };
                let _ = this.update(cx, |this, cx| {
                    let same_project = this.selected_project == origin_project;
                    match res {
                        Ok((removed, fresh)) => {
                            if same_project && this.memory_load_gen == req_gen {
                                this.cached_project_memory = fresh;
                                this.confirm_clear_memory = false;
                            }
                            if this.chat_gen == origin_chat {
                                this.blocks.push(ChatBlock::StatusNote {
                                    text: if removed {
                                        "Cleared project memory (`.entropy/MEMORY.md`).".into()
                                    } else {
                                        "Project memory is already empty.".into()
                                    },
                                    is_error: false,
                                });
                                this.scroll_if_following();
                            }
                        }
                        Err(e) => {
                            if this.chat_gen == origin_chat {
                                this.blocks.push(ChatBlock::StatusNote {
                                    text: format!("Could not clear project memory: {e}"),
                                    is_error: true,
                                });
                                this.scroll_if_following();
                            }
                        }
                    }
                    cx.notify();
                });
            })
            .detach();
            return;
        }
        let note = trimmed
            .strip_prefix("add ")
            .or_else(|| trimmed.strip_prefix("ADD "))
            .unwrap_or(trimmed)
            .trim()
            .to_string();
        let note_bg = note.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn_blocking(move || {
            let res = superviser_backend::agent::append_project_memory(&root, &note_bg)
                .map(|(_, added)| {
                    let fresh = superviser_backend::agent::load_project_memory(&root);
                    (added, fresh)
                })
                .map_err(|e| format!("{e:#}"));
            let _ = tx.send(res);
        });
        cx.spawn(async move |this, cx| {
            let Ok(res) = rx.await else {
                return;
            };
            let _ = this.update(cx, |this, cx| {
                let same_project = this.selected_project == origin_project;
                match res {
                    Ok((added, fresh)) => {
                        if same_project && this.memory_load_gen == req_gen {
                            this.cached_project_memory = fresh;
                        }
                        if this.chat_gen == origin_chat {
                            this.blocks.push(ChatBlock::StatusNote {
                                text: if added {
                                    format!("Saved to `.entropy/MEMORY.md`: {note}")
                                } else {
                                    "That note is already in `.entropy/MEMORY.md`.".into()
                                },
                                is_error: false,
                            });
                            this.scroll_if_following();
                        }
                    }
                    Err(e) => {
                        if this.chat_gen == origin_chat {
                            this.blocks.push(ChatBlock::StatusNote {
                                text: format!("Could not save project memory: {e}"),
                                is_error: true,
                            });
                            this.scroll_if_following();
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn add_project_memory_from_input(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let note = self.memory_input.read(cx).value().trim().to_string();
        if note.is_empty() {
            return;
        }
        let Some(root) = self.current_project_root() else {
            self.memory_notice = Some(("Select a project first.".into(), true));
            cx.notify();
            return;
        };
        let origin_project = self.selected_project.clone();
        self.memory_load_gen = self.memory_load_gen.wrapping_add(1);
        let req_gen = self.memory_load_gen;
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn_blocking(move || {
            let res = superviser_backend::agent::append_project_memory(&root, &note)
                .map(|(_, added)| {
                    let fresh = superviser_backend::agent::load_project_memory(&root);
                    (added, fresh)
                })
                .map_err(|e| format!("{e:#}"));
            let _ = tx.send(res);
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(res) = rx.await else {
                return;
            };
            let _ = this.update_in(cx, |this, window, cx| {
                if this.selected_project != origin_project {
                    return;
                }
                match res {
                    Ok((added, fresh)) => {
                        if this.memory_load_gen == req_gen {
                            this.cached_project_memory = fresh;
                        }
                        this.memory_input
                            .update(cx, |s, cx| s.set_value("", window, cx));
                        this.confirm_clear_memory = false;
                        this.memory_notice = Some((
                            if added {
                                "Added note to .entropy/MEMORY.md.".into()
                            } else {
                                "That note is already saved.".into()
                            },
                            false,
                        ));
                    }
                    Err(e) => {
                        this.memory_notice = Some((e, true));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn clear_project_memory_confirmed(&mut self, cx: &mut Context<Self>) {
        let Some(root) = self.current_project_root() else {
            return;
        };
        let origin_project = self.selected_project.clone();
        self.memory_load_gen = self.memory_load_gen.wrapping_add(1);
        let req_gen = self.memory_load_gen;
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn_blocking(move || {
            let res = superviser_backend::agent::clear_project_memory(&root)
                .map(|_| superviser_backend::agent::load_project_memory(&root))
                .map_err(|e| format!("{e:#}"));
            let _ = tx.send(res);
        });
        cx.spawn(async move |this, cx| {
            let Ok(res) = rx.await else {
                return;
            };
            let _ = this.update(cx, |this, cx| {
                if this.selected_project != origin_project {
                    return;
                }
                match res {
                    Ok(fresh) => {
                        if this.memory_load_gen == req_gen {
                            this.cached_project_memory = fresh;
                        }
                        this.confirm_clear_memory = false;
                        this.memory_notice = Some(("Cleared .entropy/MEMORY.md.".into(), false));
                    }
                    Err(e) => {
                        this.memory_notice = Some((e, true));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn render_memory_panel(
        &self,
        p: crate::theme::Palette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let notes: Vec<String> = self
            .cached_project_memory
            .as_deref()
            .map(|raw| {
                raw.lines()
                    .map(str::trim)
                    .filter(|l| !l.is_empty() && !l.starts_with('#'))
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let has_notes = !notes.is_empty();

        v_flex()
            .id("memory-panel-scroll")
            .flex_shrink_0()
            .mx_4()
            .mb_2()
            .p_3()
            .gap_2()
            .max_h(px(260.0))
            .overflow_y_scroll()
            .rounded(px(8.0))
            .border_1()
            .border_color(p.line)
            .bg(p.panel)
            .child(
                h_flex()
                    .justify_between()
                    .items_center()
                    .gap_2()
                    .child(
                        h_flex()
                            .items_center()
                            .gap_1p5()
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .child("Project Memory"),
                            )
                            .child(Tag::secondary().small().child(".entropy/MEMORY.md")),
                    )
                    .child(
                        h_flex()
                            .gap_1()
                            .items_center()
                            .when(self.active_session.is_some() && self.engine == ChatEngine::Builtin, |row| {
                                row.child(
                                    Button::new("memory-learn-btn")
                                        .ghost()
                                        .xsmall()
                                        .disabled(self.learning_memory || self.busy)
                                        .label(if self.learning_memory {
                                            "Learning…"
                                        } else {
                                            "Learn from chat"
                                        })
                                        .tooltip("Distill durable project lessons from this chat into .entropy/MEMORY.md (/learn)")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.learn_memory_from_chat(None, true, cx);
                                        })),
                                )
                            })
                            .when(has_notes && !self.confirm_clear_memory, |row| {
                                row.child(
                                    Button::new("memory-clear-ask")
                                        .ghost()
                                        .xsmall()
                                        .label("Clear")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.confirm_clear_memory = true;
                                            cx.notify();
                                        })),
                                )
                            })
                            .when(self.confirm_clear_memory, |row| {
                                row.child(
                                    Button::new("memory-clear-confirm")
                                        .danger()
                                        .xsmall()
                                        .label("Confirm clear")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.clear_project_memory_confirmed(cx);
                                        })),
                                )
                                .child(
                                    Button::new("memory-clear-cancel")
                                        .ghost()
                                        .xsmall()
                                        .label("Cancel")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.confirm_clear_memory = false;
                                            cx.notify();
                                        })),
                                )
                            })
                            .child(
                                Button::new("memory-panel-close")
                                    .ghost()
                                    .xsmall()
                                    .label("Close")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.show_memory_panel = false;
                                        this.confirm_clear_memory = false;
                                        this.memory_notice = None;
                                        this.focus_composer(window, cx);
                                        cx.notify();
                                    })),
                            ),
                    ),
            )
            .when_some(self.memory_notice.as_ref(), |col, (msg, is_err)| {
                col.child(
                    div()
                        .text_xs()
                        .text_color(if *is_err { p.bad } else { p.muted })
                        .child(msg.clone()),
                )
            })
            .child(
                h_flex()
                    .gap_1p5()
                    .items_center()
                    .child(div().flex_1().min_w_0().child(Input::new(&self.memory_input).small()))
                    .child(
                        Button::new("memory-add-btn")
                            .primary()
                            .xsmall()
                            .label("Add note")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.add_project_memory_from_input(window, cx);
                            })),
                    ),
            )
            .when(!has_notes, |col| {
                col.child(div().text_xs().text_color(p.muted).child(
                    "No project memory saved yet. Notes added here (or via `/memory add <note>`) are capped at ~750 tokens and automatically injected into every built-in turn.",
                ))
            })
            .children(notes.into_iter().map(|line| {
                div()
                    .px_2()
                    .py_1()
                    .rounded(px(5.0))
                    .bg(p.bg)
                    .border_1()
                    .border_color(p.line)
                    .text_xs()
                    .child(line)
            }))
    }

    // --- /learn [focus] Project Memory Distillation ---

    pub(super) fn learn_memory_from_chat(
        &mut self,
        focus: Option<String>,
        from_panel: bool,
        cx: &mut Context<Self>,
    ) {
        if self.learning_memory {
            return;
        }
        if self.engine != ChatEngine::Builtin {
            let msg = "`/learn` is only available with the Local harness.".to_string();
            if from_panel {
                self.memory_notice = Some((msg, true));
            } else {
                self.blocks.push(ChatBlock::StatusNote {
                    text: msg,
                    is_error: false,
                });
            }
            cx.notify();
            return;
        }
        if self.busy || self.compacting {
            let msg = "Wait for the current turn to finish before running `/learn`.".to_string();
            if from_panel {
                self.memory_notice = Some((msg, true));
            } else {
                self.blocks.push(ChatBlock::StatusNote { text: msg, is_error: false });
            }
            cx.notify();
            return;
        }
        let (Some(pid), Some(sid)) = (self.selected_project.clone(), self.active_session.clone()) else {
            let msg = "Open an active chat first to distill lessons with `/learn`.".to_string();
            if from_panel {
                self.memory_notice = Some((msg, true));
            } else {
                self.blocks.push(ChatBlock::StatusNote { text: msg, is_error: false });
            }
            cx.notify();
            return;
        };
        let Some(model_id) = self
            .selected_model
            .clone()
            .or_else(|| self.loaded_explain_model().map(|(id, _)| id))
        else {
            let msg = "Load a model first to distill project lessons with `/learn`.".to_string();
            if from_panel {
                self.memory_notice = Some((msg, true));
            } else {
                self.blocks.push(ChatBlock::StatusNote { text: msg, is_error: true });
            }
            cx.notify();
            return;
        };

        self.learning_memory = true;
        if from_panel {
            self.memory_notice = Some(("Distilling durable lessons from this chat…".into(), false));
        } else {
            self.blocks.push(ChatBlock::StatusNote {
                text: "Distilling durable project lessons into `.entropy/MEMORY.md`…".into(),
                is_error: false,
            });
        }
        cx.notify();

        let origin_gen = self.chat_gen;
        let origin_pid = pid.clone();
        let app = self.backend.app.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let res = superviser_backend::agent::learn_project_memory(
                &app,
                &pid,
                &sid,
                &model_id,
                focus.as_deref(),
            )
            .await
            .map_err(|e| format!("{e:#}"));
            let _ = tx.send(res);
        });

        cx.spawn(async move |this, cx| {
            let result = rx.await;
            let _ = this.update(cx, |this, cx| {
                this.learning_memory = false;
                this.refresh_project_memory(cx);
                let same_chat = this.chat_gen == origin_gen;
                let same_project = this.selected_project.as_deref() == Some(origin_pid.as_str());
                match result {
                    Ok(Ok(outcome)) => {
                        let summary = if outcome.added.is_empty() {
                            let mut note = "No new durable lessons added to `.entropy/MEMORY.md`".to_string();
                            if outcome.skipped_duplicates > 0 {
                                note.push_str(&format!(
                                    " ({} already saved)",
                                    outcome.skipped_duplicates
                                ));
                            }
                            if outcome.skipped_over_cap > 0 {
                                note.push_str(&format!(
                                    " ({} skipped at 3,000-char cap)",
                                    outcome.skipped_over_cap
                                ));
                            }
                            note.push('.');
                            note
                        } else {
                            let mut lines = vec![format!(
                                "Saved {} lesson{} to `.entropy/MEMORY.md`:",
                                outcome.added.len(),
                                if outcome.added.len() == 1 { "" } else { "s" }
                            )];
                            for b in &outcome.added {
                                lines.push(format!("• {b}"));
                            }
                            if outcome.skipped_duplicates > 0 || outcome.skipped_over_cap > 0 {
                                lines.push(format!(
                                    "(skipped {} duplicate{}, {} over cap)",
                                    outcome.skipped_duplicates,
                                    if outcome.skipped_duplicates == 1 { "" } else { "s" },
                                    outcome.skipped_over_cap,
                                ));
                            }
                            lines.join("\n")
                        };
                        if from_panel && same_project {
                            this.memory_notice = Some((summary.clone(), false));
                        }
                        if same_chat && !from_panel {
                            this.blocks.push(ChatBlock::StatusNote {
                                text: summary,
                                is_error: false,
                            });
                            this.scroll_if_following();
                        }
                    }
                    Ok(Err(err)) => {
                        if from_panel {
                            if same_project {
                                this.memory_notice = Some((err.clone(), true));
                            }
                        } else if same_chat {
                            this.blocks.push(ChatBlock::StatusNote {
                                text: format!("`/learn` failed: {err}"),
                                is_error: true,
                            });
                            this.scroll_if_following();
                        }
                    }
                    Err(_) => {
                        let msg = "`/learn` task failed unexpectedly.".to_string();
                        if from_panel {
                            if same_project {
                                this.memory_notice = Some((msg, true));
                            }
                        } else if same_chat {
                            this.blocks.push(ChatBlock::StatusNote {
                                text: msg,
                                is_error: true,
                            });
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    // --- Workspace Trust for Project `.entropy/config.toml` ---

    pub(super) fn refresh_workspace_trust(&mut self) {
        self.project_config_gen = self.project_config_gen.wrapping_add(1);
        self.workspace_trust = self
            .current_project_root()
            .map(|root| superviser_backend::agent::workspace_trust_status(&root))
            .unwrap_or(superviser_backend::agent::ProjectWorkspaceTrustStatus::NoProjectConfig);
    }

    pub(super) fn trust_current_workspace(&mut self, cx: &mut Context<Self>) {
        let Some(root) = self.current_project_root() else {
            return;
        };
        match superviser_backend::agent::trust_project_workspace(&root) {
            Ok(status) => {
                self.workspace_trust = status;
                self.workspace_trust_dismissed_project = None;
                if let Some(pid) = self.selected_project.as_deref() {
                    self.backend.app.chats.invalidate_mcp_project(pid);
                }
                self.refresh_skills();
                self.refresh_post_edit_check();
                self.refresh_persistent_shell();
                self.refresh_minimal_context();
                self.refresh_web_search();
                self.blocks.push(ChatBlock::StatusNote {
                    text: "Trusted this project's `.entropy/config.toml` (SHA-256 pinned in `~/.config/entropy/trusted-workspaces.json`). Superviser's sandbox, guard, and project settings remain enforced.".into(),
                    is_error: false,
                });
            }
            Err(e) => {
                self.blocks.push(ChatBlock::StatusNote {
                    text: format!("Could not trust workspace config: {e:#}"),
                    is_error: true,
                });
            }
        }
        self.scroll_if_following();
        cx.notify();
    }

    pub(super) fn handle_trust_command(&mut self, arg: &str, cx: &mut Context<Self>) {
        let Some(root) = self.current_project_root() else {
            self.blocks.push(ChatBlock::StatusNote {
                text: "Select a project first to manage workspace trust.".into(),
                is_error: true,
            });
            cx.notify();
            return;
        };
        let sub = arg.trim().to_ascii_lowercase();
        match sub.as_str() {
            "allow" | "yes" | "trust" => {
                self.trust_current_workspace(cx);
            }
            "revoke" | "deny" | "off" => {
                match superviser_backend::agent::revoke_project_workspace_trust(&root) {
                    Ok(removed) => {
                        self.refresh_workspace_trust();
                        self.workspace_trust_dismissed_project = None;
                        if let Some(pid) = self.selected_project.as_deref() {
                            self.backend.app.chats.invalidate_mcp_project(pid);
                        }
                        self.refresh_skills();
                        self.refresh_post_edit_check();
                        self.refresh_persistent_shell();
                        self.refresh_minimal_context();
                        self.refresh_web_search();
                        self.blocks.push(ChatBlock::StatusNote {
                            text: if removed {
                                "Revoked trust for this project's `.entropy/config.toml`.".into()
                            } else {
                                "This project was not in `~/.config/entropy/trusted-workspaces.json`.".into()
                            },
                            is_error: false,
                        });
                    }
                    Err(e) => {
                        self.blocks.push(ChatBlock::StatusNote {
                            text: format!("Could not revoke workspace trust: {e:#}"),
                            is_error: true,
                        });
                    }
                }
                self.scroll_if_following();
                cx.notify();
            }
            "" | "status" => {
                self.refresh_workspace_trust();
                let msg = match &self.workspace_trust {
                    superviser_backend::agent::ProjectWorkspaceTrustStatus::NoProjectConfig => {
                        "No `.entropy/config.toml` found in this project.".into()
                    }
                    superviser_backend::agent::ProjectWorkspaceTrustStatus::SafeOnly => {
                        "`.entropy/config.toml` contains safe preferences only (applied automatically).".into()
                    }
                    superviser_backend::agent::ProjectWorkspaceTrustStatus::Trusted { config_sha256, .. } => {
                        let short: String = config_sha256.chars().take(12).collect();
                        format!(
                            "`.entropy/config.toml` is **trusted** (SHA-256 `{short}…`). Run `/trust revoke` to revoke."
                        )
                    }
                    superviser_backend::agent::ProjectWorkspaceTrustStatus::Untrusted {
                        sensitive_items,
                        changed_since_trusted,
                        ..
                    } => {
                        self.workspace_trust_dismissed_project = None;
                        let prefix = if *changed_since_trusted {
                            "`.entropy/config.toml` changed since it was trusted — sensitive settings are gated:"
                        } else {
                            "`.entropy/config.toml` is **untrusted** — sensitive settings are gated:"
                        };
                        format!(
                            "{prefix} {}. Run `/trust allow` or click **Trust & Save** to pin its SHA-256.",
                            sensitive_items.join(", ")
                        )
                    }
                };
                self.blocks.push(ChatBlock::StatusNote {
                    text: msg,
                    is_error: false,
                });
                self.scroll_if_following();
                cx.notify();
            }
            _ => {
                self.blocks.push(ChatBlock::StatusNote {
                    text: "Usage: `/trust [status | allow | revoke]`".into(),
                    is_error: false,
                });
                self.scroll_if_following();
                cx.notify();
            }
        }
    }

    pub(super) fn render_workspace_trust_banner(
        &self,
        p: crate::theme::Palette,
        cx: &mut Context<Self>,
    ) -> Option<impl IntoElement> {
        let superviser_backend::agent::ProjectWorkspaceTrustStatus::Untrusted {
            sensitive_items,
            changed_since_trusted,
            ..
        } = &self.workspace_trust
        else {
            return None;
        };
        let heading = if *changed_since_trusted {
            "Project `.entropy/config.toml` changed — re-trust to enable sensitive settings"
        } else {
            "Untrusted project `.entropy/config.toml` — sensitive settings are gated"
        };
        let items_summary = if sensitive_items.is_empty() {
            "Contains executable or security-sensitive overrides.".to_string()
        } else {
            format!("Gated: {}", sensitive_items.join(" · "))
        };
        Some(
            v_flex()
                .flex_shrink_0()
                .mx_4()
                .mb_1()
                .px_3()
                .py_2()
                .gap_1p5()
                .rounded(px(8.0))
                .border_1()
                .border_color(p.warn.opacity(0.65))
                .bg(p.warn.opacity(0.10))
                .child(
                    h_flex()
                        .justify_between()
                        .items_center()
                        .gap_2()
                        .child(
                            v_flex()
                                .flex_1()
                                .min_w_0()
                                .gap_0p5()
                                .child(
                                    div()
                                        .text_xs()
                                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                        .text_color(p.text)
                                        .child(heading),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(p.muted)
                                        .child(items_summary),
                                ),
                        )
                        .child(
                            h_flex()
                                .flex_shrink_0()
                                .gap_1()
                                .items_center()
                                .child(
                                    Button::new("workspace-trust-allow")
                                        .primary()
                                        .xsmall()
                                        .label("Trust & Save")
                                        .tooltip("Pin this `.entropy/config.toml` SHA-256 digest in `~/.config/entropy/trusted-workspaces.json`")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.trust_current_workspace(cx);
                                        })),
                                )
                                .child(
                                    Button::new("workspace-trust-dismiss")
                                        .ghost()
                                        .xsmall()
                                        .label("Keep untrusted")
                                        .tooltip("Hide this notice for now without trusting sensitive settings")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.workspace_trust_dismissed_project =
                                                this.selected_project.clone();
                                            cx.notify();
                                        })),
                                ),
                        ),
                ),
        )
    }

    // --- /mcp [status | reconnect | auth <server>] ---

    pub(super) fn handle_mcp_command(&mut self, arg: &str, cx: &mut Context<Self>) {
        if self.mcp_busy {
            return;
        }
        let Some(pid) = self.selected_project.clone() else {
            self.blocks.push(ChatBlock::StatusNote {
                text: "Select a project first to inspect or authenticate MCP servers.".into(),
                is_error: true,
            });
            cx.notify();
            return;
        };
        let trimmed = arg.trim();
        let (sub, rest) = match trimmed.split_once(char::is_whitespace) {
            Some((s, r)) => (s.to_ascii_lowercase(), r.trim().to_string()),
            None => (trimmed.to_ascii_lowercase(), String::new()),
        };

        if sub == "auth" {
            if rest.is_empty() {
                self.blocks.push(ChatBlock::StatusNote {
                    text: "Usage: `/mcp auth <server>` (runs MCP 2025-03-26 OAuth 2.0 PKCE + DCR in your browser).".into(),
                    is_error: false,
                });
                cx.notify();
                return;
            }
            self.mcp_busy = true;
            self.blocks.push(ChatBlock::StatusNote {
                text: format!("Opening browser for MCP OAuth 2.0 login (`{rest}`)…"),
                is_error: false,
            });
            self.scroll_if_following();
            cx.notify();

            let origin_gen = self.chat_gen;
            let app = self.backend.app.clone();
            let server_name = rest.clone();
            let (tx, rx) = tokio::sync::oneshot::channel();
            self.backend.tokio.spawn(async move {
                let res = superviser_backend::agent::authorize_mcp_server(&app, &pid, &server_name)
                    .await
                    .map_err(|e| format!("{e:#}"));
                let _ = tx.send(res);
            });
            cx.spawn(async move |this, cx| {
                let result = rx.await;
                let _ = this.update(cx, |this, cx| {
                    this.mcp_busy = false;
                    if this.chat_gen == origin_gen {
                        match result {
                            Ok(Ok(outcome)) => {
                                this.blocks.push(ChatBlock::StatusNote {
                                    text: format!(
                                        "Authenticated MCP server `{}` (tokens stored in `{}`).",
                                        outcome.server_name,
                                        outcome.store_path.display()
                                    ),
                                    is_error: false,
                                });
                            }
                            Ok(Err(err)) => {
                                this.blocks.push(ChatBlock::StatusNote {
                                    text: format!("MCP OAuth login failed for `{rest}`: {err}"),
                                    is_error: true,
                                });
                            }
                            Err(_) => {
                                this.blocks.push(ChatBlock::StatusNote {
                                    text: "MCP OAuth task failed unexpectedly.".into(),
                                    is_error: true,
                                });
                            }
                        }
                        this.scroll_if_following();
                    }
                    cx.notify();
                });
            })
            .detach();
            return;
        }

        if sub == "tools" {
            if rest.is_empty() {
                self.blocks.push(ChatBlock::StatusNote {
                    text: "Usage: `/mcp tools <server>` (lists all tools and enabled/disabled state for an MCP server).".into(),
                    is_error: false,
                });
                cx.notify();
                return;
            }
            self.mcp_busy = true;
            cx.notify();
            let origin_gen = self.chat_gen;
            let app = self.backend.app.clone();
            let server_name = rest.clone();
            let (tx, rx) = tokio::sync::oneshot::channel();
            self.backend.tokio.spawn(async move {
                let res = superviser_backend::agent::mcp_server_tools(&app, &pid, &server_name)
                    .await
                    .map_err(|e| format!("{e:#}"));
                let _ = tx.send(res);
            });
            cx.spawn(async move |this, cx| {
                let result = rx.await;
                let _ = this.update(cx, |this, cx| {
                    this.mcp_busy = false;
                    if this.chat_gen == origin_gen {
                        match result {
                            Ok(Ok(items)) if items.is_empty() => {
                                this.blocks.push(ChatBlock::StatusNote {
                                    text: format!("MCP server `{rest}` exposes no tools."),
                                    is_error: false,
                                });
                            }
                            Ok(Ok(items)) => {
                                let enabled_n = items.iter().filter(|t| t.enabled).count();
                                let mut lines = vec![format!(
                                    "MCP tools on `{rest}` ({enabled_n}/{} enabled) — toggle with `/mcp disable {rest} <tool>` or `/mcp enable {rest} <tool>`:",
                                    items.len()
                                )];
                                for item in items {
                                    let state = if item.enabled { "on" } else { "off" };
                                    let desc = item.description.trim();
                                    if desc.is_empty() {
                                        lines.push(format!("• [{state}] `{}`", item.remote_name));
                                    } else {
                                        lines.push(format!("• [{state}] `{}` — {desc}", item.remote_name));
                                    }
                                }
                                this.blocks.push(ChatBlock::StatusNote {
                                    text: lines.join("\n"),
                                    is_error: false,
                                });
                            }
                            Ok(Err(err)) => {
                                this.blocks.push(ChatBlock::StatusNote {
                                    text: format!("Could not list tools for `{rest}`: {err}"),
                                    is_error: true,
                                });
                            }
                            Err(_) => {
                                this.blocks.push(ChatBlock::StatusNote {
                                    text: "MCP tool inspection task failed unexpectedly.".into(),
                                    is_error: true,
                                });
                            }
                        }
                        this.scroll_if_following();
                    }
                    cx.notify();
                });
            })
            .detach();
            return;
        }

        if matches!(sub.as_str(), "enable" | "disable") {
            let enable = sub == "enable";
            let mut parts = rest.split_whitespace();
            let (Some(server_name), Some(tool_name)) = (parts.next(), parts.next()) else {
                self.blocks.push(ChatBlock::StatusNote {
                    text: format!("Usage: `/mcp {sub} <server> <tool>`"),
                    is_error: false,
                });
                cx.notify();
                return;
            };
            self.mcp_busy = true;
            cx.notify();
            let origin_gen = self.chat_gen;
            let app = self.backend.app.clone();
            let server_owned = server_name.to_string();
            let tool_owned = tool_name.to_string();
            let (tx, rx) = tokio::sync::oneshot::channel();
            self.backend.tokio.spawn(async move {
                let res = superviser_backend::agent::set_mcp_tool_enabled(
                    &app,
                    &pid,
                    &server_owned,
                    &tool_owned,
                    enable,
                )
                .await
                .map_err(|e| format!("{e:#}"));
                let _ = tx.send(res);
            });
            let server_label = server_name.to_string();
            let tool_label = tool_name.to_string();
            cx.spawn(async move |this, cx| {
                let result = rx.await;
                let _ = this.update(cx, |this, cx| {
                    this.mcp_busy = false;
                    if this.chat_gen == origin_gen {
                        match result {
                            Ok(Ok(_)) => {
                                let verb = if enable { "Enabled" } else { "Disabled" };
                                this.blocks.push(ChatBlock::StatusNote {
                                    text: format!("{verb} MCP tool `{tool_label}` on `{server_label}` (applied live)."),
                                    is_error: false,
                                });
                            }
                            Ok(Err(err)) => {
                                this.blocks.push(ChatBlock::StatusNote {
                                    text: format!("Could not update MCP tool `{tool_label}` on `{server_label}`: {err}"),
                                    is_error: true,
                                });
                            }
                            Err(_) => {
                                this.blocks.push(ChatBlock::StatusNote {
                                    text: "MCP tool update task failed unexpectedly.".into(),
                                    is_error: true,
                                });
                            }
                        }
                        this.scroll_if_following();
                    }
                    cx.notify();
                });
            })
            .detach();
            return;
        }

        let reconnect = matches!(sub.as_str(), "reconnect" | "reload" | "refresh");
        if !matches!(sub.as_str(), "" | "status" | "list" | "reconnect" | "reload" | "refresh") {
            self.blocks.push(ChatBlock::StatusNote {
                text: "Usage: `/mcp [status | reconnect | tools <server> | enable|disable <server> <tool> | auth <server>]`".into(),
                is_error: false,
            });
            cx.notify();
            return;
        }

        self.mcp_busy = true;
        cx.notify();

        let origin_gen = self.chat_gen;
        let app = self.backend.app.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let res = superviser_backend::agent::mcp_statuses(&app, &pid, reconnect)
                .await
                .map_err(|e| format!("{e:#}"));
            let _ = tx.send(res);
        });
        cx.spawn(async move |this, cx| {
            let result = rx.await;
            let _ = this.update(cx, |this, cx| {
                this.mcp_busy = false;
                if this.chat_gen == origin_gen {
                    match result {
                        Ok(Ok(statuses)) if statuses.is_empty() => {
                            this.blocks.push(ChatBlock::StatusNote {
                                text: "No active Entropy MCP servers configured for this project. Configure `[mcp.<name>]` in `~/.config/entropy/config.toml` or a trusted `.entropy/config.toml`.".into(),
                                is_error: false,
                            });
                        }
                        Ok(Ok(statuses)) => {
                            let mut lines = vec![if reconnect {
                                "Reconnected Entropy MCP servers:".to_string()
                            } else {
                                "Entropy MCP servers:".to_string()
                            }];
                            for st in statuses {
                                let proto_note = st
                                    .protocol
                                    .as_deref()
                                    .map(|p| {
                                        if p == superviser_backend::agent::ENTROPY_MCP_STATELESS_PROTOCOL_VERSION {
                                            format!(" · stateless {p}")
                                        } else {
                                            format!(" · proto {p}")
                                        }
                                    })
                                    .unwrap_or_default();
                                if st.connected {
                                    lines.push(format!(
                                        "• {} — connected ({} tools, {} resources, {} prompts{proto_note})",
                                        st.name,
                                        st.tools.len(),
                                        st.resources,
                                        st.prompts
                                    ));
                                } else {
                                    let err = st.error.as_deref().unwrap_or("disconnected");
                                    lines.push(format!("• {} — error: {err}", st.name));
                                }
                            }
                            this.blocks.push(ChatBlock::StatusNote {
                                text: lines.join("\n"),
                                is_error: false,
                            });
                        }
                        Ok(Err(err)) => {
                            this.blocks.push(ChatBlock::StatusNote {
                                text: format!("Could not inspect MCP servers: {err}"),
                                is_error: true,
                            });
                        }
                        Err(_) => {
                            this.blocks.push(ChatBlock::StatusNote {
                                text: "MCP status task failed unexpectedly.".into(),
                                is_error: true,
                            });
                        }
                    }
                    this.scroll_if_following();
                }
                cx.notify();
            });
        })
        .detach();
    }

    // --- /import [claude|codex|pi|opencode] [--project] [--apply] [--overwrite] ---

    pub(super) fn handle_import_command(&mut self, arg: &str, cx: &mut Context<Self>) {
        if self.engine != ChatEngine::Builtin {
            self.blocks.push(ChatBlock::StatusNote {
                text: "`/import` is available in built-in Entropy chats.".into(),
                is_error: false,
            });
            cx.notify();
            return;
        }
        let Some(pid) = self.selected_project.clone() else {
            self.blocks.push(ChatBlock::StatusNote {
                text: "Select a project first to run `/import`.".into(),
                is_error: true,
            });
            cx.notify();
            return;
        };

        let origin_gen = self.chat_gen;
        let app = self.backend.app.clone();
        let arg_owned = arg.trim().to_string();
        let preferred_model = self.selected_model.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let res = superviser_backend::agent::run_import_command_async(
                &app,
                &pid,
                &arg_owned,
                preferred_model.as_deref(),
            )
            .await
            .map_err(|e| format!("{e:#}"));
            let _ = tx.send(res);
        });

        cx.spawn(async move |this, cx| {
            let result = rx.await;
            let _ = this.update(cx, |this, cx| {
                if this.chat_gen == origin_gen {
                    match result {
                        Ok(Ok(outcome)) => {
                            if outcome.modified_project_config {
                                this.refresh_workspace_trust();
                                this.workspace_trust_dismissed_project = None;
                            }
                            if outcome.modified_skills {
                                this.refresh_skills();
                            }
                            this.blocks.push(ChatBlock::StatusNote {
                                text: outcome.message,
                                is_error: outcome.is_error,
                            });
                        }
                        Ok(Err(err)) => {
                            this.blocks.push(ChatBlock::StatusNote {
                                text: format!("Import failed: {err}"),
                                is_error: true,
                            });
                        }
                        Err(_) => {
                            this.blocks.push(ChatBlock::StatusNote {
                                text: "Import task failed unexpectedly.".into(),
                                is_error: true,
                            });
                        }
                    }
                    this.scroll_if_following();
                    cx.notify();
                }
            });
        })
        .detach();
    }

}
