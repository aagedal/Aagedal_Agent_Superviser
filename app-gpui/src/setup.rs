//! Guided Setup wired to the real `superviser-backend` runtime:
//! choose Chat mode or Server mode, pick/download a model, pick a project folder (Chat mode only),
//! optionally enable the judge, and start chatting or serving.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Instant;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::scroll::ScrollableElement;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::tag::Tag;
use gpui_kit::component::theme::{ActiveTheme, ThemeMode};
use gpui_kit::component::{Disableable, Icon, Sizable, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    App, AppContext as _, Context, Entity, FocusHandle, Focusable, InteractiveElement,
    IntoElement, KeyDownEvent, ParentElement, Render, ScrollHandle, StatefulInteractiveElement,
    Styled, Subscription, Window, div, point, px,
};
use superviser_backend::{AppEvent, AppMode, DownloadEvent, JUDGE_DOWNLOAD};
use superviser_core::catalog::Role;
use superviser_core::installed;

use crate::backend::{Backend, MutexExt};
use crate::download_meter::DownloadMeter;
use crate::settings::SettingsTab;
use crate::theme::{gib, palette, whole_gib};
use crate::windows::{
    AppGlobals, choose_folder, open_chat_and_close_setup, open_folder_in_file_manager,
    open_settings_and_close_setup, switch_mode,
};
use crate::{Dismiss, NextStep, PrevStep, SelectStep1, SelectStep2, SelectStep3, SelectStep4};

fn is_chat_model_download(id: &str) -> bool {
    id != JUDGE_DOWNLOAD
        && !id.starts_with("knowledge:")
        && !id.starts_with("pack:")
        && !id.starts_with("speech:")
        && !id.contains('#')
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SetupStep {
    Mode,
    Model,
    Folder,
    Start,
}

impl SetupStep {
    fn for_mode(mode: AppMode) -> &'static [Self] {
        match mode {
            AppMode::Chat => &[Self::Mode, Self::Model, Self::Folder, Self::Start],
            AppMode::Server => &[Self::Mode, Self::Model, Self::Start],
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Mode => "Mode",
            Self::Model => "Model",
            Self::Folder => "Folder",
            Self::Start => "Start",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FinishTarget {
    Chat,
    ServerConnect,
    ServerStatus,
    Settings,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChecklistStatus {
    Done,
    InProgress,
    Pending,
}

struct ModeCardSpec {
    id: &'static str,
    btn_id: &'static str,
    icon: IconName,
    mode: AppMode,
    selected: bool,
    first_launch: bool,
    cta_label: &'static str,
    title: &'static str,
    subtitle: &'static str,
    bullets: &'static [&'static str],
}

pub struct SetupWindow {
    backend: Arc<Backend>,
    focus_handle: FocusHandle,
    step_focus_handles: [FocusHandle; 4],
    body_scroll: ScrollHandle,
    step: usize,
    judge_saving: bool,
    chosen_model: Option<String>,
    chosen_project: Option<String>,
    project_name_input: Entity<InputState>,
    pending_core_folder_warning: Option<(std::path::PathBuf, String)>,
    _project_name_sub: Subscription,
    downloads: HashMap<String, (DownloadEvent, DownloadMeter)>,
    cancelling_downloads: HashSet<String>,
    /// Downloads asked to pause whose paused event hasn't arrived yet.
    pausing_downloads: HashSet<String>,
    last_progress_notify: Instant,
    progress_notify_pending: bool,
    error: Option<String>,
}

impl Focusable for SetupWindow {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl SetupWindow {
    pub fn new(backend: Arc<Backend>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let focus_handle = cx.focus_handle();
        let step_focus_handles = [
            cx.focus_handle(),
            cx.focus_handle(),
            cx.focus_handle(),
            cx.focus_handle(),
        ];
        focus_handle.focus(window, cx);

        let project_name_input = cx.new(|cx| {
            let mut s = InputState::new(window, cx).placeholder("e.g. my-project");
            s.set_value("my-project", window, cx);
            s
        });
        let project_name_sub = cx.subscribe_in(
            &project_name_input,
            window,
            |this, _, event: &InputEvent, window, cx| match event {
                InputEvent::Change => {
                    this.error = None;
                    cx.notify();
                }
                InputEvent::PressEnter { secondary: false, .. } => {
                    this.create_developer_project(cx);
                }
                InputEvent::PressEnter { secondary: true, .. } => {
                    if !this.backend.app.mode_chosen() {
                        this.try_quick_start(window, cx);
                    } else {
                        this.advance_or_finish(window, cx);
                    }
                }
                _ => {}
            },
        );

        let mut downloads = HashMap::new();
        for dl in backend.app.active_downloads() {
            let meter = DownloadMeter::new(dl.done);
            downloads.insert(dl.id.clone(), (dl, meter));
        }

        let initial_step = if backend.app.mode_chosen() {
            let mode = backend.app.mode();
            let steps = SetupStep::for_mode(mode);
            let has_model = backend
                .app
                .installed()
                .iter()
                .any(|m| backend.app.fit(&m.model).is_some())
                || downloads.keys().any(|id| is_chat_model_download(id));
            let has_project = !backend.app.settings.lock_or_recover().projects.is_empty();
            let target = if !has_model {
                SetupStep::Model
            } else if mode == AppMode::Chat && !has_project {
                SetupStep::Folder
            } else {
                SetupStep::Start
            };
            steps.iter().position(|&s| s == target).unwrap_or(0)
        } else {
            0
        };

        let mut rx = backend.app.bus.subscribe_filtered(
            superviser_backend::EventMask::DOWNLOAD
                | superviser_backend::EventMask::LOAD_PROGRESS
                | superviser_backend::EventMask::MODE
                | superviser_backend::EventMask::DISCOVERY
                | superviser_backend::EventMask::PROJECTS
                | superviser_backend::EventMask::STATUS
                | superviser_backend::EventMask::JUDGE
                | superviser_backend::EventMask::REASONING,
        );
        cx.spawn(async move |this, cx| {
            while let Some(event) = rx.recv().await {
                if this
                    .update(cx, |this, cx| match event.as_ref() {
                    AppEvent::Download(dl) => {
                        let dl = dl.clone();
                        let terminal = dl.finished || dl.error.is_some();
                        if dl.paused || terminal {
                            this.pausing_downloads.remove(&dl.id);
                        }
                        if terminal {
                            this.downloads.remove(&dl.id);
                            this.cancelling_downloads.remove(&dl.id);
                            if let Some(err) = dl.error {
                                this.error = Some(format!("{}: {err}", dl.name));
                            } else if is_chat_model_download(&dl.id) && this.chosen_model.is_none()
                            {
                                this.chosen_model = Some(dl.id);
                            }
                            this.last_progress_notify = Instant::now();
                            this.progress_notify_pending = false;
                            cx.notify();
                        } else {
                            let mut meter = this
                                .downloads
                                .remove(&dl.id)
                                .map(|(_, m)| m)
                                .unwrap_or_else(|| DownloadMeter::new(dl.done));
                            meter.record(dl.done);
                            this.downloads.insert(dl.id.clone(), (dl, meter));
                            this.schedule_progress_notify(cx);
                        }
                    }
                    AppEvent::LoadProgress { .. } => {
                        this.schedule_progress_notify(cx);
                    }
                    AppEvent::Mode(_) => {
                        this.clamp_step();
                        cx.notify();
                    }
                    AppEvent::Discovery
                    | AppEvent::Projects
                    | AppEvent::Status(_)
                    | AppEvent::Judge
                    | AppEvent::Reasoning => {
                        cx.notify();
                    }
                    _ => {}
                })
                .is_err()
                {
                    break;
                }
            }
        })
        .detach();

        Self {
            backend,
            focus_handle,
            step_focus_handles,
            body_scroll: ScrollHandle::new(),
            step: initial_step,
            judge_saving: false,
            chosen_model: None,
            chosen_project: None,
            project_name_input,
            pending_core_folder_warning: None,
            _project_name_sub: project_name_sub,
            downloads,
            cancelling_downloads: HashSet::new(),
            pausing_downloads: HashSet::new(),
            last_progress_notify: Instant::now(),
            progress_notify_pending: false,
            error: None,
        }
    }

    fn schedule_progress_notify(&mut self, cx: &mut Context<Self>) {
        if self.last_progress_notify.elapsed().as_millis() >= 100 {
            self.last_progress_notify = Instant::now();
            self.progress_notify_pending = false;
            cx.notify();
        } else if !self.progress_notify_pending {
            self.progress_notify_pending = true;
            let (tx, rx) = tokio::sync::oneshot::channel();
            self.backend.tokio.spawn(async move {
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                let _ = tx.send(());
            });
            cx.spawn(async move |this, cx| {
                if rx.await.is_ok() {
                    let _ = this.update(cx, |this, cx| {
                        this.last_progress_notify = Instant::now();
                        this.progress_notify_pending = false;
                        cx.notify();
                    });
                }
            })
            .detach();
        }
    }

    fn create_developer_project(&mut self, cx: &mut Context<Self>) {
        let name = self.project_name_input.read(cx).value().trim().to_string();
        match self.backend.app.create_project_in_developer(&name) {
            Ok(proj) => {
                cx.global::<AppGlobals>().refresh_tray();
                self.chosen_project = Some(proj.id);
                self.pending_core_folder_warning = None;
                self.error = None;
                cx.notify();
            }
            Err(e) => {
                self.error = Some(format!("Couldn't create project folder: {e:#}"));
                cx.notify();
            }
        }
    }

    fn choose_existing_folder(&mut self, cx: &mut Context<Self>) {
        let entity = cx.entity().downgrade();
        choose_folder(
            "Choose an existing project folder",
            move |folder, cx| {
                if let Some(warning) = superviser_core::project::core_folder_warning(&folder) {
                    let _ = entity.update(cx, |this, cx| {
                        this.pending_core_folder_warning = Some((folder, warning));
                        this.error = None;
                        cx.notify();
                    });
                    return;
                }
                let _ = entity.update(cx, |this, cx| {
                    this.confirm_folder(folder, cx);
                });
            },
            cx,
        );
    }

    fn confirm_folder(&mut self, folder: std::path::PathBuf, cx: &mut Context<Self>) {
        let res = self.backend.app.project_for_folder(&folder);
        cx.global::<AppGlobals>().refresh_tray();
        match res {
            Ok(proj) => {
                self.chosen_project = Some(proj.id);
                self.pending_core_folder_warning = None;
                self.error = None;
                cx.notify();
            }
            Err(e) => {
                self.error = Some(format!("Couldn't add folder: {e:#}"));
                cx.notify();
            }
        }
    }

    fn render_core_folder_warning_card(
        &self,
        id_prefix: &'static str,
        p: crate::theme::Palette,
        cx: &mut Context<Self>,
    ) -> Option<impl IntoElement> {
        let (folder, warning) = self.pending_core_folder_warning.clone()?;
        let folder_confirm = folder.clone();
        Some(
            v_flex()
                .p_3()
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
                                .gap_1()
                                .child(
                                    div()
                                        .text_xs()
                                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                        .text_color(p.text)
                                        .child(format!("Core folder selected: {}", folder.display())),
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
                            Button::new(gpui_kit::SharedString::from(format!(
                                "{id_prefix}-cancel"
                            )))
                            .ghost()
                            .xsmall()
                            .label("Cancel")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.pending_core_folder_warning = None;
                                cx.notify();
                            })),
                        )
                        .child(
                            Button::new(gpui_kit::SharedString::from(format!(
                                "{id_prefix}-pick-other"
                            )))
                            .ghost()
                            .xsmall()
                            .label("Pick another folder…")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.choose_existing_folder(cx);
                            })),
                        )
                        .child(
                            Button::new(gpui_kit::SharedString::from(format!(
                                "{id_prefix}-use-anyway"
                            )))
                            .danger()
                            .xsmall()
                            .label("Use anyway")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.confirm_folder(folder_confirm.clone(), cx);
                            })),
                        ),
                ),
        )
    }

    fn resolved_project(&self) -> Option<superviser_core::project::Project> {
        let projects = self.backend.app.settings.lock_or_recover().projects.clone();
        self.chosen_project
            .as_deref()
            .and_then(|id| projects.iter().find(|pr| pr.id == id).cloned())
            .or_else(|| projects.first().cloned())
    }

    fn steps(&self) -> &'static [SetupStep] {
        SetupStep::for_mode(self.backend.app.mode())
    }

    fn clamp_step(&mut self) {
        let max = self.steps().len().saturating_sub(1);
        if self.step > max {
            self.step = max;
        }
    }

    fn go_to_step(&mut self, step: usize, cx: &mut Context<Self>) {
        let max = self.steps().len().saturating_sub(1);
        self.step = step.min(max);
        self.body_scroll.set_offset(point(px(0.0), px(0.0)));
        cx.notify();
    }

    fn choose_initial_mode(
        &mut self,
        chosen: AppMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.backend.app.mode_chosen() {
            return;
        }
        switch_mode(chosen, false, cx);

        let (setup_done, first_project_id) = {
            let s = self.backend.app.settings.lock_or_recover();
            (s.setup_done, s.projects.first().map(|pr| pr.id.clone()))
        };
        let has_model = self.resolved_model().is_some();
        let already_ready = setup_done
            || match chosen {
                AppMode::Chat => has_model && first_project_id.is_some(),
                AppMode::Server => has_model,
            };

        if already_ready {
            if !setup_done {
                {
                    let mut settings = self.backend.app.settings.lock_or_recover();
                    settings.setup_done = true;
                }
                if let Err(e) = self.backend.app.save_settings() {
                    tracing::warn!("saving setup_done: {e:#}");
                }
                cx.global::<AppGlobals>().refresh_tray();
            }
            match chosen {
                AppMode::Chat => open_chat_and_close_setup(first_project_id, cx),
                AppMode::Server => {
                    let tab = if has_model {
                        SettingsTab::Connect
                    } else {
                        SettingsTab::Models
                    };
                    open_settings_and_close_setup(Some(tab), cx);
                }
            }
        } else {
            window.set_window_title("Set Up Agent Superviser");
            self.go_to_step(1, cx);
        }
    }

    fn try_quick_start(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let ready = self.resolved_model();
        let has_downloading = self.downloads.keys().any(|id| is_chat_model_download(id));
        let model_ok = ready.is_some() || has_downloading;
        let proj_id = self.resolved_project().map(|pr| pr.id);
        if model_ok && proj_id.is_some() {
            let model_id = ready.map(|(id, _, _)| id);
            switch_mode(AppMode::Chat, false, cx);
            self.finish_setup(FinishTarget::Chat, proj_id, model_id, window, cx);
        }
    }

    fn advance_or_finish(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let steps = self.steps();
        if self.step + 1 < steps.len() {
            self.go_to_step(self.step + 1, cx);
        } else {
            let mode = self.backend.app.mode();
            let model_id = self.resolved_model().map(|(id, _, _)| id);
            let has_downloading = self.downloads.keys().any(|id| is_chat_model_download(id));
            let model_ok = model_id.is_some() || has_downloading;
            match mode {
                AppMode::Chat => {
                    let proj_id = self.resolved_project().map(|pr| pr.id);
                    if proj_id.is_some() && model_ok {
                        self.finish_setup(FinishTarget::Chat, proj_id, model_id, window, cx);
                    }
                }
                AppMode::Server => {
                    if model_ok {
                        self.finish_setup(FinishTarget::ServerConnect, None, model_id, window, cx);
                    }
                }
            }
        }
    }

    fn handle_key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let key = event.keystroke.key.as_str();
        let mods = &event.keystroke.modifiers;
        if key == "enter" && (mods.platform || mods.control) {
            cx.stop_propagation();
            if !self.backend.app.mode_chosen() {
                self.try_quick_start(window, cx);
            } else {
                self.advance_or_finish(window, cx);
            }
        }
    }

    fn resolved_model(&self) -> Option<(String, String, u64)> {
        let installed = self.backend.app.installed();
        if let Some(chosen) = &self.chosen_model
            && let Some(m) = installed.iter().find(|m| &m.id == chosen)
            && let Some(fit) = self.backend.app.fit(&m.model)
        {
            return Some((m.id.clone(), m.model.name.clone(), fit.required));
        }
        installed.iter().find_map(|m| {
            let fit = self.backend.app.fit(&m.model)?;
            Some((m.id.clone(), m.model.name.clone(), fit.required))
        })
    }

    fn finish_setup(
        &self,
        target: FinishTarget,
        project_id: Option<String>,
        model_id: Option<String>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        {
            let mut settings = self.backend.app.settings.lock_or_recover();
            settings.setup_done = true;
        }
        if let Err(e) = self.backend.app.save_settings() {
            tracing::warn!("saving setup_done: {e:#}");
        }
        cx.global::<AppGlobals>().refresh_tray();

        // Ensure the guarded local server is running (fast no-op when already started), then
        // begin loading the chosen model in the background so Chat or Server finds it ready.
        if matches!(target, FinishTarget::Chat | FinishTarget::ServerConnect) {
            self.backend.spawn_start_server();
        }
        if matches!(target, FinishTarget::Chat | FinishTarget::ServerConnect)
            && let Some(mid) = model_id
            && !self.backend.app.loading_or_loaded(&mid)
        {
            let unload = self
                .backend
                .app
                .room_for(&mid)
                .map(|r| r.unload)
                .unwrap_or_default();
            self.backend.spawn_load_model(mid, unload);
        }

        match target {
            FinishTarget::Chat => open_chat_and_close_setup(project_id, cx),
            FinishTarget::ServerConnect => {
                open_settings_and_close_setup(Some(SettingsTab::Connect), cx)
            }
            FinishTarget::ServerStatus => {
                open_settings_and_close_setup(Some(SettingsTab::Status), cx)
            }
            FinishTarget::Settings => open_settings_and_close_setup(None, cx),
        }
    }

    fn render_downloads_banner(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        if self.downloads.is_empty() && self.error.is_none() {
            return None;
        }
        let is_dark = cx.theme().mode == ThemeMode::Dark;
        let p = palette(is_dark);
        let mut active: Vec<(DownloadEvent, DownloadMeter)> =
            self.downloads.values().cloned().collect();
        active.sort_by(|a, b| a.0.name.cmp(&b.0.name));

        Some(
            v_flex()
                .gap_2()
                .children(active.into_iter().enumerate().map(|(i, (dl, meter))| {
                    let pct = if dl.total > 0 {
                        ((dl.done as f64 / dl.total as f64) * 100.0).clamp(0.0, 100.0)
                    } else {
                        0.0
                    };
                    let eta = meter.summary(dl.done, dl.total);
                    let progress_text = if dl.paused {
                        crate::download_meter::paused_status(&dl.name, dl.done, dl.total)
                    } else if dl.total > 0 {
                        format!(
                            "Downloading {} — {} / {} ({:.0}%){eta}",
                            dl.name,
                            gib(dl.done),
                            gib(dl.total),
                            pct
                        )
                    } else if dl.done > 0 {
                        format!(
                            "Downloading {} — {}",
                            dl.name,
                            crate::format::format_bytes_compact(dl.done)
                        )
                    } else {
                        format!("Starting download of {}…", dl.name)
                    };
                    let dl_id = dl.id.clone();
                    let pause_id = dl.id.clone();
                    let pausing = self.pausing_downloads.contains(&dl.id);
                    let can_pause = dl.paused || self.backend.app.can_pause_download(&dl.id);
                    let paused = dl.paused;
                    v_flex()
                        .p_3()
                        .gap_2()
                        .rounded(px(8.0))
                        .bg(p.panel)
                        .border_1()
                        .border_color(p.accent)
                        .child(
                            h_flex()
                                .justify_between()
                                .items_center()
                                .gap_2()
                                .child(
                                    div()
                                        .id(("setup-dl-status", i))
                                        .flex_1()
                                        .min_w_0()
                                        .text_xs()
                                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                        .child(progress_text)
                                        .when_some(meter.rate_tooltip(), |el, tip| {
                                            el.tooltip(move |w, cx| Tooltip::new(tip.clone()).build(w, cx))
                                        }),
                                )
                                .when(can_pause, |row| {
                                    row.child(
                                        Button::new(("setup-pause-dl", i))
                                            .flex_shrink_0()
                                            .small()
                                            .disabled(pausing)
                                            .label(if paused {
                                                "Resume"
                                            } else if pausing {
                                                "Pausing…"
                                            } else {
                                                "Pause"
                                            })
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                if paused {
                                                    if let Err(e) =
                                                        this.backend.app.resume_download(&pause_id)
                                                    {
                                                        this.error = Some(format!("{e:#}"));
                                                    }
                                                } else {
                                                    this.pausing_downloads.insert(pause_id.clone());
                                                    this.backend.app.pause_download(&pause_id);
                                                }
                                                cx.notify();
                                            })),
                                    )
                                })
                                .child({
                                    let is_cancelling = self.cancelling_downloads.contains(&dl_id);
                                    Button::new(("setup-cancel-dl", i))
                                        .flex_shrink_0()
                                        .small()
                                        .disabled(is_cancelling)
                                        .label(if is_cancelling {
                                            "Cancelling…"
                                        } else {
                                            "Cancel"
                                        })
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.cancelling_downloads.insert(dl_id.clone());
                                            this.backend.app.cancel_download(&dl_id);
                                            cx.notify();
                                        }))
                                }),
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
                                        .w(gpui_kit::relative((pct / 100.0) as f32))
                                        .bg(p.accent),
                                ),
                        )
                }))
                .when_some(self.error.clone(), |col, err| {
                    col.child(
                        h_flex()
                            .p_3()
                            .gap_2()
                            .items_center()
                            .justify_between()
                            .rounded(px(8.0))
                            .bg(p.bad.opacity(0.14))
                            .text_color(p.bad)
                            .text_xs()
                            .child(div().flex_1().child(err))
                            .child(
                                Button::new("dismiss-setup-err")
                                    .ghost()
                                    .small()
                                    .label("Dismiss")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.error = None;
                                        cx.notify();
                                    })),
                            ),
                    )
                }),
        )
    }

    fn checklist_row(
        id: &'static str,
        status: ChecklistStatus,
        title: &str,
        detail: &str,
        jump_step: Option<usize>,
        p: crate::theme::Palette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let (badge_bg, badge_fg, badge_glyph) = match status {
            ChecklistStatus::Done => (p.good.opacity(0.18), p.good, "✓"),
            ChecklistStatus::InProgress => (p.accent.opacity(0.16), p.accent, "…"),
            ChecklistStatus::Pending => (p.warn.opacity(0.18), p.warn, "!"),
        };
        h_flex()
            .id(id)
            .p_3()
            .gap_3()
            .items_center()
            .rounded(px(8.0))
            .bg(p.panel)
            .border_1()
            .border_color(p.line)
            .when_some(jump_step, |row, step_ix| {
                row.cursor_pointer()
                    .hover(move |s| s.border_color(p.accent))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.go_to_step(step_ix, cx);
                    }))
            })
            .child(
                h_flex()
                    .size(px(22.0))
                    .flex_shrink_0()
                    .rounded_full()
                    .items_center()
                    .justify_center()
                    .text_xs()
                    .bg(badge_bg)
                    .text_color(badge_fg)
                    .child(badge_glyph),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .text_sm()
                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                    .child(title.to_string()),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_sm()
                    .text_color(p.muted)
                    .child(detail.to_string()),
            )
            .when(jump_step.is_some(), |row| {
                row.child(
                    div()
                        .flex_shrink_0()
                        .text_xs()
                        .font_weight(gpui_kit::FontWeight::MEDIUM)
                        .text_color(p.accent)
                        .child("Set up →"),
                )
            })
    }

    fn mode_card(
        &self,
        spec: ModeCardSpec,
        p: crate::theme::Palette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let mode = spec.mode;
        let selected = spec.selected;
        let first_launch = spec.first_launch;
        v_flex()
            .id(spec.id)
            .flex_1()
            .min_w_0()
            .cursor_pointer()
            .p_5()
            .gap_3()
            .justify_between()
            .rounded(px(12.0))
            .bg(p.panel)
            .border_2()
            .border_color(if selected { p.accent } else { p.line })
            .hover(move |s| {
                if selected {
                    s
                } else {
                    s.border_color(p.accent.opacity(0.65))
                }
            })
            .on_click(cx.listener(move |this, _, window, cx| {
                if first_launch {
                    this.choose_initial_mode(mode, window, cx);
                } else {
                    switch_mode(mode, false, cx);
                }
            }))
            .child(
                v_flex()
                    .gap_3()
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
                                        h_flex()
                                            .size(px(30.0))
                                            .rounded(px(8.0))
                                            .items_center()
                                            .justify_center()
                                            .bg(if selected {
                                                p.accent.opacity(0.18)
                                            } else {
                                                p.chip
                                            })
                                            .text_color(if selected { p.accent } else { p.text })
                                            .child(Icon::new(spec.icon)),
                                    )
                                    .child(
                                        div()
                                            .text_base()
                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                            .child(spec.title),
                                    ),
                            )
                            .when(selected, |row| {
                                row.child(Tag::primary().small().child("Active"))
                            }),
                    )
                    .child(if let Some((before, after)) = spec.subtitle.split_once("harness") {
                        h_flex()
                            .flex_wrap()
                            .items_baseline()
                            .gap(px(3.0))
                            .text_sm()
                            .text_color(p.muted)
                            .child(before.trim_end())
                            .child(crate::learn::concept_popover(
                                format!("{}-harness-pop", spec.id),
                                "harness",
                                &crate::learn::HARNESS_CONCEPT,
                                px(14.0),
                                gpui_kit::FontWeight::MEDIUM,
                                p,
                            ))
                            .child(after.trim_start())
                            .into_any_element()
                    } else {
                        div()
                            .text_sm()
                            .text_color(p.muted)
                            .child(spec.subtitle)
                            .into_any_element()
                    })
                    .child(
                        v_flex().gap_2().children(spec.bullets.iter().map(|line| {
                            h_flex()
                                .gap_2()
                                .items_start()
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(if selected { p.accent } else { p.muted })
                                        .child("•"),
                                )
                                .child(div().flex_1().text_xs().text_color(p.text).child(*line))
                        })),
                    ),
            )
            .when(first_launch, |card| {
                card.child(
                    h_flex().pt_2().child(
                        Button::new(spec.btn_id)
                            .primary()
                            .w_full()
                            .label(spec.cta_label)
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.choose_initial_mode(mode, window, cx);
                            })),
                    ),
                )
            })
    }
}

impl Render for SetupWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let is_dark = cx.theme().mode == ThemeMode::Dark;
        let p = palette(is_dark);

        let mode_chosen = self.backend.app.mode_chosen();
        let mode = self.backend.app.mode();
        let steps = SetupStep::for_mode(mode);
        let step_count = steps.len();
        let cur_ix = self.step.min(step_count - 1);
        let cur_step = steps[cur_ix];

        let installed = self.backend.app.installed();
        let ready = self.resolved_model();
        let setup_done = self.backend.app.settings.lock_or_recover().setup_done;
        let project = self.resolved_project();
        let chat_already_ready = setup_done || (ready.is_some() && project.is_some());
        let server_already_ready = setup_done || ready.is_some();

        let need_picks = !mode_chosen || cur_step == SetupStep::Model;
        let mut picks = if need_picks {
            let offers = self.backend.app.catalog_offers();
            let mut p = superviser_core::catalog::Catalog::picks(
                &offers,
                self.backend.app.hardware.total_memory,
            );
            let primary_names: std::collections::HashSet<String> = p
                .iter()
                .filter(|p| p.role != Role::Mlx)
                .map(|p| p.offer.model.name.to_ascii_lowercase())
                .collect();
            p.retain(|p| {
                p.role != Role::Mlx || !primary_names.contains(&p.offer.model.name.to_ascii_lowercase())
            });
            p
        } else {
            Vec::new()
        };
        let _ = &mut picks;

        let downloading_model = self
            .downloads
            .values()
            .find(|(d, _)| is_chat_model_download(&d.id))
            .map(|(d, _)| d.name.clone());

        if !mode_chosen {
            let top_pick = picks.first().cloned();
            let top_pick_local = top_pick.as_ref().and_then(|pk| {
                installed
                    .iter()
                    .find(|m| {
                        m.model.repo.eq_ignore_ascii_case(&pk.offer.model.repo)
                            && m.model.format == pk.offer.model.format
                            && self.backend.app.fit(&m.model).is_some()
                    })
                    .cloned()
            });
            let top_pick_downloading = top_pick.as_ref().is_some_and(|pk| {
                self.downloads
                    .contains_key(&installed::model_id(&pk.offer.model))
            });
            let model_ok = ready.is_some() || downloading_model.is_some();
            let proj_id = project.as_ref().map(|pr| pr.id.clone());
            let model_id = ready.as_ref().map(|(id, _, _)| id.clone());
            let can_quick_start = model_ok && proj_id.is_some();
            let quick_start_disabled_tip = if can_quick_start {
                None
            } else if !model_ok && proj_id.is_none() {
                Some("Download or select a model and choose a project folder first")
            } else if !model_ok {
                Some("Download or select a model first")
            } else {
                Some("Create or choose a project folder first")
            };
            let _ = (chat_already_ready, server_already_ready);

            return v_flex()
                .size_full()
                .bg(p.bg)
                .text_color(p.text)
                .track_focus(&self.focus_handle)
                .key_context("SetupWindow")
                .on_action(cx.listener(|this, _: &Dismiss, window, cx| {
                    if this.project_name_input.read(cx).focus_handle(cx).is_focused(window) {
                        this.focus_handle.focus(window, cx);
                        cx.notify();
                    } else if this.pending_core_folder_warning.take().is_some()
                        || this.error.take().is_some()
                    {
                        cx.notify();
                    } else if this.backend.app.settings.lock_or_recover().setup_done {
                        window.remove_window();
                    }
                }))
                .on_key_down(cx.listener(|this, ev: &KeyDownEvent, window, cx| {
                    this.handle_key_down(ev, window, cx);
                }))
                .child(
                    div().flex_1().min_h_0().w_full().child(
                        div()
                            .id("setup-welcome-body")
                            .size_full()
                            .overflow_y_scrollbar()
                            .child(
                                v_flex()
                                    .w_full()
                                    .max_w(px(620.0))
                                    .mx_auto()
                                    .p_6()
                                    .gap_5()
                                    .child(
                                        v_flex()
                                            .gap_1p5()
                                            .child(
                                                div()
                                                    .text_xl()
                                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                    .child("Welcome to Agent Superviser"),
                                            )
                                            .child(
                                                div()
                                                    .text_sm()
                                                    .text_color(p.muted)
                                                    .child("Run a private local coding assistant on your Mac, safely inside a sandbox. Two quick steps and you're ready."),
                                            ),
                                    )
                                    .when_some(self.render_downloads_banner(cx), |col, banner| {
                                        col.child(banner)
                                    })
                                    // Step 1: AI Model
                                    .child(
                                        v_flex()
                                            .p_4()
                                            .gap_3()
                                            .rounded(px(12.0))
                                            .bg(p.panel)
                                            .border_1()
                                            .border_color(if model_ok { p.good.opacity(0.6) } else { p.line })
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
                                                                h_flex()
                                                                    .size(px(22.0))
                                                                    .flex_shrink_0()
                                                                    .rounded_full()
                                                                    .items_center()
                                                                    .justify_center()
                                                                    .text_xs()
                                                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                                    .bg(if model_ok { p.good.opacity(0.18) } else { p.accent.opacity(0.16) })
                                                                    .text_color(if model_ok { p.good } else { p.accent })
                                                                    .child(if model_ok { "✓" } else { "1" }),
                                                            )
                                                            .child(
                                                                div()
                                                                    .text_sm()
                                                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                                    .child("AI model for this Mac"),
                                                            ),
                                                    )
                                                    .child(
                                                        Button::new("quick-other-models")
                                                            .link()
                                                            .xsmall()
                                                            .label("See other models…")
                                                            .on_click(cx.listener(|this, _, window, cx| {
                                                                switch_mode(AppMode::Chat, false, cx);
                                                                window.set_window_title("Set Up Agent Superviser");
                                                                this.go_to_step(1, cx);
                                                            })),
                                                    ),
                                            )
                                            .child(if let Some((_, ref name, _)) = ready {
                                                h_flex()
                                                    .justify_between()
                                                    .items_center()
                                                    .gap_2()
                                                    .child(
                                                        div()
                                                            .text_sm()
                                                            .text_color(p.good)
                                                            .child(format!("{name} is ready on this Mac.")),
                                                    )
                                                    .child(Tag::success().small().child("Ready ✓"))
                                                    .into_any_element()
                                            } else if let Some(ref dl_name) = downloading_model {
                                                div()
                                                    .text_xs()
                                                    .text_color(p.muted)
                                                    .child(format!("Downloading {dl_name}… You can pick your folder and open Chat right away."))
                                                    .into_any_element()
                                            } else if let Some(pick) = top_pick {
                                                let left = self
                                                    .backend
                                                    .app
                                                    .hardware
                                                    .total_memory
                                                    .saturating_sub(pick.offer.fit.required);
                                                let model_to_dl = pick.offer.model.clone();
                                                let local_id = top_pick_local.map(|m| m.id);
                                                h_flex()
                                                    .justify_between()
                                                    .items_center()
                                                    .gap_3()
                                                    .child(
                                                        v_flex()
                                                            .flex_1()
                                                            .min_w_0()
                                                            .gap_0p5()
                                                            .child(
                                                                h_flex()
                                                                    .flex_wrap()
                                                                    .gap_1p5()
                                                                    .items_center()
                                                                    .child(
                                                                        div()
                                                                            .text_sm()
                                                                            .font_weight(gpui_kit::FontWeight::MEDIUM)
                                                                            .child(pick.offer.model.name.clone()),
                                                                    )
                                                                    .child(
                                                                        div().flex_shrink_0().child(
                                                                            Tag::primary()
                                                                                .small()
                                                                                .child("Good place to start"),
                                                                        ),
                                                                    ),
                                                            )
                                                            .child(
                                                                div()
                                                                    .text_xs()
                                                                    .text_color(p.muted)
                                                                    .child(format!(
                                                                        "{} · Leaves {} for your other apps",
                                                                        if pick.offer.fast {
                                                                            "Quick replies"
                                                                        } else {
                                                                            "Slower replies"
                                                                        },
                                                                        whole_gib(left)
                                                                    )),
                                                            ),
                                                    )
                                                    .child(
                                                        div().flex_shrink_0().child(
                                                            if let Some(lid) = local_id {
                                                                Button::new("quick-use-top")
                                                                    .primary()
                                                                    .small()
                                                                    .label("Use this")
                                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                                        this.chosen_model = Some(lid.clone());
                                                                        cx.notify();
                                                                    }))
                                                                    .into_any_element()
                                                            } else if top_pick_downloading {
                                                                Tag::secondary()
                                                                    .small()
                                                                    .child("Downloading…")
                                                                    .into_any_element()
                                                            } else {
                                                                Button::new("quick-dl-top")
                                                                    .primary()
                                                                    .small()
                                                                    .label(format!(
                                                                        "Download ({})",
                                                                        whole_gib(pick.offer.model.quant.size)
                                                                    ))
                                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                                        this.error = None;
                                                                        match this.backend.start_download_model(model_to_dl.clone()) {
                                                                            Ok(id) => {
                                                                                this.chosen_model = Some(id);
                                                                            }
                                                                            Err(e) => {
                                                                                this.error = Some(e);
                                                                            }
                                                                        }
                                                                        cx.notify();
                                                                    }))
                                                                    .into_any_element()
                                                            },
                                                        ),
                                                    )
                                                    .into_any_element()
                                            } else {
                                                v_flex()
                                                    .p_3()
                                                    .gap_2()
                                                    .rounded(px(8.0))
                                                    .bg(p.surface_subtle)
                                                    .border_1()
                                                    .border_color(p.line)
                                                    .child(
                                                        div()
                                                            .text_xs()
                                                            .font_weight(gpui_kit::FontWeight::MEDIUM)
                                                            .text_color(p.text)
                                                            .child("No recommended starter model matched automatically."),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_xs()
                                                            .text_color(p.muted)
                                                            .child("This Mac's automatic memory budget didn't match a default catalog pick. You can browse all models or add a local model in Settings → Models."),
                                                    )
                                                    .child(
                                                        h_flex().child(
                                                            Button::new("quick-open-settings-models")
                                                                .primary()
                                                                .small()
                                                                .label("Open Settings → Models")
                                                                .on_click(cx.listener(|this, _, _, cx| {
                                                                    switch_mode(AppMode::Chat, false, cx);
                                                                    {
                                                                        let mut settings = this
                                                                            .backend
                                                                            .app
                                                                            .settings
                                                                            .lock_or_recover();
                                                                        settings.setup_done = true;
                                                                    }
                                                                    let _ = this.backend.app.save_settings();
                                                                    cx.global::<AppGlobals>().refresh_tray();
                                                                    open_settings_and_close_setup(
                                                                        Some(SettingsTab::Models),
                                                                        cx,
                                                                    );
                                                                })),
                                                        ),
                                                    )
                                                    .into_any_element()
                                            }),
                                    )
                                    // Step 2: Project folder
                                    .child(
                                        v_flex()
                                            .p_4()
                                            .gap_3()
                                            .rounded(px(12.0))
                                            .bg(p.panel)
                                            .border_1()
                                            .border_color(if project.is_some() { p.good.opacity(0.6) } else { p.line })
                                            .child(
                                                h_flex()
                                                    .gap_2()
                                                    .items_center()
                                                    .child(
                                                        h_flex()
                                                            .size(px(22.0))
                                                            .flex_shrink_0()
                                                            .rounded_full()
                                                            .items_center()
                                                            .justify_center()
                                                            .text_xs()
                                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                            .bg(if project.is_some() { p.good.opacity(0.18) } else { p.accent.opacity(0.16) })
                                                            .text_color(if project.is_some() { p.good } else { p.accent })
                                                            .child(if project.is_some() { "✓" } else { "2" }),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_sm()
                                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                            .child("Project folder"),
                                                    ),
                                            )
                                            .child(
                                                h_flex()
                                                    .justify_between()
                                                    .items_center()
                                                    .gap_3()
                                                    .child(
                                                        v_flex()
                                                            .flex_1()
                                                            .min_w_0()
                                                            .gap_1()
                                                            .child(
                                                                div()
                                                                    .text_sm()
                                                                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                                                                    .truncate()
                                                                    .child(
                                                                        project
                                                                            .as_ref()
                                                                            .map(|pr| pr.name.clone())
                                                                            .unwrap_or_else(|| "Create a project folder in ~/Developer".into()),
                                                                    ),
                                                            )
                                                            .child(
                                                                div()
                                                                    .text_xs()
                                                                    .text_color(p.muted)
                                                                    .when(project.is_some(), |d| d.truncate())
                                                                    .child(
                                                                        project
                                                                            .as_ref()
                                                                            .map(|pr| pr.main().display().to_string())
                                                                            .unwrap_or_else(|| "Keeps your projects organized in ~/Developer. Passwords and SSH keys stay hidden.".into()),
                                                                    ),
                                                            )
                                                            .when(project.is_none(), |col| {
                                                                col.child(
                                                                    h_flex()
                                                                        .flex_wrap()
                                                                        .pt_1()
                                                                        .gap_1p5()
                                                                        .items_center()
                                                                        .child(
                                                                            div()
                                                                                .flex_1()
                                                                                .min_w(px(140.0))
                                                                                .child(
                                                                                    Input::new(&self.project_name_input)
                                                                                        .small(),
                                                                                ),
                                                                        )
                                                                        .child(
                                                                            Button::new("quick-create-dev-folder")
                                                                                .flex_shrink_0()
                                                                                .primary()
                                                                                .small()
                                                                                .label("Create in ~/Developer")
                                                                                .on_click(cx.listener(|this, _, _, cx| {
                                                                                    this.create_developer_project(cx);
                                                                                })),
                                                                        )
                                                                        .child(
                                                                            Button::new("quick-choose-folder")
                                                                                .flex_shrink_0()
                                                                                .ghost()
                                                                                .small()
                                                                                .label("Use existing…")
                                                                                .on_click(cx.listener(|this, _, _, cx| {
                                                                                    this.choose_existing_folder(cx);
                                                                                })),
                                                                        ),
                                                                )
                                                            })
                                                            .when_some(
                                                                self.render_core_folder_warning_card("quick-core", p, cx),
                                                                |col, warn_card| col.child(warn_card),
                                                            ),
                                                    )
                                                    .when_some(project.clone(), |row, pr| {
                                                        let folder_open = pr.main().to_path_buf();
                                                        row.child(
                                                            h_flex()
                                                                .gap_1()
                                                                .child(
                                                                    Button::new("quick-open-folder")
                                                                        .ghost()
                                                                        .small()
                                                                        .icon(IconName::FolderOpen)
                                                                        .tooltip("Open project folder in Finder")
                                                                        .on_click(move |_, _, _| {
                                                                            open_folder_in_file_manager(&folder_open);
                                                                        }),
                                                                )
                                                                .child(
                                                                    Button::new("quick-change-folder")
                                                                        .small()
                                                                        .label("Change…")
                                                                        .on_click(cx.listener(|this, _, _, cx| {
                                                                            this.choose_existing_folder(cx);
                                                                        })),
                                                                ),
                                                        )
                                                    }),
                                            ),
                                    )
                                    // Bottom bar: Start chatting + quiet Server Mode link
                                    .child(
                                        h_flex()
                                            .flex_wrap()
                                            .pt_2()
                                            .justify_between()
                                            .items_center()
                                            .gap_3()
                                            .child(
                                                v_flex()
                                                    .gap_1()
                                                    .items_start()
                                                    .child(
                                                        Button::new("quick-server-mode")
                                                            .link()
                                                            .xsmall()
                                                            .label("Just want a local API server? Switch to Server Mode →")
                                                            .on_click(cx.listener(|this, _, window, cx| {
                                                                this.choose_initial_mode(AppMode::Server, window, cx);
                                                            })),
                                                    )
                                                    .child(
                                                        Button::new("quick-cloud-or-skip")
                                                            .link()
                                                            .xsmall()
                                                            .label("Using a cloud subscription (Claude / Codex) or want to skip? Open Models →")
                                                            .on_click(cx.listener(|this, _, _, cx| {
                                                                switch_mode(AppMode::Chat, false, cx);
                                                                {
                                                                    let mut settings = this.backend.app.settings.lock_or_recover();
                                                                    settings.setup_done = true;
                                                                }
                                                                let _ = this.backend.app.save_settings();
                                                                cx.global::<AppGlobals>().refresh_tray();
                                                                open_settings_and_close_setup(Some(SettingsTab::Models), cx);
                                                            })),
                                                    ),
                                            )
                                            .child(
                                                Button::new("quick-start-chat")
                                                    .primary()
                                                    .disabled(!can_quick_start)
                                                    .when_some(quick_start_disabled_tip, |btn, tip| {
                                                        btn.tooltip(tip)
                                                    })
                                                    .label(if downloading_model.is_some() && ready.is_none() {
                                                        "Open Chat while downloading →"
                                                    } else {
                                                        "Start chatting →"
                                                    })
                                                    .on_click(cx.listener(move |this, _, window, cx| {
                                                        switch_mode(AppMode::Chat, false, cx);
                                                        this.finish_setup(
                                                            FinishTarget::Chat,
                                                            proj_id.clone(),
                                                            model_id.clone(),
                                                            window,
                                                            cx,
                                                        );
                                                    })),
                                            ),
                                    ),
                            ),
                    ),
                )
                .into_any_element();
        }

        let step_color = |i: usize, total: usize| -> (gpui_kit::Hsla, gpui_kit::Hsla) {
            if i == 0 {
                (p.green_1, p.on_green_1)
            } else if i + 1 == total {
                (p.green_3, p.on_green_3)
            } else {
                (p.green_2, p.on_green_2)
            }
        };

        let model_note = ready
            .as_ref()
            .map(|(_, name, _)| name.clone())
            .or_else(|| downloading_model.as_ref().map(|n| format!("Downloading {n}…")))
            .unwrap_or_else(|| "Not chosen yet".into());
        let folder_note = project
            .as_ref()
            .map(|pr| pr.name.clone())
            .unwrap_or_else(|| "Not chosen yet".into());
        let mode_note = match mode {
            AppMode::Chat => "Integrated app".to_string(),
            AppMode::Server => "Guarded API server".to_string(),
        };
        let start_note = match mode {
            AppMode::Chat => "Open the chat".to_string(),
            AppMode::Server => "Connect your UI".to_string(),
        };

        let step_note = |step: SetupStep| -> String {
            match step {
                SetupStep::Mode => mode_note.clone(),
                SetupStep::Model => model_note.clone(),
                SetupStep::Folder => folder_note.clone(),
                SetupStep::Start => start_note.clone(),
            }
        };
        let step_done = |step: SetupStep| -> bool {
            match step {
                SetupStep::Mode => true,
                SetupStep::Model => ready.is_some(),
                SetupStep::Folder => project.is_some(),
                SetupStep::Start => false,
            }
        };

        let judge_on = self.backend.app.settings.lock_or_recover().judge;
        let judge_fits = self.backend.app.judge_fits();
        let judge_installed = self.backend.app.judge_installed().is_some();
        let judge_mem = self
            .backend
            .app
            .catalog
            .judge
            .as_ref()
            .map_or(0, |j| j.judge_required());
        let judge_warns = judge_fits
            && ready.as_ref().is_some_and(|(_, _, req)| {
                req + judge_mem > self.backend.app.model_hardware().model_budget
            });

        let next_button_label = match (cur_step, mode) {
            (SetupStep::Mode, _) => "Next: pick a model",
            (SetupStep::Model, AppMode::Chat) => "Next: choose a folder",
            (SetupStep::Model, AppMode::Server) => "Next: start",
            (SetupStep::Folder, _) => "Next: start",
            (SetupStep::Start, AppMode::Chat) => "Start chatting",
            (SetupStep::Start, AppMode::Server) => "Start server",
        };
        let finish_proj_id = project.as_ref().map(|pr| pr.id.clone());
        let finish_model_id = ready.as_ref().map(|(id, _, _)| id.clone());
        let finish_model_ok = finish_model_id.is_some() || downloading_model.is_some();
        let can_start = match mode {
            AppMode::Chat => finish_proj_id.is_some() && finish_model_ok,
            AppMode::Server => finish_model_ok,
        };
        let start_disabled_tip = if can_start {
            None
        } else if mode == AppMode::Chat && !finish_model_ok && finish_proj_id.is_none() {
            Some("Download or select a model and choose a project folder first")
        } else if !finish_model_ok {
            Some("Download or select a model first")
        } else {
            Some("Create or choose a project folder first")
        };

        v_flex()
            .size_full()
            .bg(p.bg)
            .text_color(p.text)
            .track_focus(&self.focus_handle)
            .key_context("SetupWindow")
            .on_action(cx.listener(|this, _: &SelectStep1, _, cx| {
                this.go_to_step(0, cx);
            }))
            .on_action(cx.listener(|this, _: &SelectStep2, _, cx| {
                this.go_to_step(1, cx);
            }))
            .on_action(cx.listener(|this, _: &SelectStep3, _, cx| {
                this.go_to_step(2, cx);
            }))
            .on_action(cx.listener(|this, _: &SelectStep4, _, cx| {
                this.go_to_step(3, cx);
            }))
            .on_action(cx.listener(|this, _: &PrevStep, _, cx| {
                this.go_to_step(this.step.saturating_sub(1), cx);
            }))
            .on_action(cx.listener(|this, _: &NextStep, _, cx| {
                let max = this.steps().len().saturating_sub(1);
                this.go_to_step((this.step + 1).min(max), cx);
            }))
            .on_action(cx.listener(|this, _: &Dismiss, window, cx| {
                if this.project_name_input.read(cx).focus_handle(cx).is_focused(window) {
                    this.focus_handle.focus(window, cx);
                    cx.notify();
                } else if this.pending_core_folder_warning.take().is_some()
                    || this.error.take().is_some()
                {
                    cx.notify();
                } else if this.backend.app.settings.lock_or_recover().setup_done {
                    window.remove_window();
                }
            }))
            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, window, cx| {
                this.handle_key_down(ev, window, cx);
            }))
            .child(
                div().flex_1().min_h_0().w_full().child(
                    div()
                        .id("setup-body")
                        .track_scroll(&self.body_scroll)
                        .size_full()
                        .overflow_y_scrollbar()
                        .child(
                            v_flex()
                                .w_full()
                                .p_5()
                                .gap_4()
                                // Header
                                .child(
                                    h_flex()
                                        .justify_between()
                                        .items_baseline()
                                        .child(
                                            div()
                                                .text_lg()
                                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                .child("Get started"),
                                        )
                                        .child(
                                            Button::new("skip-setup")
                                                .link()
                                                .small()
                                                .label(match mode {
                                                    AppMode::Chat => {
                                                        "Skip setup and go to Settings"
                                                    }
                                                    AppMode::Server => {
                                                        "Skip setup and open Server Window"
                                                    }
                                                })
                                                .on_click(cx.listener(move |this, _, window, cx| {
                                                    let target = match mode {
                                                        AppMode::Chat => FinishTarget::Settings,
                                                        AppMode::Server => {
                                                            FinishTarget::ServerStatus
                                                        }
                                                    };
                                                    this.finish_setup(
                                                        target,
                                                        None,
                                                        None,
                                                        window,
                                                        cx,
                                                    );
                                                })),
                                        ),
                                )
                                // Active downloads / error banner across all steps
                                .when_some(self.render_downloads_banner(cx), |col, banner| {
                                    col.child(banner)
                                })
                                // Deepening-green step pills
                                .child(
                                    h_flex()
                                        .gap_2()
                                        .children(steps.iter().enumerate().map(|(i, &step_kind)| {
                                            let is_current = cur_ix == i;
                                            let (step_bg, step_fg) = step_color(i, step_count);
                                            let pill_focus = self.step_focus_handles[i].clone();
                                            let is_focused = pill_focus.is_focused(window);
                                            let is_done = step_done(step_kind);
                                            let note = step_note(step_kind);
                                            h_flex()
                                                .id(("step-pill", i))
                                                .track_focus(&pill_focus)
                                                .tab_stop(true)
                                                .tab_index(0)
                                                .flex_1()
                                                .min_w_0()
                                                .cursor_pointer()
                                                .px_3()
                                                .py_2()
                                                .gap_2()
                                                .items_center()
                                                .rounded(px(8.0))
                                                .border_2()
                                                .bg(if is_current { step_bg } else { p.panel })
                                                .border_color(if is_focused {
                                                    p.accent
                                                } else if is_current {
                                                    step_bg
                                                } else {
                                                    p.line
                                                })
                                                .text_color(if is_current { step_fg } else { p.muted })
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.go_to_step(i, cx);
                                                }))
                                                .on_key_down(cx.listener(
                                                    move |this, ev: &KeyDownEvent, window, cx| {
                                                        let mods = &ev.keystroke.modifiers;
                                                        if mods.platform || mods.control || mods.alt {
                                                            return;
                                                        }
                                                        let count = this.steps().len();
                                                        match ev.keystroke.key.as_str() {
                                                            "enter" | "space" => {
                                                                cx.stop_propagation();
                                                                this.go_to_step(i, cx);
                                                            }
                                                            "left" => {
                                                                cx.stop_propagation();
                                                                let prev = if i == 0 {
                                                                    count - 1
                                                                } else {
                                                                    i - 1
                                                                };
                                                                this.step_focus_handles[prev]
                                                                    .focus(window, cx);
                                                                this.go_to_step(prev, cx);
                                                            }
                                                            "right" => {
                                                                cx.stop_propagation();
                                                                let next = (i + 1) % count;
                                                                this.step_focus_handles[next]
                                                                    .focus(window, cx);
                                                                this.go_to_step(next, cx);
                                                            }
                                                            "home" => {
                                                                cx.stop_propagation();
                                                                this.step_focus_handles[0]
                                                                    .focus(window, cx);
                                                                this.go_to_step(0, cx);
                                                            }
                                                            "end" => {
                                                                cx.stop_propagation();
                                                                let last = count - 1;
                                                                this.step_focus_handles[last]
                                                                    .focus(window, cx);
                                                                this.go_to_step(last, cx);
                                                            }
                                                            _ => {}
                                                        }
                                                    },
                                                ))
                                                .child(
                                                    h_flex()
                                                        .size(px(22.0))
                                                        .flex_shrink_0()
                                                        .rounded_full()
                                                        .items_center()
                                                        .justify_center()
                                                        .text_xs()
                                                        .bg(if is_current {
                                                            step_fg
                                                        } else if is_done {
                                                            step_bg
                                                        } else {
                                                            p.chip
                                                        })
                                                        .text_color(if is_current {
                                                            step_bg
                                                        } else if is_done {
                                                            step_fg
                                                        } else {
                                                            p.muted
                                                        })
                                                        .child(if is_done {
                                                            "✓".to_string()
                                                        } else {
                                                            (i + 1).to_string()
                                                        }),
                                                )
                                                .child(
                                                    v_flex()
                                                        .min_w_0()
                                                        .child(
                                                            div()
                                                                .text_sm()
                                                                .font_weight(gpui_kit::FontWeight::MEDIUM)
                                                                .child(step_kind.label()),
                                                        )
                                                        .child(
                                                            div()
                                                                .text_xs()
                                                                .truncate()
                                                                .opacity(0.92)
                                                                .child(note),
                                                        ),
                                                )
                                        })),
                                )
                                // Step content
                                .child(match cur_step {
                                    SetupStep::Mode => v_flex()
                                        .gap_3()
                                        .child(
                                            div()
                                                .text_base()
                                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                .child("How do you want to use Agent Superviser?"),
                                        )
                                        .child(div().text_sm().text_color(p.muted).child(
                                            "Pick the workflow that fits you best. Both modes run local models behind the safety guard, and you can switch modes at any time from Settings or the menu bar.",
                                        ))
                                        .child(
                                            h_flex()
                                                .gap_3()
                                                .items_stretch()
                                                .child(self.mode_card(
                                                    ModeCardSpec {
                                                        id: "setup-mode-chat",
                                                        btn_id: "setup-btn-chat",
                                                        icon: IconName::Bot,
                                                        mode: AppMode::Chat,
                                                        selected: mode == AppMode::Chat,
                                                        first_launch: false,
                                                        cta_label: "Chat Mode",
                                                        title: "Chat Mode",
                                                        subtitle: "Everything integrated into one app.",
                                                        bullets: &[
                                                            "Built-in Entropy coding agent and chat window",
                                                            "Sandboxed projects with per-folder permissions",
                                                            "Local models managed automatically behind the guard",
                                                        ],
                                                    },
                                                    p,
                                                    cx,
                                                ))
                                                .child(self.mode_card(
                                                    ModeCardSpec {
                                                        id: "setup-mode-server",
                                                        btn_id: "setup-btn-server",
                                                        icon: IconName::Globe,
                                                        mode: AppMode::Server,
                                                        selected: mode == AppMode::Server,
                                                        first_launch: false,
                                                        cta_label: "Server Mode",
                                                        title: "Server Mode",
                                                        subtitle: "Use your own harness or Chat UI.",
                                                        bullets: &[
                                                            "Guarded OpenAI-compatible local API",
                                                            "Copyable configs for Pi, OpenCode, Codex CLI & more",
                                                            "Clean server UI focused on models, guard & connection details",
                                                        ],
                                                    },
                                                    p,
                                                    cx,
                                                )),
                                        )
                                        .into_any_element(),
                                    SetupStep::Model => v_flex()
                                        .gap_3()
                                        .child(
                                            div()
                                                .text_base()
                                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                .child("Pick a model"),
                                        )
                                        .when_some(ready.clone(), |col, (_, name, _)| {
                                            col.child(
                                                div()
                                                    .p_3()
                                                    .rounded(px(8.0))
                                                    .bg(p.chip)
                                                    .text_color(p.good)
                                                    .text_sm()
                                                    .child(format!(
                                                        "✓ {name} is ready. Go on to the next step."
                                                    )),
                                            )
                                        })
                                        .when(picks.is_empty(), |col| {
                                            col.child(
                                                v_flex()
                                                    .p_4()
                                                    .gap_2()
                                                    .rounded(px(10.0))
                                                    .bg(p.panel)
                                                    .border_1()
                                                    .border_color(p.line)
                                                    .child(
                                                        div()
                                                            .text_sm()
                                                            .font_weight(
                                                                gpui_kit::FontWeight::SEMIBOLD,
                                                            )
                                                            .child("No recommended catalog picks for this machine"),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_xs()
                                                            .text_color(p.muted)
                                                            .child("No default catalog model matched this machine's automatic memory budget. Open Settings → Models to browse all models, adjust memory limits, or use a local model."),
                                                    )
                                                    .child(
                                                        h_flex().pt_1().child(
                                                            Button::new("setup-empty-open-models")
                                                                .primary()
                                                                .small()
                                                                .label("Open Settings → Models")
                                                                .on_click(cx.listener(|this, _, _, cx| {
                                                                    {
                                                                        let mut settings = this
                                                                            .backend
                                                                            .app
                                                                            .settings
                                                                            .lock_or_recover();
                                                                        settings.setup_done = true;
                                                                    }
                                                                    let _ = this.backend.app.save_settings();
                                                                    cx.global::<AppGlobals>().refresh_tray();
                                                                    open_settings_and_close_setup(
                                                                        Some(SettingsTab::Models),
                                                                        cx,
                                                                    );
                                                                })),
                                                        ),
                                                    ),
                                            )
                                        })
                                        .children(picks.iter().enumerate().map(|(i, pick)| {
                                            let role = match pick.role {
                                                Role::MostCapable => "Most capable",
                                                Role::Fast => "Capable and fast",
                                                Role::Light => "Lighter",
                                                Role::Basic => "For basic tasks",
                                                Role::Mlx => "Apple Silicon MLX",
                                            };
                                            let left = self
                                                .backend
                                                .app
                                                .hardware
                                                .total_memory
                                                .saturating_sub(pick.offer.fit.required);
                                            let local_match = installed.iter().find(|m| {
                                                m.model
                                                    .repo
                                                    .eq_ignore_ascii_case(&pick.offer.model.repo)
                                                    && m.model.format == pick.offer.model.format
                                                    && self.backend.app.fit(&m.model).is_some()
                                            });
                                            let catalog_id = installed::model_id(&pick.offer.model);
                                            let is_downloading =
                                                self.downloads.contains_key(&catalog_id);
                                            let is_selected = local_match.is_some_and(|m| {
                                                ready.as_ref().is_some_and(|(id, _, _)| id == &m.id)
                                            });
                                            let model_to_dl = pick.offer.model.clone();
                                            let local_id = local_match.map(|m| m.id.clone());

                                            h_flex()
                                                .p_3()
                                                .gap_3()
                                                .items_center()
                                                .rounded(px(10.0))
                                                .bg(p.panel)
                                                .border_1()
                                                .border_color(
                                                    if is_selected || (ready.is_none() && i == 0) {
                                                        p.accent
                                                    } else {
                                                        p.line
                                                    },
                                                )
                                                .child(
                                                    v_flex()
                                                        .flex_1()
                                                        .min_w_0()
                                                        .gap_1()
                                                        .child(
                                                            h_flex()
                                                                .flex_wrap()
                                                                .gap_2()
                                                                .items_baseline()
                                                                .child(
                                                                    div()
                                                                        .text_sm()
                                                                        .font_weight(
                                                                            gpui_kit::FontWeight::SEMIBOLD,
                                                                        )
                                                                        .child(role),
                                                                )
                                                                .child(
                                                                    div()
                                                                        .min_w_0()
                                                                        .truncate()
                                                                        .text_xs()
                                                                        .text_color(p.muted)
                                                                        .child(
                                                                            pick.offer
                                                                                .model
                                                                                .name
                                                                                .clone(),
                                                                        ),
                                                                ),
                                                        )
                                                        .child(
                                                            div()
                                                                .text_xs()
                                                                .text_color(p.muted)
                                                                .child(format!(
                                                                    "{} · Leaves {} for your other apps",
                                                                    if pick.offer.fast {
                                                                        "Quick replies"
                                                                    } else {
                                                                        "Slower replies"
                                                                    },
                                                                    whole_gib(left)
                                                                )),
                                                        )
                                                        .when(i == 0, |body| {
                                                            body.child(
                                                                h_flex().mt_1().child(
                                                                    Tag::primary()
                                                                        .small()
                                                                        .child("Good place to start"),
                                                                ),
                                                            )
                                                        }),
                                                )
                                                .child(div().flex_shrink_0().child(if is_selected {
                                                    Tag::success()
                                                        .small()
                                                        .child("Ready ✓")
                                                        .into_any_element()
                                                } else if let Some(lid) = local_id {
                                                    Button::new(("setup-use", i))
                                                        .primary()
                                                        .small()
                                                        .label("Use this")
                                                        .on_click(cx.listener(
                                                            move |this, _, _, cx| {
                                                                this.chosen_model =
                                                                    Some(lid.clone());
                                                                cx.notify();
                                                            },
                                                        ))
                                                        .into_any_element()
                                                } else if is_downloading {
                                                    Tag::secondary()
                                                        .small()
                                                        .child("Downloading…")
                                                        .into_any_element()
                                                } else {
                                                    Button::new(("setup-dl", i))
                                                        .when(i == 0, |b| b.primary())
                                                        .small()
                                                        .label(format!(
                                                            "Download ({})",
                                                            whole_gib(pick.offer.model.quant.size)
                                                        ))
                                                        .on_click(cx.listener(
                                                            move |this, _, _, cx| {
                                                                this.error = None;
                                                                match this
                                                                    .backend
                                                                    .start_download_model(
                                                                        model_to_dl.clone(),
                                                                    ) {
                                                                    Ok(id) => {
                                                                        this.chosen_model =
                                                                            Some(id);
                                                                    }
                                                                    Err(e) => {
                                                                        this.error = Some(e);
                                                                    }
                                                                }
                                                                cx.notify();
                                                            },
                                                        ))
                                                        .into_any_element()
                                                }))
                                        }))
                                        .into_any_element(),
                                    SetupStep::Folder => v_flex()
                                        .gap_3()
                                        .child(
                                            div()
                                                .text_base()
                                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                .child("Where should the agent work?"),
                                        )
                                        .child(div().text_sm().text_color(p.muted).child(
                                            "Create a dedicated folder inside ~/Developer (recommended) or pick an existing project folder. The agent can change files only inside its project folder.",
                                        ))
                                        .when_some(project.clone(), |col, pr| {
                                            let folder_open = pr.main().to_path_buf();
                                            col.child(
                                                h_flex()
                                                    .p_3()
                                                    .gap_2()
                                                    .justify_between()
                                                    .items_center()
                                                    .rounded(px(10.0))
                                                    .bg(p.panel)
                                                    .border_1()
                                                    .border_color(p.line)
                                                    .child(
                                                        v_flex()
                                                            .flex_1()
                                                            .min_w_0()
                                                            .child(
                                                                div()
                                                                    .text_sm()
                                                                    .font_weight(
                                                                        gpui_kit::FontWeight::SEMIBOLD,
                                                                    )
                                                                    .child(pr.name.clone()),
                                                            )
                                                            .child(
                                                                div()
                                                                    .text_xs()
                                                                    .text_color(p.muted)
                                                                    .truncate()
                                                                    .child(pr.main().display().to_string()),
                                                            ),
                                                    )
                                                    .child(
                                                        Button::new("setup-open-folder")
                                                            .ghost()
                                                            .small()
                                                            .icon(IconName::FolderOpen)
                                                            .label("Open in Finder")
                                                            .on_click(move |_, _, _| {
                                                                open_folder_in_file_manager(&folder_open);
                                                            }),
                                                    ),
                                            )
                                        })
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
                                                        .text_xs()
                                                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                        .child("Create a new folder in ~/Developer"),
                                                )
                                                .child(
                                                    h_flex()
                                                        .gap_2()
                                                        .items_center()
                                                        .child(
                                                            div()
                                                                .flex_1()
                                                                .min_w_0()
                                                                .child(Input::new(
                                                                    &self.project_name_input,
                                                                )),
                                                        )
                                                        .child(
                                                            Button::new("setup-create-dev-folder")
                                                                .primary()
                                                                .label("Create in ~/Developer")
                                                                .on_click(cx.listener(
                                                                    |this, _, _, cx| {
                                                                        this.create_developer_project(cx);
                                                                    },
                                                                )),
                                                        ),
                                                ),
                                        )
                                        .when_some(
                                            self.render_core_folder_warning_card("step-core", p, cx),
                                            |col, warn_card| col.child(warn_card),
                                        )
                                        .child(
                                            h_flex().child(
                                                Button::new("choose-folder")
                                                    .ghost()
                                                    .icon(IconName::FolderOpen)
                                                    .label("Or choose an existing folder…")
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.choose_existing_folder(cx);
                                                    })),
                                            ),
                                        )
                                        .into_any_element(),
                                    SetupStep::Start => {
                                        let guard_detail = match self.backend.app.guard_url() {
                                            Some(url) => format!("Guarded OpenAI API at {url}"),
                                            None => "Guard proxy ready on localhost".into(),
                                        };
                                        let model_status = if ready.is_some() {
                                            ChecklistStatus::Done
                                        } else if downloading_model.is_some() {
                                            ChecklistStatus::InProgress
                                        } else {
                                            ChecklistStatus::Pending
                                        };
                                        let model_jump = steps
                                            .iter()
                                            .position(|&s| s == SetupStep::Model);
                                        let folder_status = if project.is_some() {
                                            ChecklistStatus::Done
                                        } else {
                                            ChecklistStatus::Pending
                                        };
                                        let folder_jump = steps
                                            .iter()
                                            .position(|&s| s == SetupStep::Folder);
                                        v_flex()
                                            .gap_3()
                                            .child(
                                                div()
                                                    .text_base()
                                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                    .child("Ready to start"),
                                            )
                                            .child(
                                                v_flex()
                                                    .gap_2()
                                                    .child(Self::checklist_row(
                                                        "check-mode",
                                                        ChecklistStatus::Done,
                                                        "Mode",
                                                        match mode {
                                                            AppMode::Chat => "Chat mode (integrated app)",
                                                            AppMode::Server => "Server mode (local guarded API)",
                                                        },
                                                        None,
                                                        p,
                                                        cx,
                                                    ))
                                                    .child(Self::checklist_row(
                                                        "check-model",
                                                        model_status,
                                                        "Model",
                                                        &model_note,
                                                        model_jump,
                                                        p,
                                                        cx,
                                                    ))
                                                    .when(mode == AppMode::Chat, |col| {
                                                        col.child(Self::checklist_row(
                                                            "check-folder",
                                                            folder_status,
                                                            "Folder",
                                                            &folder_note,
                                                            folder_jump,
                                                            p,
                                                            cx,
                                                        ))
                                                    })
                                                    .child(Self::checklist_row(
                                                        "check-safety",
                                                        ChecklistStatus::Done,
                                                        match mode {
                                                            AppMode::Chat => "Safety",
                                                            AppMode::Server => "Local API",
                                                        },
                                                        match mode {
                                                            AppMode::Chat => {
                                                                "Guard & macOS sandbox active on every tool call"
                                                            }
                                                            AppMode::Server => &guard_detail,
                                                        },
                                                        None,
                                                        p,
                                                        cx,
                                                    )),
                                            )
                                            .when(judge_fits, |col| {
                                                col.child(
                                                    v_flex()
                                                        .p_3()
                                                        .gap_2()
                                                        .rounded(px(8.0))
                                                        .bg(p.panel)
                                                        .border_1()
                                                        .border_color(p.line)
                                                        .child(
                                                            Checkbox::new("setup-judge")
                                                                .checked(judge_on)
                                                                .disabled(self.judge_saving)
                                                                .label(format!(
                                                                    "Also run the safety check model (d3-mini, ~{}) on suspicious calls",
                                                                    gib(judge_mem)
                                                                ))
                                                                .on_click(cx.listener(
                                                                    move |this, checked, _, cx| {
                                                                        if this.judge_saving {
                                                                            return;
                                                                        }
                                                                        let enable = *checked;
                                                                        let backend = this.backend.clone();
                                                                        if enable
                                                                            && !judge_installed
                                                                            && !this.downloads.contains_key(JUDGE_DOWNLOAD)
                                                                            && let Err(e) = backend.start_download_judge()
                                                                        {
                                                                            this.error = Some(e);
                                                                            cx.notify();
                                                                            return;
                                                                        }
                                                                        this.judge_saving = true;
                                                                        cx.notify();
                                                                        let (tx, rx) = tokio::sync::oneshot::channel();
                                                                        let app = backend.app.clone();
                                                                        backend.tokio.spawn(async move {
                                                                            let res = app
                                                                                .update_judge(Some(enable), None)
                                                                                .await
                                                                                .map_err(|e| format!("{e:#}"));
                                                                            let _ = tx.send(res);
                                                                        });
                                                                        cx.spawn(async move |this, cx| {
                                                                            let res = rx.await;
                                                                            let _ = this.update(cx, |this, cx| {
                                                                                this.judge_saving = false;
                                                                                if let Ok(Err(e)) = res {
                                                                                    this.error = Some(e);
                                                                                }
                                                                                cx.notify();
                                                                            });
                                                                        })
                                                                        .detach();
                                                                    },
                                                                )),
                                                        )
                                                        .when(judge_warns, |box_| {
                                                            box_.child(
                                                                div()
                                                                    .text_xs()
                                                                    .text_color(p.warn)
                                                                    .child("Note: your chosen model + d3-mini exceed the memory budget together; pick a smaller model or leave the judge off."),
                                                            )
                                                        }),
                                                )
                                            })
                                            .into_any_element()
                                    }
                                }),
                        ),
                ),
            )
            // Sticky footer navigation
            .child(
                h_flex()
                    .flex_shrink_0()
                    .px_5()
                    .py_3()
                    .justify_between()
                    .bg(p.bg)
                    .border_t_1()
                    .border_color(p.line)
                    .child(
                        Button::new("setup-back")
                            .label("Back")
                            .disabled(cur_ix == 0)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.go_to_step(this.step.saturating_sub(1), cx);
                            })),
                    )
                    .child(if cur_step == SetupStep::Start {
                        Button::new("setup-finish")
                            .primary()
                            .label(next_button_label)
                            .disabled(!can_start)
                            .when_some(start_disabled_tip, |btn, tip| btn.tooltip(tip))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                let target = match mode {
                                    AppMode::Chat => FinishTarget::Chat,
                                    AppMode::Server => FinishTarget::ServerConnect,
                                };
                                this.finish_setup(
                                    target,
                                    finish_proj_id.clone(),
                                    finish_model_id.clone(),
                                    window,
                                    cx,
                                );
                            }))
                            .into_any_element()
                    } else {
                        Button::new("setup-next")
                            .primary()
                            .label(next_button_label)
                            .on_click(cx.listener(|this, _, _, cx| {
                                let max = this.steps().len().saturating_sub(1);
                                this.go_to_step((this.step + 1).min(max), cx);
                            }))
                            .into_any_element()
                    }),
            )
            .into_any_element()
    }
}

