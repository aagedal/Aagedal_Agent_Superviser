//! Agent Superviser — native GPUI menu bar app.
//!
//! Runs the shared `superviser-backend` runtime (llama-server, guard proxy, decision judge,
//! Hub downloads, OpenCode ACP, built-in agent, projects) with native macOS `NSStatusItem`
//! tray + dynamic Dock `ActivationPolicy::Accessory`/`Regular` toggling and Metal-rendered
//! Chat, Settings / Server, and Setup windows.
//!
//! Run with:
//!   cargo run -p agent-superviser-gpui
//!   cargo run -p agent-superviser-gpui -- --tray-only

mod automations_view;
mod backend;
mod chat;
mod design;
mod download_meter;
mod format;
mod learn;
mod learn_view;
mod main_window;
mod memory_alert;
mod native_notify;
mod broadcast;
mod link_registration;
mod prompt_link;
mod settings;
mod setup;
mod theme;
mod tray;
mod turn_notify;
mod update_restart;
mod ui;
mod windows;

use gpui_kit::{ActivationPolicy, KeyBinding, Menu, MenuItem, QuitMode};
use superviser_backend::{AppEvent, AppMode, EventMask};
use superviser_guard::Verdict;

use crate::backend::Backend;
use crate::theme::apply_theme;
use crate::tray::{TrayAction, TrayController};
use crate::windows::{
    AppGlobals, choose_project_folder, on_window_closed, open_about, open_chat, open_chat_now,
    open_settings, open_setup, set_app_display_name, set_app_icon, switch_mode,
    toggle_settings_overlay,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LaunchAction {
    Setup,
    Chat,
    TrayOnly,
}

/// Decides what window (if any) to open on app startup:
/// - `--tray-only` always starts in the menu bar.
/// - First launch / incomplete setup opens the Welcome / Setup wizard (which then opens
///   Chat in Chat mode or Server Settings in Server mode).
/// - Subsequent launches in Chat mode always open the Chat window.
/// - Subsequent launches in Server mode default to the menu bar tray icon only.
fn launch_action(tray_only: bool, needs_setup: bool, mode: AppMode) -> LaunchAction {
    if tray_only {
        LaunchAction::TrayOnly
    } else if needs_setup {
        LaunchAction::Setup
    } else {
        match mode {
            AppMode::Chat => LaunchAction::Chat,
            AppMode::Server => LaunchAction::TrayOnly,
        }
    }
}

gpui_kit::actions!(
    superviser,
    [
        Quit,
        CloseWindow,
        MinimizeWindow,
        HideApp,
        OpenAboutAction,
        OpenSettingsAction,
        OpenChatAction,
        OpenSetupAction,
        OpenAutomationsAction,
        OpenLearnAction,
        OpenLogsAction,
        SwitchModeAction,
        OpenCommandPalette,
        NewChat,
        NewChatInCurrentProject,
        AddProject,
        AttachImage,
        ToggleDictation,
        ToggleVoiceLive,
        ConfirmVoiceUtterance,
        ToggleSidebar,
        ToggleInfoPanel,
        ToggleFilesViewer,
        ToggleTerminal,
        ToggleSplitThread,
        ToggleDeskDrawer,
        CopyLastReply,
        RenameActiveChat,
        FocusChatSearch,
        FocusComposer,
        PrevChat,
        NextChat,
        JumpToThread1,
        JumpToThread2,
        JumpToThread3,
        JumpToThread4,
        JumpToThread5,
        JumpToThread6,
        JumpToThread7,
        JumpToThread8,
        JumpToThread9,
        FocusProjectPicker,
        FocusModelPicker,
        FocusReasoningPicker,
        ArchiveActiveChat,
        ToggleGitCommit,
        StopGeneration,
        ToggleShortcutsHelp,
        Dismiss,
        SelectTab1,
        SelectTab2,
        SelectTab3,
        SelectTab4,
        SelectTab5,
        SelectTab6,
        SelectTab7,
        SelectTab8,
        SelectTab9,
        PrevTab,
        NextTab,
        FocusSearch,
        SelectStep1,
        SelectStep2,
        SelectStep3,
        SelectStep4,
        PrevStep,
        NextStep,
    ]
);

pub fn apply_app_menus(mode: AppMode, cx: &mut gpui_kit::App) {
    let mut menus = vec![Menu {
        name: "Agent Superviser".into(),
        disabled: false,
        items: vec![
            MenuItem::action("About Agent Superviser", OpenAboutAction),
            MenuItem::separator(),
            MenuItem::action("Settings…", OpenSettingsAction),
            MenuItem::action(
                match mode {
                    AppMode::Chat => "Switch to Server Mode",
                    AppMode::Server => "Switch to Chat Mode",
                },
                SwitchModeAction,
            ),
            MenuItem::action("Setup Guide…", OpenSetupAction),
            MenuItem::action("Logs…", OpenLogsAction),
            MenuItem::separator(),
            MenuItem::action("Hide Agent Superviser", HideApp),
            MenuItem::separator(),
            MenuItem::action("Quit Agent Superviser", Quit),
        ],
    }];

    menus.push(Menu {
        name: "Edit".into(),
        disabled: false,
        items: vec![
            MenuItem::os_action("Undo", gpui_kit::component::input::Undo, gpui_kit::OsAction::Undo),
            MenuItem::os_action("Redo", gpui_kit::component::input::Redo, gpui_kit::OsAction::Redo),
            MenuItem::separator(),
            MenuItem::os_action("Cut", gpui_kit::component::input::Cut, gpui_kit::OsAction::Cut),
            MenuItem::os_action("Copy", gpui_kit::component::input::Copy, gpui_kit::OsAction::Copy),
            MenuItem::os_action("Paste", gpui_kit::component::input::Paste, gpui_kit::OsAction::Paste),
            MenuItem::os_action(
                "Select All",
                gpui_kit::component::input::SelectAll,
                gpui_kit::OsAction::SelectAll,
            ),
        ],
    });

    match mode {
        AppMode::Chat => {
            menus.push(Menu {
                name: "File".into(),
                disabled: false,
                items: vec![
                    MenuItem::action("New Chat…", NewChat),
                    MenuItem::action("New Chat in Current Project", NewChatInCurrentProject),
                    MenuItem::action("Add Project Folder…", AddProject),
                    MenuItem::action("Open Chat", OpenChatAction),
                    MenuItem::separator(),
                    MenuItem::action("Close Window", CloseWindow),
                ],
            });
            menus.push(Menu {
                name: "Chat".into(),
                disabled: false,
                items: vec![
                    MenuItem::action("Command Palette…", OpenCommandPalette),
                    MenuItem::action("Focus Composer", FocusComposer),
                    MenuItem::separator(),
                    MenuItem::action("Toggle Sidebar", ToggleSidebar),
                    MenuItem::action("Toggle Workspace Dock", ToggleInfoPanel),
                    MenuItem::action("Toggle Desk Drawer", ToggleDeskDrawer),
                    MenuItem::separator(),
                    MenuItem::action("Previous Chat", PrevChat),
                    MenuItem::action("Next Chat", NextChat),
                    MenuItem::separator(),
                    MenuItem::action("Switch Project", FocusProjectPicker),
                    MenuItem::action("Switch Model", FocusModelPicker),
                    MenuItem::action("Switch Reasoning", FocusReasoningPicker),
                    MenuItem::separator(),
                    MenuItem::action("Copy Last Reply", CopyLastReply),
                    MenuItem::action("Rename Chat…", RenameActiveChat),
                    MenuItem::action("Commit Changes…", ToggleGitCommit),
                    MenuItem::action("Archive Chat", ArchiveActiveChat),
                    MenuItem::action("Stop Generation", StopGeneration),
                ],
            });
        }
        AppMode::Server => {
            menus.push(Menu {
                name: "File".into(),
                disabled: false,
                items: vec![MenuItem::action("Close Window", CloseWindow)],
            });
        }
    }

    menus.push(Menu {
        name: "Window".into(),
        disabled: false,
        items: vec![
            MenuItem::action("Minimize", MinimizeWindow),
            MenuItem::separator(),
            MenuItem::action("Automations…", OpenAutomationsAction),
            MenuItem::action("Learn…", OpenLearnAction),
            MenuItem::action("Keyboard Shortcuts", ToggleShortcutsHelp),
        ],
    });

    cx.set_menus(menus);
}

/// Brings up the primary window for the active mode (clicking the app icon, or a second launch).
pub(crate) fn reopen_primary_window(cx: &mut gpui_kit::App) {
    if !cx.has_global::<AppGlobals>() {
        return;
    }
    let app = cx.global::<AppGlobals>().backend.app.clone();
    if app.needs_setup() {
        open_setup(cx);
    } else {
        match app.mode() {
            AppMode::Chat => open_chat(None, cx),
            AppMode::Server => open_settings(Some(crate::settings::SettingsTab::Status), cx),
        }
    }
}

/// On Linux and Windows a second launch (e.g. a clicked `superviser://` link) hands its links
/// to the running app and exits; macOS's LaunchServices already routes them to the running app.
#[cfg(not(target_os = "macos"))]
fn claim_single_instance(tray_only: bool) -> Option<superviser_core::single_instance::Primary> {
    use superviser_core::single_instance::{self, Start};
    let links = crate::prompt_link::links_in_args(std::env::args().skip(1));
    let run_dir = match superviser_core::paths::Paths::new() {
        Ok(paths) => paths.data.join("run"),
        Err(e) => {
            tracing::warn!("single-instance check skipped: {e:#}");
            return None;
        }
    };
    match single_instance::start(&run_dir, &links, !tray_only) {
        Ok(Start::Primary(primary)) => Some(primary),
        Ok(Start::Forwarded) => {
            tracing::info!("Agent Superviser is already running; handed over to it");
            std::process::exit(0);
        }
        Ok(Start::Unreachable(e)) => {
            eprintln!("Agent Superviser is already running but didn't respond: {e:#}");
            std::process::exit(1);
        }
        Err(e) => {
            tracing::warn!("single-instance check skipped: {e:#}");
            None
        }
    }
}

fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();

    let tray_only = std::env::args().any(|a| a == "--tray-only");
    #[cfg(not(target_os = "macos"))]
    let single_instance = claim_single_instance(tray_only);
    let backend = Backend::new().expect("initializing Agent Superviser backend");

    // Stop model servers cleanly if killed via SIGTERM / SIGINT (e.g. Activity Monitor / Ctrl+C).
    #[cfg(unix)]
    {
        let sig_backend = backend.clone();
        backend.tokio.spawn(async move {
            use tokio::signal::unix::{SignalKind, signal};
            let (Ok(mut term), Ok(mut interrupt)) = (
                signal(SignalKind::terminate()),
                signal(SignalKind::interrupt()),
            ) else {
                return;
            };
            tokio::select! {
                _ = term.recv() => {}
                _ = interrupt.recv() => {}
            }
            sig_backend.shutdown_async().await;
            std::process::exit(0);
        });
    }

    let app = gpui_kit::application()
        .with_assets(gpui_kit::assets::AllAssets)
        .with_quit_mode(QuitMode::Explicit);
    // `superviser://` prompt links: register before `run` so a link that launches the app is kept.
    let (prompt_link_tx, prompt_links) = crate::prompt_link::open::register(&app);
    #[cfg(not(target_os = "macos"))]
    if let Some(primary) = single_instance {
        let tx = prompt_link_tx.clone();
        primary.serve(move |message| {
            let _ = tx.send(match message {
                superviser_core::single_instance::Message::Focus => crate::prompt_link::open::FOCUS.to_string(),
                superviser_core::single_instance::Message::Link(link) => link,
            });
        });
    }
    drop(prompt_link_tx);
    // Reopening the app (e.g. clicking the app icon from Spotlight/Finder/Dock) brings up
    // the primary window for the active mode.
    app.on_reopen(reopen_primary_window);
    app.run(move |cx| {
            set_app_display_name();
            gpui_kit::init(cx);
            crate::theme::load_theme_from_dir(&backend.app.paths.data);
            set_app_icon();
            apply_theme(None, cx);

            // Standard macOS keyboard shortcuts and window-scoped navigation bindings.
            cx.bind_keys(app_key_bindings());
            cx.on_action(|_: &Quit, cx| {
                cx.quit();
            });
            cx.on_action(|_: &CloseWindow, cx| {
                if let Some(handle) = cx.active_window() {
                    cx.defer(move |cx| {
                        let _ = handle.update(cx, |_, window, _| window.remove_window());
                    });
                }
            });
            cx.on_action(|_: &MinimizeWindow, cx| {
                if let Some(handle) = cx.active_window() {
                    cx.defer(move |cx| {
                        let _ = handle.update(cx, |_, window, _| window.minimize_window());
                    });
                }
            });
            cx.on_action(|_: &HideApp, cx| {
                cx.hide();
            });
            cx.on_action(|_: &OpenAboutAction, cx| {
                open_about(cx);
            });
            cx.on_action(|_: &OpenSettingsAction, cx| {
                toggle_settings_overlay(cx);
            });
            cx.on_action(|_: &OpenChatAction, cx| {
                open_chat(None, cx);
            });
            cx.on_action(|_: &OpenSetupAction, cx| {
                open_setup(cx);
            });
            cx.on_action(|_: &OpenAutomationsAction, cx| {
                crate::windows::open_automations(cx);
            });
            cx.on_action(|_: &OpenLearnAction, cx| {
                crate::windows::open_learn(cx);
            });
            cx.on_action(|_: &OpenLogsAction, cx| {
                open_settings(Some(crate::settings::SettingsTab::Logs), cx);
            });
            cx.on_action(|_: &SwitchModeAction, cx| {
                let next = cx.global::<AppGlobals>().backend.app.mode().other();
                switch_mode(next, true, cx);
            });

            apply_app_menus(backend.app.mode(), cx);

            let startup = launch_action(tray_only, backend.app.needs_setup(), backend.app.mode());
            let (tray, mut tray_rx) = match TrayController::new(&backend) {
                Ok((tray, rx)) => (Some(tray), Some(rx)),
                Err(e) => {
                    tracing::warn!("could not create menu bar tray icon: {e:#}");
                    (None, None)
                }
            };
            let has_tray = tray.is_some();

            // Start as menu-bar accessory only when launching tray-only AND a tray icon actually
            // exists; otherwise stay Regular and open a window so the app is never stranded headless.
            if startup == LaunchAction::TrayOnly && has_tray {
                cx.set_activation_policy(ActivationPolicy::Accessory);
            }

            cx.set_global(AppGlobals {
                backend: backend.clone(),
                tray,
                main_window: None,
                main_window_opening: false,
                main_window_waiters: Vec::new(),
                popout_windows: Vec::new(),
                setup: None,
                setup_opening: false,
                icon_refresh_gen: 0,
            });
            crate::memory_alert::start(&backend, cx);
            crate::native_notify::install(cx);
            crate::turn_notify::start(&backend, cx);
            crate::update_restart::start(&backend, cx);

            // Closing the last window hides the Dock icon while keeping the menu bar app alive.
            cx.on_window_closed(|cx, window_id| {
                on_window_closed(window_id, cx);
            })
            .detach();

            // Save conversations and stop model servers / VMs whenever the app quits (Cmd+Q or menu).
            let quit_backend = backend.clone();
            cx.on_app_quit(move |_cx| {
                let backend = quit_backend.clone();
                async move {
                    let (tx, rx) = tokio::sync::oneshot::channel();
                    std::thread::spawn(move || {
                        backend.shutdown();
                        let _ = tx.send(());
                    });
                    let _ = rx.await;
                }
            })
            .detach();

            // Refresh the macOS tray menu whenever backend state changes (coalescing rapid ProxyStats).
            let mut event_rx = backend.app.bus.subscribe_filtered(
                EventMask::STATUS
                    | EventMask::DISCOVERY
                    | EventMask::PROJECTS
                    | EventMask::JUDGE
                    | EventMask::KNOWLEDGE
                    | EventMask::SPEECH
                    | EventMask::MODE
                    | EventMask::GUARD
                    | EventMask::DOWNLOAD
                    | EventMask::PROXY_STATS
                    | EventMask::PR_WATCH
                    | EventMask::APP_UPDATE,
            );
            let tray_app = backend.app.clone();
            let tray_tokio = backend.tokio.handle().clone();
            cx.spawn(async move |cx| {
                let stats_throttle = std::sync::Arc::new(std::sync::Mutex::new((
                    std::time::Instant::now()
                        .checked_sub(std::time::Duration::from_secs(2))
                        .unwrap_or_else(std::time::Instant::now),
                    false,
                )));
                let mut active_downloads: std::collections::HashMap<String, (u64, u64)> =
                    std::collections::HashMap::new();
                let tray_update_key = |app: &superviser_backend::App| {
                    (
                        app.available_app_update().map(|r| r.version),
                        crate::tray::staged_update_version(app),
                    )
                };
                let mut last_tray_update_version = tray_update_key(&tray_app);
                while let Some(event) = event_rx.recv().await {
                    if let AppEvent::Download(dl) = event.as_ref() {
                        if dl.finished || dl.error.is_some() || dl.paused {
                            active_downloads.remove(&dl.id);
                        } else if dl.total > 0 {
                            active_downloads.insert(dl.id.clone(), (dl.done, dl.total));
                        }
                        let dock_frac = if active_downloads.is_empty() {
                            None
                        } else {
                            let done_sum: u64 = active_downloads.values().map(|(d, _)| *d).sum();
                            let total_sum: u64 = active_downloads.values().map(|(_, t)| *t).sum();
                            (total_sum > 0).then(|| (done_sum as f64 / total_sum as f64).clamp(0.0, 1.0))
                        };
                        cx.update(|_| {
                            crate::windows::set_dock_progress(dock_frac);
                        });
                    }
                    if let AppEvent::Mode(mode) = *event {
                        cx.update(|cx| {
                            apply_app_menus(mode, cx);
                            cx.global::<AppGlobals>().refresh_tray();
                        });
                        continue;
                    }
                    let refresh = match event.as_ref() {
                        AppEvent::Status(_)
                        | AppEvent::Discovery
                        | AppEvent::Projects
                        | AppEvent::Judge
                        | AppEvent::Knowledge
                        | AppEvent::Speech
                        | AppEvent::Mode(_) => true,
                        AppEvent::AppUpdate => {
                            // Only rebuild the native tray menu when the tray-visible available
                            // or downloaded update version changes, not on every 120 ms download
                            // progress tick.
                            let next = tray_update_key(&tray_app);
                            if next != last_tray_update_version {
                                last_tray_update_version = next;
                                true
                            } else {
                                false
                            }
                        }
                        AppEvent::GuardCall(ev) => {
                            matches!(ev.verdict, Verdict::Blocked | Verdict::Flagged)
                        }
                        AppEvent::Download(dl) => dl.finished || dl.error.is_some(),
                        AppEvent::ProxyStats => {
                            if tray_app.mode() == AppMode::Server {
                                let now = std::time::Instant::now();
                                let mut state = stats_throttle.lock().unwrap_or_else(|e| e.into_inner());
                                if state.0.elapsed() >= std::time::Duration::from_millis(1500) {
                                    state.0 = now;
                                    state.1 = false;
                                    true
                                } else {
                                    if !state.1 {
                                        state.1 = true;
                                        let (tx, delayed_rx) = tokio::sync::oneshot::channel();
                                        tray_tokio.spawn(async move {
                                            tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
                                            let _ = tx.send(());
                                        });
                                        let throttle_cb = stats_throttle.clone();
                                        let app_cb = tray_app.clone();
                                        cx.spawn(async move |cx| {
                                            if delayed_rx.await.is_ok() {
                                                {
                                                    let mut st = throttle_cb.lock().unwrap_or_else(|e| e.into_inner());
                                                    st.0 = std::time::Instant::now();
                                                    st.1 = false;
                                                }
                                                if app_cb.mode() == AppMode::Server {
                                                    cx.update(|cx| {
                                                        cx.global::<AppGlobals>().refresh_tray();
                                                    });
                                                }
                                            }
                                        })
                                        .detach();
                                    }
                                    false
                                }
                            } else {
                                false
                            }
                        }
                        AppEvent::PrWatch(superviser_backend::PrWatchEvent::Notification {
                            project_id,
                            session_id,
                            target_session_id,
                            pr_number,
                            title,
                            body,
                            is_error,
                            ..
                        }) => {
                            // When no window is open (app minimized/closed to tray), dispatch the
                            // opt-in OS notification directly here; when a window is open,
                            // ChatWindow handles focus & active-thread checks without duplicating.
                            let (sys_enabled, when_unfocused) = {
                                let s = tray_app.settings.lock().unwrap_or_else(|e| e.into_inner());
                                (s.pr_system_notifications, s.pr_notify_when_unfocused)
                            };
                            if sys_enabled && when_unfocused {
                                let title = title.clone();
                                let body = body.clone();
                                let pr_number = *pr_number;
                                let is_error = *is_error;
                                let target = superviser_backend::notify::NotifyTarget {
                                    project_id: Some(project_id.clone()),
                                    session_id: target_session_id
                                        .clone()
                                        .filter(|t| !t.is_empty())
                                        .unwrap_or_else(|| session_id.clone()),
                                };
                                cx.update(|cx| {
                                    if cx.windows().is_empty() {
                                        superviser_backend::notify::send_system_notification_to(
                                            &title,
                                            Some(&format!("PR #{pr_number}")),
                                            &body,
                                            is_error,
                                            Some(target),
                                        );
                                    }
                                });
                            }
                            false
                        }
                        AppEvent::VoiceAssistant(
                            superviser_backend::VoiceAssistantEvent::StateChanged { .. }
                            | superviser_backend::VoiceAssistantEvent::Starting { .. },
                        ) => true,
                        AppEvent::VoiceAssistant(_) => false,
                        AppEvent::LoadProgress { .. }
                        | AppEvent::Providers
                        | AppEvent::Reasoning
                        | AppEvent::Acp(_)
                        | AppEvent::Chat(_)
                        | AppEvent::Subagent(_)
                        | AppEvent::PrWatch(_)
                        | AppEvent::Docs
                        | AppEvent::ProjectApp(_)
                        | AppEvent::Thread(_)
                        | AppEvent::LimitPause(_)
                        | AppEvent::Peers
                        | AppEvent::Automations => false,
                    };
                    if refresh {
                        cx.update(|cx| {
                            cx.global::<AppGlobals>().refresh_tray();
                        });
                    }
                }
            })
            .detach();

            // Handle macOS menu bar item clicks on GPUI's foreground executor.
            if let Some(mut rx) = tray_rx.take() {
                cx.spawn(async move |cx| {
                    while let Some(action) = rx.recv().await {
                        cx.update(|cx| match action {
                            TrayAction::OpenChat(project) => open_chat(project, cx),
                            TrayAction::OpenSettings(tab) => open_settings(tab, cx),
                            TrayAction::OpenAutomations => crate::windows::open_automations(cx),
                            TrayAction::ToggleBroadcast => crate::broadcast::set(!crate::broadcast::on(), cx),
                            TrayAction::OpenSetup => open_setup(cx),
                            TrayAction::OpenAbout => open_about(cx),
                            TrayAction::CopyApiUrl => {
                                let backend = cx.global::<AppGlobals>().backend.clone();
                                if let Some(url) = backend.app.guard_url() {
                                    cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(url));
                                }
                            }
                            TrayAction::ChooseProjectFolder => {
                                choose_project_folder("Choose a project folder", true, cx);
                            }
                            TrayAction::SwitchMode(mode) => {
                                switch_mode(mode, true, cx);
                            }
                            TrayAction::ToggleModel(model_id) => {
                                let backend = cx.global::<AppGlobals>().backend.clone();
                                if backend.app.loading_or_loaded(&model_id) {
                                    backend.spawn_unload_model(Some(model_id));
                                } else {
                                    let unload = match backend.app.room_for(&model_id) {
                                        Ok(room) => room.unload,
                                        Err(e) => {
                                            let msg = format!("Cannot load model: {e:#}");
                                            tracing::warn!("cannot load {model_id}: {e:#}");
                                            crate::windows::open_settings_with_notice(
                                                crate::settings::SettingsTab::Models,
                                                msg,
                                                true,
                                                cx,
                                            );
                                            return;
                                        }
                                    };
                                    let rx = backend.load_model(model_id.clone(), unload);
                                    cx.spawn(async move |cx| {
                                        if let Ok(Err(err)) = rx.await {
                                            tracing::warn!("loading {model_id} from tray failed: {err}");
                                            cx.update(|cx| {
                                                crate::windows::open_settings_with_notice(
                                                    crate::settings::SettingsTab::Models,
                                                    format!("Failed to load model: {err}"),
                                                    true,
                                                    cx,
                                                );
                                            });
                                        }
                                    })
                                    .detach();
                                }
                            }
                            TrayAction::UnloadAll => {
                                let backend = cx.global::<AppGlobals>().backend.clone();
                                backend.spawn_unload_model(None);
                            }
                            TrayAction::UnloadForMemory(model_id) => {
                                let backend = cx.global::<AppGlobals>().backend.clone();
                                crate::memory_alert::free_memory(
                                    &backend,
                                    superviser_backend::memory_watch::MemoryAction::Unload {
                                        model_id,
                                    },
                                    cx,
                                );
                            }
                            TrayAction::StopServer => {
                                let backend = cx.global::<AppGlobals>().backend.clone();
                                backend.spawn_stop_server();
                            }
                            TrayAction::StartServer => {
                                let backend = cx.global::<AppGlobals>().backend.clone();
                                backend.spawn_start_server();
                            }
                            TrayAction::StopVoiceLive => {
                                let backend = cx.global::<AppGlobals>().backend.clone();
                                backend.app.speech.stop_voice_assistant();
                                backend.app.omni.stop();
                            }
                            TrayAction::StopMeeting => {
                                let backend = cx.global::<AppGlobals>().backend.clone();
                                let rx = backend.stop_meeting();
                                cx.spawn(async move |cx| {
                                    let err_msg = match rx.await {
                                        Ok(Ok(_)) => None,
                                        Ok(Err(err)) => {
                                            tracing::warn!("failed to stop meeting from tray: {err}");
                                            Some(format!("Could not stop meeting: {err}"))
                                        }
                                        Err(_) => {
                                            tracing::warn!("stop meeting task from tray ended unexpectedly");
                                            Some("Could not stop meeting: background task ended unexpectedly.".into())
                                        }
                                    };
                                    if let Some(msg) = err_msg {
                                        cx.update(|cx| {
                                            crate::windows::open_settings_with_notice(
                                                crate::settings::SettingsTab::Speech,
                                                msg,
                                                true,
                                                cx,
                                            );
                                        });
                                    }
                                })
                                .detach();
                            }
                            TrayAction::RestartToUpdate => {
                                let backend = cx.global::<AppGlobals>().backend.clone();
                                let staged = match backend.app.app_update_status() {
                                    superviser_core::app_update::AppUpdateStatus::ReadyToInstall(
                                        staged,
                                    ) => Some(staged),
                                    _ => None,
                                };
                                match staged.map(|s| {
                                    superviser_core::app_update::launch_staged_update_and_relaunch(&s)
                                }) {
                                    Some(Ok(())) => cx.quit(),
                                    Some(Err(e)) => {
                                        tracing::warn!("installing update from tray failed: {e:#}");
                                        open_about(cx);
                                    }
                                    None => open_about(cx),
                                }
                            }
                            TrayAction::Quit => {
                                cx.quit();
                            }
                        });
                    }
                })
                .detach();
            }

            // Open the first window from a task rather than inline: on Linux, a `cx.defer` queued
            // from the launch callback (as `open_setup` and friends do) never ran, so no window
            // ever opened.
            cx.spawn(async move |cx| cx.update(|cx| match startup {
                LaunchAction::Setup => open_setup(cx),
                LaunchAction::Chat => open_chat_now(None, cx),
                LaunchAction::TrayOnly => {
                    if !has_tray {
                        if backend.app.mode() == AppMode::Server {
                            open_settings(None, cx);
                        } else {
                            open_chat_now(None, cx);
                        }
                    }
                }
            }))
            .detach();

            // Prompt links queued before launch are handled after the first window starts opening.
            crate::prompt_link::open::listen(prompt_links, cx);
        });
}

fn app_key_bindings() -> Vec<KeyBinding> {
    vec![
        KeyBinding::new("cmd-q", Quit, None),
        KeyBinding::new("cmd-w", CloseWindow, None),
        KeyBinding::new("cmd-m", MinimizeWindow, None),
        KeyBinding::new("cmd-h", HideApp, None),
        KeyBinding::new("cmd-,", OpenSettingsAction, None),
        KeyBinding::new("cmd-shift-t", OpenAutomationsAction, None),
        KeyBinding::new("cmd-alt-l", OpenLearnAction, None),
        // Chat window shortcuts (include `ChatWindow > Input` overrides where `Input` would shadow)
        KeyBinding::new("cmd-k", OpenCommandPalette, Some("ChatWindow")),
        KeyBinding::new("cmd-k", OpenCommandPalette, Some("ChatWindow > Input")),
        KeyBinding::new("cmd-n", NewChat, Some("ChatWindow")),
        KeyBinding::new("cmd-n", NewChat, Some("ChatWindow > Input")),
        KeyBinding::new("cmd-shift-n", NewChatInCurrentProject, Some("ChatWindow")),
        KeyBinding::new("cmd-shift-n", NewChatInCurrentProject, Some("ChatWindow > Input")),
        KeyBinding::new("cmd-b", ToggleSidebar, Some("ChatWindow")),
        KeyBinding::new("cmd-b", ToggleSidebar, Some("ChatWindow > Input")),
        KeyBinding::new("cmd-i", ToggleInfoPanel, Some("ChatWindow")),
        KeyBinding::new("cmd-i", ToggleInfoPanel, Some("ChatWindow > Input")),
        KeyBinding::new("cmd-o", ToggleFilesViewer, Some("ChatWindow")),
        KeyBinding::new("cmd-o", ToggleFilesViewer, Some("ChatWindow > Input")),
        KeyBinding::new("cmd-j", ToggleTerminal, Some("ChatWindow")),
        KeyBinding::new("cmd-j", ToggleTerminal, Some("ChatWindow > Input")),
        KeyBinding::new("cmd-\\", ToggleSplitThread, Some("ChatWindow")),
        KeyBinding::new("cmd-\\", ToggleSplitThread, Some("ChatWindow > Input")),
        KeyBinding::new("cmd-shift-j", ToggleDeskDrawer, Some("ChatWindow")),
        KeyBinding::new("cmd-shift-j", ToggleDeskDrawer, Some("ChatWindow > Input")),
        KeyBinding::new("cmd-shift-c", CopyLastReply, Some("ChatWindow")),
        KeyBinding::new("cmd-shift-c", CopyLastReply, Some("ChatWindow > Input")),
        KeyBinding::new("cmd-shift-u", RenameActiveChat, Some("ChatWindow")),
        KeyBinding::new("cmd-shift-u", RenameActiveChat, Some("ChatWindow > Input")),
        KeyBinding::new("cmd-shift-o", AddProject, Some("ChatWindow")),
        KeyBinding::new("cmd-shift-o", AddProject, Some("ChatWindow > Input")),
        KeyBinding::new("cmd-shift-i", AttachImage, Some("ChatWindow")),
        KeyBinding::new("cmd-shift-i", AttachImage, Some("ChatWindow > Input")),
        KeyBinding::new("cmd-shift-v", ToggleDictation, Some("ChatWindow")),
        KeyBinding::new("cmd-shift-v", ToggleDictation, Some("ChatWindow > Input")),
        KeyBinding::new("cmd-shift-l", ToggleVoiceLive, Some("ChatWindow")),
        KeyBinding::new("cmd-shift-l", ToggleVoiceLive, Some("ChatWindow > Input")),
        KeyBinding::new("cmd-y", ConfirmVoiceUtterance, Some("ChatWindow")),
        KeyBinding::new("cmd-y", ConfirmVoiceUtterance, Some("ChatWindow > Input")),
        KeyBinding::new("cmd-f", FocusChatSearch, Some("ChatWindow")),
        KeyBinding::new("cmd-f", FocusChatSearch, Some("ChatWindow > Input")),
        KeyBinding::new("cmd-l", FocusComposer, Some("ChatWindow")),
        KeyBinding::new("cmd-l", FocusComposer, Some("ChatWindow > Input")),
        KeyBinding::new("cmd-alt-up", PrevChat, Some("ChatWindow")),
        KeyBinding::new("cmd-alt-up", PrevChat, Some("ChatWindow > Input")),
        KeyBinding::new("cmd-[", PrevChat, Some("ChatWindow")),
        KeyBinding::new("cmd-[", PrevChat, Some("ChatWindow > Input")),
        KeyBinding::new("cmd-alt-down", NextChat, Some("ChatWindow")),
        KeyBinding::new("cmd-alt-down", NextChat, Some("ChatWindow > Input")),
        KeyBinding::new("cmd-]", NextChat, Some("ChatWindow")),
        KeyBinding::new("cmd-]", NextChat, Some("ChatWindow > Input")),
        KeyBinding::new("cmd-1", JumpToThread1, Some("ChatWindow")),
        KeyBinding::new("cmd-1", JumpToThread1, Some("ChatWindow > Input")),
        KeyBinding::new("cmd-2", JumpToThread2, Some("ChatWindow")),
        KeyBinding::new("cmd-2", JumpToThread2, Some("ChatWindow > Input")),
        KeyBinding::new("cmd-3", JumpToThread3, Some("ChatWindow")),
        KeyBinding::new("cmd-3", JumpToThread3, Some("ChatWindow > Input")),
        KeyBinding::new("cmd-4", JumpToThread4, Some("ChatWindow")),
        KeyBinding::new("cmd-4", JumpToThread4, Some("ChatWindow > Input")),
        KeyBinding::new("cmd-5", JumpToThread5, Some("ChatWindow")),
        KeyBinding::new("cmd-5", JumpToThread5, Some("ChatWindow > Input")),
        KeyBinding::new("cmd-6", JumpToThread6, Some("ChatWindow")),
        KeyBinding::new("cmd-6", JumpToThread6, Some("ChatWindow > Input")),
        KeyBinding::new("cmd-7", JumpToThread7, Some("ChatWindow")),
        KeyBinding::new("cmd-7", JumpToThread7, Some("ChatWindow > Input")),
        KeyBinding::new("cmd-8", JumpToThread8, Some("ChatWindow")),
        KeyBinding::new("cmd-8", JumpToThread8, Some("ChatWindow > Input")),
        KeyBinding::new("cmd-9", JumpToThread9, Some("ChatWindow")),
        KeyBinding::new("cmd-9", JumpToThread9, Some("ChatWindow > Input")),
        KeyBinding::new("cmd-shift-p", FocusProjectPicker, Some("ChatWindow")),
        KeyBinding::new("cmd-shift-p", FocusProjectPicker, Some("ChatWindow > Input")),
        KeyBinding::new("cmd-shift-m", FocusModelPicker, Some("ChatWindow")),
        KeyBinding::new("cmd-shift-m", FocusModelPicker, Some("ChatWindow > Input")),
        KeyBinding::new("cmd-shift-r", FocusReasoningPicker, Some("ChatWindow")),
        KeyBinding::new("cmd-shift-r", FocusReasoningPicker, Some("ChatWindow > Input")),
        KeyBinding::new("cmd-shift-a", ArchiveActiveChat, Some("ChatWindow")),
        KeyBinding::new("cmd-shift-g", ToggleGitCommit, Some("ChatWindow")),
        KeyBinding::new("cmd-shift-g", ToggleGitCommit, Some("ChatWindow > Input")),
        KeyBinding::new("cmd-.", StopGeneration, Some("ChatWindow")),
        KeyBinding::new("cmd-.", StopGeneration, Some("ChatWindow > Input")),
        KeyBinding::new("cmd-/", ToggleShortcutsHelp, Some("ChatWindow")),
        KeyBinding::new("cmd-/", ToggleShortcutsHelp, Some("ChatWindow > Input")),
        KeyBinding::new("escape", Dismiss, Some("ChatWindow")),
        // Settings / Server window shortcuts
        KeyBinding::new("cmd-1", SelectTab1, Some("SettingsWindow")),
        KeyBinding::new("cmd-2", SelectTab2, Some("SettingsWindow")),
        KeyBinding::new("cmd-3", SelectTab3, Some("SettingsWindow")),
        KeyBinding::new("cmd-4", SelectTab4, Some("SettingsWindow")),
        KeyBinding::new("cmd-5", SelectTab5, Some("SettingsWindow")),
        KeyBinding::new("cmd-6", SelectTab6, Some("SettingsWindow")),
        KeyBinding::new("cmd-7", SelectTab7, Some("SettingsWindow")),
        KeyBinding::new("cmd-8", SelectTab8, Some("SettingsWindow")),
        KeyBinding::new("cmd-9", SelectTab9, Some("SettingsWindow")),
        KeyBinding::new("cmd-shift-[", PrevTab, Some("SettingsWindow")),
        KeyBinding::new("ctrl-shift-tab", PrevTab, Some("SettingsWindow")),
        KeyBinding::new("cmd-shift-]", NextTab, Some("SettingsWindow")),
        KeyBinding::new("ctrl-tab", NextTab, Some("SettingsWindow")),
        KeyBinding::new("cmd-f", FocusSearch, Some("SettingsWindow")),
        KeyBinding::new("cmd-f", FocusSearch, Some("SettingsWindow > Input")),
        KeyBinding::new("cmd-/", ToggleShortcutsHelp, Some("SettingsWindow")),
        KeyBinding::new("cmd-/", ToggleShortcutsHelp, Some("SettingsWindow > Input")),
        KeyBinding::new("escape", Dismiss, Some("SettingsWindow")),
        // Learn view shortcuts
        KeyBinding::new("cmd-1", SelectTab1, Some("LearnWindow")),
        KeyBinding::new("cmd-2", SelectTab2, Some("LearnWindow")),
        KeyBinding::new("cmd-f", FocusSearch, Some("LearnWindow")),
        KeyBinding::new("cmd-f", FocusSearch, Some("LearnWindow > Input")),
        KeyBinding::new("escape", Dismiss, Some("LearnWindow")),
        // Automations view shortcuts
        KeyBinding::new("cmd-f", FocusSearch, Some("AutomationsWindow")),
        KeyBinding::new("cmd-f", FocusSearch, Some("AutomationsWindow > Input")),
        KeyBinding::new("escape", Dismiss, Some("AutomationsWindow")),
        // Setup window shortcuts
        KeyBinding::new("cmd-1", SelectStep1, Some("SetupWindow")),
        KeyBinding::new("cmd-2", SelectStep2, Some("SetupWindow")),
        KeyBinding::new("cmd-3", SelectStep3, Some("SetupWindow")),
        KeyBinding::new("cmd-4", SelectStep4, Some("SetupWindow")),
        KeyBinding::new("cmd-[", PrevStep, Some("SetupWindow")),
        KeyBinding::new("cmd-[", PrevStep, Some("SetupWindow > Input")),
        KeyBinding::new("alt-left", PrevStep, Some("SetupWindow")),
        KeyBinding::new("cmd-]", NextStep, Some("SetupWindow")),
        KeyBinding::new("cmd-]", NextStep, Some("SetupWindow > Input")),
        KeyBinding::new("alt-right", NextStep, Some("SetupWindow")),
        KeyBinding::new("escape", Dismiss, Some("SetupWindow")),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_app_key_bindings_parse_cleanly() {
        let bindings = app_key_bindings();
        assert!(!bindings.is_empty());

        let pred = gpui_kit::KeyBindingContextPredicate::parse("ChatWindow > Input")
            .expect("valid descendant key context predicate");
        let mut chat_ctx = gpui_kit::KeyContext::default();
        chat_ctx.add("ChatWindow");
        let mut settings_ctx = gpui_kit::KeyContext::default();
        settings_ctx.add("SettingsWindow");
        let mut input_ctx = gpui_kit::KeyContext::default();
        input_ctx.add("Input");
        assert!(pred.eval(&[chat_ctx, input_ctx.clone()]));
        assert!(!pred.eval(&[settings_ctx, input_ctx]));
    }

    #[test]
    fn startup_action_respects_first_launch_and_mode() {
        // First launch always opens setup regardless of mode (unless --tray-only).
        assert_eq!(launch_action(false, true, AppMode::Chat), LaunchAction::Setup);
        assert_eq!(launch_action(false, true, AppMode::Server), LaunchAction::Setup);

        // Sequential launches: Chat always opens the chat window; Server defaults to tray only.
        assert_eq!(launch_action(false, false, AppMode::Chat), LaunchAction::Chat);
        assert_eq!(launch_action(false, false, AppMode::Server), LaunchAction::TrayOnly);

        // Explicit --tray-only overrides everything.
        assert_eq!(launch_action(true, true, AppMode::Chat), LaunchAction::TrayOnly);
        assert_eq!(launch_action(true, false, AppMode::Chat), LaunchAction::TrayOnly);
        assert_eq!(launch_action(true, false, AppMode::Server), LaunchAction::TrayOnly);
    }
}
