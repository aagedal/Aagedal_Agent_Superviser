//! Floating right-side workspace info panel (T3 Code–inspired), shown automatically when the
//! chat window has enough horizontal breathing room (and toggleable from the workspace header).
//!
//! Displays:
//! 1. Host / workspace folder & quick editor launcher ("Open in Zed" + editor switcher) + project settings
//! 2. Git branch switcher, active Pull Request with interactive CI checks popover, smart Commit/Push/PR
//!    action menu, and working-tree diff summary (`Changes  vs origin/...  +1,188  -169`)
//! 3. Shared Tasks checklist (collapsed to active task or "All done", expandable in place)
//! 4. Subscription usage limits (or local model status & speed when running locally)
//! 5. Context window progress bar with clickable breakdown/compaction popover
//! 6. Live host telemetry (CPU, Memory, Disk)

use super::*;

/// Width of the floating info card itself.
pub(super) const INFO_PANEL_CARD_WIDTH: f32 = 264.0;
/// Total horizontal slot reserved for the floating card plus outer right/left margins.
pub(super) const INFO_PANEL_SLOT_WIDTH: f32 = 282.0;
/// Minimum available width in the chat workspace plane (viewport minus left sidebar and any
/// open right drawers) required before showing the floating info panel.
#[cfg(test)]
pub(super) const INFO_PANEL_MIN_CHAT_WIDTH: f32 = 920.0;

/// Returns whether the floating info panel fits comfortably given the viewport width and any
/// open right-hand split drawers (Diff Review / Sub-Agent Inspector).
#[cfg(test)]
pub(super) fn info_panel_fits_width(
    viewport_w: f32,
    sidebar_w: f32,
    right_drawers_w: f32,
) -> bool {
    let available = viewport_w - sidebar_w - right_drawers_w;
    available >= INFO_PANEL_MIN_CHAT_WIDTH
}

/// Formats an integer with ASCII thousands separators (`1188` -> `"1,188"`).
pub(super) fn format_comma_usize(n: usize) -> String {
    let s = n.to_string();
    let bytes = s.as_bytes();
    let len = bytes.len();
    if len <= 3 {
        return s;
    }
    let mut out = String::with_capacity(len + len / 3);
    for (i, &b) in bytes.iter().enumerate() {
        if i > 0 && (len - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(b as char);
    }
    out
}

/// Formats token counts compactly for the Context row (`313_400` -> `"313k"`, `1_000_000` -> `"1m"`).
pub(super) fn format_compact_tokens(tokens: u64) -> String {
    if tokens >= 999_500 {
        let millions = tokens as f64 / 1_000_000.0;
        let rounded_tenth = (millions * 10.0).round() / 10.0;
        if (rounded_tenth - rounded_tenth.round()).abs() < 0.05 {
            format!("{}m", rounded_tenth.round() as u64)
        } else {
            format!("{rounded_tenth:.1}m")
        }
    } else if tokens >= 100_000 {
        format!("{}k", (tokens + 500) / 1_000)
    } else if tokens >= 1_000 {
        let k = tokens as f64 / 1_000.0;
        if (k - k.round()).abs() < 0.05 || k >= 100.0 {
            format!("{}k", k.round() as u64)
        } else {
            format!("{k:.1}k")
        }
    } else {
        tokens.to_string()
    }
}

/// Formats a `(used, total)` byte pair consistently in GB or TB (matching T3 Code's telemetry rows).
pub(super) fn format_storage_pair(used: u64, total: u64) -> String {
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    const TIB: f64 = GIB * 1024.0;
    if total as f64 >= TIB {
        format!("{:.2} TB / {:.2} TB", used as f64 / TIB, total as f64 / TIB)
    } else if total as f64 >= 100.0 * GIB {
        format!(
            "{:.0} GB / {:.0} GB",
            used as f64 / GIB,
            total as f64 / GIB
        )
    } else {
        format!(
            "{:.1} GB / {:.1} GB",
            used as f64 / GIB,
            total as f64 / GIB
        )
    }
}

/// Slim horizontal progress bar matching T3 Code's telemetry & quota bars.
fn render_slim_bar(ratio: f32, fill: Hsla, track: Hsla) -> Div {
    let clamped = if ratio.is_finite() {
        ratio.clamp(0.0, 1.0)
    } else {
        0.0
    };
    let visual = if clamped > 0.0 {
        clamped.max(0.03)
    } else {
        0.0
    };
    div()
        .flex_1()
        .min_w(px(36.0))
        .h(px(3.5))
        .rounded_full()
        .bg(track)
        .overflow_hidden()
        .when(visual > 0.0, |bar| {
            bar.child(
                div()
                    .h_full()
                    .w(gpui_kit::relative(visual))
                    .rounded_full()
                    .bg(fill),
            )
        })
}

fn bar_neutral_fill(is_dark: bool) -> Hsla {
    if is_dark {
        hsla(40.0 / 360.0, 0.08, 0.78, 0.85)
    } else {
        hsla(36.0 / 360.0, 0.08, 0.28, 0.72)
    }
}

/// Reusable small chevron trigger for inline dropdown rows inside the info panel.
struct InfoRowChevronTrigger {
    id: SharedString,
    muted: Hsla,
    hover_bg: Hsla,
    tooltip: SharedString,
    selected: bool,
}

impl Selectable for InfoRowChevronTrigger {
    fn selected(mut self, selected: bool) -> Self {
        self.selected = selected;
        self
    }

    fn is_selected(&self) -> bool {
        self.selected
    }
}

impl IntoElement for InfoRowChevronTrigger {
    type Element = Stateful<Div>;

    fn into_element(self) -> Self::Element {
        let hover_bg = self.hover_bg;
        let tip = self.tooltip;
        div()
            .id(self.id)
            .size(px(22.0))
            .flex_shrink_0()
            .flex()
            .items_center()
            .justify_center()
            .rounded(crate::design::radius::SM)
            .cursor_pointer()
            .when(self.selected, move |d| d.bg(hover_bg))
            .hover(move |d| d.bg(hover_bg))
            .tooltip(move |w, cx| Tooltip::new(tip.clone()).build(w, cx))
            .child(
                Icon::new(IconName::ChevronDown)
                    .size(px(12.0))
                    .text_color(self.muted),
            )
    }
}

/// Full-width clickable branch selector row trigger inside the info panel.
struct InfoBranchRowTrigger {
    label: SharedString,
    detached: bool,
    worktree_path: Option<String>,
    text_color: Hsla,
    muted_color: Hsla,
    accent_color: Hsla,
    hover_bg: Hsla,
    selected: bool,
}

impl Selectable for InfoBranchRowTrigger {
    fn selected(mut self, selected: bool) -> Self {
        self.selected = selected;
        self
    }

    fn is_selected(&self) -> bool {
        self.selected
    }
}

impl IntoElement for InfoBranchRowTrigger {
    type Element = Stateful<Div>;

    fn into_element(self) -> Self::Element {
        let hover_bg = self.hover_bg;
        let is_worktree = self.worktree_path.is_some();
        let (tip_title, tip_body, tip_points, tip_hint) = branch_tooltip_content(
            self.label.as_ref(),
            self.detached,
            self.worktree_path.as_deref(),
        );
        h_flex()
            .id("info-panel-branch-trigger")
            .w_full()
            .min_w_0()
            .cursor_pointer()
            .px_1p5()
            .py(px(4.0))
            .gap_2()
            .items_center()
            .justify_between()
            .rounded(crate::design::radius::SM)
            .when(self.selected, move |d| d.bg(hover_bg))
            .hover(move |d| d.bg(hover_bg))
            .tooltip(move |w, cx| {
                build_info_tooltip(
                    tip_title.clone(),
                    tip_body.clone(),
                    tip_points.clone(),
                    tip_hint.clone(),
                    w,
                    cx,
                )
            })
            .child(
                h_flex()
                    .flex_1()
                    .min_w_0()
                    .items_center()
                    .gap_2()
                    .child(
                        Icon::new(IconName::GitBranch)
                            .size(px(13.5))
                            .flex_shrink_0()
                            .text_color(if is_worktree {
                                self.accent_color
                            } else {
                                self.muted_color
                            }),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_xs()
                            .font_weight(gpui_kit::FontWeight::MEDIUM)
                            .text_color(self.text_color)
                            .truncate()
                            .child(self.label),
                    )
                    .when(is_worktree, |row| {
                        row.child(
                            div()
                                .flex_shrink_0()
                                .px_1()
                                .py(px(0.5))
                                .rounded(crate::design::radius::XS)
                                .bg(self.accent_color.opacity(0.14))
                                .text_size(px(9.5))
                                .font_weight(gpui_kit::FontWeight::MEDIUM)
                                .text_color(self.accent_color)
                                .child("WT"),
                        )
                    }),
            )
            .child(
                Icon::new(IconName::ChevronDown)
                    .size(px(12.0))
                    .flex_shrink_0()
                    .text_color(self.muted_color),
            )
    }
}

/// Interactive CI check status pill under the PR title (opens Screenshot 3–style checks popover).
struct InfoPrChecksTrigger {
    icon: IconName,
    label: SharedString,
    color: Hsla,
    bg_color: Hsla,
    hover_bg: Hsla,
    border_color: Hsla,
    tooltip: SharedString,
    selected: bool,
}

impl Selectable for InfoPrChecksTrigger {
    fn selected(mut self, selected: bool) -> Self {
        self.selected = selected;
        self
    }

    fn is_selected(&self) -> bool {
        self.selected
    }
}

impl IntoElement for InfoPrChecksTrigger {
    type Element = Stateful<Div>;

    fn into_element(self) -> Self::Element {
        let hover_bg = self.hover_bg;
        let tip = self.tooltip;
        h_flex()
            .id("info-panel-pr-checks-trigger")
            .cursor_pointer()
            .px_1p5()
            .py(px(1.5))
            .gap_1()
            .items_center()
            .rounded(crate::design::radius::SM)
            .bg(if self.selected { hover_bg } else { self.bg_color })
            .border_1()
            .border_color(self.border_color)
            .hover(move |d| d.bg(hover_bg))
            .tooltip(move |w, cx| Tooltip::new(tip.clone()).build(w, cx))
            .child(
                Icon::new(self.icon)
                    .size(px(11.0))
                    .flex_shrink_0()
                    .text_color(self.color),
            )
            .child(
                div()
                    .text_size(px(11.0))
                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                    .text_color(self.color)
                    .child(self.label),
            )
    }
}

/// Clickable Context row trigger that opens a quick context breakdown + Compact popover.
struct InfoContextRowTrigger {
    ratio: f32,
    value_label: SharedString,
    fill: Hsla,
    track: Hsla,
    muted: Hsla,
    text: Hsla,
    hover_bg: Hsla,
    tooltip: SharedString,
    selected: bool,
}

impl Selectable for InfoContextRowTrigger {
    fn selected(mut self, selected: bool) -> Self {
        self.selected = selected;
        self
    }

    fn is_selected(&self) -> bool {
        self.selected
    }
}

impl IntoElement for InfoContextRowTrigger {
    type Element = Stateful<Div>;

    fn into_element(self) -> Self::Element {
        let hover_bg = self.hover_bg;
        let tip = self.tooltip;
        h_flex()
            .id("info-panel-context-trigger")
            .w_full()
            .cursor_pointer()
            .px_1p5()
            .py(px(4.0))
            .gap_2p5()
            .items_center()
            .rounded(crate::design::radius::SM)
            .when(self.selected, move |d| d.bg(hover_bg))
            .hover(move |d| d.bg(hover_bg))
            .tooltip(move |w, cx| Tooltip::new(tip.clone()).build(w, cx))
            .child(
                div()
                    .w(px(52.0))
                    .flex_shrink_0()
                    .text_xs()
                    .text_color(self.muted)
                    .child("Context"),
            )
            .child(render_slim_bar(self.ratio, self.fill, self.track))
            .child(
                div()
                    .flex_shrink_0()
                    .text_xs()
                    .text_color(self.text.opacity(0.9))
                    .child(self.value_label),
            )
    }
}

impl ChatWindow {
    /// Opens the active project/worktree folder in a code editor, recording any failure cleanly.
    pub(super) fn open_workspace_in_editor(
        &mut self,
        editor: Option<&str>,
        save_as_default: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(root) = self.project_root() else {
            return;
        };
        if save_as_default
            && let Some(ed) = editor
            && let Err(e) = self.backend.app.set_default_editor(Some(ed.to_string()))
        {
            tracing::warn!("saving default editor {ed}: {e:#}");
        }
        if let Err(err) = files::open_folder_in_editor(&self.backend.app, &root, editor) {
            self.file_open_error = Some(format!("{err}"));
            cx.notify();
        } else if save_as_default {
            cx.notify();
        }
    }

    /// Triggers a lightweight one-shot refresh of the current branch's PR & CI checks snapshot.
    pub(super) fn refresh_pr_snapshot(&mut self, cx: &mut Context<Self>) {
        let Some(root) = self.project_root() else {
            return;
        };
        let root_check = root.clone();
        let mine = self.git_gen;
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let res = git::pr_snapshot(&root, None).await;
            let _ = tx.send(res);
        });
        cx.spawn(async move |this, cx| {
            let Ok(Ok(snap)) = rx.await else {
                return;
            };
            let _ = this.update(cx, |this, cx| {
                if this.git_gen != mine
                    || this.project_root().as_deref() != Some(root_check.as_path())
                {
                    return;
                }
                if let Some(gs) = &mut this.git_status {
                    gs.open_pr = Some(snap.to_info());
                }
                this.git_pr_snapshot = Some(snap);
                cx.notify();
            });
        })
        .detach();
    }

    /// Renders the Workspace Info sections directly inside the unified right-hand Workspace Dock
    /// (zero extra floating chrome/shadows).
    pub(super) fn render_workspace_dock_info_body(
        &self,
        proj: &Project,
        p: crate::theme::Palette,
        is_dark: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let divider_color = p.line.opacity(0.6);
        let workspace_section = self.render_info_workspace_section(proj, p, cx);
        let git_section = self.render_info_git_section(p, is_dark, cx);
        let tasks_section = (!self.tasks.is_empty()).then(|| self.render_info_tasks_section(p, cx));
        let limits_section = self.render_info_limits_or_model_section(p, is_dark, cx);
        let context_section = self
            .context_breakdown()
            .map(|bd| self.render_info_context_section(&bd, p, is_dark, cx));
        let resources_section = self
            .system_metrics
            .as_ref()
            .map(|m| self.render_info_resources_section(m, p, is_dark));

        div()
            .id("chat-dock-info-body")
            .size_full()
            .overflow_y_scroll()
            .child(
                v_flex()
                    .w_full()
                    .pb_4()
                    .child(workspace_section)
                    .child(
                        v_flex()
                            .w_full()
                            .border_t_1()
                            .border_color(divider_color)
                            .child(git_section),
                    )
                    .when_some(tasks_section, |card, sec| {
                        card.child(
                            v_flex()
                                .w_full()
                                .border_t_1()
                                .border_color(divider_color)
                                .child(sec),
                        )
                    })
                    .when_some(limits_section, |card, sec| {
                        card.child(
                            v_flex()
                                .w_full()
                                .border_t_1()
                                .border_color(divider_color)
                                .child(sec),
                        )
                    })
                    .when_some(context_section, |card, sec| {
                        card.child(
                            v_flex()
                                .w_full()
                                .border_t_1()
                                .border_color(divider_color)
                                .child(sec),
                        )
                    })
                    .when_some(resources_section, |card, sec| {
                        card.child(
                            v_flex()
                                .w_full()
                                .border_t_1()
                                .border_color(divider_color)
                                .child(sec),
                        )
                    }),
            )
    }

    /// Renders the T3 Code–style floating workspace info card on the right side of the chat pane.
    #[allow(dead_code)]
    pub(super) fn render_floating_info_panel(
        &self,
        proj: &Project,
        p: crate::theme::Palette,
        is_dark: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let card_bg = if is_dark { p.bg } else { p.surface_subtle };
        let divider_color = p.line.opacity(0.65);

        let workspace_section = self.render_info_workspace_section(proj, p, cx);
        let git_section = self.render_info_git_section(p, is_dark, cx);
        let tasks_section = (!self.tasks.is_empty()).then(|| self.render_info_tasks_section(p, cx));
        let limits_section = self.render_info_limits_or_model_section(p, is_dark, cx);
        let context_section = self
            .context_breakdown()
            .map(|bd| self.render_info_context_section(&bd, p, is_dark, cx));
        let resources_section = self
            .system_metrics
            .as_ref()
            .map(|m| self.render_info_resources_section(m, p, is_dark));

        v_flex()
            .w(px(INFO_PANEL_SLOT_WIDTH))
            .flex_shrink_0()
            .h_full()
            .min_h_0()
            .pr_3p5()
            .pl_1()
            .py_3()
            .justify_start()
            .child(
                div()
                    .id("chat-floating-info-panel")
                    .w(px(INFO_PANEL_CARD_WIDTH))
                    .max_h_full()
                    .overflow_y_scroll()
                    .rounded(crate::design::radius::XL)
                    .bg(card_bg)
                    .shadow(crate::design::shadow::frame(is_dark))
                    .child(
                        v_flex()
                            .w_full()
                            .child(workspace_section)
                            .child(
                                v_flex()
                                    .w_full()
                                    .border_t_1()
                                    .border_color(divider_color)
                                    .child(git_section),
                            )
                            .when_some(tasks_section, |card, sec| {
                                card.child(
                                    v_flex()
                                        .w_full()
                                        .border_t_1()
                                        .border_color(divider_color)
                                        .child(sec),
                                )
                            })
                            .when_some(limits_section, |card, sec| {
                                card.child(
                                    v_flex()
                                        .w_full()
                                        .border_t_1()
                                        .border_color(divider_color)
                                        .child(sec),
                                )
                            })
                            .when_some(context_section, |card, sec| {
                                card.child(
                                    v_flex()
                                        .w_full()
                                        .border_t_1()
                                        .border_color(divider_color)
                                        .child(sec),
                                )
                            })
                            .when_some(resources_section, |card, sec| {
                                card.child(
                                    v_flex()
                                        .w_full()
                                        .border_t_1()
                                        .border_color(divider_color)
                                        .child(sec),
                                )
                            }),
                    ),
            )
    }

    /// Section 1: Host machine, workspace folder opener, code editor launcher, and project settings.
    fn render_info_workspace_section(
        &self,
        proj: &Project,
        p: crate::theme::Palette,
        cx: &mut Context<Self>,
    ) -> Div {
        let host_label = self
            .system_metrics
            .as_ref()
            .map(|m| m.host_name.clone())
            .unwrap_or_else(|| {
                if cfg!(target_os = "macos") {
                    "This Mac".into()
                } else {
                    "Local machine".into()
                }
            });
        let active_root = self
            .project_root()
            .unwrap_or_else(|| proj.main().to_path_buf());
        let root_for_finder = active_root.clone();
        let root_tip = format!("Open {} in Finder", active_root.display());
        let active_wt = self.active_chat_worktree();

        let installed_editors = files::editors();
        let configured_editor = self.backend.app.default_editor();
        let resolved_editor = files::resolve_default_editor(configured_editor.as_deref());
        let editor_row_label = match resolved_editor {
            Some(ed) => format!("Open in {}", files::short_editor_label(ed)),
            None => "Open in Finder".to_string(),
        };
        let editor_tip = match resolved_editor {
            Some(ed) => format!("Open {} in {ed}", active_root.display()),
            None => root_tip.clone(),
        };
        let root_fallback_finder = active_root.clone();

        let pid_settings = proj.id.clone();
        let iso_badge = match proj.isolation {
            Isolation::MacosSandbox => "Sandbox",
            Isolation::LinuxVm => "Linux VM",
        };
        let settings_tip = format!(
            "Open project settings for {} ({} · {})",
            proj.name,
            iso_badge,
            if proj.network == Network::Internet {
                "Internet"
            } else {
                "Offline"
            }
        );

        let ent_ed_menu = cx.entity().clone();
        let root_for_menu_finder = active_root.clone();
        let has_editor_choices = !installed_editors.is_empty();

        v_flex()
            .w_full()
            .px_2p5()
            .py_2p5()
            .gap_1()
            // Row 1: Host + Finder quick icon
            .child(
                h_flex()
                    .w_full()
                    .px_1p5()
                    .py(px(3.0))
                    .gap_2()
                    .items_center()
                    .justify_between()
                    .child(
                        h_flex()
                            .flex_1()
                            .min_w_0()
                            .items_center()
                            .gap_2()
                            .child(
                                Icon::new(IconName::Laptop)
                                    .size(px(13.5))
                                    .flex_shrink_0()
                                    .text_color(p.muted),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_xs()
                                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                                    .text_color(p.text.opacity(0.92))
                                    .truncate()
                                    .child(host_label),
                            ),
                    )
                    .child(
                        Button::new("info-panel-open-finder")
                            .ghost()
                            .xsmall()
                            .icon(if active_wt.is_some() {
                                IconName::FolderGit2
                            } else {
                                IconName::FolderOpen
                            })
                            .tooltip(root_tip)
                            .on_click(move |_, _, _| {
                                open_folder_in_file_manager(&root_for_finder);
                            }),
                    ),
            )
            // Row 2: Open in <Editor> + dropdown chevron to pick editor
            .child(
                h_flex()
                    .w_full()
                    .items_center()
                    .gap_0p5()
                    .child(
                        h_flex()
                            .id("info-panel-open-editor")
                            .flex_1()
                            .min_w_0()
                            .cursor_pointer()
                            .px_1p5()
                            .py(px(4.0))
                            .gap_2()
                            .items_center()
                            .rounded(crate::design::radius::SM)
                            .hover(move |d| d.bg(p.hover))
                            .tooltip(move |w, cx| Tooltip::new(editor_tip.clone()).build(w, cx))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if resolved_editor.is_some() {
                                    this.open_workspace_in_editor(resolved_editor, false, cx);
                                } else {
                                    open_folder_in_file_manager(&root_fallback_finder);
                                }
                            }))
                            .child(
                                Icon::new(IconName::SquareCode)
                                    .size(px(13.5))
                                    .flex_shrink_0()
                                    .text_color(p.muted),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_xs()
                                    .text_color(p.text.opacity(0.92))
                                    .truncate()
                                    .child(editor_row_label),
                            ),
                    )
                    .when(has_editor_choices, |row| {
                        let editors_list = installed_editors.clone();
                        let active_ed = resolved_editor;
                        row.child(
                            Popover::new("info-panel-editor-picker")
                                .anchor(Anchor::TopRight)
                                .arrow(false)
                                .trigger(InfoRowChevronTrigger {
                                    id: "info-panel-editor-chevron".into(),
                                    muted: p.muted,
                                    hover_bg: p.hover,
                                    tooltip: "Choose code editor".into(),
                                    selected: false,
                                })
                                .content(move |_, _, cx| {
                                    let pop_state = cx.entity().downgrade();
                                    let ent = ent_ed_menu.clone();
                                    let finder_dir = root_for_menu_finder.clone();
                                    v_flex()
                                        .w(px(196.0))
                                        .gap_0p5()
                                        .child(
                                            div()
                                                .px_2()
                                                .py_1()
                                                .text_size(px(10.5))
                                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                .text_color(p.muted)
                                                .child("Open workspace in"),
                                        )
                                        .children(editors_list.iter().enumerate().map(|(i, &ed)| {
                                            let is_active = active_ed == Some(ed);
                                            let ent_pick = ent.clone();
                                            let pop_pick = pop_state.clone();
                                            h_flex()
                                                .id(("info-ed-opt", i))
                                                .w_full()
                                                .cursor_pointer()
                                                .px_2()
                                                .py_1()
                                                .gap_2()
                                                .items_center()
                                                .justify_between()
                                                .rounded(crate::design::radius::SM)
                                                .when(is_active, |d| d.bg(p.selected))
                                                .hover(move |d| d.bg(p.hover))
                                                .on_click(move |_, window, cx| {
                                                    if let Some(pop) = pop_pick.upgrade() {
                                                        pop.update(cx, |s, cx| {
                                                            s.dismiss(window, cx)
                                                        });
                                                    }
                                                    ent_pick.update(cx, |this, cx| {
                                                        this.open_workspace_in_editor(
                                                            Some(ed),
                                                            true,
                                                            cx,
                                                        );
                                                    });
                                                })
                                                .child(
                                                    div()
                                                        .flex_1()
                                                        .min_w_0()
                                                        .text_xs()
                                                        .text_color(p.text)
                                                        .truncate()
                                                        .child(files::short_editor_label(ed)),
                                                )
                                                .when(is_active, |r| {
                                                    r.child(
                                                        Icon::new(IconName::Check)
                                                            .size(px(11.5))
                                                            .text_color(p.accent),
                                                    )
                                                })
                                        }))
                                        .child(
                                            div()
                                                .w_full()
                                                .mt_1()
                                                .pt_1()
                                                .border_t_1()
                                                .border_color(p.line.opacity(0.7))
                                                .child(
                                                    h_flex()
                                                        .id("info-ed-opt-finder")
                                                        .w_full()
                                                        .cursor_pointer()
                                                        .px_2()
                                                        .py_1()
                                                        .gap_1p5()
                                                        .items_center()
                                                        .rounded(crate::design::radius::SM)
                                                        .hover(move |d| d.bg(p.hover))
                                                        .on_click(move |_, window, cx| {
                                                            if let Some(pop) = pop_state.upgrade() {
                                                                pop.update(cx, |s, cx| {
                                                                    s.dismiss(window, cx)
                                                                });
                                                            }
                                                            open_folder_in_file_manager(
                                                                &finder_dir,
                                                            );
                                                        })
                                                        .child(
                                                            Icon::new(IconName::FolderOpen)
                                                                .size(px(12.0))
                                                                .text_color(p.muted),
                                                        )
                                                        .child(
                                                            div()
                                                                .text_xs()
                                                                .text_color(p.text)
                                                                .child("Reveal in Finder"),
                                                        ),
                                                ),
                                        )
                                }),
                        )
                    }),
            )
            // Row 3: Project settings & isolation badge
            .child(
                h_flex()
                    .id("info-panel-project-settings")
                    .w_full()
                    .cursor_pointer()
                    .px_1p5()
                    .py(px(4.0))
                    .gap_2()
                    .items_center()
                    .justify_between()
                    .rounded(crate::design::radius::SM)
                    .hover(move |d| d.bg(p.hover))
                    .tooltip(move |w, cx| Tooltip::new(settings_tip.clone()).build(w, cx))
                    .on_click(move |_, _, cx| {
                        open_project_settings(pid_settings.clone(), None, cx);
                    })
                    .child(
                        h_flex()
                            .flex_1()
                            .min_w_0()
                            .items_center()
                            .gap_2()
                            .child(
                                Icon::new(IconName::Settings2)
                                    .size(px(13.5))
                                    .flex_shrink_0()
                                    .text_color(p.muted),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_xs()
                                    .text_color(p.text.opacity(0.86))
                                    .truncate()
                                    .child("Project settings"),
                            ),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_size(px(10.5))
                            .text_color(p.muted)
                            .child(iso_badge),
                    ),
            )
    }

    /// Section 2: Git branch switcher, active PR + CI checks popover, smart Commit/Push/PR row,
    /// and Changes (+N -M) row wired to the Diff Review Drawer.
    fn render_info_git_section(
        &self,
        p: crate::theme::Palette,
        is_dark: bool,
        cx: &mut Context<Self>,
    ) -> Div {
        let Some(st) = self.git_status.as_ref().filter(|s| s.is_repo) else {
            let busy = self.git_busy.is_some();
            return v_flex().w_full().px_2p5().py_2p5().gap_1().child(
                h_flex()
                    .id("info-panel-git-init")
                    .w_full()
                    .when(!busy, |d| d.cursor_pointer())
                    .px_1p5()
                    .py(px(4.0))
                    .gap_2()
                    .items_center()
                    .rounded(crate::design::radius::SM)
                    .when(!busy, |d| d.hover(move |d| d.bg(p.hover)))
                    .tooltip(|w, cx| {
                        Tooltip::new(
                            "Initialize a local Git repository for checkpoints, diffs, and PRs",
                        )
                        .build(w, cx)
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if !busy {
                            this.run_git_init(cx);
                        }
                    }))
                    .child(
                        Icon::new(IconName::GitBranch)
                            .size(px(13.5))
                            .flex_shrink_0()
                            .text_color(p.muted),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(if busy { p.accent } else { p.muted })
                            .child(
                                self.git_busy
                                    .clone()
                                    .unwrap_or_else(|| "Initialize Git repo".into()),
                            ),
                    ),
            );
        };

        let dirty = st.dirty_count();
        let branch_label = if st.detached {
            "detached HEAD".to_string()
        } else {
            st.branch.clone().unwrap_or_else(|| "HEAD".into())
        };
        let active_wt = self.active_chat_worktree();
        let wt_path = active_wt.as_ref().map(|wt| wt.path.display().to_string());

        let branches = self.git_branches.clone();
        let new_branch_input = self.new_branch_input.clone();
        let entity_branch = cx.entity().clone();

        let git_busy = self.git_busy.is_some();
        let github_ready =
            st.gh_available && st.gh_authenticated && st.git_identity_configured;
        let push_actionable = st.ahead > 0 || (st.upstream.is_none() && st.has_remote);
        let can_pr = st.has_remote && !st.detached && !git_busy;
        let can_one_click_ship = can_pr
            && st.gh_available
            && st.gh_authenticated
            && st.open_pr.is_none()
            && (dirty > 0 || st.ahead > 0 || st.upstream.is_none());

        // Pick the smartest primary Git action row (mirrors T3 Code's `Commit ⌄` / `Push & create PR ⌄`).
        #[derive(Clone, Copy)]
        enum PrimaryGitAction {
            Commit,
            PushAndPr,
            Push,
            Pull,
            Publish,
            Setup,
            Refresh,
        }
        let (primary_action, primary_icon, primary_label): (
            PrimaryGitAction,
            IconName,
            String,
        ) = if dirty > 0 {
            (
                PrimaryGitAction::Commit,
                IconName::GitCommitHorizontal,
                "Commit".into(),
            )
        } else if can_one_click_ship {
            (
                PrimaryGitAction::PushAndPr,
                IconName::GitPullRequestCreate,
                "Push & create PR".into(),
            )
        } else if st.has_remote && push_actionable {
            let lbl = if st.ahead > 0 {
                format!("Push ↑{}", st.ahead)
            } else {
                "Push branch".into()
            };
            (PrimaryGitAction::Push, IconName::Upload, lbl)
        } else if !st.has_remote && github_ready {
            (
                PrimaryGitAction::Publish,
                IconName::CloudUpload,
                "Publish to GitHub".into(),
            )
        } else if !st.has_remote {
            (
                PrimaryGitAction::Setup,
                IconName::Wrench,
                "Set up Git".into(),
            )
        } else if st.behind > 0 {
            (
                PrimaryGitAction::Pull,
                IconName::RefreshCw,
                format!("Pull ↓{}", st.behind),
            )
        } else {
            (
                PrimaryGitAction::Refresh,
                IconName::RefreshCw,
                "Refresh Git status".into(),
            )
        };

        let open_pr = st.open_pr.clone();
        let active_watch = self.active_pr_watch();
        let pr_snapshot = active_watch
            .as_ref()
            .and_then(|w| w.last_snapshot.clone())
            .or_else(|| self.git_pr_snapshot.clone());

        let has_diff_stats = st.total_added > 0 || st.total_removed > 0;
        let added = st.total_added;
        let removed = st.total_removed;
        let diff_open = self.is_right_dock_visible()
            && self.active_right_dock_tab() == file_viewer::RightDockTab::Diff;
        let vs_label = st
            .upstream
            .as_deref()
            .map(|u| format!("vs {u}"))
            .unwrap_or_else(|| "vs HEAD".into());
        let changes_tip = if dirty > 0 {
            format!(
                "{dirty} changed file{} (+{} -{}) · Toggle Diff Review (⌘⇧D)",
                if dirty == 1 { "" } else { "s" },
                format_comma_usize(added),
                format_comma_usize(removed),
            )
        } else {
            "Working tree clean · Open Diff Review (⌘⇧D)".into()
        };

        let chat_busy = self.busy;
        let entity_git_menu = cx.entity().clone();
        let st_has_remote = st.has_remote;
        let st_behind = st.behind;
        let st_ahead = st.ahead;
        let st_has_open_pr = open_pr.is_some();

        v_flex()
            .w_full()
            .px_2p5()
            .py_2p5()
            .gap_1()
            // Row 1: Branch switcher popover
            .child(
                Popover::new("info-panel-branch-pop")
                    .anchor(Anchor::TopRight)
                    .arrow(false)
                    .trigger(InfoBranchRowTrigger {
                        label: branch_label.into(),
                        detached: st.detached,
                        worktree_path: wt_path,
                        text_color: p.text,
                        muted_color: p.muted,
                        accent_color: p.accent,
                        hover_bg: p.hover,
                        selected: false,
                    })
                    .content(move |_, _, cx| {
                        Self::render_branch_switcher_popover_content(
                            "info-git-branch",
                            &branches,
                            new_branch_input.clone(),
                            entity_branch.clone(),
                            cx.entity().downgrade(),
                            p,
                            cx,
                        )
                    }),
            )
            // Row 2: Active Pull Request + interactive CI checks badge & popover (Screenshot 3!)
            .when_some(open_pr, |col, pr| {
                col.child(self.render_info_pr_row(
                    &pr,
                    pr_snapshot.as_ref(),
                    active_watch.as_ref(),
                    p,
                    is_dark,
                    cx,
                ))
            })
            // Row 3: Primary Git action (Commit / Push & create PR / Push) + action menu chevron
            .child(
                h_flex()
                    .w_full()
                    .items_center()
                    .gap_0p5()
                    .child(
                        h_flex()
                            .id("info-panel-git-primary")
                            .flex_1()
                            .min_w_0()
                            .when(!git_busy, |d| d.cursor_pointer())
                            .px_1p5()
                            .py(px(4.0))
                            .gap_2()
                            .items_center()
                            .rounded(crate::design::radius::SM)
                            .when(!git_busy, |d| d.hover(move |d| d.bg(p.hover)))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                if git_busy {
                                    return;
                                }
                                match primary_action {
                                    PrimaryGitAction::Commit => {
                                        this.toggle_commit_panel(window, cx);
                                    }
                                    PrimaryGitAction::PushAndPr => {
                                        this.run_one_click_ship(false, window, cx);
                                    }
                                    PrimaryGitAction::Push => {
                                        this.run_git_push(cx);
                                    }
                                    PrimaryGitAction::Pull => {
                                        this.run_git_pull(cx);
                                    }
                                    PrimaryGitAction::Publish => {
                                        this.toggle_publish_panel(window, cx);
                                    }
                                    PrimaryGitAction::Setup => {
                                        this.toggle_git_setup_panel(window, cx);
                                    }
                                    PrimaryGitAction::Refresh => {
                                        this.refresh_git(true, cx);
                                    }
                                }
                            }))
                            .child(
                                Icon::new(primary_icon)
                                    .size(px(13.5))
                                    .flex_shrink_0()
                                    .text_color(if git_busy {
                                        p.accent
                                    } else if matches!(primary_action, PrimaryGitAction::Refresh) {
                                        p.muted.opacity(0.75)
                                    } else {
                                        p.muted
                                    }),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_xs()
                                    .text_color(if git_busy {
                                        p.accent
                                    } else if matches!(primary_action, PrimaryGitAction::Refresh) {
                                        p.muted
                                    } else {
                                        p.text.opacity(0.92)
                                    })
                                    .truncate()
                                    .child(self.git_busy.clone().unwrap_or(primary_label)),
                            ),
                    )
                    .child(
                        Popover::new("info-panel-git-actions-pop")
                            .anchor(Anchor::TopRight)
                            .arrow(false)
                            .trigger(InfoRowChevronTrigger {
                                id: "info-panel-git-actions-chevron".into(),
                                muted: p.muted,
                                hover_bg: p.hover,
                                tooltip: "Git actions".into(),
                                selected: false,
                            })
                            .content(move |_, _, cx| {
                                let pop = cx.entity().downgrade();
                                let ent = entity_git_menu.clone();
                                let mut items: Vec<gpui_kit::AnyElement> = Vec::new();

                                type GitMenuAction = Box<
                                    dyn Fn(&mut ChatWindow, &mut Window, &mut Context<ChatWindow>),
                                >;
                                let make_item = |id: &'static str,
                                                 icon: IconName,
                                                 label: String,
                                                 enabled: bool,
                                                 on_act: GitMenuAction| {
                                    let pop_c = pop.clone();
                                    let ent_c = ent.clone();
                                    h_flex()
                                        .id(id)
                                        .w_full()
                                        .when(enabled, |d| d.cursor_pointer())
                                        .px_2()
                                        .py_1()
                                        .gap_2()
                                        .items_center()
                                        .rounded(crate::design::radius::SM)
                                        .when(enabled, |d| d.hover(move |d| d.bg(p.hover)))
                                        .when(!enabled, |d| d.opacity(0.45))
                                        .on_click(move |_, window, cx| {
                                            if !enabled {
                                                return;
                                            }
                                            if let Some(ps) = pop_c.upgrade() {
                                                ps.update(cx, |s, cx| s.dismiss(window, cx));
                                            }
                                            ent_c.update(cx, |this, cx| {
                                                on_act(this, window, cx);
                                            });
                                        })
                                        .child(
                                            Icon::new(icon)
                                                .size(px(12.5))
                                                .flex_shrink_0()
                                                .text_color(p.muted),
                                        )
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(p.text)
                                                .child(label),
                                        )
                                        .into_any_element()
                                };

                                items.push(make_item(
                                    "info-ga-commit",
                                    IconName::GitCommitHorizontal,
                                    if dirty > 0 {
                                        format!("Commit ({dirty} changed)…")
                                    } else {
                                        "Commit…".into()
                                    },
                                    dirty > 0 && !git_busy,
                                    Box::new(|this, w, cx| this.toggle_commit_panel(w, cx)),
                                ));
                                if can_one_click_ship {
                                    items.push(make_item(
                                        "info-ga-ship",
                                        IconName::Sparkles,
                                        "AI Commit, Push & PR".into(),
                                        !git_busy,
                                        Box::new(|this, w, cx| {
                                            this.run_one_click_ship(false, w, cx)
                                        }),
                                    ));
                                }
                                if st_has_remote {
                                    items.push(make_item(
                                        "info-ga-push",
                                        IconName::Upload,
                                        if st_ahead > 0 {
                                            format!("Push ↑{st_ahead}")
                                        } else {
                                            "Push branch".into()
                                        },
                                        push_actionable && !git_busy,
                                        Box::new(|this, _, cx| this.run_git_push(cx)),
                                    ));
                                    if !st_has_open_pr && (dirty > 0 || push_actionable) {
                                        items.push(make_item(
                                            "info-ga-pr",
                                            IconName::GitPullRequestCreate,
                                            "Create Pull Request…".into(),
                                            can_pr,
                                            Box::new(|this, w, cx| this.toggle_pr_panel(w, cx)),
                                        ));
                                    }
                                    if st_behind > 0 {
                                        items.push(make_item(
                                            "info-ga-pull",
                                            IconName::RefreshCw,
                                            format!("Pull ↓{st_behind}"),
                                            !git_busy,
                                            Box::new(|this, _, cx| this.run_git_pull(cx)),
                                        ));
                                    }
                                } else if github_ready {
                                    items.push(make_item(
                                        "info-ga-publish",
                                        IconName::CloudUpload,
                                        "Publish to GitHub…".into(),
                                        !git_busy,
                                        Box::new(|this, w, cx| this.toggle_publish_panel(w, cx)),
                                    ));
                                }
                                if !github_ready {
                                    items.push(make_item(
                                        "info-ga-setup",
                                        IconName::Wrench,
                                        "Set up Git & GitHub…".into(),
                                        !git_busy,
                                        Box::new(|this, w, cx| this.toggle_git_setup_panel(w, cx)),
                                    ));
                                }
                                if active_wt.is_some() {
                                    items.push(make_item(
                                        "info-ga-cleanup-wt",
                                        IconName::Archive,
                                        "Finish & clean up worktree".into(),
                                        !git_busy && !chat_busy,
                                        Box::new(|this, w, cx| {
                                            this.finish_and_cleanup_worktree_thread(w, cx);
                                        }),
                                    ));
                                }
                                items.push(make_item(
                                    "info-ga-refresh",
                                    IconName::RefreshCw,
                                    "Refresh Git & PR status".into(),
                                    !git_busy,
                                    Box::new(|this, _, cx| this.refresh_git(true, cx)),
                                ));

                                v_flex().w(px(206.0)).gap_0p5().children(items)
                            }),
                    ),
            )
            // Row 4: Changes  vs origin/...  +1,188  -169
            .child(
                h_flex()
                    .id("info-panel-changes-row")
                    .w_full()
                    .cursor_pointer()
                    .px_1p5()
                    .py(px(4.0))
                    .gap_2()
                    .items_center()
                    .justify_between()
                    .rounded(crate::design::radius::SM)
                    .when(diff_open, |d| d.bg(p.selected))
                    .hover(move |d| d.bg(p.hover))
                    .tooltip(move |w, cx| Tooltip::new(changes_tip.clone()).build(w, cx))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.toggle_diff_drawer(Some(DiffScope::WorkingTree), cx);
                    }))
                    .child(
                        h_flex()
                            .flex_1()
                            .min_w_0()
                            .items_center()
                            .gap_1p5()
                            .child(
                                Icon::new(IconName::FileDiff)
                                    .size(px(13.5))
                                    .flex_shrink_0()
                                    .text_color(if diff_open { p.text } else { p.muted }),
                            )
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .text_xs()
                                    .text_color(p.text.opacity(0.92))
                                    .child("Changes"),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_size(px(11.0))
                                    .text_color(p.muted)
                                    .truncate()
                                    .child(if dirty > 0 || has_diff_stats {
                                        vs_label
                                    } else {
                                        "Clean".into()
                                    }),
                            ),
                    )
                    .when(has_diff_stats, |row| {
                        row.child(
                            h_flex()
                                .flex_shrink_0()
                                .gap_1p5()
                                .text_size(px(11.0))
                                .font_weight(gpui_kit::FontWeight::MEDIUM)
                                .child(
                                    div()
                                        .text_color(p.good)
                                        .child(format!("+{}", format_comma_usize(added))),
                                )
                                .child(
                                    div()
                                        .text_color(p.bad)
                                        .child(format!("-{}", format_comma_usize(removed))),
                                ),
                        )
                    })
                    .when(!has_diff_stats && dirty > 0, |row| {
                        row.child(
                            div()
                                .flex_shrink_0()
                                .text_size(px(11.0))
                                .text_color(p.muted)
                                .child(format!("{dirty} file{}", if dirty == 1 { "" } else { "s" })),
                        )
                    }),
            )
    }

    /// Renders the PR title, `#number` link, and interactive CI checks popover inside Section 2
    /// (modeled directly on Screenshots 1 & 3).
    fn render_info_pr_row(
        &self,
        pr: &git::PullRequestInfo,
        snapshot: Option<&git::PrSnapshot>,
        active_watch: Option<&PrWatchRecord>,
        p: crate::theme::Palette,
        _is_dark: bool,
        cx: &mut Context<Self>,
    ) -> Div {
        let is_draft = pr.state.eq_ignore_ascii_case("DRAFT")
            || snapshot.is_some_and(|s| s.is_draft);
        let pr_icon_color = if is_draft { p.muted } else { p.good };
        let pr_url_title = pr.url.clone();
        let pr_url_num = pr.url.clone();
        let pr_url_pop = pr.url.clone();
        let pr_title = if pr.title.trim().is_empty() {
            format!("Pull request #{}", pr.number)
        } else {
            pr.title.clone()
        };
        let pr_num_label = format!("#{}", pr.number);

        // Compute CI pill visual state from snapshot (preferred) or active PR watch.
        let checks: Vec<git::PrCheckItem> = snapshot
            .map(|s| s.checks.clone())
            .unwrap_or_default();
        let total_checks = checks.len();
        let failing_n = checks.iter().filter(|c| c.state.is_failing()).count();
        let running_n = checks.iter().filter(|c| c.state.is_pending()).count();
        let passing_n = checks.iter().filter(|c| c.state.is_passing()).count();

        let (pill_icon, pill_label, pill_color) = if failing_n > 0 {
            (
                IconName::CircleX,
                format!("{failing_n} failing"),
                p.bad,
            )
        } else if running_n > 0 {
            (
                IconName::CircleDot,
                format!("{running_n} running"),
                p.warn,
            )
        } else if total_checks > 0 {
            (
                IconName::CircleCheck,
                format!("{passing_n}/{total_checks} passed"),
                p.good,
            )
        } else if let Some(w) = active_watch {
            (IconName::Eye, w.badge_label().to_string(), p.accent)
        } else {
            (IconName::CircleDot, "Checks".into(), p.muted)
        };

        let (pop_heading, pop_subtitle) = if failing_n > 0 {
            (
                "Some checks failed".to_string(),
                format!("{failing_n} of {total_checks} failing"),
            )
        } else if running_n > 0 {
            (
                "Some checks haven't completed yet".to_string(),
                format!("{running_n} of {total_checks} running"),
            )
        } else if total_checks > 0 {
            (
                "All checks passed".to_string(),
                format!("{passing_n} of {total_checks} passed"),
            )
        } else {
            (
                "Pull request checks".to_string(),
                "No check runs reported yet".to_string(),
            )
        };

        let detail_link_color = p.info;
        let ent_pop = cx.entity().clone();
        let is_watching = active_watch.is_some();

        v_flex()
            .w_full()
            .px_1p5()
            .py(px(3.0))
            .gap_1()
            // Title line with green PR icon
            .child(
                h_flex()
                    .id("info-panel-pr-title")
                    .w_full()
                    .cursor_pointer()
                    .gap_2()
                    .items_start()
                    .rounded(crate::design::radius::SM)
                    .hover(move |d| d.bg(p.hover))
                    .tooltip(|w, cx| Tooltip::new("Open pull request on GitHub").build(w, cx))
                    .on_click(move |_, _, _| {
                        let _ = files::open_url(&pr_url_title);
                    })
                    .child(
                        div()
                            .pt(px(1.5))
                            .flex_shrink_0()
                            .child(
                                Icon::new(IconName::GitPullRequest)
                                    .size(px(13.5))
                                    .text_color(pr_icon_color),
                            ),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_xs()
                            .line_height(px(16.0))
                            .text_color(p.text.opacity(0.92))
                            .line_clamp(2)
                            .child(pr_title),
                    ),
            )
            // Subtitle line indented under icon: `#61` + interactive CI checks popover badge
            .child(
                h_flex()
                    .pl(px(21.5))
                    .gap_1p5()
                    .items_center()
                    .child(
                        div()
                            .id("info-panel-pr-num")
                            .cursor_pointer()
                            .text_size(px(11.0))
                            .text_color(p.muted)
                            .hover(move |d| d.text_color(p.text))
                            .on_click(move |_, _, _| {
                                let _ = files::open_url(&pr_url_num);
                            })
                            .child(pr_num_label),
                    )
                    .child(
                        Popover::new("info-panel-pr-checks-pop")
                            .anchor(Anchor::TopRight)
                            .arrow(false)
                            .trigger(InfoPrChecksTrigger {
                                icon: pill_icon,
                                label: pill_label.into(),
                                color: pill_color,
                                bg_color: pill_color.opacity(0.11),
                                hover_bg: pill_color.opacity(0.20),
                                border_color: pill_color.opacity(0.32),
                                tooltip: "View pull request CI checks".into(),
                                selected: false,
                            })
                            .content(move |_, _, cx| {
                                let pop_state = cx.entity().downgrade();
                                let ent_watch = ent_pop.clone();
                                let ent_refresh = ent_pop.clone();
                                let url_gh = pr_url_pop.clone();
                                let checks_list = checks.clone();

                                v_flex()
                                    .w(px(304.0))
                                    .gap_2()
                                    .child(
                                        v_flex()
                                            .gap_0p5()
                                            .child(
                                                div()
                                                    .text_sm()
                                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                    .text_color(p.text)
                                                    .child(pop_heading.clone()),
                                            )
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(p.muted)
                                                    .child(pop_subtitle.clone()),
                                            ),
                                    )
                                    .when(!checks_list.is_empty(), |col| {
                                        col.child(
                                            div()
                                                .id("info-pr-checks-scroll")
                                                .max_h(px(220.0))
                                                .overflow_y_scroll()
                                                .child(v_flex().gap_1().children(
                                                    checks_list.iter().enumerate().map(|(i, c)| {
                                                        let (c_icon, c_color, c_state) =
                                                            match c.state {
                                                                PrCheckState::Passing => (
                                                                    IconName::CircleCheck,
                                                                    p.good,
                                                                    "Passed",
                                                                ),
                                                                PrCheckState::Pending => (
                                                                    IconName::CircleDot,
                                                                    p.warn,
                                                                    "Running",
                                                                ),
                                                                PrCheckState::Failing => (
                                                                    IconName::CircleX,
                                                                    p.bad,
                                                                    "Failed",
                                                                ),
                                                                PrCheckState::Cancelled => (
                                                                    IconName::CircleX,
                                                                    p.muted,
                                                                    "Cancelled",
                                                                ),
                                                                PrCheckState::Skipped => (
                                                                    IconName::CircleDot,
                                                                    p.muted,
                                                                    "Skipped",
                                                                ),
                                                                PrCheckState::Neutral => (
                                                                    IconName::CircleCheck,
                                                                    p.muted,
                                                                    "Neutral",
                                                                ),
                                                            };
                                                        let detail_url = c.detail_url.clone();
                                                        h_flex()
                                                            .w_full()
                                                            .py(px(2.0))
                                                            .gap_2()
                                                            .items_center()
                                                            .justify_between()
                                                            .child(
                                                                h_flex()
                                                                    .flex_1()
                                                                    .min_w_0()
                                                                    .gap_1p5()
                                                                    .items_center()
                                                                    .child(
                                                                        Icon::new(c_icon)
                                                                            .size(px(12.5))
                                                                            .flex_shrink_0()
                                                                            .text_color(c_color),
                                                                    )
                                                                    .child(
                                                                        div()
                                                                            .flex_1()
                                                                            .min_w_0()
                                                                            .text_xs()
                                                                            .text_color(p.text)
                                                                            .truncate()
                                                                            .child(c.name.clone()),
                                                                    ),
                                                            )
                                                            .child(
                                                                h_flex()
                                                                    .flex_shrink_0()
                                                                    .gap_2()
                                                                    .items_center()
                                                                    .child(
                                                                        div()
                                                                            .text_xs()
                                                                            .text_color(p.muted)
                                                                            .child(c_state),
                                                                    )
                                                                    .when_some(
                                                                        detail_url,
                                                                        |r, url| {
                                                                            r.child(
                                                                                div()
                                                                                    .id((
                                                                                        "info-pr-check-det",
                                                                                        i,
                                                                                    ))
                                                                                    .cursor_pointer()
                                                                                    .text_xs()
                                                                                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                                                                                    .text_color(detail_link_color)
                                                                                    .hover(|d| d.underline())
                                                                                    .on_click(move |_, _, _| {
                                                                                        let _ = files::open_url(&url);
                                                                                    })
                                                                                    .child("Details"),
                                                                            )
                                                                        },
                                                                    ),
                                                            )
                                                    }),
                                                )),
                                        )
                                    })
                                    .child(
                                        h_flex()
                                            .pt_1p5()
                                            .border_t_1()
                                            .border_color(p.line.opacity(0.7))
                                            .justify_between()
                                            .items_center()
                                            .gap_1()
                                            .child(
                                                Button::new("info-pr-pop-watch")
                                                    .ghost()
                                                    .xsmall()
                                                    .icon(IconName::Eye)
                                                    .label(if is_watching {
                                                        "PR Watch"
                                                    } else {
                                                        "Watch PR"
                                                    })
                                                    .on_click(move |_, window, cx| {
                                                        if let Some(ps) = pop_state.upgrade() {
                                                            ps.update(cx, |s, cx| {
                                                                s.dismiss(window, cx)
                                                            });
                                                        }
                                                        ent_watch.update(cx, |this, cx| {
                                                            this.toggle_pr_watch_panel(cx);
                                                        });
                                                    }),
                                            )
                                            .child(
                                                h_flex()
                                                    .gap_1()
                                                    .items_center()
                                                    .child(
                                                        Button::new("info-pr-pop-refresh")
                                                            .ghost()
                                                            .xsmall()
                                                            .icon(IconName::RefreshCw)
                                                            .tooltip("Refresh CI checks")
                                                            .on_click(move |_, _, cx| {
                                                                ent_refresh.update(
                                                                    cx,
                                                                    |this, cx| {
                                                                        this.refresh_pr_snapshot(
                                                                            cx,
                                                                        );
                                                                    },
                                                                );
                                                            }),
                                                    )
                                                    .child(
                                                        Button::new("info-pr-pop-open")
                                                            .ghost()
                                                            .xsmall()
                                                            .label("GitHub ↗")
                                                            .on_click(move |_, _, _| {
                                                                let _ = files::open_url(&url_gh);
                                                            }),
                                                    ),
                                            ),
                                    )
                            }),
                    ),
            )
    }

    /// Section 3: Shared Tasks checklist (`Tasks  2/4 >` + active task or `All done`, expandable).
    fn render_info_tasks_section(
        &self,
        p: crate::theme::Palette,
        cx: &mut Context<Self>,
    ) -> Div {
        let total = self.tasks.len();
        let done = self
            .tasks
            .iter()
            .filter(|t| t.status == TaskStatus::Done)
            .count();
        let all_done = total > 0 && done == total;
        let expanded = self.tasks_expanded;
        let active_task = self
            .tasks
            .iter()
            .find(|t| t.status == TaskStatus::InProgress)
            .or_else(|| self.tasks.iter().find(|t| t.status == TaskStatus::Pending));

        v_flex()
            .w_full()
            .px_2p5()
            .py_2p5()
            .gap_1p5()
            .child(
                h_flex()
                    .id("info-panel-tasks-toggle")
                    .w_full()
                    .cursor_pointer()
                    .px_1p5()
                    .py(px(2.0))
                    .items_center()
                    .justify_between()
                    .rounded(crate::design::radius::SM)
                    .hover(move |d| d.bg(p.hover))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.tasks_expanded = !this.tasks_expanded;
                        cx.notify();
                    }))
                    .child(div().text_xs().text_color(p.muted).child("Tasks"))
                    .child(
                        h_flex()
                            .gap_1()
                            .items_center()
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                                    .text_color(if all_done { p.good } else { p.muted })
                                    .child(format!("{done}/{total}")),
                            )
                            .child(
                                Icon::new(if expanded {
                                    IconName::ChevronDown
                                } else {
                                    IconName::ChevronRight
                                })
                                .size(px(11.5))
                                .text_color(p.muted),
                            ),
                    ),
            )
            .when(!expanded, |col| {
                col.child(if all_done {
                    div()
                        .px_1p5()
                        .text_xs()
                        .text_color(p.muted)
                        .child("All done")
                        .into_any_element()
                } else if let Some(task) = active_task {
                    let is_active = task.status == TaskStatus::InProgress;
                    h_flex()
                        .px_1p5()
                        .gap_2()
                        .items_center()
                        .child(
                            Icon::new(IconName::CircleDot)
                                .size(px(12.5))
                                .flex_shrink_0()
                                .text_color(if is_active { p.accent } else { p.muted }),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_xs()
                                .text_color(p.text.opacity(0.92))
                                .truncate()
                                .child(task.title.clone()),
                        )
                        .into_any_element()
                } else {
                    div()
                        .px_1p5()
                        .text_xs()
                        .text_color(p.muted)
                        .child("No active tasks")
                        .into_any_element()
                })
            })
            .when(expanded, |col| {
                col.child(
                    v_flex()
                        .px_1p5()
                        .gap_1()
                        .children(self.tasks.iter().map(|item| {
                            let (glyph, glyph_color, title_color) = match item.status {
                                TaskStatus::Done => ("✓", p.good, p.muted),
                                TaskStatus::InProgress => ("●", p.accent, p.text),
                                TaskStatus::Blocked => ("!", p.warn, p.warn),
                                TaskStatus::Pending => {
                                    ("○", p.muted.opacity(0.75), p.text.opacity(0.85))
                                }
                            };
                            h_flex()
                                .w_full()
                                .gap_1p5()
                                .items_start()
                                .child(
                                    div()
                                        .w(px(12.0))
                                        .flex_shrink_0()
                                        .text_xs()
                                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                        .text_color(glyph_color)
                                        .child(glyph),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .text_xs()
                                        .when(item.status == TaskStatus::InProgress, |d| {
                                            d.font_weight(gpui_kit::FontWeight::MEDIUM)
                                        })
                                        .text_color(title_color)
                                        .child(item.title.clone()),
                                )
                        })),
                )
            })
    }

    /// Section 4: Subscription rate-limit quota bars (matching Screenshot 2) or Local model runtime
    /// status when using a local model.
    fn render_info_limits_or_model_section(
        &self,
        p: crate::theme::Palette,
        is_dark: bool,
        cx: &mut Context<Self>,
    ) -> Option<Div> {
        let neutral_fill = bar_neutral_fill(is_dark);

        if let Some(provider) = self.engine.subscription() {
            let usage_opt = self.provider_usage.get(&provider);
            let loading = self.provider_usage_loading.contains(&provider);
            let now_unix = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0);

            let mut rows: Vec<(String, superviser_core::providers::UsageWindow)> = Vec::new();
            if let Some(u) = usage_opt {
                if let Some(ref h) = u.five_hour {
                    rows.push(("5-hour limit".into(), h.clone()));
                }
                if let Some(ref w) = u.weekly {
                    rows.push(("Weekly limit".into(), w.clone()));
                }
                if rows.is_empty() {
                    for extra in &u.extra_windows {
                        rows.push((extra.label.clone(), extra.clone()));
                    }
                }
            }

            if !rows.is_empty() {
                return Some(
                    v_flex()
                        .w_full()
                        .px_2p5()
                        .py_2p5()
                        .gap_1p5()
                        .children(rows.into_iter().enumerate().map(|(i, (label, win))| {
                            let pct = win.remaining_rounded();
                            let ratio = if win.remaining_pct.is_finite() {
                                (win.remaining_pct / 100.0).clamp(0.0, 1.0)
                            } else {
                                0.0
                            };
                            let fill = if pct <= 10 {
                                p.bad
                            } else if pct <= 25 {
                                p.warn
                            } else {
                                neutral_fill
                            };
                            let reset_str = win
                                .format_reset(now_unix)
                                .map(|r| format!(" · {r}"))
                                .unwrap_or_default();
                            let tip = format!("{label}: {pct}% remaining{reset_str} · Click to refresh");
                            h_flex()
                                .id(("info-limit-row", i))
                                .w_full()
                                .cursor_pointer()
                                .px_1p5()
                                .py(px(2.5))
                                .gap_2()
                                .items_center()
                                .rounded(crate::design::radius::SM)
                                .hover(move |d| d.bg(p.hover))
                                .tooltip(move |w, cx| Tooltip::new(tip.clone()).build(w, cx))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.refresh_provider_usage(provider, true, cx);
                                }))
                                .child(
                                    div()
                                        .w(px(98.0))
                                        .flex_shrink_0()
                                        .text_xs()
                                        .text_color(p.muted)
                                        .truncate()
                                        .child(label),
                                )
                                .child(render_slim_bar(ratio, fill, p.chip))
                                .child(
                                    div()
                                        .w(px(34.0))
                                        .flex_shrink_0()
                                        .text_right()
                                        .text_xs()
                                        .text_color(p.text.opacity(0.9))
                                        .child(format!("{pct}%")),
                                )
                        })),
                );
            }

            let status_text = if loading {
                "Checking…"
            } else {
                "Unavailable"
            };
            let tip = usage_opt
                .and_then(|u| u.note.clone())
                .unwrap_or_else(|| {
                    format!(
                        "{} quota limits unavailable · Click to refresh",
                        provider.label()
                    )
                });
            return Some(
                v_flex().w_full().px_2p5().py_2p5().child(
                    h_flex()
                        .id("info-panel-limits-unavailable")
                        .w_full()
                        .cursor_pointer()
                        .px_1p5()
                        .py(px(3.0))
                        .items_center()
                        .justify_between()
                        .rounded(crate::design::radius::SM)
                        .hover(move |d| d.bg(p.hover))
                        .tooltip(move |w, cx| Tooltip::new(tip.clone()).build(w, cx))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.refresh_provider_usage(provider, true, cx);
                        }))
                        .child(div().text_xs().text_color(p.muted).child("Limits"))
                        .child(div().text_xs().text_color(p.muted).child(status_text)),
                ),
            );
        }

        // Local engine: show active model status + optional speed + quick unload button.
        let model_id = self.selected_model.clone()?;
        let model_name = self.model_name(&model_id);
        let loaded = self.backend.app.models();
        let state_info = loaded.iter().find(|m| m.id == model_id).map(|m| &m.state);
        let (dot_color, state_label, is_running) = match state_info {
            Some(LoadState::Running { .. }) => (p.good, "Loaded", true),
            Some(LoadState::Loading { .. }) => (p.accent, "Loading…", false),
            Some(LoadState::Failed { .. }) => (p.bad, "Failed", false),
            None => (p.muted.opacity(0.6), "Idle", false),
        };
        let speed_label = self
            .last_turn_metrics
            .as_ref()
            .and_then(|m| m.tokens_per_sec())
            .map(|tps| format!("{tps:.1} tok/s"));
        let right_label = speed_label.unwrap_or_else(|| state_label.to_string());
        let unload_id = model_id.clone();
        let unload_tip = format!("Unload {model_name} to free memory");

        Some(
            v_flex().w_full().px_2p5().py_2p5().child(
                h_flex()
                    .w_full()
                    .px_1p5()
                    .py(px(3.0))
                    .gap_2()
                    .items_center()
                    .justify_between()
                    .child(
                        h_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_1p5()
                            .items_center()
                            .child(
                                div()
                                    .size(px(6.5))
                                    .flex_shrink_0()
                                    .rounded_full()
                                    .bg(dot_color),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_xs()
                                    .text_color(p.text.opacity(0.9))
                                    .truncate()
                                    .child(model_name),
                            ),
                    )
                    .child(
                        h_flex()
                            .flex_shrink_0()
                            .gap_1()
                            .items_center()
                            .child(
                                div()
                                    .text_size(px(11.0))
                                    .text_color(p.muted)
                                    .child(right_label),
                            )
                            .when(is_running, |row| {
                                row.child(
                                    Button::new("info-panel-unload-model")
                                        .ghost()
                                        .xsmall()
                                        .icon(IconName::Eject)
                                        .tooltip(unload_tip)
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            if this.busy {
                                                this.stop_current(cx);
                                            }
                                            this.backend
                                                .spawn_unload_model(Some(unload_id.clone()));
                                        })),
                                )
                            }),
                    ),
            ),
        )
    }

    /// Section 5: Context window bar (`Context  ━━━────  313k / 1m`) with clickable breakdown popover.
    fn render_info_context_section(
        &self,
        bd: &ContextBreakdown,
        p: crate::theme::Palette,
        is_dark: bool,
        cx: &mut Context<Self>,
    ) -> Div {
        let ratio = if bd.size > 0 {
            (bd.used as f64 / bd.size as f64).clamp(0.0, 1.0) as f32
        } else {
            0.0
        };
        let pct = (ratio * 100.0).round() as u64;
        let fill = if ratio >= 0.85 {
            p.bad
        } else if ratio >= 0.65 {
            p.warn
        } else {
            bar_neutral_fill(is_dark)
        };
        let value_label = format!(
            "{} / {}",
            format_compact_tokens(bd.used),
            format_compact_tokens(bd.size)
        );
        let tip = format!(
            "Context window: {value_label} ({pct}%) · Click for breakdown"
        );

        let bd_snap = bd.clone();
        let selected_is_running = self.selected_model.as_deref().is_some_and(|mid| {
            self.backend
                .app
                .models()
                .iter()
                .any(|m| m.id == mid && matches!(m.state, LoadState::Running { .. }))
        });
        let show_export = self.engine == ChatEngine::Builtin
            && self.active_session.is_some()
            && !self.blocks.is_empty();
        let show_compact = show_export && selected_is_running && bd.used > 0;
        let busy_now = self.busy;
        let compacting = self.compacting;
        let ent = cx.entity().clone();

        v_flex().w_full().px_2p5().py_2().child(
            Popover::new("info-panel-context-pop")
                .anchor(Anchor::BottomRight)
                .arrow(false)
                .trigger(InfoContextRowTrigger {
                    ratio,
                    value_label: value_label.into(),
                    fill,
                    track: p.chip,
                    muted: p.muted,
                    text: p.text,
                    hover_bg: p.hover,
                    tooltip: tip.into(),
                    selected: false,
                })
                .content(move |_, _, cx| {
                    let pop_state = cx.entity().downgrade();
                    let pop_state_e = pop_state.clone();
                    let ent_c = ent.clone();
                    let ent_e = ent.clone();
                    let kv_hit = if bd_snap.prompt_tokens > 0 && bd_snap.cached_tokens > 0 {
                        Some(
                            ((bd_snap.cached_tokens as f64 / bd_snap.prompt_tokens as f64) * 100.0)
                                .round()
                                .clamp(0.0, 100.0) as u64,
                        )
                    } else {
                        None
                    };
                    let row = |k: &'static str, v: String| {
                        h_flex()
                            .w_full()
                            .justify_between()
                            .items_center()
                            .child(div().text_xs().text_color(p.muted).child(k))
                            .child(div().text_xs().text_color(p.text).child(v))
                    };
                    v_flex()
                        .w(px(236.0))
                        .gap_1p5()
                        .child(
                            h_flex()
                                .justify_between()
                                .items_center()
                                .child(
                                    div()
                                        .text_xs()
                                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                        .text_color(p.text)
                                        .child("Context window"),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(p.muted)
                                        .child(format!("{pct}% used")),
                                ),
                        )
                        .child(row("Input", format_tokens(bd_snap.input_tokens)))
                        .when(bd_snap.image_tokens > 0, |col| {
                            col.child(row(
                                "Images",
                                format!(
                                    "{} ({})",
                                    format_tokens(bd_snap.image_tokens),
                                    bd_snap.image_count
                                ),
                            ))
                        })
                        .child(row("Output", format_tokens(bd_snap.output_tokens)))
                        .when(bd_snap.thinking_tokens > 0, |col| {
                            col.child(row("Thinking", format_tokens(bd_snap.thinking_tokens)))
                        })
                        .when_some(kv_hit, |col, hit| {
                            col.child(row("Prompt cache hit", format!("{hit}%")))
                        })
                        .when(show_export || show_compact, |col| {
                            col.child(
                                h_flex()
                                    .pt_1p5()
                                    .gap_1()
                                    .border_t_1()
                                    .border_color(p.line.opacity(0.7))
                                    .justify_end()
                                    .when(show_export, |row| {
                                        row.child(
                                            Button::new("info-ctx-export-btn")
                                                .xsmall()
                                                .ghost()
                                                .label("Export")
                                                .tooltip("Export secret-masked Markdown transcript into exports/ (/export)")
                                                .on_click(move |_, window, cx| {
                                                    if let Some(ps) = pop_state_e.upgrade() {
                                                        ps.update(cx, |s, cx| s.dismiss(window, cx));
                                                    }
                                                    ent_e.update(cx, |this, cx| {
                                                        this.export_current_chat(
                                                            superviser_backend::agent::ChatExportFormat::Markdown,
                                                            None,
                                                            cx,
                                                        );
                                                    });
                                                }),
                                        )
                                    })
                                    .when(show_compact, |row| {
                                        row.child(
                                            Button::new("info-ctx-compact-btn")
                                                .xsmall()
                                                .disabled(compacting)
                                                .label(if compacting {
                                                    "Compacting…"
                                                } else if busy_now {
                                                    "Queue compact"
                                                } else {
                                                    "Compact chat"
                                                })
                                                .on_click(move |_, window, cx| {
                                                    if let Some(ps) = pop_state.upgrade() {
                                                        ps.update(cx, |s, cx| s.dismiss(window, cx));
                                                    }
                                                    ent_c.update(cx, |this, cx| {
                                                        this.compact_current_chat(window, cx);
                                                    });
                                                }),
                                        )
                                    }),
                            )
                        })
                }),
        )
    }

    /// Section 6: Live host CPU, Memory, and Disk utilization bars (matching Screenshots 1 & 2).
    fn render_info_resources_section(
        &self,
        m: &superviser_core::hardware::SystemMetrics,
        p: crate::theme::Palette,
        is_dark: bool,
    ) -> Div {
        let neutral = bar_neutral_fill(is_dark);
        let fill_for = |ratio: f32| {
            if ratio >= 0.92 {
                p.bad
            } else if ratio >= 0.80 {
                p.warn
            } else {
                neutral
            }
        };

        let cpu_ratio = (m.cpu_percent / 100.0).clamp(0.0, 1.0);
        let cpu_label = format!("{}%", m.cpu_percent.round().clamp(0.0, 100.0) as u32);

        let mem_ratio = if m.memory_total > 0 {
            (m.memory_used as f64 / m.memory_total as f64).clamp(0.0, 1.0) as f32
        } else {
            0.0
        };
        let mem_label = format_storage_pair(m.memory_used, m.memory_total);

        let disk_ratio = if m.disk_total > 0 {
            (m.disk_used as f64 / m.disk_total as f64).clamp(0.0, 1.0) as f32
        } else {
            0.0
        };
        let disk_label = format_storage_pair(m.disk_used, m.disk_total);

        let metric_row = |label: &'static str, ratio: f32, value: String| {
            h_flex()
                .w_full()
                .px_1p5()
                .py(px(2.0))
                .gap_2()
                .items_center()
                .child(
                    div()
                        .w(px(50.0))
                        .flex_shrink_0()
                        .text_xs()
                        .text_color(p.muted)
                        .child(label),
                )
                .child(render_slim_bar(ratio, fill_for(ratio), p.chip))
                .child(
                    div()
                        .flex_shrink_0()
                        .text_right()
                        .text_size(px(11.0))
                        .text_color(p.text.opacity(0.88))
                        .child(value),
                )
        };

        v_flex()
            .w_full()
            .px_2p5()
            .py_2p5()
            .gap_1()
            .child(metric_row("CPU", cpu_ratio, cpu_label))
            .when_some(m.gpu_percent, |col, gpu| {
                let gpu_ratio = (gpu / 100.0).clamp(0.0, 1.0);
                let gpu_label = format!("{}%", gpu.round().clamp(0.0, 100.0) as u32);
                col.child(metric_row("GPU", gpu_ratio, gpu_label))
            })
            .when(m.memory_total > 0, |col| {
                col.child(metric_row("Memory", mem_ratio, mem_label))
            })
            .when(m.disk_total > 0, |col| {
                col.child(metric_row("Disk", disk_ratio, disk_label))
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_commas_compact_tokens_and_storage_pairs() {
        assert_eq!(format_comma_usize(0), "0");
        assert_eq!(format_comma_usize(999), "999");
        assert_eq!(format_comma_usize(1_188), "1,188");
        assert_eq!(format_comma_usize(1_234_567), "1,234,567");

        assert_eq!(format_compact_tokens(0), "0");
        assert_eq!(format_compact_tokens(850), "850");
        assert_eq!(format_compact_tokens(12_400), "12.4k");
        assert_eq!(format_compact_tokens(64_000), "64k");
        assert_eq!(format_compact_tokens(313_200), "313k");
        assert_eq!(format_compact_tokens(1_000_000), "1m");
        assert_eq!(format_compact_tokens(1_048_576), "1m");

        let gib = 1024u64 * 1024 * 1024;
        let tib = gib * 1024;
        assert_eq!(
            format_storage_pair((34.9 * gib as f64) as u64, 64 * gib),
            "34.9 GB / 64.0 GB"
        );
        assert_eq!(
            format_storage_pair(210 * gib, 929 * gib),
            "210 GB / 929 GB"
        );
        assert_eq!(
            format_storage_pair((1.74 * tib as f64) as u64, (1.81 * tib as f64) as u64),
            "1.74 TB / 1.81 TB"
        );
    }

    #[test]
    fn responsive_fit_threshold_respects_sidebar_and_drawers() {
        // Default 1080px window: 1080 - 288 = 792 < 920 -> hidden
        assert!(!info_panel_fits_width(1080.0, 288.0, 0.0));
        // Wide window without drawers: 1280 - 288 = 992 >= 920 -> visible
        assert!(info_panel_fits_width(1280.0, 288.0, 0.0));
        // Laptop 1440px with 380px diff drawer: 1440 - 288 - 380 = 772 < 920 -> hidden
        assert!(!info_panel_fits_width(1440.0, 288.0, 380.0));
        // Ultrawide 1680px with 380px diff drawer: 1680 - 288 - 380 = 1012 >= 920 -> visible
        assert!(info_panel_fits_width(1680.0, 288.0, 380.0));
    }
}
