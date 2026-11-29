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

mod backend;
mod chat;
mod main_window;
mod settings;
mod setup;
mod theme;
mod tray;
mod windows;

use gpui_kit::{ActivationPolicy, KeyBinding, Menu, MenuItem, QuitMode};
use superviser_backend::{AppEvent, AppMode};
use superviser_guard::Verdict;

use crate::backend::Backend;
use crate::theme::apply_theme;
use crate::tray::{TrayAction, TrayController};
use crate::windows::{
    AppGlobals, choose_project_folder, on_window_closed, open_chat, open_settings, open_setup,
    set_app_icon, switch_mode, toggle_settings_overlay,
};

gpui_kit::actions!(
    superviser,
    [
        Quit,
        CloseWindow,
        MinimizeWindow,
        HideApp,
        OpenSettingsAction,
        OpenChatAction,
        SwitchModeAction,
        NewChat,
        AddProject,
        AttachImage,
        FocusChatSearch,
        FocusComposer,
        PrevChat,
        NextChat,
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
            MenuItem::action(
                match mode {
                    AppMode::Chat => "Settings…",
                    AppMode::Server => "Server Window…",
                },
                OpenSettingsAction,
            ),
            MenuItem::action(
                match mode {
                    AppMode::Chat => "Switch to Server Mode",
                    AppMode::Server => "Switch to Chat Mode",
                },
                SwitchModeAction,
            ),
            MenuItem::separator(),
            MenuItem::action("Hide Agent Superviser", HideApp),
            MenuItem::separator(),
            MenuItem::action("Quit Agent Superviser", Quit),
        ],
    }];

    match mode {
        AppMode::Chat => {
            menus.push(Menu {
                name: "File".into(),
                disabled: false,
                items: vec![
                    MenuItem::action("New Chat", NewChat),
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
                    MenuItem::action("Focus Composer", FocusComposer),
                    MenuItem::separator(),
                    MenuItem::action("Previous Chat", PrevChat),
                    MenuItem::action("Next Chat", NextChat),
                    MenuItem::separator(),
                    MenuItem::action("Switch Project", FocusProjectPicker),
                    MenuItem::action("Switch Model", FocusModelPicker),
                    MenuItem::action("Switch Reasoning", FocusReasoningPicker),
                    MenuItem::separator(),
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
            MenuItem::action("Keyboard Shortcuts", ToggleShortcutsHelp),
        ],
    });

    cx.set_menus(menus);
}

fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();

    let tray_only = std::env::args().any(|a| a == "--tray-only");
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
            sig_backend.app.shutdown_async().await;
            std::process::exit(0);
        });
    }

    gpui_kit::application()
        .with_assets(gpui_kit::assets::AllAssets)
        .with_quit_mode(QuitMode::Explicit)
        .run(move |cx| {
            gpui_kit::init(cx);
            set_app_icon();
            apply_theme(None, cx);

            // Standard macOS keyboard shortcuts and window-scoped navigation bindings.
            cx.bind_keys([
                KeyBinding::new("cmd-q", Quit, None),
                KeyBinding::new("cmd-w", CloseWindow, None),
                KeyBinding::new("cmd-m", MinimizeWindow, None),
                KeyBinding::new("cmd-h", HideApp, None),
                KeyBinding::new("cmd-,", OpenSettingsAction, None),
                KeyBinding::new("cmd-n", OpenChatAction, None),
                // Chat window shortcuts
                KeyBinding::new("cmd-n", NewChat, Some("ChatWindow")),
                KeyBinding::new("cmd-shift-o", AddProject, Some("ChatWindow")),
                KeyBinding::new("cmd-shift-i", AttachImage, Some("ChatWindow")),
                KeyBinding::new("cmd-f", FocusChatSearch, Some("ChatWindow")),
                KeyBinding::new("cmd-l", FocusComposer, Some("ChatWindow")),
                KeyBinding::new("cmd-k", FocusComposer, Some("ChatWindow")),
                KeyBinding::new("cmd-alt-up", PrevChat, Some("ChatWindow")),
                KeyBinding::new("cmd-[", PrevChat, Some("ChatWindow")),
                KeyBinding::new("cmd-alt-down", NextChat, Some("ChatWindow")),
                KeyBinding::new("cmd-]", NextChat, Some("ChatWindow")),
                KeyBinding::new("cmd-shift-p", FocusProjectPicker, Some("ChatWindow")),
                KeyBinding::new("cmd-shift-m", FocusModelPicker, Some("ChatWindow")),
                KeyBinding::new("cmd-shift-r", FocusReasoningPicker, Some("ChatWindow")),
                KeyBinding::new("cmd-shift-a", ArchiveActiveChat, Some("ChatWindow")),
                KeyBinding::new("cmd-shift-g", ToggleGitCommit, Some("ChatWindow")),
                KeyBinding::new("cmd-.", StopGeneration, Some("ChatWindow")),
                KeyBinding::new("cmd-/", ToggleShortcutsHelp, Some("ChatWindow")),
                KeyBinding::new("escape", Dismiss, Some("ChatWindow")),
                // Settings / Server window shortcuts
                KeyBinding::new("cmd-1", SelectTab1, Some("SettingsWindow")),
                KeyBinding::new("cmd-2", SelectTab2, Some("SettingsWindow")),
                KeyBinding::new("cmd-3", SelectTab3, Some("SettingsWindow")),
                KeyBinding::new("cmd-4", SelectTab4, Some("SettingsWindow")),
                KeyBinding::new("cmd-shift-[", PrevTab, Some("SettingsWindow")),
                KeyBinding::new("ctrl-shift-tab", PrevTab, Some("SettingsWindow")),
                KeyBinding::new("cmd-shift-]", NextTab, Some("SettingsWindow")),
                KeyBinding::new("ctrl-tab", NextTab, Some("SettingsWindow")),
                KeyBinding::new("cmd-f", FocusSearch, Some("SettingsWindow")),
                KeyBinding::new("cmd-/", ToggleShortcutsHelp, Some("SettingsWindow")),
                KeyBinding::new("escape", Dismiss, Some("SettingsWindow")),
                // Setup window shortcuts
                KeyBinding::new("cmd-1", SelectStep1, Some("SetupWindow")),
                KeyBinding::new("cmd-2", SelectStep2, Some("SetupWindow")),
                KeyBinding::new("cmd-3", SelectStep3, Some("SetupWindow")),
                KeyBinding::new("cmd-4", SelectStep4, Some("SetupWindow")),
                KeyBinding::new("cmd-[", PrevStep, Some("SetupWindow")),
                KeyBinding::new("alt-left", PrevStep, Some("SetupWindow")),
                KeyBinding::new("cmd-]", NextStep, Some("SetupWindow")),
                KeyBinding::new("alt-right", NextStep, Some("SetupWindow")),
                KeyBinding::new("escape", Dismiss, Some("SetupWindow")),
            ]);
            cx.on_action(|_: &Quit, cx| {
                cx.quit();
            });
            cx.on_action(|_: &CloseWindow, cx| {
                if let Some(handle) = cx.active_window() {
                    let _ = handle.update(cx, |_, window, _| window.remove_window());
                }
            });
            cx.on_action(|_: &MinimizeWindow, cx| {
                if let Some(handle) = cx.active_window() {
                    let _ = handle.update(cx, |_, window, _| window.minimize_window());
                }
            });
            cx.on_action(|_: &HideApp, cx| {
                cx.hide();
            });
            cx.on_action(|_: &OpenSettingsAction, cx| {
                toggle_settings_overlay(cx);
            });
            cx.on_action(|_: &OpenChatAction, cx| {
                open_chat(None, cx);
            });
            cx.on_action(|_: &SwitchModeAction, cx| {
                let next = cx.global::<AppGlobals>().backend.app.mode().other();
                switch_mode(next, true, cx);
            });

            apply_app_menus(backend.app.mode(), cx);

            // Only start as menu-bar accessory when launched with `--tray-only`;
            // otherwise stay Regular from the start so the Dock tile isn't torn down and recreated.
            if tray_only {
                cx.set_activation_policy(ActivationPolicy::Accessory);
            }

            let (tray, mut tray_rx) = match TrayController::new(&backend) {
                Ok((tray, rx)) => (Some(tray), Some(rx)),
                Err(e) => {
                    tracing::warn!("could not create menu bar tray icon: {e:#}");
                    (None, None)
                }
            };

            cx.set_global(AppGlobals {
                backend: backend.clone(),
                tray,
                main_window: None,
                setup: None,
            });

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

            // Refresh the macOS tray menu whenever backend state changes.
            let mut event_rx = backend.app.bus.subscribe();
            cx.spawn(async move |cx| {
                while let Some(event) = event_rx.recv().await {
                    match &event {
                        AppEvent::Mode(mode) => {
                            let mode = *mode;
                            cx.update(|cx| {
                                apply_app_menus(mode, cx);
                                cx.global::<AppGlobals>().refresh_tray();
                            });
                            continue;
                        }
                        _ => {}
                    }
                    let refresh = match &event {
                        AppEvent::Status(_)
                        | AppEvent::Discovery
                        | AppEvent::Projects
                        | AppEvent::Judge
                        | AppEvent::Mode(_) => true,
                        AppEvent::GuardCall(ev) => {
                            matches!(ev.verdict, Verdict::Blocked | Verdict::Flagged)
                        }
                        AppEvent::Download(dl) => dl.finished || dl.error.is_some(),
                        AppEvent::LoadProgress { .. }
                        | AppEvent::Reasoning
                        | AppEvent::Acp(_)
                        | AppEvent::Chat(_)
                        | AppEvent::Subagent(_) => false,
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
                            TrayAction::OpenSetup => open_setup(cx),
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
                                            tracing::warn!("cannot load {model_id}: {e:#}");
                                            return;
                                        }
                                    };
                                    backend.spawn_load_model(model_id, unload);
                                }
                            }
                            TrayAction::UnloadAll => {
                                let backend = cx.global::<AppGlobals>().backend.clone();
                                backend.spawn_unload_model(None);
                            }
                            TrayAction::Quit => {
                                cx.quit();
                            }
                        });
                    }
                })
                .detach();
            }

            if !tray_only {
                if backend.app.needs_setup() {
                    open_setup(cx);
                } else {
                    match backend.app.mode() {
                        AppMode::Chat => open_chat(None, cx),
                        AppMode::Server => open_settings(None, cx),
                    }
                }
            }
        });
}
