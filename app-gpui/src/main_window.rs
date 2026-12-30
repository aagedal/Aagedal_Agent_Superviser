//! Unified single main window combining the native macOS toolbar, integrated Chat view,
//! full-window Server view (`Status` | `Connect`), full-window unified Settings view
//! (`Models` | `Projects` | `Knowledge` | `Safety`), and Learn view.

use std::sync::Arc;

use gpui_kit::assets::IconName;
use gpui_kit::component::TitleBar;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::popover::Popover;
use gpui_kit::component::scroll::ScrollableElement;
use gpui_kit::component::theme::{ActiveTheme, ThemeMode};
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{Icon, Selectable, Sizable, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    Anchor, AppContext, ClipboardItem, Context, Div, Entity, Hsla, InteractiveElement, IntoElement,
    ParentElement, Render, SharedString, Stateful, StatefulInteractiveElement, Styled, Window, div,
    hsla, px,
};
use superviser_backend::{AppEvent, AppMode, EventMask, LoadState, ReasoningLevel};

use crate::automations_view::AutomationsView;
use crate::backend::Backend;
use crate::chat::ChatWindow;
use crate::learn_view::LearnView;
use crate::settings::{SettingsSurface, SettingsTab, SettingsWindow};
use crate::theme::palette;
use crate::windows::{
    main_window_title, open_automations, open_learn, open_settings, switch_mode,
};

pub const UNIFIED_TOOLBAR_HEIGHT: f32 = 44.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NavView {
    Chat,
    Server,
    Settings,
    Automations,
    Learn,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SecondaryNav {
    Settings,
    Automations,
    Learn,
}

/// Adaptive label density for the 5-mode segmented switcher (`Chat`, `Server`, `Automations`,
/// `Settings`, `Learn`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModeSwitcherStyle {
    /// Icon + label on the currently selected mode only; icon-only with tooltips on the other 4.
    ActiveLabelOnly,
    /// Narrow fallback: icon-only with tooltips on all 5 modes so nothing ever clips.
    IconsOnly,
}

/// Chooses the label density for the 5-mode sidebar switcher (`Chat` / `Server` / `Automations` /
/// `Settings` / `Learn`) given the horizontal pixels available inside the sidebar titlebar.
pub fn mode_switcher_style(available_width: f32, active: NavView) -> ModeSwitcherStyle {
    let active_only_min = match active {
        NavView::Automations => 214.0,
        NavView::Settings => 190.0,
        NavView::Server => 178.0,
        NavView::Learn => 174.0,
        NavView::Chat => 168.0,
    };
    if available_width >= active_only_min {
        ModeSwitcherStyle::ActiveLabelOnly
    } else {
        ModeSwitcherStyle::IconsOnly
    }
}

fn mode_switcher_segment(
    id: &'static str,
    icon: IconName,
    label: Option<&'static str>,
    is_active: bool,
    tip: &'static str,
    target: NavView,
    p: crate::theme::Palette,
) -> impl IntoElement {
    h_flex()
        .id(id)
        .h(px(24.0))
        .px(if label.is_some() { px(7.0) } else { px(5.5) })
        .gap(px(4.0))
        .items_center()
        .justify_center()
        .rounded(crate::design::radius::SM)
        .cursor_pointer()
        .bg(if is_active {
            p.accent
        } else {
            hsla(0.0, 0.0, 0.0, 0.0)
        })
        .text_color(if is_active { p.accent_text } else { p.muted })
        .when(!is_active, |el| {
            el.hover(move |d| d.bg(p.hover).text_color(p.text))
        })
        .tooltip(move |w, cx| Tooltip::new(tip).build(w, cx))
        .on_mouse_down(gpui_kit::MouseButton::Left, |_, window, _| {
            window.prevent_default();
        })
        .on_click(move |_, _, cx| {
            cx.stop_propagation();
            match target {
                NavView::Chat => switch_mode(AppMode::Chat, false, cx),
                NavView::Server => switch_mode(AppMode::Server, false, cx),
                NavView::Settings => open_settings(None, cx),
                NavView::Automations => open_automations(cx),
                NavView::Learn => open_learn(cx),
            }
        })
        .child(
            Icon::new(icon)
                .size(px(12.5))
                .flex_shrink_0()
                .text_color(if is_active { p.accent_text } else { p.muted }),
        )
        .when_some(label, |el, lbl| {
            el.child(
                div()
                    .text_size(px(12.0))
                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                    .child(lbl),
            )
        })
}

fn render_mode_switcher_with_style(
    active: NavView,
    style: ModeSwitcherStyle,
    p: crate::theme::Palette,
) -> impl IntoElement {
    let label_for = |target: NavView, text: &'static str| -> Option<&'static str> {
        match style {
            ModeSwitcherStyle::ActiveLabelOnly => (active == target).then_some(text),
            ModeSwitcherStyle::IconsOnly => None,
        }
    };

    h_flex()
        .flex_shrink_0()
        .p(px(2.0))
        .gap(px(1.5))
        .items_center()
        .rounded(crate::design::radius::MD)
        .bg(p.chip)
        .border_1()
        .border_color(p.line.opacity(0.75))
        .child(mode_switcher_segment(
            "toolbar-mode-chat",
            IconName::Bot,
            label_for(NavView::Chat, "Chat"),
            active == NavView::Chat,
            "Chat Mode: integrated chat, projects & local models",
            NavView::Chat,
            p,
        ))
        .child(mode_switcher_segment(
            "toolbar-mode-server",
            IconName::Globe,
            label_for(NavView::Server, "Server"),
            active == NavView::Server,
            "Server Mode: guarded local API for external harnesses & Chat UIs",
            NavView::Server,
            p,
        ))
        .child(mode_switcher_segment(
            "toolbar-mode-automations",
            IconName::Clock,
            label_for(NavView::Automations, "Automations"),
            active == NavView::Automations,
            "Automations: scheduled tasks & recurring agent runs (⌘⇧T)",
            NavView::Automations,
            p,
        ))
        .child(mode_switcher_segment(
            "toolbar-mode-settings",
            IconName::Settings,
            label_for(NavView::Settings, "Settings"),
            active == NavView::Settings,
            "Settings: models, projects, knowledge, speech & safety (⌘,)",
            NavView::Settings,
            p,
        ))
        .child(mode_switcher_segment(
            "toolbar-mode-learn",
            IconName::BookOpen,
            label_for(NavView::Learn, "Learn"),
            active == NavView::Learn,
            "Learn: interactive concept map & shell command explainer (⌘⌥L)",
            NavView::Learn,
            p,
        ))
}

/// Adaptive top-of-sidebar mode switcher hosting all 5 modes (`Chat`, `Server`, `Automations`,
/// `Settings`, `Learn`), rendering only the name of the currently selected mode (and falling back
/// to icon-only if squeezed narrower than the active label fits).
pub fn render_sidebar_mode_switcher(
    active: NavView,
    available_width: f32,
    p: crate::theme::Palette,
) -> impl IntoElement {
    render_mode_switcher_with_style(active, mode_switcher_style(available_width, active), p)
}

/// Shared Chat / Server / Automations / Settings / Learn segmented controller used in full-window
/// views (Server, Settings, Automations, Learn) and when the chat sidebar is collapsed, rendering
/// only the name of the currently selected mode.
pub fn render_mode_switcher(active: NavView, p: crate::theme::Palette) -> impl IntoElement {
    render_mode_switcher_with_style(active, ModeSwitcherStyle::ActiveLabelOnly, p)
}

struct ServerModelTrigger {
    label: SharedString,
    thinking_suffix: Option<SharedString>,
    dot_color: Hsla,
    text_color: Hsla,
    muted_color: Hsla,
    bg_color: Hsla,
    border_color: Hsla,
    hover_bg: Hsla,
    tooltip: SharedString,
    selected: bool,
}

impl Selectable for ServerModelTrigger {
    fn selected(mut self, selected: bool) -> Self {
        self.selected = selected;
        self
    }

    fn is_selected(&self) -> bool {
        self.selected
    }
}

impl IntoElement for ServerModelTrigger {
    type Element = Stateful<Div>;

    fn into_element(self) -> Self::Element {
        let hover_bg = self.hover_bg;
        let tip = self.tooltip;
        div()
            .id("toolbar-server-model-trigger")
            .min_w_0()
            .h(px(28.0))
            .px_2p5()
            .flex()
            .items_center()
            .gap_1p5()
            .rounded(crate::design::radius::SM)
            .cursor_pointer()
            .on_mouse_down(gpui_kit::MouseButton::Left, |_, window, _| window.prevent_default())
            .bg(if self.selected { hover_bg } else { self.bg_color })
            .border_1()
            .border_color(self.border_color)
            .hover(move |d| d.bg(hover_bg))
            .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
            .child(
                div()
                    .size(px(7.0))
                    .flex_shrink_0()
                    .rounded_full()
                    .bg(self.dot_color),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .max_w(px(200.0))
                    .text_xs()
                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                    .text_color(self.text_color)
                    .truncate()
                    .child(self.label),
            )
            .when_some(self.thinking_suffix, |row, suffix| {
                row.child(
                    div()
                        .flex_shrink_0()
                        .text_xs()
                        .text_color(self.muted_color)
                        .child(suffix),
                )
            })
            .child(
                Icon::new(IconName::ChevronDown)
                    .size(px(12.0))
                    .flex_shrink_0()
                    .text_color(self.muted_color),
            )
    }
}

pub struct MainWindow {
    backend: Arc<Backend>,
    chat: Entity<ChatWindow>,
    settings: Entity<SettingsWindow>,
    automations: Entity<AutomationsView>,
    learn: Entity<LearnView>,
    secondary_nav: Option<SecondaryNav>,
    show_server_model_popover: bool,
    copied_url: bool,
    copied_url_gen: u64,
    /// Bumped on every resize/move so only the last one in a burst writes settings to disk.
    window_frame_gen: u64,
}

impl MainWindow {
    pub fn new(
        backend: Arc<Backend>,
        initial_project: Option<String>,
        open_settings_view: bool,
        initial_settings_tab: SettingsTab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mode = backend.app.mode();
        let initial_surface = if open_settings_view {
            SettingsSurface::Settings
        } else if mode == AppMode::Server {
            SettingsSurface::Server
        } else {
            SettingsSurface::Settings
        };
        let secondary_nav = open_settings_view.then_some(SecondaryNav::Settings);

        let chat_visible = mode == AppMode::Chat && secondary_nav.is_none();
        let settings_visible = mode == AppMode::Server || open_settings_view;
        let chat = cx.new(|cx| {
            ChatWindow::new(backend.clone(), initial_project, chat_visible, window, cx)
        });
        let settings = cx.new(|cx| {
            SettingsWindow::new(
                backend.clone(),
                initial_surface,
                initial_settings_tab,
                settings_visible,
                window,
                cx,
            )
        });
        let automations = cx.new(|cx| AutomationsView::new(backend.clone(), window, cx));
        let learn = cx.new(|cx| LearnView::new(window, cx));

        if chat_visible {
            chat.update(cx, |view, cx| view.focus_composer(window, cx));
        } else {
            settings.update(cx, |view, cx| view.focus(window, cx));
        }

        // Remember the window's size and place (and whether it was maximized or fullscreen) for
        // the next launch. Resizing fires this per frame, so write to disk once it settles.
        cx.observe_window_bounds(window, |this, window, cx| {
            let frame = crate::windows::main_window_frame(window.window_bounds());
            if !this.backend.app.remember_main_window_frame(frame) {
                return;
            }
            this.window_frame_gen = this.window_frame_gen.wrapping_add(1);
            let frame_gen = this.window_frame_gen;
            cx.spawn(async move |this, cx| {
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(500))
                    .await;
                let _ = this.update(cx, |this, _| {
                    if this.window_frame_gen == frame_gen
                        && let Err(e) = this.backend.app.save_main_window_frame()
                    {
                        tracing::warn!("saving main window frame: {e:#}");
                    }
                });
            })
            .detach();
        })
        .detach();

        // Keep the unified toolbar (model status, guard blocks, mode) live with backend events.
        // Uses trailing-edge coalescing so fast (<100ms) ProxyStats / LoadProgress completions
        // are never dropped.
        let mut rx = backend.app.bus.subscribe_filtered(
            EventMask::STATUS
                | EventMask::LOAD_PROGRESS
                | EventMask::PROXY_STATS
                | EventMask::DOWNLOAD
                | EventMask::GUARD
                | EventMask::DISCOVERY
                | EventMask::PROJECTS
                | EventMask::JUDGE
                | EventMask::REASONING
                | EventMask::KNOWLEDGE
                | EventMask::SPEECH
                | EventMask::MODE,
        );
        let tokio_handle = backend.tokio.handle().clone();
        cx.spawn(async move |this, cx| {
            let mut last_progress = std::time::Instant::now()
                .checked_sub(std::time::Duration::from_millis(100))
                .unwrap_or_else(std::time::Instant::now);
            let mut trailing_pending = false;
            while let Some(event) = rx.recv().await {
                if this.upgrade().is_none() {
                    break;
                }
                let notify = match event.as_ref() {
                    AppEvent::LoadProgress { .. } | AppEvent::ProxyStats => {
                        if last_progress.elapsed().as_millis() >= 100 {
                            last_progress = std::time::Instant::now();
                            true
                        } else {
                            if !trailing_pending {
                                trailing_pending = true;
                                let this_delayed = this.clone();
                                let (tx, delayed_rx) = tokio::sync::oneshot::channel();
                                tokio_handle.spawn(async move {
                                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                                    let _ = tx.send(());
                                });
                                cx.spawn(async move |cx| {
                                    if delayed_rx.await.is_ok() {
                                        let _ = this_delayed.update(cx, |_, cx| cx.notify());
                                    }
                                })
                                .detach();
                            }
                            false
                        }
                    }
                    AppEvent::Download(dl) => {
                        if dl.finished || dl.error.is_some() || last_progress.elapsed().as_millis() >= 100 {
                            last_progress = std::time::Instant::now();
                            true
                        } else {
                            false
                        }
                    }
                    AppEvent::Status(_)
                    | AppEvent::GuardCall(_)
                    | AppEvent::Discovery
                    | AppEvent::Projects
                    | AppEvent::Judge
                    | AppEvent::Reasoning
                    | AppEvent::Knowledge
                    | AppEvent::Speech
                    | AppEvent::Mode(_) => true,
                    _ => false,
                };
                if notify {
                    trailing_pending = false;
                    let alive = this
                        .update(cx, |this, cx| {
                            if let AppEvent::Mode(mode) = *event {
                                if mode == AppMode::Server {
                                    this.secondary_nav = None;
                                    this.settings.update(cx, |view, cx| {
                                        view.ensure_initialized(cx);
                                    });
                                } else {
                                    this.show_server_model_popover = false;
                                    this.chat.update(cx, |view, cx| {
                                        view.ensure_initialized(cx);
                                    });
                                }
                                this.copied_url = false;
                                this.copied_url_gen = this.copied_url_gen.wrapping_add(1);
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
            chat,
            settings,
            automations,
            learn,
            secondary_nav,
            show_server_model_popover: false,
            copied_url: false,
            copied_url_gen: 0,
            window_frame_gen: 0,
        }
    }

    pub fn show_settings_notice(&mut self, message: String, is_error: bool, cx: &mut Context<Self>) {
        self.settings
            .update(cx, |view, cx| view.show_notice(message, is_error, cx));
        cx.notify();
    }

    pub fn open_settings_models_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_settings_view(Some(SettingsTab::Models), window, cx);
        self.settings.update(cx, |view, cx| {
            view.focus_models_search(window, cx);
        });
    }

    pub fn open_settings_logs_for(
        &mut self,
        log_path: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_settings_view(Some(SettingsTab::Logs), window, cx);
        self.settings.update(cx, |view, cx| {
            view.open_logs_tab_for(log_path, window, cx);
        });
    }

    /// The chat view this window hosts, shown or not.
    pub fn chat_view(&self) -> &Entity<ChatWindow> {
        &self.chat
    }

    /// The chat view, when it is what the window shows (not Settings, Automations or Learn).
    pub fn visible_chat_view(&self) -> Option<&Entity<ChatWindow>> {
        (self.backend.app.mode() == AppMode::Chat && self.secondary_nav.is_none())
            .then_some(&self.chat)
    }

    pub fn open_automations_view(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.secondary_nav = Some(SecondaryNav::Automations);
        self.show_server_model_popover = false;
        self.automations
            .update(cx, |view, cx| view.focus(window, cx));
        cx.notify();
    }

    pub fn open_learn_view(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.secondary_nav = Some(SecondaryNav::Learn);
        self.show_server_model_popover = false;
        self.learn.update(cx, |view, cx| view.focus(window, cx));
        cx.notify();
    }

    pub fn open_chat_thread(
        &mut self,
        project_id: String,
        session_id: String,
        harness: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.secondary_nav = None;
        self.show_server_model_popover = false;
        self.chat.update(cx, |view, cx| {
            view.ensure_initialized(cx);
            view.open_thread_by_harness(project_id, session_id, &harness, window, cx);
        });
        cx.notify();
    }

    pub fn open_chat_view(
        &mut self,
        project_id: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.secondary_nav = None;
        self.show_server_model_popover = false;
        self.chat.update(cx, |view, cx| {
            view.ensure_initialized(cx);
            if let Some(pid) = project_id {
                view.select_project(pid, window, cx);
            } else {
                view.focus_composer(window, cx);
            }
        });
        cx.notify();
    }

    /// Shows Chat and opens a prompt link there as a draft (never sent).
    pub fn open_prompt_link(
        &mut self,
        link: Result<crate::prompt_link::PromptLink, crate::prompt_link::PromptLinkError>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.secondary_nav = None;
        self.show_server_model_popover = false;
        self.chat.update(cx, |view, cx| {
            view.ensure_initialized(cx);
            view.open_prompt_link(link, window, cx);
        });
        cx.notify();
    }

    /// Opens the thread a clicked desktop notification was about.
    pub fn open_thread_from_notification(
        &mut self,
        thread_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.secondary_nav = None;
        self.show_server_model_popover = false;
        self.chat.update(cx, |view, cx| {
            view.ensure_initialized(cx);
            view.open_thread_from_notification(thread_id, window, cx);
        });
        cx.notify();
    }

    pub fn open_chat_subscription(
        &mut self,
        provider: superviser_core::providers::SubscriptionProvider,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.secondary_nav = None;
        self.show_server_model_popover = false;
        self.chat.update(cx, |view, cx| {
            view.ensure_initialized(cx);
            view.use_subscription(provider, window, cx);
        });
        cx.notify();
    }

    pub fn open_settings_subscriptions(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.secondary_nav = Some(SecondaryNav::Settings);
        self.show_server_model_popover = false;
        self.settings.update(cx, |view, cx| {
            view.ensure_initialized(cx);
            view.open_subscriptions_tab(cx);
            view.focus(window, cx);
        });
        cx.notify();
    }

    pub fn open_settings_view(
        &mut self,
        tab: Option<SettingsTab>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.show_server_model_popover = false;
        let surface = tab
            .map(SettingsTab::surface)
            .unwrap_or(SettingsSurface::Settings);
        match surface {
            SettingsSurface::Server => {
                self.secondary_nav = None;
            }
            SettingsSurface::Settings => {
                self.secondary_nav = Some(SecondaryNav::Settings);
            }
        }
        self.settings.update(cx, |view, cx| {
            let initialized_now = view.ensure_initialized(cx);
            view.set_surface(surface, tab, window, cx);
            if surface == SettingsSurface::Settings && !initialized_now {
                view.refresh_subscription_providers(cx);
            }
            view.focus(window, cx);
        });
        cx.notify();
    }

    pub fn toggle_settings_overlay(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.secondary_nav == Some(SecondaryNav::Settings) {
            self.close_settings_overlay(window, cx);
        } else {
            self.open_settings_view(None, window, cx);
        }
    }

    pub fn close_settings_overlay(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.secondary_nav.is_none() {
            return;
        }
        self.secondary_nav = None;
        match self.backend.app.mode() {
            AppMode::Chat => {
                self.chat.update(cx, |view, cx| {
                    view.ensure_initialized(cx);
                    view.focus_composer(window, cx);
                });
            }
            AppMode::Server => {
                self.settings.update(cx, |view, cx| {
                    view.set_surface(SettingsSurface::Server, None, window, cx);
                    view.focus(window, cx);
                });
            }
        }
        cx.notify();
    }

    pub fn open_project_settings(
        &mut self,
        project_id: &str,
        tab: Option<crate::settings::ProjectEditorTab>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.secondary_nav = Some(SecondaryNav::Settings);
        self.show_server_model_popover = false;
        self.settings.update(cx, |view, cx| {
            view.open_project_settings(project_id, tab, window, cx);
            view.focus(window, cx);
        });
        cx.notify();
    }

    pub fn on_mode_changed(
        &mut self,
        mode: AppMode,
        tab: Option<SettingsTab>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.set_window_title(main_window_title(mode));
        self.secondary_nav = None;
        self.show_server_model_popover = false;
        self.copied_url = false;
        self.copied_url_gen = self.copied_url_gen.wrapping_add(1);
        self.settings.update(cx, |view, cx| {
            view.on_mode_changed(mode, cx);
            if mode == AppMode::Server {
                view.set_surface(SettingsSurface::Server, tab, window, cx);
            }
        });
        match mode {
            AppMode::Chat => {
                self.chat.update(cx, |view, cx| {
                    view.ensure_initialized(cx);
                    view.focus_composer(window, cx);
                });
            }
            AppMode::Server => {
                self.settings.update(cx, |view, cx| {
                    view.ensure_initialized(cx);
                    view.focus(window, cx);
                });
            }
        }
        cx.notify();
    }

    fn render_server_model_popover(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let is_dark = cx.theme().mode == ThemeMode::Dark;
        let p = palette(is_dark);
        let loaded = self.backend.app.models();

        #[derive(Clone)]
        struct ServerModelRow {
            id: String,
            name: String,
            meta: String,
            running: bool,
            loading: bool,
            loading_label: String,
        }

        let rows: Vec<ServerModelRow> = if self.show_server_model_popover {
            self.backend
                .app
                .installed()
                .into_iter()
                .filter_map(|m| {
                    let fit = self.backend.app.fit_for_model_id(&m.id, &m.model)?;
                    let state = loaded.iter().find(|l| l.id == m.id).map(|l| &l.state);
                    let running = matches!(state, Some(LoadState::Running { .. }));
                    let loading = matches!(state, Some(LoadState::Loading { .. }));
                    let loading_label = match state {
                        Some(LoadState::Loading {
                            progress: Some(frac),
                            ..
                        }) => format!("Loading {:.0}%", frac * 100.0),
                        Some(LoadState::Loading { .. }) => "Loading…".into(),
                        _ => String::new(),
                    };
                    let ctx_label = match state {
                        Some(LoadState::Running { context }) => {
                            superviser_core::catalog::format_context(*context)
                        }
                        _ => superviser_core::catalog::format_context(fit.context),
                    };
                    let fmt_tag = if m.model.format.is_mlx() {
                        " · MLX"
                    } else if fit.kv_in_ram {
                        " · KV RAM"
                    } else {
                        ""
                    };
                    let meta = format!("{} · {ctx_label}{fmt_tag}", m.model.quant.label);
                    Some(ServerModelRow {
                        id: m.id,
                        name: m.model.name,
                        meta,
                        running,
                        loading,
                        loading_label,
                    })
                })
                .collect()
        } else {
            Vec::new()
        };

        let running: Vec<_> = loaded
            .iter()
            .filter(|m| matches!(m.state, LoadState::Running { .. }))
            .collect();
        let loading = loaded
            .iter()
            .find(|m| matches!(m.state, LoadState::Loading { .. }));

        let (dot_color, trigger_label): (Hsla, SharedString) = if running.len() > 1 {
            (p.good, format!("{} models running", running.len()).into())
        } else if let Some(m) = running.first() {
            let ctx = match m.state {
                LoadState::Running { context } => {
                    format!(" ({})", superviser_core::catalog::format_context(context))
                }
                _ => String::new(),
            };
            (p.good, format!("{}{ctx}", m.name).into())
        } else if let Some(m) = loading {
            (p.accent, format!("Loading {}…", m.name).into())
        } else {
            (p.warn, "No model loaded".into())
        };

        let primary_running_id = running.first().map(|m| m.id.clone());
        let primary_running_name = running.first().map(|m| m.name.clone());
        let current_reasoning = primary_running_id
            .as_deref()
            .map(|id| self.backend.app.model_reasoning(id))
            .unwrap_or_default();
        let thinking_suffix: Option<SharedString> = if running.len() == 1 {
            match current_reasoning {
                ReasoningLevel::Default => None,
                ReasoningLevel::Off => Some("· Off".into()),
                ReasoningLevel::Low => Some("· Low".into()),
                ReasoningLevel::Medium => Some("· Med".into()),
                ReasoningLevel::High => Some("· High".into()),
                ReasoningLevel::Max => Some("· Max".into()),
            }
        } else {
            None
        };

        let running_count = running.len();
        let view = cx.entity().downgrade();
        let view_for_open = view.clone();
        let backend = self.backend.clone();

        Popover::new("toolbar-server-model-popover")
            .min_w_0()
            .anchor(Anchor::TopRight)
            .arrow(true)
            .open(self.show_server_model_popover)
            .on_open_change(move |open, _window, cx| {
                let open = *open;
                if let Some(view) = view_for_open.upgrade() {
                    view.update(cx, |this, cx| {
                        this.show_server_model_popover = open;
                        cx.notify();
                    });
                }
            })
            .trigger(ServerModelTrigger {
                label: trigger_label,
                thinking_suffix,
                dot_color,
                text_color: p.text,
                muted_color: p.muted,
                bg_color: if is_dark { p.surface_subtle } else { p.panel },
                border_color: p.line,
                hover_bg: p.hover,
                tooltip: if running_count == 0 {
                    "Click to select and load a model".into()
                } else {
                    "Switch, load, or unload served models".into()
                },
                selected: self.show_server_model_popover,
            })
            .content(move |_state, _window, cx| {
                let pop_state = cx.entity().downgrade();
                let view_models = view.clone();
                let view_think = view.clone();
                let backend_rows = backend.clone();
                let backend_think = backend.clone();
                let backend_unload_all = backend.clone();

                v_flex()
                    .w(px(328.0))
                    .gap_2p5()
                    .child(
                        v_flex()
                            .gap_1p5()
                            .child(
                                h_flex()
                                    .justify_between()
                                    .items_center()
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                            .text_color(p.muted)
                                            .child("SERVED MODELS"),
                                    )
                                    .child({
                                        let pop_s = pop_state.clone();
                                        let view_s = view_models.clone();
                                        Button::new("server-pop-manage-models")
                                            .ghost()
                                            .xsmall()
                                            .label("Manage…")
                                            .on_click(move |_, window, cx| {
                                                if let Some(pop) = pop_s.upgrade() {
                                                    pop.update(cx, |s, cx| s.dismiss(window, cx));
                                                }
                                                if let Some(v) = view_s.upgrade() {
                                                    v.update(cx, |this, _| {
                                                        this.show_server_model_popover = false;
                                                    });
                                                }
                                                open_settings(Some(SettingsTab::Models), cx);
                                            })
                                    }),
                            )
                            .child(if rows.is_empty() {
                                let pop_s = pop_state.clone();
                                let view_s = view_models.clone();
                                v_flex()
                                    .p_2p5()
                                    .gap_2()
                                    .rounded(px(8.0))
                                    .bg(p.chip)
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(p.muted)
                                            .child("No compatible models installed yet."),
                                    )
                                    .child(
                                        Button::new("server-pop-browse-models")
                                            .primary()
                                            .small()
                                            .label("Browse & download models")
                                            .on_click(move |_, window, cx| {
                                                if let Some(pop) = pop_s.upgrade() {
                                                    pop.update(cx, |s, cx| s.dismiss(window, cx));
                                                }
                                                if let Some(v) = view_s.upgrade() {
                                                    v.update(cx, |this, _| {
                                                        this.show_server_model_popover = false;
                                                    });
                                                }
                                                open_settings(Some(SettingsTab::Models), cx);
                                            }),
                                    )
                                    .into_any_element()
                            } else {
                                v_flex()
                                    .id("server-pop-model-list")
                                    .max_h(px(240.0))
                                    .overflow_y_scrollbar()
                                    .gap_1()
                                    .children(rows.iter().enumerate().map(|(i, row)| {
                                        let id_load = row.id.clone();
                                        let id_unload = row.id.clone();
                                        let pop_row = pop_state.clone();
                                        let view_row = view_models.clone();
                                        let backend_load = backend_rows.clone();
                                        let backend_unload = backend_rows.clone();
                                        let is_running = row.running;
                                        let is_loading = row.loading;
                                        let row_dot = if is_running {
                                            p.good
                                        } else if is_loading {
                                            p.accent
                                        } else {
                                            p.muted.opacity(0.45)
                                        };
                                        let hover_bg = p.chip;

                                        h_flex()
                                            .id(("server-pop-model", i))
                                            .w_full()
                                            .px_2()
                                            .py_1p5()
                                            .gap_2()
                                            .items_center()
                                            .rounded(crate::design::radius::SM)
                                            .bg(if is_running {
                                                p.chip.opacity(0.75)
                                            } else {
                                                p.panel
                                            })
                                            .when(!is_running && !is_loading, |el| {
                                                el.cursor_pointer()
                                                    .hover(move |s| s.bg(hover_bg))
                                                    .on_click(move |_, window, cx| {
                                                        let unload = match backend_load
                                                            .app
                                                            .room_for(&id_load)
                                                        {
                                                            Ok(room) => room.unload,
                                                            Err(e) => {
                                                                let msg = format!("{e:#}");
                                                                tracing::warn!("cannot load {id_load}: {msg}");
                                                                if let Some(pop) = pop_row.upgrade() {
                                                                    pop.update(cx, |s, cx| {
                                                                        s.dismiss(window, cx)
                                                                    });
                                                                }
                                                                if let Some(v) = view_row.upgrade() {
                                                                    v.update(cx, |this, cx| {
                                                                        this.show_server_model_popover =
                                                                            false;
                                                                        this.settings.update(cx, |s, cx| {
                                                                            s.show_notice(msg.clone(), true, cx);
                                                                        });
                                                                        cx.notify();
                                                                    });
                                                                }
                                                                return;
                                                            }
                                                        };
                                                        let rx = backend_load.load_model(
                                                            id_load.clone(),
                                                            unload,
                                                        );
                                                        let view_err = view_row.clone();
                                                        let id_err = id_load.clone();
                                                        cx.spawn(async move |cx| {
                                                            if let Ok(Err(err)) = rx.await {
                                                                tracing::warn!(
                                                                    "loading {id_err} from toolbar failed: {err}"
                                                                );
                                                                let _ = view_err.update(cx, |this, cx| {
                                                                    this.settings.update(cx, |s, cx| {
                                                                        s.show_notice(
                                                                            format!("Failed to load model: {err}"),
                                                                            true,
                                                                            cx,
                                                                        );
                                                                    });
                                                                    cx.notify();
                                                                });
                                                            }
                                                        })
                                                        .detach();
                                                        if let Some(pop) = pop_row.upgrade() {
                                                            pop.update(cx, |s, cx| {
                                                                s.dismiss(window, cx)
                                                            });
                                                        }
                                                        if let Some(v) = view_row.upgrade() {
                                                            v.update(cx, |this, cx| {
                                                                this.show_server_model_popover =
                                                                    false;
                                                                cx.notify();
                                                            });
                                                        }
                                                    })
                                            })
                                            .child(
                                                div()
                                                    .size(px(7.0))
                                                    .flex_shrink_0()
                                                    .rounded_full()
                                                    .bg(row_dot),
                                            )
                                            .child(
                                                v_flex()
                                                    .flex_1()
                                                    .min_w_0()
                                                    .child(
                                                        div()
                                                            .text_xs()
                                                            .font_weight(if is_running {
                                                                gpui_kit::FontWeight::SEMIBOLD
                                                            } else {
                                                                gpui_kit::FontWeight::MEDIUM
                                                            })
                                                            .text_color(p.text)
                                                            .truncate()
                                                            .child(row.name.clone()),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_size(px(10.5))
                                                            .text_color(p.muted)
                                                            .truncate()
                                                            .child(row.meta.clone()),
                                                    ),
                                            )
                                            .child(if is_running {
                                                Button::new(("server-pop-unload", i))
                                                    .ghost()
                                                    .xsmall()
                                                    .label("Unload")
                                                    .on_click(move |_, _, cx| {
                                                        cx.stop_propagation();
                                                        backend_unload.spawn_unload_model(Some(
                                                            id_unload.clone(),
                                                        ));
                                                    })
                                                    .into_any_element()
                                            } else if is_loading {
                                                h_flex()
                                                    .gap_1()
                                                    .items_center()
                                                    .child(
                                                        div()
                                                            .text_size(px(10.5))
                                                            .text_color(p.accent)
                                                            .child(row.loading_label.clone()),
                                                    )
                                                    .child(
                                                        Button::new(("server-pop-cancel", i))
                                                            .ghost()
                                                            .xsmall()
                                                            .label("Cancel")
                                                            .on_click(move |_, _, cx| {
                                                                cx.stop_propagation();
                                                                backend_unload.spawn_unload_model(
                                                                    Some(id_unload.clone()),
                                                                );
                                                            }),
                                                    )
                                                    .into_any_element()
                                            } else {
                                                div()
                                                    .text_size(px(11.0))
                                                    .text_color(p.accent)
                                                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                                                    .child("Load")
                                                    .into_any_element()
                                            })
                                    }))
                                    .into_any_element()
                            }),
                    )
                    // Default thinking level injected by the guard for external harnesses
                    .when_some(primary_running_id.clone(), |col, active_id| {
                        let model_label = primary_running_name
                            .clone()
                            .unwrap_or_else(|| "active model".into());
                        col.child(div().w_full().h(px(1.0)).bg(p.line)).child(
                            v_flex()
                                .gap_1p5()
                                .child(
                                    h_flex()
                                        .justify_between()
                                        .items_center()
                                        .child(
                                            div()
                                                .text_xs()
                                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                .text_color(p.muted)
                                                .child("DEFAULT THINKING"),
                                        )
                                        .child(
                                            div()
                                                .max_w(px(160.0))
                                                .text_size(px(10.5))
                                                .text_color(p.muted)
                                                .truncate()
                                                .child(model_label),
                                        ),
                                )
                                .child(
                                    h_flex().gap_1().children(
                                        ReasoningLevel::ALL.iter().enumerate().map(|(i, &lvl)| {
                                            let is_cur = lvl == current_reasoning;
                                            let mid = active_id.clone();
                                            let b = backend_think.clone();
                                            let v = view_think.clone();
                                            let pop_t = pop_state.clone();
                                            let label = match lvl {
                                                ReasoningLevel::Default => "Auto",
                                                ReasoningLevel::Off => "Off",
                                                ReasoningLevel::Low => "Low",
                                                ReasoningLevel::Medium => "Med",
                                                ReasoningLevel::High => "High",
                                                ReasoningLevel::Max => "Max",
                                            };
                                            Button::new(("server-pop-think", i))
                                                .flex_1()
                                                .xsmall()
                                                .when(is_cur, |btn| btn.primary())
                                                .when(!is_cur, |btn| btn.ghost())
                                                .label(label)
                                                .on_click(move |_, window, cx| {
                                                    if let Err(e) =
                                                        b.app.set_model_reasoning(&mid, lvl)
                                                    {
                                                        let msg = format!(
                                                            "Could not update thinking level: {e:#}"
                                                        );
                                                        tracing::warn!("{msg}");
                                                        if let Some(pop) = pop_t.upgrade() {
                                                            pop.update(cx, |s, cx| {
                                                                s.dismiss(window, cx)
                                                            });
                                                        }
                                                        if let Some(view) = v.upgrade() {
                                                            view.update(cx, |this, cx| {
                                                                this.show_server_model_popover =
                                                                    false;
                                                                this.settings.update(cx, |s, cx| {
                                                                    s.show_notice(
                                                                        msg.clone(),
                                                                        true,
                                                                        cx,
                                                                    );
                                                                });
                                                                cx.notify();
                                                            });
                                                        }
                                                    } else if let Some(view) = v.upgrade() {
                                                        view.update(cx, |_, cx| cx.notify());
                                                    }
                                                })
                                        }),
                                    ),
                                ),
                        )
                    })
                    .when(running_count > 1, |col| {
                        let pop_u = pop_state.clone();
                        let view_u = view_models.clone();
                        col.child(div().w_full().h(px(1.0)).bg(p.line)).child(
                            h_flex().justify_end().child(
                                Button::new("server-pop-unload-all")
                                    .ghost()
                                    .xsmall()
                                    .label("Unload all models")
                                    .on_click(move |_, window, cx| {
                                        backend_unload_all.spawn_unload_model(None);
                                        if let Some(pop) = pop_u.upgrade() {
                                            pop.update(cx, |s, cx| s.dismiss(window, cx));
                                        }
                                        if let Some(v) = view_u.upgrade() {
                                            v.update(cx, |this, cx| {
                                                this.show_server_model_popover = false;
                                                cx.notify();
                                            });
                                        }
                                    }),
                            ),
                        )
                    })
            })
    }

    fn render_server_toolbar_controls(&self, cx: &mut Context<Self>) -> gpui_kit::AnyElement {
        let is_dark = cx.theme().mode == ThemeMode::Dark;
        let p = palette(is_dark);

        let guard_url = self.backend.app.guard_url();
        let proxy_stats = self.backend.app.proxy_stats();
        let active_reqs = proxy_stats
            .as_ref()
            .map_or(0, |s| s.active_requests.len());
        let total_reqs = proxy_stats.as_ref().map_or(0, |s| s.total_requests);
        let last_tps = proxy_stats.as_ref().and_then(|s| s.last_tok_per_sec);
        let guard_totals = self.backend.app.guard_totals();
        let blocked = guard_totals.blocked;
        let flagged = guard_totals.flagged;
        let copied_url = self.copied_url;

        h_flex()
            .min_w_0()
            .gap_2()
            .items_center()
            .child(self.render_server_model_popover(cx))
            .when(active_reqs > 0 || total_reqs > 0, |row| {
                let (dot_col, bg_col, text_col, label) = if active_reqs > 0 {
                    (
                        p.accent,
                        p.accent.opacity(0.16),
                        p.accent,
                        format!(
                            "{active_reqs} active{}",
                            if total_reqs > 0 {
                                format!(" · {total_reqs} req")
                            } else {
                                String::new()
                            }
                        ),
                    )
                } else {
                    let speed = last_tps
                        .map(|t| format!(" · {t:.0} t/s"))
                        .unwrap_or_default();
                    (
                        p.good,
                        p.chip,
                        p.muted,
                        format!(
                            "{total_reqs} req{}{speed}",
                            if total_reqs == 1 { "" } else { "s" }
                        ),
                    )
                };
                row.child(
                    h_flex()
                        .id("toolbar-traffic-badge")
                        .flex_shrink_0()
                        .cursor_pointer()
                        .gap_1p5()
                        .items_center()
                        .px_2()
                        .py_0p5()
                        .rounded(crate::design::radius::SM)
                        .bg(bg_col)
                        .hover(|s| s.bg(p.chip))
                        .text_xs()
                        .text_color(text_col)
                        .tooltip(|w, cx| {
                            Tooltip::new("Open live server status & statistics").build(w, cx)
                        })
                        .on_mouse_down(gpui_kit::MouseButton::Left, |_, window, _| {
                            window.prevent_default();
                        })
                        .on_click(cx.listener(|_, _, _, cx| {
                            open_settings(Some(SettingsTab::Status), cx);
                        }))
                        .child(div().size(px(6.0)).rounded_full().bg(dot_col))
                        .child(label),
                )
            })
            .when(guard_url.is_none(), |row| {
                row.child(
                    h_flex()
                        .id("toolbar-server-stopped")
                        .flex_shrink_0()
                        .cursor_pointer()
                        .gap_1p5()
                        .items_center()
                        .px_2()
                        .py_0p5()
                        .rounded(crate::design::radius::SM)
                        .bg(p.warn.opacity(0.16))
                        .hover(|s| s.bg(p.warn.opacity(0.28)))
                        .text_xs()
                        .text_color(p.warn)
                        .tooltip(|w, cx| {
                            Tooltip::new("Server is stopped — open Status to start it").build(w, cx)
                        })
                        .on_mouse_down(gpui_kit::MouseButton::Left, |_, window, _| {
                            window.prevent_default();
                        })
                        .on_click(cx.listener(|_, _, _, cx| {
                            open_settings(Some(SettingsTab::Status), cx);
                        }))
                        .child(div().size(px(6.0)).rounded_full().bg(p.warn))
                        .child("Stopped"),
                )
            })
            .when_some(guard_url, |row, url| {
                let copy_url = url.clone();
                let short_url = url
                    .strip_prefix("http://")
                    .unwrap_or(&url)
                    .to_string();
                let stable_min_w = px((short_url.len().max(6) as f32) * 7.25 + 35.0);
                let tip = if copied_url {
                    format!("Copied {url}")
                } else {
                    format!("Click to copy {url}")
                };
                row.child(
                    h_flex()
                        .id("toolbar-copy-api-url")
                        .flex_shrink_0()
                        .min_w(stable_min_w)
                        .justify_center()
                        .cursor_pointer()
                        .gap_1p5()
                        .items_center()
                        .px_2()
                        .py_0p5()
                        .rounded(crate::design::radius::SM)
                        .bg(if copied_url {
                            p.good.opacity(0.16)
                        } else if is_dark {
                            p.surface_subtle
                        } else {
                            p.panel
                        })
                        .border_1()
                        .border_color(if copied_url {
                            p.good.opacity(0.5)
                        } else {
                            p.line
                        })
                        .hover(|s| s.bg(p.chip))
                        .tooltip(move |w, cx| Tooltip::new(tip.clone()).build(w, cx))
                        .on_mouse_down(gpui_kit::MouseButton::Left, |_, window, _| {
                            window.prevent_default();
                        })
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(copy_url.clone()));
                            this.copied_url = true;
                            this.copied_url_gen = this.copied_url_gen.wrapping_add(1);
                            let copy_gen = this.copied_url_gen;
                            cx.notify();
                            cx.spawn(async move |this, cx| {
                                cx.background_executor()
                                    .timer(std::time::Duration::from_secs(2))
                                    .await;
                                let _ = this.update(cx, |this, cx| {
                                    if this.copied_url && this.copied_url_gen == copy_gen {
                                        this.copied_url = false;
                                        cx.notify();
                                    }
                                });
                            })
                            .detach();
                        }))
                        .child(
                            Icon::new(if copied_url {
                                IconName::Check
                            } else {
                                IconName::Copy
                            })
                            .size(px(11.0))
                            .flex_shrink_0()
                            .text_color(if copied_url { p.good } else { p.muted }),
                        )
                        .child(
                            div()
                                .text_xs()
                                .font_family(crate::design::font::MONO)
                                .text_color(if copied_url { p.good } else { p.muted })
                                .child(if copied_url {
                                    "Copied".to_string()
                                } else {
                                    short_url
                                }),
                        ),
                )
            })
            .when(blocked > 0 || flagged > 0, |row| {
                let badge_label = match (blocked > 0, flagged > 0) {
                    (true, true) => format!("{blocked} blocked · {flagged} flagged"),
                    (true, false) => format!("{blocked} blocked"),
                    (false, true) => format!("{flagged} flagged"),
                    (false, false) => String::new(),
                };
                row.child(
                    div()
                        .id("toolbar-blocked-badge")
                        .flex_shrink_0()
                        .cursor_pointer()
                        .px_2()
                        .py_0p5()
                        .rounded(crate::design::radius::SM)
                        .bg(p.warn.opacity(0.16))
                        .hover(|s| s.bg(p.warn.opacity(0.28)))
                        .text_xs()
                        .text_color(p.warn)
                        .tooltip(|w, cx| {
                            Tooltip::new("Open Safety & Guard call log").build(w, cx)
                        })
                        .on_mouse_down(gpui_kit::MouseButton::Left, |_, window, _| {
                            window.prevent_default();
                        })
                        .on_click(cx.listener(|_, _, _, cx| {
                            open_settings(Some(SettingsTab::Safety), cx);
                        }))
                        .child(badge_label),
                )
            })
            .into_any_element()
    }

    fn render_server_toolbar(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        let is_dark = cx.theme().mode == ThemeMode::Dark;
        let p = palette(is_dark);
        // `TitleBar` adds `rems(0.75)` (12px) inside its `#bar` when fullscreen, so zero out
        // outer `pl` in fullscreen to keep the mode switcher pixel-locked with Chat mode.
        let left_pad = if window.is_fullscreen() {
            px(0.0)
        } else {
            crate::design::traffic_light_left_padding(window)
        };

        TitleBar::new()
            .h(px(UNIFIED_TOOLBAR_HEIGHT))
            .pl(left_pad)
            .pr_3()
            .bg(p.bg)
            .border_b_0()
            .child(render_mode_switcher(NavView::Server, p))
            .child(self.render_server_toolbar_controls(cx))
    }

    fn render_nav_toolbar(
        &self,
        nav: NavView,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let is_dark = cx.theme().mode == ThemeMode::Dark;
        let p = palette(is_dark);
        let left_pad = if window.is_fullscreen() {
            px(0.0)
        } else {
            crate::design::traffic_light_left_padding(window)
        };

        TitleBar::new()
            .h(px(UNIFIED_TOOLBAR_HEIGHT))
            .pl(left_pad)
            .pr_3()
            .bg(p.bg)
            .border_b_0()
            .child(render_mode_switcher(nav, p))
    }
}

impl Render for MainWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let is_dark = cx.theme().mode == ThemeMode::Dark;
        let p = palette(is_dark);
        let mode = self.backend.app.mode();
        let active_nav = match self.secondary_nav {
            Some(SecondaryNav::Settings) => NavView::Settings,
            Some(SecondaryNav::Automations) => NavView::Automations,
            Some(SecondaryNav::Learn) => NavView::Learn,
            None if mode == AppMode::Server => NavView::Server,
            None => NavView::Chat,
        };
        self.chat
            .read(cx)
            .set_visible_in_main(active_nav == NavView::Chat);
        if active_nav != NavView::Chat {
            self.chat.read(cx).hide_native_preview();
        }

        let chat_for_focus = self.chat.clone();
        v_flex()
            .size_full()
            .bg(p.bg)
            .text_color(p.text)
            // A click on GPUI content takes keyboard focus back from the native HTML preview,
            // or text fields (e.g. Settings → Memory) would only beep on macOS.
            .capture_any_mouse_down(move |_, _, cx| {
                chat_for_focus.read(cx).release_native_preview_keyboard_focus();
            })
            .when(active_nav == NavView::Server, |root| {
                root.child(self.render_server_toolbar(window, cx))
            })
            .when(
                matches!(
                    active_nav,
                    NavView::Settings | NavView::Automations | NavView::Learn
                ),
                |root| root.child(self.render_nav_toolbar(active_nav, window, cx)),
            )
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .child(match active_nav {
                        NavView::Chat => div()
                            .size_full()
                            .child(self.chat.clone())
                            .into_any_element(),
                        NavView::Server | NavView::Settings => div()
                            .size_full()
                            .child(self.settings.clone())
                            .into_any_element(),
                        NavView::Automations => div()
                            .size_full()
                            .child(self.automations.clone())
                            .into_any_element(),
                        NavView::Learn => div()
                            .size_full()
                            .child(self.learn.clone())
                            .into_any_element(),
                    }),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sidebar_mode_switcher_adapts_to_available_width() {
        assert_eq!(
            mode_switcher_style(200.0, NavView::Chat),
            ModeSwitcherStyle::ActiveLabelOnly
        );
        assert_eq!(
            mode_switcher_style(168.0, NavView::Chat),
            ModeSwitcherStyle::ActiveLabelOnly
        );
        assert_eq!(
            mode_switcher_style(140.0, NavView::Chat),
            ModeSwitcherStyle::IconsOnly
        );
        // Longer active label ("Automations") falls back to icon-only when narrower than it fits.
        assert_eq!(
            mode_switcher_style(190.0, NavView::Automations),
            ModeSwitcherStyle::IconsOnly
        );
        assert_eq!(
            mode_switcher_style(220.0, NavView::Automations),
            ModeSwitcherStyle::ActiveLabelOnly
        );
    }
}
