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
    automation_scheduler: tokio::task::AbortHandle,
    limit_resume_scheduler: tokio::task::AbortHandle,
    thread_family_watcher: tokio::task::AbortHandle,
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

        // Start the background watchdog (crash detection + idle auto-unload), PR watcher poller,
        // and scheduled automations loop.
        let (
            supervisor,
            pr_poller,
            automation_scheduler,
            limit_resume_scheduler,
            thread_family_watcher,
        ) = {
            let _enter = tokio.enter();
            (
                app.start_supervisor().abort_handle(),
                superviser_backend::PrWatcher::start_poller(app.clone()).abort_handle(),
                superviser_backend::AutomationManager::start_scheduler(app.clone()).abort_handle(),
                // Resumes subscription threads paused by a 5-hour or weekly limit once it resets.
                superviser_backend::usage_limit::start_scheduler(app.clone()).abort_handle(),
                // Tells a parent thread when a thread it started finishes or fails.
                superviser_backend::thread_family::start_watcher(app.clone()).abort_handle(),
            )
        };
        // Settings → Machines (off by default): discovery, pairing and paired machines' models.
        {
            let peers_app = app.clone();
            tokio.spawn(async move { peers_app.start_peers_if_enabled().await });
        }
        // Opt-in "Delete old tool-call output": checks after startup, then runs about daily.
        {
            let _enter = tokio.enter();
            app.start_tool_output_retention();
        }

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
            automation_scheduler,
            limit_resume_scheduler,
            thread_family_watcher,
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
                self.automation_scheduler.abort();
                self.limit_resume_scheduler.abort();
                self.thread_family_watcher.abort();
                self.app.speech.stop_audio();
                self.app.speech.stop_voice_assistant();
                self.app.omni.stop();
                crate::chat::terminate_all_active_terminal_trees();
                let _ = tokio::time::timeout(
                    std::time::Duration::from_secs(5),
                    self.app.speech.stop_meeting(),
                )
                .await;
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

    /// Resumes a paused download on Tokio (entered into runtime context so `tokio::spawn` works;
    /// calling `app.resume_download` straight from a UI handler panics with no reactor running).
    pub fn resume_download(&self, id: &str) -> anyhow::Result<()> {
        let _guard = self.tokio.enter();
        self.app.resume_download(id)
    }

    /// Sets up a MoEShift model by reusing the already-downloaded GGUF shards of `source_id`.
    pub fn enable_moeshift_from_local(
        &self,
        target: CatalogModel,
        source_id: &str,
    ) -> std::result::Result<superviser_core::installed::InstalledModel, String> {
        let _guard = self.tokio.enter();
        self.app
            .enable_moeshift_from_local(target, source_id)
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

    /// Starts downloading a local speech model (Whisper, Parakeet V3, or Silero VAD) on Tokio.
    pub fn download_speech_model(
        self: &Arc<Self>,
        model_id: String,
    ) -> std::result::Result<String, String> {
        let _enter = self.tokio.enter();
        self.app
            .speech
            .start_download(&self.app, &model_id)
            .map_err(|e| format!("{e:#}"))
    }

    /// Deletes a managed local speech model from disk on Tokio.
    pub fn delete_speech_model(
        self: &Arc<Self>,
        model_id: String,
    ) -> tokio::sync::oneshot::Receiver<std::result::Result<(), String>> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let app = self.app.clone();
        self.tokio.spawn(async move {
            let res = app
                .speech
                .delete_model(&model_id)
                .await
                .map_err(|e| format!("{e:#}"));
            let _ = tx.send(res);
        });
        rx
    }

    /// Transcribes a local audio file on Tokio and optionally saves a Markdown transcript in `save_root/meetings/`.
    pub fn transcribe_audio_file(
        self: &Arc<Self>,
        audio_path: std::path::PathBuf,
        language: Option<String>,
        save_root: Option<std::path::PathBuf>,
        vocab_scope: Option<superviser_backend::VocabularyScope>,
    ) -> tokio::sync::oneshot::Receiver<
        std::result::Result<(superviser_speech::FileTranscription, Option<std::path::PathBuf>), String>,
    > {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let app = self.app.clone();
        self.tokio.spawn(async move {
            let res = app
                .speech
                .transcribe_audio_file_for_scope(
                    &audio_path,
                    language.as_deref(),
                    save_root.as_deref(),
                    vocab_scope,
                )
                .await
                .map_err(|e| format!("{e:#}"));
            let _ = tx.send(res);
        });
        rx
    }

    /// Starts a user-initiated live dual-channel meeting recording on Tokio.
    pub fn start_meeting(
        self: &Arc<Self>,
        project_id: String,
        project_root: std::path::PathBuf,
        title: Option<String>,
        source: Option<superviser_speech::CaptureSource>,
        language: Option<String>,
        vocab_scope: Option<superviser_backend::VocabularyScope>,
    ) -> tokio::sync::oneshot::Receiver<
        std::result::Result<superviser_backend::ActiveMeetingSnapshot, String>,
    > {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let app = self.app.clone();
        self.tokio.spawn(async move {
            let res = app
                .speech
                .start_meeting_for_scope(
                    &project_id,
                    &project_root,
                    title.as_deref(),
                    source,
                    language.as_deref(),
                    vocab_scope,
                )
                .await
                .map_err(|e| format!("{e:#}"));
            let _ = tx.send(res);
        });
        rx
    }

    /// Stops the active live meeting recording and flushes remaining speech on Tokio.
    pub fn stop_meeting(
        self: &Arc<Self>,
    ) -> tokio::sync::oneshot::Receiver<
        std::result::Result<Option<superviser_backend::ActiveMeetingSnapshot>, String>,
    > {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let app = self.app.clone();
        self.tokio.spawn(async move {
            let res = app
                .speech
                .stop_meeting()
                .await
                .map_err(|e| format!("{e:#}"));
            let _ = tx.send(res);
        });
        rx
    }

    /// Starts quick microphone dictation for the chat composer off the UI thread.
    pub fn start_dictation(
        self: &Arc<Self>,
    ) -> tokio::sync::oneshot::Receiver<std::result::Result<(), String>> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let app = self.app.clone();
        let handle = self.tokio.handle().clone();
        self.tokio.spawn_blocking(move || {
            let _enter = handle.enter();
            let res = app.speech.start_dictation().map_err(|e| format!("{e:#}"));
            let _ = tx.send(res);
        });
        rx
    }

    /// Starts continuous hands-free Voice Live listening off the UI thread.
    pub fn start_voice_assistant(
        self: &Arc<Self>,
        vocab_scope: Option<superviser_backend::VocabularyScope>,
    ) -> tokio::sync::oneshot::Receiver<std::result::Result<String, String>> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let app = self.app.clone();
        self.tokio.spawn(async move {
            let res = app
                .speech
                .start_voice_assistant(vocab_scope)
                .await
                .map_err(|e| format!("{e:#}"));
            let _ = tx.send(res);
        });
        rx
    }

    /// Starts a Phase 2 native MiniCPM-o full-duplex session (TTS disabled) off the UI thread.
    pub fn start_omni_duplex(
        self: &Arc<Self>,
    ) -> tokio::sync::oneshot::Receiver<std::result::Result<String, String>> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let app = self.app.clone();
        self.tokio.spawn(async move {
            let mic = app.speech.settings().mic_device;
            let res = app
                .omni
                .start(mic, None)
                .await
                .map_err(|e| format!("{e:#}"));
            let _ = tx.send(res);
        });
        rx
    }

    /// Clones and builds `OpenBMB/llama.cpp-omni` (`llama-omni-server`) into managed runtimes.
    pub fn install_omni_runtime(
        self: &Arc<Self>,
    ) -> tokio::sync::oneshot::Receiver<
        std::result::Result<superviser_core::omni::OmniRuntimeInfo, String>,
    > {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let app = self.app.clone();
        self.tokio.spawn(async move {
            let res = app
                .omni
                .install_runtime()
                .await
                .map_err(|e| format!("{e:#}"));
            let _ = tx.send(res);
        });
        rx
    }

    /// Classifies an overheard Voice Live utterance locally (Skydive-style addressee gating).
    pub fn classify_voice_utterance(
        self: &Arc<Self>,
        raw_text: String,
        ctx: superviser_backend::VoiceGateContext,
        preferred_model_id: Option<String>,
    ) -> tokio::sync::oneshot::Receiver<superviser_backend::VoiceGateDecision> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let app = self.app.clone();
        self.tokio.spawn(async move {
            let decision = superviser_backend::classify_voice_utterance(
                &app,
                &raw_text,
                &ctx,
                preferred_model_id.as_deref(),
            )
            .await;
            let _ = tx.send(decision);
        });
        rx
    }

    /// Re-transcribes a meeting's paired audio file with the currently active local speech model
    /// and language, optionally saving pending `(title, notes)` metadata edits first so they are
    /// never raced or clobbered.
    pub fn retranscribe_meeting(
        self: &Arc<Self>,
        project_root: std::path::PathBuf,
        transcript_path: std::path::PathBuf,
        audio_path: std::path::PathBuf,
        language: Option<String>,
        pending_metadata: Option<(String, String)>,
        vocab_scope: Option<superviser_backend::VocabularyScope>,
    ) -> tokio::sync::oneshot::Receiver<std::result::Result<superviser_speech::FileTranscription, String>>
    {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let app = self.app.clone();
        self.tokio.spawn(async move {
            if let Some((title_draft, notes_draft)) = pending_metadata {
                let app_save = app.clone();
                let root_save = project_root.clone();
                let tp_save = transcript_path.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    app_save.speech.update_meeting_metadata(
                        &root_save,
                        &tp_save,
                        &title_draft,
                        &notes_draft,
                    )
                })
                .await;
            }
            let res = app
                .speech
                .retranscribe_meeting_for_scope(
                    &project_root,
                    &transcript_path,
                    &audio_path,
                    language.as_deref(),
                    vocab_scope,
                )
                .await
                .map_err(|e| format!("{e:#}"));
            let _ = tx.send(res);
        });
        rx
    }

    /// Loads (off the UI thread) and starts/seeks inline audio playback for `path`.
    pub fn play_audio(
        self: &Arc<Self>,
        path: std::path::PathBuf,
        start_secs: Option<f32>,
    ) -> tokio::sync::oneshot::Receiver<std::result::Result<superviser_speech::PlaybackState, String>>
    {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let app = self.app.clone();
        self.tokio.spawn(async move {
            let res = tokio::task::spawn_blocking(move || {
                app.speech
                    .play_audio(&path, start_secs)
                    .map_err(|e| format!("{e:#}"))
            })
            .await
            .unwrap_or_else(|e| Err(format!("playback task panicked: {e}")));
            let _ = tx.send(res);
        });
        rx
    }

    /// Toggles play/pause for `path` (decodes off the UI thread if not yet loaded).
    pub fn toggle_audio_playback(
        self: &Arc<Self>,
        path: std::path::PathBuf,
    ) -> tokio::sync::oneshot::Receiver<std::result::Result<superviser_speech::PlaybackState, String>>
    {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let app = self.app.clone();
        self.tokio.spawn(async move {
            let res = tokio::task::spawn_blocking(move || {
                app.speech
                    .toggle_audio_playback(&path)
                    .map_err(|e| format!("{e:#}"))
            })
            .await
            .unwrap_or_else(|e| Err(format!("playback task panicked: {e}")));
            let _ = tx.send(res);
        });
        rx
    }

    /// Stops composer dictation, saves the recorded audio as a resumable WAV draft, and transcribes it.
    pub fn stop_dictation_preserving_draft(
        self: &Arc<Self>,
        vocab_scope: Option<superviser_backend::VocabularyScope>,
    ) -> tokio::sync::oneshot::Receiver<superviser_backend::DictationDraftOutcome> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let app = self.app.clone();
        self.tokio.spawn(async move {
            let outcome = app
                .speech
                .stop_dictation_preserving_draft(vocab_scope)
                .await;
            let _ = tx.send(outcome);
        });
        rx
    }

    /// Triggers an automation immediately on the Tokio runtime.
    pub fn run_automation_now(
        self: &Arc<Self>,
        id: String,
    ) -> tokio::sync::oneshot::Receiver<
        std::result::Result<superviser_backend::AutomationRunRecord, String>,
    > {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let app = self.app.clone();
        self.tokio.spawn(async move {
            let res = superviser_backend::AutomationManager::run_now(&app, &id)
                .await
                .map_err(|e| format!("{e:#}"));
            let _ = tx.send(res);
        });
        rx
    }
}
