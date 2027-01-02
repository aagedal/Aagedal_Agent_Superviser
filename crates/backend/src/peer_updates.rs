//! Keeping paired machines on the same app version.
//!
//! Automatic updates only ever download a release and offer "Restart to update", so no machine
//! gets ahead by itself. To move every machine at once, one machine asks the others (and itself)
//! to update to one version: each downloads that release right away and restarts by itself once
//! nothing runs there. A machine only accepts this from paired machines it gave the updates
//! grant ([`crate::peers::PeerGrants::updates`]), and only installs the release its own update
//! feed offers, verified as usual, so a paired machine can't hand it a build.
//!
//! - `POST /peer/v1/update` `{ "version": "1.4.0" }`: start updating to that version.
//! - [`UpdateInfo`] in `GET /peer/v1/info`: the version, the release its feed offers, and how far
//!   the update is.

use std::sync::{Arc, Mutex, OnceLock};

use anyhow::{Context, bail};
use axum::extract::{Extension, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use superviser_core::app_update::{self, AppUpdateStatus, StagedAppUpdate};

use crate::events::AppEvent;
use crate::peers::server::{Conn, ServerState, error, paired};
use crate::state::App;

/// The version this machine restarts into once it is idle, when an update was asked for.
static RESTART_WHEN_IDLE: Mutex<Option<String>> = Mutex::new(None);

/// Whether this copy can replace itself (probes the disk, so once per run).
fn can_self_replace() -> bool {
    static CAN: OnceLock<bool> = OnceLock::new();
    *CAN.get_or_init(app_update::can_self_replace_bundle)
}

fn pending_restart() -> Option<String> {
    RESTART_WHEN_IDLE.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

fn set_pending_restart(version: Option<String>) {
    *RESTART_WHEN_IDLE.lock().unwrap_or_else(|e| e.into_inner()) = version;
}

/// A machine's app version and update progress, as paired machines see it.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct UpdateInfo {
    /// Newer release its update feed offers, if any.
    #[serde(default)]
    pub available: Option<String>,
    /// Version being downloaded or verified.
    #[serde(default)]
    pub downloading: Option<String>,
    /// Version downloaded and ready to install.
    #[serde(default)]
    pub ready: Option<String>,
    /// It restarts into `ready` by itself once nothing runs there.
    #[serde(default)]
    pub restart_when_idle: bool,
    /// It can install an update and restart by itself (a writable macOS app). Otherwise a
    /// downloaded update waits for someone to install it there.
    #[serde(default)]
    pub can_restart: bool,
    /// Why the last update attempt failed.
    #[serde(default)]
    pub error: Option<String>,
}

/// What asking a machine to update did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateStart {
    /// It already runs that version.
    AlreadyCurrent,
    /// Downloading (or already downloaded); it restarts when idle if it can.
    Started { can_restart: bool },
}

#[derive(Debug, Deserialize)]
struct UpdateRequest {
    version: String,
}

pub(crate) fn routes() -> Router<ServerState> {
    Router::new().route("/peer/v1/update", post(receive))
}

impl App {
    /// This machine's version and update progress for paired machines and Settings → Machines.
    pub fn update_info(&self) -> UpdateInfo {
        let status = self.app_update_status();
        let pending = pending_restart();
        let (downloading, ready, error) = match &status {
            AppUpdateStatus::Downloading { version, .. } | AppUpdateStatus::Verifying { version } => {
                (Some(version.clone()), None, None)
            }
            AppUpdateStatus::ReadyToInstall(staged) => (None, Some(staged.version().to_string()), None),
            AppUpdateStatus::Error(e) => (None, None, Some(e.clone())),
            AppUpdateStatus::Idle | AppUpdateStatus::Checking => (None, None, None),
        };
        let can_restart = match &status {
            AppUpdateStatus::ReadyToInstall(staged) => staged.can_relaunch_in_place(),
            _ => can_self_replace(),
        };
        UpdateInfo {
            available: self.available_app_update().map(|r| r.version),
            restart_when_idle: can_restart && pending.is_some(),
            downloading,
            ready,
            can_restart,
            error,
        }
    }

    /// Updates this machine to `version`: downloads it now and restarts into it once nothing
    /// runs (see [`Self::update_ready_to_restart`]). Refuses a version this machine's own update
    /// feed doesn't offer, so machines only ever move to a release each can verify.
    pub async fn update_to(self: &Arc<Self>, version: &str) -> anyhow::Result<UpdateStart> {
        let version = version.trim().trim_start_matches('v').to_string();
        let current = env!("CARGO_PKG_VERSION");
        let name = self.peer_display_name();
        if version == current {
            return Ok(UpdateStart::AlreadyCurrent);
        }
        if app_update::SemVer::parse(&version).is_none() {
            bail!("\"{version}\" isn't a version number.");
        }
        if !app_update::is_newer_version(&version, current) {
            bail!("{name} already runs v{current}, which is newer than v{version}.");
        }
        // Already on its way: keep it and just restart when idle.
        match self.app_update_status() {
            AppUpdateStatus::Downloading { version: v, .. } | AppUpdateStatus::Verifying { version: v } if v == version => {
                return Ok(self.mark_restart(&version));
            }
            AppUpdateStatus::ReadyToInstall(staged) if staged.version() == version => {
                return Ok(self.mark_restart(&version));
            }
            _ => {}
        }
        if self.available_app_update().is_none_or(|r| r.version != version) {
            self.check_app_update(true).await;
        }
        let offered = self.available_app_update().map(|r| r.version);
        match offered {
            Some(v) if v == version => {}
            Some(v) => {
                let hint = if app_update::is_prerelease_version(&version) && !app_update::is_prerelease_version(&v) {
                    " Turn on pre-release updates there (Settings → About) to get it."
                } else {
                    ""
                };
                bail!("{name}'s update feed offers v{v}, not v{version}.{hint}");
            }
            None => {
                let why = self.app_update_state().last_error.map(|e| format!(" ({e})")).unwrap_or_default();
                bail!("{name} doesn't see a release newer than v{current}{why}.");
            }
        }
        let start = self.mark_restart(&version);
        let app = self.clone();
        tokio::spawn(async move {
            if let Err(e) = app.download_and_stage_app_update().await {
                tracing::warn!("updating to v{version} failed: {e:#}");
                set_pending_restart(None);
                app.bus.emit(AppEvent::AppUpdate);
            }
        });
        Ok(start)
    }

    fn mark_restart(&self, version: &str) -> UpdateStart {
        set_pending_restart(Some(version.to_string()));
        self.bus.emit(AppEvent::AppUpdate);
        self.bus.emit(AppEvent::Peers);
        UpdateStart::Started { can_restart: self.update_info().can_restart }
    }

    /// Stops waiting to restart into a downloaded update (it stays downloaded).
    pub fn cancel_restart_when_idle(&self) {
        set_pending_restart(None);
        self.bus.emit(AppEvent::AppUpdate);
        self.bus.emit(AppEvent::Peers);
    }

    /// Whether nothing runs that a restart would cut off: no turns in any harness, no tasks from
    /// other machines, no model calls and no downloads.
    pub fn is_idle_for_restart(&self) -> bool {
        !self.chats.any_busy()
            && self.engines.all_busy().is_empty()
            && crate::peer_tasks::load_info(self).2 == 0
            && self.active_call_count() == 0
            && self.downloads.lock().unwrap_or_else(|e| e.into_inner()).is_empty()
    }

    /// The downloaded update to restart into now: one was asked for, it is downloaded, this copy
    /// can replace itself, and nothing runs. The app installs it and quits.
    pub fn update_ready_to_restart(&self) -> Option<StagedAppUpdate> {
        let pending = pending_restart()?;
        let AppUpdateStatus::ReadyToInstall(staged) = self.app_update_status() else {
            return None;
        };
        (staged.version() == pending && staged.can_relaunch_in_place() && self.is_idle_for_restart()).then_some(staged)
    }
}

async fn receive(State(st): State<ServerState>, Extension(conn): Extension<Conn>, Json(req): Json<UpdateRequest>) -> Response {
    let peer = match paired(&st.app, &conn) {
        Ok(p) => p,
        Err(r) => return r,
    };
    let name = st.app.peer_display_name();
    if !peer.grants.updates {
        return error(StatusCode::FORBIDDEN, format!("{name} doesn't take updates from {}.", peer.name));
    }
    tracing::info!("{} asked to update to v{}", peer.name, req.version);
    match st.app.update_to(&req.version).await {
        Ok(UpdateStart::AlreadyCurrent) => Json(json!({ "state": "current" })).into_response(),
        Ok(UpdateStart::Started { can_restart }) => {
            Json(json!({ "state": "started", "can_restart": can_restart })).into_response()
        }
        Err(e) => error(StatusCode::CONFLICT, format!("{e:#}")),
    }
}

/// Asks a paired machine to update to `version`.
pub async fn request_peer_update(app: &Arc<App>, peer_id: &str, version: &str) -> anyhow::Result<UpdateStart> {
    let peer = app.peers.paired_peer(peer_id).context("that machine isn't paired")?;
    let address = app.peers.address(peer_id).with_context(|| format!("{} is offline.", peer.name))?;
    let client = app.peers.client(peer_id)?;
    let resp = client
        .post(format!("https://{address}/peer/v1/update"))
        .json(&json!({ "version": version }))
        .send()
        .await
        .with_context(|| format!("couldn't reach {}", peer.name))?;
    let status = resp.status();
    let body: Value = resp.json().await.unwrap_or(Value::Null);
    if status == reqwest::StatusCode::NOT_FOUND {
        bail!("{}'s version can't be updated from here yet; update it there once.", peer.name);
    }
    if !status.is_success() {
        let msg = body["error"].as_str().map(str::to_string).unwrap_or_else(|| format!("{} answered {status}", peer.name));
        bail!("{msg}");
    }
    let start = match body["state"].as_str() {
        Some("current") => UpdateStart::AlreadyCurrent,
        _ => UpdateStart::Started { can_restart: body["can_restart"].as_bool().unwrap_or(false) },
    };
    if app.peers.check(peer_id).await {
        app.peers_changed().await;
    }
    Ok(start)
}

/// Updates this machine and every paired machine that takes updates from it, and is behind, to
/// `version`. Returns one line per machine that couldn't start.
pub async fn update_all(app: &Arc<App>, version: &str) -> Vec<String> {
    let mut problems = Vec::new();
    if app_update::is_newer_version(version, env!("CARGO_PKG_VERSION"))
        && let Err(e) = app.update_to(version).await
    {
        problems.push(format!("This machine: {e:#}"));
    }
    for v in app.peers.views() {
        let Some(info) = v.live.info.as_ref().filter(|_| v.live.online) else { continue };
        if !info.grants.updates || !app_update::is_newer_version(version, &info.version) {
            continue;
        }
        if let Err(e) = request_peer_update(app, &v.peer.id, version).await {
            problems.push(format!("{}: {e:#}", v.peer.name));
        }
    }
    problems
}

/// Newest version among this machine (its version or the release its feed offers) and the
/// online paired machines: what "Update all" moves everyone to.
pub fn target_version(app: &App) -> String {
    let mut best = app.available_app_update().map(|r| r.version).unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_string());
    for v in app.peers.views() {
        let Some(info) = v.live.info.as_ref().filter(|_| v.live.online) else { continue };
        for candidate in std::iter::once(&info.version).chain(info.update.as_ref().and_then(|u| u.available.as_ref())) {
            if app_update::is_newer_version(candidate, &best) {
                best = candidate.clone();
            }
        }
    }
    best
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::peers::{PeerGrants, PeerSettings};
    use superviser_core::paths::Paths;

    fn test_app(tag: &str) -> Arc<App> {
        let dir = std::env::temp_dir().join(format!("peer-upd-{tag}-{}-{}", std::process::id(), crate::peers::random_token()));
        let app = Arc::new(App::new_with_paths(Paths::at(&dir), false).unwrap());
        app.settings.lock().unwrap().peers = PeerSettings { enabled: true, name: tag.to_string(), port: 0 };
        app
    }

    #[tokio::test]
    async fn refuses_versions_that_are_not_newer() {
        let app = test_app("Solo");
        assert_eq!(app.update_to(env!("CARGO_PKG_VERSION")).await.unwrap(), UpdateStart::AlreadyCurrent);
        let err = app.update_to("0.0.1").await.unwrap_err();
        assert!(format!("{err:#}").contains("newer than v0.0.1"), "{err:#}");
        assert!(app.update_to("soon").await.is_err());
        assert!(pending_restart().is_none());
    }

    #[test]
    fn idle_with_nothing_running_and_no_restart_without_a_request() {
        let app = test_app("Idle");
        assert!(app.is_idle_for_restart());
        assert!(app.update_ready_to_restart().is_none());
        let info = app.update_info();
        assert!(!info.restart_when_idle && info.downloading.is_none() && info.ready.is_none());
    }

    /// Only paired machines with the updates grant may ask; the answer says why not.
    #[tokio::test]
    async fn remote_update_needs_the_grant() {
        // SAFETY: tests in this crate don't read the environment concurrently with this write.
        unsafe { std::env::set_var("SUPERVISER_NO_MDNS", "1") };
        let a = test_app("Asker");
        let b = test_app("Updated");
        a.peers.start(&a).await.unwrap();
        b.peers.start(&b).await.unwrap();
        let b_addr = format!("127.0.0.1:{}", b.peers.port().unwrap());
        let code = b.peers.open_pairing(PeerGrants::default());
        let peer_b = a.peers.pair_with(&a, &b_addr, &code).await.unwrap();
        let peer_a = b.peers.paired().pop().unwrap();

        let err = request_peer_update(&a, &peer_b.id, "999.0.0").await.unwrap_err();
        assert!(format!("{err:#}").contains("doesn't take updates from Asker"), "{err:#}");

        b.peers.set_grants(&peer_a.id, PeerGrants { updates: true, ..Default::default() });
        // Its own version: nothing to do.
        let done = request_peer_update(&a, &peer_b.id, env!("CARGO_PKG_VERSION")).await.unwrap();
        assert_eq!(done, UpdateStart::AlreadyCurrent);
        // An older version is refused, with the reason.
        let err = request_peer_update(&a, &peer_b.id, "0.0.1").await.unwrap_err();
        assert!(format!("{err:#}").contains("newer than v0.0.1"), "{err:#}");

        // The info paired machines poll carries the update state.
        a.peers.check(&peer_b.id).await;
        let info = a.peers.live(&peer_b.id).unwrap().info.unwrap();
        assert!(info.grants.updates);
        assert!(info.update.is_some());
        a.peers.stop();
        b.peers.stop();
    }
}
