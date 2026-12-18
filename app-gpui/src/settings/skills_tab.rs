//! Settings → Knowledge → Skills sub-tab:
//! - Create & edit custom global `SKILL.md` skills (with optional AI drafting)
//! - Manage installed global & built-in skills
//! - Import skills from GitHub (`owner/repo` or URL), local folders, or other harnesses
//! - One-click Curated Skill Packs (starting with Theo / T3's `t3dotgg/tstack`)

use super::*;
use superviser_backend::skills::{
    CURATED_SKILL_COLLECTIONS, Skill, SkillScope, delete_skill, discover_global_skills,
    draft_skill_with_model, global_skills_dir, import_skills_from_source,
    install_github_skill_repo, install_local_skill_folder, is_builtin_skill, save_edited_skill,
    slugify,
};

impl SettingsWindow {
    /// Refreshes global `SKILL.md` skills off the UI thread.
    pub(super) fn refresh_global_skills(&mut self, cx: &mut Context<Self>) {
        let data_dir = self.backend.app.paths.data.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let skills = tokio::task::spawn_blocking(move || discover_global_skills(&data_dir))
                .await
                .unwrap_or_default();
            let _ = tx.send(skills);
        });
        cx.spawn(async move |this, cx| {
            if let Ok(skills) = rx.await {
                let _ = this.update(cx, |this, cx| {
                    this.global_skills = skills;
                    this.global_skills_loaded = true;
                    cx.notify();
                });
            }
        })
        .detach();
    }

    pub(super) fn open_new_custom_skill_editor(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.skill_draft_gen = self.skill_draft_gen.wrapping_add(1);
        self.skill_drafting = false;
        self.skill_editor_open = true;
        self.skill_editor_editing_original = None;
        self.confirm_delete_global_skill = None;
        self.skill_name_input.update(cx, |s, cx| {
            s.set_value("", window, cx);
            s.focus(window, cx);
        });
        self.skill_desc_input.update(cx, |s, cx| s.set_value("", window, cx));
        self.skill_instructions_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        cx.notify();
    }

    pub(super) fn open_edit_global_skill(
        &mut self,
        skill: &Skill,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.skill_draft_gen = self.skill_draft_gen.wrapping_add(1);
        self.skill_drafting = false;
        self.skill_editor_open = true;
        self.skill_editor_editing_original = Some(skill.clone());
        self.confirm_delete_global_skill = None;
        let name = skill.name.clone();
        let desc = skill.description.clone();
        let instructions = skill.instructions.clone();
        self.skill_name_input
            .update(cx, |s, cx| s.set_value(name, window, cx));
        self.skill_desc_input
            .update(cx, |s, cx| s.set_value(desc, window, cx));
        self.skill_instructions_input.update(cx, |s, cx| {
            s.set_value(instructions, window, cx);
            s.focus(window, cx);
        });
        cx.notify();
    }

    pub(super) fn save_custom_global_skill(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let name = self.skill_name_input.read(cx).value().trim().to_string();
        let description = self.skill_desc_input.read(cx).value().trim().to_string();
        let instructions = self
            .skill_instructions_input
            .read(cx)
            .value()
            .trim()
            .to_string();
        let slug = slugify(&name);
        if slug.is_empty() {
            self.set_notice(
                "Enter a skill name (letters, numbers, or hyphens).".to_string(),
                true,
                cx,
            );
            return;
        }
        if instructions.is_empty() {
            self.set_notice(
                "Add instructions for the skill before saving.".to_string(),
                true,
                cx,
            );
            return;
        }
        let data_dir = self.backend.app.paths.data.clone();
        let editing_original = self.skill_editor_editing_original.clone();
        // Prevent silently clobbering another existing non-built-in skill on slug collision.
        let collides_with_other = self.global_skills.iter().any(|existing| {
            !is_builtin_skill(existing, &data_dir)
                && existing.name == slug
                && editing_original
                    .as_ref()
                    .is_none_or(|orig| orig.name != slug)
        });
        if collides_with_other {
            self.set_notice(
                format!(
                    "A global skill named `/{slug}` already exists. Choose another name or edit it directly."
                ),
                true,
                cx,
            );
            return;
        }
        let desc_final = if description.is_empty() {
            format!("Reusable workflow for /{slug}.")
        } else {
            description
        };
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let res = tokio::task::spawn_blocking(move || {
                save_edited_skill(
                    editing_original.as_ref(),
                    SkillScope::Global,
                    None,
                    &data_dir,
                    &name,
                    &desc_final,
                    &instructions,
                )
            })
            .await
            .map_err(|e| anyhow::anyhow!("saving skill failed: {e}"))
            .and_then(|r| r);
            let _ = tx.send(res.map_err(|e| format!("{e:#}")));
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(res) = rx.await else {
                return;
            };
            let _ = this.update_in(cx, |this, window, cx| {
                match res {
                    Ok(saved) => {
                        this.skill_draft_gen = this.skill_draft_gen.wrapping_add(1);
                        this.skill_drafting = false;
                        this.skill_editor_open = false;
                        this.skill_editor_editing_original = None;
                        this.skill_name_input
                            .update(cx, |s, cx| s.set_value("", window, cx));
                        this.skill_desc_input
                            .update(cx, |s, cx| s.set_value("", window, cx));
                        this.skill_instructions_input
                            .update(cx, |s, cx| s.set_value("", window, cx));
                        this.refresh_global_skills(cx);
                        this.set_notice(format!("Saved global skill /{}.", saved.name), false, cx);
                    }
                    Err(err) => this.set_notice(err, true, cx),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    pub(super) fn draft_custom_global_skill_with_ai(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.skill_drafting {
            return;
        }
        let name_hint = self.skill_name_input.read(cx).value().trim().to_string();
        let goal = {
            let desc = self.skill_desc_input.read(cx).value().trim().to_string();
            let body = self
                .skill_instructions_input
                .read(cx)
                .value()
                .trim()
                .to_string();
            if !desc.is_empty() {
                desc
            } else if !body.is_empty() {
                body
            } else {
                name_hint.clone()
            }
        };
        if goal.is_empty() {
            self.set_notice(
                "Enter a short name or description first so the model knows what skill to draft."
                    .to_string(),
                true,
                cx,
            );
            return;
        }

        self.skill_draft_gen = self.skill_draft_gen.wrapping_add(1);
        let my_gen = self.skill_draft_gen;
        self.skill_drafting = true;
        cx.notify();

        let app = self.backend.app.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let res = draft_skill_with_model(&app, &name_hint, &goal, None)
                .await
                .map_err(|e| format!("{e:#}"));
            let _ = tx.send(res);
        });
        cx.spawn_in(window, async move |this, cx| {
            let res = rx.await;
            let _ = this.update_in(cx, |this, window, cx| {
                if this.skill_draft_gen != my_gen {
                    return;
                }
                this.skill_drafting = false;
                if !this.skill_editor_open {
                    cx.notify();
                    return;
                }
                match res {
                    Ok(Ok((slug, desc, body))) => {
                        if !slug.trim().is_empty()
                            && this.skill_name_input.read(cx).value().trim().is_empty()
                        {
                            this.skill_name_input
                                .update(cx, |s, cx| s.set_value(slug, window, cx));
                        }
                        if !desc.trim().is_empty() {
                            this.skill_desc_input
                                .update(cx, |s, cx| s.set_value(desc, window, cx));
                        }
                        this.skill_instructions_input
                            .update(cx, |s, cx| s.set_value(body, window, cx));
                        this.set_notice(
                            "Drafted skill — review and click Save skill.".to_string(),
                            false,
                            cx,
                        );
                    }
                    Ok(Err(err)) => this.set_notice(err, true, cx),
                    Err(_) => this.set_notice(
                        "Skill drafting task exited unexpectedly.".to_string(),
                        true,
                        cx,
                    ),
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn delete_global_skill_confirmed(&mut self, skill: Skill, cx: &mut Context<Self>) {
        self.confirm_delete_global_skill = None;
        let name = skill.name.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let res = tokio::task::spawn_blocking(move || delete_skill(&skill))
                .await
                .map_err(|e| anyhow::anyhow!("removing skill failed: {e}"))
                .and_then(|r| r);
            let _ = tx.send(res.map_err(|e| format!("{e:#}")));
        });
        cx.spawn(async move |this, cx| {
            let Ok(res) = rx.await else {
                return;
            };
            let _ = this.update(cx, |this, cx| {
                match res {
                    Ok(()) => {
                        this.refresh_global_skills(cx);
                        this.set_notice(format!("Removed skill /{name}."), false, cx);
                    }
                    Err(err) => this.set_notice(err, true, cx),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    pub(super) fn install_skills_from_github_async(
        &mut self,
        repo: String,
        only_slugs: Option<Vec<String>>,
        overwrite: bool,
        cx: &mut Context<Self>,
    ) {
        if self.skill_importing {
            return;
        }
        self.skill_importing = true;
        cx.notify();

        let data_dir = self.backend.app.paths.data.clone();
        let repo_label = repo.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let res = install_github_skill_repo(
                &data_dir,
                &repo,
                only_slugs.as_deref(),
                overwrite,
            )
            .await
            .map_err(|e| format!("{e:#}"));
            let _ = tx.send(res);
        });
        cx.spawn(async move |this, cx| {
            let res = rx.await;
            let _ = this.update(cx, |this, cx| {
                this.skill_importing = false;
                match res {
                    Ok(Ok(report)) => {
                        this.refresh_global_skills(cx);
                        let mut parts = Vec::new();
                        if !report.installed.is_empty() {
                            parts.push(format!(
                                "Installed {} skill{} from {repo_label}",
                                report.installed.len(),
                                if report.installed.len() == 1 { "" } else { "s" }
                            ));
                        }
                        if !report.skipped_existing.is_empty() {
                            parts.push(format!(
                                "{} already installed (enable Overwrite to update)",
                                report.skipped_existing.len()
                            ));
                        }
                        let msg = if parts.is_empty() {
                            format!("No new skills installed from {repo_label}.")
                        } else {
                            format!("{}.", parts.join(" · "))
                        };
                        this.set_notice(msg, false, cx);
                    }
                    Ok(Err(err)) => this.set_notice(err, true, cx),
                    Err(_) => this.set_notice(
                        format!("Skill import from {repo_label} exited unexpectedly."),
                        true,
                        cx,
                    ),
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn import_skills_from_harness_async(
        &mut self,
        source: String,
        adapt: bool,
        overwrite: bool,
        cx: &mut Context<Self>,
    ) {
        if self.skill_importing {
            return;
        }
        self.skill_importing = true;
        cx.notify();

        let app = self.backend.app.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let res = import_skills_from_source(&app, &source, adapt, overwrite)
                .await
                .map_err(|e| format!("{e:#}"));
            let _ = tx.send(res);
        });
        cx.spawn(async move |this, cx| {
            let res = rx.await;
            let _ = this.update(cx, |this, cx| {
                this.skill_importing = false;
                match res {
                    Ok(Ok(msg)) => {
                        this.refresh_global_skills(cx);
                        let first_line = msg
                            .lines()
                            .find(|l| !l.trim().is_empty())
                            .unwrap_or("Imported skills.")
                            .to_string();
                        this.set_notice(first_line, false, cx);
                    }
                    Ok(Err(err)) => this.set_notice(err, true, cx),
                    Err(_) => this.set_notice(
                        "Skill import task exited unexpectedly.".to_string(),
                        true,
                        cx,
                    ),
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn choose_local_skill_folder_to_import(&mut self, cx: &mut Context<Self>) {
        if self.skill_importing {
            return;
        }
        let entity = cx.entity().downgrade();
        let backend = self.backend.clone();
        let overwrite = self.skill_import_overwrite;
        choose_folder(
            "Choose a folder containing SKILL.md skill(s)",
            move |path, cx| {
                let mut started = false;
                let _ = entity.update(cx, |this, cx| {
                    if !this.skill_importing {
                        this.skill_importing = true;
                        started = true;
                        cx.notify();
                    }
                });
                if !started {
                    return;
                }
                let (tx, rx) = tokio::sync::oneshot::channel();
                let data_dir = backend.app.paths.data.clone();
                backend.tokio.spawn(async move {
                    let res = tokio::task::spawn_blocking(move || {
                        install_local_skill_folder(&data_dir, &path, overwrite)
                            .map_err(|e| format!("{e:#}"))
                    })
                    .await
                    .unwrap_or_else(|e| Err(format!("{e}")));
                    let _ = tx.send(res);
                });
                cx.spawn(async move |cx| {
                    let res = rx.await;
                    let _ = entity.update(cx, |this, cx| {
                        this.skill_importing = false;
                        match res {
                            Ok(Ok(report)) => {
                                this.refresh_global_skills(cx);
                                let msg = if report.installed.is_empty() {
                                    format!(
                                        "Skipped {} existing skill(s) — enable Overwrite to replace.",
                                        report.skipped_existing.len()
                                    )
                                } else {
                                    format!(
                                        "Imported {} skill{} ({}).",
                                        report.installed.len(),
                                        if report.installed.len() == 1 { "" } else { "s" },
                                        report.installed.join(", ")
                                    )
                                };
                                this.set_notice(msg, false, cx);
                            }
                            Ok(Err(err)) => this.set_notice(err, true, cx),
                            Err(_) => this.set_notice(
                                "Local skill import exited unexpectedly.".to_string(),
                                true,
                                cx,
                            ),
                        }
                        cx.notify();
                    });
                })
                .detach();
            },
            cx,
        );
    }

    pub(super) fn render_knowledge_skills_subtab(
        &self,
        p: crate::theme::Palette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let data_dir = &self.backend.app.paths.data;
        let skills_dir = global_skills_dir(data_dir);
        let skills_dir_open = skills_dir.clone();
        let installed_slugs: HashSet<String> = self
            .global_skills
            .iter()
            .filter(|s| !is_builtin_skill(s, data_dir))
            .map(|s| s.name.clone())
            .collect();
        let repo_input_blank = self
            .skill_import_repo_input
            .read(cx)
            .value()
            .trim()
            .is_empty();
        let live_slug = slugify(self.skill_name_input.read(cx).value().trim());
        let has_loaded_model = self.backend.app.latest_model().is_some();

        v_flex()
            .gap_4()
            // Inline Custom Skill Creator / Editor
            .when(self.skill_editor_open, |col| {
                let heading = match &self.skill_editor_editing_original {
                    Some(orig) => format!("Edit global skill /{}", orig.name),
                    None => "Create custom global skill".to_string(),
                };
                col.child(
                    v_flex()
                        .p_3p5()
                        .gap_3()
                        .rounded(crate::design::radius::LG)
                        .bg(p.panel)
                        .border_1()
                        .border_color(p.accent.opacity(0.7))
                        .child(
                            h_flex()
                                .justify_between()
                                .items_center()
                                .gap_2()
                                .child(
                                    h_flex()
                                        .gap_2()
                                        .items_center()
                                        .child(
                                            div()
                                                .text_sm()
                                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                .child(heading),
                                        )
                                        .when(!live_slug.is_empty(), |row| {
                                            row.child(
                                                Tag::secondary()
                                                    .small()
                                                    .child(format!("/{live_slug}")),
                                            )
                                        }),
                                )
                                .child(
                                    h_flex()
                                        .gap_1p5()
                                        .items_center()
                                        .when(has_loaded_model, |row| {
                                            row.child(
                                                Button::new("settings-skill-ai-draft")
                                                    .small()
                                                    .ghost()
                                                    .disabled(self.skill_drafting)
                                                    .label(if self.skill_drafting {
                                                        "Drafting…"
                                                    } else {
                                                        "Draft with AI"
                                                    })
                                                    .tooltip(
                                                        "Use your loaded local model to draft SKILL.md instructions from the name/description",
                                                    )
                                                    .on_click(cx.listener(|this, _, window, cx| {
                                                        this.draft_custom_global_skill_with_ai(
                                                            window, cx,
                                                        );
                                                    })),
                                            )
                                        })
                                        .child(
                                            Button::new("settings-skill-editor-cancel")
                                                .small()
                                                .ghost()
                                                .label("Cancel")
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.skill_draft_gen =
                                                        this.skill_draft_gen.wrapping_add(1);
                                                    this.skill_drafting = false;
                                                    this.skill_editor_open = false;
                                                    this.skill_editor_editing_original = None;
                                                    cx.notify();
                                                })),
                                        ),
                                ),
                        )
                        .child(
                            h_flex()
                                .gap_2()
                                .flex_wrap()
                                .child(
                                    v_flex()
                                        .w(px(220.0))
                                        .gap_1()
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(p.muted)
                                                .child("Name (slash command)"),
                                        )
                                        .child(Input::new(&self.skill_name_input).small()),
                                )
                                .child(
                                    v_flex()
                                        .flex_1()
                                        .min_w(px(220.0))
                                        .gap_1()
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(p.muted)
                                                .child("Short description"),
                                        )
                                        .child(Input::new(&self.skill_desc_input).small()),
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
                                .child(Textarea::new(&self.skill_instructions_input)),
                        )
                        .child(
                            h_flex()
                                .justify_between()
                                .items_center()
                                .gap_2()
                                .child(div().text_xs().text_color(p.muted).child(format!(
                                    "Saved to {}/<slug>/SKILL.md — available across all projects via /<slug>.",
                                    skills_dir.display()
                                )))
                                .child(
                                    Button::new("settings-skill-save")
                                        .primary()
                                        .small()
                                        .disabled(self.skill_drafting)
                                        .label("Save skill")
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.save_custom_global_skill(window, cx);
                                        })),
                                ),
                        ),
                )
            })
            // Installed Global Skills
            .child(
                v_flex()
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
                                    .child(format!(
                                        "Installed Global Skills ({})",
                                        self.global_skills.len()
                                    )),
                            )
                            .child(
                                Button::new("settings-skills-open-dir")
                                    .ghost()
                                    .xsmall()
                                    .icon(IconName::FolderOpen)
                                    .label("Open folder")
                                    .tooltip(format!("Open {} in Finder", skills_dir.display()))
                                    .on_click(cx.listener(move |this, _, _, _| {
                                        let dir = skills_dir_open.clone();
                                        this.backend.tokio.spawn(async move {
                                            let _ = tokio::task::spawn_blocking(move || {
                                                let _ = std::fs::create_dir_all(&dir);
                                                open_folder_in_file_manager(&dir);
                                            })
                                            .await;
                                        });
                                    })),
                            ),
                    )
                    .when(self.global_skills.is_empty(), |col| {
                        col.child(
                            div()
                                .p_3()
                                .rounded(crate::design::radius::MD)
                                .bg(p.panel)
                                .border_1()
                                .border_color(p.line)
                                .text_xs()
                                .text_color(p.muted)
                                .child("No global skills installed yet. Create a custom skill above or install a curated pack below."),
                        )
                    })
                    .children(self.global_skills.iter().enumerate().map(|(idx, skill)| {
                        let builtin = is_builtin_skill(skill, data_dir);
                        let confirming = self.confirm_delete_global_skill.as_deref()
                            == Some(skill.name.as_str());
                        let skill_edit = skill.clone();
                        let skill_del = skill.clone();
                        let skill_name_arm = skill.name.clone();
                        let path_tip = skill.path.display().to_string();

                        h_flex()
                            .p_3()
                            .gap_3()
                            .items_center()
                            .justify_between()
                            .rounded(crate::design::radius::MD)
                            .bg(p.panel)
                            .border_1()
                            .border_color(p.line)
                            .child(
                                v_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .gap_0p5()
                                    .child(
                                        h_flex()
                                            .gap_1p5()
                                            .items_center()
                                            .flex_wrap()
                                            .child(
                                                div()
                                                    .text_sm()
                                                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                                                    .font_family(crate::design::font::MONO)
                                                    .text_color(p.text)
                                                    .child(format!("/{}", skill.name)),
                                            )
                                            .child(
                                                Tag::secondary().small().child(if builtin {
                                                    "Built-in"
                                                } else {
                                                    "Global"
                                                }),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(p.muted)
                                            .child(if skill.description.is_empty() {
                                                path_tip.clone()
                                            } else {
                                                skill.description.clone()
                                            }),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .flex_shrink_0()
                                    .gap_1p5()
                                    .items_center()
                                    .when(!confirming, |row| {
                                        row.child(
                                            Button::new(("settings-skill-edit", idx))
                                                .ghost()
                                                .small()
                                                .label(if builtin { "Customize" } else { "Edit" })
                                                .tooltip(path_tip)
                                                .on_click(cx.listener(move |this, _, window, cx| {
                                                    this.open_edit_global_skill(
                                                        &skill_edit,
                                                        window,
                                                        cx,
                                                    );
                                                })),
                                        )
                                        .when(!builtin, |row| {
                                            row.child(
                                                Button::new(("settings-skill-del-ask", idx))
                                                    .ghost()
                                                    .small()
                                                    .icon(IconName::Trash)
                                                    .tooltip("Remove skill")
                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                        this.confirm_delete_global_skill =
                                                            Some(skill_name_arm.clone());
                                                        cx.notify();
                                                    })),
                                            )
                                        })
                                    })
                                    .when(confirming, |row| {
                                        row.child(
                                            Button::new(("settings-skill-del-confirm", idx))
                                                .danger()
                                                .small()
                                                .label("Remove")
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.delete_global_skill_confirmed(
                                                        skill_del.clone(),
                                                        cx,
                                                    );
                                                })),
                                        )
                                        .child(
                                            Button::new(("settings-skill-del-cancel", idx))
                                                .ghost()
                                                .small()
                                                .label("Cancel")
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.confirm_delete_global_skill = None;
                                                    cx.notify();
                                                })),
                                        )
                                    }),
                            )
                    })),
            )
            // Curated Skill Collections (e.g. Theo / T3 tstack)
            .child(
                v_flex()
                    .gap_2()
                    .child(
                        div()
                            .text_sm()
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .child("Curated Skill Collections"),
                    )
                    .children(CURATED_SKILL_COLLECTIONS.iter().enumerate().map(
                        |(c_idx, collection)| {
                            let selected = self
                                .curated_skill_selection
                                .get(collection.key)
                                .cloned()
                                .unwrap_or_default();
                            let selected_count = selected.len();
                            let all_selected = selected_count == collection.skills.len();
                            let installed_in_pack = collection
                                .skills
                                .iter()
                                .filter(|s| installed_slugs.contains(s.slug))
                                .count();
                            let repo_install = collection.repo.to_string();
                            let only_slugs: Vec<String> = selected.iter().cloned().collect();
                            let overwrite_flag = self.skill_import_overwrite;
                            let coll_key = collection.key;

                            v_flex()
                                .p_3p5()
                                .gap_3()
                                .rounded(crate::design::radius::LG)
                                .bg(p.panel)
                                .border_1()
                                .border_color(p.line)
                                .child(
                                    h_flex()
                                        .justify_between()
                                        .items_start()
                                        .gap_3()
                                        .flex_wrap()
                                        .child(
                                            v_flex()
                                                .flex_1()
                                                .min_w(px(220.0))
                                                .gap_1()
                                                .child(
                                                    h_flex()
                                                        .gap_1p5()
                                                        .items_center()
                                                        .flex_wrap()
                                                        .child(
                                                            div()
                                                                .text_sm()
                                                                .font_weight(
                                                                    gpui_kit::FontWeight::SEMIBOLD,
                                                                )
                                                                .child(collection.title),
                                                        )
                                                        .child(
                                                            Tag::secondary()
                                                                .small()
                                                                .child(collection.license),
                                                        )
                                                        .when(installed_in_pack > 0, |row| {
                                                            row.child(Tag::success().small().child(
                                                                format!(
                                                                    "{installed_in_pack}/{} installed",
                                                                    collection.skills.len()
                                                                ),
                                                            ))
                                                        }),
                                                )
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .text_color(p.text.opacity(0.9))
                                                        .child(collection.tagline),
                                                )
                                                .child(div().text_xs().text_color(p.muted).child(
                                                    format!(
                                                        "{} · github.com/{} · {}",
                                                        collection.author,
                                                        collection.repo,
                                                        collection.prerequisites
                                                    ),
                                                )),
                                        )
                                        .child(
                                            h_flex()
                                                .flex_shrink_0()
                                                .gap_1p5()
                                                .items_center()
                                                .child(
                                                    Button::new(("curated-skill-toggle-all", c_idx))
                                                        .ghost()
                                                        .small()
                                                        .label(if all_selected {
                                                            "Clear all"
                                                        } else {
                                                            "Select all"
                                                        })
                                                        .on_click(cx.listener(
                                                            move |this, _, _, cx| {
                                                                let entry = this
                                                                    .curated_skill_selection
                                                                    .entry(coll_key)
                                                                    .or_default();
                                                                if entry.len()
                                                                    == collection.skills.len()
                                                                {
                                                                    entry.clear();
                                                                } else {
                                                                    *entry = collection
                                                                        .skills
                                                                        .iter()
                                                                        .map(|s| s.slug.to_string())
                                                                        .collect();
                                                                }
                                                                cx.notify();
                                                            },
                                                        )),
                                                )
                                                .child(
                                                    Button::new(("curated-skill-install", c_idx))
                                                        .primary()
                                                        .small()
                                                        .disabled(
                                                            self.skill_importing
                                                                || selected_count == 0,
                                                        )
                                                        .label(if self.skill_importing {
                                                            "Installing…".to_string()
                                                        } else if installed_in_pack > 0
                                                            && overwrite_flag
                                                        {
                                                            format!("Update ({selected_count})")
                                                        } else {
                                                            format!("Install ({selected_count})")
                                                        })
                                                        .on_click(cx.listener(
                                                            move |this, _, _, cx| {
                                                                this.install_skills_from_github_async(
                                                                    repo_install.clone(),
                                                                    Some(only_slugs.clone()),
                                                                    overwrite_flag,
                                                                    cx,
                                                                );
                                                            },
                                                        )),
                                                ),
                                        ),
                                )
                                // Selectable skill rows
                                .child(
                                    v_flex().gap_1().children(
                                        collection.skills.iter().enumerate().map(
                                            |(s_idx, entry)| {
                                                let is_checked = selected.contains(entry.slug);
                                                let is_installed =
                                                    installed_slugs.contains(entry.slug);
                                                let slug_owned = entry.slug.to_string();
                                                h_flex()
                                                    .px_2p5()
                                                    .py_1p5()
                                                    .gap_2()
                                                    .items_center()
                                                    .rounded(crate::design::radius::SM)
                                                    .bg(p.bg)
                                                    .border_1()
                                                    .border_color(p.line)
                                                    .child(
                                                        Checkbox::new((
                                                            "curated-skill-pick",
                                                            c_idx * 100 + s_idx,
                                                        ))
                                                        .label(format!("/{}", entry.slug))
                                                        .checked(is_checked)
                                                        .on_click(cx.listener(
                                                            move |this, checked: &bool, _, cx| {
                                                                let set = this
                                                                    .curated_skill_selection
                                                                    .entry(coll_key)
                                                                    .or_default();
                                                                if *checked {
                                                                    set.insert(slug_owned.clone());
                                                                } else {
                                                                    set.remove(&slug_owned);
                                                                }
                                                                cx.notify();
                                                            },
                                                        )),
                                                    )
                                                    .child(
                                                        div()
                                                            .flex_1()
                                                            .min_w_0()
                                                            .text_xs()
                                                            .text_color(p.muted)
                                                            .child(entry.summary),
                                                    )
                                                    .when(is_installed, |row| {
                                                        row.child(
                                                            Tag::success()
                                                                .small()
                                                                .child("Installed"),
                                                        )
                                                    })
                                            },
                                        ),
                                    ),
                                )
                        },
                    )),
            )
            // Import from GitHub / other harnesses
            .child(
                v_flex()
                    .p_3p5()
                    .gap_2p5()
                    .rounded(crate::design::radius::LG)
                    .bg(p.panel)
                    .border_1()
                    .border_color(p.line)
                    .child(
                        div()
                            .text_sm()
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .child("Import Skills from GitHub or Other Harnesses"),
                    )
                    .child(div().text_xs().text_color(p.muted).child(
                        "Paste any GitHub repo containing `SKILL.md` files (for example `t3dotgg/tstack` or `anthropics/skills`), or import your existing skills from another coding agent.",
                    ))
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .flex_wrap()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(200.0))
                                    .child(Input::new(&self.skill_import_repo_input).small()),
                            )
                            .child(
                                Button::new("settings-skill-import-gh")
                                    .primary()
                                    .small()
                                    .disabled(self.skill_importing || repo_input_blank)
                                    .label(if self.skill_importing {
                                        "Importing…"
                                    } else {
                                        "Import from GitHub"
                                    })
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        let repo = this
                                            .skill_import_repo_input
                                            .read(cx)
                                            .value()
                                            .trim()
                                            .to_string();
                                        let overwrite = this.skill_import_overwrite;
                                        this.install_skills_from_github_async(
                                            repo, None, overwrite, cx,
                                        );
                                    })),
                            ),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .justify_between()
                            .flex_wrap()
                            .child(
                                Checkbox::new("settings-skill-overwrite")
                                    .label("Overwrite existing skills with the same name")
                                    .checked(self.skill_import_overwrite)
                                    .on_click(cx.listener(|this, checked: &bool, _, cx| {
                                        this.skill_import_overwrite = *checked;
                                        cx.notify();
                                    })),
                            )
                            .child(
                                h_flex()
                                    .gap_1p5()
                                    .items_center()
                                    .flex_wrap()
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(p.muted)
                                            .child("Import from harness:"),
                                    )
                                    .children(
                                        [
                                            ("claude", "Claude Code"),
                                            ("codex", "Codex"),
                                            ("cursor", "Cursor"),
                                            ("opencode", "OpenCode"),
                                        ]
                                        .into_iter()
                                        .enumerate()
                                        .map(|(h_idx, (key, label))| {
                                            let overwrite = self.skill_import_overwrite;
                                            Button::new(("settings-skill-harness-import", h_idx))
                                                .ghost()
                                                .xsmall()
                                                .disabled(self.skill_importing)
                                                .label(label)
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.import_skills_from_harness_async(
                                                        key.to_string(),
                                                        false,
                                                        overwrite,
                                                        cx,
                                                    );
                                                }))
                                        }),
                                    ),
                            ),
                    ),
            )
    }
}
