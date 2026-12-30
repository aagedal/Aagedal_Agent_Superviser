//! Settings → Projects split master-detail view ("All Projects" bulk settings, New Project, and
//! inline per-project editor for Folders, Capabilities, and Safety).

use super::*;
use crate::chat::{project_badge_colors, project_monogram};

impl SettingsWindow {
    pub(super) fn render_projects_tab(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let is_dark = cx.theme().mode == ThemeMode::Dark;
        let p = palette(is_dark);
        let projects = self.backend.app.settings.lock_or_recover().projects.clone();

        let effective_sel = match &self.projects_selection {
            ProjectsSelection::Project(id) if projects.iter().any(|pr| pr.id == *id) => {
                ProjectsSelection::Project(id.clone())
            }
            ProjectsSelection::NewProject => ProjectsSelection::NewProject,
            _ => ProjectsSelection::AllProjects,
        };

        let is_all_selected = matches!(effective_sel, ProjectsSelection::AllProjects);
        let is_new_selected = matches!(effective_sel, ProjectsSelection::NewProject);

        let left_rail = v_flex()
            .w(px(236.0))
            .flex_shrink_0()
            .h_full()
            .min_h_0()
            .bg(p.bg)
            .p_3()
            .gap_2()
            // Top action: + New project
            .child(
                Button::new("projects-sidebar-new")
                    .small()
                    .when(is_new_selected, |b| b.primary())
                    .when(!is_new_selected, |b| b.ghost())
                    .icon(IconName::Plus)
                    .label("New project")
                    .on_click(cx.listener(|this, _, window, cx| {
                        if matches!(this.projects_selection, ProjectsSelection::NewProject) {
                            this.new_project_name_input
                                .update(cx, |s, cx| s.focus(window, cx));
                            return;
                        }
                        if !this.confirm_discard_project_navigation(cx) {
                            return;
                        }
                        this.projects_selection = ProjectsSelection::NewProject;
                        this.editing_project = None;
                        this.confirm_delete_project = None;
                        this.confirm_update_all_projects = false;
                        this.projects_detail_scroll
                            .set_offset(gpui_kit::point(px(0.0), px(0.0)));
                        this.new_project_name_input
                            .update(cx, |s, cx| s.focus(window, cx));
                        cx.notify();
                    })),
            )
            // Pinned "All Projects" entry
            .child(
                h_flex()
                    .id("projects-rail-all")
                    .w_full()
                    .px_2p5()
                    .py_2()
                    .gap_2()
                    .items_center()
                    .rounded(crate::design::radius::MD)
                    .cursor_pointer()
                    .bg(if is_all_selected {
                        p.selected
                    } else {
                        hsla(0.0, 0.0, 0.0, 0.0)
                    })
                    .hover(|s| s.bg(if is_all_selected { p.selected } else { p.hover }))
                    .on_click(cx.listener(|this, _, _, cx| {
                        if matches!(this.projects_selection, ProjectsSelection::AllProjects) {
                            return;
                        }
                        if !this.confirm_discard_project_navigation(cx) {
                            return;
                        }
                        this.projects_selection = ProjectsSelection::AllProjects;
                        this.editing_project = None;
                        this.confirm_delete_project = None;
                        this.confirm_update_all_projects = false;
                        this.projects_detail_scroll
                            .set_offset(gpui_kit::point(px(0.0), px(0.0)));
                        cx.notify();
                    }))
                    .child(
                        div()
                            .w(px(22.0))
                            .h(px(22.0))
                            .flex_shrink_0()
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(crate::design::radius::SM)
                            .bg(p.panel)
                            .border_1()
                            .border_color(p.line)
                            .child(
                                Icon::new(IconName::Layers)
                                    .size(px(12.0))
                                    .text_color(if is_all_selected { p.text } else { p.muted }),
                            ),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_size(px(13.0))
                            .font_weight(if is_all_selected {
                                gpui_kit::FontWeight::SEMIBOLD
                            } else {
                                gpui_kit::FontWeight::MEDIUM
                            })
                            .text_color(p.text)
                            .truncate()
                            .child("All Projects"),
                    )
                    .child(
                        div()
                            .px_1p5()
                            .py(px(1.0))
                            .rounded_full()
                            .bg(p.panel)
                            .border_1()
                            .border_color(p.line)
                            .text_size(px(10.5))
                            .text_color(p.muted)
                            .child(projects.len().to_string()),
                    ),
            )
            .when(!projects.is_empty(), |rail| {
                rail.child(div().w_full().h(px(1.0)).bg(p.line.opacity(0.75)))
            })
            // Scrollable project list
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .overflow_hidden()
                    .child(
                        div()
                            .id("projects-list-scroll")
                            .track_scroll(&self.projects_list_scroll)
                            .absolute()
                            .inset_0()
                            .overflow_y_scroll()
                            .child(
                                v_flex()
                                    .w_full()
                                    .gap_0p5()
                                    .pb_2()
                                    .when(projects.is_empty(), |list| {
                                        list.child(
                                            div()
                                                .px_2p5()
                                                .py_3()
                                                .text_xs()
                                                .text_color(p.muted)
                                                .child("No projects yet."),
                                        )
                                    })
                                    .children(projects.iter().enumerate().map(|(i, proj)| {
                                        let is_sel = matches!(
                                            &effective_sel,
                                            ProjectsSelection::Project(id) if id == &proj.id
                                        );
                                        let (badge_bg, badge_fg) =
                                            project_badge_colors(&proj.id, is_dark);
                                        let mono = project_monogram(&proj.name);
                                        let folder_hint = proj
                                            .main()
                                            .file_name()
                                            .and_then(|s| s.to_str())
                                            .map(str::to_string)
                                            .unwrap_or_else(|| proj.main().display().to_string());
                                        let core_warn =
                                            superviser_core::project::core_folder_warning(
                                                proj.main(),
                                            );
                                        let proj_clone = proj.clone();
                                        let pid = proj.id.clone();

                                        h_flex()
                                            .id(("projects-rail-item", i))
                                            .w_full()
                                            .px_2p5()
                                            .py_2()
                                            .gap_2()
                                            .items_center()
                                            .rounded(crate::design::radius::MD)
                                            .cursor_pointer()
                                            .bg(if is_sel {
                                                p.selected
                                            } else {
                                                hsla(0.0, 0.0, 0.0, 0.0)
                                            })
                                            .hover(|s| {
                                                s.bg(if is_sel { p.selected } else { p.hover })
                                            })
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                if matches!(
                                                    &this.projects_selection,
                                                    ProjectsSelection::Project(cur) if cur == &pid
                                                ) && this.editing_project.as_ref().is_some_and(|ed| ed.project.id == pid)
                                                {
                                                    return;
                                                }
                                                if !this.confirm_discard_project_navigation(cx) {
                                                    return;
                                                }
                                                this.projects_selection =
                                                    ProjectsSelection::Project(pid.clone());
                                                this.confirm_delete_project = None;
                                                this.confirm_update_all_projects = false;
                                                this.start_editing_project(
                                                    proj_clone.clone(),
                                                    ProjectEditorTab::Folders,
                                                    window,
                                                    cx,
                                                );
                                            }))
                                            .child(
                                                div()
                                                    .w(px(22.0))
                                                    .h(px(22.0))
                                                    .flex_shrink_0()
                                                    .flex()
                                                    .items_center()
                                                    .justify_center()
                                                    .rounded(crate::design::radius::SM)
                                                    .bg(badge_bg)
                                                    .text_size(px(10.0))
                                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                    .text_color(badge_fg)
                                                    .child(mono),
                                            )
                                            .child(
                                                v_flex()
                                                    .flex_1()
                                                    .min_w_0()
                                                    .gap(px(1.0))
                                                    .child(
                                                        div()
                                                            .text_size(px(13.0))
                                                            .font_weight(if is_sel {
                                                                gpui_kit::FontWeight::SEMIBOLD
                                                            } else {
                                                                gpui_kit::FontWeight::MEDIUM
                                                            })
                                                            .text_color(p.text)
                                                            .truncate()
                                                            .child(proj.name.clone()),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_size(px(11.0))
                                                            .text_color(p.muted)
                                                            .truncate()
                                                            .child(folder_hint),
                                                    ),
                                            )
                                            .when_some(core_warn, |row, warn| {
                                                row.child(
                                                    div()
                                                        .id(("projects-rail-warn", i))
                                                        .flex()
                                                        .items_center()
                                                        .justify_center()
                                                        .p_0p5()
                                                        .rounded(px(4.0))
                                                        .flex_shrink_0()
                                                        .tooltip(move |w, cx| {
                                                            gpui_kit::component::tooltip::Tooltip::new(
                                                                warn.clone(),
                                                            )
                                                            .build(w, cx)
                                                        })
                                                        .child(
                                                            Icon::new(IconName::TriangleAlert)
                                                                .size(px(12.5))
                                                                .text_color(p.warn),
                                                        ),
                                                )
                                            })
                                    })),
                            ),
                    )
                    .vertical_scrollbar(&self.projects_list_scroll),
            );

        let right_detail = div()
            .flex_1()
            .h_full()
            .min_w_0()
            .min_h_0()
            .bg(p.panel)
            .shadow(crate::design::shadow::plane(is_dark))
            .overflow_hidden()
            .child(match &effective_sel {
                ProjectsSelection::AllProjects => self
                    .render_all_projects_panel(&projects, p, cx)
                    .into_any_element(),
                ProjectsSelection::NewProject => self
                    .render_new_project_panel(p, cx)
                    .into_any_element(),
                ProjectsSelection::Project(_) => {
                    if let Some(editor) = self.editing_project.as_ref() {
                        self.render_inline_project_editor(editor, is_dark, p, cx)
                            .into_any_element()
                    } else {
                        self.render_all_projects_panel(&projects, p, cx)
                            .into_any_element()
                    }
                }
            });

        h_flex()
            .size_full()
            .min_h_0()
            .bg(p.bg)
            .child(left_rail)
            .child(right_detail)
    }

    fn render_all_projects_panel(
        &self,
        projects: &[Project],
        p: crate::theme::Palette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let count = projects.len();
        let draft = self.all_projects_draft;
        let saved_defaults = self.backend.app.project_defaults();
        let defaults_dirty = draft != saved_defaults;
        let all_match_draft = count > 0 && projects.iter().all(|pr| draft.matches(pr));
        let vm_unavailable = self.linux_vm_unavailable.as_deref();

        let iso_summary = if count == 0 {
            None
        } else if projects
            .iter()
            .all(|pr| pr.isolation == Isolation::MacosSandbox)
        {
            Some("Existing: All macOS sandbox")
        } else if projects.iter().all(|pr| pr.isolation == Isolation::LinuxVm) {
            Some("Existing: All Linux VM")
        } else {
            Some("Existing: Mixed")
        };

        let net_summary = if count == 0 {
            None
        } else if projects.iter().all(|pr| pr.network == Network::LocalOnly) {
            Some("Existing: All offline")
        } else if projects.iter().all(|pr| pr.network == Network::Internet) {
            Some("Existing: All internet")
        } else {
            Some("Existing: Mixed")
        };

        let app_summary = if count == 0 {
            None
        } else if projects.iter().all(|pr| pr.approvals == Approvals::Commands) {
            Some("Existing: All before commands")
        } else if projects
            .iter()
            .all(|pr| pr.approvals == Approvals::Everything)
        {
            Some("Existing: All commands & edits")
        } else if projects.iter().all(|pr| pr.approvals == Approvals::Never) {
            Some("Existing: All auto (guarded)")
        } else {
            Some("Existing: Mixed")
        };

        let judge_summary = if count == 0 {
            None
        } else if projects.iter().all(|pr| pr.judge == ProjectJudge::Default) {
            Some("Existing: All follow global")
        } else if projects.iter().all(|pr| pr.judge == ProjectJudge::On) {
            Some("Existing: All always on")
        } else if projects.iter().all(|pr| pr.judge == ProjectJudge::Off) {
            Some("Existing: All off")
        } else {
            Some("Existing: Mixed")
        };

        let dirs_summary = if count == 0 {
            None
        } else if projects.iter().all(|pr| pr.allow_common_dirs) {
            Some("Existing: All standard tool dirs")
        } else if projects.iter().all(|pr| !pr.allow_common_dirs) {
            Some("Existing: All strict project-only")
        } else {
            Some("Existing: Mixed")
        };

        let installed_editors = files::editors();
        let configured_editor = self.backend.app.default_editor();
        let resolved_editor = files::resolve_default_editor(configured_editor.as_deref());

        let saved_prompt = self.backend.app.custom_system_prompt();
        let draft_prompt = self.global_prompt_input.read(cx).value().trim().to_string();
        let prompt_dirty = draft_prompt != saved_prompt;
        let prompt_has_text = !draft_prompt.is_empty();

        let footer_hint = if defaults_dirty {
            "Save as default for future projects, or update all existing projects."
        } else if count > 0 && !all_match_draft {
            "Saved as default for new projects · Existing projects differ."
        } else {
            "Matches saved defaults for new projects."
        };
        let update_all_label = if count == 0 {
            "Update All".to_string()
        } else {
            format!("Update All ({count})")
        };

        div()
            .relative()
            .size_full()
            .overflow_hidden()
            .child(
                div()
                    .id("projects-all-detail-scroll")
                    .track_scroll(&self.projects_detail_scroll)
                    .absolute()
                    .inset_0()
                    .overflow_y_scroll()
                    .child(
                        v_flex()
                            .w_full()
                            .max_w(px(740.0))
                            .mx_auto()
                            .px_6()
                            .py_5()
                            .gap_5()
                            // Header
                            .child(
                                v_flex()
                                    .gap_1()
                                    .child(
                                        h_flex()
                                            .items_center()
                                            .gap_2()
                                            .child(
                                                div()
                                                    .text_lg()
                                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                    .text_color(p.text)
                                                    .child("All Projects"),
                                            )
                                            .when(count > 0, |row| {
                                                row.child(Tag::secondary().small().child(format!(
                                                    "{count} project{}",
                                                    if count == 1 { "" } else { "s" }
                                                )))
                                            }),
                                    )
                                    .child(
                                        div().text_sm().text_color(p.muted).child(
                                            "Configure defaults for new projects, or push settings to all existing projects at once.",
                                        ),
                                    ),
                            )
                            // Defaults & Bulk controls card
                            .child(
                                v_flex()
                                    .rounded(crate::design::radius::LG)
                                    .bg(p.surface_subtle)
                                    .border_1()
                                    .border_color(p.line)
                                    .overflow_hidden()
                                    // Row: Isolation
                                    .child(bulk_setting_row(
                                        "Isolation backend",
                                        "Sandbox or Linux VM isolation used when running commands.",
                                        iso_summary,
                                        p,
                                        h_flex()
                                            .gap_1()
                                            .child(
                                                Button::new("bulk-iso-macos")
                                                    .small()
                                                    .when(
                                                        draft.isolation == Isolation::MacosSandbox,
                                                        |b| b.primary(),
                                                    )
                                                    .when(
                                                        draft.isolation != Isolation::MacosSandbox,
                                                        |b| b.ghost(),
                                                    )
                                                    .label("macOS sandbox")
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.all_projects_draft.isolation =
                                                            Isolation::MacosSandbox;
                                                        cx.notify();
                                                    })),
                                            )
                                            .child(
                                                Button::new("bulk-iso-vm")
                                                    .small()
                                                    .disabled(vm_unavailable.is_some())
                                                    .when_some(vm_unavailable, |b, why| {
                                                        b.tooltip(format!(
                                                            "Linux VM unavailable: {why}"
                                                        ))
                                                    })
                                                    .when(
                                                        draft.isolation == Isolation::LinuxVm,
                                                        |b| b.primary(),
                                                    )
                                                    .when(
                                                        draft.isolation != Isolation::LinuxVm,
                                                        |b| b.ghost(),
                                                    )
                                                    .label("Linux VM")
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.all_projects_draft.isolation =
                                                            Isolation::LinuxVm;
                                                        cx.notify();
                                                    })),
                                            ),
                                    ))
                                    .child(div().w_full().h(px(1.0)).bg(p.line.opacity(0.75)))
                                    // Row: Network
                                    .child(bulk_setting_row(
                                        "Network access",
                                        "Allow or block outbound internet inside project sandboxes.",
                                        net_summary,
                                        p,
                                        h_flex()
                                            .gap_1()
                                            .child(
                                                Button::new("bulk-net-offline")
                                                    .small()
                                                    .when(
                                                        draft.network == Network::LocalOnly,
                                                        |b| b.primary(),
                                                    )
                                                    .when(
                                                        draft.network != Network::LocalOnly,
                                                        |b| b.ghost(),
                                                    )
                                                    .label("Offline")
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.all_projects_draft.network =
                                                            Network::LocalOnly;
                                                        cx.notify();
                                                    })),
                                            )
                                            .child(
                                                Button::new("bulk-net-internet")
                                                    .small()
                                                    .when(
                                                        draft.network == Network::Internet,
                                                        |b| b.primary(),
                                                    )
                                                    .when(
                                                        draft.network != Network::Internet,
                                                        |b| b.ghost(),
                                                    )
                                                    .label("Internet")
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.all_projects_draft.network =
                                                            Network::Internet;
                                                        cx.notify();
                                                    })),
                                            ),
                                    ))
                                    .child(div().w_full().h(px(1.0)).bg(p.line.opacity(0.75)))
                                    // Row: Approvals
                                    .child(bulk_setting_row(
                                        "Approvals",
                                        "Controls when the agent pauses for your confirmation.",
                                        app_summary,
                                        p,
                                        h_flex()
                                            .flex_wrap()
                                            .gap_1()
                                            .child(
                                                Button::new("bulk-app-cmd")
                                                    .small()
                                                    .when(
                                                        draft.approvals == Approvals::Commands,
                                                        |b| b.primary(),
                                                    )
                                                    .when(
                                                        draft.approvals != Approvals::Commands,
                                                        |b| b.ghost(),
                                                    )
                                                    .label("Ask commands")
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.all_projects_draft.approvals =
                                                            Approvals::Commands;
                                                        cx.notify();
                                                    })),
                                            )
                                            .child(
                                                Button::new("bulk-app-both")
                                                    .small()
                                                    .when(
                                                        draft.approvals == Approvals::Everything,
                                                        |b| b.primary(),
                                                    )
                                                    .when(
                                                        draft.approvals != Approvals::Everything,
                                                        |b| b.ghost(),
                                                    )
                                                    .label("Ask all")
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.all_projects_draft.approvals =
                                                            Approvals::Everything;
                                                        cx.notify();
                                                    })),
                                            )
                                            .child(
                                                Button::new("bulk-app-auto")
                                                    .small()
                                                    .when(
                                                        draft.approvals == Approvals::Never,
                                                        |b| b.primary(),
                                                    )
                                                    .when(
                                                        draft.approvals != Approvals::Never,
                                                        |b| b.ghost(),
                                                    )
                                                    .label("Auto (guarded)")
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.all_projects_draft.approvals =
                                                            Approvals::Never;
                                                        cx.notify();
                                                    })),
                                            ),
                                    ))
                                    .child(div().w_full().h(px(1.0)).bg(p.line.opacity(0.75)))
                                    // Row: Safety judge
                                    .child(bulk_setting_row(
                                        "Safety judge",
                                        "Override the global safety judge setting per project.",
                                        judge_summary,
                                        p,
                                        h_flex()
                                            .flex_wrap()
                                            .gap_1()
                                            .child(
                                                Button::new("bulk-judge-default")
                                                    .small()
                                                    .when(
                                                        draft.judge == ProjectJudge::Default,
                                                        |b| b.primary(),
                                                    )
                                                    .when(
                                                        draft.judge != ProjectJudge::Default,
                                                        |b| b.ghost(),
                                                    )
                                                    .label("Follow global")
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.all_projects_draft.judge =
                                                            ProjectJudge::Default;
                                                        cx.notify();
                                                    })),
                                            )
                                            .child(
                                                Button::new("bulk-judge-on")
                                                    .small()
                                                    .when(
                                                        draft.judge == ProjectJudge::On,
                                                        |b| b.primary(),
                                                    )
                                                    .when(
                                                        draft.judge != ProjectJudge::On,
                                                        |b| b.ghost(),
                                                    )
                                                    .label("Always on")
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.all_projects_draft.judge =
                                                            ProjectJudge::On;
                                                        cx.notify();
                                                    })),
                                            )
                                            .child(
                                                Button::new("bulk-judge-off")
                                                    .small()
                                                    .when(
                                                        draft.judge == ProjectJudge::Off,
                                                        |b| b.primary(),
                                                    )
                                                    .when(
                                                        draft.judge != ProjectJudge::Off,
                                                        |b| b.ghost(),
                                                    )
                                                    .label("Off")
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.all_projects_draft.judge =
                                                            ProjectJudge::Off;
                                                        cx.notify();
                                                    })),
                                            ),
                                    ))
                                    .child(div().w_full().h(px(1.0)).bg(p.line.opacity(0.75)))
                                    // Row: macOS sandbox common dirs
                                    .child(bulk_setting_row(
                                        "macOS sandbox folders",
                                        "Allow read-only access to standard developer tool directories (~/.cargo, Homebrew, etc.).",
                                        dirs_summary,
                                        p,
                                        h_flex()
                                            .flex_wrap()
                                            .gap_1()
                                            .child(
                                                Button::new("bulk-dirs-std")
                                                    .small()
                                                    .when(draft.allow_common_dirs, |b| b.primary())
                                                    .when(!draft.allow_common_dirs, |b| b.ghost())
                                                    .label("Standard tool dirs")
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.all_projects_draft.allow_common_dirs =
                                                            true;
                                                        cx.notify();
                                                    })),
                                            )
                                            .child(
                                                Button::new("bulk-dirs-strict")
                                                    .small()
                                                    .when(!draft.allow_common_dirs, |b| b.primary())
                                                    .when(draft.allow_common_dirs, |b| b.ghost())
                                                    .label("Strict project-only")
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.all_projects_draft.allow_common_dirs =
                                                            false;
                                                        cx.notify();
                                                    })),
                                            ),
                                    ))
                                    // Action footer: Set as Default | Update All
                                    .child(
                                        h_flex()
                                            .w_full()
                                            .px_3p5()
                                            .py_3()
                                            .gap_3()
                                            .items_center()
                                            .justify_between()
                                            .flex_wrap()
                                            .bg(p.bg.opacity(0.6))
                                            .border_t_1()
                                            .border_color(p.line)
                                            .child(
                                                div()
                                                    .flex_1()
                                                    .min_w(px(180.0))
                                                    .text_xs()
                                                    .text_color(p.muted)
                                                    .child(footer_hint),
                                            )
                                            .child(
                                                h_flex()
                                                    .flex_shrink_0()
                                                    .gap_1p5()
                                                    .items_center()
                                                    .when(defaults_dirty, |row| {
                                                        row.child(
                                                            Button::new("all-projects-reset")
                                                                .ghost()
                                                                .small()
                                                                .label("Reset")
                                                                .on_click(cx.listener(
                                                                    move |this, _, _, cx| {
                                                                        this.all_projects_draft =
                                                                            saved_defaults;
                                                                        this.confirm_update_all_projects =
                                                                            false;
                                                                        cx.notify();
                                                                    },
                                                                )),
                                                        )
                                                    })
                                                    .child(
                                                        Button::new("all-projects-set-default")
                                                            .small()
                                                            .when(defaults_dirty, |b| b.primary())
                                                            .disabled(!defaults_dirty)
                                                            .label("Set as Default")
                                                            .tooltip(
                                                                "Save these settings as the default for newly created projects without changing existing projects",
                                                            )
                                                            .on_click(cx.listener(
                                                                |this, _, _, cx| {
                                                                    this.save_all_projects_defaults(
                                                                        cx,
                                                                    );
                                                                },
                                                            )),
                                                    )
                                                    .when(
                                                        !self.confirm_update_all_projects
                                                            || count == 0,
                                                        |row| {
                                                            row.child(
                                                                Button::new(
                                                                    "all-projects-update-all",
                                                                )
                                                                .small()
                                                                .disabled(count == 0)
                                                                .label(update_all_label)
                                                                .tooltip(
                                                                    "Apply these settings to all existing projects",
                                                                )
                                                                .on_click(cx.listener(
                                                                    |this, _, _, cx| {
                                                                        this.confirm_update_all_projects =
                                                                            true;
                                                                        cx.notify();
                                                                    },
                                                                )),
                                                            )
                                                        },
                                                    ),
                                            ),
                                    )
                                    .when(self.confirm_update_all_projects && count > 0, |card| {
                                        card.child(
                                            h_flex()
                                                .w_full()
                                                .px_3p5()
                                                .py_2p5()
                                                .gap_2()
                                                .items_center()
                                                .justify_between()
                                                .flex_wrap()
                                                .bg(p.warn.opacity(0.10))
                                                .border_t_1()
                                                .border_color(p.warn.opacity(0.4))
                                                .child(
                                                    div()
                                                        .flex_1()
                                                        .min_w(px(180.0))
                                                        .text_xs()
                                                        .text_color(p.text)
                                                        .child(format!(
                                                            "Overwrite isolation, network, approvals, safety judge, and sandbox folder settings on all {count} existing project{}?",
                                                            if count == 1 { "" } else { "s" }
                                                        )),
                                                )
                                                .child(
                                                    h_flex()
                                                        .flex_shrink_0()
                                                        .gap_1p5()
                                                        .items_center()
                                                        .child(
                                                            Button::new(
                                                                "all-projects-update-confirm",
                                                            )
                                                            .danger()
                                                            .small()
                                                            .disabled(self.applying_project_defaults)
                                                            .label(if self.applying_project_defaults {
                                                                "Updating…".to_string()
                                                            } else {
                                                                format!("Update all {count}")
                                                            })
                                                            .on_click(cx.listener(
                                                                |this, _, window, cx| {
                                                                    this.apply_all_projects_defaults(
                                                                        window, cx,
                                                                    );
                                                                },
                                                            )),
                                                        )
                                                        .child(
                                                            Button::new(
                                                                "all-projects-update-cancel",
                                                            )
                                                            .ghost()
                                                            .small()
                                                            .label("Cancel")
                                                            .on_click(cx.listener(
                                                                |this, _, _, cx| {
                                                                    this.confirm_update_all_projects =
                                                                        false;
                                                                    cx.notify();
                                                                },
                                                            )),
                                                        ),
                                                ),
                                        )
                                    }),
                            )
                            // Default code editor
                            .child(
                                v_flex()
                                    .p_4()
                                    .gap_2()
                                    .rounded(crate::design::radius::LG)
                                    .bg(p.surface_subtle)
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
                                                let btn = if configured_editor.is_none() { btn.primary() } else { btn.ghost() };
                                                btn.on_click(cx.listener(|this, _, _, cx| {
                                                    if let Err(e) = this.backend.app.set_default_editor(None) {
                                                        this.set_notice(format!("{e:#}"), true, cx);
                                                    } else {
                                                        cx.notify();
                                                    }
                                                }))
                                            })
                                            .children(installed_editors.iter().enumerate().map(|(i, &ed)| {
                                                let is_sel = configured_editor.as_deref() == Some(ed);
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
                                    .when(resolved_editor.is_none(), |card| {
                                        card.child(
                                            div()
                                                .text_xs()
                                                .text_color(p.muted)
                                                .child("No supported code editors detected in /Applications."),
                                        )
                                    }),
                            )
                            // Global run commands
                            .child({
                                let global_scripts = self.backend.app.global_scripts();
                                let selected_kind = self.global_script_kind;
                                let can_add_global_script = !self
                                    .global_script_cmd_input
                                    .read(cx)
                                    .value()
                                    .trim()
                                    .is_empty();
                                v_flex()
                                    .p_4()
                                    .gap_2p5()
                                    .rounded(crate::design::radius::LG)
                                    .bg(p.surface_subtle)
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
                                                    .child("Global run commands"),
                                            )
                                            .when(!global_scripts.is_empty(), |row| {
                                                row.child(Tag::secondary().small().child(format!(
                                                    "{}",
                                                    global_scripts.len()
                                                )))
                                            }),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(p.muted)
                                            .child("Shell commands shown in the ▶ Run menu in Chat across every project. Each command runs in the active project's folder inside the integrated Terminal."),
                                    )
                                    .when(!global_scripts.is_empty(), |card| {
                                        card.child(
                                            v_flex()
                                                .gap_1()
                                                .children(global_scripts.into_iter().enumerate().map(|(si, script)| {
                                                    let kind_lbl = script.kind.label();
                                                    h_flex()
                                                        .px_2p5()
                                                        .py_1p5()
                                                        .gap_2()
                                                        .items_center()
                                                        .justify_between()
                                                        .rounded(crate::design::radius::MD)
                                                        .bg(p.bg)
                                                        .border_1()
                                                        .border_color(p.line.opacity(0.7))
                                                        .child(
                                                            h_flex()
                                                                .flex_1()
                                                                .min_w_0()
                                                                .gap_2()
                                                                .items_center()
                                                                .child(
                                                                    Button::new(("global-script-kind", si))
                                                                        .ghost()
                                                                        .xsmall()
                                                                        .label(kind_lbl)
                                                                        .tooltip("Click to change category")
                                                                        .on_click(cx.listener(move |this, _, _, cx| {
                                                                            this.cycle_global_script_kind(si, cx);
                                                                        })),
                                                                )
                                                                .child(
                                                                    v_flex()
                                                                        .flex_1()
                                                                        .min_w_0()
                                                                        .child(
                                                                            div()
                                                                                .text_xs()
                                                                                .font_weight(gpui_kit::FontWeight::MEDIUM)
                                                                                .text_color(p.text)
                                                                                .truncate()
                                                                                .child(script.name),
                                                                        )
                                                                        .child(
                                                                            div()
                                                                                .font_family(crate::design::font::MONO)
                                                                                .text_size(px(11.0))
                                                                                .text_color(p.muted)
                                                                                .truncate()
                                                                                .child(script.command),
                                                                        ),
                                                                ),
                                                        )
                                                        .child(
                                                            Button::new(("global-script-rm", si))
                                                                .ghost()
                                                                .xsmall()
                                                                .icon(IconName::Trash)
                                                                .tooltip("Remove global run command")
                                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                                    this.remove_global_script(si, cx);
                                                                })),
                                                        )
                                                })),
                                        )
                                    })
                                    .child(
                                        h_flex()
                                            .flex_wrap()
                                            .gap_1()
                                            .items_center()
                                            .children(
                                                superviser_core::project::ProjectScriptKind::ALL
                                                    .iter()
                                                    .enumerate()
                                                    .map(|(ki, &kind)| {
                                                        let active = selected_kind == kind;
                                                        Button::new(("global-script-new-kind", ki))
                                                            .xsmall()
                                                            .when(active, |b| b.primary())
                                                            .when(!active, |b| b.ghost())
                                                            .label(kind.label())
                                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                                this.global_script_kind = kind;
                                                                cx.notify();
                                                            }))
                                                    }),
                                            ),
                                    )
                                    .child(
                                        h_flex()
                                            .w_full()
                                            .gap_2()
                                            .items_center()
                                            .child(
                                                div()
                                                    .w(px(170.0))
                                                    .flex_shrink_0()
                                                    .child(Input::new(&self.global_script_name_input).small()),
                                            )
                                            .child(
                                                div()
                                                    .flex_1()
                                                    .min_w_0()
                                                    .child(Input::new(&self.global_script_cmd_input).small()),
                                            )
                                            .child(
                                                Button::new("global-script-add")
                                                    .small()
                                                    .when(can_add_global_script, |b| b.primary())
                                                    .disabled(!can_add_global_script)
                                                    .label("Add")
                                                    .on_click(cx.listener(|this, _, window, cx| {
                                                        this.add_global_script(window, cx);
                                                    })),
                                            ),
                                    )
                            })
                            // Worktree storage & auto-cleanup
                            .child({
                                let cleanup_days = self.backend.app.worktree_auto_cleanup_days();
                                let skip_dirty = self.backend.app.worktree_cleanup_skip_dirty();
                                let summary = self.worktree_summary.clone();
                                let running = self.worktree_cleanup_running;
                                let cleanup_notice = self.worktree_cleanup_notice.clone();
                                let presets: &[(Option<u32>, &str)] = &[
                                    (None, "Off"),
                                    (Some(3), "3 days"),
                                    (Some(7), "7 days"),
                                    (Some(14), "14 days"),
                                    (Some(30), "30 days"),
                                ];
                                v_flex()
                                    .p_4()
                                    .gap_2p5()
                                    .rounded(crate::design::radius::LG)
                                    .bg(p.surface_subtle)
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
                                                    .child("Worktree auto-cleanup"),
                                            )
                                            .child(
                                                Button::new("worktree-cleanup-now")
                                                    .small()
                                                    .disabled(running)
                                                    .label(if running { "Cleaning…" } else { "Clean up now" })
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.run_worktree_cleanup_now(cx);
                                                    })),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(p.muted)
                                            .child("Automatically remove linked Git worktrees after a thread has been archived/settled for the selected period. Chat transcripts are always kept."),
                                    )
                                    .child(
                                        h_flex()
                                            .gap_1p5()
                                            .flex_wrap()
                                            .items_center()
                                            .children(presets.iter().enumerate().map(|(pi, &(val, label))| {
                                                let active = cleanup_days == val;
                                                Button::new(("wt-cleanup-days", pi))
                                                    .xsmall()
                                                    .when(active, |b| b.primary())
                                                    .when(!active, |b| b.ghost())
                                                    .label(label)
                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                        this.set_worktree_auto_cleanup_days(val, cx);
                                                    }))
                                            })),
                                    )
                                    .child(
                                        h_flex()
                                            .gap_2()
                                            .items_center()
                                            .child(
                                                Button::new("wt-cleanup-skip-dirty")
                                                    .xsmall()
                                                    .when(skip_dirty, |b| b.primary())
                                                    .when(!skip_dirty, |b| b.ghost())
                                                    .label(if skip_dirty {
                                                        "Skip uncommitted / unpushed worktrees: On"
                                                    } else {
                                                        "Skip uncommitted / unpushed worktrees: Off"
                                                    })
                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                        this.set_worktree_cleanup_skip_dirty(!skip_dirty, cx);
                                                    })),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(p.muted)
                                            .child(match summary {
                                                Some(ref s) => format!(
                                                    "{} worktree{} on disk ({}) · {} archived · {} eligible{}",
                                                    s.total_worktrees,
                                                    if s.total_worktrees == 1 { "" } else { "s" },
                                                    crate::format::format_bytes_compact(s.total_bytes),
                                                    s.archived_worktrees,
                                                    s.eligible_for_cleanup,
                                                    if s.orphaned_dirs > 0 {
                                                        format!(" · {} orphaned", s.orphaned_dirs)
                                                    } else {
                                                        String::new()
                                                    }
                                                ),
                                                None => "Calculating worktree disk usage…".to_string(),
                                            }),
                                    )
                                    .when_some(cleanup_notice, |card, msg| {
                                        card.child(
                                            div()
                                                .text_xs()
                                                .text_color(p.text)
                                                .child(msg),
                                        )
                                    })
                            })
                            // Import from T3 Code
                            .child({
                                let preview = self.t3_import_preview.clone();
                                let opts = self.t3_import_options;
                                let busy = self.t3_import_busy;
                                let imp_notice = self.t3_import_notice.clone();
                                let any_selected = opts.import_usage
                                    || opts.import_threads
                                    || opts.import_projects
                                    || opts.import_settings;
                                v_flex()
                                    .p_4()
                                    .gap_2p5()
                                    .rounded(crate::design::radius::LG)
                                    .bg(p.surface_subtle)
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
                                                    .child("Import from T3 Code"),
                                            )
                                            .child(
                                                h_flex()
                                                    .gap_1p5()
                                                    .child(
                                                        Button::new("t3-import-scan")
                                                            .small()
                                                            .ghost()
                                                            .disabled(busy)
                                                            .label(if busy && preview.is_none() {
                                                                "Scanning…"
                                                            } else {
                                                                "Scan ~/.t3"
                                                            })
                                                            .on_click(cx.listener(|this, _, _, cx| {
                                                                this.scan_t3_code_userdata(cx);
                                                            })),
                                                    )
                                                    .child(
                                                        Button::new("t3-import-run")
                                                            .small()
                                                            .when(any_selected && !busy, |b| b.primary())
                                                            .disabled(!any_selected || busy)
                                                            .label(if busy && preview.is_some() {
                                                                "Importing…"
                                                            } else {
                                                                "Import selected"
                                                            })
                                                            .on_click(cx.listener(|this, _, _, cx| {
                                                                this.run_t3_code_import(cx);
                                                            })),
                                                    ),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(p.muted)
                                            .child("Read-only, idempotent import from ~/.t3/userdata (token usage stats, chat threads, projects & scripts, and selected preferences). Safe to run while T3 Code is open."),
                                    )
                                    .child(
                                        h_flex()
                                            .gap_1p5()
                                            .flex_wrap()
                                            .child(
                                                Button::new("t3-opt-usage")
                                                    .xsmall()
                                                    .when(opts.import_usage, |b| b.primary())
                                                    .when(!opts.import_usage, |b| b.ghost())
                                                    .label("Token usage")
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.t3_import_options.import_usage =
                                                            !this.t3_import_options.import_usage;
                                                        cx.notify();
                                                    })),
                                            )
                                            .child(
                                                Button::new("t3-opt-threads")
                                                    .xsmall()
                                                    .when(opts.import_threads, |b| b.primary())
                                                    .when(!opts.import_threads, |b| b.ghost())
                                                    .label("Threads")
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.t3_import_options.import_threads =
                                                            !this.t3_import_options.import_threads;
                                                        cx.notify();
                                                    })),
                                            )
                                            .child(
                                                Button::new("t3-opt-projects")
                                                    .xsmall()
                                                    .when(opts.import_projects, |b| b.primary())
                                                    .when(!opts.import_projects, |b| b.ghost())
                                                    .label("Projects & scripts")
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.t3_import_options.import_projects =
                                                            !this.t3_import_options.import_projects;
                                                        cx.notify();
                                                    })),
                                            )
                                            .child(
                                                Button::new("t3-opt-settings")
                                                    .xsmall()
                                                    .when(opts.import_settings, |b| b.primary())
                                                    .when(!opts.import_settings, |b| b.ghost())
                                                    .label("Settings")
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.t3_import_options.import_settings =
                                                            !this.t3_import_options.import_settings;
                                                        cx.notify();
                                                    })),
                                            )
                                            .child(
                                                Button::new("t3-opt-archived")
                                                    .xsmall()
                                                    .when(opts.include_archived_threads, |b| b.primary())
                                                    .when(!opts.include_archived_threads, |b| b.ghost())
                                                    .label("Include archived")
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.t3_import_options.include_archived_threads =
                                                            !this.t3_import_options.include_archived_threads;
                                                        cx.notify();
                                                    })),
                                            ),
                                    )
                                    .when_some(preview, |card, prev| {
                                        let mut summary = format!(
                                            "Found {} project(s) ({} on disk) · {} thread(s) ({} msgs)",
                                            prev.projects_found,
                                            prev.existing_projects_on_disk,
                                            prev.threads_found,
                                            prev.messages_found,
                                        );
                                        if prev.usage_buckets_found > 0 {
                                            summary.push_str(&format!(
                                                " · {} tokens (${:.2}) across {} bucket(s)",
                                                crate::format::format_tokens_compact(prev.usage_total_tokens),
                                                prev.usage_total_cost_usd,
                                                prev.usage_buckets_found,
                                            ));
                                        }
                                        card.child(
                                            div()
                                                .text_xs()
                                                .text_color(p.text)
                                                .child(summary),
                                        )
                                    })
                                    .when_some(imp_notice, |card, (msg, is_err)| {
                                        card.child(
                                            div()
                                                .text_xs()
                                                .text_color(if is_err { p.bad } else { p.text })
                                                .child(msg),
                                        )
                                    })
                            })
                            // Global custom instructions
                            .child(
                                v_flex()
                                    .p_4()
                                    .gap_2()
                                    .rounded(crate::design::radius::LG)
                                    .bg(p.surface_subtle)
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
                                            .when(prompt_dirty, |row| {
                                                row.child(Tag::secondary().small().child("Unsaved"))
                                            }),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(p.muted)
                                            .child("Appended to the system prompt for all built-in chats across every project without replacing tool or safety rules. Use this for your style and workflow preferences (use /memory for repo-specific facts)."),
                                    )
                                    .child(crate::ui::textarea_with_wrapped_placeholder(
                                        "global-prompt-placeholder",
                                        &self.global_prompt_input,
                                        "Optional instructions appended to every built-in chat (e.g. \"Prefer concise answers\", \"Always explain trade-offs before refactoring\")…",
                                        p,
                                        cx,
                                    ))
                                    .child(
                                        h_flex()
                                            .justify_between()
                                            .items_center()
                                            .gap_2()
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(p.muted)
                                                    .child("You can also add project-specific instructions inside each project's Capabilities tab."),
                                            )
                                            .child(
                                                h_flex()
                                                    .gap_1p5()
                                                    .items_center()
                                                    .when(prompt_has_text, |row| {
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
                                                            .when(prompt_dirty, |b| b.primary())
                                                            .disabled(!prompt_dirty)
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
                                    ),
                            ),
                    ),
            )
            .vertical_scrollbar(&self.projects_detail_scroll)
    }

    fn render_new_project_panel(
        &self,
        p: crate::theme::Palette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let typed = self.new_project_name_input.read(cx).value().to_string();
        let kind = self.new_project_kind;
        let root_display = kind.default_root_display();
        let name_validation_err = if typed.trim().is_empty() {
            None
        } else {
            superviser_core::project::sanitize_project_folder_name(&typed)
                .err()
                .map(|e| format!("{e:#}"))
        };
        let preview_path = if typed.trim().is_empty() {
            format!(
                "{root_display}/{}",
                if kind == ProjectKind::Office {
                    "my-workspace"
                } else {
                    "my-project"
                }
            )
        } else {
            match superviser_core::project::sanitize_project_folder_name(&typed) {
                Ok(clean) => format!("{root_display}/{clean}"),
                Err(_) => format!("{root_display}/…"),
            }
        };
        let can_create = superviser_core::project::sanitize_project_folder_name(&typed).is_ok();

        div()
            .relative()
            .size_full()
            .overflow_hidden()
            .child(
                div()
                    .id("projects-new-detail-scroll")
                    .track_scroll(&self.projects_detail_scroll)
                    .absolute()
                    .inset_0()
                    .overflow_y_scroll()
                    .child(
                        v_flex()
                            .w_full()
                            .max_w(px(640.0))
                            .mx_auto()
                            .px_6()
                            .py_5()
                            .gap_4()
                            .child(
                                v_flex()
                                    .gap_1()
                                    .child(
                                        div()
                                            .text_lg()
                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                            .text_color(p.text)
                                            .child("New project"),
                                    )
                                    .child(
                                        div().text_sm().text_color(p.muted).child(
                                            "Choose Develop for code repositories in ~/Developer or Office for meetings, transcripts, and documents in ~/Documents.",
                                        ),
                                    ),
                            )
                            .child(
                                v_flex()
                                    .p_4()
                                    .gap_3()
                                    .rounded(crate::design::radius::LG)
                                    .bg(p.surface_subtle)
                                    .border_1()
                                    .border_color(p.line)
                                    .child(
                                        h_flex()
                                            .gap_2()
                                            .child(
                                                v_flex()
                                                    .id("settings-new-proj-kind-develop")
                                                    .flex_1()
                                                    .p_2p5()
                                                    .gap_0p5()
                                                    .cursor_pointer()
                                                    .rounded(crate::design::radius::MD)
                                                    .border_1()
                                                    .border_color(if kind == ProjectKind::Develop {
                                                        p.accent
                                                    } else {
                                                        p.line
                                                    })
                                                    .bg(if kind == ProjectKind::Develop {
                                                        p.accent.opacity(0.10)
                                                    } else {
                                                        p.bg
                                                    })
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.new_project_kind =
                                                            ProjectKind::Develop;
                                                        cx.notify();
                                                    }))
                                                    .child(
                                                        div()
                                                            .text_xs()
                                                            .font_weight(
                                                                gpui_kit::FontWeight::SEMIBOLD,
                                                            )
                                                            .text_color(p.text)
                                                            .child("Develop  ·  ~/Developer"),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_xs()
                                                            .text_color(p.muted)
                                                            .child("Code repos, Git diffs, Build mode"),
                                                    ),
                                            )
                                            .child(
                                                v_flex()
                                                    .id("settings-new-proj-kind-office")
                                                    .flex_1()
                                                    .p_2p5()
                                                    .gap_0p5()
                                                    .cursor_pointer()
                                                    .rounded(crate::design::radius::MD)
                                                    .border_1()
                                                    .border_color(if kind == ProjectKind::Office {
                                                        p.accent
                                                    } else {
                                                        p.line
                                                    })
                                                    .bg(if kind == ProjectKind::Office {
                                                        p.accent.opacity(0.10)
                                                    } else {
                                                        p.bg
                                                    })
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.new_project_kind = ProjectKind::Office;
                                                        cx.notify();
                                                    }))
                                                    .child(
                                                        div()
                                                            .text_xs()
                                                            .font_weight(
                                                                gpui_kit::FontWeight::SEMIBOLD,
                                                            )
                                                            .text_color(p.text)
                                                            .child("Office  ·  ~/Documents"),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_xs()
                                                            .text_color(p.muted)
                                                            .child("Meetings, notes, Desk mode"),
                                                    ),
                                            ),
                                    )
                                    .child(
                                        h_flex()
                                            .justify_between()
                                            .items_center()
                                            .gap_2()
                                            .flex_wrap()
                                            .child(
                                                div()
                                                    .text_sm()
                                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                    .child(format!("Create in {root_display}")),
                                            )
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .font_family(crate::design::font::MONO)
                                                    .text_color(if name_validation_err.is_some() {
                                                        p.bad
                                                    } else {
                                                        p.muted
                                                    })
                                                    .child(
                                                        name_validation_err
                                                            .unwrap_or(preview_path),
                                                    ),
                                            ),
                                    )
                                    .child(Input::new(&self.new_project_name_input))
                                    .child(
                                        h_flex()
                                            .gap_2()
                                            .items_center()
                                            .flex_wrap()
                                            .child(
                                                Button::new("new-project-dev")
                                                    .primary()
                                                    .disabled(!can_create)
                                                    .label(format!("Create in {root_display}"))
                                                    .on_click(cx.listener(|this, _, window, cx| {
                                                        this.create_developer_project_in_settings(
                                                            window, cx,
                                                        );
                                                    })),
                                            )
                                            .child(
                                                Button::new("new-project-existing")
                                                    .ghost()
                                                    .icon(IconName::FolderOpen)
                                                    .label("Use existing folder…")
                                                    .on_click(cx.listener(|this, _, window, cx| {
                                                        this.choose_existing_folder_in_settings(window, cx);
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
                                                    .rounded(crate::design::radius::MD)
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
                                                                            .text_color(
                                                                                p.text.opacity(0.9),
                                                                            )
                                                                            .child(warning),
                                                                    ),
                                                            ),
                                                    )
                                                    .child(
                                                        h_flex()
                                                            .justify_end()
                                                            .gap_2()
                                                            .child(
                                                                Button::new("settings-core-cancel")
                                                                    .ghost()
                                                                    .xsmall()
                                                                    .label("Cancel")
                                                                    .on_click(cx.listener(
                                                                        |this, _, _, cx| {
                                                                            this.pending_core_folder_warning =
                                                                                None;
                                                                            cx.notify();
                                                                        },
                                                                    )),
                                                            )
                                                            .child(
                                                                Button::new("settings-core-pick-other")
                                                                    .ghost()
                                                                    .xsmall()
                                                                    .label("Pick another folder…")
                                                                    .on_click(cx.listener(
                                                                        |this, _, window, cx| {
                                                                            this.choose_existing_folder_in_settings(
                                                                                window,
                                                                                cx,
                                                                            );
                                                                        },
                                                                    )),
                                                            )
                                                            .child(
                                                                Button::new("settings-core-use-anyway")
                                                                    .danger()
                                                                    .xsmall()
                                                                    .label("Use anyway")
                                                                    .on_click(cx.listener(
                                                                        move |this, _, window, cx| {
                                                                            this.confirm_project_folder_in_settings(
                                                                                folder_confirm
                                                                                    .clone(),
                                                                                window,
                                                                                cx,
                                                                            );
                                                                        },
                                                                    )),
                                                            ),
                                                    ),
                                            )
                                        },
                                    ),
                            ),
                    ),
            )
            .vertical_scrollbar(&self.projects_detail_scroll)
    }

    fn render_inline_project_editor(
        &self,
        editor: &ProjectEditor,
        is_dark: bool,
        p: crate::theme::Palette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let live_name = editor.name_input.read(cx).value().trim().to_string();
        let display_name = if live_name.is_empty() {
            editor.project.name.clone()
        } else {
            live_name
        };
        let main_path = editor.project.main().display().to_string();
        let core_warn = superviser_core::project::core_folder_warning(editor.project.main());
        let folder_open = editor.project.main().to_path_buf();
        let pid = editor.project.id.clone();
        let pid_chat = pid.clone();
        let pid_shell = pid.clone();
        let pid_del = pid.clone();
        let pid_reset = pid.clone();
        let confirming_del = self.confirm_delete_project.as_deref() == Some(pid.as_str());
        let is_dirty = editor.is_dirty(cx);
        let (badge_bg, badge_fg) = project_badge_colors(&pid, is_dark);
        let mono = project_monogram(&display_name);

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

        v_flex()
            .size_full()
            .min_h_0()
            // Header
            .child(
                h_flex()
                    .flex_shrink_0()
                    .w_full()
                    .max_w(px(740.0))
                    .mx_auto()
                    .px_6()
                    .pt_4()
                    .pb_3()
                    .gap_3()
                    .items_center()
                    .justify_between()
                    .child(
                        h_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_2p5()
                            .items_center()
                            .child(
                                div()
                                    .w(px(28.0))
                                    .h(px(28.0))
                                    .flex_shrink_0()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .rounded(crate::design::radius::MD)
                                    .bg(badge_bg)
                                    .text_size(px(11.5))
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .text_color(badge_fg)
                                    .child(mono),
                            )
                            .child(
                                v_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .gap(px(1.0))
                                    .child(
                                        h_flex()
                                            .gap_2()
                                            .items_center()
                                            .min_w_0()
                                            .child(
                                                div()
                                                    .min_w_0()
                                                    .text_base()
                                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                    .text_color(p.text)
                                                    .truncate()
                                                    .child(display_name.clone()),
                                            )
                                            .when(is_dirty, |row| {
                                                row.child(Tag::secondary().small().child("Unsaved"))
                                            }),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_family(crate::design::font::MONO)
                                            .text_color(p.muted)
                                            .truncate()
                                            .child(main_path),
                                    ),
                            ),
                    )
                    .child(
                        h_flex()
                            .flex_shrink_0()
                            .gap_1p5()
                            .items_center()
                            .child(
                                Button::new("proj-inline-chat")
                                    .primary()
                                    .small()
                                    .label("Chat")
                                    .on_click(move |_, _, cx| {
                                        open_chat(Some(pid_chat.clone()), cx);
                                    }),
                            )
                            .child(
                                Button::new("proj-inline-shell")
                                    .small()
                                    .ghost()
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
                                Button::new("proj-inline-finder")
                                    .ghost()
                                    .small()
                                    .icon(IconName::FolderOpen)
                                    .tooltip(format!("Open {} in Finder", folder_open.display()))
                                    .on_click(move |_, _, _| {
                                        open_folder_in_file_manager(&folder_open);
                                    }),
                            )
                            .child(
                                Button::new("proj-inline-delete")
                                    .ghost()
                                    .small()
                                    .icon(IconName::Trash)
                                    .tooltip("Remove project")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.confirm_delete_project = Some(pid_del.clone());
                                        cx.notify();
                                    })),
                            ),
                    ),
            )
            // Core / personal folder safety warning banner
            .when_some(core_warn, |root, warn| {
                root.child(
                    div()
                        .flex_shrink_0()
                        .w_full()
                        .max_w(px(740.0))
                        .mx_auto()
                        .px_6()
                        .mb_2()
                        .child(
                            h_flex()
                                .p_2p5()
                                .gap_2()
                                .items_start()
                                .rounded(crate::design::radius::MD)
                                .bg(p.warn.opacity(0.11))
                                .border_1()
                                .border_color(p.warn.opacity(0.45))
                                .child(
                                    Icon::new(IconName::TriangleAlert)
                                        .size(px(14.0))
                                        .flex_shrink_0()
                                        .mt(px(1.0))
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
                                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                .text_color(p.text)
                                                .child("Broad folder access warning"),
                                        )
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(p.text.opacity(0.88))
                                                .child(warn),
                                        ),
                                ),
                        ),
                )
            })
            // Inline delete confirmation banner
            .when(confirming_del, |root| {
                let pid_confirm = pid.clone();
                let pname = display_name.clone();
                root.child(
                    div()
                        .flex_shrink_0()
                        .w_full()
                        .max_w(px(740.0))
                        .mx_auto()
                        .px_6()
                        .mb_2()
                        .child(
                            h_flex()
                                .min_w_0()
                                .p_2p5()
                                .gap_2()
                                .items_center()
                                .justify_between()
                                .flex_wrap()
                                .rounded(crate::design::radius::MD)
                                .bg(p.bad.opacity(0.12))
                                .border_1()
                                .border_color(p.bad.opacity(0.45))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w(px(180.0))
                                        .text_xs()
                                        .text_color(p.text)
                                        .child(format!(
                                            "Remove project \"{pname}\" from Agent Superviser? This deletes its saved chats, checkpoints, PR watches, and automations. (Your source files on disk are not touched.)"
                                        )),
                                )
                                .child(
                                    h_flex()
                                        .flex_shrink_0()
                                        .gap_2()
                                        .items_center()
                                        .child(
                                            Button::new("confirm-del-proj-inline")
                                                .danger()
                                                .small()
                                                .disabled(self.deleting_project.is_some())
                                                .label(if self.deleting_project.is_some() {
                                                    "Removing…"
                                                } else {
                                                    "Remove"
                                                })
                                                .on_click(cx.listener(move |this, _, window, cx| {
                                                    this.delete_project_async(
                                                        pid_confirm.clone(),
                                                        window,
                                                        cx,
                                                    );
                                                })),
                                        )
                                        .child(
                                            Button::new("cancel-del-proj-inline")
                                                .small()
                                                .ghost()
                                                .label("Cancel")
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.confirm_delete_project = None;
                                                    cx.notify();
                                                })),
                                        ),
                                ),
                        ),
                )
            })
            // Section tab bar
            .child(
                div()
                    .flex_shrink_0()
                    .w_full()
                    .border_b_1()
                    .border_color(p.line)
                    .child(
                        div()
                            .w_full()
                            .max_w(px(740.0))
                            .mx_auto()
                            .px_5()
                            .child(tab_bar),
                    ),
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
                            .child(
                                v_flex()
                                    .w_full()
                                    .max_w(px(740.0))
                                    .mx_auto()
                                    .px_6()
                                    .py_5()
                                    .gap_4()
                                    .child(match active_tab {
                                        ProjectEditorTab::Folders => self
                                            .render_project_folders_section(editor, cx)
                                            .into_any_element(),
                                        ProjectEditorTab::Capabilities => self
                                            .render_project_capabilities_section(editor, cx)
                                            .into_any_element(),
                                        ProjectEditorTab::Memory => self
                                            .render_project_memory_section(editor, cx)
                                            .into_any_element(),
                                        ProjectEditorTab::Safety => self
                                            .render_project_safety_section(editor, cx)
                                            .into_any_element(),
                                    }),
                            ),
                    )
                    .vertical_scrollbar(&editor.scroll_handle),
            )
            // Sticky footer
            .child(
                div()
                    .flex_shrink_0()
                    .w_full()
                    .border_t_1()
                    .border_color(p.line)
                    .child(
                        h_flex()
                            .w_full()
                            .max_w(px(740.0))
                            .mx_auto()
                            .px_6()
                            .py_3()
                            .gap_2()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(p.muted)
                                    .child(if is_dirty {
                                        "Unsaved changes · ⌘S to save"
                                    } else {
                                        "All changes saved"
                                    }),
                            )
                            .child(
                                h_flex()
                                    .gap_2()
                                    .child(
                                        Button::new("reset-edit-proj")
                                            .ghost()
                                            .small()
                                            .disabled(!is_dirty)
                                            .label("Reset")
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                let tab = this
                                                    .editing_project
                                                    .as_ref()
                                                    .map(|e| e.tab)
                                                    .unwrap_or(ProjectEditorTab::Folders);
                                                if let Some(fresh) =
                                                    this.backend.app.project(&pid_reset)
                                                {
                                                    this.start_editing_project(fresh, tab, window, cx);
                                                }
                                            })),
                                    )
                                    .child(
                                        Button::new("save-edit-proj")
                                            .small()
                                            .when(is_dirty, |b| b.primary())
                                            .disabled(!is_dirty)
                                            .label("Save changes")
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.save_editing_project_with_memory(window, cx);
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
                    .bg(p.surface_subtle)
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
                                                        let status = self.backend.app.container_install_status();
                                                        let busy = status.is_active();
                                                        let label = if sandbox::container::can_auto_install() {
                                                            status.label()
                                                        } else {
                                                            "Get installer…".to_string()
                                                        };
                                                        row.child(
                                                            Button::new(("iso-install", i))
                                                                .link()
                                                                .small()
                                                                .disabled(busy)
                                                                .label(label)
                                                                .on_click(cx.listener(|this, _, _, cx| {
                                                                    if sandbox::container::can_auto_install() {
                                                                        if let Err(e) = this.backend.app.start_container_install_on(this.backend.tokio.handle()) {
                                                                            this.set_notice(format!("{e:#}"), true, cx);
                                                                        } else {
                                                                            cx.notify();
                                                                        }
                                                                        return;
                                                                    }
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
                    .bg(p.surface_subtle)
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
                                                    let Some(ed) = &mut this.editing_project else {
                                                        return;
                                                    };
                                                    if ed
                                                        .project
                                                        .folders
                                                        .iter()
                                                        .any(|f| f.path == folder)
                                                    {
                                                        this.set_notice(
                                                            format!(
                                                                "{} is already added to this project.",
                                                                folder.display()
                                                            ),
                                                            false,
                                                            cx,
                                                        );
                                                        return;
                                                    }
                                                    if let Some(warning) =
                                                        superviser_core::project::core_folder_warning(
                                                            &folder,
                                                        )
                                                    {
                                                        this.pending_related_core_folder_warning =
                                                            Some((folder, warning));
                                                        cx.notify();
                                                        return;
                                                    }
                                                    ed.project.folders.push(Folder {
                                                        path: folder,
                                                        writable: false,
                                                    });
                                                    this.pending_related_core_folder_warning = None;
                                                    cx.notify();
                                                });
                                            },
                                            cx,
                                        );
                                    })),
                            ),
                    )
                    .when_some(
                        self.pending_related_core_folder_warning.clone(),
                        |card, (folder, warning)| {
                            let folder_confirm = folder.clone();
                            card.child(
                                v_flex()
                                    .p_2p5()
                                    .gap_2()
                                    .rounded(crate::design::radius::MD)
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
                                                Button::new("rel-core-cancel")
                                                    .ghost()
                                                    .xsmall()
                                                    .label("Cancel")
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.pending_related_core_folder_warning =
                                                            None;
                                                        cx.notify();
                                                    })),
                                            )
                                            .child(
                                                Button::new("rel-core-add-anyway")
                                                    .danger()
                                                    .xsmall()
                                                    .label("Add anyway")
                                                    .on_click(cx.listener(
                                                        move |this, _, _, cx| {
                                                            this.pending_related_core_folder_warning =
                                                                None;
                                                            if let Some(ed) =
                                                                &mut this.editing_project
                                                                && !ed
                                                                    .project
                                                                    .folders
                                                                    .iter()
                                                                    .any(|f| {
                                                                        f.path == folder_confirm
                                                                    })
                                                            {
                                                                ed.project.folders.push(Folder {
                                                                    path: folder_confirm.clone(),
                                                                    writable: false,
                                                                });
                                                            }
                                                            cx.notify();
                                                        },
                                                    )),
                                            ),
                                    ),
                            )
                        },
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
                                    .font_family(crate::design::font::MONO)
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
                                    .font_family(crate::design::font::MONO)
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
                                    .tooltip("Remove folder")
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
                    .bg(p.surface_subtle)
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
                                            .font_family(crate::design::font::MONO)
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
                    .bg(p.surface_subtle)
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
                        let global_mcp_on = self.backend.app.mcp_enabled();
                        card.child(
                            v_flex()
                                .pt_2()
                                .gap_1p5()
                                .border_t_1()
                                .border_color(p.line)
                                .child(
                                    h_flex()
                                        .items_center()
                                        .justify_between()
                                        .gap_2()
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(p.muted)
                                                .child(if global_mcp_on {
                                                    "MCP servers (uncheck to disable for this project)"
                                                } else {
                                                    "MCP servers (globally off in Settings → MCP tools)"
                                                }),
                                        )
                                        .child(
                                            div()
                                                .id("proj-open-mcp-settings")
                                                .cursor_pointer()
                                                .text_xs()
                                                .text_color(p.accent)
                                                .on_click(cx.listener(|this, _, window, cx| {
                                                    this.set_tab(SettingsTab::Mcp, window, cx);
                                                }))
                                                .child("Manage MCP…"),
                                        ),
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
                    .bg(p.surface_subtle)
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
                                    (Approvals::Never, "Auto (guarded)"),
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
                            ))
                            .when(proj.approvals == Approvals::Never, |col| {
                                let judge_ready = self.backend.app.judge_installed().is_some()
                                    && self.backend.app.judge_fits();
                                col.child(div().text_xs().text_color(p.muted).child(
                                    if judge_ready && proj.judge != ProjectJudge::Off {
                                        "Auto (guarded) runs commands inside the sandbox without click fatigue and automatically pairs with the local d3-mini decision judge on suspicious or destructive calls."
                                    } else {
                                        "Auto (guarded) runs commands inside the sandbox with guard & scanner checks. Download d3-mini in Safety to automatically back Auto mode with a local classifier."
                                    },
                                ))
                            }),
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
                    .bg(p.surface_subtle)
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
                    .bg(p.surface_subtle)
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
                    .child(crate::ui::textarea_with_wrapped_placeholder(
                        "project-custom-prompt-placeholder",
                        &editor.custom_prompt_input,
                        "Optional instructions appended to built-in chats in this project…",
                        p,
                        cx,
                    )),
            )
            // Done check (blocking Stop gate) card
            .child({
                let detected_cmd = editor.detected_check_cmd.clone();
                let mut suggestions: Vec<String> = Vec::new();
                if let Some(ref d) = detected_cmd {
                    suggestions.push(d.clone());
                }
                for s in ["cargo test", "npm test", "pytest", "go test"] {
                    if !suggestions.iter().any(|x| x == s) {
                        suggestions.push(s.to_string());
                    }
                }
                v_flex()
                    .p_3()
                    .gap_2()
                    .rounded(px(10.0))
                    .bg(p.surface_subtle)
                    .border_1()
                    .border_color(p.line)
                    .child(
                        div()
                            .text_sm()
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .child("Done check (blocking Stop gate, optional)"),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(p.muted)
                            .child("Runs deterministically inside the sandbox before a built-in agent turn finishes. If it exits non-zero, the failure output is fed back to the agent so it fixes the break before stopping."),
                    )
                    .child(Input::new(&editor.done_check_input))
                    .child(
                        h_flex()
                            .flex_wrap()
                            .gap_1()
                            .children(suggestions.into_iter().enumerate().map(|(i, cmd)| {
                                let is_detected = detected_cmd.as_deref() == Some(cmd.as_str());
                                let label = if is_detected {
                                    format!("Auto: {cmd}")
                                } else {
                                    cmd.clone()
                                };
                                Button::new(("sug-done-check", i))
                                    .ghost()
                                    .small()
                                    .label(label)
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        if let Some(ed) = &mut this.editing_project {
                                            let val = cmd.clone();
                                            ed.done_check_input.update(cx, |s, cx| {
                                                s.set_value(val, window, cx);
                                            });
                                        }
                                    }))
                            })),
                    )
                    .child(
                        div()
                            .mt_2()
                            .pt_2()
                            .border_t_1()
                            .border_color(p.line.opacity(0.6))
                            .text_sm()
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .child("Worktree setup script (optional)"),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(p.muted)
                            .child("Runs automatically in the integrated Terminal whenever a new thread creates an isolated Git worktree (e.g. copying `.env` or installing dependencies)."),
                    )
                    .child(Input::new(&editor.worktree_setup_input))
                    .child(
                        div()
                            .mt_2()
                            .pt_2()
                            .border_t_1()
                            .border_color(p.line.opacity(0.6))
                            .text_sm()
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .child("GitHub account (optional)"),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(p.muted)
                            .child("Override which `gh` CLI account is used when creating PRs or publishing this repo (resolved via `gh auth token --user`). Leave blank for your active default account."),
                    )
                    .child(Input::new(&editor.gh_account_input))
            })
            // Manual per-project Run commands card
            .child({
                let scripts = proj.scripts.clone();
                let selected_kind = editor.script_kind;
                let can_add_script = !editor.script_cmd_input.read(cx).value().trim().is_empty();
                v_flex()
                    .p_3()
                    .gap_2p5()
                    .rounded(px(10.0))
                    .bg(p.surface_subtle)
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
                                    .child("Run commands (optional)"),
                            )
                            .when(!scripts.is_empty(), |row| {
                                row.child(Tag::secondary().small().child(format!(
                                    "{} custom",
                                    scripts.len()
                                )))
                            }),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(p.muted)
                            .child("Custom shell commands shown at the top of the ▶ Run menu in Chat for this project, alongside auto-detected scripts (package.json, Cargo.toml, Makefile) and any global run commands configured under All Projects."),
                    )
                    .when(!scripts.is_empty(), |card| {
                        card.child(
                            v_flex()
                                .gap_1()
                                .children(scripts.into_iter().enumerate().map(|(si, script)| {
                                    let kind_lbl = script.kind.label();
                                    h_flex()
                                        .px_2p5()
                                        .py_1p5()
                                        .gap_2()
                                        .items_center()
                                        .justify_between()
                                        .rounded(crate::design::radius::MD)
                                        .bg(p.bg)
                                        .border_1()
                                        .border_color(p.line.opacity(0.7))
                                        .child(
                                            h_flex()
                                                .flex_1()
                                                .min_w_0()
                                                .gap_2()
                                                .items_center()
                                                .child(
                                                    Button::new(("proj-script-kind", si))
                                                        .ghost()
                                                        .xsmall()
                                                        .label(kind_lbl)
                                                        .tooltip("Click to change category")
                                                        .on_click(cx.listener(move |this, _, _, cx| {
                                                            if let Some(ed) = &mut this.editing_project
                                                                && let Some(item) = ed.project.scripts.get_mut(si)
                                                            {
                                                                item.kind = item.kind.next();
                                                                cx.notify();
                                                            }
                                                        })),
                                                )
                                                .child(
                                                    v_flex()
                                                        .flex_1()
                                                        .min_w_0()
                                                        .child(
                                                            div()
                                                                .text_xs()
                                                                .font_weight(gpui_kit::FontWeight::MEDIUM)
                                                                .text_color(p.text)
                                                                .truncate()
                                                                .child(script.name),
                                                        )
                                                        .child(
                                                            div()
                                                                .font_family(crate::design::font::MONO)
                                                                .text_size(px(11.0))
                                                                .text_color(p.muted)
                                                                .truncate()
                                                                .child(script.command),
                                                        ),
                                                ),
                                        )
                                        .child(
                                            Button::new(("proj-script-rm", si))
                                                .ghost()
                                                .xsmall()
                                                .icon(IconName::Trash)
                                                .tooltip("Remove run command")
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    if let Some(ed) = &mut this.editing_project
                                                        && si < ed.project.scripts.len()
                                                    {
                                                        ed.project.scripts.remove(si);
                                                        cx.notify();
                                                    }
                                                })),
                                        )
                                })),
                        )
                    })
                    .child(
                        h_flex()
                            .flex_wrap()
                            .gap_1()
                            .items_center()
                            .children(
                                superviser_core::project::ProjectScriptKind::ALL
                                    .iter()
                                    .enumerate()
                                    .map(|(ki, &kind)| {
                                        let active = selected_kind == kind;
                                        Button::new(("proj-script-new-kind", ki))
                                            .xsmall()
                                            .when(active, |b| b.primary())
                                            .when(!active, |b| b.ghost())
                                            .label(kind.label())
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                if let Some(ed) = &mut this.editing_project {
                                                    ed.script_kind = kind;
                                                    cx.notify();
                                                }
                                            }))
                                    }),
                            ),
                    )
                    .child(
                        h_flex()
                            .w_full()
                            .gap_2()
                            .items_center()
                            .child(
                                div()
                                    .w(px(170.0))
                                    .flex_shrink_0()
                                    .child(Input::new(&editor.script_name_input).small()),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .child(Input::new(&editor.script_cmd_input).small()),
                            )
                            .child(
                                Button::new("proj-script-add")
                                    .small()
                                    .when(can_add_script, |b| b.primary())
                                    .disabled(!can_add_script)
                                    .label("Add")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.add_project_editor_script(window, cx);
                                    })),
                            ),
                    )
            })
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

        let auto_judge_paired = proj.judge == ProjectJudge::Default
            && proj.approvals == Approvals::Never
            && judge_fits
            && judge_installed;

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
                        ProjectJudge::Default if auto_judge_paired => {
                            "Auto-enabled for Auto (guarded) mode".into()
                        }
                        ProjectJudge::Default if global_judge_on => {
                            "Idle (starts when a chat model loads)".into()
                        }
                        ProjectJudge::Default => "Off (global default)".into(),
                    },
                    if auto_judge_paired { p.good } else { p.muted },
                ),
                JudgeStatus::Loading => ("Loading d3-mini…".into(), p.accent),
                JudgeStatus::Running => ("Running".into(), p.good),
                JudgeStatus::Failed { error } => (format!("Failed: {error}"), p.bad),
            }
        };

        let default_label = if auto_judge_paired {
            "Use default (Auto-on)"
        } else if global_judge_on {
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
                    .bg(p.surface_subtle)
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
            // Workspace path boundaries card (hidden & write-protected paths)
            .child(
                v_flex()
                    .p_3()
                    .gap_3()
                    .rounded(px(10.0))
                    .bg(p.surface_subtle)
                    .border_1()
                    .border_color(p.line)
                    .child(
                        v_flex()
                            .gap_0p5()
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .child("Workspace path boundaries"),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(p.muted)
                                    .child("Hard path rules enforced in the macOS Seatbelt sandbox, the guard proxy, and Entropy's file tools — instead of relying on prompt warnings."),
                            ),
                    )
                    .child(
                        v_flex()
                            .gap_1p5()
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                                    .child("Hidden paths (no read or write, comma-separated)"),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(p.muted)
                                    .child("Keeps in-repo secret files unreadable and unwritable."),
                            )
                            .child(Input::new(&editor.hidden_paths_input))
                            .child(
                                h_flex()
                                    .flex_wrap()
                                    .gap_1()
                                    .children(SUGGESTED_HIDDEN_PATHS.iter().enumerate().map(
                                        |(i, rule)| {
                                            let rule_str = *rule;
                                            Button::new(("sug-hidden-path", i))
                                                .ghost()
                                                .small()
                                                .label(format!("+{rule_str}"))
                                                .on_click(cx.listener(
                                                    move |this, _, window, cx| {
                                                        if let Some(ed) = &mut this.editing_project {
                                                            let cur = ed
                                                                .hidden_paths_input
                                                                .read(cx)
                                                                .value()
                                                                .to_string();
                                                            let mut list = split_comma_list(&cur);
                                                            if !list.iter().any(|x| x == rule_str) {
                                                                list.push(rule_str.to_string());
                                                                let joined = list.join(", ");
                                                                ed.hidden_paths_input.update(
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
                    .child(
                        v_flex()
                            .gap_1p5()
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                                    .child("Write-protected paths (read-only, comma-separated)"),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(p.muted)
                                    .child("Readable for context, but agents cannot modify tests, CI workflows, or lockfiles."),
                            )
                            .child(Input::new(&editor.write_protected_paths_input))
                            .child(
                                h_flex()
                                    .flex_wrap()
                                    .gap_1()
                                    .children(SUGGESTED_PROTECTED_PATHS.iter().enumerate().map(
                                        |(i, rule)| {
                                            let rule_str = *rule;
                                            Button::new(("sug-protected-path", i))
                                                .ghost()
                                                .small()
                                                .label(format!("+{rule_str}"))
                                                .on_click(cx.listener(
                                                    move |this, _, window, cx| {
                                                        if let Some(ed) = &mut this.editing_project {
                                                            let cur = ed
                                                                .write_protected_paths_input
                                                                .read(cx)
                                                                .value()
                                                                .to_string();
                                                            let mut list = split_comma_list(&cur);
                                                            if !list.iter().any(|x| x == rule_str) {
                                                                list.push(rule_str.to_string());
                                                                let joined = list.join(", ");
                                                                ed.write_protected_paths_input
                                                                    .update(cx, |s, cx| {
                                                                        s.set_value(
                                                                            joined, window, cx,
                                                                        );
                                                                    });
                                                            }
                                                        }
                                                    },
                                                ))
                                        },
                                    )),
                            ),
                    ),
            )
            // Always-blocked protections info card
            .child(
                v_flex()
                    .p_3()
                    .gap_3()
                    .rounded(px(10.0))
                    .bg(p.surface_subtle)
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
                                    .font_family(crate::design::font::MONO)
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

fn bulk_setting_row(
    title: &'static str,
    description: &'static str,
    summary: Option<&'static str>,
    p: crate::theme::Palette,
    controls: impl IntoElement,
) -> impl IntoElement {
    h_flex()
        .w_full()
        .p_3p5()
        .gap_3()
        .items_center()
        .justify_between()
        .flex_wrap()
        .child(
            v_flex()
                .flex_1()
                .min_w(px(220.0))
                .gap_0p5()
                .child(
                    h_flex()
                        .items_center()
                        .gap_1p5()
                        .flex_wrap()
                        .child(
                            div()
                                .text_sm()
                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                .text_color(p.text)
                                .child(title),
                        )
                        .when_some(summary, |row, sum| {
                            row.child(
                                div()
                                    .px_1p5()
                                    .py(px(1.0))
                                    .rounded(crate::design::radius::SM)
                                    .bg(p.panel)
                                    .border_1()
                                    .border_color(p.line)
                                    .text_size(px(10.5))
                                    .text_color(p.muted)
                                    .child(sum),
                            )
                        }),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(p.muted)
                        .child(description),
                ),
        )
        .child(div().flex_shrink_0().child(controls))
}
