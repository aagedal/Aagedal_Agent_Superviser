//! Settings & Server window wired end-to-end to `superviser-backend`:
//! - Mode switcher in header (`Chat` | `Server`)
//! - Chat mode tabs: Models, Projects, Safety
//! - Server mode tabs: Models, Connect, Safety (with live server & guard status strip)
//! - Global active download progress bar with ETA and Cancel
//! - Models tab: Suggested picks, full catalog + HF search (Check fit + Download), On this Mac
//!   (Load / Unload / Room-check / Delete / Other apps rescan / Saved conversations), HF token
//! - Projects tab (Chat mode): New project, Chat, inline Project editor (isolation,
//!   related folders, internet, allowed hosts, tool groups, approvals, blocked programs, MCP off), Delete
//! - Safety tab: real d3-mini judge download & toggle (with fail-closed), image attachment paths (Chat mode),
//!   and live guard call feed
//! - Connect tab (Server mode): guard URL/model/API key + Regenerate, external harness setup guides

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Instant;

use gpui_kit::assets::IconName;
use gpui_kit::component::Icon;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::popover::Popover;
use gpui_kit::component::scroll::ScrollableElement;
use gpui_kit::component::tab::{Tab, TabBar};
use gpui_kit::component::tag::Tag;
use gpui_kit::component::theme::{ActiveTheme, ThemeMode};
use gpui_kit::component::{Disableable, Sizable, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    Anchor, App, AppContext, ClipboardItem, Context, Entity, FocusHandle, Focusable,
    InteractiveElement, IntoElement, KeyDownEvent, ParentElement, Render, ScrollHandle,
    StatefulInteractiveElement, Styled, Subscription, Window, div, px,
};
use superviser_backend::files;
use superviser_backend::{AppEvent, AppMode, DownloadEvent, JUDGE_DOWNLOAD, JudgeStatus, LoadState};
use superviser_core::catalog::{Catalog, CatalogModel, Fit, ModelFormat, Role};
use superviser_core::connect::{self, AutoSetupHarness};
use superviser_core::hub::{SearchFormat, SearchHit};
use superviser_core::installed::{self, Source};
use superviser_core::mlx::{self, MlxRuntimeStatus};
use superviser_core::project::{Approvals, Folder, Project, SUGGESTED_PROGRAMS, TOOL_GROUPS};
use superviser_core::sandbox::{self, Isolation, Network};
use superviser_core::{opencode, runtime, secrets};
use superviser_guard::Verdict;

use crate::backend::Backend;
use crate::setup::format_eta;
use crate::theme::{gib, palette, whole_gib};
use crate::windows::{
    choose_folder, choose_project_folder, close_settings_overlay, open_chat, open_logs_folder,
    open_setup,
};
use crate::{
    Dismiss, FocusSearch, NextTab, PrevTab, SelectTab1, SelectTab2, SelectTab3, SelectTab4,
    ToggleShortcutsHelp,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsTab {
    Models,
    Projects,
    Safety,
    Connect,
}

impl SettingsTab {
    pub fn for_mode(mode: AppMode) -> &'static [Self] {
        match mode {
            AppMode::Chat => &[Self::Models, Self::Projects, Self::Safety],
            AppMode::Server => &[Self::Models, Self::Connect, Self::Safety],
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Models => "Models",
            Self::Projects => "Projects",
            Self::Safety => "Safety",
            Self::Connect => "Connect",
        }
    }

    pub fn coerce_for_mode(self, mode: AppMode) -> Self {
        let tabs = Self::for_mode(mode);
        if tabs.contains(&self) {
            self
        } else {
            match (mode, self) {
                (AppMode::Server, Self::Projects) => Self::Connect,
                _ => Self::Models,
            }
        }
    }
}

struct PendingLoad {
    model_id: String,
    model_name: String,
    unload_ids: Vec<String>,
    unload_names: Vec<String>,
}

struct ProjectEditor {
    project: Project,
    name_input: Entity<InputState>,
    hosts_input: Entity<InputState>,
    programs_input: Entity<InputState>,
    /// Cached per-project isolation probe (computed off the UI thread).
    isolation_choices: Vec<sandbox::Choice>,
    /// Cached OpenCode MCP server names (read off the UI thread).
    mcp_servers: Vec<String>,
    _subs: Vec<Subscription>,
}

/// Cached Connect-tab environment & keychain state so `render()` never spawns
/// subprocesses or hits macOS Keychain on every frame.
#[derive(Clone)]
struct ConnectInfo {
    llama_ver: String,
    api_key: String,
    hf_token_set: bool,
    harnesses: Vec<(sandbox::ExternalHarness, bool)>,
    configured_harnesses: HashSet<AutoSetupHarness>,
}

impl Default for ConnectInfo {
    fn default() -> Self {
        Self {
            llama_ver: "Checking llama-server…".into(),
            api_key: "(loading…)".into(),
            hf_token_set: false,
            harnesses: sandbox::ExternalHarness::ALL
                .iter()
                .map(|&h| (h, h == sandbox::ExternalHarness::Shell))
                .collect(),
            configured_harnesses: HashSet::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SafetyFilter {
    All,
    Blocked,
    Warn,
    Passed,
}

impl SafetyFilter {
    fn matches(self, v: Verdict) -> bool {
        match self {
            Self::All => true,
            Self::Blocked => matches!(v, Verdict::Blocked | Verdict::Flagged),
            Self::Warn => matches!(v, Verdict::Suspicious),
            Self::Passed => matches!(v, Verdict::Passed),
        }
    }
}

fn format_event_time(epoch_secs: f64) -> String {
    let secs = epoch_secs.max(0.0) as u64;
    let h = (secs / 3600) % 24;
    let m = (secs / 60) % 60;
    let s = secs % 60;
    format!("{h:02}:{m:02}:{s:02} UTC")
}

pub struct SettingsWindow {
    backend: Arc<Backend>,
    focus_handle: FocusHandle,
    scroll_handle: ScrollHandle,
    active_tab: SettingsTab,
    model_filter: usize, // 0 = Suggested, 1 = On this Mac
    search_input: Entity<InputState>,
    hf_token_input: Entity<InputState>,
    safety_search_input: Entity<InputState>,
    safety_verdict_filter: SafetyFilter,
    expanded_guard_call: Option<(Option<u64>, u64)>,
    searching: bool,
    search_format: SearchFormat,
    search_results: Vec<SearchHit>,
    search_error: Option<String>,
    installing_mlx: bool,
    mlx_status: MlxRuntimeStatus,
    conv_summary: superviser_core::conversations::Summary,
    last_progress_notify: Instant,
    checking_hf: HashSet<String>,
    checked_hf: HashMap<String, Result<(CatalogModel, Option<Fit>), String>>,
    downloads: HashMap<String, (DownloadEvent, Instant)>,
    pending_load: Option<PendingLoad>,
    confirm_delete_model: Option<String>,
    confirm_delete_project: Option<String>,
    confirm_clear_convs: bool,
    confirm_regen_key: bool,
    editing_project: Option<ProjectEditor>,
    connect_info: ConnectInfo,
    connect_project: Option<String>,
    expanded_guide: Option<&'static str>,
    setting_up_harness: Option<AutoSetupHarness>,
    notice: Option<(String, bool)>, // (message, is_error)
    rescanning: bool,
    reveal_key: bool,
    copied_field: Option<&'static str>,
    show_all_models: bool,
    show_shortcuts_help: bool,
    _subscriptions: Vec<Subscription>,
}

impl Focusable for SettingsWindow {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl SettingsWindow {
    pub fn new(
        backend: Arc<Backend>,
        initial_tab: SettingsTab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus_handle = cx.focus_handle();
        focus_handle.focus(window, cx);
        let search_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("e.g. unsloth coder"));
        let hf_token_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("hf_… (stored in macOS Keychain)")
                .masked(true)
        });
        let safety_search_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Filter by tool, command, reason, or project…")
        });

        let sub = cx.subscribe_in(
            &search_input,
            window,
            |this, _, event: &InputEvent, _window, cx| {
                if let InputEvent::PressEnter { .. } = event {
                    this.run_hf_search(cx);
                }
            },
        );
        let hf_sub = cx.subscribe_in(
            &hf_token_input,
            window,
            |this, _, event: &InputEvent, window, cx| {
                if let InputEvent::PressEnter { .. } = event {
                    this.save_hf_token(window, cx);
                }
            },
        );
        let safety_sub = cx.subscribe_in(
            &safety_search_input,
            window,
            |_this, _, event: &InputEvent, _window, cx| {
                if matches!(event, InputEvent::Change) {
                    cx.notify();
                }
            },
        );

        let mut downloads = HashMap::new();
        for dl in backend.app.active_downloads() {
            downloads.insert(dl.id.clone(), (dl, Instant::now()));
        }

        // Live updates from shared backend EventBus.
        let mut rx = backend.app.bus.subscribe();
        cx.spawn(async move |this, cx| {
            while let Some(event) = rx.recv().await {
                let _ = this.update(cx, |this, cx| match event {
                    AppEvent::Download(dl) => {
                        let terminal = dl.finished || dl.error.is_some();
                        if terminal {
                            this.downloads.remove(&dl.id);
                            if let Some(err) = dl.error {
                                this.notice = Some((format!("{}: {err}", dl.name), true));
                            } else {
                                this.notice = Some((format!("Downloaded {}.", dl.name), false));
                            }
                            this.last_progress_notify = Instant::now();
                            cx.notify();
                        } else {
                            let started = this
                                .downloads
                                .get(&dl.id)
                                .map(|(_, t)| *t)
                                .unwrap_or_else(Instant::now);
                            this.downloads.insert(dl.id.clone(), (dl, started));
                            if this.last_progress_notify.elapsed().as_millis() >= 100 {
                                this.last_progress_notify = Instant::now();
                                cx.notify();
                            }
                        }
                    }
                    AppEvent::LoadProgress { .. } => {
                        if this.last_progress_notify.elapsed().as_millis() >= 100 {
                            this.last_progress_notify = Instant::now();
                            cx.notify();
                        }
                    }
                    AppEvent::Mode(mode) => {
                        this.on_mode_changed(mode, cx);
                    }
                    AppEvent::Status(_) | AppEvent::Discovery => {
                        this.refresh_local_storage_info(cx);
                        cx.notify();
                    }
                    AppEvent::GuardCall(_)
                    | AppEvent::Projects
                    | AppEvent::Judge
                    | AppEvent::Reasoning => {
                        cx.notify();
                    }
                    AppEvent::Acp(_) | AppEvent::Chat(_) | AppEvent::Subagent(_) => {}
                });
            }
        })
        .detach();

        let mode = backend.app.mode();
        let mut this = Self {
            backend,
            focus_handle,
            scroll_handle: ScrollHandle::new(),
            active_tab: initial_tab.coerce_for_mode(mode),
            model_filter: 0,
            search_input,
            hf_token_input,
            safety_search_input,
            safety_verdict_filter: SafetyFilter::All,
            expanded_guard_call: None,
            searching: false,
            search_format: SearchFormat::All,
            search_results: Vec::new(),
            search_error: None,
            installing_mlx: false,
            mlx_status: if mlx::is_supported_platform() {
                MlxRuntimeStatus::NotInstalled { has_uv: false, has_python: false }
            } else {
                MlxRuntimeStatus::UnsupportedPlatform
            },
            conv_summary: superviser_core::conversations::Summary { count: 0, bytes: 0, limit: 0 },
            last_progress_notify: Instant::now(),
            checking_hf: HashSet::new(),
            checked_hf: HashMap::new(),
            downloads,
            pending_load: None,
            confirm_delete_model: None,
            confirm_delete_project: None,
            confirm_clear_convs: false,
            confirm_regen_key: false,
            editing_project: None,
            connect_info: ConnectInfo::default(),
            connect_project: None,
            expanded_guide: None,
            setting_up_harness: None,
            notice: None,
            rescanning: false,
            reveal_key: false,
            copied_field: None,
            show_all_models: false,
            show_shortcuts_help: false,
            _subscriptions: vec![sub, hf_sub, safety_sub],
        };
        this.refresh_connect_info(cx);
        this.refresh_local_storage_info(cx);
        this
    }

    fn refresh_local_storage_info(&mut self, cx: &mut Context<Self>) {
        let app = self.backend.app.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let res = tokio::task::spawn_blocking(move || {
                (app.mlx_runtime_status(), app.conversations.summary())
            })
            .await;
            if let Ok(pair) = res {
                let _ = tx.send(pair);
            }
        });
        cx.spawn(async move |this, cx| {
            if let Ok((mlx_status, conv_summary)) = rx.await {
                let _ = this.update(cx, |this, cx| {
                    this.mlx_status = mlx_status;
                    this.conv_summary = conv_summary;
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn refresh_connect_info(&mut self, cx: &mut Context<Self>) {
        let paths = self.backend.app.paths.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let info = tokio::task::spawn_blocking(move || ConnectInfo {
                llama_ver: runtime::find_llama_server()
                    .map(|path| format!("llama-server found at {}", path.display()))
                    .unwrap_or_else(|| "llama-server not found on PATH.".into()),
                api_key: secrets::local_api_key(&paths)
                    .unwrap_or_else(|_| "(not generated yet)".into()),
                hf_token_set: secrets::hf_token().is_some(),
                harnesses: sandbox::ExternalHarness::ALL
                    .iter()
                    .map(|&h| (h, h.installed()))
                    .collect(),
                configured_harnesses: AutoSetupHarness::ALL
                    .iter()
                    .copied()
                    .filter(|&h| connect::is_configured(h))
                    .collect(),
            })
            .await;
            if let Ok(info) = info {
                let _ = tx.send(info);
            }
        });
        cx.spawn(async move |this, cx| {
            if let Ok(info) = rx.await {
                let _ = this.update(cx, |this, cx| {
                    this.connect_info = info;
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn launch_project_harness(
        &mut self,
        project_id: String,
        harness: sandbox::ExternalHarness,
        cx: &mut Context<Self>,
    ) {
        let app = self.backend.app.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let res = tokio::task::spawn_blocking(move || {
                app.open_project_with(&project_id, harness)
                    .map(|_| harness.label())
                    .map_err(|e| format!("{e:#}"))
            })
            .await
            .unwrap_or_else(|e| Err(format!("launch task failed: {e}")));
            let _ = tx.send(res);
        });
        cx.spawn(async move |this, cx| {
            if let Ok(res) = rx.await {
                let _ = this.update(cx, |this, cx| match res {
                    Ok(label) => {
                        this.set_notice(format!("Opened {label} in a sandboxed Terminal window."), false, cx);
                    }
                    Err(e) => {
                        this.set_notice(e, true, cx);
                    }
                });
            }
        })
        .detach();
    }

    fn auto_setup_harness(&mut self, harness: AutoSetupHarness, cx: &mut Context<Self>) {
        if self.setting_up_harness.is_some() {
            return;
        }
        self.setting_up_harness = Some(harness);
        self.notice = None;
        cx.notify();

        let app = self.backend.app.clone();
        let project_id = self.connect_project.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let res = tokio::task::spawn_blocking(move || {
                app.auto_setup_harness(harness, project_id.as_deref())
                    .map(|r| r.summary)
                    .map_err(|e| format!("{e:#}"))
            })
            .await
            .unwrap_or_else(|e| Err(format!("auto-setup task failed: {e}")));
            let _ = tx.send(res);
        });

        cx.spawn(async move |this, cx| {
            if let Ok(res) = rx.await {
                let _ = this.update(cx, |this, cx| {
                    this.setting_up_harness = None;
                    match res {
                        Ok(summary) => {
                            this.connect_info.configured_harnesses.insert(harness);
                            this.set_notice(summary, false, cx);
                            this.refresh_connect_info(cx);
                        }
                        Err(err) => {
                            this.set_notice(err, true, cx);
                        }
                    }
                });
            }
        })
        .detach();
    }

    pub fn set_tab(&mut self, tab: SettingsTab, cx: &mut Context<Self>) {
        let mode = self.backend.app.mode();
        let next = tab.coerce_for_mode(mode);
        let switched_to_connect = next == SettingsTab::Connect && self.active_tab != SettingsTab::Connect;
        self.active_tab = next;
        if switched_to_connect {
            self.refresh_connect_info(cx);
        }
        cx.notify();
    }

    fn select_tab_index(&mut self, ix: usize, cx: &mut Context<Self>) {
        let tabs = SettingsTab::for_mode(self.backend.app.mode());
        if let Some(&tab) = tabs.get(ix) {
            self.set_tab(tab, cx);
        }
    }

    fn cycle_tab(&mut self, delta: isize, cx: &mut Context<Self>) {
        let tabs = SettingsTab::for_mode(self.backend.app.mode());
        let cur_ix = tabs
            .iter()
            .position(|&t| t == self.active_tab)
            .unwrap_or(0) as isize;
        let len = tabs.len() as isize;
        let next_ix = ((cur_ix + delta).rem_euclid(len)) as usize;
        self.set_tab(tabs[next_ix], cx);
    }

    pub fn on_mode_changed(&mut self, mode: AppMode, cx: &mut Context<Self>) {
        self.active_tab = self.active_tab.coerce_for_mode(mode);
        if mode == AppMode::Server {
            self.editing_project = None;
            self.confirm_delete_project = None;
            self.refresh_connect_info(cx);
        }
        cx.notify();
    }

    pub fn open_project_settings(
        &mut self,
        project_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.backend.app.mode() != AppMode::Chat {
            return;
        }
        self.active_tab = SettingsTab::Projects;
        if let Some(proj) = self.backend.app.project(project_id) {
            self.start_editing_project(proj, window, cx);
        } else {
            cx.notify();
        }
    }

    fn save_hf_token(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let val = self.hf_token_input.read(cx).value().trim().to_string();
        if val.is_empty() {
            return;
        }
        match secrets::set_hf_token(Some(&val)) {
            Ok(()) => {
                self.hf_token_input.update(cx, |s, cx| {
                    s.set_value("", window, cx);
                });
                self.connect_info.hf_token_set = true;
                self.set_notice("Saved Hugging Face token to Keychain.", false, cx);
            }
            Err(e) => self.set_notice(format!("{e:#}"), true, cx),
        }
    }

    fn is_text_input_focused(&self, window: &Window, cx: &App) -> bool {
        if self.search_input.read(cx).focus_handle(cx).is_focused(window)
            || self
                .hf_token_input
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
        {
            return true;
        }
        if let Some(ed) = &self.editing_project {
            return ed.name_input.read(cx).focus_handle(cx).is_focused(window)
                || ed.hosts_input.read(cx).focus_handle(cx).is_focused(window)
                || ed
                    .programs_input
                    .read(cx)
                    .focus_handle(cx)
                    .is_focused(window);
        }
        false
    }

    fn scroll_by_pages(&self, delta_pages: f32) {
        let bounds = self.scroll_handle.bounds();
        let step = (bounds.size.height * 0.8).max(px(160.0)) * delta_pages;
        let cur = self.scroll_handle.offset();
        let max = self.scroll_handle.max_offset();
        let next_y = (cur.y - step).clamp(-max.y, px(0.0));
        self.scroll_handle.set_offset(gpui_kit::point(cur.x, next_y));
    }

    fn handle_capture_key_down(
        &mut self,
        event: &KeyDownEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = event.keystroke.key.as_str();
        let mods = &event.keystroke.modifiers;
        if (mods.platform || mods.control)
            && (key == "s" || key == "enter")
            && self.editing_project.is_some()
        {
            cx.stop_propagation();
            self.save_editing_project(cx);
        }
    }

    pub fn focus(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.focus_handle.focus(window, cx);
    }

    fn handle_dismiss(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.show_shortcuts_help {
            self.show_shortcuts_help = false;
            cx.notify();
        } else if self.confirm_delete_model.take().is_some()
            || self.confirm_delete_project.take().is_some()
            || self.pending_load.take().is_some()
            || self.editing_project.take().is_some()
            || self.notice.take().is_some()
        {
            self.focus_handle.focus(window, cx);
            cx.notify();
        } else if self.backend.app.mode() == AppMode::Chat {
            close_settings_overlay(cx);
        }
    }

    fn handle_key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = event.keystroke.key.as_str();
        let mods = &event.keystroke.modifiers;
        if !mods.platform && !mods.control && !mods.alt && !self.is_text_input_focused(window, cx) {
            match key {
                "pageup" => {
                    self.scroll_by_pages(-1.0);
                    cx.stop_propagation();
                }
                "pagedown" => {
                    self.scroll_by_pages(1.0);
                    cx.stop_propagation();
                }
                _ => {}
            }
        }
    }

    fn set_notice(&mut self, msg: impl Into<String>, is_error: bool, cx: &mut Context<Self>) {
        self.notice = Some((msg.into(), is_error));
        cx.notify();
    }

    fn run_hf_search(&mut self, cx: &mut Context<Self>) {
        let query = self.search_input.read(cx).value().trim().to_string();
        if query.is_empty() || self.searching {
            return;
        }
        self.searching = true;
        self.search_error = None;
        cx.notify();

        let rx = self.backend.search_hf(query, self.search_format);
        cx.spawn(async move |this, cx| {
            let result = rx.await.unwrap_or_else(|_| Err("search cancelled".into()));
            let _ = this.update(cx, |this, cx| {
                this.searching = false;
                match result {
                    Ok(hits) => this.search_results = hits,
                    Err(e) => {
                        this.search_results.clear();
                        this.search_error = Some(e);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn install_mlx_runtime(&mut self, cx: &mut Context<Self>) {
        if self.installing_mlx {
            return;
        }
        self.installing_mlx = true;
        self.notice = None;
        cx.notify();
        let rx = self.backend.install_mlx_runtime();
        cx.spawn(async move |this, cx| {
            let result = rx.await.unwrap_or_else(|_| Err("install cancelled".into()));
            let _ = this.update(cx, |this, cx| {
                this.installing_mlx = false;
                match result {
                    Ok(status) => {
                        let msg = match &status {
                            MlxRuntimeStatus::Ready { label, source, .. } => {
                                format!("MLX runtime ready ({label} via {source}).")
                            }
                            _ => "MLX runtime installation finished.".into(),
                        };
                        this.mlx_status = status;
                        this.set_notice(msg, false, cx);
                    }
                    Err(e) => {
                        this.set_notice(format!("MLX runtime install failed: {e}"), true, cx);
                    }
                }
            });
        })
        .detach();
    }

    fn check_hf_repo(&mut self, repo: String, cx: &mut Context<Self>) {
        if !self.checking_hf.insert(repo.clone()) {
            return;
        }
        cx.notify();
        let rx = self.backend.check_model(repo.clone());
        cx.spawn(async move |this, cx| {
            let res = rx.await.unwrap_or_else(|_| Err("check cancelled".into()));
            let _ = this.update(cx, |this, cx| {
                this.checking_hf.remove(&repo);
                this.checked_hf.insert(repo, res);
                cx.notify();
            });
        })
        .detach();
    }

    fn start_download(&mut self, model: CatalogModel, cx: &mut Context<Self>) {
        match self.backend.start_download_model(model) {
            Ok(_) => {
                self.notice = None;
            }
            Err(e) => {
                self.notice = Some((e, true));
            }
        }
        cx.notify();
    }

    fn request_load_model(&mut self, model_id: String, model_name: String, cx: &mut Context<Self>) {
        match self.backend.app.room_for(&model_id) {
            Ok(room) if room.fits => {
                self.dispatch_load(model_id, Vec::new(), cx);
            }
            Ok(room) => {
                let loaded = self.backend.app.models();
                let unload_names: Vec<String> = room
                    .unload
                    .iter()
                    .map(|id| {
                        loaded
                            .iter()
                            .find(|m| &m.id == id)
                            .map(|m| m.name.clone())
                            .unwrap_or_else(|| id.clone())
                    })
                    .collect();
                self.pending_load = Some(PendingLoad {
                    model_id,
                    model_name,
                    unload_ids: room.unload,
                    unload_names,
                });
                cx.notify();
            }
            Err(e) => {
                self.set_notice(format!("{e:#}"), true, cx);
            }
        }
    }

    fn dispatch_load(
        &mut self,
        model_id: String,
        unload_first: Vec<String>,
        cx: &mut Context<Self>,
    ) {
        self.pending_load = None;
        self.notice = None;
        let rx = self.backend.load_model(model_id, unload_first);
        cx.notify();
        cx.spawn(async move |this, cx| {
            if let Ok(Err(err)) = rx.await {
                let _ = this.update(cx, |this, cx| {
                    this.notice = Some((err, true));
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn dispatch_unload(&mut self, model_id: Option<String>, cx: &mut Context<Self>) {
        let rx = self.backend.unload_model(model_id);
        cx.spawn(async move |this, cx| {
            let _ = rx.await;
            let _ = this.update(cx, |_, cx| cx.notify());
        })
        .detach();
    }

    fn trigger_rescan(&mut self, cx: &mut Context<Self>) {
        if self.rescanning {
            return;
        }
        self.rescanning = true;
        cx.notify();
        let app = self.backend.app.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let _ = tokio::task::spawn_blocking(move || app.rescan_and_notify()).await;
            let _ = tx.send(());
        });
        cx.spawn(async move |this, cx| {
            let _ = rx.await;
            let _ = this.update(cx, |this, cx| {
                this.rescanning = false;
                cx.notify();
            });
        })
        .detach();
    }

    fn start_editing_project(
        &mut self,
        project: Project,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let name_val = project.name.clone();
        let hosts_val = project.allowed_hosts.join(", ");
        let programs_val = project.blocked_programs.join(", ");

        let name_input = cx.new(|cx| {
            let mut s = InputState::new(window, cx).placeholder("Project name");
            s.set_value(name_val, window, cx);
            s
        });
        let hosts_input = cx.new(|cx| {
            let mut s = InputState::new(window, cx).placeholder("e.g. docs.rs, crates.io");
            s.set_value(hosts_val, window, cx);
            s
        });
        let programs_input = cx.new(|cx| {
            let mut s = InputState::new(window, cx).placeholder("e.g. ssh, docker, sudo");
            s.set_value(programs_val, window, cx);
            s
        });

        let hosts_for_name = hosts_input.clone();
        let name_sub = cx.subscribe_in(
            &name_input,
            window,
            move |_this, _, event: &InputEvent, window, cx| {
                if let InputEvent::PressEnter { .. } = event {
                    hosts_for_name.update(cx, |s, cx| s.focus(window, cx));
                }
            },
        );
        let programs_for_hosts = programs_input.clone();
        let hosts_sub = cx.subscribe_in(
            &hosts_input,
            window,
            move |_this, _, event: &InputEvent, window, cx| {
                if let InputEvent::PressEnter { .. } = event {
                    programs_for_hosts.update(cx, |s, cx| s.focus(window, cx));
                }
            },
        );
        let programs_sub = cx.subscribe_in(
            &programs_input,
            window,
            |this, _, event: &InputEvent, _window, cx| {
                if let InputEvent::PressEnter { .. } = event {
                    this.save_editing_project(cx);
                }
            },
        );

        name_input.update(cx, |s, cx| s.focus(window, cx));

        let project_id = project.id.clone();
        let main_dir = project.main().to_path_buf();
        let initial_choices = vec![
            sandbox::Choice {
                isolation: Isolation::MacosSandbox,
                label: "macOS sandbox",
                unavailable: None,
                setup: None,
            },
            sandbox::Choice {
                isolation: Isolation::LinuxVm,
                label: "Linux VM",
                unavailable: (project.isolation != Isolation::LinuxVm)
                    .then(|| "Checking availability…".to_string()),
                setup: None,
            },
        ];

        self.editing_project = Some(ProjectEditor {
            project,
            name_input,
            hosts_input,
            programs_input,
            isolation_choices: initial_choices,
            mcp_servers: Vec::new(),
            _subs: vec![name_sub, hosts_sub, programs_sub],
        });
        self.confirm_delete_project = None;
        cx.notify();

        // Probe sandbox choices and OpenCode MCP servers off the UI thread once per edit session.
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let res = tokio::task::spawn_blocking(move || {
                let choices = sandbox::choices(&main_dir);
                let mcp_servers: Vec<String> = opencode::mcp_servers()
                    .into_iter()
                    .map(|s| s.name)
                    .collect();
                (choices, mcp_servers)
            })
            .await;
            if let Ok(res) = res {
                let _ = tx.send(res);
            }
        });
        cx.spawn(async move |this, cx| {
            if let Ok((choices, mcp_servers)) = rx.await {
                let _ = this.update(cx, |this, cx| {
                    if let Some(ed) = &mut this.editing_project
                        && ed.project.id == project_id
                    {
                        ed.isolation_choices = choices;
                        ed.mcp_servers = mcp_servers;
                        cx.notify();
                    }
                });
            }
        })
        .detach();
    }

    fn save_editing_project(&mut self, cx: &mut Context<Self>) {
        let Some(editor) = self.editing_project.take() else {
            return;
        };
        let mut project = editor.project;
        project.name = editor.name_input.read(cx).value().trim().to_string();
        project.allowed_hosts = split_tokens(&editor.hosts_input.read(cx).value());
        project.blocked_programs = split_tokens(&editor.programs_input.read(cx).value());

        match self.backend.app.save_project(project) {
            Ok(saved) => {
                self.set_notice(format!("Saved {}.", saved.name), false, cx);
            }
            Err(e) => {
                self.set_notice(format!("{e:#}"), true, cx);
            }
        }
    }

    pub fn show_notice(&mut self, msg: String, is_error: bool, cx: &mut Context<Self>) {
        self.set_notice(msg, is_error, cx);
    }

    fn copy_text(&mut self, field: &'static str, text: String, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        self.copied_field = Some(field);
        cx.notify();
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(std::time::Duration::from_secs(2))
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.copied_field == Some(field) {
                    this.copied_field = None;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn info_popover(
        &self,
        id: impl Into<gpui_kit::ElementId>,
        model: &CatalogModel,
        fit: Option<&Fit>,
        cx: &App,
    ) -> impl IntoElement {
        let is_dark = cx.theme().mode == ThemeMode::Dark;
        let p = palette(is_dark);
        let title = model.name.clone();
        let desc = model.description.clone();
        let quant = format!("{}, {} download", model.quant.label, gib(model.quant.size));
        let context = fit
            .map(|f| format!("{}k tokens", f.context / 1024))
            .unwrap_or_else(|| "Too large for this machine".into());
        let mem = fit
            .map(|f| format!("about {} while running", gib(f.required)))
            .unwrap_or_else(|| "—".into());

        Popover::new(id)
            .anchor(Anchor::TopRight)
            .trigger(Button::new("info-btn").small().label("i"))
            .content(move |_, _, _| {
                v_flex()
                    .w(px(300.0))
                    .gap_2()
                    .child(
                        div()
                            .text_sm()
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .child(title.clone()),
                    )
                    .when(!desc.is_empty(), |box_| {
                        box_.child(div().text_xs().text_color(p.muted).child(desc.clone()))
                    })
                    .child(
                        v_flex()
                            .gap_1()
                            .text_xs()
                            .child(format!("File: {quant}"))
                            .child(format!("Context: {context}"))
                            .child(format!("Memory: {mem}")),
                    )
            })
    }

    fn render_download_bar(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        if self.downloads.is_empty() {
            return None;
        }
        let is_dark = cx.theme().mode == ThemeMode::Dark;
        let p = palette(is_dark);
        let mut active: Vec<(DownloadEvent, Instant)> = self.downloads.values().cloned().collect();
        active.sort_by(|a, b| a.0.name.cmp(&b.0.name));

        Some(
            v_flex()
                .flex_shrink_0()
                .px_5()
                .py_2()
                .gap_2()
                .bg(p.panel)
                .border_b_1()
                .border_color(p.line)
                .children(active.into_iter().enumerate().map(|(i, (dl, started))| {
                    let pct = if dl.total > 0 {
                        ((dl.done as f64 / dl.total as f64) * 100.0).clamp(0.0, 100.0)
                    } else {
                        0.0
                    };
                    let eta = format_eta(dl.done, dl.total, started);
                    let dl_id = dl.id.clone();
                    v_flex()
                        .gap_1()
                        .child(
                            h_flex()
                                .justify_between()
                                .items_center()
                                .gap_2()
                                .child(
                                    div()
                                        .text_xs()
                                        .font_weight(gpui_kit::FontWeight::MEDIUM)
                                        .child(format!(
                                            "Downloading {} — {} / {} ({:.0}%){eta}",
                                            dl.name,
                                            gib(dl.done),
                                            gib(dl.total),
                                            pct
                                        )),
                                )
                                .child(
                                    Button::new(("cancel-dl", i))
                                        .small()
                                        .label("Cancel")
                                        .on_click(cx.listener(move |this, _, _, _| {
                                            this.backend.app.cancel_download(&dl_id);
                                        })),
                                ),
                        )
                        .child(
                            div()
                                .w_full()
                                .h(px(5.0))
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
                })),
        )
    }

    fn render_loading_bar(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let loading: Vec<(String, String, f32, String)> = self
            .backend
            .app
            .models()
            .into_iter()
            .filter_map(|m| match m.state {
                LoadState::Loading { progress, stage } => Some((
                    m.id,
                    m.name,
                    progress.unwrap_or(0.04).clamp(0.02, 0.99),
                    stage.unwrap_or_else(|| "Loading model…".into()),
                )),
                _ => None,
            })
            .collect();
        if loading.is_empty() {
            return None;
        }
        let is_dark = cx.theme().mode == ThemeMode::Dark;
        let p = palette(is_dark);
        Some(
            v_flex()
                .flex_shrink_0()
                .px_5()
                .py_2()
                .gap_2()
                .bg(p.panel)
                .border_b_1()
                .border_color(p.line)
                .children(loading.into_iter().enumerate().map(|(i, (mid, name, frac, stage))| {
                    v_flex()
                        .gap_1()
                        .child(
                            h_flex()
                                .justify_between()
                                .items_center()
                                .gap_2()
                                .child(
                                    div()
                                        .text_xs()
                                        .font_weight(gpui_kit::FontWeight::MEDIUM)
                                        .child(format!(
                                            "Loading {name} — {stage} ({:.0}%)",
                                            frac * 100.0
                                        )),
                                )
                                .child(
                                    Button::new(("cancel-load", i))
                                        .small()
                                        .label("Cancel")
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.dispatch_unload(Some(mid.clone()), cx);
                                        })),
                                ),
                        )
                        .child(
                            div()
                                .w_full()
                                .h(px(5.0))
                                .rounded_full()
                                .bg(p.chip)
                                .overflow_hidden()
                                .child(
                                    div()
                                        .h_full()
                                        .w(gpui_kit::relative(frac))
                                        .bg(p.accent),
                                ),
                        )
                })),
        )
    }

    fn render_model_action(
        &self,
        key_prefix: &'static str,
        idx: usize,
        catalog_model: &CatalogModel,
        installed: &[installed::InstalledModel],
        loaded: &[superviser_backend::LoadedModel],
        cx: &mut Context<Self>,
    ) -> gpui_kit::AnyElement {
        let catalog_id = installed::model_id(catalog_model);
        let local_match = installed
            .iter()
            .find(|m| m.id == catalog_id || m.model.repo.eq_ignore_ascii_case(&catalog_model.repo));
        let is_downloading = self.downloads.contains_key(&catalog_id);

        if let Some(local) = local_match {
            let loaded_entry = loaded.iter().find(|l| l.id == local.id);
            let lid = local.id.clone();
            let lname = local.model.name.clone();
            let removable = local.source == Source::App;
            let confirming_del = self.confirm_delete_model.as_deref() == Some(local.id.as_str());
            match loaded_entry.map(|l| &l.state) {
                Some(LoadState::Running { context }) => h_flex()
                    .gap_2()
                    .items_center()
                    .child(Tag::success().small().child(format!("Running ({}k)", context / 1024)))
                    .child(
                        Button::new((key_prefix, idx))
                            .small()
                            .label("Unload")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.dispatch_unload(Some(lid.clone()), cx);
                            })),
                    )
                    .when(removable, |row| {
                        row.child(
                            Button::new(gpui_kit::SharedString::from(format!("{key_prefix}-del-dis-{idx}")))
                                .ghost()
                                .small()
                                .disabled(true)
                                .icon(IconName::Trash)
                                .tooltip("Unload the model first to delete it"),
                        )
                    })
                    .into_any_element(),
                Some(LoadState::Loading { progress, .. }) => {
                    let label = match progress {
                        Some(f) => format!("Loading… {:.0}%", f * 100.0),
                        None => "Loading…".into(),
                    };
                    h_flex()
                        .gap_2()
                        .items_center()
                        .child(Tag::secondary().small().child(label))
                        .child(
                            Button::new((key_prefix, idx))
                                .small()
                                .label("Cancel")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.dispatch_unload(Some(lid.clone()), cx);
                                })),
                        )
                        .into_any_element()
                }
                _ if removable && confirming_del => {
                    let lid_del = lid.clone();
                    h_flex()
                        .gap_1p5()
                        .items_center()
                        .child(
                            Button::new(gpui_kit::SharedString::from(format!("{key_prefix}-del-yes-{idx}")))
                                .danger()
                                .small()
                                .label("Delete")
                                .tooltip(format!("Delete {lname} from disk"))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.confirm_delete_model = None;
                                    if let Err(e) = this.backend.app.delete_model(&lid_del) {
                                        this.set_notice(format!("{e:#}"), true, cx);
                                    } else {
                                        cx.notify();
                                    }
                                })),
                        )
                        .child(
                            Button::new(gpui_kit::SharedString::from(format!("{key_prefix}-del-no-{idx}")))
                                .small()
                                .label("Cancel")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.confirm_delete_model = None;
                                    cx.notify();
                                })),
                        )
                        .into_any_element()
                }
                _ => {
                    let lid_del = lid.clone();
                    h_flex()
                        .gap_1p5()
                        .items_center()
                        .child(
                            Button::new((key_prefix, idx))
                                .primary()
                                .small()
                                .label("Start")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.request_load_model(lid.clone(), lname.clone(), cx);
                                })),
                        )
                        .when(removable, |row| {
                            row.child(
                                Button::new(gpui_kit::SharedString::from(format!("{key_prefix}-del-{idx}")))
                                    .ghost()
                                    .small()
                                    .icon(IconName::Trash)
                                    .tooltip("Delete downloaded model from disk")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.confirm_delete_model = Some(lid_del.clone());
                                        cx.notify();
                                    })),
                            )
                        })
                        .into_any_element()
                }
            }
        } else if is_downloading {
            Tag::secondary()
                .small()
                .child("Downloading…")
                .into_any_element()
        } else {
            let model_clone = catalog_model.clone();
            Button::new((key_prefix, idx))
                .small()
                .label(format!("Download ({})", whole_gib(catalog_model.quant.size)))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.start_download(model_clone.clone(), cx);
                }))
                .into_any_element()
        }
    }

    fn render_models_tab(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let is_dark = cx.theme().mode == ThemeMode::Dark;
        let p = palette(is_dark);
        let hw = &self.backend.app.hardware;
        let model_hw = self.backend.app.model_hardware();
        let offers = self.backend.app.catalog.offers(&model_hw);
        let picks = Catalog::picks(&offers, hw.total_memory);
        let hidden = self
            .backend
            .app
            .catalog
            .models
            .len()
            .saturating_sub(offers.len());
        let installed = self.backend.app.installed();
        let loaded = self.backend.app.models();

        let local_label = if installed.is_empty() {
            "On this Mac".to_string()
        } else {
            format!("On this Mac ({})", installed.len())
        };

        v_flex()
            .gap_4()
            // Inline room confirmation when loading a model requires unloading another
            .when_some(self.pending_load.as_ref(), |col, pending| {
                let mid = pending.model_id.clone();
                let unload_ids = pending.unload_ids.clone();
                let names = pending.unload_names.join(" and ");
                let verb = if pending.unload_ids.len() == 1 {
                    "uses"
                } else {
                    "use"
                };
                col.child(
                    h_flex()
                        .p_3()
                        .gap_3()
                        .items_center()
                        .rounded(px(8.0))
                        .bg(p.warn.opacity(0.14))
                        .border_1()
                        .border_color(p.warn)
                        .child(
                            div()
                                .flex_1()
                                .text_xs()
                                .child(format!(
                                    "Loading {} needs the memory {names} {verb}. Unload {names} to make room?",
                                    pending.model_name
                                )),
                        )
                        .child(
                            Button::new("confirm-room-load")
                                .primary()
                                .small()
                                .label("Unload & load")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.dispatch_load(mid.clone(), unload_ids.clone(), cx);
                                })),
                        )
                        .child(
                            Button::new("cancel-room-load")
                                .small()
                                .label("Cancel")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.pending_load = None;
                                    cx.notify();
                                })),
                        ),
                )
            })
            .child(
                h_flex().child(
                    TabBar::new("model-filter")
                        .segmented()
                        .selected_index(self.model_filter)
                        .on_click(cx.listener(|this, ix, _, cx| {
                            this.model_filter = *ix;
                            if *ix == 1 {
                                this.refresh_local_storage_info(cx);
                            }
                            cx.notify();
                        }))
                        .child(Tab::new().label("Suggested"))
                        .child(Tab::new().label(local_label)),
                ),
            )
            .when(self.model_filter == 0, |col| {
                let kind = if hw.unified_memory {
                    "This Mac"
                } else {
                    "This computer"
                };
                col.child(
                    v_flex()
                        .gap_1()
                        .child(
                            div()
                                .text_lg()
                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                .child("Pick a model"),
                        )
                        .child(div().text_sm().text_color(p.muted).child(format!(
                            "{kind} has {} of memory. Up to {} can go to a model. Only models that fit are shown.",
                            whole_gib(hw.total_memory),
                            gib(model_hw.model_budget)
                        ))),
                )
                .child(
                    v_flex()
                        .gap_2()
                        .children(picks.iter().enumerate().map(|(i, pick)| {
                            let role = match pick.role {
                                Role::MostCapable => "Most capable",
                                Role::Fast => "Capable and fast",
                                Role::Light => "Lighter",
                                Role::Basic => "For basic tasks",
                            };
                            let left = hw.total_memory.saturating_sub(pick.offer.fit.required);
                            let summary = format!(
                                "{} · Leaves {} for your other apps",
                                if pick.offer.fast {
                                    "Quick replies"
                                } else {
                                    "Slower replies"
                                },
                                whole_gib(left)
                            );
                            let suggested = i == 0;

                            h_flex()
                                .p_3()
                                .gap_3()
                                .items_center()
                                .rounded(px(10.0))
                                .bg(p.panel)
                                .border_1()
                                .border_color(if suggested { p.accent } else { p.line })
                                .child(
                                    v_flex()
                                        .flex_1()
                                        .min_w_0()
                                        .gap_1()
                                        .child(
                                            h_flex()
                                                .gap_2()
                                                .items_baseline()
                                                .child(
                                                    div()
                                                        .text_sm()
                                                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                        .child(role),
                                                )
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .text_color(p.muted)
                                                        .child(pick.offer.model.name.clone()),
                                                ),
                                        )
                                        .child(div().text_xs().text_color(p.muted).child(summary))
                                        .when(suggested, |body| {
                                            body.child(
                                                h_flex().mt_1().child(
                                                    Tag::primary()
                                                        .small()
                                                        .child("Good place to start"),
                                                ),
                                            )
                                        }),
                                )
                                .child(self.info_popover(
                                    ("pick-info", i),
                                    &pick.offer.model,
                                    Some(&pick.offer.fit),
                                    cx,
                                ))
                                .child(self.render_model_action(
                                    "pick-act",
                                    i,
                                    &pick.offer.model,
                                    &installed,
                                    &loaded,
                                    cx,
                                ))
                        })),
                )
                // Expandable full catalog + Hugging Face search
                .child(
                    v_flex()
                        .gap_2()
                        .pt_2()
                        .child(
                            Button::new("toggle-all-models")
                                .link()
                                .small()
                                .label(if self.show_all_models {
                                    format!(
                                        "▾ Hide all {} catalog models & Hugging Face search",
                                        offers.len()
                                    )
                                } else {
                                    format!(
                                        "▸ All {} catalog models & Hugging Face search ({hidden} too large)",
                                        offers.len()
                                    )
                                })
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.show_all_models = !this.show_all_models;
                                    cx.notify();
                                })),
                        )
                        .when(self.show_all_models, |more| {
                            more.child(
                                v_flex()
                                    .gap_2()
                                    .children(offers.iter().enumerate().map(|(i, offer)| {
                                        h_flex()
                                            .p_3()
                                            .gap_3()
                                            .items_center()
                                            .rounded(px(8.0))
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
                                                            .child(offer.model.name.clone()),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_xs()
                                                            .text_color(p.muted)
                                                            .child(offer.model.description.clone()),
                                                    ),
                                            )
                                            .child(self.info_popover(
                                                ("offer-info", i),
                                                &offer.model,
                                                Some(&offer.fit),
                                                cx,
                                            ))
                                            .child(self.render_model_action(
                                                "offer-act",
                                                i,
                                                &offer.model,
                                                &installed,
                                                &loaded,
                                                cx,
                                            ))
                                    })),
                            )
                            .child(
                                v_flex()
                                    .mt_3()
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
                                                    .child(if mlx::is_supported_platform() {
                                                        "Search Hugging Face (GGUF & MLX models)"
                                                    } else {
                                                        "Search Hugging Face (GGUF models)"
                                                    }),
                                            )
                                            .when(mlx::is_supported_platform(), |row| {
                                                let fmt = self.search_format;
                                                row.child(
                                                    h_flex()
                                                        .gap_1()
                                                        .children([
                                                            ("All", SearchFormat::All, "hf-fmt-all"),
                                                            ("GGUF", SearchFormat::Gguf, "hf-fmt-gguf"),
                                                            ("MLX", SearchFormat::Mlx, "hf-fmt-mlx"),
                                                        ].into_iter().map(|(lbl, target, id)| {
                                                            let btn = Button::new(id).xsmall().label(lbl);
                                                            let btn = if fmt == target { btn.primary() } else { btn.ghost() };
                                                            btn.on_click(cx.listener(move |this, _, _, cx| {
                                                                this.search_format = target;
                                                                if !this.search_input.read(cx).value().trim().is_empty() {
                                                                    this.run_hf_search(cx);
                                                                } else {
                                                                    cx.notify();
                                                                }
                                                            }))
                                                        })),
                                                )
                                            }),
                                    )
                                    .child(
                                        h_flex()
                                            .gap_2()
                                            .child(div().flex_1().child(Input::new(&self.search_input)))
                                            .child(
                                                Button::new("hf-search")
                                                    .primary()
                                                    .label(if self.searching {
                                                        "Searching…"
                                                    } else {
                                                        "Search"
                                                    })
                                                    .disabled(self.searching)
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.run_hf_search(cx);
                                                    })),
                                            ),
                                    )
                                    .when_some(self.search_error.clone(), |box_, err| {
                                        box_.child(
                                            div()
                                                .p_2()
                                                .rounded(px(6.0))
                                                .bg(p.bad.opacity(0.14))
                                                .text_color(p.bad)
                                                .text_xs()
                                                .child(err),
                                        )
                                    })
                                    .children(self.search_results.iter().enumerate().map(|(i, hit)| {
                                        let repo = hit.id.clone();
                                        let checking = self.checking_hf.contains(&repo);
                                        let checked = self.checked_hf.get(&repo).cloned();
                                        v_flex()
                                            .id(("hf-hit", i))
                                            .p_2()
                                            .gap_2()
                                            .rounded(px(8.0))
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
                                                            .flex_1()
                                                            .min_w_0()
                                                            .child(div().text_sm().truncate().child(hit.id.clone()))
                                                            .child(
                                                                h_flex()
                                                                    .gap_1()
                                                                    .child(if hit.format == ModelFormat::Mlx {
                                                                        Tag::primary().small().child("MLX")
                                                                    } else {
                                                                        Tag::secondary().small().child("GGUF")
                                                                    })
                                                                    .child(Tag::secondary().small().child(format!(
                                                                        "{} downloads",
                                                                        hit.downloads
                                                                    )))
                                                                    .child(Tag::secondary().small().child(format!(
                                                                        "{} likes",
                                                                        hit.likes
                                                                    ))),
                                                            ),
                                                    )
                                                    .child(match &checked {
                                                        Some(Ok((model, Some(_)))) => {
                                                            self.render_model_action(
                                                                "hf-dl",
                                                                i,
                                                                model,
                                                                &installed,
                                                                &loaded,
                                                                cx,
                                                            )
                                                        }
                                                        Some(Ok((_, None))) => Tag::secondary()
                                                            .small()
                                                            .child("Too large")
                                                            .into_any_element(),
                                                        _ => {
                                                            let repo_btn = repo.clone();
                                                            Button::new(("hf-check", i))
                                                                .small()
                                                                .disabled(checking)
                                                                .label(if checking {
                                                                    "Checking…"
                                                                } else {
                                                                    "Check fit"
                                                                })
                                                                .on_click(cx.listener(
                                                                    move |this, _, _, cx| {
                                                                        this.check_hf_repo(
                                                                            repo_btn.clone(),
                                                                            cx,
                                                                        );
                                                                    },
                                                                ))
                                                                .into_any_element()
                                                        }
                                                    }),
                                            )
                                            .when_some(checked, |row, res| match res {
                                                Ok((model, Some(fit))) => row.child(
                                                    div().text_xs().text_color(p.muted).child(
                                                        format!(
                                                            "{} · {} download · {}k context (~{} in memory)",
                                                            model.quant.label,
                                                            gib(model.quant.size),
                                                            fit.context / 1024,
                                                            gib(fit.required)
                                                        ),
                                                    ),
                                                ),
                                                Ok((model, None)) => row.child(
                                                    div().text_xs().text_color(p.warn).child(
                                                        format!(
                                                            "{} ({}) is too large for this machine's memory budget.",
                                                            model.quant.label,
                                                            gib(model.quant.size)
                                                        ),
                                                    ),
                                                ),
                                                Err(err) => row.child(
                                                    div()
                                                        .text_xs()
                                                        .text_color(p.bad)
                                                        .child(err),
                                                ),
                                            })
                                    })),
                            )
                        }),
                )
            })
            .when(self.model_filter == 1, |col| {
                let discovery = self.backend.app.discovery.lock().unwrap();
                let found_gguf = discovery.models.iter().filter(|m| !m.model.format.is_mlx()).count();
                let found_mlx = discovery.models.iter().filter(|m| m.model.format.is_mlx()).count();
                drop(discovery);
                let mlx_status = self.mlx_status.clone();
                let (use_other, save_convs, idle_unload) = {
                    let s = self.backend.app.settings.lock().unwrap();
                    (s.use_other_apps, s.save_conversations, s.idle_unload_minutes)
                };
                let conv_summary = &self.conv_summary;

                col.child(
                    div()
                        .text_lg()
                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                        .child("On this Mac"),
                )
                .when(installed.is_empty(), |box_| {
                    box_.child(
                        div()
                            .text_sm()
                            .text_color(p.muted)
                            .child("No local GGUF or MLX models found yet. Pick one from Suggested or search Hugging Face to download."),
                    )
                })
                .children(installed.iter().enumerate().map(|(i, m)| {
                    let mid = m.id.clone();
                    let mname = m.model.name.clone();
                    let loaded_entry = loaded.iter().find(|l| l.id == m.id);
                    let is_loaded = loaded_entry.is_some_and(|l| !matches!(l.state, LoadState::Failed { .. }));
                    let fits = self.backend.app.fit(&m.model).is_some();
                    let removable = m.source == Source::App;
                    let confirming_del = self.confirm_delete_model.as_deref() == Some(m.id.as_str());

                    let state_badge = match loaded_entry.map(|l| &l.state) {
                        Some(LoadState::Running { context }) => {
                            Some((format!("Running ({}k)", context / 1024), p.good))
                        }
                        Some(LoadState::Loading { progress, stage }) => {
                            let text = match (stage, progress) {
                                (Some(st), Some(f)) => format!("{st} ({:.0}%)", f * 100.0),
                                (Some(st), None) => st.clone(),
                                (None, Some(f)) => format!("Loading… {:.0}%", f * 100.0),
                                (None, None) => "Loading…".into(),
                            };
                            Some((text, p.accent))
                        }
                        Some(LoadState::Failed { error }) => Some((format!("Failed: {error}"), p.bad)),
                        None => None,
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
                                                .child(format!(
                                                    "{}{}",
                                                    m.model.name,
                                                    if is_loaded { " ●" } else { "" }
                                                )),
                                        )
                                        .child(
                                            h_flex()
                                                .flex_wrap()
                                                .gap_1()
                                                .when(m.model.format.is_mlx(), |tags| {
                                                    tags.child(Tag::primary().small().child("MLX"))
                                                })
                                                .child(Tag::secondary().small().child(format!(
                                                    "{} · {}",
                                                    m.model.quant.label,
                                                    gib(m.model.quant.size)
                                                )))
                                                .when(m.source == Source::App, |tags| {
                                                    tags.child(
                                                        Tag::secondary()
                                                            .small()
                                                            .child("Downloaded by app"),
                                                    )
                                                })
                                                .when(m.source != Source::App, |tags| {
                                                    tags.child(
                                                        Tag::success()
                                                            .small()
                                                            .child(format!("from {}", m.source.label())),
                                                    )
                                                }),
                                        )
                                        .when_some(state_badge, |col, (text, color)| {
                                            col.child(div().text_xs().text_color(color).child(text))
                                        }),
                                )
                                .child(
                                    h_flex()
                                        .gap_2()
                                        .child(if is_loaded {
                                            let mid_u = mid.clone();
                                            Button::new(("local-unload", i))
                                                .small()
                                                .label("Unload")
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.dispatch_unload(Some(mid_u.clone()), cx);
                                                }))
                                        } else {
                                            let mid_l = mid.clone();
                                            let mname_l = mname.clone();
                                            Button::new(("local-load", i))
                                                .primary()
                                                .small()
                                                .disabled(!fits)
                                                .label(if fits { "Load" } else { "Too large" })
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.request_load_model(
                                                        mid_l.clone(),
                                                        mname_l.clone(),
                                                        cx,
                                                    );
                                                }))
                                        })
                                        .when(removable && !confirming_del, |row| {
                                            let mid_d = mid.clone();
                                            row.child(
                                                Button::new(("local-del", i))
                                                    .ghost()
                                                    .small()
                                                    .disabled(is_loaded)
                                                    .icon(IconName::Trash)
                                                    .tooltip(if is_loaded {
                                                        "Unload the model first to delete it"
                                                    } else {
                                                        "Delete downloaded model from disk"
                                                    })
                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                        this.confirm_delete_model = Some(mid_d.clone());
                                                        cx.notify();
                                                    })),
                                            )
                                        })
                                        .when(!removable, |row| {
                                            let reveal_path =
                                                m.entry_path().unwrap_or_else(|| m.dir.clone());
                                            let source_label = m.source.label();
                                            row.child(
                                                Button::new(("local-reveal", i))
                                                    .ghost()
                                                    .small()
                                                    .icon(IconName::FolderOpen)
                                                    .tooltip(format!(
                                                        "Managed by {source_label} — reveal in Finder to remove"
                                                    ))
                                                    .on_click(move |_, _, _| {
                                                        let _ = std::process::Command::new("/usr/bin/open")
                                                            .arg("-R")
                                                            .arg(&reveal_path)
                                                            .spawn();
                                                    }),
                                            )
                                        }),
                                ),
                        )
                        .when(confirming_del, |card| {
                            let mid_d = mid.clone();
                            card.child(
                                h_flex()
                                    .p_2()
                                    .gap_2()
                                    .items_center()
                                    .rounded(px(6.0))
                                    .bg(p.bad.opacity(0.12))
                                    .child(
                                        div()
                                            .flex_1()
                                            .text_xs()
                                            .child(format!("Delete {mname} from disk?")),
                                    )
                                    .child(
                                        Button::new(("confirm-del-model", i))
                                            .danger()
                                            .small()
                                            .label("Delete")
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.confirm_delete_model = None;
                                                if let Err(e) = this.backend.app.delete_model(&mid_d) {
                                                    this.set_notice(format!("{e:#}"), true, cx);
                                                } else {
                                                    cx.notify();
                                                }
                                            })),
                                    )
                                    .child(
                                        Button::new(("cancel-del-model", i))
                                            .small()
                                            .label("Cancel")
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.confirm_delete_model = None;
                                                cx.notify();
                                            })),
                                    ),
                            )
                        })
                }))
                // Other apps discovery settings
                .child(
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
                                .child(
                                    Checkbox::new("use-other-apps")
                                        .checked(use_other)
                                        .label("Use models other apps already downloaded (LM Studio, Ollama, oMLX, HF cache)")
                                        .on_click(cx.listener(|this, checked, _, cx| {
                                            this.backend.app.settings.lock().unwrap().use_other_apps = *checked;
                                            if let Err(e) = this.backend.app.save_settings() {
                                                this.set_notice(format!("{e:#}"), true, cx);
                                                return;
                                            }
                                            this.trigger_rescan(cx);
                                        })),
                                )
                                .child(
                                    Button::new("rescan-models")
                                        .small()
                                        .disabled(self.rescanning)
                                        .label(if self.rescanning { "Scanning…" } else { "Rescan" })
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.trigger_rescan(cx);
                                        })),
                                ),
                        )
                        .child(div().text_xs().text_color(p.muted).child(format!(
                            "Found {found_gguf} usable GGUF models and {found_mlx} usable MLX models from other apps."
                        ))),
                )
                // Apple Silicon MLX runtime card
                .when(mlx::is_supported_platform(), |box_| {
                    let installing = self.installing_mlx;
                    box_.child(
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
                                        h_flex()
                                            .gap_2()
                                            .items_center()
                                            .child(
                                                div()
                                                    .text_sm()
                                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                    .child("Apple Silicon MLX runtime"),
                                            )
                                            .child(match &mlx_status {
                                                MlxRuntimeStatus::Ready { label, source, .. } => {
                                                    Tag::success()
                                                        .small()
                                                        .child(format!("Ready · {label} ({source})"))
                                                }
                                                MlxRuntimeStatus::NotInstalled { .. } => {
                                                    Tag::secondary().small().child("Not installed")
                                                }
                                                MlxRuntimeStatus::UnsupportedPlatform => {
                                                    Tag::secondary().small().child("Apple Silicon only")
                                                }
                                            }),
                                    )
                                    .when(matches!(mlx_status, MlxRuntimeStatus::NotInstalled { .. }), |row| {
                                        row.child(
                                            Button::new("install-mlx-runtime")
                                                .primary()
                                                .small()
                                                .disabled(installing)
                                                .label(if installing {
                                                    "Installing mlx-lm…"
                                                } else {
                                                    "Install MLX runtime"
                                                })
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.install_mlx_runtime(cx);
                                                })),
                                        )
                                    }),
                            )
                            .child(div().text_xs().text_color(p.muted).child(match &mlx_status {
                                MlxRuntimeStatus::Ready { label, source, .. } => format!(
                                    "MLX models run offline on Apple Silicon unified memory via {label} ({source}). Set SUPERVISER_MLX_SERVER to override with a custom or native Swift sidecar."
                                ),
                                MlxRuntimeStatus::NotInstalled { has_uv, has_python } => {
                                    if *has_uv {
                                        "Installs Apple's mlx-lm into an isolated app-managed virtual environment using uv (system Python is untouched).".into()
                                    } else if *has_python {
                                        "Installs Apple's mlx-lm into an isolated app-managed virtual environment using python3.".into()
                                    } else {
                                        "Install uv (`brew install uv`) or Python 3, or point SUPERVISER_MLX_SERVER at an OpenAI-compatible MLX binary.".into()
                                    }
                                }
                                MlxRuntimeStatus::UnsupportedPlatform => {
                                    "MLX models require a Mac with Apple Silicon.".into()
                                }
                            })),
                    )
                })
                // Saved conversations card
                .child(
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
                                .child(
                                    Checkbox::new("save-conversations")
                                        .checked(save_convs)
                                        .label("Save each model's last conversation to disk for instant resume")
                                        .on_click(cx.listener(|this, checked, _, cx| {
                                            if let Err(e) = this.backend.app.set_save_conversations(*checked) {
                                                this.set_notice(format!("{e:#}"), true, cx);
                                            } else {
                                                this.refresh_local_storage_info(cx);
                                                cx.notify();
                                            }
                                        })),
                                )
                                .when(conv_summary.count > 0, |row| {
                                    if self.confirm_clear_convs {
                                        row.child(
                                            h_flex()
                                                .gap_1p5()
                                                .child(
                                                    Button::new("confirm-clear-convs")
                                                        .danger()
                                                        .small()
                                                        .label("Confirm clear")
                                                        .on_click(cx.listener(|this, _, _, cx| {
                                                            this.confirm_clear_convs = false;
                                                            this.backend.app.conversations.clear();
                                                            this.refresh_local_storage_info(cx);
                                                            this.set_notice(
                                                                "Cleared saved model conversations.",
                                                                false,
                                                                cx,
                                                            );
                                                        })),
                                                )
                                                .child(
                                                    Button::new("cancel-clear-convs")
                                                        .ghost()
                                                        .small()
                                                        .label("Cancel")
                                                        .on_click(cx.listener(|this, _, _, cx| {
                                                            this.confirm_clear_convs = false;
                                                            cx.notify();
                                                        })),
                                                ),
                                        )
                                    } else {
                                        row.child(
                                            Button::new("clear-convs")
                                                .small()
                                                .label("Clear saved")
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.confirm_clear_convs = true;
                                                    cx.notify();
                                                })),
                                        )
                                    }
                                }),
                        )
                        .child(div().text_xs().text_color(p.muted).child(if conv_summary.count > 0 {
                            format!(
                                "{} saved ({} on disk, limit {}).",
                                conv_summary.count,
                                gib(conv_summary.bytes),
                                gib(conv_summary.limit)
                            )
                        } else {
                            "No saved model conversations on disk yet.".into()
                        })),
                )
                // Idle auto-unload card
                .child(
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
                                        .child("Auto-unload idle models"),
                                )
                                .child(
                                    h_flex().gap_1().children(
                                        [
                                            (None, "Never"),
                                            (Some(15u32), "15m"),
                                            (Some(30), "30m"),
                                            (Some(60), "1h"),
                                            (Some(120), "2h"),
                                        ]
                                        .into_iter()
                                        .enumerate()
                                        .map(|(ix, (mins, label))| {
                                            let selected = idle_unload == mins;
                                            let mut btn = Button::new(("idle-unload", ix))
                                                .small()
                                                .label(label);
                                            if selected {
                                                btn = btn.primary();
                                            }
                                            btn.on_click(cx.listener(move |this, _, _, cx| {
                                                if let Err(e) =
                                                    this.backend.app.set_idle_unload_minutes(mins)
                                                {
                                                    this.set_notice(format!("{e:#}"), true, cx);
                                                } else {
                                                    cx.notify();
                                                }
                                            }))
                                        }),
                                    ),
                                ),
                        )
                        .child(
                            div().text_xs().text_color(p.muted).child(match idle_unload {
                                Some(m) => format!(
                                    "Unloads any model with no active requests or running chats after {m} minutes to free memory (conversations are saved first when enabled above)."
                                ),
                                None => "Models stay loaded in memory until you unload them manually or load another model that needs room.".into(),
                            }),
                        ),
                )
            })
            .child(self.render_hf_token_card(cx))
    }

    fn render_hf_token_card(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let is_dark = cx.theme().mode == ThemeMode::Dark;
        let p = palette(is_dark);
        let hf_token_set = self.connect_info.hf_token_set;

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
                    .child(
                        div()
                            .text_sm()
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .child("Hugging Face token (optional, for gated models)"),
                    )
                    .child(
                        Tag::secondary()
                            .small()
                            .child(if hf_token_set { "Saved in Keychain" } else { "Not set" }),
                    ),
            )
            .child(
                h_flex()
                    .gap_2()
                    .child(div().flex_1().child(Input::new(&self.hf_token_input)))
                    .child(
                        Button::new("save-hf-token")
                            .primary()
                            .small()
                            .label("Save")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.save_hf_token(window, cx);
                            })),
                    )
                    .when(hf_token_set, |row| {
                        row.child(
                            Button::new("clear-hf-token")
                                .small()
                                .label("Clear")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    match secrets::set_hf_token(None) {
                                        Ok(()) => {
                                            this.connect_info.hf_token_set = false;
                                            this.set_notice("Removed Hugging Face token.", false, cx);
                                        }
                                        Err(e) => this.set_notice(format!("{e:#}"), true, cx),
                                    }
                                })),
                        )
                    }),
            )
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

    fn render_projects_tab(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let is_dark = cx.theme().mode == ThemeMode::Dark;
        let p = palette(is_dark);
        let projects = self.backend.app.settings.lock().unwrap().projects.clone();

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

    fn render_safety_tab(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let is_dark = cx.theme().mode == ThemeMode::Dark;
        let p = palette(is_dark);
        let mode = self.backend.app.mode();
        let events: Vec<_> = self
            .backend
            .app
            .events
            .lock()
            .unwrap()
            .iter()
            .cloned()
            .collect();
        let (judge_on, judge_fail_closed, include_image_paths) = {
            let s = self.backend.app.settings.lock().unwrap();
            (s.judge, s.judge_fail_closed, s.include_image_paths)
        };
        let judge_model = self.backend.app.catalog.judge.clone();
        let judge_installed = self.backend.app.judge_installed().is_some();
        let judge_fits = self.backend.app.judge_fits();
        let judge_downloading = self.downloads.contains_key(JUDGE_DOWNLOAD);
        let judge_status = self.backend.app.judge_status.lock().unwrap().clone();
        let judge_mem = judge_model
            .as_ref()
            .map_or(0, |j| j.judge_required());
        let (judge_status_label, judge_status_color) = match &judge_status {
            JudgeStatus::Idle => (
                if judge_on {
                    "Idle (starts when a chat model loads)".to_string()
                } else {
                    "Off".to_string()
                },
                p.muted,
            ),
            JudgeStatus::Loading => ("Loading d3-mini…".into(), p.accent),
            JudgeStatus::Running => ("Running".into(), p.good),
            JudgeStatus::Failed { error } => (format!("Failed: {error}"), p.bad),
        };

        v_flex()
            .gap_3()
            .child(
                div()
                    .text_lg()
                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                    .child("Safety"),
            )
            .child(div().text_sm().text_color(p.muted).child(
                "The guard checks every tool call the model makes before the agent runs it. High-risk calls are blocked immediately; suspicious (WARN) calls can optionally be reviewed by the local d3-mini decision judge.",
            ))
            .child(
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
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .child("Decision judge (d3-mini)"),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(judge_status_color)
                                    .child(judge_status_label),
                            ),
                    )
                    .child(div().text_xs().text_color(p.muted).child(if judge_fits {
                        format!(
                            "Uses about {} of memory beside your chat model when running.",
                            gib(judge_mem)
                        )
                    } else {
                        "This Mac does not have enough memory to run the judge beside a chat model."
                            .into()
                    }))
                    .when(judge_fits && !judge_installed, |card| {
                        let dl_size = judge_model
                            .as_ref()
                            .map_or(0, |m| m.quant.size);
                        card.child(
                            h_flex().gap_2().child(
                                Button::new("dl-judge")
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
                    .child(
                        Checkbox::new("judge-enabled")
                            .checked(judge_on)
                            .disabled(!judge_fits || !judge_installed)
                            .label("Check WARN calls with the decision judge")
                            .on_click(cx.listener(move |this, checked, _, cx| {
                                let enable = *checked;
                                let (tx, rx) = tokio::sync::oneshot::channel();
                                let app = this.backend.app.clone();
                                this.backend.tokio.spawn(async move {
                                    let res = app
                                        .set_judge(enable, judge_fail_closed)
                                        .await
                                        .map_err(|e| format!("{e:#}"));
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
                    .child(
                        Checkbox::new("judge-fail-closed")
                            .checked(judge_fail_closed)
                            .disabled(!judge_on)
                            .label("Block the call if the judge doesn't answer within 30 seconds")
                            .on_click(cx.listener(move |this, checked, _, cx| {
                                let fc = *checked;
                                let (tx, rx) = tokio::sync::oneshot::channel();
                                let app = this.backend.app.clone();
                                this.backend.tokio.spawn(async move {
                                    let res = app
                                        .set_judge(judge_on, fc)
                                        .await
                                        .map_err(|e| format!("{e:#}"));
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
                    ),
            )
            .when(mode == AppMode::Chat, |col| {
                col.child(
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
                                .child("Image attachments"),
                        )
                        .child(
                            Checkbox::new("include-image-paths")
                                .checked(include_image_paths)
                                .label("Share local file paths for dragged & dropped images")
                                .on_click(cx.listener(|this, checked, _, cx| {
                                    if let Err(e) =
                                        this.backend.app.set_include_image_paths(*checked)
                                    {
                                        this.set_notice(format!("{e:#}"), true, cx);
                                    } else {
                                        cx.notify();
                                    }
                                })),
                        )
                        .child(div().text_xs().text_color(p.muted).child(
                            "Includes the file path alongside dragged-and-dropped images so the agent can inspect metadata (EXIF, dimensions) or run local image tools inside the sandbox. Turn off to send only image pixels.",
                        )),
                )
            })
            .child({
                let total_count = events.len();
                let blocked_count = events
                    .iter()
                    .filter(|e| matches!(e.verdict, Verdict::Blocked | Verdict::Flagged))
                    .count();
                let warn_count = events
                    .iter()
                    .filter(|e| matches!(e.verdict, Verdict::Suspicious))
                    .count();
                let pass_count = events
                    .iter()
                    .filter(|e| matches!(e.verdict, Verdict::Passed))
                    .count();
                let query = self
                    .safety_search_input
                    .read(cx)
                    .value()
                    .trim()
                    .to_ascii_lowercase();
                let filtered: Vec<_> = events
                    .iter()
                    .filter(|ev| self.safety_verdict_filter.matches(ev.verdict))
                    .filter(|ev| {
                        query.is_empty()
                            || ev.tool.to_ascii_lowercase().contains(&query)
                            || ev.summary.to_ascii_lowercase().contains(&query)
                            || ev
                                .reason
                                .as_deref()
                                .is_some_and(|r| r.to_ascii_lowercase().contains(&query))
                            || ev
                                .project
                                .as_deref()
                                .is_some_and(|pr| pr.to_ascii_lowercase().contains(&query))
                            || ev.model.to_ascii_lowercase().contains(&query)
                    })
                    .cloned()
                    .collect();
                let filter_pill = |id: &'static str,
                                   label: String,
                                   target: SafetyFilter,
                                   active: bool,
                                   cx: &mut Context<Self>| {
                    Button::new(id)
                        .xsmall()
                        .when(active, |b| b.primary())
                        .when(!active, |b| b.ghost())
                        .label(label)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.safety_verdict_filter = target;
                            cx.notify();
                        }))
                };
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
                                    .child(format!("Recent tool calls ({total_count})")),
                            )
                            .child(
                                h_flex()
                                    .gap_1p5()
                                    .items_center()
                                    .when(total_count > 0, |row| {
                                        row.child(
                                            Button::new("clear-guard-feed")
                                                .ghost()
                                                .xsmall()
                                                .label("Clear feed")
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.expanded_guard_call = None;
                                                    this.backend.app.clear_events();
                                                    cx.notify();
                                                })),
                                        )
                                    })
                                    .child(
                                        Button::new("open-logs-folder")
                                            .ghost()
                                            .xsmall()
                                            .icon(IconName::FolderOpen)
                                            .label("Logs")
                                            .on_click(|_, _, cx| {
                                                open_logs_folder(cx);
                                            }),
                                    ),
                            ),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .flex_wrap()
                            .child(
                                h_flex()
                                    .gap_1()
                                    .child(filter_pill(
                                        "safety-filter-all",
                                        format!("All ({total_count})"),
                                        SafetyFilter::All,
                                        self.safety_verdict_filter == SafetyFilter::All,
                                        cx,
                                    ))
                                    .child(filter_pill(
                                        "safety-filter-blocked",
                                        format!("Blocked ({blocked_count})"),
                                        SafetyFilter::Blocked,
                                        self.safety_verdict_filter == SafetyFilter::Blocked,
                                        cx,
                                    ))
                                    .child(filter_pill(
                                        "safety-filter-warn",
                                        format!("Warn ({warn_count})"),
                                        SafetyFilter::Warn,
                                        self.safety_verdict_filter == SafetyFilter::Warn,
                                        cx,
                                    ))
                                    .child(filter_pill(
                                        "safety-filter-pass",
                                        format!("Pass ({pass_count})"),
                                        SafetyFilter::Passed,
                                        self.safety_verdict_filter == SafetyFilter::Passed,
                                        cx,
                                    )),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(180.0))
                                    .child(Input::new(&self.safety_search_input).small()),
                            ),
                    )
                    .when(filtered.is_empty(), |box_| {
                        box_.child(
                            div()
                                .text_sm()
                                .text_color(p.muted)
                                .child(if total_count == 0 {
                                    match mode {
                                        AppMode::Chat => {
                                            "No tool calls recorded yet. Calls made by the chat agent appear here live."
                                        }
                                        AppMode::Server => {
                                            "No tool calls recorded yet. Calls made by external harnesses through the local API appear here live."
                                        }
                                    }
                                } else {
                                    "No tool calls match the current filter."
                                }),
                        )
                    })
                    .children(filtered.iter().take(100).enumerate().map(|(i, ev)| {
                        let (label, color) = match ev.verdict {
                            Verdict::Passed => ("PASS", p.good),
                            Verdict::Suspicious => ("WARN", p.warn),
                            Verdict::Flagged => ("FLAG", p.warn),
                            Verdict::Blocked => ("BLOCK", p.bad),
                        };
                        let key = (ev.journal_id, ev.time.to_bits());
                        let is_open = self.expanded_guard_call == Some(key);
                        let ts = format_event_time(ev.time);
                        let judge_note = ev.judge.as_ref().map(|j| format!("Judge: {j}"));
                        v_flex()
                            .id(("call-row", i))
                            .cursor_pointer()
                            .py_2()
                            .px_1()
                            .gap_1()
                            .rounded(px(6.0))
                            .border_b_1()
                            .border_color(p.line)
                            .hover(|s| s.bg(p.chip.opacity(0.45)))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if this.expanded_guard_call == Some(key) {
                                    this.expanded_guard_call = None;
                                } else {
                                    this.expanded_guard_call = Some(key);
                                }
                                cx.notify();
                            }))
                            .child(
                                h_flex()
                                    .gap_2p5()
                                    .items_start()
                                    .child(
                                        div()
                                            .w(px(48.0))
                                            .flex_shrink_0()
                                            .text_xs()
                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                            .text_color(color)
                                            .child(label),
                                    )
                                    .child(
                                        v_flex()
                                            .flex_1()
                                            .min_w_0()
                                            .gap_0p5()
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .child(format!("{}: {}", ev.tool, ev.summary)),
                                            )
                                            .when_some(ev.reason.clone(), |col, reason| {
                                                col.child(
                                                    div()
                                                        .text_xs()
                                                        .text_color(p.muted)
                                                        .child(reason),
                                                )
                                            }),
                                    )
                                    .child(
                                        h_flex()
                                            .flex_shrink_0()
                                            .gap_1p5()
                                            .items_center()
                                            .when_some(ev.project.clone(), |r, proj| {
                                                r.child(
                                                    div()
                                                        .px_1p5()
                                                        .py(px(1.0))
                                                        .rounded(px(4.0))
                                                        .bg(p.chip)
                                                        .text_size(px(10.0))
                                                        .text_color(p.muted)
                                                        .child(proj),
                                                )
                                            })
                                            .child(
                                                div()
                                                    .text_size(px(10.0))
                                                    .font_family("Menlo")
                                                    .text_color(p.muted)
                                                    .child(ts),
                                            ),
                                    ),
                            )
                            .when(is_open, |card| {
                                card.child(
                                    v_flex()
                                        .ml(px(56.0))
                                        .mt_1()
                                        .p_2()
                                        .gap_1()
                                        .rounded(px(6.0))
                                        .bg(p.panel)
                                        .border_1()
                                        .border_color(p.line)
                                        .text_xs()
                                        .text_color(p.muted)
                                        .when(!ev.model.is_empty(), |c| {
                                            c.child(format!("Model: {}", ev.model))
                                        })
                                        .when(!ev.signals.is_empty(), |c| {
                                            c.child(format!("Signals: {}", ev.signals.join(", ")))
                                        })
                                        .when_some(judge_note, |c, note| c.child(note))
                                        .when_some(ev.journal_id, |c, jid| {
                                            c.child(format!(
                                                "Journal entry #{jid} (guard/calls.jsonl)"
                                            ))
                                        }),
                                )
                            })
                    }))
                    .when(filtered.len() > 100, |col| {
                        col.child(
                            div()
                                .pt_2()
                                .text_xs()
                                .text_color(p.muted)
                                .child(format!(
                                    "Showing the 100 most recent of {} matching tool calls.",
                                    filtered.len()
                                )),
                        )
                    })
                    .child(
                        div()
                            .pt_3()
                            .text_xs()
                            .text_color(p.muted)
                            .child(format!(
                                "Agent Superviser v{}",
                                env!("CARGO_PKG_VERSION")
                            )),
                    )
            })
    }

    fn render_connect_tab(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let is_dark = cx.theme().mode == ThemeMode::Dark;
        let p = palette(is_dark);
        let projects = self.backend.app.settings.lock().unwrap().projects.clone();
        let selected_project = self
            .connect_project
            .as_deref()
            .and_then(|id| projects.iter().find(|proj| proj.id == id))
            .cloned();
        let selected_pid = selected_project.as_ref().map(|proj| proj.id.as_str());

        let raw_base_url = self.backend.app.connect_base_url(selected_pid);
        let guard_ready = raw_base_url.is_some();
        let base_url = raw_base_url.unwrap_or_else(|| "(guard not running)".into());
        let api_key = self.connect_info.api_key.clone();
        let api_key_ready = !api_key.is_empty() && !api_key.starts_with('(');
        let display_key = if self.reveal_key {
            api_key.clone()
        } else {
            "•".repeat(api_key.len().clamp(12, 32))
        };
        let llama_ver = self.connect_info.llama_ver.clone();
        let guides = self.backend.app.connect_guides_for(selected_pid);
        let has_running_model = self.backend.app.latest_model().is_some();
        let connect_models = self.backend.app.connect_models();
        let connect_model_count = connect_models.len();
        let has_connect_model = connect_model_count > 0;
        let model_alias = connect_models
            .into_iter()
            .next()
            .map(|(m, _)| m.alias)
            .unwrap_or_else(|| "(install a model first)".into());
        let has_model = has_running_model;

        let base_url_copy = base_url.clone();
        let api_key_copy = api_key.clone();
        let model_alias_copy = model_alias.clone();

        let scope_summary = match &selected_project {
            Some(proj) => {
                let mut parts = Vec::new();
                if !proj.tools_off.is_empty() {
                    parts.push(format!("tools off: {}", proj.tools_off.join(", ")));
                }
                if !proj.blocked_programs.is_empty() {
                    parts.push(format!("blocked: {}", proj.blocked_programs.join(", ")));
                }
                if !proj.allowed_hosts.is_empty() {
                    parts.push(format!("allowed hosts: {}", proj.allowed_hosts.join(", ")));
                }
                if parts.is_empty() {
                    format!(
                        "Requests to /projects/{}/v1 are tagged with “{}” in the guard log and inherit any rules you add to it.",
                        proj.id, proj.name
                    )
                } else {
                    format!("Enforces “{}” rules: {}.", proj.name, parts.join(" · "))
                }
            }
            None => "Global endpoint: runs the guard scanner and self-protection without project-specific tool or program blocks.".into(),
        };

        let is_installed = |id: &str| -> bool {
            let target = match id {
                "pi" => Some(sandbox::ExternalHarness::Pi),
                "opencode" => Some(sandbox::ExternalHarness::OpenCode),
                "codex" => Some(sandbox::ExternalHarness::Codex),
                "claude-code" => Some(sandbox::ExternalHarness::ClaudeCode),
                _ => None,
            };
            target.is_some_and(|h| {
                self.connect_info
                    .harnesses
                    .iter()
                    .any(|&(eh, inst)| eh == h && inst)
            })
        };

        let launch_section = selected_project.as_ref().map(|proj| {
            let pid = proj.id.clone();
            let proj_name = proj.name.clone();
            let is_vm = proj.isolation == Isolation::LinuxVm;
            let iso_label = if is_vm { "Linux VM" } else { "macOS sandbox" };
            let harness_buttons: Vec<_> = self
                .connect_info
                .harnesses
                .iter()
                .enumerate()
                .map(|(ix, &(harness, installed))| {
                    let pid = pid.clone();
                    let supported = !is_vm
                        || matches!(
                            harness,
                            sandbox::ExternalHarness::Shell | sandbox::ExternalHarness::OpenCode
                        );
                    let needs_model = harness.requires_model() && !has_model;
                    let enabled = installed && supported && !needs_model;
                    let label = if !installed {
                        format!("{} (not found)", harness.short_label())
                    } else {
                        harness.label().to_string()
                    };
                    let mut btn = Button::new(("launch-harness", ix))
                        .xsmall()
                        .label(label)
                        .disabled(!enabled);
                    if harness == sandbox::ExternalHarness::Shell && enabled {
                        btn = btn.primary();
                    }
                    btn.on_click(cx.listener(move |this, _, _, cx| {
                        this.launch_project_harness(pid.clone(), harness, cx);
                    }))
                })
                .collect();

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
                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                .text_color(p.text)
                                .child(format!("Launch in “{proj_name}” sandbox (isolated config)")),
                        )
                        .child(Tag::secondary().small().child(iso_label)),
                )
                .child(h_flex().flex_wrap().gap_1p5().children(harness_buttons))
                .when(!has_model, |col| {
                    col.child(
                        div().text_xs().text_color(p.muted).child(
                            "Load a model to launch Pi, Codex, Claude Code, or OpenCode. Sandboxed Shell can open anytime.",
                        ),
                    )
                })
        });

        let setting_up = self.setting_up_harness;
        let guide_rows: Vec<_> = guides
            .into_iter()
            .enumerate()
            .map(|(ix, g)| {
                let id = g.id;
                let expanded = self.expanded_guide == Some(id);
                let snippet_copy_row = g.snippet.clone();
                let snippet_copy_drawer = g.snippet.clone();
                let copied = self.copied_field == Some(id);
                let auto = g.auto_setup;
                let configured = auto.is_some_and(|h| self.connect_info.configured_harnesses.contains(&h));
                let installed = is_installed(id);
                let is_busy = auto.is_some() && setting_up == auto;

                v_flex()
                    .when(ix > 0, |row| row.border_t_1().border_color(p.line))
                    .child(
                        h_flex()
                            .px_3()
                            .py_2()
                            .gap_2()
                            .items_center()
                            .justify_between()
                            .child(
                                h_flex()
                                    .id(("guide-toggle", ix))
                                    .flex_1()
                                    .min_w_0()
                                    .cursor_pointer()
                                    .gap_2()
                                    .items_center()
                                    .rounded(px(6.0))
                                    .py(px(2.0))
                                    .hover(|d| d.bg(p.chip.opacity(0.6)))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.expanded_guide = if this.expanded_guide == Some(id) {
                                            None
                                        } else {
                                            Some(id)
                                        };
                                        cx.notify();
                                    }))
                                    .child(
                                        Icon::new(if expanded {
                                            IconName::ChevronDown
                                        } else {
                                            IconName::ChevronRight
                                        })
                                        .size(px(13.0))
                                        .flex_shrink_0()
                                        .text_color(p.muted),
                                    )
                                    .child(
                                        v_flex()
                                            .flex_1()
                                            .min_w_0()
                                            .gap(px(1.0))
                                            .child(
                                                h_flex()
                                                    .gap_1p5()
                                                    .items_center()
                                                    .child(
                                                        div()
                                                            .text_sm()
                                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                            .text_color(p.text)
                                                            .child(g.name),
                                                    )
                                                    .when(configured, |r| {
                                                        r.child(
                                                            div()
                                                                .px_1p5()
                                                                .py(px(0.5))
                                                                .rounded(px(4.0))
                                                                .bg(p.good.opacity(0.16))
                                                                .text_size(px(10.0))
                                                                .font_weight(gpui_kit::FontWeight::MEDIUM)
                                                                .text_color(p.good)
                                                                .child("Configured"),
                                                        )
                                                    })
                                                    .when(!configured && installed, |r| {
                                                        r.child(
                                                            div()
                                                                .px_1p5()
                                                                .py(px(0.5))
                                                                .rounded(px(4.0))
                                                                .bg(p.chip)
                                                                .text_size(px(10.0))
                                                                .text_color(p.muted)
                                                                .child("Installed"),
                                                        )
                                                    }),
                                            )
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(p.muted)
                                                    .truncate()
                                                    .child(g.subtitle),
                                            ),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .flex_shrink_0()
                                    .gap_1p5()
                                    .items_center()
                                    .map(|actions| match auto {
                                        Some(harness) => {
                                            let label = if is_busy {
                                                "Setting up…"
                                            } else if configured {
                                                "Update config"
                                            } else {
                                                "Auto set up"
                                            };
                                            let tip = if !has_connect_model {
                                                "Download or install a compatible model first so Agent Superviser knows which model to configure"
                                            } else if configured {
                                                "Update this harness's config file with your installed models and guarded endpoint (.bak backup saved first)"
                                            } else {
                                                "Automatically configure this harness for the local guarded API (.bak backup saved first)"
                                            };
                                            let mut btn = Button::new(gpui_kit::SharedString::from(format!(
                                                "auto-setup-{id}"
                                            )))
                                            .small()
                                            .label(label)
                                            .tooltip(tip)
                                            .disabled(!has_connect_model || setting_up.is_some());
                                            if !configured && has_connect_model && setting_up.is_none() {
                                                btn = btn.primary();
                                            }
                                            actions.child(btn.on_click(cx.listener(
                                                move |this, _, _, cx| {
                                                    this.auto_setup_harness(harness, cx);
                                                },
                                            )))
                                        }
                                        None => actions.child(
                                            Button::new(gpui_kit::SharedString::from(format!(
                                                "copy-env-{id}"
                                            )))
                                            .small()
                                            .label(if copied { "Copied" } else { "Copy env" })
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.copy_text(id, snippet_copy_row.clone(), cx);
                                            })),
                                        ),
                                    })
                                    .child(
                                        Button::new(gpui_kit::SharedString::from(format!(
                                            "toggle-guide-{id}"
                                        )))
                                        .ghost()
                                        .small()
                                        .label(if expanded { "Hide" } else { "Instructions" })
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.expanded_guide = if this.expanded_guide == Some(id) {
                                                None
                                            } else {
                                                Some(id)
                                            };
                                            cx.notify();
                                        })),
                                    ),
                            ),
                    )
                    .when(expanded, |row| {
                        row.child(
                            v_flex()
                                .px_3()
                                .py_2p5()
                                .gap_2()
                                .bg(p.bg.opacity(0.65))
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
                                                .child(format!("File: {}", g.file_path)),
                                        )
                                        .child(
                                            Button::new(gpui_kit::SharedString::from(format!(
                                                "copy-guide-{id}"
                                            )))
                                            .xsmall()
                                            .label(if copied { "Copied" } else { "Copy config" })
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.copy_text(id, snippet_copy_drawer.clone(), cx);
                                            })),
                                        ),
                                )
                                .child(
                                    div()
                                        .p_2()
                                        .rounded(px(6.0))
                                        .bg(p.bg)
                                        .border_1()
                                        .border_color(p.line)
                                        .text_xs()
                                        .font_family("Menlo")
                                        .child(g.snippet),
                                )
                                .child(div().text_xs().text_color(p.muted).child(g.notes)),
                        )
                    })
            })
            .collect();

        v_flex()
            .gap_3()
            .child(
                v_flex()
                    .gap_1()
                    .child(
                        h_flex()
                            .flex_wrap()
                            .items_baseline()
                            .gap(px(4.0))
                            .child(
                                div()
                                    .text_lg()
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .child("Connect an external"),
                            )
                            .child(crate::learn::concept_popover(
                                "connect-title-harness",
                                "harness",
                                &crate::learn::HARNESS_CONCEPT,
                                px(18.0),
                                gpui_kit::FontWeight::SEMIBOLD,
                                p,
                            ))
                            .child(
                                div()
                                    .text_lg()
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .child("or Chat UI"),
                            ),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(p.muted)
                            .child("Auto-configure a supported tool in one click, or expand any row for manual setup instructions."),
                    ),
            )
            // Compact Guard scope + sandboxed launcher card (only shown when projects exist)
            .when(!projects.is_empty(), |col| {
                col.child(
                    v_flex()
                        .p_3()
                        .gap_2()
                        .rounded(px(10.0))
                        .bg(p.panel)
                        .border_1()
                        .border_color(p.line)
                        .child(
                            h_flex()
                                .flex_wrap()
                                .items_center()
                                .gap_2()
                                .child(
                                    div()
                                        .text_xs()
                                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                        .child("Guard scope"),
                                )
                                .child(
                                    h_flex()
                                        .flex_wrap()
                                        .gap_1()
                                        .child({
                                            let mut btn = Button::new("connect-scope-global")
                                                .xsmall()
                                                .label("Global (/v1)");
                                            if selected_project.is_none() {
                                                btn = btn.primary();
                                            }
                                            btn.on_click(cx.listener(|this, _, _, cx| {
                                                this.connect_project = None;
                                                cx.notify();
                                            }))
                                        })
                                        .children(projects.iter().enumerate().map(|(ix, proj)| {
                                            let pid = proj.id.clone();
                                            let is_selected =
                                                selected_pid == Some(proj.id.as_str());
                                            let mut btn = Button::new(("connect-scope-proj", ix))
                                                .xsmall()
                                                .label(proj.name.clone());
                                            if is_selected {
                                                btn = btn.primary();
                                            }
                                            btn.on_click(cx.listener(move |this, _, _, cx| {
                                                this.connect_project = Some(pid.clone());
                                                cx.notify();
                                            }))
                                        })),
                                ),
                        )
                        .child(div().text_xs().text_color(p.muted).child(scope_summary))
                        .when_some(launch_section, |card, section| card.child(section)),
                )
            })
            // Compact minimal list of harnesses with one-click Auto set up & expandable instructions
            .child(
                v_flex()
                    .rounded(px(10.0))
                    .bg(p.panel)
                    .border_1()
                    .border_color(p.line)
                    .overflow_hidden()
                    .child(
                        h_flex()
                            .px_3()
                            .py_2()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .border_b_1()
                            .border_color(p.line)
                            .child(
                                h_flex()
                                    .items_baseline()
                                    .gap(px(4.0))
                                    .child(
                                        div()
                                            .text_sm()
                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                            .child("Choose a"),
                                    )
                                    .child(crate::learn::concept_popover(
                                        "connect-pick-harness",
                                        "harness",
                                        &crate::learn::HARNESS_CONCEPT,
                                        px(14.0),
                                        gpui_kit::FontWeight::SEMIBOLD,
                                        p,
                                    )),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(p.muted)
                                    .child(if has_connect_model {
                                        format!(
                                            "{connect_model_count} available model{} · loads on demand",
                                            if connect_model_count == 1 { "" } else { "s" }
                                        )
                                    } else {
                                        "Install a model to enable Auto set up".into()
                                    }),
                            ),
                    )
                    .children(guide_rows),
            )
            // Compact OpenAI/Anthropic-compatible endpoint card
            .child(
                v_flex()
                    .p_3()
                    .gap_2()
                    .rounded(px(10.0))
                    .bg(p.panel)
                    .border_1()
                    .border_color(p.line)
                    .child(
                        h_flex()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .child("Local guarded API"),
                            )
                            .child(div().text_xs().text_color(p.muted).child(llama_ver)),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(div().w(px(72.0)).text_xs().text_color(p.muted).child("Base URL"))
                            .child(
                                div()
                                    .flex_1()
                                    .px_2()
                                    .py_1()
                                    .rounded(px(6.0))
                                    .bg(p.bg)
                                    .border_1()
                                    .border_color(p.line)
                                    .text_xs()
                                    .child(base_url),
                            )
                            .child(
                                Button::new("copy-url")
                                    .small()
                                    .disabled(!guard_ready)
                                    .label(if self.copied_field == Some("url") {
                                        "Copied"
                                    } else {
                                        "Copy"
                                    })
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.copy_text("url", base_url_copy.clone(), cx);
                                    })),
                            ),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(div().w(px(72.0)).text_xs().text_color(p.muted).child("Model"))
                            .child(
                                div()
                                    .flex_1()
                                    .px_2()
                                    .py_1()
                                    .rounded(px(6.0))
                                    .bg(p.bg)
                                    .border_1()
                                    .border_color(p.line)
                                    .text_xs()
                                    .child(model_alias),
                            )
                            .child(
                                Button::new("copy-model")
                                    .small()
                                    .disabled(!has_connect_model)
                                    .label(if self.copied_field == Some("model") {
                                        "Copied"
                                    } else {
                                        "Copy"
                                    })
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.copy_text("model", model_alias_copy.clone(), cx);
                                    })),
                            ),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(div().w(px(72.0)).text_xs().text_color(p.muted).child("API key"))
                            .child(
                                div()
                                    .flex_1()
                                    .px_2()
                                    .py_1()
                                    .rounded(px(6.0))
                                    .bg(p.bg)
                                    .border_1()
                                    .border_color(p.line)
                                    .text_xs()
                                    .child(display_key),
                            )
                            .child(
                                Button::new("toggle-key")
                                    .small()
                                    .disabled(!api_key_ready)
                                    .label(if self.reveal_key { "Hide" } else { "Show" })
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.reveal_key = !this.reveal_key;
                                        cx.notify();
                                    })),
                            )
                            .child(
                                Button::new("copy-key")
                                    .small()
                                    .disabled(!api_key_ready)
                                    .label(if self.copied_field == Some("key") {
                                        "Copied"
                                    } else {
                                        "Copy"
                                    })
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.copy_text("key", api_key_copy.clone(), cx);
                                    })),
                            )
                            .child(if self.confirm_regen_key {
                                h_flex()
                                    .gap_1()
                                    .child(
                                        Button::new("confirm-regen-key")
                                            .danger()
                                            .small()
                                            .label("Confirm")
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.confirm_regen_key = false;
                                                match this.backend.app.regenerate_api_key() {
                                                    Ok(new_key) => {
                                                        this.connect_info.api_key = new_key;
                                                        this.set_notice(
                                                            "Generated a new local API key. OpenCode updates automatically; re-run Auto-setup for Pi, Codex CLI, or Claude Code if configured.",
                                                            false,
                                                            cx,
                                                        );
                                                    }
                                                    Err(e) => {
                                                        this.set_notice(format!("{e:#}"), true, cx);
                                                    }
                                                }
                                            })),
                                    )
                                    .child(
                                        Button::new("cancel-regen-key")
                                            .ghost()
                                            .small()
                                            .label("Cancel")
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.confirm_regen_key = false;
                                                cx.notify();
                                            })),
                                    )
                                    .into_any_element()
                            } else {
                                Button::new("regen-key")
                                    .small()
                                    .label("Regenerate")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.confirm_regen_key = true;
                                        cx.notify();
                                    }))
                                    .into_any_element()
                            }),
                    ),
            )
    }
}

impl Render for SettingsWindow {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let is_dark = cx.theme().mode == ThemeMode::Dark;
        let p = palette(is_dark);
        let mode = self.backend.app.mode();
        let tabs = SettingsTab::for_mode(mode);
        let active_tab = self.active_tab.coerce_for_mode(mode);
        let selected_ix = tabs.iter().position(|&t| t == active_tab).unwrap_or(0);

        let mut tab_bar = TabBar::new("settings-tabs")
            .underline()
            .selected_index(selected_ix)
            .on_click(cx.listener(|this, ix, _, cx| {
                this.select_tab_index(*ix, cx);
            }));
        for tab in tabs {
            tab_bar = tab_bar.child(Tab::new().label(tab.label()));
        }

        v_flex()
            .size_full()
            .bg(p.bg)
            .text_color(p.text)
            .track_focus(&self.focus_handle)
            .key_context("SettingsWindow")
            .on_action(cx.listener(|this, _: &SelectTab1, _, cx| {
                this.select_tab_index(0, cx);
            }))
            .on_action(cx.listener(|this, _: &SelectTab2, _, cx| {
                this.select_tab_index(1, cx);
            }))
            .on_action(cx.listener(|this, _: &SelectTab3, _, cx| {
                this.select_tab_index(2, cx);
            }))
            .on_action(cx.listener(|this, _: &SelectTab4, _, cx| {
                this.select_tab_index(3, cx);
            }))
            .on_action(cx.listener(|this, _: &PrevTab, _, cx| {
                this.cycle_tab(-1, cx);
            }))
            .on_action(cx.listener(|this, _: &NextTab, _, cx| {
                this.cycle_tab(1, cx);
            }))
            .on_action(cx.listener(|this, _: &FocusSearch, window, cx| {
                this.active_tab = SettingsTab::Models;
                this.model_filter = 0;
                this.show_all_models = true;
                this.search_input.update(cx, |s, cx| s.focus(window, cx));
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &ToggleShortcutsHelp, _, cx| {
                this.show_shortcuts_help = !this.show_shortcuts_help;
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &Dismiss, window, cx| {
                this.handle_dismiss(window, cx);
            }))
            .capture_key_down(cx.listener(|this, ev: &KeyDownEvent, window, cx| {
                this.handle_capture_key_down(ev, window, cx);
            }))
            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, window, cx| {
                this.handle_key_down(ev, window, cx);
            }))
            // Mode-scoped navigation tabs
            .child(
                h_flex()
                    .flex_shrink_0()
                    .px_4()
                    .pt_2()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .bg(p.panel)
                    .border_b_1()
                    .border_color(p.line)
                    .child(tab_bar)
                    .child(
                        h_flex()
                            .flex_shrink_0()
                            .gap_2()
                            .pb_1()
                            .items_center()
                            .child(
                                Button::new("nav-setup")
                                    .ghost()
                                    .small()
                                    .label("Setup guide")
                                    .on_click(|_, _, cx| open_setup(cx)),
                            )
                            .when(mode == AppMode::Chat, |row| {
                                row.child(
                                    Button::new("close-settings-overlay")
                                        .small()
                                        .label("Done")
                                        .tooltip("Close settings (Esc)")
                                        .on_click(|_, _, cx| close_settings_overlay(cx)),
                                )
                            }),
                    ),
            )
            .when_some(self.render_download_bar(cx), |col, bar| col.child(bar))
            .when_some(self.render_loading_bar(cx), |col, bar| col.child(bar))
            .when_some(self.notice.clone(), |col, (msg, is_error)| {
                let color = if is_error { p.bad } else { p.good };
                col.child(
                    h_flex()
                        .flex_shrink_0()
                        .px_5()
                        .py_2()
                        .gap_2()
                        .items_center()
                        .justify_between()
                        .bg(color.opacity(0.14))
                        .border_b_1()
                        .border_color(p.line)
                        .text_color(color)
                        .text_xs()
                        .child(div().flex_1().child(msg))
                        .child(
                            Button::new("dismiss-notice")
                                .ghost()
                                .small()
                                .label("Dismiss")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.notice = None;
                                    cx.notify();
                                })),
                        ),
                )
            })
            .when(self.show_shortcuts_help, |col| {
                let shortcuts_text = match mode {
                    AppMode::Chat => {
                        "Shortcuts: ⌘1–3 switch tabs · ⌃Tab / ⌘⇧[ ] cycle tabs · ⌘F search models · ⌘S / ⌘↵ save project · Esc dismiss · Tab / ⇧Tab move focus"
                    }
                    AppMode::Server => {
                        "Shortcuts: ⌘1–3 switch tabs · ⌃Tab / ⌘⇧[ ] cycle tabs · ⌘F search models · Esc dismiss · Tab / ⇧Tab move focus"
                    }
                };
                col.child(
                    h_flex()
                        .flex_shrink_0()
                        .px_5()
                        .py_2()
                        .gap_3()
                        .flex_wrap()
                        .items_center()
                        .justify_between()
                        .bg(p.panel)
                        .border_b_1()
                        .border_color(p.accent)
                        .text_xs()
                        .child(div().text_color(p.muted).child(shortcuts_text))
                        .child(
                            Button::new("close-settings-shortcuts")
                                .ghost()
                                .xsmall()
                                .label("Close")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.show_shortcuts_help = false;
                                    cx.notify();
                                })),
                        ),
                )
            })
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .child(
                        div()
                            .id("settings-scroll")
                            .track_scroll(&self.scroll_handle)
                            .size_full()
                            .overflow_y_scrollbar()
                            .child(v_flex().w_full().p_5().child(match active_tab {
                                SettingsTab::Models => self.render_models_tab(cx).into_any_element(),
                                SettingsTab::Projects => {
                                    self.render_projects_tab(cx).into_any_element()
                                }
                                SettingsTab::Safety => self.render_safety_tab(cx).into_any_element(),
                                SettingsTab::Connect => {
                                    self.render_connect_tab(cx).into_any_element()
                                }
                            })),
                    ),
            )
    }
}

fn split_tokens(input: &str) -> Vec<String> {
    input
        .split([',', '\n', ' '])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_tabs_match_active_mode() {
        assert_eq!(
            SettingsTab::for_mode(AppMode::Chat),
            &[SettingsTab::Models, SettingsTab::Projects, SettingsTab::Safety]
        );
        assert_eq!(
            SettingsTab::for_mode(AppMode::Server),
            &[SettingsTab::Models, SettingsTab::Connect, SettingsTab::Safety]
        );
    }

    #[test]
    fn settings_tab_coercion_across_modes() {
        assert_eq!(
            SettingsTab::Connect.coerce_for_mode(AppMode::Chat),
            SettingsTab::Models
        );
        assert_eq!(
            SettingsTab::Projects.coerce_for_mode(AppMode::Server),
            SettingsTab::Connect
        );
        assert_eq!(
            SettingsTab::Safety.coerce_for_mode(AppMode::Chat),
            SettingsTab::Safety
        );
        assert_eq!(
            SettingsTab::Safety.coerce_for_mode(AppMode::Server),
            SettingsTab::Safety
        );
    }
}
