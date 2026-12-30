//! Window manager, macOS Dock ActivationPolicy toggling, and shared GPUI global state.

use std::path::PathBuf;
use std::sync::Arc;

use gpui_kit::component::TitleBar;
use gpui_kit::{
    ActivationPolicy, AnyWindowHandle, App, AppContext, Bounds, Entity, Global, PathPromptOptions,
    WindowBounds, WindowId, WindowOptions, point, px, size,
};
use superviser_backend::{AppMode, WindowFrame, WindowFrameState};
use superviser_core::providers::SubscriptionProvider;

use crate::backend::Backend;
use crate::main_window::MainWindow;
use crate::settings::{ProjectEditorTab, SettingsTab};
use crate::setup::SetupWindow;
use crate::theme::apply_theme;
use crate::tray::TrayController;

pub type MainWindowReadyCallback = Box<dyn FnOnce(AnyWindowHandle, Entity<MainWindow>, &mut App)>;

pub struct AppGlobals {
    pub backend: Arc<Backend>,
    pub tray: Option<TrayController>,
    pub main_window: Option<(AnyWindowHandle, Entity<MainWindow>)>,
    pub main_window_opening: bool,
    pub main_window_waiters: Vec<MainWindowReadyCallback>,
    pub popout_windows: Vec<(AnyWindowHandle, Entity<crate::chat::ChatWindow>)>,
    pub setup: Option<(AnyWindowHandle, Entity<SetupWindow>)>,
    pub setup_opening: bool,
    pub icon_refresh_gen: u64,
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

fn default_server_tab(_backend: &Backend) -> SettingsTab {
    SettingsTab::Status
}

/// Switches between integrated Chat mode and standalone Server mode, updating menus, tray,
/// the unified main window, and persisted settings.
pub fn switch_mode(mode: AppMode, open_primary: bool, cx: &mut App) {
    let backend = cx.global::<AppGlobals>().backend.clone();
    if let Err(e) = backend.app.set_mode(mode) {
        tracing::warn!("saving app mode: {e:#}");
    }
    if mode == AppMode::Chat {
        // Always ensure the guard server is started (serialized with any in-flight `stop_server`,
        // and a fast no-op if already running).
        backend.spawn_start_server();
    }
    crate::apply_app_menus(mode, cx);
    cx.global::<AppGlobals>().refresh_tray();

    cx.defer(move |cx| {
        let server_tab = default_server_tab(&backend);

        if let Some((handle, entity)) = cx.global::<AppGlobals>().main_window.clone() {
            let ok = handle.update(cx, |_, window, cx| {
                entity.update(cx, |view, cx| view.on_mode_changed(mode, None, window, cx));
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
                AppMode::Chat => open_chat_now(None, cx),
                AppMode::Server => open_settings_now(Some(server_tab), cx),
            }
        }
    });
}

/// Updates macOS LaunchServices' `LSDisplayName` for the current process to `"Agent Superviser"`.
///
/// Inside a `.app` bundle, macOS reads `CFBundleDisplayName` from `Info.plist`, but when running
/// the bare binary directly (e.g. via `cargo run -p agent-superviser-gpui`), LaunchServices ignores
/// the embedded `__TEXT,__info_plist` section for the Dock hover tooltip and Command-Tab label and
/// falls back to the executable filename (`agent-superviser-gpui`). Updating `kLSDisplayNameKey`
/// dynamically via `dlopen`/`dlsym` fixes the Dock and App Switcher name in both modes without
/// hard-linking private symbols.
#[cfg(target_os = "macos")]
pub fn set_app_display_name() {
    use std::ffi::{c_char, c_int, c_void};
    use std::sync::OnceLock;
    use objc2_foundation::NSString;

    const RTLD_LAZY: c_int = 0x1;
    const RTLD_LOCAL: c_int = 0x4;
    const K_LS_DEFAULT_SESSION_ID: i32 = -2;

    unsafe extern "C" {
        fn dlopen(path: *const c_char, mode: c_int) -> *mut c_void;
        fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
    }

    type LSGetCurrentApplicationASNFn = unsafe extern "C" fn() -> *const c_void;
    type LSSetApplicationInformationItemFn = unsafe extern "C" fn(
        i32,
        *const c_void,
        *const c_void,
        *const c_void,
        *mut *const c_void,
    ) -> i32;

    struct LsApi {
        get_asn: LSGetCurrentApplicationASNFn,
        set_item: LSSetApplicationInformationItemFn,
        display_name_key: usize,
    }

    static LS_API: OnceLock<Option<LsApi>> = OnceLock::new();
    let Some(api) = LS_API
        .get_or_init(|| unsafe {
            let path = c"/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/LaunchServices";
            let handle = dlopen(path.as_ptr(), RTLD_LAZY | RTLD_LOCAL);
            if handle.is_null() {
                return None;
            }
            let get_asn_sym = dlsym(handle, c"_LSGetCurrentApplicationASN".as_ptr());
            let set_item_sym = dlsym(handle, c"_LSSetApplicationInformationItem".as_ptr());
            let key_sym = dlsym(handle, c"_kLSDisplayNameKey".as_ptr());
            if get_asn_sym.is_null() || set_item_sym.is_null() || key_sym.is_null() {
                return None;
            }
            let display_name_key = *(key_sym as *const *const c_void);
            if display_name_key.is_null() {
                return None;
            }
            Some(LsApi {
                get_asn: std::mem::transmute::<*mut c_void, LSGetCurrentApplicationASNFn>(get_asn_sym),
                set_item: std::mem::transmute::<*mut c_void, LSSetApplicationInformationItemFn>(set_item_sym),
                display_name_key: display_name_key as usize,
            })
        })
        .as_ref()
    else {
        return;
    };

    unsafe {
        let asn = (api.get_asn)();
        if asn.is_null() {
            return;
        }
        // `NSString` is toll-free bridged to `CFStringRef`.
        let name = NSString::from_str("Agent Superviser");
        let name_ptr = (&*name as *const NSString).cast::<c_void>();
        let err = (api.set_item)(
            K_LS_DEFAULT_SESSION_ID,
            asn,
            api.display_name_key as *const c_void,
            name_ptr,
            std::ptr::null_mut(),
        );
        if err != 0 {
            tracing::debug!("LaunchServices set display name returned {err}");
        }
    }
}

#[cfg(not(target_os = "macos"))]
pub fn set_app_display_name() {}

#[derive(Default, Clone, Copy)]
struct DockTileState {
    progress: Option<f64>,
    attention_count: usize,
}

static DOCK_TILE_STATE: std::sync::OnceLock<std::sync::Mutex<DockTileState>> =
    std::sync::OnceLock::new();

fn dock_tile_state() -> &'static std::sync::Mutex<DockTileState> {
    DOCK_TILE_STATE.get_or_init(|| std::sync::Mutex::new(DockTileState::default()))
}

/// Updates the optional live progress bar (`0.0..=1.0`, or `None` to hide) drawn on the macOS Dock
/// icon during model/speech downloads and transcriptions.
pub fn set_dock_progress(progress: Option<f64>) {
    let normalized = progress.filter(|v| v.is_finite()).map(|v| v.clamp(0.0, 1.0));
    let changed = {
        let mut st = dock_tile_state().lock().unwrap_or_else(|e| e.into_inner());
        let same = match (st.progress, normalized) {
            (None, None) => true,
            (Some(a), Some(b)) => (a - b).abs() < 0.015,
            _ => false,
        };
        if same {
            false
        } else {
            st.progress = normalized;
            true
        }
    };
    if changed {
        render_dock_tile();
    }
}

/// Updates the macOS Dock icon red attention badge count (e.g. threads awaiting approval).
pub fn set_dock_attention_count(count: usize) {
    let changed = {
        let mut st = dock_tile_state().lock().unwrap_or_else(|e| e.into_inner());
        if st.attention_count == count {
            false
        } else {
            st.attention_count = count;
            true
        }
    };
    if changed {
        render_dock_tile();
    }
}

/// Renders the bundled icon + optional progress bar + attention badge onto the macOS Dock tile.
#[cfg(target_os = "macos")]
fn render_dock_tile() {
    use objc2::{AnyThread, MainThreadOnly};
    use objc2_app_kit::{
        NSApplication, NSImage, NSImageScaling, NSImageView, NSProgressIndicator,
        NSProgressIndicatorStyle,
    };
    use objc2_foundation::{MainThreadMarker, NSData, NSPoint, NSRect, NSSize, NSString};

    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    let state = *dock_tile_state().lock().unwrap_or_else(|e| e.into_inner());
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

    if let Some(frac) = state.progress {
        let pad = (tile_size.width * 0.08).max(8.0);
        let bar_h = (tile_size.height * 0.12).clamp(12.0, 18.0);
        let bar_rect = NSRect::new(
            NSPoint::new(pad, pad),
            NSSize::new((tile_size.width - pad * 2.0).max(24.0), bar_h),
        );
        let bar = NSProgressIndicator::initWithFrame(NSProgressIndicator::alloc(mtm), bar_rect);
        bar.setStyle(NSProgressIndicatorStyle::Bar);
        bar.setIndeterminate(false);
        bar.setMinValue(0.0);
        bar.setMaxValue(1.0);
        bar.setDoubleValue(frac);
        image_view.addSubview(&bar);
    }

    dock_tile.setContentView(Some(&image_view));
    if state.attention_count > 0 {
        let label = NSString::from_str(&state.attention_count.to_string());
        dock_tile.setBadgeLabel(Some(&label));
    } else {
        dock_tile.setBadgeLabel(None);
    }
    dock_tile.display();
}

#[cfg(not(target_os = "macos"))]
fn render_dock_tile() {}

/// Sets the macOS Dock tile and app-switcher (`⌘Tab`) icon from the bundled `app-gpui/icons/icon.png`
/// so the icon appears both inside `.app` bundles and when launched directly via `cargo run` or
/// a standalone binary.
#[cfg(target_os = "macos")]
pub fn set_app_icon() {
    set_app_display_name();
    render_dock_tile();
}

#[cfg(not(target_os = "macos"))]
pub fn set_app_icon() {}

/// Applies the Dock icon now and re-applies shortly after so macOS Dock finishes binding the
/// tile after an `Accessory` -> `Regular` activation-policy transition or initial launch.
/// Deduplicated by `icon_refresh_gen` so back-to-back window transitions don't stack redundant timers.
pub fn refresh_app_icon(cx: &mut App) {
    set_app_icon();
    if !cx.has_global::<AppGlobals>() {
        return;
    }
    let refresh_gen = {
        let g = cx.global_mut::<AppGlobals>();
        g.icon_refresh_gen = g.icon_refresh_gen.wrapping_add(1);
        g.icon_refresh_gen
    };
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
            cx.update(|cx| {
                if cx.has_global::<AppGlobals>()
                    && cx.global::<AppGlobals>().icon_refresh_gen == refresh_gen
                {
                    set_app_icon();
                }
            });
        }
        if rx2.await.is_ok() {
            cx.update(|cx| {
                if cx.has_global::<AppGlobals>()
                    && cx.global::<AppGlobals>().icon_refresh_gen == refresh_gen
                {
                    set_app_icon();
                }
            });
        }
    })
    .detach();
}

fn activate_regular(cx: &mut App) {
    set_app_display_name();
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
        globals
            .popout_windows
            .retain(|(h, _)| h.window_id() != closed_id);
        if globals
            .setup
            .as_ref()
            .is_some_and(|(h, _)| h.window_id() == closed_id)
        {
            globals.setup = None;
        }
    }
    let has_other_windows = cx.windows().iter().any(|w| w.window_id() != closed_id);
    let has_tray = cx.has_global::<AppGlobals>() && cx.global::<AppGlobals>().tray.is_some();
    if has_other_windows {
        cx.set_activation_policy(ActivationPolicy::Regular);
        set_app_icon();
    } else if has_tray {
        cx.set_activation_policy(ActivationPolicy::Accessory);
    } else {
        // Without a menu-bar tray icon, switching to Accessory would strand the app with no
        // visible window or tray entry. Keep the Dock icon on macOS, or exit cleanly elsewhere.
        #[cfg(target_os = "macos")]
        {
            cx.set_activation_policy(ActivationPolicy::Regular);
            set_app_icon();
        }
        #[cfg(not(target_os = "macos"))]
        {
            cx.quit();
        }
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

const MAIN_WINDOW_MIN_WIDTH: f32 = 720.0;
const MAIN_WINDOW_MIN_HEIGHT: f32 = 480.0;

/// The main window's bounds from its last session, if that frame still overlaps a connected
/// display (a monitor may have been unplugged since).
fn remembered_main_window_bounds(frame: Option<WindowFrame>, cx: &App) -> Option<WindowBounds> {
    let frame = frame?;
    let bounds = Bounds {
        origin: point(px(frame.x), px(frame.y)),
        size: size(
            px(frame.width.max(MAIN_WINDOW_MIN_WIDTH)),
            px(frame.height.max(MAIN_WINDOW_MIN_HEIGHT)),
        ),
    };
    // Require a grabbable piece of the window (title bar included) on some screen.
    let visible = cx.displays().iter().any(|d| {
        let overlap = d.bounds().intersect(&bounds);
        overlap.size.width >= px(120.0) && overlap.size.height >= px(60.0)
    });
    if !visible {
        return None;
    }
    Some(match frame.state {
        WindowFrameState::Windowed => WindowBounds::Windowed(bounds),
        WindowFrameState::Maximized => WindowBounds::Maximized(bounds),
        WindowFrameState::Fullscreen => WindowBounds::Fullscreen(bounds),
    })
}

/// Converts the main window's current bounds into the frame remembered for the next launch.
pub fn main_window_frame(bounds: WindowBounds) -> WindowFrame {
    let (b, state) = match bounds {
        WindowBounds::Windowed(b) => (b, WindowFrameState::Windowed),
        WindowBounds::Maximized(b) => (b, WindowFrameState::Maximized),
        WindowBounds::Fullscreen(b) => (b, WindowFrameState::Fullscreen),
    };
    WindowFrame {
        x: f32::from(b.origin.x),
        y: f32::from(b.origin.y),
        width: f32::from(b.size.width),
        height: f32::from(b.size.height),
        state,
    }
}

fn unified_main_options(mode: AppMode, frame: Option<WindowFrame>, cx: &App) -> WindowOptions {
    let window_bounds = remembered_main_window_bounds(frame, cx).unwrap_or_else(|| {
        WindowBounds::Windowed(Bounds::centered(None, size(px(1080.0), px(740.0)), cx))
    });
    let mut titlebar = TitleBar::title_bar_options();
    titlebar.title = Some(main_window_title(mode).to_string().into());
    titlebar.traffic_light_position = Some(point(px(14.0), px(16.0)));
    WindowOptions {
        window_bounds: Some(window_bounds),
        titlebar: Some(titlebar),
        window_min_size: Some(size(px(MAIN_WINDOW_MIN_WIDTH), px(MAIN_WINDOW_MIN_HEIGHT))),
        focus: true,
        show: true,
        ..TitleBar::window_options()
    }
}

fn spawn_main_window(
    initial_project: Option<String>,
    open_settings_view: bool,
    initial_settings_tab: SettingsTab,
    cx: &mut App,
) {
    spawn_main_window_then(
        initial_project,
        open_settings_view,
        initial_settings_tab,
        cx,
        |_, _, _| {},
    );
}

fn spawn_main_window_then(
    initial_project: Option<String>,
    open_settings_view: bool,
    initial_settings_tab: SettingsTab,
    cx: &mut App,
    on_opened: impl FnOnce(AnyWindowHandle, Entity<MainWindow>, &mut App) + 'static,
) {
    {
        let globals = cx.global_mut::<AppGlobals>();
        if globals.main_window_opening {
            globals.main_window_waiters.push(Box::new(on_opened));
            return;
        }
        globals.main_window_opening = true;
    }

    let backend = cx.global::<AppGlobals>().backend.clone();
    let mode = backend.app.mode();
    let options = unified_main_options(mode, backend.app.main_window_frame(), cx);
    let surface = if open_settings_view {
        crate::settings::SettingsSurface::Settings
    } else if mode == AppMode::Server {
        crate::settings::SettingsSurface::Server
    } else {
        crate::settings::SettingsSurface::Settings
    };
    let tab = initial_settings_tab.coerce_for_surface(surface);
    let open_task = gpui_kit::open_window(options, cx, move |window, cx| {
        apply_theme(Some(window), cx);
        window
            .observe_window_appearance(|window, cx| {
                apply_theme(Some(window), cx);
                window.refresh();
            })
            .detach();
        cx.new(|cx| MainWindow::new(backend, initial_project, open_settings_view, tab, window, cx))
    });
    cx.spawn(async move |cx| match open_task.await {
        Ok((handle, entity)) => {
            cx.update(|cx| {
                let (existing_main, waiters) = {
                    let globals = cx.global_mut::<AppGlobals>();
                    globals.main_window_opening = false;
                    (
                        globals.main_window.clone(),
                        std::mem::take(&mut globals.main_window_waiters),
                    )
                };
                let (active_handle, active_entity) = if let Some((existing_h, existing_e)) =
                    existing_main
                    && existing_h.update(cx, |_, _, _| {}).is_ok()
                {
                    let _ = handle.update(cx, |_, window, _| window.remove_window());
                    (existing_h, existing_e)
                } else {
                    cx.global_mut::<AppGlobals>().main_window = Some((handle, entity.clone()));
                    (handle, entity)
                };
                let _ = active_handle.update(cx, |_, window, _| window.activate_window());
                activate_regular(cx);
                on_opened(active_handle, active_entity.clone(), cx);
                for waiter in waiters {
                    waiter(active_handle, active_entity.clone(), cx);
                }
            });
        }
        Err(e) => {
            tracing::warn!("opening main window: {e:#}");
            cx.update(|cx| {
                let globals = cx.global_mut::<AppGlobals>();
                globals.main_window_opening = false;
                globals.main_window_waiters.clear();
            });
        }
    })
    .detach();
}

/// Opens a dedicated pop-out desktop window focused directly on a single thread (with sidebar
/// collapsed by default) for multi-window / dual-monitor workflows.
pub fn open_popout_chat(
    project_id: String,
    session_id: String,
    harness: String,
    title: String,
    cx: &mut App,
) {
    let backend = cx.global::<AppGlobals>().backend.clone();
    let display_title = if title.trim().is_empty() {
        "Agent Superviser — Thread".to_string()
    } else {
        format!("{} — Agent Superviser", title.trim())
    };
    let bounds = Bounds::centered(None, size(px(920.0), px(700.0)), cx);
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        titlebar: Some(gpui_kit::TitlebarOptions {
            title: Some(display_title.into()),
            ..Default::default()
        }),
        window_min_size: Some(size(px(620.0), px(460.0))),
        focus: true,
        show: true,
        ..Default::default()
    };
    cx.defer(move |cx| {
        let open_task = gpui_kit::open_window(options, cx, move |window, cx| {
            apply_theme(Some(window), cx);
            window
                .observe_window_appearance(|window, cx| {
                    apply_theme(Some(window), cx);
                    window.refresh();
                })
                .detach();
            cx.new(|cx| {
                let mut chat = crate::chat::ChatWindow::new(
                    backend.clone(),
                    Some(project_id.clone()),
                    true,
                    window,
                    cx,
                );
                chat.configure_popout_thread(project_id, session_id, harness, window, cx);
                chat
            })
        });
        cx.spawn(async move |cx| match open_task.await {
            Ok((handle, entity)) => {
                cx.update(|cx| {
                    cx.global_mut::<AppGlobals>()
                        .popout_windows
                        .push((handle, entity));
                    let _ = handle.update(cx, |_, window, _| window.activate_window());
                    activate_regular(cx);
                });
            }
            Err(e) => {
                tracing::warn!("opening pop-out thread window: {e:#}");
            }
        })
        .detach();
    });
}

fn close_setup_window_now(cx: &mut App) {
    if let Some((setup_handle, _)) = cx.global::<AppGlobals>().setup.clone() {
        let _ = setup_handle.update(cx, |_, window, _| window.remove_window());
    }
}

fn refocus_main_window_now(cx: &mut App) {
    if let Some((handle, _)) = cx.global::<AppGlobals>().main_window.clone() {
        let _ = handle.update(cx, |_, window, _| window.activate_window());
    }
    activate_regular(cx);
}

pub fn open_chat_now(project_id: Option<String>, cx: &mut App) {
    open_chat_now_then(project_id, cx, |_, _, _| {});
}

fn open_chat_now_then(
    project_id: Option<String>,
    cx: &mut App,
    on_ready: impl FnOnce(AnyWindowHandle, Entity<MainWindow>, &mut App) + 'static,
) {
    let backend = cx.global::<AppGlobals>().backend.clone();
    if backend.app.mode() != AppMode::Chat {
        if let Err(e) = backend.app.set_mode(AppMode::Chat) {
            tracing::warn!("switching to chat mode: {e:#}");
        }
        backend.spawn_start_server();
        crate::apply_app_menus(AppMode::Chat, cx);
        cx.global::<AppGlobals>().refresh_tray();
    }
    if let Some((handle, entity)) = cx.global::<AppGlobals>().main_window.clone() {
        let ok = handle.update(cx, |_, window, cx| {
            entity.update(cx, |view, cx| {
                view.open_chat_view(project_id.clone(), window, cx)
            });
            window.set_window_title(main_window_title(AppMode::Chat));
            window.activate_window();
        });
        if ok.is_ok() {
            activate_regular(cx);
            on_ready(handle, entity, cx);
            return;
        }
    }
    spawn_main_window_then(project_id, false, SettingsTab::Models, cx, on_ready);
}

pub fn open_settings_now(initial_tab: Option<SettingsTab>, cx: &mut App) {
    open_settings_now_then(initial_tab, cx, |_, _, _| {});
}

fn open_settings_now_then(
    initial_tab: Option<SettingsTab>,
    cx: &mut App,
    on_ready: impl FnOnce(AnyWindowHandle, Entity<MainWindow>, &mut App) + 'static,
) {
    let wants_server_surface = initial_tab
        .is_some_and(|t| t.surface() == crate::settings::SettingsSurface::Server);
    let backend = cx.global::<AppGlobals>().backend.clone();
    if wants_server_surface && backend.app.mode() != AppMode::Server {
        if let Err(e) = backend.app.set_mode(AppMode::Server) {
            tracing::warn!("switching to server mode: {e:#}");
        }
        crate::apply_app_menus(AppMode::Server, cx);
        cx.global::<AppGlobals>().refresh_tray();
    }
    if let Some((handle, entity)) = cx.global::<AppGlobals>().main_window.clone() {
        let mode_for_title = backend.app.mode();
        let ok = handle.update(cx, |_, window, cx| {
            entity.update(cx, |view, cx| {
                view.open_settings_view(initial_tab, window, cx)
            });
            window.set_window_title(main_window_title(mode_for_title));
            window.activate_window();
        });
        if ok.is_ok() {
            activate_regular(cx);
            on_ready(handle, entity, cx);
            return;
        }
    }
    let default_tab = if wants_server_surface {
        default_server_tab(&backend)
    } else {
        SettingsTab::Models
    };
    spawn_main_window_then(
        None,
        !wants_server_surface,
        initial_tab.unwrap_or(default_tab),
        cx,
        on_ready,
    );
}

/// Opens Settings on `tab` and displays a user-facing banner notice (used for tray errors).
pub fn open_settings_with_notice(
    tab: SettingsTab,
    message: String,
    is_error: bool,
    cx: &mut App,
) {
    cx.defer(move |cx| {
        open_settings_now_then(Some(tab), cx, move |handle, entity, cx| {
            let _ = handle.update(cx, |_, _window, cx| {
                entity.update(cx, |view, cx| {
                    view.show_settings_notice(message, is_error, cx);
                });
            });
        });
    });
}

pub fn open_chat(project_id: Option<String>, cx: &mut App) {
    cx.defer(move |cx| {
        open_chat_now(project_id, cx);
    });
}

/// Opens (or focuses) the Chat window, switching to Chat mode if needed, then runs `on_ready`
/// once the main window exists.
pub fn open_chat_then(
    cx: &mut App,
    on_ready: impl FnOnce(AnyWindowHandle, Entity<MainWindow>, &mut App) + 'static,
) {
    cx.defer(move |cx| {
        open_chat_now_then(None, cx, on_ready);
    });
}

pub fn open_settings(initial_tab: Option<SettingsTab>, cx: &mut App) {
    cx.defer(move |cx| {
        open_settings_now(initial_tab, cx);
    });
}

/// Opens Settings on the Models tab with the search box focused, keeping `MainWindow.secondary_nav`
/// synchronized so `Escape` cleanly returns to Server mode.
pub fn open_settings_models_search(cx: &mut App) {
    cx.defer(move |cx| {
        if let Some((handle, entity)) = cx.global::<AppGlobals>().main_window.clone() {
            let ok = handle.update(cx, |_, window, cx| {
                entity.update(cx, |view, cx| view.open_settings_models_search(window, cx));
                window.activate_window();
            });
            if ok.is_ok() {
                activate_regular(cx);
                return;
            }
        }
        open_settings_now_then(Some(SettingsTab::Models), cx, |handle, entity, cx| {
            let _ = handle.update(cx, |_, window, cx| {
                entity.update(cx, |view, cx| view.open_settings_models_search(window, cx));
                window.activate_window();
            });
        });
    });
}

/// Opens Settings on the Logs tab (optionally pre-selecting `log_path`), keeping
/// `MainWindow.secondary_nav` synchronized so `Escape` and `Cmd+,` work cleanly from Server mode.
pub fn open_settings_logs(log_path: Option<String>, cx: &mut App) {
    cx.defer(move |cx| {
        if let Some((handle, entity)) = cx.global::<AppGlobals>().main_window.clone() {
            let log_clone = log_path.clone();
            let ok = handle.update(cx, |_, window, cx| {
                entity.update(cx, |view, cx| {
                    view.open_settings_logs_for(log_clone, window, cx)
                });
                window.activate_window();
            });
            if ok.is_ok() {
                activate_regular(cx);
                return;
            }
        }
        open_settings_now_then(Some(SettingsTab::Logs), cx, move |handle, entity, cx| {
            let _ = handle.update(cx, |_, window, cx| {
                entity.update(cx, |view, cx| {
                    view.open_settings_logs_for(log_path, window, cx)
                });
                window.activate_window();
            });
        });
    });
}

pub fn open_automations(cx: &mut App) {
    cx.defer(move |cx| {
        if let Some((handle, entity)) = cx.global::<AppGlobals>().main_window.clone() {
            let ok = handle.update(cx, |_, window, cx| {
                entity.update(cx, |view, cx| view.open_automations_view(window, cx));
                window.activate_window();
            });
            if ok.is_ok() {
                activate_regular(cx);
                return;
            }
        }
        let backend = cx.global::<AppGlobals>().backend.clone();
        let default_tab = if backend.app.mode() == AppMode::Server {
            default_server_tab(&backend)
        } else {
            SettingsTab::Models
        };
        spawn_main_window_then(None, false, default_tab, cx, |handle, entity, cx| {
            let _ = handle.update(cx, |_, window, cx| {
                entity.update(cx, |view, cx| view.open_automations_view(window, cx));
            });
        });
    });
}

pub fn open_chat_thread(
    project_id: String,
    session_id: String,
    harness: String,
    cx: &mut App,
) {
    cx.defer(move |cx| {
        let backend = cx.global::<AppGlobals>().backend.clone();
        if backend.app.mode() != AppMode::Chat {
            if let Err(e) = backend.app.set_mode(AppMode::Chat) {
                tracing::warn!("switching to chat mode: {e:#}");
            }
            backend.spawn_start_server();
            crate::apply_app_menus(AppMode::Chat, cx);
            cx.global::<AppGlobals>().refresh_tray();
        }
        activate_regular(cx);
        if let Some((handle, entity)) = cx.global::<AppGlobals>().main_window.clone() {
            let ok = handle.update(cx, |_, window, cx| {
                entity.update(cx, |view, cx| {
                    view.open_chat_thread(
                        project_id.clone(),
                        session_id.clone(),
                        harness.clone(),
                        window,
                        cx,
                    );
                });
                window.set_window_title(main_window_title(AppMode::Chat));
                window.activate_window();
            });
            if ok.is_ok() {
                return;
            }
        }
        spawn_main_window_then(
            Some(project_id.clone()),
            false,
            SettingsTab::Models,
            cx,
            move |handle, entity, cx| {
                let _ = handle.update(cx, |_, window, cx| {
                    entity.update(cx, |view, cx| {
                        view.open_chat_thread(project_id, session_id, harness, window, cx);
                    });
                });
            },
        );
    });
}

pub fn open_learn(cx: &mut App) {
    cx.defer(move |cx| {
        if let Some((handle, entity)) = cx.global::<AppGlobals>().main_window.clone() {
            let ok = handle.update(cx, |_, window, cx| {
                entity.update(cx, |view, cx| view.open_learn_view(window, cx));
                window.activate_window();
            });
            if ok.is_ok() {
                activate_regular(cx);
                return;
            }
        }
        let backend = cx.global::<AppGlobals>().backend.clone();
        let default_tab = if backend.app.mode() == AppMode::Server {
            default_server_tab(&backend)
        } else {
            SettingsTab::Models
        };
        spawn_main_window_then(None, false, default_tab, cx, |handle, entity, cx| {
            let _ = handle.update(cx, |_, window, cx| {
                entity.update(cx, |view, cx| view.open_learn_view(window, cx));
            });
        });
    });
}

/// Opens the Chat window first and then closes the Setup window so the app never drops
/// to `ActivationPolicy::Accessory` during the handoff.
pub fn open_chat_and_close_setup(project_id: Option<String>, cx: &mut App) {
    cx.defer(move |cx| {
        open_chat_now_then(project_id, cx, |_, _, cx| {
            close_setup_window_now(cx);
            refocus_main_window_now(cx);
        });
    });
}

/// Opens the Settings / Server window first and then closes the Setup window so the app
/// never drops to `ActivationPolicy::Accessory` during the handoff.
pub fn open_settings_and_close_setup(initial_tab: Option<SettingsTab>, cx: &mut App) {
    cx.defer(move |cx| {
        open_settings_now_then(initial_tab, cx, |_, _, cx| {
            close_setup_window_now(cx);
            refocus_main_window_now(cx);
        });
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
        // `Cmd+,` / `Settings…` should always open the Settings surface (not Server Status)
        // even when launching from Server mode while tray-only.
        spawn_main_window(None, true, SettingsTab::Models, cx);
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

pub fn open_chat_subscription(provider: SubscriptionProvider, cx: &mut App) {
    cx.defer(move |cx| {
        let backend = cx.global::<AppGlobals>().backend.clone();
        if backend.app.mode() != AppMode::Chat {
            if let Err(e) = backend.app.set_mode(AppMode::Chat) {
                tracing::warn!("switching to chat mode: {e:#}");
            }
            backend.spawn_start_server();
            crate::apply_app_menus(AppMode::Chat, cx);
            cx.global::<AppGlobals>().refresh_tray();
        }
        activate_regular(cx);
        if let Some((handle, entity)) = cx.global::<AppGlobals>().main_window.clone() {
            let ok = handle.update(cx, |_, window, cx| {
                entity.update(cx, |view, cx| {
                    view.on_mode_changed(AppMode::Chat, None, window, cx);
                    view.open_chat_subscription(provider, window, cx);
                });
                window.activate_window();
            });
            if ok.is_ok() {
                return;
            }
        }
        spawn_main_window_then(
            None,
            false,
            SettingsTab::Models,
            cx,
            move |handle, entity, cx| {
                let _ = handle.update(cx, |_, window, cx| {
                    entity.update(cx, |view, cx| {
                        view.open_chat_subscription(provider, window, cx);
                    });
                });
            },
        );
    });
}

pub fn open_settings_subscriptions(cx: &mut App) {
    cx.defer(move |cx| {
        activate_regular(cx);
        if let Some((handle, entity)) = cx.global::<AppGlobals>().main_window.clone() {
            let ok = handle.update(cx, |_, window, cx| {
                entity.update(cx, |view, cx| {
                    view.open_settings_subscriptions(window, cx);
                });
                window.activate_window();
            });
            if ok.is_ok() {
                return;
            }
        }
        spawn_main_window_then(None, true, SettingsTab::Models, cx, |handle, entity, cx| {
            let _ = handle.update(cx, |_, window, cx| {
                entity.update(cx, |view, cx| {
                    view.open_settings_subscriptions(window, cx);
                });
            });
        });
    });
}

pub fn open_server_connect(cx: &mut App) {
    cx.defer(move |cx| {
        let backend = cx.global::<AppGlobals>().backend.clone();
        if backend.app.mode() != AppMode::Server {
            if let Err(e) = backend.app.set_mode(AppMode::Server) {
                tracing::warn!("switching to server mode: {e:#}");
            }
            crate::apply_app_menus(AppMode::Server, cx);
            cx.global::<AppGlobals>().refresh_tray();
        }
        activate_regular(cx);
        if let Some((handle, entity)) = cx.global::<AppGlobals>().main_window.clone() {
            let ok = handle.update(cx, |_, window, cx| {
                entity.update(cx, |view, cx| {
                    view.on_mode_changed(AppMode::Server, Some(SettingsTab::Connect), window, cx);
                });
                window.activate_window();
            });
            if ok.is_ok() {
                return;
            }
        }
        spawn_main_window(None, false, SettingsTab::Connect, cx);
    });
}

pub fn open_project_settings(
    project_id: String,
    tab: Option<ProjectEditorTab>,
    cx: &mut App,
) {
    cx.defer(move |cx| {
        activate_regular(cx);
        if let Some((handle, entity)) = cx.global::<AppGlobals>().main_window.clone() {
            let ok = handle.update(cx, |_, window, cx| {
                entity.update(cx, |view, cx| {
                    view.open_project_settings(&project_id, tab, window, cx);
                });
                window.activate_window();
            });
            if ok.is_ok() {
                return;
            }
        }
        spawn_main_window_then(
            None,
            true,
            SettingsTab::Projects,
            cx,
            move |handle, entity, cx| {
                let _ = handle.update(cx, |_, window, cx| {
                    entity.update(cx, |view, cx| {
                        view.open_project_settings(&project_id, tab, window, cx);
                    });
                });
            },
        );
    });
}

pub fn open_setup(cx: &mut App) {
    cx.defer(|cx| {
        if let Some((handle, _)) = cx.global::<AppGlobals>().setup.clone()
            && handle
                .update(cx, |_, window, _| window.activate_window())
                .is_ok()
        {
            activate_regular(cx);
            return;
        }
        {
            let globals = cx.global_mut::<AppGlobals>();
            if globals.setup_opening {
                return;
            }
            globals.setup_opening = true;
        }

        let backend = cx.global::<AppGlobals>().backend.clone();
        let title = if backend.app.mode_chosen() {
            "Set Up Agent Superviser"
        } else {
            "Welcome to Agent Superviser"
        };
        let options = centered_options(title, 820.0, 680.0, cx);
        let open_task = gpui_kit::open_window(options, cx, move |window, cx| {
            apply_theme(Some(window), cx);
            window
                .observe_window_appearance(|window, cx| {
                    apply_theme(Some(window), cx);
                    window.refresh();
                })
                .detach();
            cx.new(|cx| SetupWindow::new(backend, window, cx))
        });
        cx.spawn(async move |cx| match open_task.await {
            Ok((handle, entity)) => {
                cx.update(|cx| {
                    let existing_setup = {
                        let globals = cx.global_mut::<AppGlobals>();
                        globals.setup_opening = false;
                        globals.setup.clone()
                    };
                    if let Some((existing_h, _)) = existing_setup
                        && existing_h.update(cx, |_, _, _| {}).is_ok()
                    {
                        let _ = handle.update(cx, |_, window, _| window.remove_window());
                        let _ = existing_h.update(cx, |_, window, _| window.activate_window());
                    } else {
                        cx.global_mut::<AppGlobals>().setup = Some((handle, entity));
                        let _ = handle.update(cx, |_, window, _| window.activate_window());
                    }
                    activate_regular(cx);
                });
            }
            Err(e) => {
                tracing::warn!("opening setup window: {e:#}");
                cx.update(|cx| {
                    cx.global_mut::<AppGlobals>().setup_opening = false;
                });
            }
        })
        .detach();
    });
}

pub fn open_about(cx: &mut App) {
    open_settings(Some(SettingsTab::About), cx);
}

/// Opens the app's logs directory in Finder/file manager (creating it if needed) and reaps the helper process.
pub fn open_logs_folder(cx: &App) {
    let logs = cx.global::<AppGlobals>().backend.app.paths.logs();
    let _ = std::fs::create_dir_all(&logs);
    open_path_in_file_manager(&logs, false);
}

/// Opens a folder directly in Finder (macOS) / file manager (other OSes) and reaps the child process.
pub fn open_folder_in_file_manager(path: &std::path::Path) {
    open_path_in_file_manager(path, false);
}

/// Reveals a file or folder in Finder (macOS) / file manager (other OSes) and reaps the spawned child process.
pub fn reveal_in_file_manager(path: &std::path::Path) {
    open_path_in_file_manager(path, true);
}

fn open_path_in_file_manager(path: &std::path::Path, reveal: bool) {
    let mut cmd = if cfg!(target_os = "macos") {
        let mut c = std::process::Command::new("/usr/bin/open");
        if reveal {
            c.arg("-R");
        }
        c.arg(path);
        c
    } else if cfg!(windows) {
        let mut c = std::process::Command::new("explorer");
        if reveal {
            c.arg(format!("/select,{}", path.display()));
        } else {
            c.arg(path);
        }
        c
    } else {
        let target = if reveal {
            path.parent().unwrap_or(path)
        } else {
            path
        };
        let mut c = std::process::Command::new("xdg-open");
        c.arg(target);
        c
    };
    match cmd
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
    {
        Ok(mut child) => {
            std::thread::spawn(move || {
                let _ = child.wait();
            });
        }
        Err(e) => {
            tracing::warn!("could not open {}: {e:#}", path.display());
        }
    }
}

/// Prompts for a macOS file natively via GPUI (e.g. a local `.zim` archive) and invokes `on_pick`.
pub fn choose_file(
    prompt_text: &'static str,
    on_pick: impl FnOnce(PathBuf, &mut App) + 'static,
    cx: &mut App,
) {
    cx.activate(true);
    let rx = cx.prompt_for_paths(PathPromptOptions {
        files: true,
        directories: false,
        multiple: false,
        prompt: Some(prompt_text.into()),
    });
    cx.spawn(async move |cx| {
        let Ok(Ok(Some(paths))) = rx.await else {
            return;
        };
        let Some(file) = paths.into_iter().next() else {
            return;
        };
        cx.update(|cx| on_pick(file, cx));
    })
    .detach();
}

/// Prompts for a save file location natively via GPUI and invokes `on_pick` with the chosen path.
pub fn choose_save_path(
    suggested_name: &'static str,
    on_pick: impl FnOnce(PathBuf, &mut App) + 'static,
    cx: &mut App,
) {
    cx.activate(true);
    let default_dir = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .map(|home| {
            let docs = home.join("Documents");
            if docs.is_dir() { docs } else { home }
        })
        .unwrap_or_else(|| PathBuf::from("."));
    let rx = cx.prompt_for_new_path(&default_dir, Some(suggested_name));
    cx.spawn(async move |cx| {
        let Ok(Ok(Some(path))) = rx.await else {
            return;
        };
        cx.update(|cx| on_pick(path, cx));
    })
    .detach();
}

/// Prompts for a macOS folder natively via GPUI and invokes `on_pick` with the chosen path.
pub fn choose_folder(
    prompt_text: &'static str,
    on_pick: impl FnOnce(PathBuf, &mut App) + 'static,
    cx: &mut App,
) {
    cx.activate(true);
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
                Err(e) => {
                    tracing::warn!("could not create project for {}: {e:#}", folder.display());
                    open_settings_with_notice(
                        SettingsTab::Projects,
                        format!("Could not add project folder {}: {e:#}", folder.display()),
                        true,
                        cx,
                    );
                }
            }
        },
        cx,
    );
}
