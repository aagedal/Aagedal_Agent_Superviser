//! Settings → Projects tab and modal project settings overlay (Folders, Capabilities, Safety).

use super::*;

impl SettingsWindow {
    pub(super) fn render_projects_tab(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let is_dark = cx.theme().mode == ThemeMode::Dark;
        let p = palette(is_dark);
        let projects = self.backend.app.settings.lock_or_recover().projects.clone();

        v_flex()
            .gap_3()
            .child(
                div()
                    .text_lg()
                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                    .child("Projects"),
            )
            .child(div().text_sm().text_color(p.muted).child(
                "A project is a main folder, optional related folders, and the isolation, capability, and safety rules enforced by both the sandbox and the guard.",
            ))
            .child({
                let typed = self.new_project_name_input.read(cx).value().to_string();
                let preview_path = if typed.trim().is_empty() {
                    "~/Developer/my-project".to_string()
                } else {
                    match superviser_core::project::sanitize_project_folder_name(&typed) {
                        Ok(clean) => format!("~/Developer/{clean}"),
                        Err(_) => "~/Developer/…".to_string(),
                    }
                };
                let can_create =
                    superviser_core::project::sanitize_project_folder_name(&typed).is_ok();
                v_flex()
                    .p_3()
                    .gap_2()
                    .rounded(px(10.0))
                    .bg(p.panel)
                    .border_1()
                    .border_color(p.line)
                    .child(
                        h_flex()
                            .justify_between()
                            .items_center()
                            .gap_2()
                            .flex_wrap()
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .child("Create a new project folder in ~/Developer"),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .font_family("Menlo")
                                    .text_color(p.muted)
                                    .child(preview_path),
                            ),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .flex_wrap()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(180.0))
                                    .child(Input::new(&self.new_project_name_input)),
                            )
                            .child(
                                Button::new("new-project-dev")
                                    .primary()
                                    .disabled(!can_create)
                                    .label("Create in ~/Developer")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.create_developer_project_in_settings(window, cx);
                                    })),
                            )
                            .child(
                                Button::new("new-project-existing")
                                    .ghost()
                                    .icon(IconName::FolderOpen)
                                    .label("Use existing folder…")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.choose_existing_folder_in_settings(cx);
                                    })),
                            ),
                    )
                    .when_some(
                        self.pending_core_folder_warning.clone(),
                        |card, (folder, warning)| {
                            let folder_confirm = folder.clone();
                            card.child(
                                v_flex()
                                    .p_2p5()
                                    .gap_2()
                                    .rounded(px(8.0))
                                    .bg(p.warn.opacity(0.12))
                                    .border_1()
                                    .border_color(p.warn)
                                    .child(
                                        h_flex()
                                            .items_start()
                                            .gap_2()
                                            .child(
                                                Icon::new(IconName::TriangleAlert)
                                                    .size(px(15.0))
                                                    .flex_shrink_0()
                                                    .text_color(p.warn),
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
                                                            .child(format!(
                                                                "Core folder selected: {}",
                                                                folder.display()
                                                            )),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_xs()
                                                            .text_color(p.text.opacity(0.9))
                                                            .child(warning),
                                                    ),
                                            ),
                                    )
                                    .child(
                                        h_flex()
                                            .justify_end()
                                            .gap_2()
                                            .child(
                                                Button::new("settings-core-pick-other")
                                                    .ghost()
                                                    .xsmall()
                                                    .label("Pick another folder…")
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.choose_existing_folder_in_settings(cx);
                                                    })),
                                            )
                                            .child(
                                                Button::new("settings-core-use-anyway")
                                                    .danger()
                                                    .xsmall()
                                                    .label("Use anyway")
                                                    .on_click(cx.listener(
                                                        move |this, _, _, cx| {
                                                            this.confirm_project_folder_in_settings(
                                                                folder_confirm.clone(),
                                                                cx,
                                                            );
                                                        },
                                                    )),
                                            ),
                                    ),
                            )
                        },
                    )
            })
            .when(projects.is_empty(), |box_| {
                box_.child(
                    div()
                        .text_sm()
                        .text_color(p.muted)
                        .child("No projects yet. Pick a folder to add one."),
                )
            })
            .children(projects.iter().enumerate().map(|(i, proj)| {
                let pid = proj.id.clone();
                let pid_chat = pid.clone();
                let pid_shell = pid.clone();
                let pid_del = pid.clone();
                let proj_clone = proj.clone();
                let confirming_del = self.confirm_delete_project.as_deref() == Some(proj.id.as_str());
                let iso_label = match proj.isolation {
                    Isolation::MacosSandbox => "macOS sandbox",
                    Isolation::LinuxVm => "Linux VM",
                };
                let net_label = if proj.network == Network::Internet {
                    "Internet on"
                } else {
                    "Internet off"
                };
                let judge_badge = match proj.judge {
                    ProjectJudge::Default => None,
                    ProjectJudge::On => Some("Judge on"),
                    ProjectJudge::Off => Some("Judge off"),
                };
                let strict_dirs =
                    proj.isolation == Isolation::MacosSandbox && !proj.allow_common_dirs;
                let folder_open = proj.main().to_path_buf();
                let core_warn = superviser_core::project::core_folder_warning(&folder_open);

                v_flex()
                    .p_3()
                    .gap_2()
                    .rounded(px(10.0))
                    .bg(p.panel)
                    .border_1()
                    .border_color(if core_warn.is_some() { p.warn.opacity(0.65) } else { p.line })
                    .child(
                        h_flex()
                            .gap_3()
                            .items_center()
                            .child(
                                v_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .gap_1()
                                    .child(
                                        div()
                                            .text_sm()
                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                            .child(proj.name.clone()),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(p.muted)
                                            .truncate()
                                            .child(proj.main().display().to_string()),
                                    )
                                    .child(
                                        h_flex()
                                            .flex_wrap()
                                            .gap_1()
                                            .child(Tag::secondary().small().child(iso_label))
                                            .child(Tag::secondary().small().child(net_label))
                                            .when(!proj.related().is_empty(), |tags| {
                                                tags.child(Tag::secondary().small().child(format!(
                                                    "+{} folder{}",
                                                    proj.related().len(),
                                                    if proj.related().len() == 1 { "" } else { "s" }
                                                )))
                                            })
                                            .when(strict_dirs, |tags| {
                                                tags.child(Tag::secondary().small().child("Strict folders"))
                                            })
                                            .when(!proj.allowed_commands.is_empty(), |tags| {
                                                tags.child(Tag::secondary().small().child(format!(
                                                    "{} auto-allowed",
                                                    proj.allowed_commands.len()
                                                )))
                                            })
                                            .when(!proj.blocked_programs.is_empty(), |tags| {
                                                tags.child(Tag::secondary().small().child(format!(
                                                    "{} blocked",
                                                    proj.blocked_programs.len()
                                                )))
                                            })
                                            .when_some(judge_badge, |tags, label| {
                                                tags.child(Tag::secondary().small().child(label))
                                            })
                                            .when_some(core_warn, |tags, warn| {
                                                tags.child(
                                                    div()
                                                        .id(("proj-core-warn", i))
                                                        .px_1p5()
                                                        .py(px(1.0))
                                                        .rounded(px(4.0))
                                                        .bg(p.warn.opacity(0.16))
                                                        .text_size(px(10.5))
                                                        .font_weight(gpui_kit::FontWeight::MEDIUM)
                                                        .text_color(p.warn)
                                                        .tooltip(move |w, cx| {
                                                            gpui_kit::component::tooltip::Tooltip::new(
                                                                warn.clone(),
                                                            )
                                                            .build(w, cx)
                                                        })
                                                        .child("Core personal folder"),
                                                )
                                            }),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .gap_2()
                                    .child(
                                        Button::new(("proj-open-folder", i))
                                            .ghost()
                                            .small()
                                            .icon(IconName::FolderOpen)
                                            .tooltip(format!(
                                                "Open {} in Finder",
                                                folder_open.display()
                                            ))
                                            .on_click(move |_, _, _| {
                                                open_folder_in_file_manager(&folder_open);
                                            }),
                                    )
                                    .child(
                                        Button::new(("proj-chat", i))
                                            .primary()
                                            .small()
                                            .label("Chat")
                                            .on_click(move |_, _, cx| {
                                                open_chat(Some(pid_chat.clone()), cx);
                                            }),
                                    )
                                    .child(
                                        Button::new(("proj-shell", i))
                                            .small()
                                            .label("Shell")
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.launch_project_harness(
                                                    pid_shell.clone(),
                                                    sandbox::ExternalHarness::Shell,
                                                    cx,
                                                );
                                            })),
                                    )
                                    .child(
                                        Button::new(("proj-edit", i))
                                            .small()
                                            .label("Edit")
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                this.start_editing_project(
                                                    proj_clone.clone(),
                                                    ProjectEditorTab::Folders,
                                                    window,
                                                    cx,
                                                );
                                            })),
                                    )
                                    .child(
                                        Button::new(("proj-del", i))
                                            .ghost()
                                            .small()
                                            .label("Delete")
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.confirm_delete_project = Some(pid_del.clone());
                                                cx.notify();
                                            })),
                                    ),
                            ),
                    )
                    .when(confirming_del, |card| {
                        let pid_confirm = pid.clone();
                        let pname = proj.name.clone();
                        card.child(
                            h_flex()
                                .p_2()
                                .gap_2()
                                .items_center()
                                .rounded(px(6.0))
                                .bg(p.bad.opacity(0.12))
                                .child(div().flex_1().text_xs().child(format!(
                                    "Remove project \"{pname}\" from Agent Superviser? (Your files on disk are not touched.)"
                                )))
                                .child(
                                    Button::new(("confirm-del-proj", i))
                                        .danger()
                                        .small()
                                        .label("Remove")
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.confirm_delete_project = None;
                                            if this
                                                .editing_project
                                                .as_ref()
                                                .is_some_and(|e| e.project.id == pid_confirm)
                                            {
                                                this.editing_project = None;
                                            }
                                            if let Err(e) = this.backend.app.delete_project(&pid_confirm) {
                                                this.set_notice(format!("{e:#}"), true, cx);
                                            } else {
                                                let app = this.backend.app.clone();
                                                this.backend.tokio.spawn(async move {
                                                    app.sync_judge().await;
                                                });
                                                cx.notify();
                                            }
                                        })),
                                )
                                .child(
                                    Button::new(("cancel-del-proj", i))
                                        .small()
                                        .label("Cancel")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.confirm_delete_project = None;
                                            cx.notify();
                                        })),
                                ),
                        )
                    })
            }))
            .child({
                let installed_editors = files::editors();
                let configured = self.backend.app.default_editor();
                let resolved = files::resolve_default_editor(configured.as_deref());
                v_flex()
                    .p_3()
                    .gap_2()
                    .rounded(px(10.0))
                    .bg(p.panel)
                    .border_1()
                    .border_color(p.line)
                    .child(
                        div()
                            .text_sm()
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .child("Default code editor"),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(p.muted)
                            .child("Used when opening highlighted files from chat or the Diff Review Drawer in a code editor."),
                    )
                    .child(
                        h_flex()
                            .flex_wrap()
                            .gap_1p5()
                            .child({
                                let auto_label = match files::resolve_default_editor(None) {
                                    Some(ed) => format!("Auto ({})", files::short_editor_label(ed)),
                                    None => "Auto".into(),
                                };
                                let btn = Button::new("editor-auto").small().label(auto_label);
                                let btn = if configured.is_none() { btn.primary() } else { btn.ghost() };
                                btn.on_click(cx.listener(|this, _, _, cx| {
                                    if let Err(e) = this.backend.app.set_default_editor(None) {
                                        this.set_notice(format!("{e:#}"), true, cx);
                                    } else {
                                        cx.notify();
                                    }
                                }))
                            })
                            .children(installed_editors.iter().enumerate().map(|(i, &ed)| {
                                let is_sel = configured.as_deref() == Some(ed);
                                let ed_name = ed.to_string();
                                let btn = Button::new(("editor-pick", i))
                                    .small()
                                    .label(files::short_editor_label(ed));
                                let btn = if is_sel { btn.primary() } else { btn.ghost() };
                                btn.on_click(cx.listener(move |this, _, _, cx| {
                                    if let Err(e) = this
                                        .backend
                                        .app
                                        .set_default_editor(Some(ed_name.clone()))
                                    {
                                        this.set_notice(format!("{e:#}"), true, cx);
                                    } else {
                                        cx.notify();
                                    }
                                }))
                            })),
                    )
                    .when(resolved.is_none(), |card| {
                        card.child(
                            div()
                                .text_xs()
                                .text_color(p.muted)
                                .child("No supported code editors detected in /Applications."),
                        )
                    })
            })
            .child({
                let saved_prompt = self.backend.app.custom_system_prompt();
                let draft_prompt = self.global_prompt_input.read(cx).value().trim().to_string();
                let dirty = draft_prompt != saved_prompt;
                let has_text = !draft_prompt.is_empty();
                v_flex()
                    .p_3()
                    .gap_2()
                    .rounded(px(10.0))
                    .bg(p.panel)
                    .border_1()
                    .border_color(p.line)
                    .child(
                        h_flex()
                            .justify_between()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .child("Global custom instructions"),
                            )
                            .when(dirty, |row| {
                                row.child(Tag::secondary().small().child("Unsaved"))
                            }),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(p.muted)
                            .child("Appended to the system prompt for all built-in chats across every project without replacing tool or safety rules. Use this for your style and workflow preferences (use /memory for repo-specific facts)."),
                    )
                    .child(Textarea::new(&self.global_prompt_input))
                    .child(
                        h_flex()
                            .justify_between()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(p.muted)
                                    .child("You can also add project-specific instructions inside each project's Capabilities settings."),
                            )
                            .child(
                                h_flex()
                                    .gap_1p5()
                                    .items_center()
                                    .when(has_text, |row| {
                                        row.child(
                                            Button::new("global-prompt-clear")
                                                .ghost()
                                                .small()
                                                .label("Clear")
                                                .on_click(cx.listener(|this, _, window, cx| {
                                                    this.global_prompt_input.update(cx, |s, cx| {
                                                        s.set_value("", window, cx);
                                                    });
                                                    if let Err(e) = this
                                                        .backend
                                                        .app
                                                        .set_custom_system_prompt(String::new())
                                                    {
                                                        this.set_notice(format!("{e:#}"), true, cx);
                                                    } else {
                                                        this.set_notice(
                                                            "Cleared global custom instructions.",
                                                            false,
                                                            cx,
                                                        );
                                                    }
                                                })),
                                        )
                                    })
                                    .child(
                                        Button::new("global-prompt-save")
                                            .small()
                                            .when(dirty, |b| b.primary())
                                            .disabled(!dirty)
                                            .label("Save instructions")
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                let val = this
                                                    .global_prompt_input
                                                    .read(cx)
                                                    .value()
                                                    .trim()
                                                    .to_string();
                                                if let Err(e) =
                                                    this.backend.app.set_custom_system_prompt(val)
                                                {
                                                    this.set_notice(format!("{e:#}"), true, cx);
                                                } else {
                                                    this.set_notice(
                                                        "Saved global custom instructions.",
                                                        false,
                                                        cx,
                                                    );
                                                }
                                            })),
                                    ),
                            ),
                    )
            })
    }

    pub(super) fn render_project_editor_overlay(
        &self,
        editor: &ProjectEditor,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let is_dark = cx.theme().mode == ThemeMode::Dark;
        let p = palette(is_dark);
        let live_name = editor.name_input.read(cx).value().trim().to_string();
        let display_name = if live_name.is_empty() {
            editor.project.name.clone()
        } else {
            live_name
        };
        let main_path = editor.project.main().display().to_string();
        let active_tab = editor.tab;
        let selected_ix = ProjectEditorTab::ALL
            .iter()
            .position(|&t| t == active_tab)
            .unwrap_or(0);

        let mut tab_bar = TabBar::new("project-editor-tabs")
            .underline()
            .selected_index(selected_ix)
            .on_click(cx.listener(|this, ix, _, cx| {
                if let (Some(ed), Some(&next)) =
                    (&mut this.editing_project, ProjectEditorTab::ALL.get(*ix))
                {
                    ed.tab = next;
                    ed.scroll_handle
                        .set_offset(gpui_kit::point(px(0.0), px(0.0)));
                    cx.notify();
                }
            }));
        for tab in ProjectEditorTab::ALL {
            tab_bar = tab_bar.child(Tab::new().label(tab.label()));
        }

        h_flex()
            .id("project-editor-backdrop")
            .occlude()
            .absolute()
            .inset_0()
            .size_full()
            .p_4()
            .items_center()
            .justify_center()
            .bg(hsla(0.0, 0.0, 0.0, if is_dark { 0.56 } else { 0.34 }))
            .on_scroll(|_, _, cx| {
                cx.stop_propagation();
            })
            .on_click(cx.listener(|this, _, window, cx| {
                this.editing_project = None;
                this.focus_handle.focus(window, cx);
                cx.notify();
            }))
            .child(
                v_flex()
                    .id("project-editor-sheet")
                    .occlude()
                    .w_full()
                    .max_w(px(720.0))
                    .h_full()
                    .max_h(px(640.0))
                    .min_h_0()
                    .rounded(px(12.0))
                    .overflow_hidden()
                    .bg(p.bg)
                    .border_1()
                    .border_color(p.line)
                    .shadow_lg()
                    .on_click(|_, _, cx| {
                        cx.stop_propagation();
                    })
                    // Header
                    .child(
                        h_flex()
                            .flex_shrink_0()
                            .px_5()
                            .pt_4()
                            .pb_3()
                            .gap_3()
                            .items_start()
                            .justify_between()
                            .bg(p.panel)
                            .child(
                                v_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .gap_0p5()
                                    .child(
                                        div()
                                            .text_base()
                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                            .truncate()
                                            .child(format!("Project settings · {display_name}")),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_family("Menlo")
                                            .text_color(p.muted)
                                            .truncate()
                                            .child(main_path),
                                    ),
                            )
                            .child(
                                Button::new("close-project-editor")
                                    .ghost()
                                    .small()
                                    .label("×")
                                    .tooltip("Close (Esc)")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.editing_project = None;
                                        this.focus_handle.focus(window, cx);
                                        cx.notify();
                                    })),
                            ),
                    )
                    // Section tab bar
                    .child(
                        div()
                            .flex_shrink_0()
                            .px_4()
                            .bg(p.panel)
                            .border_b_1()
                            .border_color(p.line)
                            .child(tab_bar),
                    )
                    // Scrollable section content
                    .child(
                        div()
                            .relative()
                            .flex_1()
                            .min_h_0()
                            .w_full()
                            .overflow_hidden()
                            .child(
                                div()
                                    .id("project-editor-scroll")
                                    .track_scroll(&editor.scroll_handle)
                                    .absolute()
                                    .inset_0()
                                    .overflow_y_scroll()
                                    .child(v_flex().w_full().p_5().gap_4().child(match active_tab {
                                        ProjectEditorTab::Folders => {
                                            self.render_project_folders_section(editor, cx).into_any_element()
                                        }
                                        ProjectEditorTab::Capabilities => {
                                            self.render_project_capabilities_section(editor, cx).into_any_element()
                                        }
                                        ProjectEditorTab::Safety => {
                                            self.render_project_safety_section(editor, cx).into_any_element()
                                        }
                                    })),
                            )
                            .vertical_scrollbar(&editor.scroll_handle),
                    )
                    // Sticky footer
                    .child(
                        h_flex()
                            .flex_shrink_0()
                            .px_5()
                            .py_3()
                            .gap_2()
                            .items_center()
                            .justify_between()
                            .bg(p.panel)
                            .border_t_1()
                            .border_color(p.line)
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(p.muted)
                                    .child("⌘S to save · Esc to close"),
                            )
                            .child(
                                h_flex()
                                    .gap_2()
                                    .child(
                                        Button::new("cancel-edit-proj")
                                            .small()
                                            .label("Cancel")
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.editing_project = None;
                                                this.focus_handle.focus(window, cx);
                                                cx.notify();
                                            })),
                                    )
                                    .child(
                                        Button::new("save-edit-proj")
                                            .primary()
                                            .small()
                                            .label("Save changes")
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.save_editing_project(window, cx);
                                            })),
                                    ),
                            ),
                    ),
            )
    }

    fn render_project_folders_section(
        &self,
        editor: &ProjectEditor,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let is_dark = cx.theme().mode == ThemeMode::Dark;
        let p = palette(is_dark);
        let proj = &editor.project;
        let choices = &editor.isolation_choices;
        let is_macos_sandbox = proj.isolation == Isolation::MacosSandbox;

        v_flex()
            .gap_3()
            // Name & Isolation card
            .child(
                v_flex()
                    .p_3()
                    .gap_3()
                    .rounded(px(10.0))
                    .bg(p.panel)
                    .border_1()
                    .border_color(p.line)
                    .child(
                        v_flex()
                            .gap_1()
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .child("Project name & isolation"),
                            )
                            .child(Input::new(&editor.name_input)),
                    )
                    .child(
                        v_flex()
                            .gap_1p5()
                            .child(
                                h_flex()
                                    .gap_2()
                                    .items_center()
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(p.muted)
                                            .child("Isolation backend"),
                                    )
                                    .child(crate::learn::inline_explainer_popover(
                                        "proj-iso-modes-exp",
                                        "Which should I pick?",
                                        &crate::learn::ISOLATION_MODES_CONCEPT,
                                        None,
                                        px(11.0),
                                        gpui_kit::FontWeight::NORMAL,
                                        p.muted,
                                        p.muted.opacity(0.55),
                                        p,
                                    )),
                            )
                            .child(
                                h_flex()
                                    .flex_wrap()
                                    .gap_2()
                                    .children(choices.iter().enumerate().map(|(i, choice)| {
                                        let selected = proj.isolation == choice.isolation;
                                        let iso = choice.isolation;
                                        let unavailable = choice.unavailable.clone();
                                        let setup_note = choice.setup.clone();
                                        v_flex()
                                            .gap_1()
                                            .child(
                                                h_flex()
                                                    .gap_1()
                                                    .items_center()
                                                    .child(
                                                        Button::new(("iso-choice", i))
                                                            .small()
                                                            .when(selected, |b| b.primary())
                                                            .disabled(unavailable.is_some())
                                                            .label(match iso {
                                                                Isolation::MacosSandbox => "macOS sandbox",
                                                                Isolation::LinuxVm => "Linux VM",
                                                            })
                                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                                if let Some(ed) = &mut this.editing_project {
                                                                    ed.project.isolation = iso;
                                                                    cx.notify();
                                                                }
                                                            })),
                                                    )
                                                    .when(setup_note.is_some(), |row| {
                                                        row.child(
                                                            Button::new(("iso-install", i))
                                                                .link()
                                                                .small()
                                                                .label("Get installer…")
                                                                .on_click(cx.listener(|this, _, _, cx| {
                                                                    let (tx, rx) = tokio::sync::oneshot::channel();
                                                                    this.backend.tokio.spawn(async move {
                                                                        let url = sandbox::container::installer_url().await;
                                                                        let res = files::open_url(&url)
                                                                            .map(|_| url)
                                                                            .map_err(|e| format!("{e}"));
                                                                        let _ = tx.send(res);
                                                                    });
                                                                    cx.spawn(async move |this, cx| {
                                                                        if let Ok(Err(e)) = rx.await {
                                                                            let _ = this.update(cx, |this, cx| {
                                                                                this.set_notice(e, true, cx);
                                                                            });
                                                                        }
                                                                    })
                                                                    .detach();
                                                                })),
                                                        )
                                                    }),
                                            )
                                            .when_some(unavailable, |col, why| {
                                                col.child(div().text_xs().text_color(p.muted).child(why))
                                            })
                                    })),
                            )
                            .child(div().text_xs().text_color(p.muted).child(match proj.isolation {
                                Isolation::MacosSandbox => {
                                    "Runs commands on this Mac inside a kernel-enforced Seatbelt profile with access to your local toolchains."
                                }
                                Isolation::LinuxVm => {
                                    "Runs commands inside an isolated Linux VM that only mounts this project's folders."
                                }
                            })),
                    ),
            )
            // Project folders card
            .child(
                v_flex()
                    .p_3()
                    .gap_2p5()
                    .rounded(px(10.0))
                    .bg(p.panel)
                    .border_1()
                    .border_color(p.line)
                    .child(
                        h_flex()
                            .justify_between()
                            .items_center()
                            .gap_2()
                            .child(
                                v_flex()
                                    .gap_0p5()
                                    .child(
                                        div()
                                            .text_sm()
                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                            .child("Project folders"),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(p.muted)
                                            .child("Folders the agent has access to read or modify."),
                                    ),
                            )
                            .child(
                                Button::new("add-related-folder")
                                    .small()
                                    .label("+ Add folder…")
                                    .on_click(cx.listener(|_this, _, _, cx| {
                                        let view = cx.entity().downgrade();
                                        choose_folder(
                                            "Choose a related folder",
                                            move |folder, cx| {
                                                let _ = view.update(cx, |this, cx| {
                                                    if let Some(ed) = &mut this.editing_project
                                                        && !ed
                                                            .project
                                                            .folders
                                                            .iter()
                                                            .any(|f| f.path == folder)
                                                    {
                                                        ed.project.folders.push(Folder {
                                                            path: folder,
                                                            writable: false,
                                                        });
                                                        cx.notify();
                                                    }
                                                });
                                            },
                                            cx,
                                        );
                                    })),
                            ),
                    )
                    // Main folder row
                    .child(
                        h_flex()
                            .p_2()
                            .gap_2()
                            .items_center()
                            .rounded(px(6.0))
                            .bg(p.bg)
                            .border_1()
                            .border_color(p.line)
                            .child(
                                Icon::new(IconName::FolderOpen)
                                    .size(px(14.0))
                                    .text_color(p.accent),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_xs()
                                    .font_family("Menlo")
                                    .truncate()
                                    .child(proj.main().display().to_string()),
                            )
                            .child(Tag::secondary().small().child("Main · Read & Write")),
                    )
                    // Related folders
                    .when(proj.related().is_empty(), |card| {
                        card.child(
                            div()
                                .text_xs()
                                .text_color(p.muted)
                                .child("No extra folders added. Add shared libraries, docs, or companion repos if the agent needs them."),
                        )
                    })
                    .children(proj.related().iter().enumerate().map(|(i, folder)| {
                        let folder_idx = i + 1;
                        let writable = folder.writable;
                        h_flex()
                            .p_2()
                            .gap_2()
                            .items_center()
                            .rounded(px(6.0))
                            .bg(p.bg)
                            .border_1()
                            .border_color(p.line)
                            .child(
                                Icon::new(IconName::FolderOpen)
                                    .size(px(14.0))
                                    .text_color(p.muted),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_xs()
                                    .font_family("Menlo")
                                    .truncate()
                                    .child(folder.path.display().to_string()),
                            )
                            .child(
                                Button::new(("rel-rw", i))
                                    .small()
                                    .when(writable, |b| b.primary())
                                    .label(if writable { "Read & Write" } else { "Read-only" })
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if let Some(ed) = &mut this.editing_project
                                            && let Some(f) = ed.project.folders.get_mut(folder_idx)
                                        {
                                            f.writable = !f.writable;
                                            cx.notify();
                                        }
                                    })),
                            )
                            .child(
                                Button::new(("rel-rm", i))
                                    .ghost()
                                    .small()
                                    .label("×")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if let Some(ed) = &mut this.editing_project
                                            && folder_idx < ed.project.folders.len()
                                        {
                                            ed.project.folders.remove(folder_idx);
                                            cx.notify();
                                        }
                                    })),
                            )
                    })),
            )
            // Common config & cache directories card
            .child(
                v_flex()
                    .p_3()
                    .gap_2()
                    .rounded(px(10.0))
                    .bg(p.panel)
                    .border_1()
                    .border_color(p.line)
                    .child(
                        div()
                            .text_sm()
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .child("Tool caches & config directories"),
                    )
                    .child(
                        Checkbox::new("proj-common-dirs")
                            .checked(proj.allow_common_dirs)
                            .disabled(!is_macos_sandbox)
                            .label("Allow common tool caches & config directories (npm, cargo, .config, etc.)")
                            .on_click(cx.listener(|this, checked: &bool, _, cx| {
                                if let Some(ed) = &mut this.editing_project {
                                    ed.project.allow_common_dirs = *checked;
                                    cx.notify();
                                }
                            })),
                    )
                    .child(div().text_xs().text_color(p.muted).child(if is_macos_sandbox {
                        "Lets package managers, compilers, and linters write to standard caches and non-secret config directories. Uncheck to restrict writes strictly to this project's folders and temp directories."
                    } else {
                        "Only applies to the macOS sandbox. Linux VMs never mount your Mac's home config or cache directories."
                    }))
                    .when(is_macos_sandbox, |card| {
                        let show_detail = editor.show_common_dirs_detail;
                        let dirs_list = seatbelt::COMMON_CONFIG_DIRS_IN_HOME
                            .iter()
                            .map(|d| format!("~/{d}"))
                            .collect::<Vec<_>>()
                            .join(", ");
                        card.child(
                            h_flex().child(
                                Button::new("toggle-common-dirs-detail")
                                    .ghost()
                                    .xsmall()
                                    .icon(if show_detail {
                                        IconName::ChevronDown
                                    } else {
                                        IconName::ChevronRight
                                    })
                                    .label(if show_detail {
                                        "Hide included directories"
                                    } else {
                                        "Show included directories"
                                    })
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        if let Some(ed) = &mut this.editing_project {
                                            ed.show_common_dirs_detail = !ed.show_common_dirs_detail;
                                            cx.notify();
                                        }
                                    })),
                            ),
                        )
                        .when(show_detail, |card| {
                            card.child(
                                v_flex()
                                    .p_2p5()
                                    .gap_1p5()
                                    .rounded(px(6.0))
                                    .bg(p.bg)
                                    .border_1()
                                    .border_color(p.line)
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_family("Menlo")
                                            .text_color(p.text)
                                            .child(dirs_list),
                                    )
                                    .child(div().text_xs().text_color(p.muted).child(
                                        "Always protected even when enabled: credentials (~/.ssh, ~/.aws, ~/.npmrc, ~/.config/gh, ~/.config/gcloud, ~/.config/git/credentials, Keychains, browsers) stay unreadable, and harness configs (~/.config/opencode, ~/.config/entropy) stay read-only.",
                                    )),
                            )
                        })
                    }),
            )
    }

    fn render_project_capabilities_section(
        &self,
        editor: &ProjectEditor,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let is_dark = cx.theme().mode == ThemeMode::Dark;
        let p = palette(is_dark);
        let proj = &editor.project;
        let mcp_servers = &editor.mcp_servers;

        v_flex()
            .gap_3()
            // Agent tools & MCP card
            .child(
                v_flex()
                    .p_3()
                    .gap_2p5()
                    .rounded(px(10.0))
                    .bg(p.panel)
                    .border_1()
                    .border_color(p.line)
                    .child(
                        v_flex()
                            .gap_0p5()
                            .child(
                                h_flex()
                                    .gap_2()
                                    .items_center()
                                    .child(
                                        div()
                                            .text_sm()
                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                            .child("Agent tools"),
                                    )
                                    .child(crate::learn::inline_explainer_popover(
                                        "proj-agent-tools-exp",
                                        "How tools work",
                                        &crate::learn::AGENT_TOOLS_CONCEPT,
                                        None,
                                        px(11.0),
                                        gpui_kit::FontWeight::NORMAL,
                                        p.muted,
                                        p.muted.opacity(0.55),
                                        p,
                                    )),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(p.muted)
                                    .child("Turn off capabilities this project shouldn't use. Enforced in both the harness and the guard."),
                            ),
                    )
                    .child(v_flex().gap_1p5().children(TOOL_GROUPS.iter().enumerate().map(
                        |(i, group)| {
                            let key = group.key;
                            let allowed = proj.allows(key);
                            let guide = crate::learn::tool_group_guide(key);
                            h_flex()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .child(
                                    Checkbox::new(("tool-group", i))
                                        .checked(allowed)
                                        .label(group.label)
                                        .on_click(cx.listener(move |this, checked: &bool, _, cx| {
                                            if let Some(ed) = &mut this.editing_project {
                                                ed.project.tools_off.retain(|k| k != key);
                                                if !*checked {
                                                    ed.project.tools_off.push(key.to_string());
                                                }
                                                cx.notify();
                                            }
                                        })),
                                )
                                .when_some(guide, |row, concept| {
                                    row.child(crate::learn::inline_explainer_popover(
                                        format!("proj-tool-exp-{key}"),
                                        "How it works",
                                        concept,
                                        None,
                                        px(11.0),
                                        gpui_kit::FontWeight::NORMAL,
                                        p.muted,
                                        p.muted.opacity(0.55),
                                        p,
                                    ))
                                })
                        },
                    )))
                    .when(!mcp_servers.is_empty(), |card| {
                        card.child(
                            v_flex()
                                .pt_2()
                                .gap_1p5()
                                .border_t_1()
                                .border_color(p.line)
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(p.muted)
                                        .child("MCP servers (uncheck to disable for this project)"),
                                )
                                .children(mcp_servers.iter().enumerate().map(|(i, srv)| {
                                    let enabled = !proj.mcp_off.iter().any(|m| m == srv);
                                    let srv_name = srv.clone();
                                    Checkbox::new(("mcp-srv", i))
                                        .checked(enabled)
                                        .label(srv.clone())
                                        .on_click(cx.listener(move |this, checked: &bool, _, cx| {
                                            if let Some(ed) = &mut this.editing_project {
                                                ed.project.mcp_off.retain(|m| m != &srv_name);
                                                if !*checked {
                                                    ed.project.mcp_off.push(srv_name.clone());
                                                }
                                                cx.notify();
                                            }
                                        }))
                                })),
                        )
                    }),
            )
            // Commands: approvals, allowlist, blocklist
            .child(
                v_flex()
                    .p_3()
                    .gap_3()
                    .rounded(px(10.0))
                    .bg(p.panel)
                    .border_1()
                    .border_color(p.line)
                    .child(
                        v_flex()
                            .gap_0p5()
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .child("Commands & approvals"),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(p.muted)
                                    .child("Control when the agent asks for permission and which commands are auto-allowed or blocked."),
                            ),
                    )
                    // Approvals
                    .child(
                        v_flex()
                            .gap_1p5()
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(p.muted)
                                    .child("Ask before acting (built-in agent)"),
                            )
                            .child(h_flex().flex_wrap().gap_2().children(
                                [
                                    (Approvals::Commands, "Before commands"),
                                    (Approvals::Everything, "Commands & file edits"),
                                    (Approvals::Never, "Never ask"),
                                ]
                                .into_iter()
                                .enumerate()
                                .map(|(i, (val, label))| {
                                    Button::new(("appr", i))
                                        .small()
                                        .when(proj.approvals == val, |b| b.primary())
                                        .label(label)
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            if let Some(ed) = &mut this.editing_project {
                                                ed.project.approvals = val;
                                                cx.notify();
                                            }
                                        }))
                                }),
                            )),
                    )
                    // Allowed commands (auto-approve prefixes)
                    .child(
                        v_flex()
                            .gap_1p5()
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                                    .child("Command allowlist (auto-approve prefixes, comma-separated)"),
                            )
                            .child(div().text_xs().text_color(p.muted).child(
                                "Simple, non-chained commands matching these prefixes run without prompting under \"Before commands\". Blocked programs and built-in dangerous commands still take precedence.",
                            ))
                            .child(Input::new(&editor.allowed_commands_input))
                            .child(
                                h_flex()
                                    .flex_wrap()
                                    .gap_1()
                                    .children(SUGGESTED_ALLOWED_COMMANDS.iter().enumerate().map(
                                        |(i, cmd)| {
                                            let cmd_str = *cmd;
                                            Button::new(("sug-allow-cmd", i))
                                                .ghost()
                                                .small()
                                                .label(format!("+{cmd_str}"))
                                                .on_click(cx.listener(
                                                    move |this, _, window, cx| {
                                                        if let Some(ed) = &mut this.editing_project {
                                                            let cur = ed
                                                                .allowed_commands_input
                                                                .read(cx)
                                                                .value()
                                                                .to_string();
                                                            let mut list = split_comma_list(&cur);
                                                            if !list.iter().any(|x| x == cmd_str) {
                                                                list.push(cmd_str.to_string());
                                                                let joined = list.join(", ");
                                                                ed.allowed_commands_input.update(
                                                                    cx,
                                                                    |s, cx| {
                                                                        s.set_value(
                                                                            joined, window, cx,
                                                                        );
                                                                    },
                                                                );
                                                            }
                                                        }
                                                    },
                                                ))
                                        },
                                    )),
                            ),
                    )
                    // Blocked programs
                    .child(
                        v_flex()
                            .gap_1p5()
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                                    .child("Command blocklist (blocked programs, comma-separated)"),
                            )
                            .child(div().text_xs().text_color(p.muted).child(
                                "Programs this project may never run, enforced by both the guard (including inside subshells) and the macOS sandbox.",
                            ))
                            .child(Input::new(&editor.programs_input))
                            .child(
                                h_flex()
                                    .flex_wrap()
                                    .gap_1()
                                    .children(SUGGESTED_PROGRAMS.iter().enumerate().map(
                                        |(i, prog)| {
                                            let prog_str = *prog;
                                            Button::new(("sug-prog", i))
                                                .ghost()
                                                .small()
                                                .label(format!("+{prog_str}"))
                                                .on_click(cx.listener(
                                                    move |this, _, window, cx| {
                                                        if let Some(ed) = &mut this.editing_project {
                                                            let cur = ed
                                                                .programs_input
                                                                .read(cx)
                                                                .value()
                                                                .to_string();
                                                            let mut list = split_tokens(&cur);
                                                            if !list.iter().any(|x| x == prog_str) {
                                                                list.push(prog_str.to_string());
                                                                let joined = list.join(", ");
                                                                ed.programs_input.update(
                                                                    cx,
                                                                    |s, cx| {
                                                                        s.set_value(
                                                                            joined, window, cx,
                                                                        );
                                                                    },
                                                                );
                                                            }
                                                        }
                                                    },
                                                ))
                                        },
                                    )),
                            ),
                    ),
            )
            // Network card
            .child(
                v_flex()
                    .p_3()
                    .gap_2p5()
                    .rounded(px(10.0))
                    .bg(p.panel)
                    .border_1()
                    .border_color(p.line)
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .child("Network"),
                            )
                            .child(crate::learn::inline_explainer_popover(
                                "proj-hosts-exp",
                                "How host checks work",
                                &crate::learn::ALLOWED_HOSTS_CONCEPT,
                                None,
                                px(11.0),
                                gpui_kit::FontWeight::NORMAL,
                                p.muted,
                                p.muted.opacity(0.55),
                                p,
                            )),
                    )
                    .child(
                        Checkbox::new("proj-net")
                            .checked(proj.network == Network::Internet)
                            .label("Allow internet access inside the sandbox")
                            .on_click(cx.listener(|this, checked, _, cx| {
                                if let Some(ed) = &mut this.editing_project {
                                    ed.project.network = if *checked {
                                        Network::Internet
                                    } else {
                                        Network::LocalOnly
                                    };
                                    cx.notify();
                                }
                            })),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(p.muted)
                            .child("Web search, URLs you paste in chat, search results, and standard package registries work automatically when Internet is enabled — you do not need to add sites below."),
                    )
                    .child(
                        v_flex()
                            .gap_1()
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                                    .text_color(p.muted)
                                    .child("Extra allowed domains (optional)"),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(p.muted.opacity(0.85))
                                    .child("Leave blank unless you want the agent to reach a private API or internal site directly without you pasting its URL first."),
                            )
                            .child(Input::new(&editor.hosts_input)),
                    ),
            )
            // Per-project custom instructions card
            .child(
                v_flex()
                    .p_3()
                    .gap_2()
                    .rounded(px(10.0))
                    .bg(p.panel)
                    .border_1()
                    .border_color(p.line)
                    .child(
                        div()
                            .text_sm()
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .child("Project custom instructions (optional)"),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(p.muted)
                            .child("Appended to the system prompt for built-in chats in this project (after any global instructions) without replacing tool or safety rules."),
                    )
                    .child(Textarea::new(&editor.custom_prompt_input)),
            )
    }

    fn render_project_safety_section(
        &self,
        editor: &ProjectEditor,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let is_dark = cx.theme().mode == ThemeMode::Dark;
        let p = palette(is_dark);
        let proj = &editor.project;
        let global_judge_on = self.backend.app.settings.lock_or_recover().judge;
        let judge_model = self.backend.app.catalog.judge.clone();
        let judge_installed = self.backend.app.judge_installed().is_some();
        let judge_fits = self.backend.app.judge_fits();
        let judge_downloading = self.downloads.contains_key(JUDGE_DOWNLOAD);
        let judge_status = self.backend.app.judge_status.lock_or_recover().clone();
        let judge_mem = judge_model.as_ref().map_or(0, |j| j.judge_required());

        let (status_label, status_color) = if !judge_fits {
            ("Not enough memory".to_string(), p.muted)
        } else if !judge_installed {
            ("Not downloaded".to_string(), p.muted)
        } else {
            match &judge_status {
                JudgeStatus::Idle => (
                    match proj.judge {
                        ProjectJudge::On => "Ready (starts when a chat model loads)".into(),
                        ProjectJudge::Off => "Disabled for this project".into(),
                        ProjectJudge::Default if global_judge_on => {
                            "Idle (starts when a chat model loads)".into()
                        }
                        ProjectJudge::Default => "Off (global default)".into(),
                    },
                    p.muted,
                ),
                JudgeStatus::Loading => ("Loading d3-mini…".into(), p.accent),
                JudgeStatus::Running => ("Running".into(), p.good),
                JudgeStatus::Failed { error } => (format!("Failed: {error}"), p.bad),
            }
        };

        let default_label = if global_judge_on {
            "Use global default (On)"
        } else {
            "Use global default (Off)"
        };

        let always_blocked_bins = seatbelt::BLOCKED_PROGRAMS
            .iter()
            .map(|path| path.rsplit('/').next().unwrap_or(path))
            .collect::<Vec<_>>()
            .join(", ");

        v_flex()
            .gap_3()
            // Decision judge card
            .child(
                v_flex()
                    .p_3()
                    .gap_2p5()
                    .rounded(px(10.0))
                    .bg(p.panel)
                    .border_1()
                    .border_color(p.line)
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
                                            .child("Decision judge (d3-mini)"),
                                    )
                                    .child(crate::learn::inline_explainer_popover(
                                        "proj-judge-exp",
                                        "How it works",
                                        &crate::learn::DECISION_JUDGE_CONCEPT,
                                        None,
                                        px(11.0),
                                        gpui_kit::FontWeight::NORMAL,
                                        p.muted,
                                        p.muted.opacity(0.55),
                                        p,
                                    )),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(status_color)
                                    .child(status_label),
                            ),
                    )
                    .child(div().text_xs().text_color(p.muted).child(if judge_fits {
                        format!(
                            "Reviews suspicious (WARN) tool calls against your request using a local safety model (~{} of memory beside your chat model when running).",
                            gib(judge_mem)
                        )
                    } else {
                        "This Mac does not have enough memory to run the decision judge beside a chat model."
                            .into()
                    }))
                    .child(h_flex().flex_wrap().gap_2().children(
                        [
                            (ProjectJudge::Default, default_label, false),
                            (ProjectJudge::On, "Always on", !judge_fits || !judge_installed),
                            (ProjectJudge::Off, "Off", false),
                        ]
                        .into_iter()
                        .enumerate()
                        .map(|(i, (val, label, disabled))| {
                            Button::new(("proj-judge", i))
                                .small()
                                .disabled(disabled)
                                .when(proj.judge == val, |b| b.primary())
                                .label(label)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if let Some(ed) = &mut this.editing_project {
                                        ed.project.judge = val;
                                        cx.notify();
                                    }
                                }))
                        }),
                    ))
                    .when(judge_fits && !judge_installed, |card| {
                        let dl_size = judge_model.as_ref().map_or(0, |m| m.quant.size);
                        card.child(
                            h_flex()
                                .gap_2()
                                .items_center()
                                .child(
                                    Button::new("proj-dl-judge")
                                        .primary()
                                        .small()
                                        .disabled(judge_downloading)
                                        .label(if judge_downloading {
                                            "Downloading safety check model…"
                                        } else {
                                            "Download safety check model"
                                        })
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            if let Err(e) = this.backend.start_download_judge() {
                                                this.set_notice(e, true, cx);
                                            } else {
                                                cx.notify();
                                            }
                                        })),
                                )
                                .child(div().text_xs().text_color(p.muted).child(gib(dl_size))),
                        )
                    })
                    .child(div().text_xs().text_color(p.muted).child(
                        "Fail-closed timeout rules and the live guard tool-call log are configured in Settings → Safety.",
                    )),
            )
            // Always-blocked protections info card
            .child(
                v_flex()
                    .p_3()
                    .gap_3()
                    .rounded(px(10.0))
                    .bg(p.panel)
                    .border_1()
                    .border_color(p.line)
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(
                                Icon::new(IconName::ShieldCheck)
                                    .size(px(15.0))
                                    .text_color(p.good),
                            )
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .child("Always blocked (cannot be disabled)"),
                            ),
                    )
                    .child(div().text_xs().text_color(p.muted).child(
                        "Even with \"Never ask\" or internet enabled, Agent Superviser always enforces these protections across the sandbox, built-in harness, and guard.",
                    ))
                    // 1. Built-in dangerous commands
                    .child(
                        v_flex()
                            .p_2p5()
                            .gap_1()
                            .rounded(px(6.0))
                            .bg(p.bg)
                            .border_1()
                            .border_color(p.line)
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .child("Destructive shell commands (built-in harness)"),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .font_family("Menlo")
                                    .text_color(p.muted)
                                    .child("rm -rf / or ~ · git push --force / -f · git reset --hard · git clean -f · curl/wget | sh · sudo · mkfs.* · dd if="),
                            ),
                    )
                    // 2. Sandbox OS-escape & credential blocks
                    .child(
                        v_flex()
                            .p_2p5()
                            .gap_1()
                            .rounded(px(6.0))
                            .bg(p.bg)
                            .border_1()
                            .border_color(p.line)
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .child("OS escapes & private data (macOS Seatbelt sandbox)"),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(p.muted)
                                    .child(format!(
                                        "Blocked binaries & sockets: {always_blocked_bins}, AppleEvents, LaunchServices, and Docker/Colima/OrbStack/Rancher daemon sockets."
                                    )),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(p.muted)
                                    .child("Hidden paths: ~/.ssh, ~/.aws, ~/.azure, ~/.kube, ~/.gnupg, ~/.npmrc, ~/.pypirc, ~/.netrc, ~/.git-credentials, ~/.config/gh, ~/.config/gcloud, shell profiles & history, Keychains, browser data, and other agents' sessions."),
                            ),
                    )
                    // 3. Guard self-protection & static scanner
                    .child(
                        v_flex()
                            .p_2p5()
                            .gap_1()
                            .rounded(px(6.0))
                            .bg(p.bg)
                            .border_1()
                            .border_color(p.line)
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .child("Guard self-protection & static scanner"),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(p.muted)
                                    .child("Blocks attempts to kill Agent Superviser, read its keys/journal/process env, redirect harness base URLs or edit harness configs, invoke undeclared tools, contact unmentioned external hosts, exfiltrate credentials/webhooks, bypass network isolation, or delegate to claude/codex."),
                            ),
                    ),
            )
    }
}
