//! Top-level Automations view: split-pane scheduled tasks manager where users (and agents via
//! host tools / MCP) can create, inspect, pause, trigger, edit, and delete recurring or one-shot
//! agent automations.

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use chrono::{Local, NaiveDateTime, TimeZone};
use gpui_kit::assets::IconName;
use gpui_kit::component::Disableable;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::{Input, InputEvent, InputState, Textarea, TextareaState};
use gpui_kit::component::menu::{ContextMenuExt, PopupMenuItem};
use gpui_kit::component::scroll::ScrollableElement;
use gpui_kit::component::theme::{ActiveTheme, ThemeMode};
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{Icon, Sizable, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    App, AppContext, Context, Entity, FocusHandle, Focusable, InteractiveElement, IntoElement,
    KeyDownEvent, ParentElement, Render, ScrollHandle, SharedString, StatefulInteractiveElement,
    Styled, Subscription, Window, div, hsla, px,
};
use superviser_backend::automations::{parse_hh_mm, weekday_short};
use superviser_backend::{
    AppEvent, AutomationCreator, AutomationEngine, AutomationRecord, AutomationSchedule,
    AutomationStatus, AutomationThreadMode, CreateAutomationRequest, EventMask,
    UpdateAutomationRequest,
};
use crate::backend::{Backend, MutexExt};
use crate::settings::SettingsTab;
use crate::theme::palette;
use crate::windows::{close_settings_overlay, open_chat_thread, open_settings};
use crate::{Dismiss, FocusSearch};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ListFilter {
    All,
    Active,
    Paused,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScheduleKind {
    Interval,
    Daily,
    Weekly,
    Once,
    Cron,
}

impl ScheduleKind {
    const ALL: &'static [Self] = &[
        Self::Interval,
        Self::Daily,
        Self::Weekly,
        Self::Once,
        Self::Cron,
    ];

    fn label(self) -> &'static str {
        match self {
            Self::Interval => "Interval",
            Self::Daily => "Daily",
            Self::Weekly => "Weekly",
            Self::Once => "Once",
            Self::Cron => "Cron",
        }
    }
}

struct AutomationEditor {
    editing_id: Option<String>,
    initial_name: String,
    initial_prompt: String,
    dirty: bool,
    name_input: Entity<InputState>,
    prompt_input: Entity<TextareaState>,
    pre_check_input: Entity<InputState>,
    project_id: String,
    schedule_kind: ScheduleKind,
    interval_input: Entity<InputState>,
    time_input: Entity<InputState>,
    weekdays: Vec<u8>,
    once_input: Entity<InputState>,
    cron_input: Entity<InputState>,
    engine: AutomationEngine,
    thread_mode: AutomationThreadMode,
    use_worktree: bool,
    notify_on_run: bool,
    enabled: bool,
    error: Option<String>,
    _subs: Vec<Subscription>,
}

struct StarterTemplate {
    name: &'static str,
    subtitle: &'static str,
    schedule_kind: ScheduleKind,
    interval_mins: &'static str,
    time_hhmm: &'static str,
    weekdays: &'static [u8],
    prompt: &'static str,
}

const STARTER_TEMPLATES: &[StarterTemplate] = &[
    StarterTemplate {
        name: "Morning repo digest",
        subtitle: "Weekdays at 09:00 · Summarize recent commits, dirty files & TODOs",
        schedule_kind: ScheduleKind::Weekly,
        interval_mins: "60",
        time_hhmm: "09:00",
        weekdays: &[1, 2, 3, 4, 5],
        prompt: "Review recent git commits from the last 24 hours, check working tree status, and summarize open TODOs or blockers in a concise morning digest.",
    },
    StarterTemplate {
        name: "Periodic test & lint check",
        subtitle: "Every 60 min · Run tests and report any regressions",
        schedule_kind: ScheduleKind::Interval,
        interval_mins: "60",
        time_hhmm: "09:00",
        weekdays: &[1, 2, 3, 4, 5],
        prompt: "Run the project's test suite and linter. If everything passes, report a brief all-clear; if anything fails, diagnose the root cause and list exact failing files and lines.",
    },
    StarterTemplate {
        name: "Weekly dependency & hygiene review",
        subtitle: "Mondays at 10:00 · Check outdated deps and stale branches",
        schedule_kind: ScheduleKind::Weekly,
        interval_mins: "60",
        time_hhmm: "10:00",
        weekdays: &[1],
        prompt: "Check for outdated dependencies, security advisories, and merged/stale local git branches. Summarize recommended cleanups without making destructive changes.",
    },
];

pub struct AutomationsView {
    backend: Arc<Backend>,
    focus_handle: FocusHandle,
    filter: ListFilter,
    search_input: Entity<InputState>,
    selected_id: Option<String>,
    editor: Option<AutomationEditor>,
    last_esc_discard_editor: Option<std::time::Instant>,
    confirm_delete_id: Option<String>,
    launching_ids: std::collections::HashSet<String>,
    notice: Option<(String, bool)>,
    list_scroll: ScrollHandle,
    detail_scroll: ScrollHandle,
    _subs: Vec<Subscription>,
}

impl Focusable for AutomationsView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl AutomationsView {
    pub fn new(backend: Arc<Backend>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let focus_handle = cx.focus_handle();
        let search_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("Filter automations…"));
        let search_sub = cx.subscribe_in(
            &search_input,
            window,
            |_this, _, event: &InputEvent, _window, cx| {
                if matches!(event, InputEvent::Change) {
                    cx.notify();
                }
            },
        );

        let selected_id = backend.app.automations.list().first().map(|r| r.id.clone());

        let mut rx = backend.app.bus.subscribe_filtered(
            EventMask::AUTOMATIONS
                | EventMask::PROJECTS
                | EventMask::PROVIDERS
                | EventMask::STATUS
                | EventMask::CHAT,
        );
        cx.spawn(async move |this, cx| {
            while let Some(event) = rx.recv().await {
                if this.upgrade().is_none() {
                    break;
                }
                if matches!(
                    event.as_ref(),
                    AppEvent::Automations
                        | AppEvent::Projects
                        | AppEvent::Providers
                        | AppEvent::Status(_)
                        | AppEvent::Chat(superviser_backend::ChatEvent::State { .. })
                ) {
                    let alive = this
                        .update(cx, |this, cx| {
                            if let Some(sel) = &this.selected_id
                                && this.backend.app.automations.get(sel).is_none()
                            {
                                this.selected_id = this
                                    .backend
                                    .app
                                    .automations
                                    .list()
                                    .first()
                                    .map(|r| r.id.clone());
                            } else if this.selected_id.is_none() && this.editor.is_none() {
                                this.selected_id = this
                                    .backend
                                    .app
                                    .automations
                                    .list()
                                    .first()
                                    .map(|r| r.id.clone());
                            }
                            cx.notify();
                        })
                        .is_ok();
                    if !alive {
                        break;
                    }
                }
            }
        })
        .detach();

        Self {
            backend,
            focus_handle,
            filter: ListFilter::All,
            search_input,
            selected_id,
            editor: None,
            last_esc_discard_editor: None,
            confirm_delete_id: None,
            launching_ids: std::collections::HashSet::new(),
            notice: None,
            list_scroll: ScrollHandle::new(),
            detail_scroll: ScrollHandle::new(),
            _subs: vec![search_sub],
        }
    }

    pub fn focus(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.focus_handle.focus(window, cx);
    }

    fn open_new_editor(
        &mut self,
        template: Option<&StarterTemplate>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let default_project_id = self
            .backend
            .app
            .settings
            .lock_or_recover()
            .projects
            .first()
            .map(|p| p.id.clone())
            .unwrap_or_default();

        let init_name = template.map(|t| t.name).unwrap_or("");
        let init_prompt = template.map(|t| t.prompt).unwrap_or("");
        let schedule_kind = template
            .map(|t| t.schedule_kind)
            .unwrap_or(ScheduleKind::Daily);
        let interval_val = template.map(|t| t.interval_mins).unwrap_or("60");
        let time_val = template.map(|t| t.time_hhmm).unwrap_or("09:00");
        let weekdays = template
            .map(|t| t.weekdays.to_vec())
            .unwrap_or_else(|| vec![1, 2, 3, 4, 5]);
        let default_once = (Local::now() + chrono::Duration::hours(1))
            .format("%Y-%m-%d %H:%M")
            .to_string();

        self.open_editor_with_values(
            None,
            init_name,
            init_prompt,
            "",
            default_project_id,
            schedule_kind,
            interval_val,
            time_val,
            weekdays,
            &default_once,
            "0 9 * * 1-5",
            AutomationEngine::Auto,
            AutomationThreadMode::NewThread,
            false,
            true,
            true,
            window,
            cx,
        );
    }

    fn open_edit_editor(
        &mut self,
        rec: &AutomationRecord,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut interval_val = "60".to_string();
        let mut time_val = "09:00".to_string();
        let mut weekdays = vec![1, 2, 3, 4, 5];
        let mut once_val = (Local::now() + chrono::Duration::hours(1))
            .format("%Y-%m-%d %H:%M")
            .to_string();
        let mut cron_val = "0 9 * * 1-5".to_string();

        let schedule_kind = match &rec.schedule {
            AutomationSchedule::Interval { every_minutes } => {
                interval_val = every_minutes.to_string();
                ScheduleKind::Interval
            }
            AutomationSchedule::Daily { hour, minute } => {
                time_val = format!("{:02}:{:02}", hour, minute);
                ScheduleKind::Daily
            }
            AutomationSchedule::Weekly {
                weekdays: days,
                hour,
                minute,
            } => {
                weekdays = days.clone();
                time_val = format!("{:02}:{:02}", hour, minute);
                ScheduleKind::Weekly
            }
            AutomationSchedule::Once { at_unix } => {
                if let Some(dt) = Local.timestamp_opt(*at_unix as i64, 0).single() {
                    once_val = dt.format("%Y-%m-%d %H:%M").to_string();
                }
                ScheduleKind::Once
            }
            AutomationSchedule::Cron { expression } => {
                cron_val = expression.clone();
                ScheduleKind::Cron
            }
        };

        self.open_editor_with_values(
            Some(rec.id.clone()),
            &rec.name,
            &rec.prompt,
            rec.pre_check_command.as_deref().unwrap_or(""),
            rec.project_id.clone(),
            schedule_kind,
            &interval_val,
            &time_val,
            weekdays,
            &once_val,
            &cron_val,
            rec.engine.clone(),
            rec.thread_mode,
            rec.use_worktree,
            rec.notify_on_run,
            rec.enabled,
            window,
            cx,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn open_editor_with_values(
        &mut self,
        editing_id: Option<String>,
        name: &str,
        prompt: &str,
        pre_check: &str,
        project_id: String,
        schedule_kind: ScheduleKind,
        interval_val: &str,
        time_val: &str,
        weekdays: Vec<u8>,
        once_val: &str,
        cron_val: &str,
        engine: AutomationEngine,
        thread_mode: AutomationThreadMode,
        use_worktree: bool,
        notify_on_run: bool,
        enabled: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let name_input = cx.new(|cx| {
            let mut s = InputState::new(window, cx).placeholder("e.g. Morning PR & CI digest");
            s.set_value(name.to_string(), window, cx);
            s
        });
        let prompt_input = cx.new(|cx| {
            let mut s = TextareaState::new(window, cx)
                .placeholder("Describe what the agent should do each time this automation runs…")
                .rows(5)
                .auto_grow(4, 12);
            s.set_value(prompt.to_string(), window, cx);
            s
        });
        let pre_check_input = cx.new(|cx| {
            let mut s = InputState::new(window, cx)
                .placeholder("Optional shell check (exit 0 to wake agent, e.g. test -n \"$(git status --porcelain)\")");
            s.set_value(pre_check.to_string(), window, cx);
            s
        });
        let interval_input = cx.new(|cx| {
            let mut s = InputState::new(window, cx).placeholder("Minutes (e.g. 60)");
            s.set_value(interval_val.to_string(), window, cx);
            s
        });
        let time_input = cx.new(|cx| {
            let mut s = InputState::new(window, cx).placeholder("HH:MM (24h, e.g. 09:00)");
            s.set_value(time_val.to_string(), window, cx);
            s
        });
        let once_input = cx.new(|cx| {
            let mut s = InputState::new(window, cx).placeholder("YYYY-MM-DD HH:MM");
            s.set_value(once_val.to_string(), window, cx);
            s
        });
        let cron_input = cx.new(|cx| {
            let mut s = InputState::new(window, cx).placeholder("0 9 * * 1-5");
            s.set_value(cron_val.to_string(), window, cx);
            s
        });

        let cron_sub = cx.subscribe_in(
            &cron_input,
            window,
            |this, _, event: &InputEvent, _window, cx| {
                if matches!(event, InputEvent::Change) {
                    if let Some(ed) = this.editor.as_mut() {
                        ed.dirty = true;
                        ed.error = None;
                    }
                    cx.notify();
                }
            },
        );
        let time_sub = cx.subscribe_in(
            &time_input,
            window,
            |this, _, event: &InputEvent, _window, cx| {
                if matches!(event, InputEvent::Change) {
                    if let Some(ed) = this.editor.as_mut() {
                        ed.dirty = true;
                        ed.error = None;
                    }
                    cx.notify();
                }
            },
        );
        let interval_sub = cx.subscribe_in(
            &interval_input,
            window,
            |this, _, event: &InputEvent, _window, cx| {
                if matches!(event, InputEvent::Change) {
                    if let Some(ed) = this.editor.as_mut() {
                        ed.dirty = true;
                        ed.error = None;
                    }
                    cx.notify();
                }
            },
        );
        let once_sub = cx.subscribe_in(
            &once_input,
            window,
            |this, _, event: &InputEvent, _window, cx| {
                if matches!(event, InputEvent::Change) {
                    if let Some(ed) = this.editor.as_mut() {
                        ed.dirty = true;
                        ed.error = None;
                    }
                    cx.notify();
                }
            },
        );
        let name_sub = cx.subscribe_in(
            &name_input,
            window,
            |this, _, event: &InputEvent, _window, cx| {
                if matches!(event, InputEvent::Change) {
                    if let Some(ed) = this.editor.as_mut() {
                        ed.dirty = true;
                        ed.error = None;
                    }
                    cx.notify();
                }
            },
        );
        let prompt_sub = cx.subscribe_in(
            &prompt_input,
            window,
            |this, _, event: &InputEvent, _window, cx| {
                if matches!(event, InputEvent::Change) {
                    if let Some(ed) = this.editor.as_mut() {
                        ed.dirty = true;
                        ed.error = None;
                    }
                    cx.notify();
                }
            },
        );

        let pre_check_sub = cx.subscribe_in(
            &pre_check_input,
            window,
            |this, _, event: &InputEvent, _window, cx| {
                if matches!(event, InputEvent::Change) {
                    if let Some(ed) = this.editor.as_mut() {
                        ed.dirty = true;
                        ed.error = None;
                    }
                    cx.notify();
                }
            },
        );

        name_input.update(cx, |s, cx| s.focus(window, cx));
        self.confirm_delete_id = None;
        self.notice = None;
        self.editor = Some(AutomationEditor {
            editing_id,
            initial_name: name.trim().to_string(),
            initial_prompt: prompt.trim().to_string(),
            dirty: false,
            name_input,
            prompt_input,
            pre_check_input,
            project_id,
            schedule_kind,
            interval_input,
            time_input,
            weekdays,
            once_input,
            cron_input,
            engine,
            thread_mode,
            use_worktree,
            notify_on_run,
            enabled,
            error: None,
            _subs: vec![
                cron_sub,
                time_sub,
                interval_sub,
                once_sub,
                name_sub,
                prompt_sub,
                pre_check_sub,
            ],
        });
        cx.notify();
    }

    fn parse_editor_schedule(editor: &AutomationEditor, cx: &App) -> anyhow::Result<AutomationSchedule> {
        match editor.schedule_kind {
            ScheduleKind::Interval => {
                let raw = editor.interval_input.read(cx).value();
                let mins: u32 = raw
                    .trim()
                    .parse()
                    .map_err(|_| anyhow::anyhow!("Enter a valid number of minutes (1–43200)."))?;
                AutomationSchedule::Interval {
                    every_minutes: mins,
                }
                .normalized()
            }
            ScheduleKind::Daily => {
                let raw = editor.time_input.read(cx).value();
                let (hour, minute) = parse_hh_mm(raw.as_ref())?;
                AutomationSchedule::Daily { hour, minute }.normalized()
            }
            ScheduleKind::Weekly => {
                let raw = editor.time_input.read(cx).value();
                let (hour, minute) = parse_hh_mm(raw.as_ref())?;
                AutomationSchedule::Weekly {
                    weekdays: editor.weekdays.clone(),
                    hour,
                    minute,
                }
                .normalized()
            }
            ScheduleKind::Once => {
                let raw = editor.once_input.read(cx).value();
                let trimmed = raw.trim();
                let naive = NaiveDateTime::parse_from_str(trimmed, "%Y-%m-%d %H:%M")
                    .or_else(|_| NaiveDateTime::parse_from_str(trimmed, "%Y-%m-%dT%H:%M"))
                    .or_else(|_| NaiveDateTime::parse_from_str(trimmed, "%Y-%m-%d %H:%M:%S"))
                    .map_err(|_| {
                        anyhow::anyhow!("Enter date & time as YYYY-MM-DD HH:MM (24-hour local time).")
                    })?;
                let local_dt = Local
                    .from_local_datetime(&naive)
                    .earliest()
                    .ok_or_else(|| anyhow::anyhow!("Invalid local date/time."))?;
                let at_unix = local_dt.timestamp().max(0) as u64;
                AutomationSchedule::Once { at_unix }.normalized()
            }
            ScheduleKind::Cron => {
                let raw = editor.cron_input.read(cx).value();
                AutomationSchedule::Cron {
                    expression: raw.to_string(),
                }
                .normalized()
            }
        }
    }

    fn save_editor(&mut self, cx: &mut Context<Self>) {
        let Some(editor) = self.editor.as_ref() else {
            return;
        };
        let name = editor.name_input.read(cx).value().to_string();
        let prompt = editor.prompt_input.read(cx).value().to_string();
        let project_id = editor.project_id.clone();
        if project_id.trim().is_empty() || self.backend.app.project(&project_id).is_none() {
            if let Some(ed) = self.editor.as_mut() {
                ed.error = Some("Select a project before saving this automation.".into());
            }
            cx.notify();
            return;
        }
        let schedule = match Self::parse_editor_schedule(editor, cx) {
            Ok(s) => s,
            Err(e) => {
                if let Some(ed) = self.editor.as_mut() {
                    ed.error = Some(format!("{e:#}"));
                }
                cx.notify();
                return;
            }
        };
        let editing_id = editor.editing_id.clone();
        let pre_check_command = editor.pre_check_input.read(cx).value().trim().to_string();
        let engine = editor.engine.clone();
        let thread_mode = editor.thread_mode;
        let use_worktree = editor.use_worktree;
        let notify_on_run = editor.notify_on_run;
        let enabled = editor.enabled;

        let res = if let Some(id) = editing_id {
            self.backend.app.automations.update(
                &id,
                UpdateAutomationRequest {
                    name: Some(name),
                    prompt: Some(prompt),
                    pre_check_command: Some(pre_check_command),
                    project_id: Some(project_id),
                    schedule: Some(schedule),
                    engine: Some(engine),
                    thread_mode: Some(thread_mode),
                    use_worktree: Some(use_worktree),
                    enabled: Some(enabled),
                    notify_on_run: Some(notify_on_run),
                },
            )
        } else {
            self.backend.app.automations.create(CreateAutomationRequest {
                name,
                prompt,
                pre_check_command: (!pre_check_command.is_empty()).then_some(pre_check_command),
                project_id,
                schedule,
                engine,
                thread_mode,
                reuse_session_id: None,
                use_worktree,
                enabled,
                notify_on_run,
                created_by: AutomationCreator::User,
            })
        };

        match res {
            Ok(saved) => {
                let msg = if self.editor.as_ref().and_then(|e| e.editing_id.as_ref()).is_some() {
                    format!("Updated \"{}\".", saved.name)
                } else {
                    format!("Created \"{}\".", saved.name)
                };
                self.selected_id = Some(saved.id);
                self.editor = None;
                self.last_esc_discard_editor = None;
                self.notice = Some((msg, false));
                cx.notify();
            }
            Err(e) => {
                if let Some(ed) = self.editor.as_mut() {
                    ed.error = Some(format!("{e:#}"));
                }
                cx.notify();
            }
        }
    }

    fn try_close_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(ed) = self.editor.as_ref() else {
            return true;
        };
        let cur_name = ed.name_input.read(cx).value().trim().to_string();
        let cur_prompt = ed.prompt_input.read(cx).value().trim().to_string();
        let has_draft = if ed.editing_id.is_some() {
            ed.dirty || cur_name != ed.initial_name || cur_prompt != ed.initial_prompt
        } else {
            ed.dirty || !cur_name.is_empty() || !cur_prompt.is_empty()
        };
        let confirmed = self
            .last_esc_discard_editor
            .is_some_and(|t| t.elapsed() < std::time::Duration::from_secs(4));
        if has_draft && !confirmed {
            self.last_esc_discard_editor = Some(std::time::Instant::now());
            self.notice = Some((
                "Unsaved automation edits — save, or click Cancel / press Esc again to discard."
                    .into(),
                false,
            ));
            self.focus_handle.focus(window, cx);
            cx.notify();
            return false;
        }
        self.last_esc_discard_editor = None;
        self.editor = None;
        self.notice = None;
        self.focus_handle.focus(window, cx);
        cx.notify();
        true
    }

    fn trigger_run_now(&mut self, id: String, cx: &mut Context<Self>) {
        if !self.launching_ids.insert(id.clone()) {
            return;
        }
        cx.notify();
        let id_done = id.clone();
        let rx = self.backend.run_automation_now(id);
        cx.spawn(async move |this, cx| {
            let result = rx.await;
            let _ = this.update(cx, |this, cx| {
                this.launching_ids.remove(&id_done);
                match result {
                    Ok(Ok(run)) if run.ok => {
                        this.notice = Some(("Automation launched in Chat.".into(), false));
                    }
                    Ok(Ok(run)) => {
                        this.notice = Some((
                            run.error.unwrap_or_else(|| "Automation run failed.".into()),
                            true,
                        ));
                    }
                    Ok(Err(e)) => {
                        this.notice = Some((e, true));
                    }
                    Err(_) => {
                        this.notice = Some(("Automation launch was cancelled.".into(), true));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn toggle_enabled(&mut self, id: &str, enabled: bool, cx: &mut Context<Self>) {
        match self.backend.app.automations.set_enabled(id, enabled) {
            Ok(rec) => {
                self.notice = Some((
                    if rec.enabled {
                        format!("Resumed \"{}\".", rec.name)
                    } else {
                        format!("Paused \"{}\".", rec.name)
                    },
                    false,
                ));
            }
            Err(e) => {
                self.notice = Some((format!("{e:#}"), true));
            }
        }
        cx.notify();
    }

    fn delete_automation(&mut self, id: &str, cx: &mut Context<Self>) {
        if let Some(removed) = self.backend.app.automations.delete(id) {
            self.notice = Some((format!("Deleted \"{}\".", removed.name), false));
        }
        self.confirm_delete_id = None;
        if self.selected_id.as_deref() == Some(id) {
            self.selected_id = self
                .backend
                .app
                .automations
                .list()
                .first()
                .map(|r| r.id.clone());
        }
        cx.notify();
    }

    fn render_editor_pane(
        &self,
        editor: &AutomationEditor,
        p: crate::theme::Palette,
        is_dark: bool,
        cx: &mut Context<Self>,
    ) -> gpui_kit::AnyElement {
        let projects = self.backend.app.settings.lock_or_recover().projects.clone();
        let installed_models = self.backend.app.installed();
        let enabled_subs = self.backend.app.enabled_subscription_providers();
        let is_edit = editor.editing_id.is_some();

        let cron_preview: Option<Result<String, String>> =
            if editor.schedule_kind == ScheduleKind::Cron {
                let raw = editor.cron_input.read(cx).value().to_string();
                let sched = AutomationSchedule::Cron { expression: raw };
                Some(match sched.normalized() {
                    Ok(s) => match s.next_run_after(now_unix_secs()) {
                        Some(ts) => Ok(format!("Next run: {}", format_local_datetime(ts))),
                        None => Err("No upcoming run within 4 years.".into()),
                    },
                    Err(e) => Err(format!("{e:#}")),
                })
            } else {
                None
            };

        let section_label = |label: &'static str| {
            div()
                .text_xs()
                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                .text_color(p.muted)
                .child(label)
        };

        let chip_btn = |id: SharedString, active: bool, label: String| {
            div()
                .id(id)
                .px_2p5()
                .py_1()
                .rounded(crate::design::radius::SM)
                .cursor_pointer()
                .text_xs()
                .font_weight(gpui_kit::FontWeight::MEDIUM)
                .bg(if active { p.accent } else { p.chip })
                .text_color(if active { p.accent_text } else { p.text })
                .border_1()
                .border_color(if active { p.accent } else { p.line })
                .when(!active, |el| el.hover(move |d| d.bg(p.hover)))
                .child(label)
        };

        v_flex()
            .size_full()
            .child(
                // Top editor bar
                h_flex()
                    .w_full()
                    .px_6()
                    .py_3p5()
                    .justify_between()
                    .items_center()
                    .border_b_1()
                    .border_color(p.line)
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(
                                Icon::new(IconName::Clock)
                                    .size(px(16.0))
                                    .text_color(p.accent),
                            )
                            .child(
                                div()
                                    .text_base()
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .text_color(p.text)
                                    .child(if is_edit {
                                        "Edit Automation"
                                    } else {
                                        "New automation"
                                    }),
                            ),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .child(
                                Button::new("auto-editor-cancel")
                                    .ghost()
                                    .small()
                                    .label("Cancel")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.try_close_editor(window, cx);
                                    })),
                            )
                            .child(
                                Button::new("auto-editor-save")
                                    .primary()
                                    .small()
                                    .icon(IconName::Check)
                                    .label(if is_edit {
                                        "Save Changes"
                                    } else {
                                        "Create Automation"
                                    })
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.save_editor(cx);
                                    })),
                            ),
                    ),
            )
            // Pin validation errors above the scroll container so clicking Save while scrolled
            // down never hides the error banner above the fold.
            .when_some(editor.error.clone(), |col, err| {
                col.child(
                    div().px_6().pt_3().max_w(px(760.0)).child(
                        h_flex()
                            .w_full()
                            .px_3()
                            .py_2()
                            .gap_2()
                            .items_center()
                            .rounded(crate::design::radius::MD)
                            .bg(p.bad.opacity(0.14))
                            .border_1()
                            .border_color(p.bad.opacity(0.45))
                            .child(
                                Icon::new(IconName::CircleAlert)
                                    .size(px(14.0))
                                    .text_color(p.bad),
                            )
                            .child(div().text_xs().text_color(p.text).child(err)),
                    ),
                )
            })
            .child(
                v_flex()
                    .id("auto-editor-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scrollbar()
                    .px_6()
                    .py_5()
                    .gap_4()
                    .max_w(px(760.0))
                    // Name
                    .child(
                        v_flex()
                            .gap_1p5()
                            .child(section_label("NAME"))
                            .child(Input::new(&editor.name_input)),
                    )
                    // Project selector
                    .child(
                        v_flex()
                            .gap_1p5()
                            .child(section_label("PROJECT"))
                            .child(if projects.is_empty() {
                                h_flex()
                                    .p_3()
                                    .gap_2p5()
                                    .items_center()
                                    .justify_between()
                                    .rounded(crate::design::radius::MD)
                                    .bg(p.surface_subtle)
                                    .border_1()
                                    .border_color(p.line)
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(p.muted)
                                            .child("Add a project first to attach scheduled tasks."),
                                    )
                                    .child(
                                        Button::new("auto-editor-open-projects")
                                            .small()
                                            .ghost()
                                            .label("Open Projects…")
                                            .on_click(|_, _, cx| {
                                                open_settings(Some(SettingsTab::Projects), cx);
                                            }),
                                    )
                                    .into_any_element()
                            } else {
                                h_flex()
                                    .flex_wrap()
                                    .gap_1p5()
                                    .children(projects.iter().enumerate().map(|(i, proj)| {
                                        let active = editor.project_id == proj.id;
                                        let pid = proj.id.clone();
                                        chip_btn(
                                            SharedString::from(format!("auto-ed-proj-{i}")),
                                            active,
                                            proj.name.clone(),
                                        )
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            if let Some(ed) = this.editor.as_mut() {
                                                ed.project_id = pid.clone();
                                                ed.dirty = true;
                                                ed.error = None;
                                            }
                                            cx.notify();
                                        }))
                                    }))
                                    .into_any_element()
                            }),
                    )
                    // Schedule
                    .child(
                        v_flex()
                            .gap_2()
                            .p_3p5()
                            .rounded(crate::design::radius::MD)
                            .bg(p.surface_subtle)
                            .border_1()
                            .border_color(p.line)
                            .child(section_label("SCHEDULE"))
                            .child(
                                h_flex()
                                    .w_full()
                                    .p(px(2.0))
                                    .gap(px(2.0))
                                    .rounded(crate::design::radius::MD)
                                    .bg(if is_dark { p.bg } else { p.chip })
                                    .border_1()
                                    .border_color(p.line)
                                    .children(ScheduleKind::ALL.iter().enumerate().map(
                                        |(i, &kind)| {
                                            let active = editor.schedule_kind == kind;
                                            h_flex()
                                                .id(("auto-sched-kind", i))
                                                .flex_1()
                                                .h(px(26.0))
                                                .justify_center()
                                                .items_center()
                                                .rounded(crate::design::radius::SM)
                                                .cursor_pointer()
                                                .text_xs()
                                                .font_weight(gpui_kit::FontWeight::MEDIUM)
                                                .bg(if active {
                                                    p.panel
                                                } else {
                                                    hsla(0.0, 0.0, 0.0, 0.0)
                                                })
                                                .text_color(if active { p.text } else { p.muted })
                                                .when(active, |el| {
                                                    el.border_1().border_color(p.line)
                                                })
                                                .when(!active, |el| {
                                                    el.hover(move |d| {
                                                        d.bg(p.hover).text_color(p.text)
                                                    })
                                                })
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    if let Some(ed) = this.editor.as_mut() {
                                                        ed.schedule_kind = kind;
                                                        ed.dirty = true;
                                                        ed.error = None;
                                                    }
                                                    cx.notify();
                                                }))
                                                .child(kind.label())
                                        },
                                    )),
                            )
                            .child(match editor.schedule_kind {
                                ScheduleKind::Interval => v_flex()
                                    .gap_2()
                                    .child(
                                        h_flex().gap_1p5().flex_wrap().children(
                                            [
                                                ("15 min", "15"),
                                                ("30 min", "30"),
                                                ("1 hour", "60"),
                                                ("6 hours", "360"),
                                                ("24 hours", "1440"),
                                            ]
                                            .iter()
                                            .enumerate()
                                            .map(|(i, (lbl, val))| {
                                                let current = editor
                                                    .interval_input
                                                    .read(cx)
                                                    .value()
                                                    .trim()
                                                    == *val;
                                                let preset = (*val).to_string();
                                                chip_btn(
                                                    SharedString::from(format!(
                                                        "auto-iv-preset-{i}"
                                                    )),
                                                    current,
                                                    (*lbl).into(),
                                                )
                                                .on_click(cx.listener(
                                                    move |this, _, window, cx| {
                                                        if let Some(ed) = this.editor.as_ref() {
                                                            ed.interval_input.update(
                                                                cx,
                                                                |s, cx| {
                                                                    s.set_value(
                                                                        preset.clone(),
                                                                        window,
                                                                        cx,
                                                                    );
                                                                },
                                                            );
                                                        }
                                                        cx.notify();
                                                    },
                                                ))
                                            }),
                                        ),
                                    )
                                    .child(
                                        h_flex()
                                            .gap_2()
                                            .items_center()
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(p.muted)
                                                    .child("Every"),
                                            )
                                            .child(
                                                div()
                                                    .w(px(120.0))
                                                    .child(Input::new(&editor.interval_input)),
                                            )
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(p.muted)
                                                    .child("minutes"),
                                            ),
                                    )
                                    .into_any_element(),
                                ScheduleKind::Daily => v_flex()
                                    .gap_2()
                                    .child(
                                        h_flex()
                                            .gap_2()
                                            .items_center()
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(p.muted)
                                                    .child("Local time (24h):"),
                                            )
                                            .child(
                                                div()
                                                    .w(px(120.0))
                                                    .child(Input::new(&editor.time_input)),
                                            )
                                            .children(
                                                ["08:00", "09:00", "12:00", "18:00"]
                                                    .iter()
                                                    .enumerate()
                                                    .map(|(i, t)| {
                                                        let active = editor
                                                            .time_input
                                                            .read(cx)
                                                            .value()
                                                            .trim()
                                                            == *t;
                                                        let val = (*t).to_string();
                                                        chip_btn(
                                                            SharedString::from(format!(
                                                                "auto-daily-preset-{i}"
                                                            )),
                                                            active,
                                                            val.clone(),
                                                        )
                                                        .on_click(cx.listener(
                                                            move |this, _, window, cx| {
                                                                if let Some(ed) =
                                                                    this.editor.as_ref()
                                                                {
                                                                    ed.time_input.update(
                                                                        cx,
                                                                        |s, cx| {
                                                                            s.set_value(
                                                                                val.clone(),
                                                                                window,
                                                                                cx,
                                                                            );
                                                                        },
                                                                    );
                                                                }
                                                                cx.notify();
                                                            },
                                                        ))
                                                    }),
                                            ),
                                    )
                                    .into_any_element(),
                                ScheduleKind::Weekly => v_flex()
                                    .gap_2p5()
                                    .child(h_flex().gap_1p5().flex_wrap().children(
                                        (1u8..=7u8).map(|day| {
                                            let active = editor.weekdays.contains(&day);
                                            chip_btn(
                                                SharedString::from(format!("auto-wk-day-{day}")),
                                                active,
                                                weekday_short(day).into(),
                                            )
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                if let Some(ed) = this.editor.as_mut() {
                                                    if let Some(pos) =
                                                        ed.weekdays.iter().position(|d| *d == day)
                                                    {
                                                        if ed.weekdays.len() > 1 {
                                                            ed.weekdays.remove(pos);
                                                            ed.dirty = true;
                                                            ed.error = None;
                                                        }
                                                    } else {
                                                        ed.weekdays.push(day);
                                                        ed.weekdays.sort_unstable();
                                                        ed.dirty = true;
                                                        ed.error = None;
                                                    }
                                                }
                                                cx.notify();
                                            }))
                                        }),
                                    ))
                                    .child(
                                        h_flex()
                                            .gap_2()
                                            .items_center()
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(p.muted)
                                                    .child("Local time (24h):"),
                                            )
                                            .child(
                                                div()
                                                    .w(px(120.0))
                                                    .child(Input::new(&editor.time_input)),
                                            ),
                                    )
                                    .into_any_element(),
                                ScheduleKind::Once => v_flex()
                                    .gap_2()
                                    .child(
                                        h_flex().gap_1p5().flex_wrap().children(
                                            [
                                                ("In 15 min", 15i64),
                                                ("In 1 hour", 60),
                                                ("In 3 hours", 180),
                                            ]
                                            .iter()
                                            .enumerate()
                                            .map(|(i, (lbl, mins))| {
                                                let mins = *mins;
                                                chip_btn(
                                                    SharedString::from(format!(
                                                        "auto-once-preset-{i}"
                                                    )),
                                                    false,
                                                    (*lbl).into(),
                                                )
                                                .on_click(cx.listener(
                                                    move |this, _, window, cx| {
                                                        let target = (Local::now()
                                                            + chrono::Duration::minutes(mins))
                                                        .format("%Y-%m-%d %H:%M")
                                                        .to_string();
                                                        if let Some(ed) = this.editor.as_ref() {
                                                            ed.once_input.update(cx, |s, cx| {
                                                                s.set_value(target, window, cx);
                                                            });
                                                        }
                                                        cx.notify();
                                                    },
                                                ))
                                            }),
                                        ),
                                    )
                                    .child(
                                        h_flex()
                                            .gap_2()
                                            .items_center()
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(p.muted)
                                                    .child("Run at (YYYY-MM-DD HH:MM):"),
                                            )
                                            .child(
                                                div()
                                                    .w(px(190.0))
                                                    .child(Input::new(&editor.once_input)),
                                            ),
                                    )
                                    .into_any_element(),
                                ScheduleKind::Cron => v_flex()
                                    .gap_1p5()
                                    .child(Input::new(&editor.cron_input))
                                    .child(
                                        div().text_xs().text_color(p.muted).child(
                                            "5-field local cron: minute hour day-of-month month day-of-week (e.g. `0 9 * * 1-5`).",
                                        ),
                                    )
                                    .when_some(cron_preview, |col, prev| match prev {
                                        Ok(ok_txt) => col.child(
                                            div().text_xs().text_color(p.good).child(ok_txt),
                                        ),
                                        Err(err_txt) => col.child(
                                            div().text_xs().text_color(p.bad).child(err_txt),
                                        ),
                                    })
                                    .into_any_element(),
                            }),
                    )
                    // Engine / Agent target
                    .child(
                        v_flex()
                            .gap_1p5()
                            .child(section_label("AGENT & MODEL"))
                            .child(
                                h_flex()
                                    .flex_wrap()
                                    .gap_1p5()
                                    .child(
                                        chip_btn(
                                            "auto-eng-auto".into(),
                                            matches!(editor.engine, AutomationEngine::Auto),
                                            "Local (auto)".into(),
                                        )
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            if let Some(ed) = this.editor.as_mut() {
                                                ed.engine = AutomationEngine::Auto;
                                                ed.dirty = true;
                                                ed.error = None;
                                            }
                                            cx.notify();
                                        })),
                                    )
                                    .children(installed_models.iter().enumerate().map(
                                        |(i, m)| {
                                            let active = matches!(
                                                &editor.engine,
                                                AutomationEngine::Local { model_id: Some(id) }
                                                    if id == &m.id
                                            );
                                            let mid = m.id.clone();
                                            chip_btn(
                                                SharedString::from(format!("auto-eng-loc-{i}")),
                                                active,
                                                m.model.name.clone(),
                                            )
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                if let Some(ed) = this.editor.as_mut() {
                                                    ed.engine = AutomationEngine::Local {
                                                        model_id: Some(mid.clone()),
                                                    };
                                                    ed.dirty = true;
                                                    ed.error = None;
                                                }
                                                cx.notify();
                                            }))
                                        },
                                    ))
                                    .children(enabled_subs.iter().enumerate().map(
                                        |(i, &provider)| {
                                            let active = matches!(
                                                &editor.engine,
                                                AutomationEngine::Subscription {
                                                    provider: p_cur,
                                                    ..
                                                } if *p_cur == provider
                                            );
                                            chip_btn(
                                                SharedString::from(format!("auto-eng-sub-{i}")),
                                                active,
                                                provider.label().into(),
                                            )
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                if let Some(ed) = this.editor.as_mut() {
                                                    ed.engine = AutomationEngine::Subscription {
                                                        provider,
                                                        model_id: None,
                                                    };
                                                    ed.dirty = true;
                                                    ed.error = None;
                                                }
                                                cx.notify();
                                            }))
                                        },
                                    )),
                            ),
                    )
                    // Options
                    .child(
                        v_flex()
                            .gap_2()
                            .child(section_label("EXECUTION OPTIONS"))
                            .child(
                                h_flex()
                                    .flex_wrap()
                                    .gap_1p5()
                                    .child(
                                        chip_btn(
                                            "auto-opt-new-thread".into(),
                                            editor.thread_mode == AutomationThreadMode::NewThread,
                                            "New thread per run".into(),
                                        )
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            if let Some(ed) = this.editor.as_mut() {
                                                ed.thread_mode = AutomationThreadMode::NewThread;
                                                ed.dirty = true;
                                                ed.error = None;
                                            }
                                            cx.notify();
                                        })),
                                    )
                                    .child(
                                        chip_btn(
                                            "auto-opt-reuse-thread".into(),
                                            editor.thread_mode == AutomationThreadMode::ReuseThread,
                                            "Reuse same thread".into(),
                                        )
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            if let Some(ed) = this.editor.as_mut() {
                                                ed.thread_mode = AutomationThreadMode::ReuseThread;
                                                ed.dirty = true;
                                                ed.error = None;
                                            }
                                            cx.notify();
                                        })),
                                    )
                                    .child(
                                        chip_btn(
                                            "auto-opt-worktree".into(),
                                            editor.use_worktree,
                                            if editor.use_worktree {
                                                "✓ Git worktree".into()
                                            } else {
                                                "Git worktree".into()
                                            },
                                        )
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            if let Some(ed) = this.editor.as_mut() {
                                                ed.use_worktree = !ed.use_worktree;
                                                ed.dirty = true;
                                                ed.error = None;
                                            }
                                            cx.notify();
                                        })),
                                    )
                                    .child(
                                        chip_btn(
                                            "auto-opt-notify".into(),
                                            editor.notify_on_run,
                                            if editor.notify_on_run {
                                                "✓ Notifications".into()
                                            } else {
                                                "Notifications off".into()
                                            },
                                        )
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            if let Some(ed) = this.editor.as_mut() {
                                                ed.notify_on_run = !ed.notify_on_run;
                                                ed.dirty = true;
                                                ed.error = None;
                                            }
                                            cx.notify();
                                        })),
                                    )
                                    .child(
                                        chip_btn(
                                            "auto-opt-enabled".into(),
                                            editor.enabled,
                                            if editor.enabled {
                                                "✓ Enabled".into()
                                            } else {
                                                "Start paused".into()
                                            },
                                        )
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            if let Some(ed) = this.editor.as_mut() {
                                                ed.enabled = !ed.enabled;
                                                ed.dirty = true;
                                                ed.error = None;
                                            }
                                            cx.notify();
                                        })),
                                    ),
                            ),
                    )
                    // Zero-token pre-check gate
                    .child(
                        v_flex()
                            .gap_1p5()
                            .child(section_label("ZERO-TOKEN PRE-CHECK GATE (OPTIONAL)"))
                            .child(Input::new(&editor.pre_check_input).small())
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(p.muted)
                                    .child("Runs inside the project sandbox before scheduled ticks. Exit 0 launches the agent (passing stdout as context); non-zero skips with 0 tokens. Manual \"Run now\" bypasses this gate."),
                            ),
                    )
                    // Prompt
                    .child(
                        v_flex()
                            .gap_1p5()
                            .child(section_label("TASK PROMPT"))
                            .child(Textarea::new(&editor.prompt_input)),
                    ),
            )
            .into_any_element()
    }

    fn render_detail_pane(
        &self,
        rec: &AutomationRecord,
        p: crate::theme::Palette,
        cx: &mut Context<Self>,
    ) -> gpui_kit::AnyElement {
        let project_name = self
            .backend
            .app
            .project(&rec.project_id)
            .map(|pr| pr.name)
            .unwrap_or_else(|| "Missing project".into());
        let is_live_busy = rec.status == AutomationStatus::Running
            || rec.last_thread_id.as_deref().is_some_and(|tid| {
                self.backend.app.chats.busy(tid)
            });
        let (status_color, status_label) = if is_live_busy {
            (p.accent, "Running")
        } else {
            match rec.status {
                AutomationStatus::Idle if rec.enabled => (p.good, "Scheduled"),
                AutomationStatus::Idle => (p.muted, "Paused"),
                AutomationStatus::Running => (p.accent, "Launching…"),
                AutomationStatus::Paused => (p.muted, "Paused"),
                AutomationStatus::Interrupted => (p.warn, "Interrupted"),
                AutomationStatus::Error => (p.bad, "Error"),
            }
        };
        let confirming_delete = self.confirm_delete_id.as_deref() == Some(rec.id.as_str());
        let is_agent_created = matches!(rec.created_by, AutomationCreator::Agent { .. });

        let id_run = rec.id.clone();
        let id_toggle = rec.id.clone();
        let next_enabled = !rec.enabled;
        let rec_edit = rec.clone();
        let id_del = rec.id.clone();
        let id_del_confirm = rec.id.clone();

        let next_run_str = rec
            .next_run_at
            .map(|ts| format!("{} ({})", format_local_datetime(ts), format_relative_future(ts)))
            .unwrap_or_else(|| "Not scheduled".into());
        let last_run_str = rec
            .last_run_at
            .map(|ts| format!("{} ({})", format_local_datetime(ts), format_relative_past(ts)))
            .unwrap_or_else(|| "Never".into());

        let meta_card = |label: &'static str, value: String, sub: Option<String>| {
            v_flex()
                .flex_1()
                .min_w(px(160.0))
                .p_3()
                .gap_1()
                .rounded(crate::design::radius::MD)
                .bg(p.surface_subtle)
                .border_1()
                .border_color(p.line)
                .child(
                    div()
                        .text_size(px(10.5))
                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                        .text_color(p.muted)
                        .child(label),
                )
                .child(
                    div()
                        .text_xs()
                        .font_weight(gpui_kit::FontWeight::MEDIUM)
                        .text_color(p.text)
                        .truncate()
                        .child(value),
                )
                .when_some(sub, |col, s| {
                    col.child(
                        div()
                            .text_size(px(11.0))
                            .text_color(p.muted)
                            .truncate()
                            .child(s),
                    )
                })
        };

        v_flex()
            .size_full()
            // Top detail header
            .child(
                h_flex()
                    .w_full()
                    .px_6()
                    .py_3p5()
                    .justify_between()
                    .items_center()
                    .gap_3()
                    .border_b_1()
                    .border_color(p.line)
                    .child(
                        h_flex()
                            .min_w_0()
                            .flex_1()
                            .gap_2p5()
                            .items_center()
                            .child(
                                div()
                                    .size(px(9.0))
                                    .flex_shrink_0()
                                    .rounded_full()
                                    .bg(status_color),
                            )
                            .child(
                                div()
                                    .text_base()
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .text_color(p.text)
                                    .truncate()
                                    .child(rec.name.clone()),
                            )
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .px_2()
                                    .py_0p5()
                                    .rounded(crate::design::radius::XS)
                                    .bg(status_color.opacity(0.15))
                                    .text_size(px(11.0))
                                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                                    .text_color(status_color)
                                    .child(status_label),
                            )
                            .when(is_agent_created, |row| {
                                row.child(
                                    h_flex()
                                        .flex_shrink_0()
                                        .px_2()
                                        .py_0p5()
                                        .gap_1()
                                        .items_center()
                                        .rounded(crate::design::radius::XS)
                                        .bg(p.chip)
                                        .text_size(px(10.5))
                                        .text_color(p.muted)
                                        .child(Icon::new(IconName::Bot).size(px(11.0)))
                                        .child("Created by agent"),
                                )
                            }),
                    )
                    .child(
                        h_flex()
                            .flex_shrink_0()
                            .gap_1p5()
                            .items_center()
                            .child({
                                let is_launching = self.launching_ids.contains(&rec.id);
                                let is_interrupted = rec.status == AutomationStatus::Interrupted;
                                Button::new("auto-detail-run-now")
                                    .primary()
                                    .small()
                                    .disabled(is_launching)
                                    .icon(if is_interrupted {
                                        IconName::RefreshCw
                                    } else {
                                        IconName::Play
                                    })
                                    .label(if is_launching {
                                        "Launching…"
                                    } else if is_interrupted {
                                        "Resume run"
                                    } else {
                                        "Run now"
                                    })
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.trigger_run_now(id_run.clone(), cx);
                                    }))
                            })
                            .child(
                                Button::new("auto-detail-toggle")
                                    .ghost()
                                    .small()
                                    .icon(if rec.enabled {
                                        IconName::Pause
                                    } else {
                                        IconName::Play
                                    })
                                    .label(if rec.enabled { "Pause" } else { "Resume" })
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.toggle_enabled(&id_toggle, next_enabled, cx);
                                    })),
                            )
                            .child(
                                Button::new("auto-detail-edit")
                                    .ghost()
                                    .small()
                                    .icon(IconName::Pencil)
                                    .label("Edit")
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.open_edit_editor(&rec_edit, window, cx);
                                    })),
                            )
                            .child(if confirming_delete {
                                h_flex()
                                    .gap_1()
                                    .child(
                                        Button::new("auto-detail-del-confirm")
                                            .danger()
                                            .small()
                                            .label("Delete?")
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.delete_automation(&id_del_confirm, cx);
                                            })),
                                    )
                                    .child(
                                        Button::new("auto-detail-del-cancel")
                                            .ghost()
                                            .small()
                                            .label("Cancel")
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.confirm_delete_id = None;
                                                cx.notify();
                                            })),
                                    )
                                    .into_any_element()
                            } else {
                                Button::new("auto-detail-del")
                                    .ghost()
                                    .small()
                                    .icon(IconName::Trash)
                                    .tooltip("Delete automation")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.confirm_delete_id = Some(id_del.clone());
                                        cx.notify();
                                    }))
                                    .into_any_element()
                            }),
                    ),
            )
            // Scrollable detail body
            .child(
                v_flex()
                    .id("auto-detail-scroll")
                    .track_scroll(&self.detail_scroll)
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scrollbar()
                    .px_6()
                    .py_5()
                    .gap_4()
                    .when_some(rec.last_error.clone(), |col, err| {
                        col.child(
                            h_flex()
                                .w_full()
                                .px_3p5()
                                .py_2p5()
                                .gap_2()
                                .items_start()
                                .rounded(crate::design::radius::MD)
                                .bg(p.bad.opacity(0.12))
                                .border_1()
                                .border_color(p.bad.opacity(0.4))
                                .child(
                                    Icon::new(IconName::CircleAlert)
                                        .size(px(14.0))
                                        .flex_shrink_0()
                                        .text_color(p.bad),
                                )
                                .child(
                                    v_flex()
                                        .gap_0p5()
                                        .child(
                                            div()
                                                .text_xs()
                                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                .text_color(p.bad)
                                                .child("Last run error"),
                                        )
                                        .child(div().text_xs().text_color(p.text).child(err)),
                                ),
                        )
                    })
                    // Metadata strip
                    .child(
                        h_flex()
                            .w_full()
                            .flex_wrap()
                            .gap_2p5()
                            .child(meta_card("PROJECT", project_name, None))
                            .child(meta_card(
                                "SCHEDULE",
                                rec.schedule.human_summary(),
                                Some(format!("Next: {next_run_str}")),
                            ))
                            .child(meta_card(
                                "ENGINE",
                                rec.engine.label(),
                                Some(format!(
                                    "{}{}",
                                    rec.thread_mode.label(),
                                    if rec.use_worktree { " · Worktree" } else { "" }
                                )),
                            ))
                            .child(meta_card(
                                "RUNS",
                                format!(
                                    "{} {}",
                                    rec.run_count,
                                    if rec.run_count == 1 { "run" } else { "runs" }
                                ),
                                Some(format!("Last: {last_run_str}")),
                            )),
                    )
                    // Task Prompt
                    .child(
                        v_flex()
                            .gap_1p5()
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .text_color(p.muted)
                                    .child("TASK PROMPT"),
                            )
                            .child(
                                div()
                                    .w_full()
                                    .p_3p5()
                                    .rounded(crate::design::radius::MD)
                                    .bg(p.surface_subtle)
                                    .border_1()
                                    .border_color(p.line)
                                    .text_sm()
                                    .text_color(p.text)
                                    .child(rec.prompt.clone()),
                            ),
                    )
                    .when_some(rec.pre_check_command.clone(), |col, cmd| {
                        col.child(
                            v_flex()
                                .gap_1p5()
                                .child(
                                    div()
                                        .text_xs()
                                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                        .text_color(p.muted)
                                        .child("ZERO-TOKEN PRE-CHECK GATE"),
                                )
                                .child(
                                    div()
                                        .w_full()
                                        .px_3()
                                        .py_2()
                                        .rounded(crate::design::radius::MD)
                                        .bg(p.surface_subtle)
                                        .border_1()
                                        .border_color(p.line)
                                        .font_family(crate::design::font::MONO)
                                        .text_xs()
                                        .text_color(p.text)
                                        .child(cmd),
                                ),
                        )
                    })
                    // Recent Runs history
                    .child(
                        v_flex()
                            .gap_2()
                            .child(
                                h_flex()
                                    .justify_between()
                                    .items_center()
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                            .text_color(p.muted)
                                            .child("RECENT RUNS"),
                                    )
                                    .when_some(rec.last_thread_id.clone(), |row, tid| {
                                        let pid = rec.project_id.clone();
                                        let harness = rec
                                            .last_harness
                                            .clone()
                                            .unwrap_or_else(|| "builtin".into());
                                        row.child(
                                            Button::new("auto-open-latest-thread")
                                                .ghost()
                                                .xsmall()
                                                .icon(IconName::MessageSquare)
                                                .label("Open latest thread")
                                                .on_click(move |_, _, cx| {
                                                    open_chat_thread(
                                                        pid.clone(),
                                                        tid.clone(),
                                                        harness.clone(),
                                                        cx,
                                                    );
                                                }),
                                        )
                                    }),
                            )
                            .child(if rec.history.is_empty() {
                                div()
                                    .w_full()
                                    .p_4()
                                    .rounded(crate::design::radius::MD)
                                    .bg(p.surface_subtle)
                                    .border_1()
                                    .border_color(p.line)
                                    .text_xs()
                                    .text_color(p.muted)
                                    .child("No runs yet. Click \"Run now\" to test this automation immediately.")
                                    .into_any_element()
                            } else {
                                v_flex()
                                    .gap_1p5()
                                    .children(rec.history.iter().enumerate().map(|(i, run)| {
                                        let pid = rec.project_id.clone();
                                        let tid = run.thread_id.clone();
                                        let harness = if run.harness.is_empty() {
                                            "builtin".to_string()
                                        } else {
                                            run.harness.clone()
                                        };
                                        let dot = if run.skipped {
                                            p.muted
                                        } else if run.interrupted {
                                            p.warn
                                        } else if run.ok {
                                            p.good
                                        } else {
                                            p.bad
                                        };
                                        h_flex()
                                            .id(("auto-run-row", i))
                                            .w_full()
                                            .px_3()
                                            .py_2()
                                            .gap_2p5()
                                            .items_center()
                                            .justify_between()
                                            .rounded(crate::design::radius::MD)
                                            .bg(p.surface_subtle)
                                            .border_1()
                                            .border_color(p.line)
                                            .child(
                                                h_flex()
                                                    .min_w_0()
                                                    .flex_1()
                                                    .gap_2()
                                                    .items_center()
                                                    .child(
                                                        div()
                                                            .size(px(7.0))
                                                            .flex_shrink_0()
                                                            .rounded_full()
                                                            .bg(dot),
                                                    )
                                                    .child(
                                                        v_flex()
                                                            .min_w_0()
                                                            .flex_1()
                                                            .child(
                                                                h_flex()
                                                                    .gap_2()
                                                                    .items_center()
                                                                    .child(
                                                                        div()
                                                                            .text_xs()
                                                                            .font_weight(
                                                                                gpui_kit::FontWeight::MEDIUM,
                                                                            )
                                                                            .text_color(p.text)
                                                                            .child(format_local_datetime(
                                                                                run.started_at,
                                                                            )),
                                                                    )
                                                                    .child(
                                                                        div()
                                                                            .px_1p5()
                                                                            .py_0p5()
                                                                            .rounded(
                                                                                crate::design::radius::XS,
                                                                            )
                                                                            .bg(p.chip)
                                                                            .text_size(px(10.0))
                                                                            .text_color(p.muted)
                                                                            .child(if run.manual {
                                                                                "Manual"
                                                                            } else {
                                                                                "Scheduled"
                                                                            }),
                                                                    )
                                                                    .when(run.skipped, |row| {
                                                                        row.child(
                                                                            div()
                                                                                .px_1p5()
                                                                                .py_0p5()
                                                                                .rounded(
                                                                                    crate::design::radius::XS,
                                                                                )
                                                                                .bg(p.chip)
                                                                                .text_size(px(10.0))
                                                                                .text_color(p.muted)
                                                                                .child("Skipped · 0 tokens"),
                                                                        )
                                                                    })
                                                                    .when(run.interrupted, |row| {
                                                                        row.child(
                                                                            div()
                                                                                .px_1p5()
                                                                                .py_0p5()
                                                                                .rounded(
                                                                                    crate::design::radius::XS,
                                                                                )
                                                                                .bg(p.warn.opacity(0.16))
                                                                                .text_size(px(10.0))
                                                                                .text_color(p.warn)
                                                                                .child("Interrupted"),
                                                                        )
                                                                    }),
                                                            )
                                                            .when_some(
                                                                run.error.clone(),
                                                                |col, err| {
                                                                    col.child(
                                                                        div()
                                                                            .text_size(px(11.0))
                                                                            .text_color(p.bad)
                                                                            .truncate()
                                                                            .child(err),
                                                                    )
                                                                },
                                                            ),
                                                    ),
                                            )
                                            .when_some(tid, |row, thread_id| {
                                                row.child(
                                                    Button::new(("auto-run-open", i))
                                                        .ghost()
                                                        .xsmall()
                                                        .icon(IconName::MessageSquare)
                                                        .label("Open thread")
                                                        .on_click(move |_, _, cx| {
                                                            open_chat_thread(
                                                                pid.clone(),
                                                                thread_id.clone(),
                                                                harness.clone(),
                                                                cx,
                                                            );
                                                        }),
                                                )
                                            })
                                    }))
                                    .into_any_element()
                            }),
                    ),
            )
            .into_any_element()
    }

    fn render_empty_pane(
        &self,
        p: crate::theme::Palette,
        cx: &mut Context<Self>,
    ) -> gpui_kit::AnyElement {
        v_flex()
            .size_full()
            .items_center()
            .justify_center()
            .px_8()
            .py_6()
            .child(
                v_flex()
                    .w_full()
                    .max_w(px(560.0))
                    .gap_4()
                    .child(
                        v_flex()
                            .gap_2()
                            .items_center()
                            .child(
                                div()
                                    .size(px(44.0))
                                    .rounded(crate::design::radius::LG)
                                    .bg(p.accent.opacity(0.14))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .child(
                                        Icon::new(IconName::Clock)
                                            .size(px(22.0))
                                            .text_color(p.accent),
                                    ),
                            )
                            .child(
                                div()
                                    .text_lg()
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .text_color(p.text)
                                    .child("Scheduled Automations"),
                            )
                            .child(
                                div()
                                    .text_sm()
                                    .text_color(p.muted)
                                    .text_center()
                                    .child(
                                        "Run recurring or one-shot agent tasks on a schedule. \
                                         Create automations here, or ask any agent in Chat to schedule one for you.",
                                    ),
                            )
                            .child(
                                div().pt_1().child(
                                    Button::new("auto-empty-create")
                                        .primary()
                                        .icon(IconName::Plus)
                                        .label("New automation")
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.open_new_editor(None, window, cx);
                                        })),
                                ),
                            ),
                    )
                    .child(
                        v_flex()
                            .gap_1p5()
                            .pt_2()
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .text_color(p.muted)
                                    .child("QUICK TEMPLATES"),
                            )
                            .children(STARTER_TEMPLATES.iter().enumerate().map(|(i, tpl)| {
                                h_flex()
                                    .id(("auto-starter-tpl", i))
                                    .w_full()
                                    .px_3p5()
                                    .py_2p5()
                                    .gap_3()
                                    .items_center()
                                    .justify_between()
                                    .rounded(crate::design::radius::MD)
                                    .bg(p.surface_subtle)
                                    .border_1()
                                    .border_color(p.line)
                                    .cursor_pointer()
                                    .hover(move |d| d.bg(p.hover))
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.open_new_editor(
                                            Some(&STARTER_TEMPLATES[i]),
                                            window,
                                            cx,
                                        );
                                    }))
                                    .child(
                                        v_flex()
                                            .min_w_0()
                                            .flex_1()
                                            .gap_0p5()
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                    .text_color(p.text)
                                                    .child(tpl.name),
                                            )
                                            .child(
                                                div()
                                                    .text_size(px(11.0))
                                                    .text_color(p.muted)
                                                    .child(tpl.subtitle),
                                            ),
                                    )
                                    .child(
                                        Icon::new(IconName::Plus)
                                            .size(px(14.0))
                                            .text_color(p.accent),
                                    )
                            })),
                    ),
            )
            .into_any_element()
    }
}

impl Render for AutomationsView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let is_dark = cx.theme().mode == ThemeMode::Dark;
        let p = palette(is_dark);

        let all = self.backend.app.automations.list();
        let active_count = all.iter().filter(|r| r.enabled).count();
        let query = self
            .search_input
            .read(cx)
            .value()
            .trim()
            .to_ascii_lowercase();

        let filtered: Vec<AutomationRecord> = all
            .iter()
            .filter(|r| match self.filter {
                ListFilter::All => true,
                ListFilter::Active => r.enabled,
                ListFilter::Paused => !r.enabled,
            })
            .filter(|r| {
                if query.is_empty() {
                    return true;
                }
                let proj = self
                    .backend
                    .app
                    .project(&r.project_id)
                    .map(|pr| pr.name)
                    .unwrap_or_default();
                r.name.to_ascii_lowercase().contains(&query)
                    || r.prompt.to_ascii_lowercase().contains(&query)
                    || proj.to_ascii_lowercase().contains(&query)
                    || r.schedule
                        .human_summary()
                        .to_ascii_lowercase()
                        .contains(&query)
            })
            .cloned()
            .collect();

        let selected_record = self
            .selected_id
            .as_deref()
            .and_then(|id| all.iter().find(|r| r.id == id))
            .cloned();

        h_flex()
            .id("automations-view-root")
            .size_full()
            .bg(p.bg)
            .text_color(p.text)
            .track_focus(&self.focus_handle)
            .key_context("AutomationsWindow")
            .on_action(cx.listener(|this, _: &FocusSearch, window, cx| {
                this.search_input.update(cx, |s, cx| s.focus(window, cx));
                cx.notify();
            }))
            .capture_key_down(cx.listener(|this, ev: &KeyDownEvent, _window, cx| {
                if this.editor.is_some() {
                    let mods = &ev.keystroke.modifiers;
                    let key = ev.keystroke.key.as_str();
                    if (mods.platform || mods.control)
                        && !mods.alt
                        && !mods.shift
                        && (key == "s" || key == "enter")
                    {
                        cx.stop_propagation();
                        this.save_editor(cx);
                    }
                }
            }))
            .on_action(cx.listener(|this, _: &Dismiss, window, cx| {
                if this.confirm_delete_id.take().is_some() {
                    cx.notify();
                } else if this.editor.is_some() {
                    this.try_close_editor(window, cx);
                } else if !this.search_input.read(cx).value().trim().is_empty() {
                    this.search_input
                        .update(cx, |s, cx| s.set_value("", window, cx));
                    this.focus_handle.focus(window, cx);
                    cx.notify();
                } else {
                    close_settings_overlay(cx);
                }
            }))
            // Left pane: recessed sidebar with automations list (top mode switcher lives in
            // MainWindow's full-width draggable TitleBar so labels never clip).
            .child(
                v_flex()
                    .w(px(312.0))
                    .flex_shrink_0()
                    .h_full()
                    // Header + New button
                    .child(
                        v_flex()
                            .flex_shrink_0()
                            .px_3()
                            .pt_1()
                            .pb_2()
                            .gap_2()
                            .child(
                                h_flex()
                                    .justify_between()
                                    .items_center()
                                    .child(
                                        h_flex()
                                            .gap_1p5()
                                            .items_center()
                                            .child(
                                                div()
                                                    .text_sm()
                                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                    .text_color(p.text)
                                                    .child("Automations"),
                                            )
                                            .child(
                                                div()
                                                    .px_1p5()
                                                    .py_0p5()
                                                    .rounded(crate::design::radius::XS)
                                                    .bg(p.chip)
                                                    .text_size(px(10.5))
                                                    .text_color(p.muted)
                                                    .child(format!("{active_count}/{}", all.len())),
                                            ),
                                    )
                                    .child(
                                        Button::new("auto-sidebar-new")
                                            .primary()
                                            .xsmall()
                                            .icon(IconName::Plus)
                                            .label("New")
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                if this.try_close_editor(window, cx) {
                                                    this.open_new_editor(None, window, cx);
                                                }
                                            })),
                                    ),
                            )
                            // Filter pills
                            .child(
                                h_flex()
                                    .w_full()
                                    .p(px(2.0))
                                    .gap(px(2.0))
                                    .rounded(crate::design::radius::MD)
                                    .bg(if is_dark { p.bg } else { p.chip })
                                    .border_1()
                                    .border_color(p.line.opacity(0.85))
                                    .children(
                                        [
                                            (ListFilter::All, "All"),
                                            (ListFilter::Active, "Active"),
                                            (ListFilter::Paused, "Paused"),
                                        ]
                                        .iter()
                                        .enumerate()
                                        .map(|(i, (f, lbl))| {
                                            let active = self.filter == *f;
                                            let f = *f;
                                            h_flex()
                                                .id(("auto-filter", i))
                                                .flex_1()
                                                .h(px(24.0))
                                                .justify_center()
                                                .items_center()
                                                .rounded(crate::design::radius::SM)
                                                .cursor_pointer()
                                                .text_xs()
                                                .font_weight(gpui_kit::FontWeight::MEDIUM)
                                                .bg(if active {
                                                    if is_dark {
                                                        p.surface_subtle
                                                    } else {
                                                        p.panel
                                                    }
                                                } else {
                                                    hsla(0.0, 0.0, 0.0, 0.0)
                                                })
                                                .when(active, |el| {
                                                    el.border_1().border_color(p.line)
                                                })
                                                .text_color(if active { p.text } else { p.muted })
                                                .when(!active, |el| {
                                                    el.hover(move |d| {
                                                        d.bg(p.hover).text_color(p.text)
                                                    })
                                                })
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.filter = f;
                                                    cx.notify();
                                                }))
                                                .child(*lbl)
                                        }),
                                    ),
                            )
                            .child(Input::new(&self.search_input).small()),
                    )
                    // Automation list
                    .child(
                        v_flex()
                            .id("auto-sidebar-list")
                            .track_scroll(&self.list_scroll)
                            .flex_1()
                            .min_h_0()
                            .overflow_y_scrollbar()
                            .px_2p5()
                            .pb_3()
                            .gap_1()
                            .child(if filtered.is_empty() {
                                div()
                                    .px_2p5()
                                    .py_4()
                                    .text_xs()
                                    .text_color(p.muted)
                                    .child(if all.is_empty() {
                                        "No automations yet. Click New above or ask an agent in Chat to schedule a task."
                                    } else {
                                        "No matching automations."
                                    })
                                    .into_any_element()
                            } else {
                                v_flex()
                                    .gap_1()
                                    .children(filtered.iter().enumerate().map(|(i, rec)| {
                                        let is_selected = self.editor.is_none()
                                            && self.selected_id.as_deref()
                                                == Some(rec.id.as_str());
                                        let proj_name = self
                                            .backend
                                            .app
                                            .project(&rec.project_id)
                                            .map(|pr| pr.name)
                                            .unwrap_or_else(|| "Unknown project".into());
                                        let is_live_busy = rec.status == AutomationStatus::Running
                                            || self.launching_ids.contains(&rec.id)
                                            || rec.last_thread_id.as_deref().is_some_and(|tid| {
                                                self.backend.app.chats.busy(tid)
                                            });
                                        let dot_color = if is_live_busy {
                                            p.accent
                                        } else {
                                            match rec.status {
                                                AutomationStatus::Running => p.accent,
                                                AutomationStatus::Interrupted => p.warn,
                                                AutomationStatus::Error => p.bad,
                                                AutomationStatus::Idle if rec.enabled => p.good,
                                                _ => p.muted.opacity(0.55),
                                            }
                                        };
                                        let right_meta = if is_live_busy {
                                            "Running".to_string()
                                        } else if rec.status == AutomationStatus::Interrupted {
                                            "Interrupted".to_string()
                                        } else if rec.status == AutomationStatus::Error {
                                            "Error".to_string()
                                        } else if !rec.enabled {
                                            "Paused".to_string()
                                        } else if let Some(next_ts) = rec.next_run_at {
                                            format_relative_future(next_ts)
                                        } else {
                                            "Scheduled".to_string()
                                        };
                                        let is_agent = matches!(
                                            rec.created_by,
                                            AutomationCreator::Agent { .. }
                                        );
                                        let id_select = rec.id.clone();
                                        let row_id = SharedString::from(format!(
                                            "auto-list-row-{}",
                                            rec.id
                                        ));
                                        let menu_view = cx.entity().downgrade();
                                        let menu_rec = rec.clone();
                                        let danger_color = p.bad;

                                        v_flex()
                                            .id(row_id)
                                            .w_full()
                                            .px_2p5()
                                            .py_2()
                                            .gap_1()
                                            .rounded(crate::design::radius::MD)
                                            .cursor_pointer()
                                            .bg(if is_selected {
                                                p.selected
                                            } else {
                                                hsla(0.0, 0.0, 0.0, 0.0)
                                            })
                                            .when(!is_selected, |el| {
                                                el.hover(move |d| d.bg(p.hover))
                                            })
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                if this.editor.is_some()
                                                    && !this.try_close_editor(window, cx)
                                                {
                                                    return;
                                                }
                                                this.confirm_delete_id = None;
                                                this.selected_id = Some(id_select.clone());
                                                cx.notify();
                                            }))
                                            .child(
                                                h_flex()
                                                    .w_full()
                                                    .gap_1p5()
                                                    .items_center()
                                                    .justify_between()
                                                    .child(
                                                        h_flex()
                                                            .min_w_0()
                                                            .flex_1()
                                                            .gap_1p5()
                                                            .items_center()
                                                            .child(
                                                                div()
                                                                    .size(px(7.0))
                                                                    .flex_shrink_0()
                                                                    .rounded_full()
                                                                    .bg(dot_color),
                                                            )
                                                            .child(
                                                                div()
                                                                    .text_xs()
                                                                    .font_weight(
                                                                        gpui_kit::FontWeight::SEMIBOLD,
                                                                    )
                                                                    .text_color(p.text)
                                                                    .truncate()
                                                                    .child(rec.name.clone()),
                                                            ),
                                                    )
                                                    .when(is_agent, |row| {
                                                        row.child(
                                                            div()
                                                                .id(("auto-agent-badge", i))
                                                                .flex_shrink_0()
                                                                .tooltip(|w, cx| {
                                                                    Tooltip::new("Created by agent")
                                                                        .build(w, cx)
                                                                })
                                                                .child(
                                                                    Icon::new(IconName::Bot)
                                                                        .size(px(11.0))
                                                                        .text_color(p.muted),
                                                                ),
                                                        )
                                                    }),
                                            )
                                            .child(
                                                h_flex()
                                                    .w_full()
                                                    .justify_between()
                                                    .items_center()
                                                    .gap_2()
                                                    .child(
                                                        div()
                                                            .min_w_0()
                                                            .flex_1()
                                                            .text_size(px(11.0))
                                                            .text_color(p.muted)
                                                            .truncate()
                                                            .child(format!(
                                                                "{proj_name} · {}",
                                                                rec.schedule.human_summary()
                                                            )),
                                                    )
                                                    .child(
                                                        div()
                                                            .flex_shrink_0()
                                                            .text_size(px(10.5))
                                                            .text_color(
                                                                if rec.status
                                                                    == AutomationStatus::Error
                                                                {
                                                                    p.bad
                                                                } else if rec.status
                                                                    == AutomationStatus::Interrupted
                                                                {
                                                                    p.warn
                                                                } else {
                                                                    p.muted
                                                                },
                                                            )
                                                            .child(right_meta),
                                                    ),
                                            )
                                            .context_menu(move |menu, _window, _cx| {
                                                let v_run = menu_view.clone();
                                                let id_run = menu_rec.id.clone();

                                                let v_toggle = menu_view.clone();
                                                let id_toggle = menu_rec.id.clone();
                                                let next_enabled = !menu_rec.enabled;
                                                let (toggle_label, toggle_icon) = if menu_rec.enabled {
                                                    ("Pause", IconName::Pause)
                                                } else {
                                                    ("Start", IconName::Play)
                                                };

                                                let v_edit = menu_view.clone();
                                                let rec_edit = menu_rec.clone();

                                                let v_del = menu_view.clone();
                                                let id_del = menu_rec.id.clone();

                                                menu.item(
                                                    PopupMenuItem::new("Run now")
                                                        .icon(IconName::Play)
                                                        .on_click(move |_, _, cx| {
                                                            if let Some(view) = v_run.upgrade() {
                                                                view.update(cx, |this, cx| {
                                                                    this.trigger_run_now(
                                                                        id_run.clone(),
                                                                        cx,
                                                                    );
                                                                });
                                                            }
                                                        }),
                                                )
                                                .item(
                                                    PopupMenuItem::new(toggle_label)
                                                        .icon(toggle_icon)
                                                        .on_click(move |_, _, cx| {
                                                            if let Some(view) = v_toggle.upgrade() {
                                                                view.update(cx, |this, cx| {
                                                                    this.toggle_enabled(
                                                                        &id_toggle,
                                                                        next_enabled,
                                                                        cx,
                                                                    );
                                                                });
                                                            }
                                                        }),
                                                )
                                                .item(
                                                    PopupMenuItem::new("Edit…")
                                                        .icon(IconName::Pencil)
                                                        .on_click(move |_, window, cx| {
                                                            if let Some(view) = v_edit.upgrade() {
                                                                view.update(cx, |this, cx| {
                                                                    if this.try_close_editor(window, cx) {
                                                                        this.open_edit_editor(
                                                                            &rec_edit,
                                                                            window,
                                                                            cx,
                                                                        );
                                                                    }
                                                                });
                                                            }
                                                        }),
                                                )
                                                .separator()
                                                .item(
                                                    PopupMenuItem::element(move |_, _| {
                                                        div()
                                                            .text_color(danger_color)
                                                            .child("Delete")
                                                    })
                                                    .icon(
                                                        Icon::new(IconName::Trash)
                                                            .text_color(danger_color),
                                                    )
                                                    .on_click(move |_, window, cx| {
                                                        if let Some(view) = v_del.upgrade() {
                                                            view.update(cx, |this, cx| {
                                                                if !this.try_close_editor(window, cx) {
                                                                    return;
                                                                }
                                                                this.selected_id = Some(id_del.clone());
                                                                this.confirm_delete_id = Some(id_del.clone());
                                                                cx.notify();
                                                            });
                                                        }
                                                    }),
                                                )
                                            })
                                    }))
                                    .into_any_element()
                            }),
                    ),
            )
            // Right elevated workspace plane
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .bg(p.panel)
                    .rounded_tl(crate::design::radius::MD)
                    .border_t_1()
                    .border_color(p.line.opacity(0.6))
                    .shadow(crate::design::shadow::plane(is_dark))
                    .when_some(self.notice.clone(), |col, (msg, is_err)| {
                        let tint = if is_err { p.bad } else { p.good };
                        col.child(
                            div()
                                .flex_shrink_0()
                                .px_6()
                                .pt_3()
                                .child(
                                    h_flex()
                                        .w_full()
                                        .px_3()
                                        .py_2()
                                        .justify_between()
                                        .items_center()
                                        .rounded(crate::design::radius::MD)
                                        .bg(tint.opacity(0.12))
                                        .border_1()
                                        .border_color(tint.opacity(0.35))
                                        .child(div().text_xs().text_color(p.text).child(msg))
                                        .child(
                                            Button::new("auto-notice-dismiss")
                                                .ghost()
                                                .xsmall()
                                                .icon(IconName::Close)
                                                .tooltip("Dismiss")
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.notice = None;
                                                    cx.notify();
                                                })),
                                        ),
                                ),
                        )
                    })
                    .child(if let Some(editor) = self.editor.as_ref() {
                        self.render_editor_pane(editor, p, is_dark, cx)
                    } else if let Some(rec) = selected_record.as_ref() {
                        self.render_detail_pane(rec, p, cx)
                    } else {
                        self.render_empty_pane(p, cx)
                    }),
            )
    }
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn format_local_datetime(ts: u64) -> String {
    Local
        .timestamp_opt(ts as i64, 0)
        .single()
        .map(|dt| dt.format("%b %-d, %H:%M").to_string())
        .unwrap_or_else(|| ts.to_string())
}

fn format_relative_future(ts: u64) -> String {
    let now = now_unix_secs();
    if ts <= now {
        return "due now".into();
    }
    let diff = ts - now;
    if diff < 60 {
        return "<1m".into();
    }
    let mins = diff / 60;
    if mins < 60 {
        return format!("in {mins}m");
    }
    let hours = mins / 60;
    let rem_m = mins % 60;
    if hours < 24 {
        if rem_m == 0 {
            return format!("in {hours}h");
        }
        return format!("in {hours}h {rem_m}m");
    }
    let days = hours / 24;
    let rem_h = hours % 24;
    if rem_h == 0 {
        format!("in {days}d")
    } else {
        format!("in {days}d {rem_h}h")
    }
}

fn format_relative_past(ts: u64) -> String {
    let now = now_unix_secs();
    if now <= ts {
        return "just now".into();
    }
    let diff = now - ts;
    if diff < 60 {
        return "just now".into();
    }
    let mins = diff / 60;
    if mins < 60 {
        return format!("{mins}m ago");
    }
    let hours = mins / 60;
    if hours < 24 {
        return format!("{hours}h ago");
    }
    let days = hours / 24;
    format!("{days}d ago")
}
