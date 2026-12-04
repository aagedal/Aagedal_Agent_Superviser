//! Backend runtime for offline Kiwix ZIM knowledge libraries:
//! - Lazy [`KiwixServer`] supervision (starts on first query or browser open, restarts cleanly
//!   when active snapshots change, stops on app shutdown).
//! - Entropy [`ToolProvider`] exposing strictly read-only `knowledge_search` and `knowledge_read`
//!   tools with deterministic per-turn source recording and inline `[1]` reference tags.
//! - Persistent per-chat [`CitationStore`] (`<data>/knowledge/citations/<project>/<chat>.json`)
//!   storing port-independent `(book, path, section)` references and contextual article excerpts.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, bail};
use entropy::{ApprovalPolicy, OutputCallback, ToolProvider};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use superviser_core::knowledge::{
    DEFAULT_MAX_CHARS, DiskSwapPlan, DownloadProgress, InstallOutcome, InstalledLibrary,
    KiwixCatalogClient, KiwixClient, KiwixServer, KiwixServerConfig, KnowledgeSettings,
    KnowledgeStore, LibraryUpdateStatus, RemoteLibrary, now_unix_secs, release_tag_from_iso,
    resolve_kiwix_serve,
};
use superviser_core::paths::{Paths, write_private};
use superviser_core::runtime;
use tokio::sync::{Notify, watch};

use crate::events::{AppEvent, EventBus};

pub const TOOL_KNOWLEDGE_SEARCH: &str = "knowledge_search";
pub const TOOL_KNOWLEDGE_READ: &str = "knowledge_read";

const DEFAULT_SEARCH_LIMIT: usize = 6;
const MAX_SEARCH_LIMIT: usize = 15;
const DEFAULT_TOOL_MAX_CHARS: usize = 5_000;
const MAX_TOOL_MAX_CHARS: usize = 12_000;
const EXCERPT_MAX_CHARS: usize = 420;
const READY_TIMEOUT: Duration = Duration::from_secs(15);

/// A single offline article read via `knowledge_read` during an assistant turn.
///
/// Stores a port-independent logical `(book, path, section)` reference so citations saved in
/// historical chats can be opened in the browser across restarts by lazily starting `kiwix-serve`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KnowledgeCitation {
    /// Turn-local 1-based reference tag (`[1]`, `[2]`, …).
    pub ref_id: u32,
    /// Local `kiwix-serve` book identifier (e.g. `"wikipedia_en_top_nopic"`).
    pub book: String,
    /// Human-readable library title (e.g. `"Wikipedia"` or `"MDN Web Docs"`).
    pub library_title: String,
    /// Snapshot release date tag (e.g. `"2026-09-14"`), when known.
    pub release_date: Option<String>,
    /// Article path within the book (e.g. `"A/Rust_(programming_language)"`).
    pub path: String,
    /// Article title.
    pub article_title: String,
    /// Matched section heading if the model read a specific section.
    pub section: Option<String>,
    /// Contextual paragraph extracted from the article/section for inline UI preview.
    pub excerpt: String,
}

/// Deterministic offline provenance captured for one assistant turn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnCitations {
    /// Index of the final assistant message in `Chat.messages` produced by this turn.
    pub msg_index: usize,
    /// All articles read via `knowledge_read` during this turn (in read order, deduplicated).
    pub sources: Vec<KnowledgeCitation>,
    /// Valid `ref_id`s explicitly cited inline by the assistant (e.g. `[1]`, `[2]`).
    /// When empty, the UI displays the honest fallback label noting the agent visited these
    /// pages while answering and may have drawn on only some of them or its own training data.
    pub cited_ref_ids: Vec<u32>,
}

impl TurnCitations {
    /// Returns `true` if the assistant explicitly cited at least one read source inline.
    pub fn has_explicit_citations(&self) -> bool {
        !self.cited_ref_ids.is_empty()
    }

    /// Sources explicitly cited inline (`[1]`, `[2]`, …), ordered by `ref_id`.
    pub fn cited_sources(&self) -> Vec<&KnowledgeCitation> {
        self.sources
            .iter()
            .filter(|s| self.cited_ref_ids.contains(&s.ref_id))
            .collect()
    }

    /// Sources read via `knowledge_read` that were not explicitly cited inline ("Also consulted").
    pub fn uncited_sources(&self) -> Vec<&KnowledgeCitation> {
        self.sources
            .iter()
            .filter(|s| !self.cited_ref_ids.contains(&s.ref_id))
            .collect()
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct ChatCitationsFile {
    turns: Vec<TurnCitations>,
}

/// Persists per-chat [`TurnCitations`] under `<data>/knowledge/citations/<project>/<chat>.json`.
pub struct CitationStore {
    root: PathBuf,
    lock: Mutex<()>,
}

impl CitationStore {
    pub fn in_dir(root: PathBuf) -> Self {
        Self {
            root,
            lock: Mutex::new(()),
        }
    }

    fn path(&self, project_id: &str, chat_id: &str) -> PathBuf {
        self.root
            .join(sanitize_segment(project_id))
            .join(format!("{}.json", sanitize_segment(chat_id)))
    }

    fn project_dir(&self, project_id: &str) -> PathBuf {
        self.root.join(sanitize_segment(project_id))
    }

    fn load_unlocked(&self, project_id: &str, chat_id: &str) -> ChatCitationsFile {
        std::fs::read_to_string(self.path(project_id, chat_id))
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    fn save_unlocked(
        &self,
        project_id: &str,
        chat_id: &str,
        data: &ChatCitationsFile,
    ) -> anyhow::Result<()> {
        let path = self.path(project_id, chat_id);
        if data.turns.is_empty() {
            let _ = std::fs::remove_file(&path);
            return Ok(());
        }
        write_private(&path, serde_json::to_string_pretty(data)?.as_bytes())?;
        Ok(())
    }

    /// Persists `turn` for `(project_id, chat_id)`, replacing any prior record at `turn.msg_index`.
    pub fn record(
        &self,
        project_id: &str,
        chat_id: &str,
        turn: TurnCitations,
    ) -> anyhow::Result<()> {
        if turn.sources.is_empty() {
            return Ok(());
        }
        let _guard = self.lock.lock().unwrap();
        let mut data = self.load_unlocked(project_id, chat_id);
        data.turns.retain(|t| t.msg_index != turn.msg_index);
        data.turns.push(turn);
        data.turns.sort_by_key(|t| t.msg_index);
        self.save_unlocked(project_id, chat_id, &data)
    }

    /// Lists all recorded citation turns for `(project_id, chat_id)`, ordered by `msg_index`.
    pub fn list(&self, project_id: &str, chat_id: &str) -> Vec<TurnCitations> {
        let _guard = self.lock.lock().unwrap();
        self.load_unlocked(project_id, chat_id).turns
    }

    /// Copies citation turns whose `msg_index < keep_messages` into a forked chat.
    pub fn copy_for_fork(
        &self,
        project_id: &str,
        source_chat_id: &str,
        forked_chat_id: &str,
        keep_messages: usize,
    ) {
        let _guard = self.lock.lock().unwrap();
        let source = self.load_unlocked(project_id, source_chat_id);
        let kept: Vec<TurnCitations> = source
            .turns
            .into_iter()
            .filter(|t| t.msg_index < keep_messages)
            .collect();
        if !kept.is_empty() {
            let _ = self.save_unlocked(
                project_id,
                forked_chat_id,
                &ChatCitationsFile { turns: kept },
            );
        }
    }

    /// Removes citations for messages at or after `from_msg_index` (e.g. after `/rewind`).
    pub fn prune_from(&self, project_id: &str, chat_id: &str, from_msg_index: usize) {
        let _guard = self.lock.lock().unwrap();
        let mut data = self.load_unlocked(project_id, chat_id);
        let before = data.turns.len();
        data.turns.retain(|t| t.msg_index < from_msg_index);
        if data.turns.len() != before {
            let _ = self.save_unlocked(project_id, chat_id, &data);
        }
    }

    /// Deletes all saved citations for one chat.
    pub fn delete_chat(&self, project_id: &str, chat_id: &str) {
        let _guard = self.lock.lock().unwrap();
        let _ = std::fs::remove_file(self.path(project_id, chat_id));
    }

    /// Deletes all saved citations for an entire project.
    pub fn delete_project(&self, project_id: &str) {
        let _guard = self.lock.lock().unwrap();
        let _ = std::fs::remove_dir_all(self.project_dir(project_id));
    }
}

fn sanitize_segment(s: &str) -> String {
    let clean: String = s
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let trimmed = clean.trim_matches('.');
    if trimmed.is_empty() {
        "default".into()
    } else {
        trimmed.replace("..", "_")
    }
}

/// Shared backend manager for offline Kiwix ZIM libraries, lazy `kiwix-serve` lifecycle,
/// update checks, and persistent per-chat citations.
pub struct KnowledgeManager {
    paths: Paths,
    bus: EventBus,
    store: Mutex<KnowledgeStore>,
    server: tokio::sync::Mutex<Option<KiwixServer>>,
    /// Monotonic generation bumped by `stop_server` so an in-flight `ensure_client` startup
    /// detects supersession and stops its `kiwix-serve` process instead of storing a stale server.
    server_gen: AtomicU64,
    /// Wakes an in-flight `ensure_client` `wait_ready` immediately when `stop_server` is called.
    stop_notify: Notify,
    served_books: Mutex<Vec<RemoteLibrary>>,
    updates: Mutex<Vec<LibraryUpdateStatus>>,
    pub citations: Arc<CitationStore>,
}

impl KnowledgeManager {
    pub fn new(paths: Paths, bus: EventBus) -> Self {
        let store = KnowledgeStore::load(&paths);
        let citations = Arc::new(CitationStore::in_dir(paths.knowledge_citations_dir()));
        Self {
            paths,
            bus,
            store: Mutex::new(store),
            server: tokio::sync::Mutex::new(None),
            server_gen: AtomicU64::new(0),
            stop_notify: Notify::new(),
            served_books: Mutex::new(Vec::new()),
            updates: Mutex::new(Vec::new()),
            citations,
        }
    }

    /// Fast in-memory check for whether at least one enabled library has an existing `.zim` file.
    pub fn has_active_libraries(&self) -> bool {
        !self.store.lock().unwrap().active_zim_paths().is_empty()
    }

    pub fn libraries(&self) -> Vec<InstalledLibrary> {
        self.store.lock().unwrap().libraries().to_vec()
    }

    pub fn settings(&self) -> KnowledgeSettings {
        self.store.lock().unwrap().settings().clone()
    }

    pub fn update_settings(&self, settings: KnowledgeSettings) -> anyhow::Result<()> {
        {
            let mut store = self.store.lock().unwrap();
            *store.settings_mut() = settings;
            store.save()?;
        }
        self.bus.emit(AppEvent::Knowledge);
        Ok(())
    }

    /// One-line summaries of currently enabled libraries for inclusion in Entropy's system prompt.
    pub fn active_library_prompt_lines(&self) -> Vec<String> {
        let store = self.store.lock().unwrap();
        let served = self.served_books.lock().unwrap();
        let mut lines = Vec::new();
        for lib in store.libraries() {
            if !lib.enabled {
                continue;
            }
            let Some(snap) = lib.active_snapshot() else {
                continue;
            };
            if !snap.path.is_file() {
                continue;
            }
            let date = snap
                .released_at
                .as_deref()
                .map(release_tag_from_iso)
                .filter(|d| d != "unknown");
            let book_hint = served
                .iter()
                .find(|b| b.name == lib.name && b.flavour == lib.flavour)
                .and_then(|b| b.local_book_id().map(ToString::to_string));
            let mut line = format!("- {}", lib.title);
            if let Some(d) = date {
                line.push_str(&format!(" ({d})"));
            }
            if let Some(book) = book_hint {
                line.push_str(&format!(" [book: `{book}`]"));
            }
            lines.push(line);
        }
        lines
    }

    /// Ensures `kiwix-serve` is running with the current set of active `.zim` files and returns
    /// a [`KiwixClient`] pointing at it. Starts lazily on first use and restarts automatically
    /// if the active ZIM list changed.
    pub async fn ensure_client(&self) -> anyhow::Result<KiwixClient> {
        let mut slot = self.server.lock().await;
        let active_zims = self.store.lock().unwrap().active_zim_paths();
        if active_zims.is_empty() {
            if let Some(mut existing) = slot.take() {
                existing.stop().await;
            }
            self.served_books.lock().unwrap().clear();
            bail!("No offline knowledge libraries are installed or enabled.");
        }

        if let Some(existing) = slot.as_mut() {
            if existing.is_running() && existing.zim_files() == active_zims.as_slice() {
                return Ok(existing.client());
            }
            existing.stop().await;
            *slot = None;
        }

        let start_gen = self.server_gen.load(Ordering::SeqCst);
        let binary = resolve_kiwix_serve()
            .context(
                "kiwix-serve binary not found (expected bundled sidecar or SUPERVISER_KIWIX_SERVE)",
            )?
            .path;
        let port = runtime::free_port().context("allocating loopback port for kiwix-serve")?;
        let mut server = KiwixServer::spawn(KiwixServerConfig {
            binary,
            zim_files: active_zims,
            port,
            log_file: self.paths.logs().join("kiwix-serve.log"),
            pid_file: Some(self.paths.run().join("kiwix.pid")),
            threads: 4,
        })?;
        let wait_superseded = async {
            loop {
                let fut = self.stop_notify.notified();
                tokio::pin!(fut);
                fut.as_mut().enable();
                if self.server_gen.load(Ordering::SeqCst) != start_gen {
                    break;
                }
                fut.await;
            }
        };
        let books = tokio::select! {
            biased;
            () = wait_superseded => {
                server.stop().await;
                bail!("kiwix-serve startup was superseded by a library change or shutdown");
            }
            res = server.wait_ready(READY_TIMEOUT) => {
                match res {
                    Ok(books) => books,
                    Err(e) => {
                        server.stop().await;
                        return Err(e);
                    }
                }
            }
        };
        if self.server_gen.load(Ordering::SeqCst) != start_gen {
            server.stop().await;
            bail!("kiwix-serve startup was superseded by a library change or shutdown");
        }
        *self.served_books.lock().unwrap() = books;
        let client = server.client();
        *slot = Some(server);
        Ok(client)
    }

    /// Resolves a port-independent `(book, path, section)` citation into a live clickable
    /// localhost URL, lazily starting `kiwix-serve` if it is not currently running.
    pub async fn open_article_url(
        &self,
        book: &str,
        path: &str,
        section: Option<&str>,
    ) -> anyhow::Result<String> {
        let client = self.ensure_client().await?;
        client.article_url(book, path, section)
    }

    /// Stops the running `kiwix-serve` instance (if any). Safe to call repeatedly or on shutdown.
    pub async fn stop_server(&self) {
        self.server_gen.fetch_add(1, Ordering::SeqCst);
        self.stop_notify.notify_waiters();
        let mut slot = self.server.lock().await;
        if let Some(mut server) = slot.take() {
            server.stop().await;
        }
        self.served_books.lock().unwrap().clear();
    }

    /// Resolves `(library_title, release_date)` for a local `kiwix-serve` book identifier.
    pub(crate) fn describe_book(&self, book_id: &str) -> (String, Option<String>) {
        if let Some(served) = self
            .served_books
            .lock()
            .unwrap()
            .iter()
            .find(|b| b.local_book_id() == Some(book_id))
        {
            let date = release_tag_from_iso(served.release_date());
            let date_opt = (date != "unknown").then_some(date);
            let title = if served.title.is_empty() {
                book_id.to_string()
            } else {
                served.title.clone()
            };
            return (title, date_opt);
        }
        let store = self.store.lock().unwrap();
        if let Some(lib) = store
            .libraries()
            .iter()
            .find(|l| book_id == l.key || book_id.starts_with(&l.name))
        {
            let date = lib
                .active_snapshot()
                .and_then(|s| s.released_at.as_deref())
                .map(release_tag_from_iso)
                .filter(|d| d != "unknown");
            return (lib.title.clone(), date);
        }
        (book_id.to_string(), None)
    }

    /// Downloads and installs (or updates) a library from Kiwix OPDS, then restarts `kiwix-serve`
    /// on the next query.
    pub async fn install_remote(
        &self,
        client: &KiwixCatalogClient,
        remote: &RemoteLibrary,
        cancel: &Arc<AtomicBool>,
        on_progress: impl FnMut(DownloadProgress),
    ) -> anyhow::Result<InstallOutcome> {
        // Download & verify without holding `self.store`'s mutex or writing `knowledge.json`,
        // then commit directly onto the live store so concurrent mutations are never lost.
        let downloaded = KnowledgeStore::download_remote(
            &self.paths,
            client,
            remote,
            cancel,
            on_progress,
        )
        .await?;
        let outcome = {
            let mut guard = self.store.lock().unwrap();
            guard.commit_downloaded_remote(downloaded)?
        };
        self.stop_server().await;
        self.bus.emit(AppEvent::Knowledge);
        Ok(outcome)
    }

    /// Imports an existing `.zim` file from disk, updates state, and resets `kiwix-serve`.
    pub async fn import_local_zim(
        &self,
        source: &Path,
        copy_into_store: bool,
        title_override: Option<&str>,
    ) -> anyhow::Result<InstallOutcome> {
        let outcome = {
            let mut store = self.store.lock().unwrap();
            store.import_local_zim(source, copy_into_store, title_override)?
        };
        self.stop_server().await;
        self.bus.emit(AppEvent::Knowledge);
        Ok(outcome)
    }

    pub async fn activate_snapshot(&self, key: &str, snapshot_id: &str) -> anyhow::Result<()> {
        {
            let mut store = self.store.lock().unwrap();
            store.activate_snapshot(key, snapshot_id)?;
        }
        self.stop_server().await;
        self.bus.emit(AppEvent::Knowledge);
        Ok(())
    }

    pub async fn set_enabled(&self, key: &str, enabled: bool) -> anyhow::Result<()> {
        {
            let mut store = self.store.lock().unwrap();
            store.set_enabled(key, enabled)?;
        }
        self.stop_server().await;
        self.bus.emit(AppEvent::Knowledge);
        Ok(())
    }

    pub async fn delete_snapshot(&self, key: &str, snapshot_id: &str) -> anyhow::Result<u64> {
        let reclaimed = {
            let mut store = self.store.lock().unwrap();
            store.delete_snapshot(key, snapshot_id)?
        };
        self.stop_server().await;
        self.bus.emit(AppEvent::Knowledge);
        Ok(reclaimed)
    }

    pub async fn delete_old_versions(&self, key: &str) -> anyhow::Result<u64> {
        let reclaimed = {
            let mut store = self.store.lock().unwrap();
            store.delete_old_versions(key)?
        };
        self.bus.emit(AppEvent::Knowledge);
        Ok(reclaimed)
    }

    pub async fn delete_library(&self, key: &str) -> anyhow::Result<u64> {
        let reclaimed = {
            let mut store = self.store.lock().unwrap();
            store.delete_library(key)?
        };
        self.stop_server().await;
        self.bus.emit(AppEvent::Knowledge);
        Ok(reclaimed)
    }

    pub fn plan_update_disk_space(&self, key: &str, incoming_bytes: u64, free_bytes: u64) -> DiskSwapPlan {
        self.store
            .lock()
            .unwrap()
            .plan_update_disk_space(key, incoming_bytes, free_bytes)
    }

    /// Checks installed libraries against Kiwix OPDS (gracefully degrading to `AgingOffline`
    /// when offline), caches the results, and emits `AppEvent::Knowledge`.
    pub async fn check_updates(&self, client: &KiwixCatalogClient) -> Vec<LibraryUpdateStatus> {
        let mut temp_store = KnowledgeStore::load(&self.paths);
        let statuses = temp_store.check_updates(client, now_unix_secs()).await;
        {
            let mut guard = self.store.lock().unwrap();
            guard.state.last_update_check_secs = temp_store.state.last_update_check_secs;
        }
        *self.updates.lock().unwrap() = statuses.clone();
        self.bus.emit(AppEvent::Knowledge);
        statuses
    }

    pub fn cached_updates(&self) -> Vec<LibraryUpdateStatus> {
        self.updates.lock().unwrap().clone()
    }

    /// Number of installed libraries that are past the user's staleness threshold (either with a
    /// newer Kiwix release available or aging offline).
    pub fn stale_update_count(&self) -> usize {
        self.updates
            .lock()
            .unwrap()
            .iter()
            .filter(|status| {
                matches!(
                    status,
                    LibraryUpdateStatus::UpdateAvailable {
                        past_threshold: true,
                        ..
                    } | LibraryUpdateStatus::AgingOffline { .. }
                )
            })
            .count()
    }
}

/// Per-turn Entropy [`ToolProvider`] exposing `knowledge_search` and `knowledge_read`, and
/// recording every read article deterministically for UI provenance cards.
pub struct KnowledgeToolProvider {
    manager: Arc<KnowledgeManager>,
    recorded: Arc<Mutex<Vec<KnowledgeCitation>>>,
}

impl KnowledgeToolProvider {
    pub fn new(manager: Arc<KnowledgeManager>) -> Self {
        Self {
            manager,
            recorded: Arc::new(Mutex::new(Vec::new())),
        }
    }

    /// Returns a concise system-prompt block describing active offline libraries and the inline
    /// `[1]` citation convention. Empty when no libraries are active.
    pub fn prompt_guidance(&self) -> String {
        let lines = self.manager.active_library_prompt_lines();
        if lines.is_empty() {
            return String::new();
        }
        format!(
            "\n\n## Offline Knowledge Libraries\n\
             You have read-only access to local offline reference libraries via `{TOOL_KNOWLEDGE_SEARCH}` and `{TOOL_KNOWLEDGE_READ}`:\n\
             {}\n\
             Use these tools when you need factual, historical, scientific, or API reference details you are not certain about rather than guessing. \
             When you rely on facts from `{TOOL_KNOWLEDGE_READ}`, cite the source inline using its reference tag (for example `[1]`, `[2]`).",
            lines.join("\n")
        )
    }

    /// Takes all citations deterministically recorded during this turn.
    pub fn take_recorded_citations(&self) -> Vec<KnowledgeCitation> {
        std::mem::take(&mut *self.recorded.lock().unwrap())
    }

    fn record_read(
        &self,
        book: &str,
        path: &str,
        article_title: &str,
        section: Option<&str>,
        markdown: &str,
    ) -> KnowledgeCitation {
        let mut recorded = self.recorded.lock().unwrap();
        if let Some(existing) = recorded.iter().find(|c| {
            c.book == book
                && c.path == path
                && c.section.as_deref() == section
        }) {
            return existing.clone();
        }
        let ref_id = (recorded.len() as u32) + 1;
        let (library_title, release_date) = self.manager.describe_book(book);
        let excerpt = extract_contextual_excerpt(markdown, EXCERPT_MAX_CHARS);
        let citation = KnowledgeCitation {
            ref_id,
            book: book.to_string(),
            library_title,
            release_date,
            path: path.to_string(),
            article_title: if article_title.trim().is_empty() {
                path.to_string()
            } else {
                article_title.trim().to_string()
            },
            section: section.map(ToString::to_string),
            excerpt,
        };
        recorded.push(citation.clone());
        citation
    }
}

impl ToolProvider for KnowledgeToolProvider {
    fn definitions(&self) -> Vec<Value> {
        vec![
            json!({
                "type": "function",
                "function": {
                    "name": TOOL_KNOWLEDGE_SEARCH,
                    "description": "Search local offline Kiwix knowledge libraries (such as Wikipedia, MDN, or DevDocs). Returns matching article titles, book IDs, paths, and short snippets. Follow up with knowledge_read to inspect an article.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "query": {
                                "type": "string",
                                "description": "Search terms (e.g. 'WebGPU compute shaders' or 'Battle of Hastings')."
                            },
                            "library": {
                                "type": "string",
                                "description": "Optional book ID to restrict the search to a single offline library."
                            },
                            "limit": {
                                "type": "integer",
                                "description": "Maximum number of hits to return (1–15, default 6)."
                            }
                        },
                        "required": ["query"]
                    }
                }
            }),
            json!({
                "type": "function",
                "function": {
                    "name": TOOL_KNOWLEDGE_READ,
                    "description": "Read an article (or a specific section of an article) from a local offline Kiwix library as clean Markdown. Returns a reference tag like [1] you can cite inline in your answer.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "book": {
                                "type": "string",
                                "description": "Book ID returned by knowledge_search."
                            },
                            "path": {
                                "type": "string",
                                "description": "Article path returned by knowledge_search."
                            },
                            "section": {
                                "type": "string",
                                "description": "Optional heading name to jump directly to a specific section of a long article."
                            },
                            "max_chars": {
                                "type": "integer",
                                "description": "Maximum characters to return (default 5000, max 12000)."
                            }
                        },
                        "required": ["book", "path"]
                    }
                }
            }),
        ]
    }

    fn handles(&self, name: &str) -> bool {
        matches!(name, TOOL_KNOWLEDGE_SEARCH | TOOL_KNOWLEDGE_READ)
    }

    fn needs_approval(&self, _name: &str, _policy: ApprovalPolicy) -> bool {
        // Offline read-only lookups never modify files, run shell commands, or touch the network.
        false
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
            if *cancel.borrow() {
                return "Cancelled.".into();
            }
            let work = self.execute_call(&name, &arguments);
            tokio::select! {
                res = work => res,
                _ = cancel.changed() => "Cancelled.".into(),
            }
        })
    }
}

impl KnowledgeToolProvider {
    async fn execute_call(&self, name: &str, arguments: &str) -> String {
        let args: Value = match serde_json::from_str(arguments) {
            Ok(v) => v,
            Err(e) => return format!("Invalid JSON arguments for {name}: {e}"),
        };

        let client = match self.manager.ensure_client().await {
            Ok(c) => c,
            Err(e) => return format!("Offline knowledge server unavailable: {e:#}"),
        };

        match name {
            TOOL_KNOWLEDGE_SEARCH => {
                let Some(query) = args.get("query").and_then(Value::as_str).map(str::trim) else {
                    return "Missing required parameter `query`.".into();
                };
                if query.is_empty() {
                    return "Parameter `query` must not be empty.".into();
                }
                let library = args
                    .get("library")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let limit = args
                    .get("limit")
                    .and_then(Value::as_u64)
                    .map(|n| (n as usize).clamp(1, MAX_SEARCH_LIMIT))
                    .unwrap_or(DEFAULT_SEARCH_LIMIT);

                match client.search(query, library, limit).await {
                    Ok(res) => format_search_results(query, &res),
                    Err(e) => format!("Offline knowledge search failed: {e:#}"),
                }
            }
            TOOL_KNOWLEDGE_READ => {
                let Some(book) = args.get("book").and_then(Value::as_str).map(str::trim) else {
                    return "Missing required parameter `book`.".into();
                };
                let Some(path) = args.get("path").and_then(Value::as_str).map(str::trim) else {
                    return "Missing required parameter `path`.".into();
                };
                let section = args
                    .get("section")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let max_chars = args
                    .get("max_chars")
                    .and_then(Value::as_u64)
                    .map(|n| (n as usize).clamp(512, MAX_TOOL_MAX_CHARS))
                    .unwrap_or(DEFAULT_TOOL_MAX_CHARS.min(DEFAULT_MAX_CHARS));

                match client.read_article(book, path, section, Some(max_chars)).await {
                    Ok(article) => {
                        let citation = self.record_read(
                            &article.book,
                            &article.path,
                            &article.title,
                            article.matched_section.as_deref(),
                            &article.content,
                        );
                        format_article_result(&citation, &article)
                    }
                    Err(e) => format!("Failed to read offline article `{book}/{path}`: {e:#}"),
                }
            }
            other => format!("Unknown knowledge tool: {other}"),
        }
    }
}

fn format_search_results(
    query: &str,
    res: &superviser_core::knowledge::SearchResponse,
) -> String {
    if res.hits.is_empty() {
        return format!("No offline knowledge hits found for {query:?}.");
    }
    let mut out = format!(
        "Found {} offline result(s) for {:?} (showing {}):\n",
        res.total_results,
        query,
        res.hits.len()
    );
    for (idx, hit) in res.hits.iter().enumerate() {
        out.push_str(&format!(
            "\n{}. {} [{}]\n   book: {} | path: {}\n",
            idx + 1,
            hit.title,
            hit.book_title,
            hit.book,
            hit.path
        ));
        if !hit.snippet.is_empty() {
            out.push_str(&format!("   {}\n", hit.snippet));
        }
    }
    out.push_str(&format!(
        "\nCall `{TOOL_KNOWLEDGE_READ}` with `book` and `path` (and optional `section`) to read an article."
    ));
    out
}

fn format_article_result(
    citation: &KnowledgeCitation,
    article: &superviser_core::knowledge::ArticleContent,
) -> String {
    let mut header = format!(
        "[Source [{}]] {}",
        citation.ref_id, citation.library_title
    );
    if let Some(date) = &citation.release_date {
        header.push_str(&format!(" ({date})"));
    }
    header.push_str(&format!(" — {}\n", citation.article_title));
    if let Some(sec) = &article.matched_section {
        header.push_str(&format!("Section: {sec}\n"));
    }
    if !article.headings.is_empty() {
        let preview: Vec<&str> = article.headings.iter().take(12).map(String::as_str).collect();
        let more = if article.headings.len() > preview.len() {
            format!(" (+{} more)", article.headings.len() - preview.len())
        } else {
            String::new()
        };
        header.push_str(&format!("Headings: {}{more}\n", preview.join(" | ")));
    }
    let mut out = format!("{header}\n{}", article.content);
    if article.truncated {
        out.push_str(&format!(
            "\n\n[Truncated at {} of {} chars. Call `{TOOL_KNOWLEDGE_READ}` with a specific `section` heading to read further.]",
            article.content.chars().count(),
            article.total_chars
        ));
    }
    out
}

/// Extracts valid inline reference IDs (`[1]`, `[2]`, `[1, 2]`, `[1][2]`) from the assistant's
/// final text while ignoring fenced code blocks, inline code spans, array indexing (`arr[1]`),
/// and Markdown links (`[1](https://...)`).
pub fn extract_cited_ref_ids(text: &str, valid_ids: &[u32]) -> Vec<u32> {
    if valid_ids.is_empty() || text.is_empty() {
        return Vec::new();
    }
    let mut found = Vec::new();
    let mut in_fence = false;

    for line in text.lines() {
        if line.trim_start().starts_with("```") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            continue;
        }
        let bytes = line.as_bytes();
        let mut i = 0usize;
        let mut in_code = false;
        while i < bytes.len() {
            if bytes[i] == b'`' {
                in_code = !in_code;
                i += 1;
                continue;
            }
            if !in_code && bytes[i] == b'[' {
                // Skip array indexing like `items[1]` (preceded directly by identifier char or `)`).
                let prev_is_ident = i > 0
                    && (bytes[i - 1].is_ascii_alphanumeric()
                        || bytes[i - 1] == b'_'
                        || bytes[i - 1] == b')');
                if !prev_is_ident
                    && let Some(rel_end) = line[i + 1..].find(']')
                {
                    let end = i + 1 + rel_end;
                    let inside = &line[i + 1..end];
                    // Skip Markdown links `[1](url)`.
                    let followed_by_paren = bytes.get(end + 1) == Some(&b'(');
                    if !followed_by_paren
                        && !inside.is_empty()
                        && inside
                            .bytes()
                            .all(|b| b.is_ascii_digit() || matches!(b, b',' | b' '))
                    {
                        for part in inside.split(',') {
                            if let Ok(num) = part.trim().parse::<u32>()
                                && valid_ids.contains(&num)
                                && !found.contains(&num)
                            {
                                found.push(num);
                            }
                        }
                        i = end + 1;
                        continue;
                    }
                }
            }
            i += 1;
        }
    }

    found
}

/// Extracts a concise contextual prose paragraph from cleaned article Markdown for instant
/// display in source preview cards.
pub fn extract_contextual_excerpt(markdown: &str, max_chars: usize) -> String {
    let mut in_fence = false;
    let mut current = String::new();
    let mut fallback = String::new();

    let flush = |para: &mut String, chosen: &mut Option<String>, fallback: &mut String| {
        let trimmed = para.trim();
        if trimmed.is_empty() {
            return;
        }
        if fallback.is_empty() {
            *fallback = trimmed.to_string();
        }
        // Prefer the first real prose paragraph (not just a heading or table separator).
        let is_heading = trimmed.starts_with('#');
        let is_table = trimmed.starts_with('|');
        let is_rule = trimmed == "---";
        if chosen.is_none() && !is_heading && !is_table && !is_rule && trimmed.len() >= 24 {
            *chosen = Some(trimmed.to_string());
        }
        para.clear();
    };

    let mut chosen: Option<String> = None;
    for line in markdown.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("```") {
            flush(&mut current, &mut chosen, &mut fallback);
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            continue;
        }
        if trimmed.is_empty() {
            flush(&mut current, &mut chosen, &mut fallback);
            if chosen.is_some() {
                break;
            }
        } else if trimmed.starts_with('#') {
            flush(&mut current, &mut chosen, &mut fallback);
        } else {
            if !current.is_empty() {
                current.push(' ');
            }
            current.push_str(trimmed);
        }
    }
    flush(&mut current, &mut chosen, &mut fallback);

    let text = chosen.unwrap_or(fallback);
    trim_excerpt(&text, max_chars)
}

fn trim_excerpt(text: &str, max_chars: usize) -> String {
    let count = text.chars().count();
    if count <= max_chars {
        return text.to_string();
    }
    let cutoff = text
        .char_indices()
        .nth(max_chars.saturating_sub(1))
        .map_or(text.len(), |(idx, _)| idx);
    let prefix = &text[..cutoff];
    let min_keep = cutoff.saturating_mul(3) / 4;
    let cut = prefix
        .rfind(". ")
        .map(|p| p + 1)
        .filter(|&p| p >= min_keep)
        .or_else(|| prefix.rfind(' ').filter(|&p| p >= min_keep))
        .unwrap_or(cutoff);
    let snippet = text[..cut].trim_end();
    if snippet.ends_with('.') {
        snippet.to_string()
    } else {
        format!("{snippet}…")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_inline_citations_and_ignores_code_and_arrays() {
        let reply = "\
Rust was started by Graydon Hoare in 2006 [1] and reached 1.0 in 2015 [1, 2].\n\
Here is a code sample:\n\
```rust\n\
let x = items[3]; // [4]\n\
```\n\
Inline code `arr[3]` and identifier foo[4] and link [5](https://example.com) are ignored.\n\
Another fact [2][6] and invalid [99].";

        let ids = extract_cited_ref_ids(reply, &[1, 2, 3, 4, 5, 6]);
        assert_eq!(ids, vec![1, 2, 6]);
    }

    #[test]
    fn extracts_contextual_prose_paragraph_skipping_headings_and_code() {
        let md = "\
# Rust (programming language)

```
fn main() {}
```

**Rust** is a general-purpose programming language emphasizing performance, type safety, and concurrency.

## History

Graydon Hoare started it in 2006.";

        let excerpt = extract_contextual_excerpt(md, 420);
        assert!(excerpt.starts_with("**Rust** is a general-purpose"));
        assert!(!excerpt.contains("fn main"));
    }

    #[test]
    fn turn_citations_splits_cited_and_consulted_sources() {
        let c1 = KnowledgeCitation {
            ref_id: 1,
            book: "wiki".into(),
            library_title: "Wikipedia".into(),
            release_date: Some("2026-09-14".into()),
            path: "A/Rust".into(),
            article_title: "Rust".into(),
            section: None,
            excerpt: "Rust is a systems language.".into(),
        };
        let c2 = KnowledgeCitation {
            ref_id: 2,
            book: "wiki".into(),
            library_title: "Wikipedia".into(),
            release_date: Some("2026-09-14".into()),
            path: "A/DeadEnd".into(),
            article_title: "DeadEnd".into(),
            section: None,
            excerpt: "Unrelated page.".into(),
        };

        let turn = TurnCitations {
            msg_index: 3,
            sources: vec![c1.clone(), c2.clone()],
            cited_ref_ids: vec![1],
        };
        assert!(turn.has_explicit_citations());
        assert_eq!(turn.cited_sources(), vec![&c1]);
        assert_eq!(turn.uncited_sources(), vec![&c2]);

        let fallback = TurnCitations {
            msg_index: 5,
            sources: vec![c1, c2],
            cited_ref_ids: Vec::new(),
        };
        assert!(!fallback.has_explicit_citations());
        assert!(fallback.cited_sources().is_empty());
        assert_eq!(fallback.uncited_sources().len(), 2);
    }

    #[test]
    fn citation_store_persists_forks_prunes_and_deletes() {
        let dir = std::env::temp_dir().join(format!(
            "superviser-citations-test-{}-{}",
            std::process::id(),
            now_unix_secs()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let store = CitationStore::in_dir(dir.clone());

        let turn1 = TurnCitations {
            msg_index: 2,
            sources: vec![KnowledgeCitation {
                ref_id: 1,
                book: "wiki".into(),
                library_title: "Wikipedia".into(),
                release_date: Some("2026-09".into()),
                path: "A/Test".into(),
                article_title: "Test".into(),
                section: None,
                excerpt: "Example excerpt.".into(),
            }],
            cited_ref_ids: vec![1],
        };
        let turn2 = TurnCitations {
            msg_index: 6,
            ..turn1.clone()
        };

        store.record("proj1", "chat1", turn1.clone()).unwrap();
        store.record("proj1", "chat1", turn2.clone()).unwrap();
        assert_eq!(store.list("proj1", "chat1").len(), 2);

        store.copy_for_fork("proj1", "chat1", "chat_fork", 5);
        assert_eq!(store.list("proj1", "chat_fork"), vec![turn1.clone()]);

        store.prune_from("proj1", "chat1", 4);
        assert_eq!(store.list("proj1", "chat1"), vec![turn1]);

        store.delete_project("proj1");
        assert!(store.list("proj1", "chat1").is_empty());
        assert!(store.list("proj1", "chat_fork").is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn knowledge_tool_provider_is_read_only_and_declares_both_tools() {
        let dir = std::env::temp_dir().join(format!(
            "superviser-ktp-test-{}-{}",
            std::process::id(),
            now_unix_secs()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let manager = Arc::new(KnowledgeManager::new(Paths::at(&dir), EventBus::new()));
        let provider = KnowledgeToolProvider::new(manager);

        let defs = provider.definitions();
        assert_eq!(defs.len(), 2);
        assert!(provider.handles(TOOL_KNOWLEDGE_SEARCH));
        assert!(provider.handles(TOOL_KNOWLEDGE_READ));
        assert!(!provider.handles("bash"));
        assert!(!provider.needs_approval(TOOL_KNOWLEDGE_SEARCH, ApprovalPolicy::Everything));
        assert!(!provider.needs_approval(TOOL_KNOWLEDGE_READ, ApprovalPolicy::Everything));
        assert!(provider.prompt_guidance().is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn stop_server_increments_generation_and_wakes_waiters_immediately() {
        let dir = std::env::temp_dir().join(format!(
            "superviser-km-gen-test-{}-{}",
            std::process::id(),
            now_unix_secs()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let manager = Arc::new(KnowledgeManager::new(Paths::at(&dir), EventBus::new()));

        let gen0 = manager.server_gen.load(Ordering::SeqCst);
        // Hold `server` lock as if `ensure_client` is mid-startup; `stop_server` MUST still bump
        // `server_gen` and wake `stop_notify` immediately before waiting for the lock.
        let slot = manager.server.lock().await;
        let waiter = {
            let m = Arc::clone(&manager);
            tokio::spawn(async move {
                loop {
                    let fut = m.stop_notify.notified();
                    tokio::pin!(fut);
                    fut.as_mut().enable();
                    if m.server_gen.load(Ordering::SeqCst) != gen0 {
                        return m.server_gen.load(Ordering::SeqCst);
                    }
                    fut.await;
                }
            })
        };
        let stopper = {
            let m = Arc::clone(&manager);
            tokio::spawn(async move {
                m.stop_server().await;
            })
        };
        let observed_gen = tokio::time::timeout(Duration::from_secs(2), waiter)
            .await
            .expect("waiter should wake immediately on stop_server")
            .unwrap();
        assert_eq!(observed_gen, gen0 + 1);
        drop(slot);
        tokio::time::timeout(Duration::from_secs(2), stopper)
            .await
            .expect("stop_server should complete once lock is released")
            .unwrap();

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn commit_downloaded_remote_on_live_store_preserves_concurrent_settings_updates() {
        let dir = std::env::temp_dir().join(format!(
            "superviser-km-commit-test-{}-{}",
            std::process::id(),
            now_unix_secs()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let paths = Paths::at(&dir);
        let manager = KnowledgeManager::new(paths.clone(), EventBus::new());

        // Simulate a concurrent settings update happening while a remote download was in flight.
        let mut settings = manager.settings();
        settings.keep_old_versions = true;
        settings.stale_after_days = Some(123);
        manager.update_settings(settings).unwrap();

        // Commit a freshly downloaded snapshot directly onto `self.store`.
        let zim_path = dir.join("wiki.zim");
        std::fs::write(&zim_path, b"ZIM\x04dummy").unwrap();
        let downloaded = superviser_core::knowledge::DownloadedRemote {
            remote: RemoteLibrary {
                id: "id1".into(),
                name: "wikipedia_en_top".into(),
                flavour: "nopic".into(),
                title: "Wikipedia".into(),
                summary: String::new(),
                language: "eng".into(),
                category: "wikipedia".into(),
                updated: "2026-09-14T00:00:00Z".into(),
                issued: None,
                size_bytes: 9,
                article_count: Some(1),
                media_count: Some(0),
                acquisition_url: None,
                content_href: None,
                has_fulltext_index: false,
            },
            key: "wikipedia_en_top_nopic".into(),
            release_tag: "2026-09-14".into(),
            filename: "wiki.zim".into(),
            path: zim_path,
            size_bytes: 9,
            sha256: None,
            downloaded_at_secs: now_unix_secs(),
        };
        {
            let mut guard = manager.store.lock().unwrap();
            guard.commit_downloaded_remote(downloaded).unwrap();
        }

        // Both the concurrent settings update AND the newly installed library are preserved on disk.
        let reloaded = KnowledgeStore::load(&paths);
        assert!(reloaded.settings().keep_old_versions);
        assert_eq!(reloaded.settings().stale_after_days, Some(123));
        assert_eq!(reloaded.libraries().len(), 1);
        assert_eq!(reloaded.libraries()[0].key, "wikipedia_en_top_nopic");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
