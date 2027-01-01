//! Parent links for threads an agent started with `thread_create`, in the same project or
//! another one.
//!
//! The link is stored on the child (`chat-parents.json`, keyed by the child's `project/chat`)
//! so a child stays attached to its parent across projects and restarts. It drives:
//! - the sidebar and header relationship ("↳ from …", child counts),
//! - stopping a parent's turn also stopping its running children, recursively
//!   ([`stop_descendant_turns`]),
//! - archiving a parent archiving its children ([`App::archive_chat_tree`]),
//! - a short note in the parent when a child finishes or fails ([`start_watcher`]).
//!
//! Creating a thread in another project still needs explicit approval (see
//! [`crate::threads::thread_tool_needs_approval`]); this module only records what happened.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;

use entropy::ChatStore;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::acp::AcpBackend;
use crate::events::{AcpEvent, AppEvent, ChatEvent, EventMask};
use crate::state::App;
use crate::threads::ThreadEvent;

/// `(project_id, session_id)`.
pub type ThreadKey = (String, String);

/// The thread that started a child thread.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatParentLink {
    pub project_id: String,
    pub session_id: String,
    /// The parent's harness key (`"builtin"`, `"claude"`, …), so the UI can open it even when
    /// that harness's thread list hasn't loaded.
    #[serde(default)]
    pub harness: String,
    /// When the child was created (Unix seconds); orders children.
    #[serde(default)]
    pub created_at: u64,
}

/// How a child's turn ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ChildOutcome {
    Finished,
    Failed,
}

impl ChildOutcome {
    pub fn verb(self) -> &'static str {
        match self {
            Self::Finished => "finished",
            Self::Failed => "failed",
        }
    }
}

fn map_key(project: &str, chat: &str) -> String {
    format!("{project}/{chat}")
}

fn split_key(key: &str) -> Option<ThreadKey> {
    key.split_once('/')
        .map(|(p, c)| (p.to_string(), c.to_string()))
}

/// Direct children of `(project, chat)`, oldest first.
pub fn children_in(
    links: &HashMap<String, ChatParentLink>,
    project: &str,
    chat: &str,
) -> Vec<ThreadKey> {
    let mut kids: Vec<(u64, ThreadKey)> = links
        .iter()
        .filter(|(_, link)| link.project_id == project && link.session_id == chat)
        .filter_map(|(key, link)| split_key(key).map(|k| (link.created_at, k)))
        .collect();
    kids.sort();
    kids.into_iter().map(|(_, k)| k).collect()
}

/// Every thread below `(project, chat)`, parents before their children. Safe against cycles
/// (never returns the root, never repeats a thread).
pub fn descendants_in(
    links: &HashMap<String, ChatParentLink>,
    project: &str,
    chat: &str,
) -> Vec<ThreadKey> {
    let mut by_parent: HashMap<ThreadKey, Vec<(u64, ThreadKey)>> = HashMap::new();
    for (key, link) in links {
        if let Some(child) = split_key(key) {
            by_parent
                .entry((link.project_id.clone(), link.session_id.clone()))
                .or_default()
                .push((link.created_at, child));
        }
    }
    let root: ThreadKey = (project.to_string(), chat.to_string());
    let mut seen: HashSet<ThreadKey> = HashSet::from([root.clone()]);
    let mut out = Vec::new();
    let mut queue = VecDeque::from([root]);
    while let Some(parent) = queue.pop_front() {
        let Some(kids) = by_parent.get_mut(&parent) else {
            continue;
        };
        kids.sort();
        for (_, kid) in kids.iter() {
            if seen.insert(kid.clone()) {
                out.push(kid.clone());
                queue.push_back(kid.clone());
            }
        }
    }
    out
}

impl App {
    /// The thread that started `(project, chat)`, if an agent created it.
    pub fn chat_parent(&self, project: &str, chat: &str) -> Option<ChatParentLink> {
        self.chat_parents
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&map_key(project, chat))
            .cloned()
    }

    /// Every parent link, keyed by the child's `project/chat` (one lock for a whole list).
    pub fn chat_parents_snapshot(&self) -> HashMap<String, ChatParentLink> {
        self.chat_parents
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Records (or with `None` forgets) which thread started `(project, chat)`. A link that
    /// would make a thread its own ancestor is refused.
    pub fn set_chat_parent(
        &self,
        project: &str,
        chat: &str,
        parent: Option<ChatParentLink>,
    ) -> anyhow::Result<()> {
        let mut links = self.chat_parents.lock().unwrap_or_else(|e| e.into_inner());
        let key = map_key(project, chat);
        match parent {
            Some(link) => {
                let parent_key = (link.project_id.clone(), link.session_id.clone());
                if parent_key == (project.to_string(), chat.to_string())
                    || descendants_in(&links, project, chat).contains(&parent_key)
                {
                    anyhow::bail!("a thread can't be started by one of its own child threads");
                }
                if links.get(&key) == Some(&link) {
                    return Ok(());
                }
                links.insert(key, link);
            }
            None => {
                if links.remove(&key).is_none() {
                    return Ok(());
                }
            }
        }
        let payload = serde_json::to_string(&*links)?;
        superviser_core::paths::write_private(&self.paths.chat_parents(), payload.as_bytes())?;
        Ok(())
    }

    /// Direct children of `(project, chat)`, oldest first.
    pub fn chat_children(&self, project: &str, chat: &str) -> Vec<ThreadKey> {
        let links = self.chat_parents.lock().unwrap_or_else(|e| e.into_inner());
        children_in(&links, project, chat)
    }

    /// Every thread below `(project, chat)`, parents before their children.
    pub fn chat_descendants(&self, project: &str, chat: &str) -> Vec<ThreadKey> {
        let links = self.chat_parents.lock().unwrap_or_else(|e| e.into_inner());
        descendants_in(&links, project, chat)
    }

    /// Drops a deleted thread's own link and detaches its children (they stay, as top-level
    /// threads).
    pub(crate) fn forget_chat_links(&self, project: &str, chat: &str) -> anyhow::Result<()> {
        let mut links = self.chat_parents.lock().unwrap_or_else(|e| e.into_inner());
        let before = links.len();
        let own = map_key(project, chat);
        links.retain(|key, link| {
            key != &own && !(link.project_id == project && link.session_id == chat)
        });
        if links.len() != before {
            let payload = serde_json::to_string(&*links)?;
            superviser_core::paths::write_private(&self.paths.chat_parents(), payload.as_bytes())?;
        }
        Ok(())
    }

    /// Drops every link into or out of a removed project.
    pub fn forget_project_links(&self, project: &str) -> anyhow::Result<()> {
        let mut links = self.chat_parents.lock().unwrap_or_else(|e| e.into_inner());
        let before = links.len();
        let prefix = format!("{project}/");
        links.retain(|key, link| !key.starts_with(&prefix) && link.project_id != project);
        if links.len() != before {
            let payload = serde_json::to_string(&*links)?;
            superviser_core::paths::write_private(&self.paths.chat_parents(), payload.as_bytes())?;
        }
        Ok(())
    }

    /// Archives `(project, chat)` and every thread below it. Returns the child threads that
    /// were archived along with it.
    pub fn archive_chat_tree(&self, project: &str, chat: &str) -> anyhow::Result<Vec<ThreadKey>> {
        let descendants = self.chat_descendants(project, chat);
        self.set_chat_archived(project, chat, true)?;
        for (p, c) in &descendants {
            self.set_chat_archived(p, c, true)?;
        }
        Ok(descendants)
    }
}

/// Whether `(project, chat)` has a turn running on any harness.
pub fn is_turn_running(app: &App, project: &str, chat: &str) -> bool {
    app.chats.busy(chat)
        || AcpBackend::ALL
            .iter()
            .any(|&backend| app.engines.busy_for(backend, project).contains_key(chat))
}

/// Stops the running turns of every thread below `(project, chat)` (children, their children,
/// and so on). The parent itself is left to the caller. Returns how many turns were stopped.
pub async fn stop_descendant_turns(app: &Arc<App>, project: &str, chat: &str) -> usize {
    let mut stopped = 0;
    for (pid, sid) in app.chat_descendants(project, chat) {
        if app.chats.busy(&sid) {
            app.threads.mark_stopped_by_parent(&pid, &sid);
            app.chats.stop(&sid);
            stopped += 1;
            continue;
        }
        for &backend in AcpBackend::ALL {
            if !app.engines.busy_for(backend, &pid).contains_key(&sid) {
                continue;
            }
            if let Some(eng) = app
                .engines
                .running_for_session(app, backend, &pid, Some(&sid))
                .await
            {
                app.threads.mark_stopped_by_parent(&pid, &sid);
                if let Err(e) = eng.cancel(&sid).await {
                    tracing::warn!("couldn't stop child thread {pid}/{sid}: {e:#}");
                } else {
                    stopped += 1;
                }
            }
            break;
        }
    }
    stopped
}

/// The first line of a thread's latest reply, shortened, for the note in its parent.
fn latest_reply_preview(app: &App, project: &str, chat: &str) -> Option<String> {
    let store = ChatStore::in_data_dir(&app.paths.data);
    let text = match store.load(project, chat) {
        Ok(stored) => stored.messages.iter().rev().find_map(|m| {
            (m.get("role").and_then(Value::as_str) == Some("assistant"))
                .then(|| message_text(m.get("content").unwrap_or(&Value::Null)))
                .filter(|t| !t.trim().is_empty())
        }),
        Err(_) => app.threads.last_assistant_text(project, chat),
    }?;
    let line = text.lines().map(str::trim).find(|l| !l.is_empty())?;
    Some(shorten(line, 200))
}

fn message_text(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|p| p.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn shorten(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// The handoff note a parent gets when its child's turn ends.
pub fn child_note_text(
    child_project: &str,
    child_session: &str,
    title: &str,
    outcome: ChildOutcome,
    detail: Option<&str>,
) -> String {
    let mut note = format!(
        "[Handoff from thread `{child_session}` in project `{child_project}`]\n\nChild thread “{title}” {}.",
        outcome.verb()
    );
    if let Some(d) = detail.map(str::trim).filter(|d| !d.is_empty()) {
        note.push(' ');
        note.push_str(match outcome {
            ChildOutcome::Finished => "Latest reply: ",
            ChildOutcome::Failed => "Error: ",
        });
        note.push_str(d);
    }
    note.push_str(" Use `thread_read` for the details.");
    note
}

/// Puts a note in a built-in parent's transcript without starting a turn, the way
/// `thread_message` with `wake_agent: false` does: a running turn gets it as a follow-up, an
/// idle chat gets it appended for its next turn. Returns `false` for ACP parents, whose
/// transcripts live in the harness and can't take a passive note.
fn post_note_without_waking(app: &App, project: &str, chat: &str, note: &str) -> bool {
    let store = ChatStore::in_data_dir(&app.paths.data);
    if store.load(project, chat).is_err() {
        return false;
    }
    let message = json!({ "role": "user", "content": note });
    if app.chats.busy(chat) {
        return app.chats.follow_up(chat, message);
    }
    match store.load(project, chat) {
        Ok(mut stored) => {
            stored.messages.push(message);
            store.save(&mut stored).is_ok()
        }
        Err(_) => false,
    }
}

fn child_title(app: &App, project: &str, chat: &str) -> String {
    if let Some(t) = app.chat_title(project, chat) {
        return t;
    }
    let store = ChatStore::in_data_dir(&app.paths.data);
    if let Ok(stored) = store.load(project, chat)
        && !stored.title.trim().is_empty()
    {
        return stored.title;
    }
    "child thread".into()
}

/// Reports a finished or failed child turn to its parent (note + UI event).
fn report_child_settled(
    app: &Arc<App>,
    child_project: &str,
    child_session: &str,
    error: Option<String>,
) {
    let Some(parent) = app.chat_parent(child_project, child_session) else {
        return;
    };
    let outcome = if error.is_some() {
        ChildOutcome::Failed
    } else {
        ChildOutcome::Finished
    };
    let title = child_title(app, child_project, child_session);
    let detail = match &error {
        Some(e) => Some(shorten(e.lines().next().unwrap_or(e), 200)),
        None => latest_reply_preview(app, child_project, child_session),
    };
    let note = child_note_text(child_project, child_session, &title, outcome, detail.as_deref());
    let in_transcript =
        post_note_without_waking(app, &parent.project_id, &parent.session_id, &note);
    app.bus.emit(AppEvent::Thread(ThreadEvent::ChildSettled {
        parent_project_id: parent.project_id,
        parent_session_id: parent.session_id,
        child_project_id: child_project.to_string(),
        child_session_id: child_session.to_string(),
        title,
        outcome,
        detail,
        noted_in_transcript: in_transcript,
    }));
}

/// Finds the project of a child built-in chat from the parent links (built-in chat events
/// carry only the chat id).
fn child_project_of(app: &App, chat: &str) -> Option<String> {
    let suffix = format!("/{chat}");
    app.chat_parents
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .keys()
        .find(|k| k.ends_with(&suffix))
        .and_then(|k| split_key(k))
        .map(|(p, _)| p)
}

/// Watches turn ends and tells a child's parent when the child finished or failed. Turns
/// stopped because their parent was stopped are skipped. Holds a `Weak<App>`.
pub fn start_watcher(app: Arc<App>) -> tokio::task::JoinHandle<()> {
    let mut rx = app.bus.subscribe_filtered(EventMask::CHAT | EventMask::ACP);
    let weak = Arc::downgrade(&app);
    drop(app);
    tokio::spawn(async move {
        while let Some(event) = rx.recv().await {
            let Some(app) = weak.upgrade() else {
                break;
            };
            let ended = match &*event {
                AppEvent::Chat(ChatEvent::State {
                    chat,
                    busy: false,
                    error,
                }) => child_project_of(&app, chat).map(|p| (p, chat.clone(), error.clone(), false)),
                AppEvent::Acp(AcpEvent::State {
                    project,
                    session,
                    busy: false,
                    stop_reason,
                    error,
                }) => app.chat_parent(project, session).map(|_| {
                    (
                        project.clone(),
                        session.clone(),
                        error.clone(),
                        stop_reason.as_deref() == Some("cancelled"),
                    )
                }),
                _ => None,
            };
            let Some((project, session, error, cancelled)) = ended else {
                continue;
            };
            if app.threads.take_stopped_by_parent(&project, &session) || cancelled {
                continue;
            }
            let app_bg = app.clone();
            tokio::task::spawn_blocking(move || {
                report_child_settled(&app_bg, &project, &session, error);
            });
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn link(project: &str, session: &str, created_at: u64) -> ChatParentLink {
        ChatParentLink {
            project_id: project.into(),
            session_id: session.into(),
            harness: "builtin".into(),
            created_at,
        }
    }

    fn key(p: &str, c: &str) -> ThreadKey {
        (p.to_string(), c.to_string())
    }

    use std::time::{SystemTime, UNIX_EPOCH};

    fn test_app(tag: &str) -> (Arc<App>, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "superviser-thread-family-{tag}-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let paths = superviser_core::paths::Paths::at(&dir);
        (Arc::new(App::new_with_paths(paths, false).unwrap()), dir)
    }

    #[test]
    fn descendants_walk_across_projects_in_order_and_survive_cycles() {
        let mut links = HashMap::new();
        // a/root → a/kid1 → b/grand ; a/root → b/kid2 (created later).
        links.insert("a/kid1".into(), link("a", "root", 1));
        links.insert("b/kid2".into(), link("a", "root", 2));
        links.insert("b/grand".into(), link("a", "kid1", 3));
        // Unrelated thread.
        links.insert("c/other".into(), link("c", "x", 4));
        assert_eq!(
            children_in(&links, "a", "root"),
            vec![key("a", "kid1"), key("b", "kid2")]
        );
        assert_eq!(
            descendants_in(&links, "a", "root"),
            vec![key("a", "kid1"), key("b", "kid2"), key("b", "grand")]
        );
        assert!(descendants_in(&links, "b", "grand").is_empty());

        // A corrupt file with a cycle must not loop forever or return the root.
        links.insert("a/root".into(), link("b", "grand", 0));
        let walk = descendants_in(&links, "a", "root");
        assert_eq!(walk.len(), 3);
        assert!(!walk.contains(&key("a", "root")));
    }

    #[test]
    fn parent_links_persist_load_old_data_and_refuse_cycles() {
        let (app, dir) = test_app("persist");
        app.set_chat_parent("b", "kid", Some(link("a", "root", 10))).unwrap();
        app.set_chat_parent("b", "grand", Some(link("b", "kid", 11))).unwrap();
        assert_eq!(app.chat_parent("b", "kid"), Some(link("a", "root", 10)));
        assert_eq!(app.chat_children("a", "root"), vec![key("b", "kid")]);
        assert_eq!(
            app.chat_descendants("a", "root"),
            vec![key("b", "kid"), key("b", "grand")]
        );
        // Making the root a child of its grandchild would be a cycle.
        assert!(app.set_chat_parent("a", "root", Some(link("b", "grand", 12))).is_err());
        assert!(app.set_chat_parent("a", "root", Some(link("a", "root", 12))).is_err());

        // Reloads from disk.
        let paths = superviser_core::paths::Paths::at(&dir);
        let reloaded = App::new_with_paths(paths.clone(), false).unwrap();
        assert_eq!(reloaded.chat_parent("b", "grand"), Some(link("b", "kid", 11)));
        drop(reloaded);

        // Entries written without the optional fields still load.
        std::fs::write(
            paths.chat_parents(),
            r#"{"b/kid":{"project_id":"a","session_id":"root"}}"#,
        )
        .unwrap();
        let old = App::new_with_paths(paths, false).unwrap();
        let loaded = old.chat_parent("b", "kid").unwrap();
        assert_eq!((loaded.project_id.as_str(), loaded.session_id.as_str()), ("a", "root"));
        assert!(loaded.harness.is_empty());
        assert_eq!(loaded.created_at, 0);

        // Deleting the middle thread detaches its child.
        app.forget_chat_links("b", "kid").unwrap();
        assert_eq!(app.chat_parent("b", "kid"), None);
        assert_eq!(app.chat_parent("b", "grand"), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn archiving_a_parent_archives_the_whole_tree_only() {
        let (app, dir) = test_app("archive");
        app.set_chat_parent("a", "kid", Some(link("a", "root", 1))).unwrap();
        app.set_chat_parent("b", "grand", Some(link("a", "kid", 2))).unwrap();
        app.set_chat_parent("a", "other", Some(link("a", "unrelated", 3))).unwrap();
        let archived = app.archive_chat_tree("a", "root").unwrap();
        assert_eq!(archived, vec![key("a", "kid"), key("b", "grand")]);
        assert!(app.archived_chat_timestamp("a", "root").is_some());
        assert!(app.archived_chat_timestamp("a", "kid").is_some());
        assert!(app.archived_chat_timestamp("b", "grand").is_some());
        assert!(app.archived_chat_timestamp("a", "other").is_none());
        // Archiving a child leaves its parent alone.
        let (app2, dir2) = test_app("archive-child");
        app2.set_chat_parent("a", "kid", Some(link("a", "root", 1))).unwrap();
        assert!(app2.archive_chat_tree("a", "kid").unwrap().is_empty());
        assert!(app2.archived_chat_timestamp("a", "root").is_none());
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&dir2);
    }

    #[tokio::test]
    async fn stopping_a_parent_stops_running_descendants_recursively() {
        let (app, dir) = test_app("stop");
        app.set_chat_parent("a", "kid", Some(link("a", "root", 1))).unwrap();
        app.set_chat_parent("b", "grand", Some(link("a", "kid", 2))).unwrap();
        app.set_chat_parent("a", "idle", Some(link("a", "root", 3))).unwrap();
        app.set_chat_parent("a", "stranger", Some(link("a", "elsewhere", 4))).unwrap();
        let root = app.chats.begin_turn_for_test("root", "a");
        let grand = app.chats.begin_turn_for_test("grand", "b");
        let stranger = app.chats.begin_turn_for_test("stranger", "a");
        assert!(is_turn_running(&app, "b", "grand"));
        assert!(!is_turn_running(&app, "a", "idle"));

        // The grandchild runs under an idle child: the walk still reaches it.
        assert_eq!(stop_descendant_turns(&app, "a", "root").await, 1);
        assert!(*grand.borrow());
        // The parent itself and unrelated threads keep running.
        assert!(!*root.borrow());
        assert!(!*stranger.borrow());
        // Only the stopped child is remembered (so it sends no "finished" note).
        assert!(app.threads.take_stopped_by_parent("b", "grand"));
        assert!(!app.threads.take_stopped_by_parent("b", "grand"));
        assert!(!app.threads.take_stopped_by_parent("a", "kid"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn child_note_reads_as_a_handoff() {
        let note = child_note_text("b", "kid", "Fix CI", ChildOutcome::Finished, Some("All green."));
        assert!(note.starts_with("[Handoff from thread `kid` in project `b`]"));
        assert!(note.contains("Child thread “Fix CI” finished. Latest reply: All green."));
        let failed = child_note_text("b", "kid", "Fix CI", ChildOutcome::Failed, None);
        assert!(failed.contains("“Fix CI” failed. Use `thread_read`"));
    }
}
