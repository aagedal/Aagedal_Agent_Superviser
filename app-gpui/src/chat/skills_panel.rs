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
        let root = self.current_project_root();
        self.skills = skills::discover(root.as_deref(), &self.backend.app.paths.data);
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

        match skills::save_skill(
            scope,
            root.as_deref(),
            &self.backend.app.paths.data,
            &name,
            &desc,
            &body,
        ) {
            Ok(saved) => {
                if let Some(old) = prev
                    && (old.path != saved.path)
                {
                    let _ = skills::delete_skill(&old);
                }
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
    ) -> impl IntoElement {
        let items = self.slash_menu_items(query);
        let selected_idx = if items.is_empty() {
            0
        } else {
            self.slash_selected.min(items.len() - 1)
        };
        let query_owned = query.to_string();

        v_flex()
            .id("slash-menu-scroll")
            .flex_shrink_0()
            .mx_4()
            .mb_1()
            .p_2()
            .gap_1()
            .max_h(px(220.0))
            .overflow_y_scroll()
            .rounded(px(8.0))
            .border_1()
            .border_color(p.line)
            .bg(p.panel)
            .child(
                h_flex()
                    .justify_between()
                    .items_center()
                    .px_2()
                    .pb_1()
                    .child(
                        div()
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
                                .text_color(if self.plan_mode { p.warn } else { p.text })
                                .child("/plan"),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(p.muted)
                                .child(if self.plan_mode {
                                    "Switch back to Build mode (enable edits & commands)"
                                } else {
                                    "Switch to read-only Plan mode (no edits or shell commands)"
                                }),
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
                                .child("Summarize earlier turns to free up context window"),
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
                    "No skills yet. Click “+ New skill” or type /new-skill to save reusable instructions (stored in .opencode/skills/ so OpenCode can use them too).",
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
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.active_skill = Some(s_use.clone());
                                this.show_skills_panel = false;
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
                                .label("×")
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
            .flex_shrink_0()
            .mx_4()
            .mb_2()
            .p_3()
            .gap_2()
            .rounded(px(8.0))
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

    pub(super) fn refresh_project_memory(&mut self) {
        self.cached_project_memory = self
            .current_project_root()
            .and_then(|root| superviser_backend::agent::load_project_memory(&root));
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
        self.refresh_project_memory();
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
        if trimmed.eq_ignore_ascii_case("clear") {
            match superviser_backend::agent::clear_project_memory(&root) {
                Ok(removed) => {
                    self.refresh_project_memory();
                    self.confirm_clear_memory = false;
                    self.blocks.push(ChatBlock::StatusNote {
                        text: if removed {
                            "Cleared project memory (`.entropy/MEMORY.md`).".into()
                        } else {
                            "Project memory is already empty.".into()
                        },
                        is_error: false,
                    });
                }
                Err(e) => {
                    self.blocks.push(ChatBlock::StatusNote {
                        text: format!("Could not clear project memory: {e:#}"),
                        is_error: true,
                    });
                }
            }
            self.scroll_if_following();
            cx.notify();
            return;
        }
        let note = trimmed
            .strip_prefix("add ")
            .or_else(|| trimmed.strip_prefix("ADD "))
            .unwrap_or(trimmed)
            .trim();
        match superviser_backend::agent::append_project_memory(&root, note) {
            Ok((_, added)) => {
                self.refresh_project_memory();
                self.blocks.push(ChatBlock::StatusNote {
                    text: if added {
                        format!("Saved to `.entropy/MEMORY.md`: {note}")
                    } else {
                        "That note is already in `.entropy/MEMORY.md`.".into()
                    },
                    is_error: false,
                });
            }
            Err(e) => {
                self.blocks.push(ChatBlock::StatusNote {
                    text: format!("Could not save project memory: {e:#}"),
                    is_error: true,
                });
            }
        }
        self.scroll_if_following();
        cx.notify();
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
        match superviser_backend::agent::append_project_memory(&root, &note) {
            Ok((_, added)) => {
                self.refresh_project_memory();
                self.memory_input
                    .update(cx, |s, cx| s.set_value("", window, cx));
                self.confirm_clear_memory = false;
                self.memory_notice = Some((
                    if added {
                        "Added note to .entropy/MEMORY.md.".into()
                    } else {
                        "That note is already saved.".into()
                    },
                    false,
                ));
            }
            Err(e) => {
                self.memory_notice = Some((format!("{e:#}"), true));
            }
        }
        cx.notify();
    }

    pub(super) fn clear_project_memory_confirmed(&mut self, cx: &mut Context<Self>) {
        let Some(root) = self.current_project_root() else {
            return;
        };
        match superviser_backend::agent::clear_project_memory(&root) {
            Ok(_) => {
                self.refresh_project_memory();
                self.confirm_clear_memory = false;
                self.memory_notice = Some(("Cleared .entropy/MEMORY.md.".into(), false));
            }
            Err(e) => {
                self.memory_notice = Some((format!("{e:#}"), true));
            }
        }
        cx.notify();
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

}
