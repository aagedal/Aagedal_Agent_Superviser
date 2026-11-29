//! Window manager, macOS Dock ActivationPolicy toggling, and shared GPUI global state.

use std::path::PathBuf;
use std::sync::Arc;

use gpui_kit::component::TitleBar;
use gpui_kit::{
    ActivationPolicy, AnyWindowHandle, App, AppContext, Bounds, Entity, Global, PathPromptOptions,
    WindowBounds, WindowId, WindowOptions, point, px, size,
};
use superviser_backend::AppMode;

use crate::backend::Backend;
use crate::main_window::MainWindow;
use crate::settings::SettingsTab;
use crate::setup::SetupWindow;
use crate::theme::apply_theme;
use crate::tray::TrayController;

pub struct AppGlobals {
    pub backend: Arc<Backend>,
    pub tray: Option<TrayController>,
    pub main_window: Option<(AnyWindowHandle, Entity<MainWindow>)>,
    pub setup: Option<(AnyWindowHandle, Entity<SetupWindow>)>,
}

impl Global for AppGlobals {}

impl AppGlobals {
    pub fn refresh_tray(&self) {
        if let Some(tray) = &self.tray {
            tray.refresh(&self.backend.app);
        }
    }
}

pub fn main_window_title(mode: AppMode) -> &'static str {
    match mode {
        AppMode::Chat => "Agent Superviser",
        AppMode::Server => "Agent Superviser — Server",
    }
}

/// Switches between integrated Chat mode and standalone Server mode, updating menus, tray,
/// the unified main window, and persisted settings.
pub fn switch_mode(mode: AppMode, open_primary: bool, cx: &mut App) {
    let backend = cx.global::<AppGlobals>().backend.clone();
    if let Err(e) = backend.app.set_mode(mode) {
        tracing::warn!("saving app mode: {e:#}");
    }
    crate::apply_app_menus(mode, cx);
    cx.global::<AppGlobals>().refresh_tray();

    cx.defer(move |cx| {
        let server_tab = if backend.app.installed().is_empty() {
            SettingsTab::Models
        } else {
            SettingsTab::Connect
        };

        if let Some((handle, entity)) = cx.global::<AppGlobals>().main_window.clone() {
            let tab = (mode == AppMode::Server).then_some(server_tab);
            let ok = handle.update(cx, |_, window, cx| {
                entity.update(cx, |view, cx| view.on_mode_changed(mode, tab, window, cx));
                if open_primary {
                    window.activate_window();
                }
            });
            if ok.is_ok() {
                if open_primary {
                    activate_regular(cx);
                }
                return;
            }
        }

        if open_primary {
            match mode {
                AppMode::Chat => open_chat(None, cx),
                AppMode::Server => open_settings(Some(server_tab), cx),
            }
        }
    });
}

/// Sets the macOS Dock tile and app-switcher (`⌘Tab`) icon from the bundled `app-gpui/icons/icon.png`
/// so the icon appears both inside `.app` bundles and when launched directly via `cargo run` or
/// a standalone binary.
#[cfg(target_os = "macos")]
pub fn set_app_icon() {
    use objc2::AnyThread;
    use objc2_app_kit::{NSApplication, NSImage, NSImageScaling, NSImageView};
    use objc2_foundation::{MainThreadMarker, NSData, NSPoint, NSRect, NSSize};

    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    let bytes = include_bytes!("../icons/icon.png");
    let data = NSData::with_bytes(bytes);
    let Some(image) = NSImage::initWithData(NSImage::alloc(), &data) else {
        tracing::warn!("failed to decode bundled app icon PNG");
        return;
    };
    let app = NSApplication::sharedApplication(mtm);
    unsafe {
        app.setApplicationIconImage(Some(&image));
    }
    let dock_tile = app.dockTile();
    let mut tile_size = dock_tile.size();
    if tile_size.width <= 0.0 || tile_size.height <= 0.0 {
        tile_size = NSSize::new(128.0, 128.0);
    }
    let image_view = NSImageView::imageViewWithImage(&image, mtm);
    image_view.setFrame(NSRect::new(NSPoint::ZERO, tile_size));
    image_view.setImageScaling(NSImageScaling::ScaleProportionallyUpOrDown);
    dock_tile.setContentView(Some(&image_view));
    dock_tile.display();
}

#[cfg(not(target_os = "macos"))]
pub fn set_app_icon() {}

/// Applies the Dock icon now and re-applies shortly after so macOS Dock finishes binding the
/// tile after an `Accessory` -> `Regular` activation-policy transition or initial launch.
pub fn refresh_app_icon(cx: &mut App) {
    set_app_icon();
    if !cx.has_global::<AppGlobals>() {
        return;
    }
    let (tx1, rx1) = tokio::sync::oneshot::channel();
    let (tx2, rx2) = tokio::sync::oneshot::channel();
    cx.global::<AppGlobals>().backend.tokio.spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(120)).await;
        let _ = tx1.send(());
        tokio::time::sleep(std::time::Duration::from_millis(450)).await;
        let _ = tx2.send(());
    });
    cx.spawn(async move |cx| {
        if rx1.await.is_ok() {
            cx.update(|_| set_app_icon());
        }
        if rx2.await.is_ok() {
            cx.update(|_| set_app_icon());
        }
    })
    .detach();
}

fn activate_regular(cx: &mut App) {
    cx.set_activation_policy(ActivationPolicy::Regular);
    refresh_app_icon(cx);
    cx.activate(true);
}

/// Clears stale handles for `closed_id` and hides the Dock icon when no windows remain.
pub fn on_window_closed(closed_id: WindowId, cx: &mut App) {
    if cx.has_global::<AppGlobals>() {
        let globals = cx.global_mut::<AppGlobals>();
        if globals
            .main_window
            .as_ref()
            .is_some_and(|(h, _)| h.window_id() == closed_id)
        {
            globals.main_window = None;
        }
        if globals
            .setup
            .as_ref()
            .is_some_and(|(h, _)| h.window_id() == closed_id)
        {
            globals.setup = None;
        }
    }
    let has_other_windows = cx.windows().iter().any(|w| w.window_id() != closed_id);
    if has_other_windows {
        cx.set_activation_policy(ActivationPolicy::Regular);
        set_app_icon();
    } else {
        cx.set_activation_policy(ActivationPolicy::Accessory);
    }
}

fn centered_options(title: &str, width: f32, height: f32, cx: &App) -> WindowOptions {
    let bounds = Bounds::centered(None, size(px(width), px(height)), cx);
    WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        titlebar: Some(gpui_kit::TitlebarOptions {
            title: Some(title.to_string().into()),
            ..Default::default()
        }),
        window_min_size: Some(size(px(560.0), px(420.0))),
        focus: true,
        show: true,
        ..Default::default()
    }
}

fn unified_main_options(mode: AppMode, cx: &App) -> WindowOptions {
    let bounds = Bounds::centered(None, size(px(1080.0), px(740.0)), cx);
    let mut titlebar = TitleBar::title_bar_options();
    titlebar.title = Some(main_window_title(mode).to_string().into());
    titlebar.traffic_light_position = Some(point(px(14.0), px(16.0)));
    WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        titlebar: Some(titlebar),
        window_min_size: Some(size(px(720.0), px(480.0))),
        focus: true,
        show: true,
        ..TitleBar::window_options()
    }
}

fn spawn_main_window(
    initial_project: Option<String>,
    open_settings_overlay: bool,
    initial_settings_tab: SettingsTab,
    cx: &mut App,
) -> Option<(AnyWindowHandle, Entity<MainWindow>)> {
    let backend = cx.global::<AppGlobals>().backend.clone();
    let mode = backend.app.mode();
    let options = unified_main_options(mode, cx);
    let tab = initial_settings_tab.coerce_for_mode(mode);
    match gpui_kit::open_window(options, cx, |window, cx| {
        apply_theme(Some(window), cx);
        cx.new(|cx| MainWindow::new(backend, initial_project, open_settings_overlay, tab, window, cx))
    }) {
        Ok((handle, entity)) => {
            cx.global_mut::<AppGlobals>().main_window = Some((handle, entity.clone()));
            Some((handle, entity))
        }
        Err(e) => {
            tracing::warn!("opening main window: {e:#}");
            None
        }
    }
}

pub fn open_chat(project_id: Option<String>, cx: &mut App) {
    if cx.global::<AppGlobals>().backend.app.mode() != AppMode::Chat {
        return;
    }
    cx.defer(move |cx| {
        activate_regular(cx);
        if let Some((handle, entity)) = cx.global::<AppGlobals>().main_window.clone() {
            let ok = handle.update(cx, |_, window, cx| {
                entity.update(cx, |view, cx| {
                    view.open_chat_view(project_id.clone(), window, cx)
                });
                window.activate_window();
            });
            if ok.is_ok() {
                return;
            }
        }
        spawn_main_window(project_id, false, SettingsTab::Models, cx);
    });
}

pub fn open_settings(initial_tab: Option<SettingsTab>, cx: &mut App) {
    cx.defer(move |cx| {
        activate_regular(cx);
        if let Some((handle, entity)) = cx.global::<AppGlobals>().main_window.clone() {
            let ok = handle.update(cx, |_, window, cx| {
                entity.update(cx, |view, cx| {
                    view.open_settings_view(initial_tab, window, cx)
                });
                window.activate_window();
            });
            if ok.is_ok() {
                return;
            }
        }
        let mode = cx.global::<AppGlobals>().backend.app.mode();
        spawn_main_window(
            None,
            mode == AppMode::Chat,
            initial_tab.unwrap_or(SettingsTab::Models),
            cx,
        );
    });
}

pub fn toggle_settings_overlay(cx: &mut App) {
    cx.defer(move |cx| {
        activate_regular(cx);
        if let Some((handle, entity)) = cx.global::<AppGlobals>().main_window.clone() {
            let ok = handle.update(cx, |_, window, cx| {
                entity.update(cx, |view, cx| view.toggle_settings_overlay(window, cx));
                window.activate_window();
            });
            if ok.is_ok() {
                return;
            }
        }
        let mode = cx.global::<AppGlobals>().backend.app.mode();
        spawn_main_window(None, mode == AppMode::Chat, SettingsTab::Models, cx);
    });
}

pub fn close_settings_overlay(cx: &mut App) {
    cx.defer(move |cx| {
        if let Some((handle, entity)) = cx.global::<AppGlobals>().main_window.clone() {
            let _ = handle.update(cx, |_, window, cx| {
                entity.update(cx, |view, cx| view.close_settings_overlay(window, cx));
            });
        }
    });
}

pub fn open_project_settings(project_id: String, cx: &mut App) {
    if cx.global::<AppGlobals>().backend.app.mode() != AppMode::Chat {
        open_settings(None, cx);
        return;
    }
    cx.defer(move |cx| {
        activate_regular(cx);
        if let Some((handle, entity)) = cx.global::<AppGlobals>().main_window.clone() {
            let ok = handle.update(cx, |_, window, cx| {
                entity.update(cx, |view, cx| {
                    view.open_project_settings(&project_id, window, cx);
                });
                window.activate_window();
            });
            if ok.is_ok() {
                return;
            }
        }
        if let Some((handle, entity)) =
            spawn_main_window(None, true, SettingsTab::Projects, cx)
        {
            let _ = handle.update(cx, |_, window, cx| {
                entity.update(cx, |view, cx| {
                    view.open_project_settings(&project_id, window, cx);
                });
            });
        }
    });
}

pub fn open_setup(cx: &mut App) {
    activate_regular(cx);

    if let Some((handle, _)) = cx.global::<AppGlobals>().setup.clone()
        && handle
            .update(cx, |_, window, _| window.activate_window())
            .is_ok()
    {
        return;
    }

    let backend = cx.global::<AppGlobals>().backend.clone();
    let title = if backend.app.mode_chosen() {
        "Set Up Agent Superviser"
    } else {
        "Welcome to Agent Superviser"
    };
    let options = centered_options(title, 820.0, 680.0, cx);
    match gpui_kit::open_window(options, cx, |window, cx| {
        apply_theme(Some(window), cx);
        cx.new(|cx| SetupWindow::new(backend, window, cx))
    }) {
        Ok((handle, entity)) => {
            cx.global_mut::<AppGlobals>().setup = Some((handle, entity));
        }
        Err(e) => tracing::warn!("opening setup window: {e:#}"),
    }
}

/// Prompts for a macOS folder natively via GPUI and invokes `on_pick` with the chosen path.
pub fn choose_folder(
    prompt_text: &'static str,
    on_pick: impl FnOnce(PathBuf, &mut App) + 'static,
    cx: &mut App,
) {
    let rx = cx.prompt_for_paths(PathPromptOptions {
        files: false,
        directories: true,
        multiple: false,
        prompt: Some(prompt_text.into()),
    });
    cx.spawn(async move |cx| {
        let Ok(Ok(Some(paths))) = rx.await else {
            return;
        };
        let Some(folder) = paths.into_iter().next() else {
            return;
        };
        cx.update(|cx| on_pick(folder, cx));
    })
    .detach();
}

/// Prompts for a macOS folder natively via GPUI and creates/persists a real project for it.
pub fn choose_project_folder(prompt_text: &'static str, open_in_chat: bool, cx: &mut App) {
    choose_folder(
        prompt_text,
        move |folder, cx| {
            let app = cx.global::<AppGlobals>().backend.app.clone();
            match app.project_for_folder(&folder) {
                Ok(project) => {
                    cx.global::<AppGlobals>().refresh_tray();
                    if open_in_chat {
                        open_chat(Some(project.id), cx);
                    }
                }
                Err(e) => tracing::warn!("could not create project for {}: {e:#}", folder.display()),
            }
        },
        cx,
    );
}
