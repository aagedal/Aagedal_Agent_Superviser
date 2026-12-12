//! Backend runtime for offline Kiwix ZIM knowledge libraries:
//! - Lazy [`KiwixServer`] supervision (starts on first query or browser open, restarts cleanly
//!   when active snapshots change, stops on app shutdown).
//! - Entropy [`ToolProvider`] exposing strictly read-only `knowledge_search` and `knowledge_read`
//!   tools with deterministic per-turn source recording and inline `[1]` reference tags.
//! - Persistent per-chat [`CitationStore`] (`<data>/knowledge/citations/<project>/<chat>.json`)
//!   storing port-independent `(book, path, section)` references and contextual article excerpts.

use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, bail};
use entropy::{ApprovalPolicy, OutputCallback, ToolProvider};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use superviser_core::knowledge::{
    ArticleContent, DEFAULT_MAX_CHARS, DiskSwapPlan, DownloadProgress, GuidePackIndex,
    InstallOutcome, InstalledGuidePack, InstalledLibrary, KiwixCatalogClient, KiwixClient,
    KiwixServer, KiwixServerConfig, KnowledgeSettings, KnowledgeStore, LibraryUpdateStatus,
    PackUpdateStatus, RemoteGuidePack, RemoteLibrary, SearchHit, SearchResponse,
    check_pack_update, download_and_extract_pack, github_http_client, now_unix_secs,
    release_tag_from_iso, resolve_kiwix_serve, strip_pack_book_id,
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
    /// When set, this citation points to a local workspace document (PDF, DOCX, PPTX, XLSX, CSV)
    /// rather than an offline Kiwix ZIM article, and clicking Open opens the local file directly.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_file: Option<PathBuf>,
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

/// Target returned when opening a saved offline knowledge citation from the UI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KnowledgeOpenTarget {
    /// Localhost `kiwix-serve` article URL (for Kiwix `.zim` libraries).
    Url(String),
    /// On-disk Markdown guide file path (for Agent Guide Packs).
    File(PathBuf),
}

/// Shared backend manager for offline Kiwix ZIM libraries, Agent Guide Packs, lazy `kiwix-serve`
/// lifecycle, update checks, stateless MCP serving, and persistent per-chat citations.
pub struct KnowledgeManager {
    paths: Paths,
    bus: EventBus,
    store: Arc<Mutex<KnowledgeStore>>,
    server: tokio::sync::Mutex<Option<KiwixServer>>,
    /// Monotonic generation bumped by `stop_server` so an in-flight `ensure_client` startup
    /// detects supersession and stops its `kiwix-serve` process instead of storing a stale server.
    server_gen: AtomicU64,
    /// Wakes an in-flight `ensure_client` `wait_ready` immediately when `stop_server` is called.
    stop_notify: Notify,
    served_books: Mutex<Vec<RemoteLibrary>>,
    updates: Mutex<Vec<LibraryUpdateStatus>>,
    pack_updates: Mutex<Vec<PackUpdateStatus>>,
    pack_indexes: Mutex<HashMap<String, Arc<GuidePackIndex>>>,
    pack_index_gen: AtomicU64,
    pub citations: Arc<CitationStore>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum BookTarget {
    Pack(String),
    Kiwix,
}

impl KnowledgeManager {
    pub fn new(paths: Paths, bus: EventBus) -> Self {
        let store = KnowledgeStore::load(&paths);
        let citations = Arc::new(CitationStore::in_dir(paths.knowledge_citations_dir()));
        Self {
            paths,
            bus,
            store: Arc::new(Mutex::new(store)),
            server: tokio::sync::Mutex::new(None),
            server_gen: AtomicU64::new(0),
            stop_notify: Notify::new(),
            served_books: Mutex::new(Vec::new()),
            updates: Mutex::new(Vec::new()),
            pack_updates: Mutex::new(Vec::new()),
            pack_indexes: Mutex::new(HashMap::new()),
            pack_index_gen: AtomicU64::new(0),
            citations,
        }
    }

    /// Fast in-memory check for whether at least one enabled Kiwix ZIM or Agent Guide Pack exists.
    pub fn has_active_libraries(&self) -> bool {
        let store = self.store.lock().unwrap();
        !store.active_zim_paths().is_empty() || !store.active_packs().is_empty()
    }

    /// Fast in-memory check for whether at least one enabled Kiwix `.zim` archive exists.
    pub fn has_active_zims(&self) -> bool {
        !self.store.lock().unwrap().active_zim_paths().is_empty()
    }

    pub fn libraries(&self) -> Vec<InstalledLibrary> {
        self.store.lock().unwrap().libraries().to_vec()
    }

    pub fn packs(&self) -> Vec<InstalledGuidePack> {
        self.store.lock().unwrap().packs().to_vec()
    }

    pub fn cached_pack_updates(&self) -> Vec<PackUpdateStatus> {
        self.pack_updates.lock().unwrap().clone()
    }

    /// Loads (or returns a cached) BM25 index for an installed guide pack `key`,
    /// running disk scanning and BM25 indexing on a blocking pool thread on cache miss.
    async fn load_pack_index_async(&self, key: &str) -> anyhow::Result<Arc<GuidePackIndex>> {
        if let Some(cached) = self.pack_indexes.lock().unwrap().get(key).cloned() {
            return Ok(cached);
        }
        let gen_before = self.pack_index_gen.load(Ordering::SeqCst);
        let pack = self
            .store
            .lock()
            .unwrap()
            .pack(key)
            .cloned()
            .with_context(|| format!("guide pack not found: {key}"))?;
        let index = tokio::task::spawn_blocking(move || {
            GuidePackIndex::load_dir(&pack.key, &pack.title, &pack.path).map(Arc::new)
        })
        .await
        .context("loading guide pack index panicked")??;
        let still_present = self.store.lock().unwrap().pack(key).is_some();
        if still_present {
            let mut indexes = self.pack_indexes.lock().unwrap();
            if self.pack_index_gen.load(Ordering::SeqCst) == gen_before {
                indexes.insert(key.to_string(), index.clone());
            }
        }
        Ok(index)
    }

    fn invalidate_pack_index(&self, key: &str) {
        let mut indexes = self.pack_indexes.lock().unwrap();
        self.pack_index_gen.fetch_add(1, Ordering::SeqCst);
        indexes.remove(key);
    }

    fn prune_library_update(&self, key: &str) {
        self.updates.lock().unwrap().retain(|u| match u {
            LibraryUpdateStatus::UpToDate { key: k, .. }
            | LibraryUpdateStatus::UpdateAvailable { key: k, .. }
            | LibraryUpdateStatus::AgingOffline { key: k, .. } => k != key,
        });
    }

    fn resolve_book_target(&self, book: &str) -> anyhow::Result<BookTarget> {
        if let Some(key) = strip_pack_book_id(book) {
            let store = self.store.lock().unwrap();
            let pack = store
                .pack(key)
                .with_context(|| format!("Guide pack `{key}` not found."))?;
            return Ok(BookTarget::Pack(pack.key.clone()));
        }
        let trimmed = book.trim();
        let served_has_book = self
            .served_books
            .lock()
            .unwrap()
            .iter()
            .any(|b| b.local_book_id() == Some(trimmed));
        if !served_has_book {
            let store = self.store.lock().unwrap();
            if let Some(pack) = store.pack(trimmed) {
                return Ok(BookTarget::Pack(pack.key.clone()));
            }
        }
        Ok(BookTarget::Kiwix)
    }

    fn resolve_pack_key(&self, book: &str) -> Option<String> {
        match self.resolve_book_target(book).ok()? {
            BookTarget::Pack(key) => Some(key),
            BookTarget::Kiwix => None,
        }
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

    /// One-line summaries of currently enabled Agent Guide Packs and Kiwix libraries for inclusion
    /// in Entropy's system prompt and MCP tool descriptions.
    pub fn active_library_prompt_lines(&self) -> Vec<String> {
        let store = self.store.lock().unwrap();
        let served = self.served_books.lock().unwrap();
        let mut lines = Vec::new();
        for pack in store.active_packs() {
            let mut line = format!("- {}", pack.title);
            if let Some(ver) = pack.version.as_deref().filter(|s| !s.is_empty()) {
                line.push_str(&format!(" ({ver})"));
            } else if let Some(d) = pack
                .released_at
                .as_deref()
                .map(release_tag_from_iso)
                .filter(|d| d != "unknown")
            {
                line.push_str(&format!(" ({d})"));
            }
            line.push_str(&format!(" [book: `{}`]", pack.book_id()));
            if !pack.topic_hint.is_empty() {
                line.push_str(&format!(" — {}", pack.topic_hint));
            }
            lines.push(line);
        }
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
        let mut start_gen = self.server_gen.load(Ordering::SeqCst);
        let mut active_zims = self.store.lock().unwrap().active_zim_paths();
        if active_zims.is_empty() {
            if let Some(mut existing) = slot.take() {
                existing.stop().await;
            }
            self.served_books.lock().unwrap().clear();
            bail!("No offline knowledge libraries are installed or enabled.");
        }

        if let Some(existing) = slot.as_mut()
            && existing.is_running()
            && existing.zim_files() == active_zims.as_slice()
        {
            return Ok(existing.client());
        }
        if let Some(mut existing) = slot.take() {
            existing.stop().await;
            // Re-snapshot generation and active ZIMs together after stopping the old
            // server so any concurrent store mutation during `stop().await` is observed.
            start_gen = self.server_gen.load(Ordering::SeqCst);
            active_zims = self.store.lock().unwrap().active_zim_paths();
            if active_zims.is_empty() {
                self.served_books.lock().unwrap().clear();
                bail!("No offline knowledge libraries are installed or enabled.");
            }
        }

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

    /// Resolves a port-independent `(book, path, section)` citation into either a local Markdown
    /// guide file (for Agent Guide Packs) or a live localhost `kiwix-serve` URL (for Kiwix ZIMs).
    pub async fn open_article_target(
        &self,
        book: &str,
        path: &str,
        section: Option<&str>,
    ) -> anyhow::Result<KnowledgeOpenTarget> {
        if let BookTarget::Pack(pack_key) = self.resolve_book_target(book)? {
            let index = self.load_pack_index_async(&pack_key).await?;
            let file = index
                .resolve_file_path(path)
                .with_context(|| format!("guide `{path}` not found in pack `{pack_key}`"))?;
            return Ok(KnowledgeOpenTarget::File(file));
        }
        let url = self.open_article_url(book, path, section).await?;
        Ok(KnowledgeOpenTarget::Url(url))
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

    /// Searches across all enabled Agent Guide Packs and Kiwix ZIM libraries (or a single
    /// `library` book ID when provided). Never starts `kiwix-serve` if only Guide Packs are
    /// queried or active.
    pub async fn search_all(
        &self,
        query: &str,
        library: Option<&str>,
        limit: usize,
    ) -> anyhow::Result<SearchResponse> {
        let query = query.trim();
        if query.is_empty() {
            return Ok(SearchResponse {
                total_results: 0,
                hits: Vec::new(),
            });
        }
        let limit = limit.clamp(1, MAX_SEARCH_LIMIT);

        // If `library` explicitly targets an installed Guide Pack, search only that pack.
        if let Some(lib_filter) = library.map(str::trim).filter(|s| !s.is_empty()) {
            if let BookTarget::Pack(pack_key) = self.resolve_book_target(lib_filter)? {
                let enabled = self
                    .store
                    .lock()
                    .unwrap()
                    .pack(&pack_key)
                    .is_some_and(|p| p.enabled);
                if !enabled {
                    bail!("Guide pack `{pack_key}` is currently disabled.");
                }
                let index = self.load_pack_index_async(&pack_key).await?;
                let pack_hits = index.search(query, limit);
                let total_results = pack_hits.len() as u64;
                let hits = pack_hits.into_iter().map(|h| h.hit).collect();
                return Ok(SearchResponse {
                    total_results,
                    hits,
                });
            }
            let client = self.ensure_client().await?;
            return client.search(query, Some(lib_filter), limit).await;
        }

        // Unfiltered search: query enabled Guide Packs in-process + Kiwix ZIMs (if any enabled).
        let active_packs = self.store.lock().unwrap().active_packs();
        let has_zims = self.has_active_zims();
        if active_packs.is_empty() && !has_zims {
            bail!("No offline knowledge libraries or guide packs are installed or enabled.");
        }

        let mut pack_scored = Vec::new();
        for pack in &active_packs {
            if let Ok(index) = self.load_pack_index_async(&pack.key).await {
                pack_scored.extend(index.search(query, limit));
            }
        }
        pack_scored.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        let pack_total = pack_scored.len() as u64;

        let zim_resp = if has_zims {
            match self.ensure_client().await {
                Ok(client) => match client.search(query, None, limit).await {
                    Ok(resp) => Some(resp),
                    Err(e) if !pack_scored.is_empty() => {
                        tracing::warn!("kiwix-serve search failed while guide packs succeeded: {e:#}");
                        None
                    }
                    Err(e) => return Err(e),
                },
                Err(e) if !pack_scored.is_empty() => {
                    tracing::warn!("kiwix-serve unavailable while guide packs succeeded: {e:#}");
                    None
                }
                Err(e) => return Err(e),
            }
        } else {
            None
        };

        let pack_hits: Vec<SearchHit> = pack_scored.into_iter().map(|h| h.hit).collect();
        match zim_resp {
            None => Ok(SearchResponse {
                total_results: pack_total,
                hits: pack_hits.into_iter().take(limit).collect(),
            }),
            Some(zim) if pack_hits.is_empty() => Ok(zim),
            Some(zim) => {
                // Blend Guide Pack hits and Kiwix hits cleanly so neither drowns out the other.
                let mut merged = Vec::with_capacity(limit);
                let mut pi = pack_hits.into_iter();
                let mut zi = zim.hits.into_iter();
                while merged.len() < limit {
                    let mut pushed = false;
                    if let Some(p) = pi.next() {
                        merged.push(p);
                        pushed = true;
                    }
                    if merged.len() < limit
                        && let Some(z) = zi.next()
                    {
                        merged.push(z);
                        pushed = true;
                    }
                    if !pushed {
                        break;
                    }
                }
                Ok(SearchResponse {
                    total_results: pack_total.saturating_add(zim.total_results),
                    hits: merged,
                })
            }
        }
    }

    /// Reads an article or guide from either an enabled Agent Guide Pack or `kiwix-serve`.
    pub async fn read_any_article(
        &self,
        book: &str,
        path: &str,
        section: Option<&str>,
        max_chars: Option<usize>,
    ) -> anyhow::Result<ArticleContent> {
        if let BookTarget::Pack(pack_key) = self.resolve_book_target(book)? {
            let enabled = self
                .store
                .lock()
                .unwrap()
                .pack(&pack_key)
                .is_some_and(|p| p.enabled);
            if !enabled {
                bail!("Guide pack `{pack_key}` is currently disabled.");
            }
            let index = self.load_pack_index_async(&pack_key).await?;
            let path = path.to_string();
            let section = section.map(str::to_string);
            return tokio::task::spawn_blocking(move || {
                index.read_guide(&path, section.as_deref(), max_chars)
            })
            .await
            .context("reading guide article panicked")?;
        }
        let client = self.ensure_client().await?;
        client.read_article(book, path, section, max_chars).await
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

    /// Resolves `(library_title, release_date)` for a Guide Pack or local `kiwix-serve` book ID.
    pub(crate) fn describe_book(&self, book_id: &str) -> (String, Option<String>) {
        if let Some(pack_key) = self.resolve_pack_key(book_id)
            && let Some(pack) = self.store.lock().unwrap().pack(&pack_key).cloned()
        {
            let tag = pack.version.or_else(|| {
                pack.released_at
                    .as_deref()
                    .map(release_tag_from_iso)
                    .filter(|d| d != "unknown")
            });
            return (pack.title, tag);
        }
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
        self.prune_library_update(&outcome.key);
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
        let store = Arc::clone(&self.store);
        let source = source.to_path_buf();
        let title_override = title_override.map(str::to_string);
        let outcome = tokio::task::spawn_blocking(move || {
            let mut guard = store.lock().unwrap_or_else(|e| e.into_inner());
            guard.import_local_zim(&source, copy_into_store, title_override.as_deref())
        })
        .await
        .context("import_local_zim task panicked")??;
        self.prune_library_update(&outcome.key);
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
        let store = Arc::clone(&self.store);
        let key_owned = key.to_string();
        let snap_owned = snapshot_id.to_string();
        let reclaimed = tokio::task::spawn_blocking(move || {
            let mut guard = store.lock().unwrap_or_else(|e| e.into_inner());
            guard.delete_snapshot(&key_owned, &snap_owned)
        })
        .await
        .context("delete_snapshot task panicked")??;
        self.prune_library_update(key);
        self.stop_server().await;
        self.bus.emit(AppEvent::Knowledge);
        Ok(reclaimed)
    }

    pub async fn delete_old_versions(&self, key: &str) -> anyhow::Result<u64> {
        let store = Arc::clone(&self.store);
        let key_owned = key.to_string();
        let reclaimed = tokio::task::spawn_blocking(move || {
            let mut guard = store.lock().unwrap_or_else(|e| e.into_inner());
            guard.delete_old_versions(&key_owned)
        })
        .await
        .context("delete_old_versions task panicked")??;
        self.bus.emit(AppEvent::Knowledge);
        Ok(reclaimed)
    }

    pub async fn delete_library(&self, key: &str) -> anyhow::Result<u64> {
        let store = Arc::clone(&self.store);
        let key_owned = key.to_string();
        let reclaimed = tokio::task::spawn_blocking(move || {
            let mut guard = store.lock().unwrap_or_else(|e| e.into_inner());
            guard.delete_library(&key_owned)
        })
        .await
        .context("delete_library task panicked")??;
        self.prune_library_update(key);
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
        let (libraries, settings) = {
            let guard = self.store.lock().unwrap();
            (guard.libraries().to_vec(), guard.settings().clone())
        };
        let now = now_unix_secs();
        let (statuses, any_online_success) =
            KnowledgeStore::check_libraries_updates(&libraries, &settings, client, now).await;
        if any_online_success {
            let mut guard = self.store.lock().unwrap();
            guard.state.last_update_check_secs = now;
            let _ = guard.save();
        }
        *self.updates.lock().unwrap() = statuses.clone();
        self.bus.emit(AppEvent::Knowledge);
        statuses
    }

    pub fn cached_updates(&self) -> Vec<LibraryUpdateStatus> {
        self.updates.lock().unwrap().clone()
    }

    /// Downloads and installs (or updates) a GitHub-backed Agent Guide Pack, invalidates any
    /// cached index, and notifies listeners.
    pub async fn install_remote_pack(
        &self,
        remote: &RemoteGuidePack,
        cancel: &Arc<AtomicBool>,
        on_progress: impl FnMut(DownloadProgress),
    ) -> anyhow::Result<InstalledGuidePack> {
        let http = github_http_client();
        let installed =
            download_and_extract_pack(&http, &self.paths, remote, cancel, on_progress).await?;
        let saved = {
            let mut store = self.store.lock().unwrap();
            store.register_pack(installed)?
        };
        self.invalidate_pack_index(&saved.key);
        self.pack_updates
            .lock()
            .unwrap()
            .retain(|u| match u {
                PackUpdateStatus::UpToDate { key, .. }
                | PackUpdateStatus::UpdateAvailable { key, .. }
                | PackUpdateStatus::AgingOffline { key, .. } => key != &saved.key,
            });
        self.bus.emit(AppEvent::Knowledge);
        Ok(saved)
    }

    /// Imports an existing local directory of Markdown guides as an offline Agent Guide Pack.
    pub fn import_local_pack(
        &self,
        source_dir: &Path,
        title_override: Option<&str>,
    ) -> anyhow::Result<InstalledGuidePack> {
        let saved = {
            let mut store = self.store.lock().unwrap();
            store.import_local_pack(source_dir, title_override)?
        };
        self.invalidate_pack_index(&saved.key);
        self.bus.emit(AppEvent::Knowledge);
        Ok(saved)
    }

    pub fn set_pack_enabled(&self, key: &str, enabled: bool) -> anyhow::Result<()> {
        {
            let mut store = self.store.lock().unwrap();
            store.set_pack_enabled(key, enabled)?;
        }
        self.invalidate_pack_index(key);
        self.bus.emit(AppEvent::Knowledge);
        Ok(())
    }

    pub fn delete_pack(&self, key: &str) -> anyhow::Result<u64> {
        let reclaimed = {
            let mut store = self.store.lock().unwrap();
            store.delete_pack(key)?
        };
        self.invalidate_pack_index(key);
        self.pack_updates
            .lock()
            .unwrap()
            .retain(|u| match u {
                PackUpdateStatus::UpToDate { key: k, .. }
                | PackUpdateStatus::UpdateAvailable { key: k, .. }
                | PackUpdateStatus::AgingOffline { key: k, .. } => k != key,
            });
        self.bus.emit(AppEvent::Knowledge);
        Ok(reclaimed)
    }

    /// Checks installed Agent Guide Packs against GitHub (degrading gracefully offline) and
    /// caches the results.
    pub async fn check_pack_updates(&self) -> Vec<PackUpdateStatus> {
        let (packs, settings) = {
            let store = self.store.lock().unwrap();
            (store.packs().to_vec(), store.settings().clone())
        };
        let http = github_http_client();
        let now = now_unix_secs();
        let mut statuses = Vec::with_capacity(packs.len());
        for pack in &packs {
            statuses.push(check_pack_update(&http, pack, &settings, now).await);
        }
        *self.pack_updates.lock().unwrap() = statuses.clone();
        self.bus.emit(AppEvent::Knowledge);
        statuses
    }

    /// Number of installed libraries and guide packs that are past the user's staleness threshold.
    pub fn stale_update_count(&self) -> usize {
        let zim_stale = self
            .updates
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
            .count();
        let pack_stale = self
            .pack_updates
            .lock()
            .unwrap()
            .iter()
            .filter(|status| {
                matches!(
                    status,
                    PackUpdateStatus::UpdateAvailable {
                        past_threshold: true,
                        ..
                    } | PackUpdateStatus::AgingOffline { .. }
                )
            })
            .count();
        zim_stale + pack_stale
    }

    /// Handles one stateless Streamable HTTP MCP JSON-RPC 2.0 request so *any* harness (OpenCode,
    /// Claude, Codex, Antigravity, Pi, etc.) can use installed Agent Guide Packs and Kiwix ZIMs
    /// through the exact same read-only `knowledge_search` / `knowledge_read` interface.
    pub async fn handle_mcp_jsonrpc(
        &self,
        project_allows_knowledge: bool,
        body: &[u8],
    ) -> (u16, Option<Value>) {
        let msg: Value = match serde_json::from_slice(body) {
            Ok(v) => v,
            Err(e) => {
                return (
                    400,
                    Some(json!({
                        "jsonrpc": "2.0",
                        "id": Value::Null,
                        "error": { "code": -32700, "message": format!("Parse error: {e}") }
                    })),
                );
            }
        };

        if !msg.is_object() || msg.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
            return (
                400,
                Some(json!({
                    "jsonrpc": "2.0",
                    "id": Value::Null,
                    "error": { "code": -32600, "message": "Invalid Request: expected JSON-RPC 2.0 object" }
                })),
            );
        }

        let id = msg.get("id").cloned();
        if let Some(ref req_id) = id
            && !(req_id.is_string() || req_id.is_number())
        {
            return (
                400,
                Some(json!({
                    "jsonrpc": "2.0",
                    "id": Value::Null,
                    "error": { "code": -32600, "message": "Invalid Request: id must be a string or number" }
                })),
            );
        }
        let Some(method) = msg.get("method").and_then(Value::as_str) else {
            return (
                400,
                Some(json!({
                    "jsonrpc": "2.0",
                    "id": id.unwrap_or(Value::Null),
                    "error": { "code": -32600, "message": "Invalid Request: missing method" }
                })),
            );
        };

        // JSON-RPC notifications (no `id`) receive 202 Accepted with no body per Streamable HTTP MCP.
        let Some(req_id) = id else {
            return (202, None);
        };

        let ok = |result: Value| {
            (
                200,
                Some(json!({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "result": result
                })),
            )
        };
        let err = |code: i64, message: String| {
            (
                200,
                Some(json!({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "error": { "code": code, "message": message }
                })),
            )
        };

        match method {
            "initialize" => {
                let protocol_version = msg["params"]["protocolVersion"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .unwrap_or("2025-03-26");
                let lines = self.active_library_prompt_lines();
                let instructions = if project_allows_knowledge && !lines.is_empty() {
                    format!(
                        "Read-only offline knowledge & agent guides:\n{}\n\
                         Consult `knowledge_search` then `knowledge_read` for modern web standards, API docs, or reference facts.",
                        lines.join("\n")
                    )
                } else {
                    String::new()
                };
                let mut res = json!({
                    "protocolVersion": protocol_version,
                    "capabilities": {
                        "tools": { "listChanged": false }
                    },
                    "serverInfo": {
                        "name": "superviser-knowledge",
                        "version": env!("CARGO_PKG_VERSION")
                    }
                });
                if !instructions.is_empty() {
                    res["instructions"] = Value::String(instructions);
                }
                ok(res)
            }
            "ping" => ok(json!({})),
            "tools/list" => {
                if !project_allows_knowledge || !self.has_active_libraries() {
                    return ok(json!({ "tools": [] }));
                }
                let active_summary = self.mcp_active_summary();
                ok(json!({
                    "tools": [
                        {
                            "name": TOOL_KNOWLEDGE_SEARCH,
                            "description": format!(
                                "Search local offline Agent Guide Packs and Kiwix reference libraries (read-only, 100% offline).{active_summary} Returns matching titles, book IDs, paths, and snippets; follow up with knowledge_read."
                            ),
                            "inputSchema": {
                                "type": "object",
                                "properties": {
                                    "query": {
                                        "type": "string",
                                        "description": "Search terms (e.g. 'animate dialog backdrop', 'CSS anchor positioning', or 'WebGPU compute shaders')."
                                    },
                                    "library": {
                                        "type": "string",
                                        "description": "Optional book ID (e.g. 'pack:modern-web-guidance') to restrict the search to one pack or library."
                                    },
                                    "limit": {
                                        "type": "integer",
                                        "description": "Maximum number of hits to return (1–15, default 6)."
                                    }
                                },
                                "required": ["query"]
                            },
                            "annotations": {
                                "readOnlyHint": true,
                                "destructiveHint": false,
                                "idempotentHint": true,
                                "openWorldHint": false
                            }
                        },
                        {
                            "name": TOOL_KNOWLEDGE_READ,
                            "description": "Read a guide or reference article (or a specific heading section) from a local offline Agent Guide Pack or Kiwix library as clean Markdown.",
                            "inputSchema": {
                                "type": "object",
                                "properties": {
                                    "book": {
                                        "type": "string",
                                        "description": "Book ID returned by knowledge_search (e.g. 'pack:modern-web-guidance')."
                                    },
                                    "path": {
                                        "type": "string",
                                        "description": "Guide or article path (or guide slug) returned by knowledge_search."
                                    },
                                    "section": {
                                        "type": "string",
                                        "description": "Optional heading name to jump directly to a specific section."
                                    },
                                    "max_chars": {
                                        "type": "integer",
                                        "description": "Maximum characters to return (default 5000, max 12000)."
                                    }
                                },
                                "required": ["book", "path"]
                            },
                            "annotations": {
                                "readOnlyHint": true,
                                "destructiveHint": false,
                                "idempotentHint": true,
                                "openWorldHint": false
                            }
                        }
                    ]
                }))
            }
            "tools/call" => {
                if !project_allows_knowledge {
                    return ok(json!({
                        "content": [{ "type": "text", "text": "Offline knowledge is disabled for this project." }],
                        "isError": true
                    }));
                }
                let tool_name = msg["params"]["name"].as_str().unwrap_or("");
                let args = &msg["params"]["arguments"];
                match tool_name {
                    TOOL_KNOWLEDGE_SEARCH => {
                        let Some(query) = args.get("query").and_then(Value::as_str).map(str::trim)
                        else {
                            return ok(json!({
                                "content": [{ "type": "text", "text": "Missing required parameter `query`." }],
                                "isError": true
                            }));
                        };
                        if query.is_empty() {
                            return ok(json!({
                                "content": [{ "type": "text", "text": "Parameter `query` must not be empty." }],
                                "isError": true
                            }));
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

                        match self.search_all(query, library, limit).await {
                            Ok(res) => ok(json!({
                                "content": [{ "type": "text", "text": format_search_results(query, &res) }],
                                "isError": false
                            })),
                            Err(e) => ok(json!({
                                "content": [{ "type": "text", "text": format!("Offline knowledge search failed: {e:#}") }],
                                "isError": true
                            })),
                        }
                    }
                    TOOL_KNOWLEDGE_READ => {
                        let Some(book) = args.get("book").and_then(Value::as_str).map(str::trim)
                        else {
                            return ok(json!({
                                "content": [{ "type": "text", "text": "Missing required parameter `book`." }],
                                "isError": true
                            }));
                        };
                        let Some(path) = args.get("path").and_then(Value::as_str).map(str::trim)
                        else {
                            return ok(json!({
                                "content": [{ "type": "text", "text": "Missing required parameter `path`." }],
                                "isError": true
                            }));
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

                        match self
                            .read_any_article(book, path, section, Some(max_chars))
                            .await
                        {
                            Ok(article) => {
                                let (lib_title, release_date) = self.describe_book(&article.book);
                                let citation = KnowledgeCitation {
                                    ref_id: 1,
                                    book: article.book.clone(),
                                    library_title: lib_title,
                                    release_date,
                                    path: article.path.clone(),
                                    article_title: if article.title.trim().is_empty() {
                                        article.path.clone()
                                    } else {
                                        article.title.trim().to_string()
                                    },
                                    section: article.matched_section.clone(),
                                    excerpt: String::new(),
                                    local_file: None,
                                };
                                ok(json!({
                                    "content": [{ "type": "text", "text": format_article_result(&citation, &article) }],
                                    "isError": false
                                }))
                            }
                            Err(e) => ok(json!({
                                "content": [{ "type": "text", "text": format!("Failed to read offline article `{book}/{path}`: {e:#}") }],
                                "isError": true
                            })),
                        }
                    }
                    other => err(-32602, format!("Unknown tool: {other}")),
                }
            }
            other => err(-32601, format!("Method not found: {other}")),
        }
    }

    fn mcp_active_summary(&self) -> String {
        let store = self.store.lock().unwrap();
        let mut names = Vec::new();
        for p in store.active_packs() {
            if p.topic_hint.is_empty() {
                names.push(format!("{} (`{}`)", p.title, p.book_id()));
            } else {
                names.push(format!("{} (`{}`: {})", p.title, p.book_id(), p.topic_hint));
            }
        }
        for lib in store.libraries() {
            if lib.enabled && lib.active_snapshot().is_some_and(|s| s.path.is_file()) {
                names.push(lib.title.clone());
            }
        }
        if names.is_empty() {
            String::new()
        } else {
            format!(" Active sources: {}.", names.join("; "))
        }
    }
}

/// Per-turn Entropy [`ToolProvider`] exposing `knowledge_search` and `knowledge_read`, and
/// recording every read article deterministically for UI provenance cards.
pub struct KnowledgeToolProvider {
    manager: Arc<KnowledgeManager>,
    recorded: Arc<Mutex<Vec<KnowledgeCitation>>>,
    ref_counter: Arc<AtomicU32>,
}

impl KnowledgeToolProvider {
    pub fn new(manager: Arc<KnowledgeManager>) -> Self {
        Self::new_with_counter(manager, Arc::new(AtomicU32::new(1)))
    }

    pub fn new_with_counter(manager: Arc<KnowledgeManager>, ref_counter: Arc<AtomicU32>) -> Self {
        Self {
            manager,
            recorded: Arc::new(Mutex::new(Vec::new())),
            ref_counter,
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
            "\n\n## Offline Knowledge & Agent Guides\n\
             You have read-only access to local offline agent guides and reference libraries via `{TOOL_KNOWLEDGE_SEARCH}` and `{TOOL_KNOWLEDGE_READ}`:\n\
             {}\n\
             Use these tools when you need up-to-date implementation patterns, best practices, or factual/API reference details rather than guessing. \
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
        let ref_id = self.ref_counter.fetch_add(1, Ordering::Relaxed);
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
            local_file: None,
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
                    "description": "Search local offline Agent Guide Packs and Kiwix reference libraries (such as Modern Web Guidance, Wikipedia, MDN, or DevDocs). Returns matching titles, book IDs, paths, and short snippets. Follow up with knowledge_read to inspect a guide or article.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "query": {
                                "type": "string",
                                "description": "Search terms (e.g. 'animate dialog backdrop', 'CSS anchor positioning', or 'WebGPU compute shaders')."
                            },
                            "library": {
                                "type": "string",
                                "description": "Optional book ID (e.g. 'pack:modern-web-guidance') to restrict the search to a single offline pack or library."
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
                    "description": "Read a guide or article (or a specific section) from a local offline Agent Guide Pack or Kiwix library as clean Markdown. Returns a reference tag like [1] you can cite inline in your answer.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "book": {
                                "type": "string",
                                "description": "Book ID returned by knowledge_search (e.g. 'pack:modern-web-guidance')."
                            },
                            "path": {
                                "type": "string",
                                "description": "Guide or article path (or guide slug) returned by knowledge_search."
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
            let cancelled = async move {
                let _ = cancel.wait_for(|&c| c).await;
                if *cancel.borrow() {
                    return;
                }
                std::future::pending::<()>().await;
            };
            tokio::select! {
                res = work => res,
                _ = cancelled => "Cancelled.".into(),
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

                match self.manager.search_all(query, library, limit).await {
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

                match self
                    .manager
                    .read_any_article(book, path, section, Some(max_chars))
                    .await
                {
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
        let mut code_ticks: Option<usize> = None;
        while i < bytes.len() {
            if bytes[i] == b'`' {
                let mut run = 0usize;
                while i + run < bytes.len() && bytes[i + run] == b'`' {
                    run += 1;
                }
                match code_ticks {
                    None => code_ticks = Some(run),
                    Some(open) if open == run => code_ticks = None,
                    Some(_) => {}
                }
                i += run;
                continue;
            }
            if code_ticks.is_none() && bytes[i] == b'[' {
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
            local_file: None,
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
            local_file: None,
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
                local_file: None,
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

    #[tokio::test]
    async fn guide_pack_search_read_and_mcp_work_without_kiwix() {
        let dir = std::env::temp_dir().join(format!(
            "superviser-pack-mcp-test-{}-{}",
            std::process::id(),
            now_unix_secs()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let pack_dir = dir.join("web-guides");
        std::fs::create_dir_all(pack_dir.join("css")).unwrap();
        std::fs::write(
            pack_dir.join("css/popover.md"),
            "---\nname: native-popover\ndescription: Build accessible popovers using the HTML popover attribute.\nweb-feature-ids:\n  - popover\n---\n# Native Popover\n\n## Usage\nAdd `popover` to your element and `popovertarget` to the trigger button.\n",
        )
        .unwrap();

        let paths = Paths::at(dir.join("data"));
        let manager = Arc::new(KnowledgeManager::new(paths, EventBus::new()));
        assert!(!manager.has_active_libraries());

        let pack = manager
            .import_local_pack(&pack_dir, Some("Modern Web Guidance"))
            .unwrap();
        assert!(manager.has_active_libraries());
        assert!(!manager.has_active_zims());
        assert_eq!(pack.guide_count, 1);

        // MCP initialize + tools/list + tools/call
        let (status, init_resp) = manager
            .handle_mcp_jsonrpc(
                true,
                br#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26"}}"#,
            )
            .await;
        assert_eq!(status, 200);
        let init_json = init_resp.unwrap();
        assert_eq!(init_json["result"]["serverInfo"]["name"], "superviser-knowledge");

        let (status, list_resp) = manager
            .handle_mcp_jsonrpc(true, br#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#)
            .await;
        assert_eq!(status, 200);
        assert_eq!(list_resp.unwrap()["result"]["tools"].as_array().unwrap().len(), 2);

        // Disabled project fails closed (returns empty tools list and error on tools/call).
        let (_, denied_list) = manager
            .handle_mcp_jsonrpc(false, br#"{"jsonrpc":"2.0","id":3,"method":"tools/list"}"#)
            .await;
        assert!(denied_list.unwrap()["result"]["tools"].as_array().unwrap().is_empty());

        let (_, search_resp) = manager
            .handle_mcp_jsonrpc(
                true,
                br#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"knowledge_search","arguments":{"query":"accessible popover attribute"}}}"#,
            )
            .await;
        let search_text = search_resp.unwrap()["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(search_text.contains("Native Popover"));
        assert!(search_text.contains(&pack.book_id()));

        let read_req = serde_json::to_vec(&json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": {
                "name": "knowledge_read",
                "arguments": {
                    "book": pack.book_id(),
                    "path": "native-popover",
                    "section": "Usage"
                }
            }
        }))
        .unwrap();
        let (_, read_resp) = manager.handle_mcp_jsonrpc(true, &read_req).await;
        let read_text = read_resp.unwrap()["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(read_text.contains("popovertarget"));

        // Citation open target resolves to the local Markdown file without kiwix-serve.
        let target = manager
            .open_article_target(&pack.book_id(), "css/popover.md", None)
            .await
            .unwrap();
        assert!(matches!(target, KnowledgeOpenTarget::File(p) if p.ends_with("popover.md")));

        // Unknown `pack:` book IDs return a pack-not-found error rather than falling through to kiwix-serve.
        let err = manager
            .read_any_article("pack:does-not-exist", "guide.md", None, None)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("Guide pack `does-not-exist` not found"), "{err}");

        // JSON-RPC validation rejects `id: null` and missing `jsonrpc: "2.0"`.
        let (st_null, _) = manager
            .handle_mcp_jsonrpc(true, br#"{"jsonrpc":"2.0","id":null,"method":"ping"}"#)
            .await;
        assert_eq!(st_null, 400);
        let (st_ver, _) = manager
            .handle_mcp_jsonrpc(true, br#"{"id":1,"method":"ping"}"#)
            .await;
        assert_eq!(st_ver, 400);

        // Deleting a ZIM library prunes any cached update status for that library.
        let zim_src = dir.join("sample_2026-10.zim");
        std::fs::write(&zim_src, b"zim-bytes").unwrap();
        let imported = manager.import_local_zim(&zim_src, true, None).await.unwrap();
        manager
            .updates
            .lock()
            .unwrap()
            .push(LibraryUpdateStatus::AgingOffline {
                key: imported.key.clone(),
                title: "Sample".into(),
                installed_released_at: Some("2026-10-01T00:00:00Z".into()),
                age_days: 200,
            });
        assert_eq!(manager.cached_updates().len(), 1);
        manager.delete_library(&imported.key).await.unwrap();
        assert!(manager.cached_updates().is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
