//! Tasks sent to paired machines (Settings → Machines).
//!
//! A task carries a prompt, the project it's for (matched on the other machine by id, then Git
//! remote, then name), the commit this checkout is at, unpushed commits as a Git bundle and
//! uncommitted changes as a patch. The receiving machine, if it granted tasks to the sender,
//! starts a thread in a fresh worktree at that commit (asking first when the grant is "Ask each
//! time"), under its own project rules, sandbox and guard. When the thread finishes, its changes
//! since that commit go back as a patch the sender can apply.
//!
//! Only the sending machine polls; the receiving machine never calls back.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex, Weak};

use anyhow::{Context, bail};
use axum::Json;
use axum::Router;
use axum::body::Body;
use axum::extract::{DefaultBodyLimit, Extension, Path as UrlPath, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use entropy::{ApprovalPolicy, ChatStore, OutputCallback, ToolProvider};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use superviser_core::paths::Paths;
use superviser_core::sandbox::Isolation;
use tokio::sync::watch;

use crate::agent::{self, TurnOptions};
use crate::events::AppEvent;
use crate::git;
use crate::peers::server::{Conn, ServerState, error, paired};
use crate::peers::{PeerInfo, PeerPreference, PairedPeer, TaskGrant, now_secs, random_token, slug};
use crate::state::{App, ChatWorktree};
use crate::threads::{ThreadEvent, extract_message_text, truncate_chars};

/// Largest task request body (bundle and patch are base64 inside it).
const MAX_REQUEST_BYTES: usize = 72 << 20;
/// Largest bundle plus patch a task may carry.
const MAX_CHANGES_BYTES: usize = 50 << 20;
const MAX_PROMPT_CHARS: usize = 120_000;
const MAX_SUMMARY_CHARS: usize = 4_000;
/// Keep this many finished tasks each way.
const KEEP_FINISHED: usize = 50;
/// Polls that may fail to fetch a finished task's changes before it is settled without them.
const PATCH_FETCH_RETRIES: u32 = 5;

// ---- Wire ----

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProjectHint {
    pub id: String,
    pub name: String,
    /// Normalized `origin` URL (`github.com/owner/repo`).
    #[serde(default)]
    pub remote: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskRequest {
    /// Chosen by the sender (hex).
    pub id: String,
    pub title: String,
    pub prompt: String,
    pub project: ProjectHint,
    /// Model alias to prefer there, if it's loaded.
    #[serde(default)]
    pub model: Option<String>,
    pub base_commit: String,
    #[serde(default)]
    pub bundle: Option<String>,
    #[serde(default)]
    pub patch: Option<String>,
    /// Title of the thread it was sent from.
    #[serde(default)]
    pub origin: String,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TaskState {
    AwaitingApproval,
    Declined,
    Running,
    Done,
    Failed,
    Cancelled,
}

impl TaskState {
    pub fn is_final(self) -> bool {
        matches!(self, Self::Declined | Self::Done | Self::Failed | Self::Cancelled)
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::AwaitingApproval => "Waiting for approval",
            Self::Declined => "Declined",
            Self::Running => "Running",
            Self::Done => "Done",
            Self::Failed => "Failed",
            Self::Cancelled => "Cancelled",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskStatus {
    pub id: String,
    pub state: TaskState,
    #[serde(default)]
    pub summary: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub has_patch: bool,
    /// What it's doing before the thread starts ("Loading model…").
    #[serde(default)]
    pub progress: Option<String>,
    /// Project name on the receiving machine.
    #[serde(default)]
    pub project: String,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub branch: Option<String>,
}

// ---- Records ----

/// A task another machine sent here.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IncomingTask {
    pub id: String,
    pub from_peer: String,
    pub from_name: String,
    pub title: String,
    pub prompt: String,
    #[serde(default)]
    pub origin: String,
    pub project_id: String,
    pub project_name: String,
    pub base_commit: String,
    #[serde(default)]
    pub model_hint: Option<String>,
    pub state: TaskState,
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub worktree: Option<PathBuf>,
    #[serde(default)]
    pub branch: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub summary: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub has_patch: bool,
    #[serde(default)]
    pub progress: Option<String>,
    pub received: u64,
    #[serde(default)]
    pub started: Option<u64>,
    pub updated: u64,
}

impl IncomingTask {
    fn status(&self) -> TaskStatus {
        TaskStatus {
            id: self.id.clone(),
            state: self.state,
            summary: self.summary.clone(),
            error: self.error.clone(),
            has_patch: self.has_patch,
            progress: self.progress.clone(),
            project: self.project_name.clone(),
            model: self.model.clone(),
            branch: self.branch.clone(),
        }
    }
}

/// A task this machine sent to another.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OutgoingTask {
    pub id: String,
    pub peer_id: String,
    pub peer_name: String,
    pub title: String,
    pub project_id: String,
    /// The thread it was sent from, if any; results are noted there.
    #[serde(default)]
    pub origin_session: Option<String>,
    pub state: TaskState,
    #[serde(default)]
    pub summary: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub branch: Option<String>,
    /// Project name on the other machine.
    #[serde(default)]
    pub remote_project: String,
    /// What it's doing there before the thread starts.
    #[serde(default)]
    pub progress: Option<String>,
    /// The result patch is saved here.
    #[serde(default)]
    pub has_patch: bool,
    #[serde(default)]
    pub applied: bool,
    pub sent: u64,
    pub updated: u64,
    /// Polls in a row that couldn't reach the machine.
    #[serde(default)]
    pub misses: u32,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Store {
    #[serde(default)]
    incoming: Vec<IncomingTask>,
    #[serde(default)]
    outgoing: Vec<OutgoingTask>,
}

pub struct PeerTasks {
    dir: PathBuf,
    store_path: PathBuf,
    inner: Mutex<Store>,
}

fn valid_id(id: &str) -> bool {
    (8..=64).contains(&id.len()) && id.chars().all(|c| c.is_ascii_hexdigit())
}

impl PeerTasks {
    pub fn new(paths: &Paths) -> Self {
        let store_path = paths.data.join("peer-tasks.json");
        let store = std::fs::read(&store_path)
            .ok()
            .and_then(|b| serde_json::from_slice::<Store>(&b).ok())
            .unwrap_or_default();
        Self { dir: paths.data.join("peer-tasks"), store_path, inner: Mutex::new(store) }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Store> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn save(&self) {
        let (bytes, trimmed_in, trimmed_out) = {
            let mut store = self.lock();
            let ins = trim_finished(&mut store.incoming, |t| t.state.is_final(), |t| t.updated);
            let outs = trim_finished(&mut store.outgoing, |t| t.state.is_final(), |t| t.updated);
            (serde_json::to_vec_pretty(&*store), ins, outs)
        };
        // Trimmed tasks' files (patches up to MAX_CHANGES_BYTES) go with them.
        for t in trimmed_in {
            let _ = std::fs::remove_dir_all(self.incoming_dir(&t.id));
        }
        for t in trimmed_out {
            let _ = std::fs::remove_file(self.outgoing_patch(&t.id));
        }
        match bytes {
            Ok(b) => {
                if let Err(e) = superviser_core::paths::write_private(&self.store_path, &b) {
                    tracing::warn!("saving machine tasks: {e}");
                }
            }
            Err(e) => tracing::warn!("saving machine tasks: {e}"),
        }
    }

    /// Newest first.
    pub fn incoming(&self) -> Vec<IncomingTask> {
        let mut v = self.lock().incoming.clone();
        v.sort_by_key(|t| std::cmp::Reverse(t.received));
        v
    }

    /// Newest first.
    pub fn outgoing(&self) -> Vec<OutgoingTask> {
        let mut v = self.lock().outgoing.clone();
        v.sort_by_key(|t| std::cmp::Reverse(t.sent));
        v
    }

    pub fn outgoing_task(&self, id: &str) -> Option<OutgoingTask> {
        self.lock().outgoing.iter().find(|t| t.id == id).cloned()
    }

    /// Incoming tasks waiting for approval here.
    pub fn awaiting_approval(&self) -> usize {
        self.lock().incoming.iter().filter(|t| t.state == TaskState::AwaitingApproval).count()
    }

    fn running_incoming(&self) -> usize {
        self.lock().incoming.iter().filter(|t| t.state == TaskState::Running).count()
    }

    /// Whether a thread here runs a task from another machine (its turn notifications go to
    /// the machine that sent it instead).
    pub fn is_incoming_session(&self, session_id: &str) -> bool {
        self.lock().incoming.iter().any(|t| t.session_id.as_deref() == Some(session_id) && t.state == TaskState::Running)
    }

    fn incoming_dir(&self, id: &str) -> PathBuf {
        self.dir.join(format!("in-{id}"))
    }

    fn outgoing_patch(&self, id: &str) -> PathBuf {
        self.dir.join(format!("out-{id}.patch"))
    }

    fn update_incoming(&self, from_peer: &str, id: &str, f: impl FnOnce(&mut IncomingTask)) -> Option<IncomingTask> {
        let out = {
            let mut store = self.lock();
            let t = store.incoming.iter_mut().find(|t| t.id == id && t.from_peer == from_peer)?;
            f(t);
            t.updated = now_secs();
            t.clone()
        };
        self.save();
        Some(out)
    }

    fn update_outgoing(&self, id: &str, f: impl FnOnce(&mut OutgoingTask)) -> Option<OutgoingTask> {
        let out = {
            let mut store = self.lock();
            let t = store.outgoing.iter_mut().find(|t| t.id == id)?;
            f(t);
            t.updated = now_secs();
            t.clone()
        };
        self.save();
        Some(out)
    }

    /// Removes finished tasks (and their saved files) from the lists.
    pub fn clear_finished(&self) {
        let (ins, outs) = {
            let mut store = self.lock();
            let ins: Vec<String> = store.incoming.iter().filter(|t| t.state.is_final()).map(|t| t.id.clone()).collect();
            let outs: Vec<String> = store.outgoing.iter().filter(|t| t.state.is_final()).map(|t| t.id.clone()).collect();
            store.incoming.retain(|t| !t.state.is_final());
            store.outgoing.retain(|t| !t.state.is_final());
            (ins, outs)
        };
        for id in ins {
            let _ = std::fs::remove_dir_all(self.incoming_dir(&id));
        }
        for id in outs {
            let _ = std::fs::remove_file(self.outgoing_patch(&id));
        }
        self.save();
    }
}

/// Drops all but the newest [`KEEP_FINISHED`] finished entries, returning the dropped ones.
fn trim_finished<T>(list: &mut Vec<T>, is_final: impl Fn(&T) -> bool, updated: impl Fn(&T) -> u64) -> Vec<T> {
    let finished = list.iter().filter(|t| is_final(t)).count();
    if finished <= KEEP_FINISHED {
        return Vec::new();
    }
    let mut stamps: Vec<u64> = list.iter().filter(|t| is_final(t)).map(&updated).collect();
    stamps.sort_unstable();
    let cutoff = stamps[finished - KEEP_FINISHED];
    let (kept, dropped): (Vec<T>, Vec<T>) = std::mem::take(list).into_iter().partition(|t| !is_final(t) || updated(t) >= cutoff);
    *list = kept;
    dropped
}

// ---- Receiving side ----

pub(crate) fn routes() -> Router<ServerState> {
    Router::new()
        .route("/peer/v1/tasks", post(receive))
        .route("/peer/v1/tasks/{id}", get(status))
        .route("/peer/v1/tasks/{id}/patch", get(result_patch))
        .route("/peer/v1/tasks/{id}/cancel", post(cancel))
        .layer(DefaultBodyLimit::max(MAX_REQUEST_BYTES))
}

/// `origin` URL of a checkout, read from its Git config without running Git.
pub(crate) fn origin_remote(root: &Path) -> Option<String> {
    let text = std::fs::read_to_string(root.join(".git").join("config")).ok()?;
    let mut in_origin = false;
    for line in text.lines().map(str::trim) {
        if line.starts_with('[') {
            in_origin = line.replace(' ', "").eq_ignore_ascii_case("[remote\"origin\"]");
        } else if in_origin
            && let Some((k, v)) = line.split_once('=')
            && k.trim().eq_ignore_ascii_case("url")
        {
            return Some(git::normalize_remote_url(v.trim()));
        }
    }
    None
}

/// The local project a task is for: same id, else same Git remote, else same name.
fn match_project(app: &App, hint: &ProjectHint) -> Option<(String, String)> {
    let projects = app.settings.lock().unwrap_or_else(|e| e.into_inner()).projects.clone();
    if let Some(p) = projects.iter().find(|p| p.id == hint.id) {
        return Some((p.id.clone(), p.name.clone()));
    }
    if let Some(remote) = hint.remote.as_deref().filter(|r| !r.is_empty())
        && let Some(p) = projects.iter().find(|p| origin_remote(p.main()).as_deref() == Some(remote))
    {
        return Some((p.id.clone(), p.name.clone()));
    }
    projects
        .iter()
        .find(|p| p.name.trim().eq_ignore_ascii_case(hint.name.trim()))
        .map(|p| (p.id.clone(), p.name.clone()))
}

async fn receive(State(st): State<ServerState>, Extension(conn): Extension<Conn>, Json(req): Json<TaskRequest>) -> Response {
    let app = &st.app;
    let peer = match paired(app, &conn) {
        Ok(p) => p,
        Err(r) => return r,
    };
    let here = app.peer_display_name();
    if peer.grants.tasks == TaskGrant::Off {
        return error(StatusCode::FORBIDDEN, format!("{here} doesn't take tasks from this machine. Allow it in Settings → Machines on {here}."));
    }
    if !valid_id(&req.id) {
        return error(StatusCode::BAD_REQUEST, "bad task id");
    }
    if let Some(existing) = app.peer_tasks.lock().incoming.iter().find(|t| t.id == req.id && t.from_peer == peer.id) {
        return Json(existing.status()).into_response();
    }
    let prompt = req.prompt.trim();
    if prompt.is_empty() || prompt.chars().count() > MAX_PROMPT_CHARS {
        return error(StatusCode::BAD_REQUEST, "The task needs a prompt (at most 120,000 characters).");
    }
    if !req.base_commit.chars().all(|c| c.is_ascii_hexdigit()) || !(7..=64).contains(&req.base_commit.len()) {
        return error(StatusCode::BAD_REQUEST, "bad base commit");
    }
    let Some((project_id, project_name)) = match_project(app, &req.project) else {
        return error(
            StatusCode::NOT_FOUND,
            format!("{here} has no project matching {}. Add it there first (a clone of the same repository).", req.project.name),
        );
    };
    let decode = |field: &Option<String>| -> Result<Option<Vec<u8>>, Response> {
        match field.as_deref().filter(|s| !s.is_empty()) {
            None => Ok(None),
            Some(s) => B64.decode(s).map(Some).map_err(|_| error(StatusCode::BAD_REQUEST, "bad attachment")),
        }
    };
    let (bundle, patch) = match (decode(&req.bundle), decode(&req.patch)) {
        (Ok(b), Ok(p)) => (b, p),
        (Err(r), _) | (_, Err(r)) => return r,
    };
    let dir = app.peer_tasks.incoming_dir(&req.id);
    let write = || -> std::io::Result<()> {
        std::fs::create_dir_all(&dir)?;
        if let Some(b) = &bundle {
            std::fs::write(dir.join("changes.bundle"), b)?;
        }
        if let Some(p) = &patch {
            std::fs::write(dir.join("changes.patch"), p)?;
        }
        Ok(())
    };
    if let Err(e) = write() {
        return error(StatusCode::INSUFFICIENT_STORAGE, format!("couldn't save the task: {e}"));
    }
    let ask = peer.grants.tasks == TaskGrant::Ask;
    let now = now_secs();
    let task = IncomingTask {
        id: req.id.clone(),
        from_peer: peer.id.clone(),
        from_name: peer.name.clone(),
        title: truncate_chars(req.title.trim(), 120),
        prompt: prompt.to_string(),
        origin: truncate_chars(req.origin.trim(), 120),
        project_id,
        project_name,
        base_commit: req.base_commit.clone(),
        model_hint: req.model.clone().filter(|m| !m.trim().is_empty()),
        state: if ask { TaskState::AwaitingApproval } else { TaskState::Running },
        session_id: None,
        worktree: None,
        branch: None,
        model: None,
        summary: None,
        error: None,
        has_patch: false,
        progress: None,
        received: now,
        started: None,
        updated: now,
    };
    app.peer_tasks.lock().incoming.push(task.clone());
    app.peer_tasks.save();
    if ask {
        crate::notify::send_system_notification(
            &format!("{} sent a task", peer.name),
            Some(&task.project_name),
            &format!("{} — approve or decline it in Settings → Machines.", task.title),
            false,
        );
    } else {
        let app = app.clone();
        let (from, id) = (peer.id.clone(), req.id.clone());
        tokio::spawn(async move { start_incoming(&app, &from, &id).await });
    }
    app.bus.emit(AppEvent::Peers);
    Json(task.status()).into_response()
}

fn find_incoming(app: &App, conn: &Conn, id: &str) -> Result<IncomingTask, Response> {
    let peer = paired(app, conn)?;
    app.peer_tasks
        .lock()
        .incoming
        .iter()
        .find(|t| t.id == id && t.from_peer == peer.id)
        .cloned()
        .ok_or_else(|| error(StatusCode::NOT_FOUND, "no such task"))
}

async fn status(State(st): State<ServerState>, Extension(conn): Extension<Conn>, UrlPath(id): UrlPath<String>) -> Response {
    match find_incoming(&st.app, &conn, &id) {
        Ok(t) => Json(t.status()).into_response(),
        Err(r) => r,
    }
}

async fn result_patch(State(st): State<ServerState>, Extension(conn): Extension<Conn>, UrlPath(id): UrlPath<String>) -> Response {
    let t = match find_incoming(&st.app, &conn, &id) {
        Ok(t) => t,
        Err(r) => return r,
    };
    match std::fs::read(st.app.peer_tasks.incoming_dir(&t.id).join("result.patch")) {
        Ok(bytes) => ([(header::CONTENT_TYPE, "text/x-diff")], Body::from(bytes)).into_response(),
        Err(_) => error(StatusCode::NOT_FOUND, "no changes"),
    }
}

async fn cancel(State(st): State<ServerState>, Extension(conn): Extension<Conn>, UrlPath(id): UrlPath<String>) -> Response {
    let t = match find_incoming(&st.app, &conn, &id) {
        Ok(t) => t,
        Err(r) => return r,
    };
    Json(cancel_incoming(&st.app, &t).status()).into_response()
}

fn cancel_incoming(app: &App, t: &IncomingTask) -> IncomingTask {
    if t.state.is_final() {
        return t.clone();
    }
    if let Some(sid) = &t.session_id {
        app.chats.stop(sid);
    }
    let out = app
        .peer_tasks
        .update_incoming(&t.from_peer, &t.id, |t| t.state = TaskState::Cancelled)
        .unwrap_or_else(|| t.clone());
    app.bus.emit(AppEvent::Peers);
    out
}

/// Approves a task waiting here and starts it.
pub fn approve(app: &Arc<App>, from_peer: &str, id: &str) {
    let mut approved = false;
    let Some(_) = app.peer_tasks.update_incoming(from_peer, id, |t| {
        if t.state == TaskState::AwaitingApproval {
            t.state = TaskState::Running;
            approved = true;
        }
    }) else {
        return;
    };
    app.bus.emit(AppEvent::Peers);
    // Only the call that made the change starts the task, so a double click can't start it twice.
    if approved {
        let app = app.clone();
        let (from, id) = (from_peer.to_string(), id.to_string());
        tokio::spawn(async move { start_incoming(&app, &from, &id).await });
    }
}

pub fn decline(app: &App, from_peer: &str, id: &str) {
    app.peer_tasks.update_incoming(from_peer, id, |t| {
        if t.state == TaskState::AwaitingApproval {
            t.state = TaskState::Declined;
        }
    });
    let _ = std::fs::remove_dir_all(app.peer_tasks.incoming_dir(id));
    app.bus.emit(AppEvent::Peers);
}

/// Stops a task running here (from Settings → Machines).
pub fn stop_incoming(app: &App, from_peer: &str, id: &str) {
    let t = app.peer_tasks.lock().incoming.iter().find(|t| t.id == id && t.from_peer == from_peer).cloned();
    if let Some(t) = t {
        cancel_incoming(app, &t);
    }
}

async fn start_incoming(app: &Arc<App>, from_peer: &str, id: &str) {
    let result = start_incoming_inner(app, from_peer, id).await;
    if let Err(e) = result {
        app.peer_tasks.update_incoming(from_peer, id, |t| {
            t.state = TaskState::Failed;
            t.error = Some(format!("{e:#}"));
        });
    }
    let _ = std::fs::remove_file(app.peer_tasks.incoming_dir(id).join("changes.bundle"));
    let _ = std::fs::remove_file(app.peer_tasks.incoming_dir(id).join("changes.patch"));
    app.bus.emit(AppEvent::Peers);
}

/// The local model a task runs on: the requested one if it's loaded, else any loaded model
/// (a task never swaps out a model that's in use here), else it loads the requested model if
/// it's installed here, or this machine's default model.
async fn task_model(app: &Arc<App>, from_peer: &str, id: &str, hint: Option<&str>) -> anyhow::Result<String> {
    let loaded = app.loaded_models();
    let matches = |m: &superviser_core::installed::InstalledModel, h: &str| m.alias == h || m.id == h || m.alias.eq_ignore_ascii_case(h);
    if let Some(h) = hint
        && let Some((m, _)) = loaded.iter().find(|(m, _)| matches(m, h))
    {
        return Ok(m.id.clone());
    }
    if let Some((m, _)) = loaded.iter().find(|(m, _)| !crate::peers::is_remote_model_id(&m.id)) {
        return Ok(m.id.clone());
    }
    let installed = app.installed();
    let wanted = hint.and_then(|h| installed.iter().find(|m| matches(m, h))).map(|m| m.alias.clone());
    let label = wanted.clone().unwrap_or_else(|| "a model".into());
    app.peer_tasks.update_incoming(from_peer, id, |t| t.progress = Some(format!("Loading {label}…")));
    app.bus.emit(AppEvent::Peers);
    let res = app.ensure_model_loaded(wanted.clone()).await;
    app.peer_tasks.update_incoming(from_peer, id, |t| t.progress = None);
    if let Err(e) = res {
        bail!("Couldn't load a model on {}: {e}", app.peer_display_name());
    }
    let loaded = app.loaded_models();
    wanted
        .as_deref()
        .and_then(|w| loaded.iter().find(|(m, _)| m.alias == w))
        .or_else(|| loaded.iter().find(|(m, _)| !crate::peers::is_remote_model_id(&m.id)))
        .map(|(m, _)| m.id.clone())
        .with_context(|| format!("No model is loaded on {}.", app.peer_display_name()))
}

fn still_running(app: &App, from_peer: &str, id: &str) -> bool {
    app.peer_tasks
        .lock()
        .incoming
        .iter()
        .any(|t| t.id == id && t.from_peer == from_peer && t.state == TaskState::Running)
}

async fn start_incoming_inner(app: &Arc<App>, from_peer: &str, id: &str) -> anyhow::Result<()> {
    let t = app
        .peer_tasks
        .lock()
        .incoming
        .iter()
        .find(|t| t.id == id && t.from_peer == from_peer)
        .cloned()
        .context("the task is gone")?;
    if t.state != TaskState::Running || t.session_id.is_some() {
        return Ok(());
    }
    let here = app.peer_display_name();
    let proj = app.project(&t.project_id).context("that project was removed here")?;
    if !git::status(proj.main()).await.is_repo {
        bail!("{} isn't a Git repository on {here}.", proj.name);
    }
    let model = task_model(app, from_peer, id, t.model_hint.as_deref()).await?;
    // Loading a model can take minutes; the task may have been cancelled meanwhile.
    if !still_running(app, from_peer, id) {
        return Ok(());
    }

    let dir = app.peer_tasks.incoming_dir(id);
    if !git::commit_exists(proj.main(), &t.base_commit).await {
        let bundle = dir.join("changes.bundle");
        if bundle.exists() {
            git::import_bundle(proj.main(), &bundle, &format!("task-{id}")).await?;
        }
        if !git::commit_exists(proj.main(), &t.base_commit).await {
            bail!(
                "{here}'s copy of {} doesn't have commit {}. Pull there, or push from {}.",
                proj.name,
                &t.base_commit[..t.base_commit.len().min(10)],
                t.from_name
            );
        }
    }
    let wt = git::create_worktree(
        proj.main(),
        &app.paths.worktrees_dir(),
        &proj.name,
        &format!("from-{}-{}", slug(&t.from_name), t.title),
        Some(&t.base_commit),
    )
    .await?;
    let worktree = ChatWorktree { path: wt.path.clone(), branch: wt.branch.clone(), base_branch: wt.base_branch.clone() };
    let cleanup = |e: anyhow::Error| {
        let (main, wts, path) = (proj.main().to_path_buf(), app.paths.worktrees_dir(), wt.path.clone());
        async move {
            let _ = git::remove_worktree(&main, &wts, &path, true).await;
            Err::<(), _>(e)
        }
    };
    let patch = dir.join("changes.patch");
    if patch.exists()
        && let Err(e) = git::apply_patch(&wt.path, &patch, false).await
    {
        return cleanup(e.context(format!("{}'s uncommitted changes don't apply here", t.from_name))).await;
    }
    // In a Linux VM the worktree's Git metadata (in the main checkout) isn't mounted.
    let vm_note = if proj.isolation == Isolation::LinuxVm {
        " Git commands can't see this worktree's history inside the Linux VM; that's expected, the changes are collected outside it."
    } else {
        ""
    };
    let prompt = format!(
        "[Task from {from} · {title}]\n\n{prompt}\n\n---\nYou're working in a fresh worktree of this project on {here}, at the same commit and with the same uncommitted changes as on {from}. When you're done, say briefly what you changed and anything left to do. Your changes go back to {from} automatically; don't commit, push or open a pull request unless the task asks for it.{vm_note}",
        from = t.from_name,
        title = t.title,
        prompt = t.prompt,
    );
    let sid = match agent::send_with_options(
        app.clone(),
        &t.project_id,
        None,
        &prompt,
        &[],
        &model,
        TurnOptions { worktree: Some(worktree), ..TurnOptions::default() },
    ) {
        Ok(sid) => sid,
        Err(e) => return cleanup(e).await,
    };
    let _ = app.set_chat_model(&t.project_id, &sid, Some(model.clone()));
    let title = format!("From {}: {}", t.from_name, t.title);
    let _ = app.set_chat_title(&t.project_id, &sid, Some(title.clone()));
    let model_name = app.find_model(&model).map(|m| m.alias).unwrap_or_else(|| model.clone());
    let rec = app.peer_tasks.update_incoming(from_peer, id, |rec| {
        rec.session_id = Some(sid.clone());
        rec.worktree = Some(wt.path.clone());
        rec.branch = Some(wt.branch.clone());
        rec.model = Some(model_name);
        rec.started = Some(now_secs());
    });
    // Cancelled (or given up on) while starting: don't leave the thread running.
    if rec.is_none_or(|r| r.state != TaskState::Running) {
        app.chats.stop(&sid);
    }
    app.bus.emit(AppEvent::Thread(ThreadEvent::Created {
        project_id: t.project_id.clone(),
        session_id: sid,
        parent_project_id: None,
        parent_session_id: None,
        title,
        harness: "builtin".into(),
        role: None,
        worktree_branch: Some(wt.branch),
    }));
    Ok(())
}

/// Last assistant message of a thread (its answer), and whether the thread ended on one.
fn last_answer(app: &App, project_id: &str, session_id: &str) -> (Option<String>, bool) {
    let Ok(chat) = ChatStore::in_data_dir(&app.paths.data).load(project_id, session_id) else {
        return (None, false);
    };
    let ended_on_answer = chat.messages.last().and_then(|m| m["role"].as_str()) == Some("assistant");
    let answer = chat
        .messages
        .iter()
        .rev()
        .filter(|m| m["role"].as_str() == Some("assistant"))
        .map(|m| extract_message_text(&m["content"]).trim().to_string())
        .find(|t| !t.is_empty());
    (answer.map(|a| truncate_chars(&a, MAX_SUMMARY_CHARS)), ended_on_answer)
}

/// Finishes incoming tasks whose thread went idle; returns whether any did.
async fn tick_incoming(app: &Arc<App>) -> bool {
    // Started but never got a thread (the app quit while setting it up).
    let stuck: Vec<(String, String)> = app
        .peer_tasks
        .lock()
        .incoming
        .iter()
        .filter(|t| t.state == TaskState::Running && t.session_id.is_none())
        .filter(|t| now_secs().saturating_sub(t.updated) > 600)
        .map(|t| (t.from_peer.clone(), t.id.clone()))
        .collect();
    for (from, id) in &stuck {
        app.peer_tasks.update_incoming(from, id, |t| {
            t.state = TaskState::Failed;
            t.error = Some("Interrupted before it started. Send it again.".into());
        });
    }
    let running: Vec<IncomingTask> = app
        .peer_tasks
        .lock()
        .incoming
        .iter()
        .filter(|t| t.state == TaskState::Running && t.session_id.is_some())
        .cloned()
        .collect();
    let mut changed = !stuck.is_empty();
    for t in running {
        let sid = t.session_id.clone().unwrap_or_default();
        if app.chats.busy(&sid) {
            continue;
        }
        let (summary, ended_on_answer) = last_answer(app, &t.project_id, &sid);
        let waited = now_secs().saturating_sub(t.started.unwrap_or(t.updated));
        // A turn that just started may not show as busy yet.
        if !ended_on_answer && waited < 60 {
            continue;
        }
        let mut has_patch = false;
        let mut err = None;
        if let Some(wt) = t.worktree.as_deref().filter(|p| p.exists()) {
            let dir = app.peer_tasks.incoming_dir(&t.id);
            let _ = std::fs::create_dir_all(&dir);
            match git::diff_since(wt, &t.base_commit, &dir.join("result.tmp")).await {
                Ok(Some(bytes)) => match std::fs::write(dir.join("result.patch"), bytes) {
                    Ok(()) => has_patch = true,
                    Err(e) => err = Some(format!("couldn't save the changes: {e}")),
                },
                Ok(None) => {}
                Err(e) => err = Some(format!("{e:#}")),
            }
        }
        app.peer_tasks.update_incoming(&t.from_peer, &t.id, |rec| {
            rec.summary = summary;
            rec.has_patch = has_patch;
            match err {
                Some(e) => {
                    rec.state = TaskState::Failed;
                    rec.error = Some(e);
                }
                None => rec.state = TaskState::Done,
            }
        });
        changed = true;
    }
    changed
}

// ---- Sending side ----

/// What to send.
#[derive(Debug, Clone, Default)]
pub struct SendOptions {
    pub project_id: String,
    /// The thread it's sent from: its worktree is the checkout sent, and results are noted there.
    pub session_id: Option<String>,
    /// Machine name or id; `None` picks one.
    pub machine: Option<String>,
    pub prompt: String,
    pub title: Option<String>,
    /// Model alias to prefer there.
    pub model: Option<String>,
    /// Include uncommitted changes (unpushed commits always go, the task starts from them).
    pub send_changes: bool,
}

fn score(peer: &PairedPeer, info: &PeerInfo, model: Option<&str>) -> i64 {
    let mut s: i64 = match peer.preference {
        PeerPreference::Prefer => 100,
        PeerPreference::Normal => 0,
        PeerPreference::LessOften => -50,
        PeerPreference::ManualOnly => -1000,
    };
    if let Some(m) = model
        && info.models.iter().any(|x| x.loaded && (x.alias == m || x.id == m))
    {
        s += 50;
    }
    s += if info.has_loaded_model {
        20
    } else if info.has_installed_model {
        -10 // it loads one first
    } else {
        -200
    };
    s -= 10 * info.busy_calls as i64;
    s -= 25 * info.tasks_running as i64;
    s += (info.total_memory >> 33) as i64; // +1 per 8 GB
    s
}

/// The machine a task goes to: the named one, or the best of those that take tasks from here.
pub fn pick_machine(app: &App, machine: Option<&str>, model: Option<&str>) -> anyhow::Result<(PairedPeer, PeerInfo)> {
    let views = app.peers.views();
    if let Some(name) = machine.map(str::trim).filter(|s| !s.is_empty()) {
        let view = views
            .iter()
            .find(|v| v.peer.id == name || v.peer.name.eq_ignore_ascii_case(name) || slug(&v.peer.name) == slug(name))
            .with_context(|| format!("No paired machine is called {name}. Pair it in Settings → Machines."))?;
        let info = view
            .live
            .info
            .clone()
            .filter(|_| view.live.online)
            .with_context(|| format!("{} isn't reachable right now.", view.peer.name))?;
        if info.grants.tasks == TaskGrant::Off {
            bail!("{0} doesn't take tasks from this machine. Allow it in Settings → Machines on {0}.", view.peer.name);
        }
        return Ok((view.peer.clone(), info));
    }
    views
        .iter()
        .filter(|v| v.live.online && v.peer.preference != PeerPreference::ManualOnly)
        .filter_map(|v| v.live.info.clone().filter(|i| i.grants.tasks != TaskGrant::Off).map(|i| (v.peer.clone(), i)))
        .max_by_key(|(p, i)| score(p, i, model))
        .context("No paired machine takes tasks from this one right now. On the other machine, allow tasks in Settings → Machines.")
}

/// Sends a task to a paired machine.
pub async fn send(app: &Arc<App>, opts: SendOptions) -> anyhow::Result<OutgoingTask> {
    if !app.peers.is_running() {
        bail!("Machines is off. Turn it on in Settings → Machines.");
    }
    let prompt = opts.prompt.trim();
    if prompt.is_empty() {
        bail!("Say what the task is.");
    }
    let (peer, info) = pick_machine(app, opts.machine.as_deref(), opts.model.as_deref())?;
    let proj = app.project(&opts.project_id).context("that project no longer exists")?;
    let root = opts
        .session_id
        .as_deref()
        .and_then(|sid| app.chat_worktree(&proj.id, sid))
        .map(|w| w.path)
        .filter(|p| p.exists())
        .unwrap_or_else(|| proj.main().to_path_buf());
    if !git::status(&root).await.is_repo {
        bail!("Only Git projects can be sent to another machine.");
    }
    let changes = git::collect_changes(&root, &app.peer_tasks.dir.join("scratch")).await?;
    let patch = changes.patch.filter(|_| opts.send_changes);
    let size = changes.bundle.as_ref().map_or(0, Vec::len) + patch.as_ref().map_or(0, Vec::len);
    if size > MAX_CHANGES_BYTES {
        bail!("The changes to send are {} MB, more than 50 MB. Push your branch first, or commit less.", size >> 20);
    }
    let title = opts
        .title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| truncate_chars(prompt.lines().next().unwrap_or(prompt), 64));
    let origin = opts
        .session_id
        .as_deref()
        .and_then(|sid| ChatStore::in_data_dir(&app.paths.data).load(&proj.id, sid).ok())
        .map(|c| c.title)
        .unwrap_or_default();
    let id = random_token()[..32].to_string();
    let req = TaskRequest {
        id: id.clone(),
        title: title.clone(),
        prompt: prompt.to_string(),
        project: ProjectHint { id: proj.id.clone(), name: proj.name.clone(), remote: origin_remote(proj.main()) },
        model: opts.model.clone(),
        base_commit: changes.base_commit,
        bundle: changes.bundle.map(|b| B64.encode(b)),
        patch: patch.map(|p| B64.encode(p)),
        origin,
    };
    let address = app.peers.address(&peer.id).with_context(|| format!("{} isn't reachable right now.", peer.name))?;
    let client = app.peers.client(&peer.id)?;
    let resp = client
        .post(format!("https://{address}/peer/v1/tasks"))
        .timeout(std::time::Duration::from_secs(300))
        .json(&req)
        .send()
        .await
        .map_err(|e| anyhow::anyhow!("couldn't reach {}: {}", peer.name, crate::peers::client::short_error(&e)))?;
    if !resp.status().is_success() {
        bail!("{}", error_text(resp).await);
    }
    let st: TaskStatus = resp.json().await.context("unexpected answer from the other machine")?;
    let now = now_secs();
    let task = OutgoingTask {
        id,
        peer_id: peer.id.clone(),
        peer_name: peer.name.clone(),
        title,
        project_id: proj.id.clone(),
        origin_session: opts.session_id.clone(),
        state: st.state,
        summary: st.summary,
        error: st.error,
        model: st.model,
        branch: st.branch,
        remote_project: st.project,
        progress: st.progress,
        has_patch: false,
        applied: false,
        sent: now,
        updated: now,
        misses: 0,
    };
    let _ = info;
    app.peer_tasks.lock().outgoing.push(task.clone());
    app.peer_tasks.save();
    app.bus.emit(AppEvent::Peers);
    Ok(task)
}

async fn error_text(resp: reqwest::Response) -> String {
    let status = resp.status();
    let body = resp.text().await.unwrap_or_default();
    serde_json::from_str::<Value>(&body)
        .ok()
        .and_then(|v| v["error"].as_str().map(str::to_string))
        .unwrap_or_else(|| format!("the other machine answered {status}"))
}

/// Asks the other machine about one task; returns whether anything changed.
pub async fn refresh(app: &Arc<App>, id: &str) -> bool {
    let Some(t) = app.peer_tasks.outgoing_task(id) else { return false };
    if t.state.is_final() {
        return false;
    }
    let fetched = async {
        let address = app.peers.address(&t.peer_id).context("offline")?;
        let client = app.peers.client(&t.peer_id)?;
        let resp = client.get(format!("https://{address}/peer/v1/tasks/{}", t.id)).send().await?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !resp.status().is_success() {
            bail!("{}", error_text(resp).await);
        }
        anyhow::Ok(Some(resp.json::<TaskStatus>().await?))
    }
    .await;
    let st = match fetched {
        Ok(Some(st)) => st,
        Ok(None) => {
            app.peer_tasks.update_outgoing(id, |t| {
                t.state = TaskState::Failed;
                t.error = Some(format!("{} no longer knows this task.", t.peer_name));
            });
            return true;
        }
        Err(_) => {
            app.peer_tasks.update_outgoing(id, |t| t.misses += 1);
            return false;
        }
    };
    let changed = st.state != t.state || st.summary != t.summary || st.error != t.error || st.branch != t.branch || st.progress != t.progress;
    let mut has_patch = t.has_patch;
    let mut patch_error = None;
    if st.state == TaskState::Done && st.has_patch && !t.has_patch {
        match fetch_patch(app, &t).await {
            Ok(()) => has_patch = true,
            // Done is final and never polled again, so keep the task open and retry the
            // download on the next poll rather than losing the result.
            Err(_) if t.misses < PATCH_FETCH_RETRIES => {
                app.peer_tasks.update_outgoing(id, |t| t.misses += 1);
                return false;
            }
            Err(e) => patch_error = Some(format!("Couldn't fetch the changes from {}: {e:#}", t.peer_name)),
        }
    }
    let updated = app.peer_tasks.update_outgoing(id, |rec| {
        rec.state = st.state;
        rec.summary = st.summary.clone();
        rec.error = st.error.clone().or_else(|| patch_error.clone());
        rec.model = st.model.clone();
        rec.branch = st.branch.clone();
        rec.remote_project = st.project.clone();
        rec.progress = st.progress.clone();
        rec.has_patch = has_patch;
        rec.misses = 0;
    });
    if st.state.is_final()
        && let Some(done) = updated
    {
        on_finished(app, &done);
    }
    changed || has_patch != t.has_patch
}

async fn fetch_patch(app: &Arc<App>, t: &OutgoingTask) -> anyhow::Result<()> {
    let address = app.peers.address(&t.peer_id).context("offline")?;
    let client = app.peers.client(&t.peer_id)?;
    let resp = client.get(format!("https://{address}/peer/v1/tasks/{}/patch", t.id)).send().await?;
    if !resp.status().is_success() {
        bail!("{}", error_text(resp).await);
    }
    let bytes = resp.bytes().await?;
    if bytes.len() > MAX_CHANGES_BYTES {
        bail!("the result is too large");
    }
    std::fs::create_dir_all(&app.peer_tasks.dir)?;
    std::fs::write(app.peer_tasks.outgoing_patch(&t.id), &bytes)?;
    Ok(())
}

/// Tells this machine a task finished: a notification, and a note in the thread it came from.
fn on_finished(app: &Arc<App>, t: &OutgoingTask) {
    let headline = match t.state {
        TaskState::Done => format!("Done on {}", t.peer_name),
        TaskState::Declined => format!("{} declined the task", t.peer_name),
        TaskState::Cancelled => format!("Cancelled on {}", t.peer_name),
        _ => format!("Failed on {}", t.peer_name),
    };
    let detail = t
        .error
        .clone()
        .or_else(|| t.summary.clone())
        .map(|s| truncate_chars(s.lines().find(|l| !l.trim().is_empty()).unwrap_or(""), 200))
        .unwrap_or_default();
    crate::notify::send_system_notification_to(
        &headline,
        Some(&t.title),
        &detail,
        t.state == TaskState::Failed,
        t.origin_session
            .clone()
            .map(|sid| crate::notify::NotifyTarget { project_id: Some(t.project_id.clone()), session_id: sid }),
    );
    let Some(sid) = t.origin_session.as_deref() else { return };
    let mut note = format!("[Machine task {} · {}]\n\n{}", t.id, t.title, headline);
    if let Some(s) = &t.summary {
        note.push_str(&format!("\n\n{s}"));
    }
    if let Some(e) = &t.error {
        note.push_str(&format!("\n\n{e}"));
    }
    if t.has_patch {
        note.push_str(&format!(
            "\n\nIts changes are saved here. Apply them with `machine_task_apply` (task_id `{}`) or from Settings → Machines.",
            t.id
        ));
    }
    let message = json!({ "role": "user", "content": note });
    if app.chats.busy(sid) {
        let _ = app.chats.follow_up(sid, message);
        return;
    }
    let store = ChatStore::in_data_dir(&app.paths.data);
    if let Ok(mut chat) = store.load(&t.project_id, sid) {
        chat.messages.push(message);
        let _ = store.save(&mut chat);
    }
}

/// Applies a finished task's changes to the checkout it was sent from (3-way, so it may
/// leave conflict markers). Returns where.
pub async fn apply(app: &Arc<App>, id: &str) -> anyhow::Result<PathBuf> {
    let t = app.peer_tasks.outgoing_task(id).context("no such task")?;
    if t.state != TaskState::Done {
        bail!("The task isn't done ({}).", t.state.label());
    }
    let patch = app.peer_tasks.outgoing_patch(id);
    if !t.has_patch || !patch.exists() {
        bail!("The task didn't change any files.");
    }
    if t.applied {
        bail!("Its changes were already applied.");
    }
    let proj = app.project(&t.project_id).context("that project no longer exists")?;
    let root = t
        .origin_session
        .as_deref()
        .and_then(|sid| app.chat_worktree(&proj.id, sid))
        .map(|w| w.path)
        .filter(|p| p.exists())
        .unwrap_or_else(|| proj.main().to_path_buf());
    git::apply_patch(&root, &patch, true).await?;
    app.peer_tasks.update_outgoing(id, |t| t.applied = true);
    app.bus.emit(AppEvent::Peers);
    Ok(root)
}

/// Cancels a task sent from here.
pub async fn cancel_outgoing(app: &Arc<App>, id: &str) -> anyhow::Result<()> {
    let t = app.peer_tasks.outgoing_task(id).context("no such task")?;
    if t.state.is_final() {
        return Ok(());
    }
    if let (Some(address), Ok(client)) = (app.peers.address(&t.peer_id), app.peers.client(&t.peer_id)) {
        let _ = client.post(format!("https://{address}/peer/v1/tasks/{id}/cancel")).send().await;
    }
    app.peer_tasks.update_outgoing(id, |t| t.state = TaskState::Cancelled);
    app.bus.emit(AppEvent::Peers);
    Ok(())
}

/// Sends a thread to another machine to carry on there: the recent conversation, plus the
/// same commits and uncommitted changes.
pub async fn continue_on(app: &Arc<App>, project_id: &str, session_id: &str, machine: Option<String>) -> anyhow::Result<OutgoingTask> {
    let store = ChatStore::in_data_dir(&app.paths.data);
    let (title, turns): (String, Vec<(String, String)>) = if let Ok(chat) = store.load(project_id, session_id) {
        let turns = chat
            .messages
            .iter()
            .filter_map(|m| {
                let role = m["role"].as_str()?;
                matches!(role, "user" | "assistant").then(|| (role.to_string(), extract_message_text(&m["content"]).trim().to_string()))
            })
            .filter(|(_, t)| !t.is_empty())
            .collect();
        (chat.title, turns)
    } else {
        let (title, turns) = app
            .threads
            .mirrored_transcript(project_id, session_id)
            .context("that thread has no transcript here yet")?;
        (title.unwrap_or_else(|| "Thread".into()), turns)
    };
    if turns.is_empty() {
        bail!("That thread is empty.");
    }
    // Most recent turns, within a budget.
    let mut budget: usize = 40_000;
    let mut picked: Vec<String> = Vec::new();
    for (role, text) in turns.iter().rev().take(24) {
        let who = if role == "user" { "User" } else { "Assistant" };
        let entry = format!("**{who}:** {}", truncate_chars(text, 4_000));
        if entry.len() > budget {
            break;
        }
        budget -= entry.len();
        picked.push(entry);
    }
    picked.reverse();
    let here = app.peer_display_name();
    let prompt = format!(
        "Carry on with this conversation, moved here from {here}. The worktree has the same commits and uncommitted changes.\n\n## Conversation so far{}\n\n{}\n\n## Now\nPick up where it left off. If the last request is done, say so and suggest what's next.",
        if picked.len() < turns.len() { " (most recent part)" } else { "" },
        picked.join("\n\n"),
    );
    send(
        app,
        SendOptions {
            project_id: project_id.to_string(),
            session_id: Some(session_id.to_string()),
            machine,
            prompt,
            title: Some(format!("Continued: {}", truncate_chars(&title, 80))),
            model: app.chat_model(project_id, session_id).and_then(|m| app.find_model(&m)).map(|m| m.alias),
            send_changes: true,
        },
    )
    .await
}

/// Runs every poll while Machines is on; returns whether anything changed.
pub async fn tick(app: &Arc<App>) -> bool {
    let mut changed = tick_incoming(app).await;
    let open: Vec<String> = app.peer_tasks.lock().outgoing.iter().filter(|t| !t.state.is_final()).map(|t| t.id.clone()).collect();
    for id in open {
        changed |= refresh(app, &id).await;
    }
    changed
}

/// What this machine reports about its own task load.
pub(crate) fn load_info(app: &App) -> (bool, bool, usize) {
    let local = |id: &str| !crate::peers::is_remote_model_id(id);
    (
        app.loaded_models().iter().any(|(m, _)| local(&m.id)),
        !app.installed().is_empty(),
        app.peer_tasks.running_incoming(),
    )
}

// ---- Agent tools ----

pub const TOOL_MACHINE_LIST: &str = "machine_list";
pub const TOOL_MACHINE_DELEGATE: &str = "machine_delegate";
pub const TOOL_MACHINE_TASK_STATUS: &str = "machine_task_status";
pub const TOOL_MACHINE_TASK_APPLY: &str = "machine_task_apply";
pub const ALL_MACHINE_TOOL_NAMES: [&str; 4] = [TOOL_MACHINE_LIST, TOOL_MACHINE_DELEGATE, TOOL_MACHINE_TASK_STATUS, TOOL_MACHINE_TASK_APPLY];

pub fn is_machine_tool(name: &str) -> bool {
    ALL_MACHINE_TOOL_NAMES.contains(&name)
}

/// Whether a machine tool call needs the user's approval: sending work or changing files does.
pub fn machine_tool_needs_approval(name: &str) -> bool {
    !matches!(name, TOOL_MACHINE_LIST | TOOL_MACHINE_TASK_STATUS)
}

pub fn machine_tool_schemas() -> Vec<Value> {
    vec![
        json!({
            "name": TOOL_MACHINE_LIST,
            "description": "List the user's paired Agent Superviser machines on the local network: whether each is reachable, takes tasks from this machine, its loaded models and load, plus recent tasks sent to them.",
            "input_schema": { "type": "object", "properties": {} }
        }),
        json!({
            "name": TOOL_MACHINE_DELEGATE,
            "description": "Send a self-contained task to another of the user's machines. It runs there in a fresh worktree of this project at the current commit (with uncommitted changes), under that machine's rules; when done, its changes come back as a patch to apply with machine_task_apply. Only when the user asks to hand work to another machine. Always needs approval.",
            "input_schema": {
                "type": "object",
                "properties": {
                    "prompt": { "type": "string", "description": "Full instructions; the other machine doesn't see this conversation." },
                    "title": { "type": "string", "description": "Short title." },
                    "machine": { "type": "string", "description": "Machine name from machine_list; omit to pick the best available." },
                    "model": { "type": "string", "description": "Model alias to prefer there, if loaded." },
                    "send_changes": { "type": "boolean", "description": "Include uncommitted changes (default true)." }
                },
                "required": ["prompt"]
            }
        }),
        json!({
            "name": TOOL_MACHINE_TASK_STATUS,
            "description": "Check a task sent to another machine: its state, and its summary when done.",
            "input_schema": {
                "type": "object",
                "properties": { "task_id": { "type": "string" } },
                "required": ["task_id"]
            }
        }),
        json!({
            "name": TOOL_MACHINE_TASK_APPLY,
            "description": "Apply a finished task's changes to this checkout (3-way; conflicts are left as markers). Needs approval.",
            "input_schema": {
                "type": "object",
                "properties": { "task_id": { "type": "string" } },
                "required": ["task_id"]
            }
        }),
    ]
}

/// Who calls a machine tool.
#[derive(Debug, Clone)]
pub struct MachineToolContext {
    pub project_id: String,
    pub session_id: String,
    pub from_mcp: bool,
    pub read_only: bool,
}

fn task_json(t: &OutgoingTask) -> Value {
    json!({
        "task_id": t.id,
        "machine": t.peer_name,
        "title": t.title,
        "state": t.state,
        "summary": t.summary,
        "error": t.error,
        "model": t.model,
        "branch_there": t.branch,
        "has_changes": t.has_patch,
        "applied": t.applied,
    })
}

pub async fn execute_machine_tool(app: &Arc<App>, ctx: &MachineToolContext, name: &str, args: &Value) -> anyhow::Result<String> {
    let arg = |k: &str| args.get(k).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
    if !app.peers.is_running() {
        bail!("Machines is off. The user can turn it on in Settings → Machines.");
    }
    if machine_tool_needs_approval(name) {
        if ctx.read_only {
            bail!("`{name}` isn't available in read-only Plan mode.");
        }
        if ctx.from_mcp && !app.mcp_caps.consume_approval(&ctx.project_id, &ctx.session_id, name, Some(&ctx.project_id), true) {
            bail!("`{name}` needs the user's approval.");
        }
    }
    let out = match name {
        TOOL_MACHINE_LIST => {
            let machines: Vec<Value> = app
                .peers
                .views()
                .into_iter()
                .map(|v| {
                    let info = v.live.info.as_ref();
                    json!({
                        "name": v.peer.name,
                        "reachable": v.live.online,
                        "takes_tasks": info.map(|i| i.grants.tasks != TaskGrant::Off).unwrap_or(false),
                        "preference": v.peer.preference.label(),
                        "loaded_models": info.map(|i| i.models.iter().filter(|m| m.loaded).map(|m| m.alias.clone()).collect::<Vec<_>>()).unwrap_or_default(),
                        "has_loaded_model": info.map(|i| i.has_loaded_model),
                        "has_installed_model": info.map(|i| i.has_installed_model),
                        "busy_model_calls": info.map(|i| i.busy_calls),
                        "tasks_running": info.map(|i| i.tasks_running),
                        "memory_gb": info.map(|i| i.total_memory >> 30),
                    })
                })
                .collect();
            let tasks: Vec<Value> = app.peer_tasks.outgoing().iter().take(10).map(task_json).collect();
            json!({ "machines": machines, "recent_tasks": tasks })
        }
        TOOL_MACHINE_DELEGATE => {
            let t = send(
                app,
                SendOptions {
                    project_id: ctx.project_id.clone(),
                    session_id: (!ctx.session_id.is_empty()).then(|| ctx.session_id.clone()),
                    machine: arg("machine"),
                    prompt: arg("prompt").context("`prompt` is required.")?,
                    title: arg("title"),
                    model: arg("model"),
                    send_changes: args.get("send_changes").and_then(Value::as_bool).unwrap_or(true),
                },
            )
            .await?;
            let mut v = task_json(&t);
            v["note"] = json!("You'll get a note in this thread when it finishes; no need to poll.");
            v
        }
        TOOL_MACHINE_TASK_STATUS => {
            let id = arg("task_id").context("`task_id` is required.")?;
            refresh(app, &id).await;
            task_json(&app.peer_tasks.outgoing_task(&id).context("no such task")?)
        }
        TOOL_MACHINE_TASK_APPLY => {
            let id = arg("task_id").context("`task_id` is required.")?;
            let t = app.peer_tasks.outgoing_task(&id).context("no such task")?;
            if t.project_id != ctx.project_id {
                bail!("That task belongs to another project.");
            }
            let root = apply(app, &id).await?;
            json!({ "applied": true, "checkout": root })
        }
        other => bail!("Unknown machine tool `{other}`."),
    };
    Ok(serde_json::to_string_pretty(&out)?)
}

/// Machine tools for the built-in agent (only listed while Machines is on).
pub struct MachineToolProvider {
    app: Weak<App>,
    ctx: MachineToolContext,
}

impl MachineToolProvider {
    pub fn new(app: &Arc<App>, ctx: MachineToolContext) -> Self {
        Self { app: Arc::downgrade(app), ctx }
    }

    fn enabled(&self) -> bool {
        self.app.upgrade().is_some_and(|a| a.peers.is_running() && !a.peers.paired().is_empty())
    }

    pub fn prompt_guidance(&self) -> String {
        if !self.enabled() {
            return String::new();
        }
        "\n\n## Other machines\nThe user has paired other Agent Superviser machines. When the user asks to hand work to another machine, use `machine_list` and `machine_delegate` (with a self-contained prompt); apply finished results with `machine_task_apply`.".into()
    }
}

impl ToolProvider for MachineToolProvider {
    fn definitions(&self) -> Vec<Value> {
        if !self.enabled() {
            return Vec::new();
        }
        machine_tool_schemas()
            .into_iter()
            .filter(|t| !self.ctx.read_only || !machine_tool_needs_approval(t["name"].as_str().unwrap_or("")))
            .map(|t| {
                json!({
                    "type": "function",
                    "function": { "name": t["name"], "description": t["description"], "parameters": t["input_schema"] }
                })
            })
            .collect()
    }

    fn handles(&self, name: &str) -> bool {
        is_machine_tool(name)
    }

    fn replay_policy(&self, name: &str) -> entropy::ReplayPolicy {
        if machine_tool_needs_approval(name) { entropy::ReplayPolicy::Unsafe } else { entropy::ReplayPolicy::Safe }
    }

    fn needs_approval(&self, name: &str, _policy: ApprovalPolicy) -> bool {
        machine_tool_needs_approval(name)
    }

    fn run(
        &self,
        name: &str,
        arguments: &str,
        mut cancel: watch::Receiver<bool>,
        _on_output: Option<OutputCallback>,
    ) -> Pin<Box<dyn Future<Output = String> + Send + '_>> {
        let name = name.to_string();
        let arguments = arguments.to_string();
        Box::pin(async move {
            let Some(app) = self.app.upgrade() else {
                return "Agent Superviser is shutting down.".into();
            };
            let args: Value = match serde_json::from_str(&arguments) {
                Ok(v) => v,
                Err(e) => return format!("Invalid JSON arguments for {name}: {e}"),
            };
            tokio::select! {
                res = execute_machine_tool(&app, &self.ctx, &name, &args) => match res {
                    Ok(text) => text,
                    Err(e) => format!("Error: {e:#}"),
                },
                _ = cancel.wait_for(|&c| c) => "Cancelled.".into(),
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_origin_from_git_config() {
        let dir = std::env::temp_dir().join(format!("origin-remote-{}-{}", std::process::id(), random_token()));
        std::fs::create_dir_all(dir.join(".git")).unwrap();
        std::fs::write(
            dir.join(".git/config"),
            "[core]\n\tbare = false\n[remote \"upstream\"]\n\turl = git@github.com:other/x.git\n[remote \"origin\"]\n\turl = git@github.com:Me/Repo.git\n",
        )
        .unwrap();
        assert_eq!(origin_remote(&dir).as_deref(), Some("github.com/me/repo"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn keeps_only_recent_finished_tasks() {
        let mut v: Vec<(bool, u64)> = (0..80).map(|i| (i % 2 == 0, i)).collect();
        trim_finished(&mut v, |t| t.0, |t| t.1);
        assert_eq!(v.iter().filter(|t| t.0).count(), 40, "fewer than the cap: all kept");
        let mut v: Vec<(bool, u64)> = (0..120).map(|i| (true, i)).collect();
        let dropped = trim_finished(&mut v, |t| t.0, |t| t.1);
        assert_eq!(v.len(), KEEP_FINISHED);
        assert_eq!(dropped.len(), 120 - KEEP_FINISHED);
        assert_eq!(v[0].1, 70);
    }

    fn git(dir: &Path, args: &[&str]) {
        let out = std::process::Command::new("git").args(args).current_dir(dir).output().unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    }

    fn test_app(base: &Path, name: &str) -> Arc<App> {
        let app = Arc::new(App::new_with_paths(Paths::at(base.join(slug(name)).join("data")), false).unwrap());
        app.settings.lock().unwrap().peers =
            crate::peers::PeerSettings { enabled: true, name: name.to_string(), port: 0 };
        app
    }

    async fn settle(app: &Arc<App>, id: &str) -> OutgoingTask {
        for _ in 0..100 {
            refresh(app, id).await;
            let t = app.peer_tasks.outgoing_task(id).unwrap();
            if t.state.is_final() {
                return t;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        app.peer_tasks.outgoing_task(id).unwrap()
    }

    /// A task goes to a paired machine over mutual TLS, is matched to the clone of the same
    /// repository there (different folder name), waits for approval under "Ask each time", and
    /// its outcome comes back to the sender.
    #[tokio::test]
    async fn tasks_travel_to_a_paired_machine() {
        if std::process::Command::new("git").arg("--version").output().is_err() {
            return;
        }
        // SAFETY: tests here don't read the environment concurrently with this write.
        unsafe { std::env::set_var("SUPERVISER_NO_MDNS", "1") };
        let base = std::env::temp_dir().join(format!("peer-tasks-{}-{}", std::process::id(), &random_token()[..8]));
        let (repo_a, repo_b) = (base.join("alpha").join("site"), base.join("box").join("site-copy"));
        std::fs::create_dir_all(&repo_a).unwrap();
        git(&repo_a, &["init", "-q", "-b", "main"]);
        git(&repo_a, &["config", "user.email", "t@example.com"]);
        git(&repo_a, &["config", "user.name", "T"]);
        std::fs::write(repo_a.join("a.txt"), "one\n").unwrap();
        git(&repo_a, &["add", "."]);
        git(&repo_a, &["commit", "-qm", "one"]);
        git(&base, &["clone", "-q", repo_a.to_str().unwrap(), repo_b.to_str().unwrap()]);
        git(&repo_a, &["remote", "add", "origin", "https://github.com/me/site.git"]);
        git(&repo_b, &["remote", "set-url", "origin", "git@github.com:me/site.git"]);
        // A unpushed commit and an uncommitted edit on A.
        std::fs::write(repo_a.join("a.txt"), "two\n").unwrap();
        git(&repo_a, &["commit", "-qam", "two"]);
        std::fs::write(repo_a.join("a.txt"), "three\n").unwrap();

        let a = test_app(&base, "Alpha");
        let b = test_app(&base, "Big Box");
        let proj_a = a.project_for_folder(&repo_a).unwrap();
        let proj_b = b.project_for_folder(&repo_b).unwrap();
        a.peers.start(&a).await.unwrap();
        b.peers.start(&b).await.unwrap();
        let b_addr = format!("127.0.0.1:{}", b.peers.port().unwrap());
        let code = b.peers.open_pairing(crate::peers::PeerGrants { tasks: TaskGrant::Ask, ..Default::default() });
        let peer_b = a.peers.pair_with(&a, &b_addr, &code).await.unwrap();
        let peer_a = b.peers.paired().pop().unwrap();
        a.peers.check(&peer_b.id).await;

        let opts = SendOptions {
            project_id: proj_a.id.clone(),
            prompt: "Make a.txt say four".into(),
            send_changes: true,
            ..Default::default()
        };
        // Picked automatically: the only machine that takes tasks from A.
        let sent = send(&a, opts.clone()).await.unwrap();
        assert_eq!(sent.peer_name, "Big Box");
        assert_eq!(sent.state, TaskState::AwaitingApproval);
        assert_eq!(sent.remote_project, "site-copy", "matched by Git remote, not name");
        let incoming = b.peer_tasks.incoming().pop().unwrap();
        assert_eq!(incoming.project_id, proj_b.id);
        assert_eq!(incoming.from_name, "Alpha");
        assert_eq!(b.peer_tasks.awaiting_approval(), 1);
        let dir = b.peer_tasks.incoming_dir(&incoming.id);
        assert!(dir.join("changes.bundle").exists() && dir.join("changes.patch").exists());

        decline(&b, &peer_a.id, &incoming.id);
        assert_eq!(settle(&a, &sent.id).await.state, TaskState::Declined);

        // Allowed: it starts at once; B has no model loaded or installed, so it fails, and A hears why.
        b.peers.set_grants(&peer_a.id, crate::peers::PeerGrants { tasks: TaskGrant::Auto, ..Default::default() });
        let sent = send(&a, opts.clone()).await.unwrap();
        let done = settle(&a, &sent.id).await;
        assert_eq!(done.state, TaskState::Failed);
        assert!(
            done.error.as_deref().is_some_and(|e| e.contains("Couldn't load a model on Big Box")),
            "nothing is installed on B, so loading one fails: {done:?}"
        );

        // Tasks off: refused with a clear reason, and nothing is recorded.
        b.peers.set_grants(&peer_a.id, crate::peers::PeerGrants::default());
        a.peers.check(&peer_b.id).await;
        let err = send(&a, SendOptions { machine: Some("big box".into()), ..opts }).await.unwrap_err();
        assert!(format!("{err:#}").contains("doesn't take tasks"), "{err:#}");
        assert_eq!(a.peer_tasks.outgoing().len(), 2);

        a.peers.stop();
        b.peers.stop();
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn approval_policy_for_tools() {
        assert!(!machine_tool_needs_approval(TOOL_MACHINE_LIST));
        assert!(!machine_tool_needs_approval(TOOL_MACHINE_TASK_STATUS));
        assert!(machine_tool_needs_approval(TOOL_MACHINE_DELEGATE));
        assert!(machine_tool_needs_approval(TOOL_MACHINE_TASK_APPLY));
        assert!(machine_tool_needs_approval("anything_else"));
    }
}
