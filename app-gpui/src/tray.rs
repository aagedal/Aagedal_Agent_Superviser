//! Native macOS menu bar tray icon (`tray-icon` + `muda`) wired into GPUI's run loop.

use std::sync::Arc;

use anyhow::{Context, Result};
use muda::{CheckMenuItem, IsMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem, Submenu};
use superviser_backend::memory_watch::MemoryAction;
use superviser_backend::{App, AppMode, LoadState, ServerStatus};
use superviser_core::memory_pressure::format_memory;
use superviser_core::installed::Source;
use tokio::sync::mpsc;
use tray_icon::{Icon, TrayIcon, TrayIconBuilder};

use crate::backend::{Backend, MutexExt};
use crate::settings::SettingsTab;

const MAX_TRAY_PROJECTS: usize = 8;

#[derive(Debug, Clone)]
pub enum TrayAction {
    OpenChat(Option<String>),
    OpenSettings(Option<SettingsTab>),
    OpenAutomations,
    OpenSetup,
    OpenAbout,
    CopyApiUrl,
    ChooseProjectFolder,
    SwitchMode(AppMode),
    ToggleModel(String),
    /// Unload one model from the low-memory list (never loads, unlike `ToggleModel`).
    UnloadForMemory(String),
    UnloadAll,
    StopServer,
    StartServer,
    StopMeeting,
    StopVoiceLive,
    /// Install the downloaded update and relaunch.
    RestartToUpdate,
    /// Turn broadcast mode (on-screen masking) on or off.
    ToggleBroadcast,
    Quit,
}

pub struct TrayController {
    tray: TrayIcon,
}

impl TrayController {
    pub fn new(backend: &Arc<Backend>) -> Result<(Self, mpsc::UnboundedReceiver<TrayAction>)> {
        // muda builds GTK menus on Linux and panics if GTK isn't initialised yet. Without a
        // display GTK can't start, so go without a tray rather than crash.
        #[cfg(target_os = "linux")]
        gtk::init().context("starting GTK for the tray menu")?;
        let icon = load_tray_icon()?;
        let menu = build_menu(&backend.app)?;
        let builder = TrayIconBuilder::new();
        #[cfg(target_os = "macos")]
        let builder = builder.with_icon_templated(icon);
        #[cfg(not(target_os = "macos"))]
        let builder = builder.with_icon(icon);
        let tray = builder
            .with_tooltip("Agent Superviser")
            .with_menu(Box::new(menu))
            .with_menu_on_left_click(true)
            .build()
            .context("building system tray icon")?;

        let (tx, rx) = mpsc::unbounded_channel();
        std::thread::Builder::new()
            .name("tray-menu-events".into())
            .spawn(move || {
                let menu_rx = MenuEvent::receiver();
                while let Ok(event) = menu_rx.recv() {
                    if let Some(action) = parse_menu_id(event.id.0.as_str())
                        && tx.send(action).is_err()
                    {
                        break;
                    }
                }
            })?;

        Ok((Self { tray }, rx))
    }

    pub fn refresh(&self, app: &App) {
        let tooltip = if app.omni.is_active() {
            "Agent Superviser — Mic Live (MiniCPM-o Omni Duplex)"
        } else if app.speech.is_voice_assistant_active() {
            "Agent Superviser — Mic Live (Local Voice Assistant)"
        } else if app.speech.is_recording() {
            "Agent Superviser — Recording Meeting"
        } else {
            "Agent Superviser"
        };
        let _ = self.tray.set_tooltip(Some(tooltip));
        match build_menu(app) {
            Ok(menu) => self.tray.set_menu(Some(Box::new(menu))),
            Err(e) => tracing::warn!("failed to rebuild tray menu: {e:#}"),
        }
    }
}

fn load_tray_icon() -> Result<Icon> {
    let bytes = include_bytes!("../icons/tray.png");
    let img = image::load_from_memory(bytes)
        .context("decoding tray.png")?
        .into_rgba8();
    let (w, h) = img.dimensions();
    Icon::from_rgba(img.into_raw(), w, h).context("creating tray icon")
}

fn parse_menu_id(id: &str) -> Option<TrayAction> {
    match id {
        "quit" => Some(TrayAction::Quit),
        "chat" => Some(TrayAction::OpenChat(None)),
        "settings" => Some(TrayAction::OpenSettings(None)),
        "automations" => Some(TrayAction::OpenAutomations),
        "copy-api-url" => Some(TrayAction::CopyApiUrl),
        "projects" => Some(TrayAction::OpenSettings(Some(SettingsTab::Projects))),
        "server-status" => Some(TrayAction::OpenSettings(Some(SettingsTab::Status))),
        "add-models" => Some(TrayAction::OpenSettings(Some(SettingsTab::Models))),
        "connect" => Some(TrayAction::OpenSettings(Some(SettingsTab::Connect))),
        "safety" => Some(TrayAction::OpenSettings(Some(SettingsTab::Safety))),
        "setup" => Some(TrayAction::OpenSetup),
        "about" => Some(TrayAction::OpenAbout),
        "choose-project" => Some(TrayAction::ChooseProjectFolder),
        "mode:chat" => Some(TrayAction::SwitchMode(AppMode::Chat)),
        "mode:server" => Some(TrayAction::SwitchMode(AppMode::Server)),
        "stop" => Some(TrayAction::UnloadAll),
        "stop-server" => Some(TrayAction::StopServer),
        "start-server" => Some(TrayAction::StartServer),
        "stop-meeting" => Some(TrayAction::StopMeeting),
        "stop-voice-live" => Some(TrayAction::StopVoiceLive),
        "restart-to-update" => Some(TrayAction::RestartToUpdate),
        "broadcast" => Some(TrayAction::ToggleBroadcast),
        _ => {
            if let Some(proj) = id.strip_prefix("chat:") {
                Some(TrayAction::OpenChat(Some(proj.to_string())))
            } else if let Some(model) = id.strip_prefix("memory-unload:") {
                Some(TrayAction::UnloadForMemory(model.to_string()))
            } else {
                id.strip_prefix("load:")
                    .map(|model| TrayAction::ToggleModel(model.to_string()))
            }
        }
    }
}

fn status_line(status: &ServerStatus) -> String {
    match status {
        ServerStatus::Stopped => "No model running".into(),
        ServerStatus::Loading { name, .. } => format!("Loading {name}…"),
        ServerStatus::Running { name, context, .. } => {
            format!(
                "● {name} ({} context)",
                superviser_core::catalog::format_context(*context)
            )
        }
        ServerStatus::Failed { error, .. } => {
            let mut chars = error.chars();
            let prefix: String = chars.by_ref().take(60).collect();
            if chars.next().is_some() {
                format!("Failed: {prefix}…")
            } else {
                format!("Failed: {prefix}")
            }
        }
    }
}

/// The version of a downloaded update that can be installed by relaunching, if there is one.
pub fn staged_update_version(app: &App) -> Option<String> {
    match app.app_update_status() {
        superviser_core::app_update::AppUpdateStatus::ReadyToInstall(staged)
            if staged.can_relaunch_in_place() =>
        {
            Some(staged.version().to_string())
        }
        _ => None,
    }
}

/// Models the tray offers to unload while macOS reports memory pressure.
const MAX_TRAY_MEMORY_ITEMS: usize = 3;

/// While memory is low: a line with what Superviser uses, then its largest models to unload.
fn memory_menu_items(app: &App) -> Vec<MenuItem> {
    let Some(snapshot) = app.memory_watch.pressure_snapshot() else {
        return Vec::new();
    };
    let mut items = vec![MenuItem::with_id(
        "memory-status",
        format!(
            "Low Memory · Superviser Uses {}",
            format_memory(snapshot.total)
        ),
        false,
        None,
    )];
    items.extend(
        snapshot
            .items
            .iter()
            .filter_map(|item| match &item.action {
                Some(MemoryAction::Unload { model_id }) => Some(MenuItem::with_id(
                    format!("memory-unload:{model_id}"),
                    format!("Unload {} ({})", item.label, format_memory(item.bytes)),
                    true,
                    None,
                )),
                _ => None,
            })
            .take(MAX_TRAY_MEMORY_ITEMS),
    );
    items
}

fn build_menu(app: &App) -> Result<Menu> {
    let mode = app.mode();
    let status = app.status();
    let loaded = app.models();
    let running_count = loaded
        .iter()
        .filter(|m| matches!(m.state, LoadState::Running { .. }))
        .count();
    let active_count = loaded
        .iter()
        .filter(|m| matches!(m.state, LoadState::Running { .. } | LoadState::Loading { .. }))
        .count();
    let any_active = active_count > 0;
    let blocked = app.guard_totals().blocked;

    let loading_count = loaded
        .iter()
        .filter(|m| matches!(m.state, LoadState::Loading { .. }))
        .count();
    let status_text = if running_count > 0 && loading_count > 0 {
        format!(
            "● {running_count} loaded · loading {loading_count}…"
        )
    } else if running_count > 1 {
        format!("● {running_count} models loaded")
    } else {
        status_line(&status)
    };
    let total_reqs = app
        .proxy_stats()
        .map_or(0, |s| s.total_requests);
    let guard_text = match (mode, app.guard_url()) {
        (AppMode::Server, Some(url)) if total_reqs > 0 => {
            format!("API at {url} · {total_reqs} reqs · {blocked} blocked")
        }
        (AppMode::Server, Some(url)) => format!("API at {url} · {blocked} blocked"),
        (AppMode::Chat, Some(_)) => format!("Guard active · {blocked} blocked"),
        (AppMode::Server, None) => "Server is stopped".into(),
        (AppMode::Chat, None) => "Guard is not running".into(),
    };

    let status_item = MenuItem::with_id("status", status_text, false, None);
    let guard_item = MenuItem::with_id("guard", guard_text, false, None);
    let recording_active = app.speech.active_meeting().filter(|m| m.recording);

    let installed = app.installed();
    let mut any_loadable = false;
    let model_items: Vec<CheckMenuItem> = installed
        .iter()
        .map(|m| {
            let mut label = match m.source {
                Source::App => format!("{} · {}", m.model.name, m.model.quant.label),
                other => format!(
                    "{} · {} ({})",
                    m.model.name,
                    m.model.quant.label,
                    other.label()
                ),
            };
            let fits = app.fit(&m.model).is_some();
            let loaded_entry = loaded.iter().find(|l| l.id == m.id);
            let is_failed = loaded_entry
                .is_some_and(|l| matches!(l.state, LoadState::Failed { .. }));
            let on = loaded_entry.is_some() && !is_failed;
            let is_loading = loaded_entry
                .is_some_and(|l| matches!(l.state, LoadState::Loading { .. }));
            if fits || on {
                any_loadable = true;
            }
            if is_loading {
                label.push_str(" (loading…)");
            } else if is_failed {
                label.push_str(" (failed)");
            } else if !fits {
                label.push_str(" (too large)");
            }
            CheckMenuItem::with_id(format!("load:{}", m.id), label, fits || on, on, None)
        })
        .collect();
    let add_models_item = MenuItem::with_id("add-models", "Add Models…", true, None);
    let add_models_sub_item = MenuItem::with_id("add-models", "Add Models…", true, None);
    let sep_models_sub = PredefinedMenuItem::separator();
    let mut model_refs: Vec<&dyn IsMenuItem> = model_items
        .iter()
        .map(|i| i as &dyn IsMenuItem)
        .collect();
    if !model_items.is_empty() && !any_loadable && !any_active {
        model_refs.push(&sep_models_sub);
        model_refs.push(&add_models_sub_item);
    }
    let models_sub = Submenu::with_id_and_items("models", "Load Model", true, &model_refs)?;
    let stop_label = if active_count > 1 {
        "Unload All Models"
    } else {
        "Unload Model"
    };
    let stop_item = MenuItem::with_id("stop", stop_label, any_active, None);

    let setup_item = app.needs_setup().then(|| {
        let label = if app.mode_chosen() {
            "Continue Setup…"
        } else {
            "Choose Mode & Set Up…"
        };
        MenuItem::with_id("setup", label, true, None)
    });
    let switch_mode_item = match mode {
        AppMode::Chat => MenuItem::with_id("mode:server", "Switch to Server Mode", true, None),
        AppMode::Server => MenuItem::with_id("mode:chat", "Switch to Chat Mode", true, None),
    };
    let about_label = match app.available_app_update() {
        Some(rel) => format!("Update Available (v{})…", rel.version),
        None => format!("About Agent Superviser (v{})", env!("CARGO_PKG_VERSION")),
    };
    let about_item = MenuItem::with_id("about", about_label, true, None);
    let restart_item = staged_update_version(app).map(|version| {
        MenuItem::with_id(
            "restart-to-update",
            format!("Restart to Update (v{version})"),
            true,
            None,
        )
    });
    let quit_item = MenuItem::with_id("quit", "Quit Agent Superviser", true, None);

    let memory_items = memory_menu_items(app);

    let menu = Menu::new();
    if !memory_items.is_empty() {
        let mut refs: Vec<&dyn IsMenuItem> =
            memory_items.iter().map(|i| i as &dyn IsMenuItem).collect();
        let sep = PredefinedMenuItem::separator();
        refs.push(&sep);
        menu.append_items(&refs)?;
    }
    if let Some(setup) = &setup_item {
        menu.append_items(&[setup as &dyn IsMenuItem, &PredefinedMenuItem::separator()])?;
    }
    menu.append_items(&[
        &status_item,
        &guard_item,
        &PredefinedMenuItem::separator(),
    ])?;
    if model_items.is_empty() && !any_active {
        menu.append_items(&[&add_models_item, &PredefinedMenuItem::separator()])?;
    } else if !any_loadable && !any_active {
        menu.append_items(&[
            &models_sub,
            &add_models_item,
            &PredefinedMenuItem::separator(),
        ])?;
    } else {
        menu.append_items(&[&models_sub, &stop_item, &PredefinedMenuItem::separator()])?;
    }

    if app.speech.is_voice_assistant_active() || app.omni.is_active() {
        let label = if app.omni.is_active() {
            "● Mic Live (MiniCPM-o Omni Duplex)"
        } else {
            "● Mic Live (Local Voice Assistant)"
        };
        let vl_status = MenuItem::with_id("voice-live-status", label, false, None);
        let stop_vl = MenuItem::with_id("stop-voice-live", "Stop Voice Live", true, None);
        menu.append_items(&[
            &vl_status,
            &stop_vl,
            &PredefinedMenuItem::separator(),
        ])?;
    }

    if let Some(live) = &recording_active {
        let rec_label = format!("● Recording: {}", live.title);
        let rec_status = MenuItem::with_id("rec-status", rec_label, false, None);
        let stop_rec = MenuItem::with_id("stop-meeting", "Stop Meeting Recording", true, None);
        menu.append_items(&[
            &rec_status,
            &stop_rec,
            &PredefinedMenuItem::separator(),
        ])?;
    }

    match mode {
        AppMode::Chat => {
            let projects = app.settings.lock_or_recover().projects.clone();
            let chat_items: Vec<MenuItem> = projects
                .iter()
                .take(MAX_TRAY_PROJECTS)
                .map(|p| MenuItem::with_id(format!("chat:{}", p.id), &p.name, true, None))
                .collect();
            let more_projects_item = (projects.len() > MAX_TRAY_PROJECTS).then(|| {
                MenuItem::with_id(
                    "projects",
                    format!("More projects… ({} total)", projects.len()),
                    true,
                    None,
                )
            });
            let sep_proj = PredefinedMenuItem::separator();
            let choose_item =
                MenuItem::with_id("choose-project", "New Project from Folder…", true, None);
            let mut proj_refs: Vec<&dyn IsMenuItem> = chat_items
                .iter()
                .map(|i| i as &dyn IsMenuItem)
                .collect();
            if let Some(more) = &more_projects_item {
                proj_refs.push(more);
            }
            if !proj_refs.is_empty() {
                proj_refs.push(&sep_proj);
            }
            proj_refs.push(&choose_item);
            let code_sub = Submenu::with_id_and_items(
                "code",
                "Code in a Project",
                true,
                &proj_refs,
            )?;
            let chat_item = MenuItem::with_id("chat", "Open Chat…", true, None);
            let automations_item = MenuItem::with_id("automations", "Automations…", true, None);
            let settings_item = MenuItem::with_id("settings", "Settings…", true, None);
            let broadcast_item =
                CheckMenuItem::with_id("broadcast", "Broadcast Mode", true, crate::broadcast::on(), None);
            menu.append_items(&[
                &code_sub,
                &chat_item,
                &automations_item,
                &settings_item,
                &broadcast_item,
            ])?;
        }
        AppMode::Server => {
            let server_running = app.guard_running();
            let toggle_server_item = if server_running {
                MenuItem::with_id("stop-server", "Stop Server", true, None)
            } else {
                MenuItem::with_id("start-server", "Start Server", true, None)
            };
            let copy_url_item =
                MenuItem::with_id("copy-api-url", "Copy API URL", app.guard_url().is_some(), None);
            let status_win_item = MenuItem::with_id("server-status", "Server Status…", true, None);
            let connect_item =
                MenuItem::with_id("connect", "Connect External Harness…", true, None);
            let safety_item = MenuItem::with_id("safety", "Safety & Guard…", true, None);
            let settings_item = MenuItem::with_id("settings", "Settings…", true, None);
            menu.append_items(&[
                &toggle_server_item,
                &copy_url_item,
                &PredefinedMenuItem::separator(),
                &status_win_item,
                &connect_item,
                &safety_item,
                &settings_item,
            ])?;
        }
    }

    menu.append_items(&[
        &PredefinedMenuItem::separator(),
        &switch_mode_item,
        &PredefinedMenuItem::separator(),
    ])?;
    if let Some(restart) = &restart_item {
        menu.append(restart)?;
    }
    menu.append_items(&[&about_item, &quit_item])?;
    Ok(menu)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tray_menu_ids_route_add_models_and_about_without_removed_entries() {
        assert!(matches!(
            parse_menu_id("add-models"),
            Some(TrayAction::OpenSettings(Some(SettingsTab::Models)))
        ));
        assert!(matches!(parse_menu_id("about"), Some(TrayAction::OpenAbout)));
        assert!(matches!(
            parse_menu_id("memory-unload:qwen/q4"),
            Some(TrayAction::UnloadForMemory(id)) if id == "qwen/q4"
        ));
        assert!(matches!(
            parse_menu_id("restart-to-update"),
            Some(TrayAction::RestartToUpdate)
        ));
        assert!(parse_menu_id("server-models").is_none());
        assert!(parse_menu_id("logs").is_none());
    }
}
