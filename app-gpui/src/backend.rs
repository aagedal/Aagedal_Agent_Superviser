//! GPUI host around the shared `superviser-backend` runtime and a Tokio executor.

use std::sync::{Arc, Mutex, MutexGuard};

/// Extension trait to acquire a mutex on the UI thread without panicking if a background
/// worker thread ever poisoned it.
pub(crate) trait MutexExt<T> {
    fn lock_or_recover(&self) -> MutexGuard<'_, T>;
}

impl<T> MutexExt<T> for Mutex<T> {
    fn lock_or_recover(&self) -> MutexGuard<'_, T> {
        self.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

use anyhow::Result;
use superviser_backend::App;
use superviser_core::catalog::{CatalogModel, Fit};
use superviser_core::hub::{SearchFormat, SearchHit};
use superviser_core::mlx::MlxRuntimeStatus;
use superviser_core::updates::RuntimeUpdateOutcome;

/// Shared backend held by all GPUI windows and the macOS menu bar tray.
pub struct Backend {
    pub tokio: tokio::runtime::Runtime,
    pub app: Arc<App>,
    supervisor: tokio::task::AbortHandle,
    pr_poller: tokio::task::AbortHandle,
    shutdown_once: tokio::sync::OnceCell<()>,
}

impl Backend {
    pub fn new() -> Result<Arc<Self>> {
        let tokio = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .thread_name("superviser-tokio")
            .build()?;
        let app = Arc::new(App::new()?);

        // Start the real GuardServer on the configured port (falling back to any free loopback
        // port if another instance already binds it).
        let guard_app = app.clone();
        tokio.block_on(async move {
            if let Err(e) = guard_app.start_guard(Vec::new()).await {
                tracing::warn!("guard server could not start: {e:#}");
            }
        });

        // Start the background watchdog (crash detection + idle auto-unload) and PR watcher poller.
        let (supervisor, pr_poller) = {
            let _enter = tokio.enter();
            (
                app.start_supervisor().abort_handle(),
                superviser_backend::PrWatcher::start_poller(app.clone()).abort_handle(),
            )
        };

        // Scan other apps' model caches off the startup path, then honor Server Mode's
        // optional startup auto-load policy once installed + discovered models are known.
        let scan_app = app.clone();
        let startup_handle = tokio.handle().clone();
        std::thread::spawn(move || {
            scan_app.rescan_and_notify();
            if let Some(model_id) = scan_app.startup_model_to_load() {
                tracing::info!("server startup: auto-loading {model_id}");
                startup_handle.spawn(async move {
                    if let Err(e) = scan_app.load_model(&model_id).await {
                        tracing::warn!("server startup auto-load of {model_id} failed: {e:#}");
                    }
                });
            }
        });

        Ok(Arc::new(Self {
            tokio,
            app,
            supervisor,
            pr_poller,
            shutdown_once: tokio::sync::OnceCell::new(),
        }))
    }

    /// Cleanly saves conversations and stops model servers, judge, OpenCode engines, VMs, and guard.
    /// Idempotent and barrier-synchronized so concurrent signal handlers and `on_app_quit` both
    /// await full shutdown completion before exiting.
    pub fn shutdown(&self) {
        self.tokio.handle().block_on(self.shutdown_async());
    }

    /// Async counterpart to [`Backend::shutdown`] for tasks already running on Tokio (such as
    /// the Unix SIGTERM/SIGINT handler), sharing the same `OnceCell` barrier so no caller exits
    /// before shutdown completes.
    pub async fn shutdown_async(&self) {
        self.shutdown_once
            .get_or_init(|| async {
                self.supervisor.abort();
                self.pr_poller.abort();
                self.app.shutdown_async().await;
            })
            .await;
    }

    /// Runs a real Hugging Face search (GGUF, MLX, or both) on the Tokio runtime.
    pub fn search_hf(
        self: &Arc<Self>,
        query: String,
        format: SearchFormat,
    ) -> tokio::sync::oneshot::Receiver<std::result::Result<Vec<SearchHit>, String>> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.tokio.spawn(async move {
            let res = App::hub()
                .search_models(&query, format, 20)
                .await
                .map_err(|e| format!("{e:#}"));
            let _ = tx.send(res);
        });
        rx
    }

    /// Installs `mlx-lm` into the app's managed virtual environment on Tokio.
    pub fn install_mlx_runtime(
        self: &Arc<Self>,
    ) -> tokio::sync::oneshot::Receiver<std::result::Result<MlxRuntimeStatus, String>> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let app = self.app.clone();
        self.tokio.spawn(async move {
            let res = app.install_mlx_runtime().await.map_err(|e| format!("{e:#}"));
            let _ = tx.send(res);
        });
        rx
    }

    /// Checks for and installs newer `llama.cpp` and Apple Silicon MLX runtimes on Tokio.
    pub fn check_runtime_updates(
        self: &Arc<Self>,
        force: bool,
    ) -> tokio::sync::oneshot::Receiver<RuntimeUpdateOutcome> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let app = self.app.clone();
        self.tokio.spawn(async move {
            let outcome = app.check_runtime_updates(force).await;
            let _ = tx.send(outcome);
        });
        rx
    }

    /// Resolves a Hugging Face repo's default 4-bit quant and checks whether it fits on this machine.
    pub fn check_model(
        self: &Arc<Self>,
        repo: String,
    ) -> tokio::sync::oneshot::Receiver<std::result::Result<(CatalogModel, Option<Fit>), String>> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let app = self.app.clone();
        self.tokio.spawn(async move {
            let res = CatalogModel::resolve(&App::hub(), &repo, None, "")
                .await
                .map(|model| {
                    let fit = app.fit(&model);
                    (model, fit)
                })
                .map_err(|e| format!("{e:#}"));
            let _ = tx.send(res);
        });
        rx
    }

    /// Loads `model_id`, optionally unloading `unload_first` to make room.
    pub fn load_model(
        self: &Arc<Self>,
        model_id: String,
        unload_first: Vec<String>,
    ) -> tokio::sync::oneshot::Receiver<std::result::Result<(), String>> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let app = self.app.clone();
        self.tokio.spawn(async move {
            for old in unload_first {
                app.unload_model(Some(&old)).await;
            }
            let res = app.load_model(&model_id).await.map_err(|e| format!("{e:#}"));
            let _ = tx.send(res);
        });
        rx
    }

    /// Fire-and-forget load helper (logs failures; UI observes state via `AppEvent::Status`).
    pub fn spawn_load_model(self: &Arc<Self>, model_id: String, unload_first: Vec<String>) {
        let app = self.app.clone();
        self.tokio.spawn(async move {
            for old in unload_first {
                app.unload_model(Some(&old)).await;
            }
            if let Err(e) = app.load_model(&model_id).await {
                tracing::warn!("loading {model_id}: {e:#}");
            }
        });
    }

    /// Unloads `model_id` (or all models if `None`).
    pub fn unload_model(
        self: &Arc<Self>,
        model_id: Option<String>,
    ) -> tokio::sync::oneshot::Receiver<()> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let app = self.app.clone();
        self.tokio.spawn(async move {
            app.unload_model(model_id.as_deref()).await;
            let _ = tx.send(());
        });
        rx
    }

    /// Fire-and-forget unload helper.
    pub fn spawn_unload_model(self: &Arc<Self>, model_id: Option<String>) {
        let app = self.app.clone();
        self.tokio.spawn(async move {
            app.unload_model(model_id.as_deref()).await;
        });
    }

    /// Stops all loaded models and shuts down the local guarded API server without quitting.
    pub fn stop_server(self: &Arc<Self>) -> tokio::sync::oneshot::Receiver<()> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let app = self.app.clone();
        self.tokio.spawn(async move {
            app.stop_server().await;
            let _ = tx.send(());
        });
        rx
    }

    /// Starts the local guarded API server if stopped.
    pub fn start_server(
        self: &Arc<Self>,
    ) -> tokio::sync::oneshot::Receiver<std::result::Result<(), String>> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let app = self.app.clone();
        self.tokio.spawn(async move {
            let res = app.start_server().await.map_err(|e| format!("{e:#}"));
            let _ = tx.send(res);
        });
        rx
    }

    /// Fire-and-forget stop-server helper (used by the menu bar tray).
    pub fn spawn_stop_server(self: &Arc<Self>) {
        let app = self.app.clone();
        self.tokio.spawn(async move {
            app.stop_server().await;
        });
    }

    /// Fire-and-forget start-server helper (used by the menu bar tray and Chat-mode return).
    pub fn spawn_start_server(self: &Arc<Self>) {
        let app = self.app.clone();
        self.tokio.spawn(async move {
            if let Err(e) = app.start_server().await {
                tracing::warn!("restarting guard server: {e:#}");
            }
        });
    }

    /// Starts downloading `model` on Tokio (entered into runtime context so `tokio::spawn` works).
    pub fn start_download_model(&self, model: CatalogModel) -> std::result::Result<String, String> {
        let _guard = self.tokio.enter();
        self.app
            .start_download_model(model)
            .map_err(|e| format!("{e:#}"))
    }

    /// Queries Hugging Face for optional `mmproj` vision projectors and standalone `--ple` Engram
    /// tables published in an installed GGUF model's repository.
    pub fn fetch_companion_addons(
        self: &Arc<Self>,
        model_id: String,
    ) -> tokio::sync::oneshot::Receiver<std::result::Result<superviser_backend::CompanionAddons, String>> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let app = self.app.clone();
        self.tokio.spawn(async move {
            let res = app
                .fetch_companion_addons(&model_id)
                .await
                .map_err(|e| format!("{e:#}"));
            let _ = tx.send(res);
        });
        rx
    }

    /// Starts downloading an optional companion add-on (`mmproj` or `--ple` Engram table) into an
    /// app-managed model directory.
    pub fn start_download_companion(
        &self,
        model_id: &str,
        display_name: String,
        file: superviser_core::hub::RemoteFile,
    ) -> std::result::Result<String, String> {
        let _guard = self.tokio.enter();
        self.app
            .start_download_companion(model_id, display_name, file)
            .map_err(|e| format!("{e:#}"))
    }

    pub fn remove_companion_mmproj(&self, model_id: &str) -> std::result::Result<bool, String> {
        self.app
            .remove_companion_mmproj(model_id)
            .map_err(|e| format!("{e:#}"))
    }

    pub fn remove_companion_engram(&self, model_id: &str) -> std::result::Result<bool, String> {
        self.app
            .remove_companion_engram(model_id)
            .map_err(|e| format!("{e:#}"))
    }

    /// Starts downloading the judge model on Tokio.
    pub fn start_download_judge(&self) -> std::result::Result<(), String> {
        let _guard = self.tokio.enter();
        self.app.start_download_judge().map_err(|e| format!("{e:#}"))
    }

    /// Starts downloading a resolved Kiwix ZIM library on Tokio.
    pub fn start_download_knowledge(
        &self,
        remote: superviser_core::knowledge::RemoteLibrary,
        delete_existing_first: bool,
    ) -> std::result::Result<String, String> {
        let _guard = self.tokio.enter();
        self.app
            .start_download_knowledge(remote, delete_existing_first)
            .map_err(|e| format!("{e:#}"))
    }

    /// Resolves a curated Kiwix `(name, flavour)` slug and downloads its latest release on Tokio.
    pub fn start_download_curated_knowledge(
        &self,
        slug_name: String,
        flavour: String,
        display_title: String,
        approx_bytes: u64,
    ) -> std::result::Result<String, String> {
        let _guard = self.tokio.enter();
        self.app
            .start_download_curated_knowledge(slug_name, flavour, display_title, approx_bytes)
            .map_err(|e| format!("{e:#}"))
    }

    /// Downloads and installs (or updates) a resolved GitHub Agent Guide Pack on Tokio.
    pub fn start_download_guide_pack(
        &self,
        remote: superviser_core::knowledge::RemoteGuidePack,
    ) -> std::result::Result<String, String> {
        let _guard = self.tokio.enter();
        self.app
            .start_download_guide_pack(remote)
            .map_err(|e| format!("{e:#}"))
    }

    /// Resolves a curated Agent Guide Pack by `key` via GitHub and downloads its latest release.
    pub fn start_download_curated_guide_pack(
        &self,
        pack_key: String,
    ) -> std::result::Result<String, String> {
        let _guard = self.tokio.enter();
        self.app
            .start_download_curated_guide_pack(pack_key)
            .map_err(|e| format!("{e:#}"))
    }

    /// Searches the live Kiwix OPDS catalog on Tokio.
    pub fn search_kiwix_catalog(
        self: &Arc<Self>,
        query: String,
    ) -> tokio::sync::oneshot::Receiver<
        std::result::Result<Vec<superviser_core::knowledge::RemoteLibrary>, String>,
    > {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.tokio.spawn(async move {
            let client = superviser_core::knowledge::KiwixCatalogClient::new();
            let res = client
                .search(Some(&query), Some("eng"), None, 15)
                .await
                .map_err(|e| format!("{e:#}"));
            let _ = tx.send(res);
        });
        rx
    }

    /// Checks installed offline knowledge libraries and Agent Guide Packs for newer releases.
    pub fn check_knowledge_updates(
        self: &Arc<Self>,
    ) -> tokio::sync::oneshot::Receiver<(
        Vec<superviser_core::knowledge::LibraryUpdateStatus>,
        Vec<superviser_core::knowledge::PackUpdateStatus>,
    )> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let app = self.app.clone();
        self.tokio.spawn(async move {
            let client = superviser_core::knowledge::KiwixCatalogClient::new();
            let (zim_statuses, pack_statuses) = tokio::join!(
                app.knowledge.check_updates(&client),
                app.knowledge.check_pack_updates()
            );
            let _ = tx.send((zim_statuses, pack_statuses));
        });
        rx
    }

    /// Opens a port-independent offline citation: a local Markdown guide file for Agent Guide
    /// Packs, or a `kiwix-serve` browser URL for Kiwix ZIM libraries.
    pub fn open_knowledge_article(
        self: &Arc<Self>,
        book: String,
        path: String,
        section: Option<String>,
    ) -> tokio::sync::oneshot::Receiver<std::result::Result<(), String>> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let app = self.app.clone();
        self.tokio.spawn(async move {
            let res = match app
                .knowledge
                .open_article_target(&book, &path, section.as_deref())
                .await
            {
                Ok(superviser_backend::KnowledgeOpenTarget::Url(url)) => {
                    superviser_backend::files::open_local_url(&url)
                        .map_err(|e| format!("could not open browser for {url}: {e}"))
                }
                Ok(superviser_backend::KnowledgeOpenTarget::File(file)) => {
                    superviser_backend::files::open_local_markdown_file(&file)
                        .map_err(|e| format!("could not open guide {}: {e}", file.display()))
                }
                Err(e) => Err(format!("{e:#}")),
            };
            let _ = tx.send(res);
        });
        rx
    }
}
