//! Settings → Projects tab and inline project sandbox editor.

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
                "A project is a main folder, optional related folders, and the isolation, network, and tool rules enforced by both the sandbox and the guard.",
            ))
            .child(
                h_flex().gap_2().child(
                    Button::new("new-project")
                        .primary()
                        .label("New project…")
                        .on_click(|_, _, cx| {
                            choose_project_folder("Choose your project's main folder", false, cx);
                        }),
                ),
            )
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
                let is_editing = self
                    .editing_project
                    .as_ref()
                    .is_some_and(|ed| ed.project.id == proj.id);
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

                v_flex()
                    .p_3()
                    .gap_2()
                    .rounded(px(10.0))
                    .bg(p.panel)
                    .border_1()
                    .border_color(p.line)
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
                                            }),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .gap_2()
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
                                            .label(if is_editing { "Close" } else { "Edit" })
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                if is_editing {
                                                    this.editing_project = None;
                                                    cx.notify();
                                                } else {
                                                    this.start_editing_project(
                                                        proj_clone.clone(),
                                                        window,
                                                        cx,
                                                    );
                                                }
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
                    .when(is_editing, |card| {
                        if let Some(editor) = &self.editing_project {
                            card.child(self.render_project_editor(editor, cx))
                        } else {
                            card
                        }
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
    }

    fn render_project_editor(
        &self,
        editor: &ProjectEditor,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let is_dark = cx.theme().mode == ThemeMode::Dark;
        let p = palette(is_dark);
        let proj = &editor.project;
        let choices = &editor.isolation_choices;
        let mcp_servers = &editor.mcp_servers;

        v_flex()
            .mt_2()
            .p_3()
            .gap_3()
            .rounded(px(8.0))
            .bg(p.bg)
            .border_1()
            .border_color(p.accent)
            // Name
            .child(
                v_flex()
                    .gap_1()
                    .child(div().text_xs().text_color(p.muted).child("Project name"))
                    .child(Input::new(&editor.name_input)),
            )
            // Isolation
            .child(
                v_flex()
                    .gap_1()
                    .child(div().text_xs().text_color(p.muted).child("Isolation"))
                    .child(
                        h_flex()
                            .flex_wrap()
                            .gap_2()
                            .children(choices.iter().enumerate().map(|(i, choice)| {
                                let selected = proj.isolation == choice.isolation;
                                let iso = choice.isolation;
                                let unavailable = choice.unavailable.clone();
                                let setup_note = choice.setup.clone();
                                v_flex().gap_1().child(
                                    h_flex().gap_1().items_center().child(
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
                    ),
            )
            // Related folders
            .child(
                v_flex()
                    .gap_1()
                    .child(
                        h_flex()
                            .justify_between()
                            .items_center()
                            .child(div().text_xs().text_color(p.muted).child("Related folders"))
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
                    .children(proj.related().iter().enumerate().map(|(i, folder)| {
                        let folder_idx = i + 1;
                        let writable = folder.writable;
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(
                                div()
                                    .flex_1()
                                    .text_xs()
                                    .truncate()
                                    .child(folder.path.display().to_string()),
                            )
                            .child(
                                Button::new(("rel-rw", i))
                                    .small()
                                    .label(if writable { "Writable" } else { "Read-only" })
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
            // Network & Allowed hosts
            .child(
                v_flex()
                    .gap_2()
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
                        v_flex()
                            .gap_1()
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(p.muted)
                                    .child("Allowed websites (guard won't block these even if unmentioned)"),
                            )
                            .child(Input::new(&editor.hosts_input)),
                    ),
            )
            // Agent tools
            .child(
                v_flex()
                    .gap_1()
                    .child(div().text_xs().text_color(p.muted).child("Agent tools"))
                    .children(TOOL_GROUPS.iter().enumerate().map(|(i, group)| {
                        let key = group.key;
                        let allowed = proj.allows(key);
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
                            }))
                    })),
            )
            // Approvals
            .child(
                v_flex()
                    .gap_1()
                    .child(
                        div()
                            .text_xs()
                            .text_color(p.muted)
                            .child("Ask before acting (built-in agent)"),
                    )
                    .child(h_flex().gap_2().children(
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
            // Blocked programs
            .child(
                v_flex()
                    .gap_1()
                    .child(
                        div()
                            .text_xs()
                            .text_color(p.muted)
                            .child("Blocked programs (comma-separated)"),
                    )
                    .child(Input::new(&editor.programs_input))
                    .child(
                        h_flex()
                            .flex_wrap()
                            .gap_1()
                            .children(SUGGESTED_PROGRAMS.iter().enumerate().map(|(i, prog)| {
                                let prog_str = *prog;
                                Button::new(("sug-prog", i))
                                    .ghost()
                                    .small()
                                    .label(format!("+{prog_str}"))
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        if let Some(ed) = &mut this.editing_project {
                                            let cur = ed.programs_input.read(cx).value().to_string();
                                            let mut list = split_tokens(&cur);
                                            if !list.iter().any(|x| x == prog_str) {
                                                list.push(prog_str.to_string());
                                                let joined = list.join(", ");
                                                ed.programs_input.update(cx, |s, cx| {
                                                    s.set_value(joined, window, cx);
                                                });
                                            }
                                        }
                                    }))
                            })),
                    ),
            )
            // MCP servers off
            .when(!mcp_servers.is_empty(), |col| {
                col.child(
                    v_flex()
                        .gap_1()
                        .child(
                            div()
                                .text_xs()
                                .text_color(p.muted)
                                .child("OpenCode MCP servers (uncheck to disable for this project)"),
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
            })
            // Save / Cancel
            .child(
                h_flex()
                    .gap_2()
                    .justify_end()
                    .child(
                        Button::new("cancel-edit-proj")
                            .small()
                            .label("Cancel")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.editing_project = None;
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("save-edit-proj")
                            .primary()
                            .small()
                            .label("Save changes")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.save_editing_project(cx);
                            })),
                    ),
            )
    }
}
