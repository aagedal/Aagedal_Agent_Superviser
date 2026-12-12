//! Backend runtime for local speech-to-text (Whisper + Parakeet V3 + Silero VAD),
//! live dual-channel meeting recording (Mic + System Audio), project `meetings/` files,
//! and the host-side Entropy [`ToolProvider`] (`transcribe_audio`, `read_meeting_transcript`).

use std::collections::HashSet;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, bail};
use entropy::{ApprovalPolicy, OutputCallback, ToolProvider};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use superviser_core::awake::Awake;
use superviser_core::paths::{Paths, write_private};
use superviser_core::project::{Project, ensure_git_exclude_meetings};
use superviser_core::secrets;
use superviser_speech::{
    AudioPlayer, CaptureMeters, CaptureSource, CapturedChunk, DiscoveredSpeechModel,
    FileTranscription, LiveCapture, LoadedSpeechModel, PlaybackState, ResolvedSpeechModel,
    SILERO_VAD_ID, SPEECH_MODELS, SpeakerChannel, SpeechModelLoadTarget, SpeechModelSource,
    TranscriptSegment, TranscriptionConfig, delete_model as delete_speech_files,
    discover_external_speech_models, download_model as download_speech_files, find_model,
    format_timestamp, is_supported_audio_file, language_label, models_for_language,
    write_wav_16k_mono,
};
use tokio::sync::mpsc;

use crate::events::{AppEvent, DownloadEvent, EventBus};
use crate::state::App;

pub const TOOL_TRANSCRIBE_AUDIO: &str = "transcribe_audio";
pub const TOOL_READ_MEETING_TRANSCRIPT: &str = "read_meeting_transcript";

const MAX_TOOL_TRANSCRIPT_CHARS: usize = 24_000;

fn default_true() -> bool {
    true
}

fn default_auto() -> String {
    "auto".to_string()
}

/// Persisted speech transcription and meeting capture preferences (`<data>/speech/state.json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpeechSettings {
    /// Preferred installed model ID (`None` = auto-pick best installed model for `language`).
    #[serde(default)]
    pub active_model_id: Option<String>,
    /// Target language ISO-639-1 code (e.g. `"en"`, `"no"`, `"de"`) or `"auto"`.
    #[serde(default = "default_auto")]
    pub language: String,
    /// Enable Silero VAD silence filtering and speech chunking.
    #[serde(default = "default_true")]
    pub use_vad: bool,
    /// Default live meeting audio capture source.
    #[serde(default)]
    pub capture_source: CaptureSource,
    /// Optional preferred microphone name (`None` = OS default input device).
    #[serde(default)]
    pub mic_device: Option<String>,
    /// When `true`, also save a 16 kHz mono `.wav` recording alongside the `.md` transcript.
    #[serde(default = "default_true")]
    pub keep_raw_audio: bool,
}

impl Default for SpeechSettings {
    fn default() -> Self {
        Self {
            active_model_id: None,
            language: default_auto(),
            use_vad: true,
            capture_source: CaptureSource::MicOnly,
            mic_device: None,
            keep_raw_audio: true,
        }
    }
}

/// Snapshot of an ongoing or just-finished live meeting recording for the UI.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActiveMeetingSnapshot {
    pub id: String,
    pub project_id: String,
    pub project_root: PathBuf,
    pub title: String,
    pub started_at_unix: u64,
    pub elapsed_secs: u64,
    pub language: String,
    pub model_name: String,
    pub source: CaptureSource,
    pub transcript_path: PathBuf,
    pub audio_path: Option<PathBuf>,
    pub segments: Vec<TranscriptSegment>,
    pub notes: String,
    pub warning: Option<String>,
    pub mic_level: f32,
    pub system_level: f32,
    pub recording: bool,
    pub finalizing: bool,
}

/// Summary of a saved meeting transcript file inside `<project>/meetings/`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MeetingFileSummary {
    pub filename: String,
    pub title: String,
    pub path: PathBuf,
    /// Optional paired recording/source audio file (e.g. sibling `meetings/<slug>.wav` or
    /// external source file referenced in the transcript header).
    pub audio_path: Option<PathBuf>,
    pub model_name: Option<String>,
    pub language: Option<String>,
    pub duration_label: Option<String>,
    pub modified_unix: u64,
    pub size_bytes: u64,
    pub preview: String,
}

/// One parsed line from a saved meeting transcript (`meetings/*.md`).
#[derive(Debug, Clone, PartialEq)]
pub struct ParsedTranscriptLine {
    pub timestamp_label: Option<String>,
    pub start_secs: Option<f32>,
    pub speaker: Option<String>,
    pub text: String,
}

/// Full parsed meeting detail for the in-line Desk transcript viewer + audio player.
#[derive(Debug, Clone, PartialEq)]
pub struct MeetingDetail {
    pub filename: String,
    pub title: String,
    pub path: PathBuf,
    pub audio_path: Option<PathBuf>,
    pub model_name: Option<String>,
    pub language: Option<String>,
    pub capture_source: Option<String>,
    pub duration_label: Option<String>,
    pub notes: String,
    pub lines: Vec<ParsedTranscriptLine>,
}

/// Summary of an audio file discovered in a project folder (ready to transcribe).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectAudioFile {
    pub rel_path: String,
    pub path: PathBuf,
    pub size_bytes: u64,
}

struct LiveMeetingRuntime {
    id: String,
    project_id: String,
    project_root: PathBuf,
    title: String,
    started_at_unix: u64,
    language: String,
    model_name: String,
    source: CaptureSource,
    transcript_path: PathBuf,
    audio_path: Option<PathBuf>,
    warning: Option<String>,
    capture: Option<LiveCapture>,
    meters: Arc<CaptureMeters>,
    shared: Arc<Mutex<LiveMeetingShared>>,
    worker: Option<tokio::task::JoinHandle<()>>,
    _awake: Option<Awake>,
    finalizing: bool,
}

struct LiveMeetingShared {
    segments: Vec<TranscriptSegment>,
    notes: String,
    raw_samples: Vec<f32>,
    keep_raw_audio: bool,
}

struct DictationRuntime {
    capture: Option<LiveCapture>,
    meters: Arc<CaptureMeters>,
    samples: Arc<Mutex<Vec<f32>>>,
    collector: Option<tokio::task::JoinHandle<()>>,
}

/// Manages local speech models (Whisper + Parakeet V3 + bundled Silero VAD), external Handy
/// discovery, file transcription, quick composer voice dictation, and live meeting recording.
pub struct SpeechManager {
    paths: Paths,
    bus: EventBus,
    settings: Mutex<SpeechSettings>,
    /// Cached set of curated model IDs downloaded directly by Agent Superviser.
    managed_installed: Mutex<HashSet<String>>,
    /// Cached models discovered in place from external apps like Handy (never copied/deleted).
    external_models: Mutex<Vec<DiscoveredSpeechModel>>,
    loaded_model: Arc<tokio::sync::Mutex<Option<LoadedSpeechModel>>>,
    live_meeting: Mutex<Option<LiveMeetingRuntime>>,
    dictation: Mutex<Option<DictationRuntime>>,
    last_completed: Mutex<Option<ActiveMeetingSnapshot>>,
    transcribing_file: Mutex<Option<String>>,
    player: Arc<AudioPlayer>,
}

impl SpeechManager {
    pub fn new(paths: Paths, bus: EventBus) -> Self {
        let settings = std::fs::read_to_string(paths.speech_state())
            .ok()
            .and_then(|s| serde_json::from_str::<SpeechSettings>(&s).ok())
            .unwrap_or_default();
        let models_dir = paths.speech_models();
        let managed = scan_managed_ids(&models_dir);
        let external = discover_external_speech_models();
        Self {
            paths,
            bus,
            settings: Mutex::new(settings),
            managed_installed: Mutex::new(managed),
            external_models: Mutex::new(external),
            loaded_model: Arc::new(tokio::sync::Mutex::new(None)),
            live_meeting: Mutex::new(None),
            dictation: Mutex::new(None),
            last_completed: Mutex::new(None),
            transcribing_file: Mutex::new(None),
            player: Arc::new(AudioPlayer::new()),
        }
    }

    /// Lock-free snapshot of the inline audio player state (safe to read from UI `render()`).
    pub fn playback_state(&self) -> Option<PlaybackState> {
        self.player.state()
    }

    pub fn is_playing_audio(&self) -> bool {
        self.player.is_playing()
    }

    pub fn play_audio(
        &self,
        path: &Path,
        start_secs: Option<f32>,
    ) -> anyhow::Result<PlaybackState> {
        let st = self.player.play_file(path, start_secs)?;
        self.bus.emit(AppEvent::Speech);
        Ok(st)
    }

    pub fn toggle_audio_playback(&self, path: &Path) -> anyhow::Result<PlaybackState> {
        let st = self.player.toggle_play_pause(path)?;
        self.bus.emit(AppEvent::Speech);
        Ok(st)
    }

    pub fn pause_audio(&self) {
        self.player.pause();
        self.bus.emit(AppEvent::Speech);
    }

    pub fn stop_audio(&self) {
        self.player.stop();
        self.bus.emit(AppEvent::Speech);
    }

    pub fn seek_audio(&self, secs: f32) -> Option<PlaybackState> {
        let st = self.player.seek_secs(secs);
        self.bus.emit(AppEvent::Speech);
        st
    }

    pub fn seek_audio_relative(&self, delta_secs: f32) -> Option<PlaybackState> {
        let st = self.player.seek_relative(delta_secs);
        self.bus.emit(AppEvent::Speech);
        st
    }

    /// Rescans Agent Superviser's managed speech directory and external apps (like Handy) on disk
    /// and updates the in-memory caches so UI rendering never touches the filesystem.
    pub fn rescan_models(&self) {
        let managed = scan_managed_ids(&self.models_dir());
        let external = discover_external_speech_models();
        *self.managed_installed.lock().unwrap() = managed;
        *self.external_models.lock().unwrap() = external;
        self.bus.emit(AppEvent::Speech);
    }

    /// Returns cached models discovered in place from external apps (such as Handy).
    pub fn discovered_external_models(&self) -> Vec<DiscoveredSpeechModel> {
        self.external_models.lock().unwrap().clone()
    }

    pub fn models_dir(&self) -> PathBuf {
        self.paths.speech_models()
    }

    pub fn settings(&self) -> SpeechSettings {
        self.settings.lock().unwrap().clone()
    }

    pub fn update_settings(&self, mutate: impl FnOnce(&mut SpeechSettings)) -> anyhow::Result<SpeechSettings> {
        let updated = {
            let mut s = self.settings.lock().unwrap();
            mutate(&mut s);
            s.clone()
        };
        write_private(
            &self.paths.speech_state(),
            serde_json::to_string_pretty(&updated)?.as_bytes(),
        )?;
        self.bus.emit(AppEvent::Speech);
        Ok(updated)
    }

    /// Pure in-memory lookup (safe to call inside UI `render()` with zero disk I/O).
    pub fn model_location(&self, model_id: &str) -> Option<ResolvedSpeechModel> {
        if self.managed_installed.lock().unwrap().contains(model_id)
            && let Some(spec) = find_model(model_id)
        {
            let load_path = match spec.backend {
                superviser_speech::SpeechBackend::Whisper
                | superviser_speech::SpeechBackend::SileroVad => {
                    spec.primary_file(&self.models_dir())
                }
                _ => spec.dir(&self.models_dir()),
            };
            return Some(ResolvedSpeechModel {
                load_path,
                source: SpeechModelSource::Managed,
                size_bytes: spec.approx_bytes,
            });
        }
        let external = self.external_models.lock().unwrap();
        external
            .iter()
            .find(|d| d.id == model_id || d.curated_id.as_deref() == Some(model_id))
            .map(|d| ResolvedSpeechModel {
                load_path: d.load_path.clone(),
                source: SpeechModelSource::External { app: d.app.clone() },
                size_bytes: d.size_bytes,
            })
    }

    pub fn has_installed_model(&self) -> bool {
        !self.managed_installed.lock().unwrap().is_empty()
            || !self.external_models.lock().unwrap().is_empty()
    }

    /// Resolves the concrete on-disk target (curated OR dynamically discovered Handy model)
    /// to use for `language_override` (or settings language). Pure in-memory lookup.
    pub fn resolve_active_target(
        &self,
        language_override: Option<&str>,
    ) -> Option<SpeechModelLoadTarget> {
        let settings = self.settings();
        let lang = language_override
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&settings.language);
        let managed = self.managed_installed.lock().unwrap().clone();
        let external = self.external_models.lock().unwrap().clone();

        // Helper to build a load target for a specific model ID.
        let target_for_id = |id: &str| -> Option<SpeechModelLoadTarget> {
            if managed.contains(id)
                && let Some(spec) = find_model(id)
            {
                let load_path = match spec.backend {
                    superviser_speech::SpeechBackend::Whisper
                    | superviser_speech::SpeechBackend::SileroVad => {
                        spec.primary_file(&self.models_dir())
                    }
                    _ => spec.dir(&self.models_dir()),
                };
                return Some(SpeechModelLoadTarget {
                    id: spec.id.to_string(),
                    name: spec.name.to_string(),
                    backend: spec.backend,
                    load_path,
                    is_fp32: false,
                    supports_language_hint: spec.supports_language_hint,
                });
            }
            external
                .iter()
                .find(|d| d.id == id || d.curated_id.as_deref() == Some(id))
                .map(SpeechModelLoadTarget::from_discovered)
        };

        // 1. Honor the user's explicit selection whenever it's still present on disk.
        if let Some(id) = settings.active_model_id.as_deref()
            && let Some(target) = target_for_id(id)
        {
            return Some(target);
        }

        // 2. Otherwise pick the highest-ranked curated model (managed or Handy) matching `lang`.
        for spec in models_for_language(lang) {
            if let Some(target) = target_for_id(spec.id) {
                return Some(target);
            }
        }

        // 3. Otherwise pick any discovered Handy model supporting `lang`, then any installed model.
        if let Some(d) = external.iter().find(|d| d.supports_language(lang)) {
            return Some(SpeechModelLoadTarget::from_discovered(d));
        }
        if let Some(id) = managed.iter().next()
            && let Some(target) = target_for_id(id)
        {
            return Some(target);
        }
        external.first().map(SpeechModelLoadTarget::from_discovered)
    }

    pub fn transcribing_label(&self) -> Option<String> {
        self.transcribing_file.lock().unwrap().clone()
    }

    /// Starts downloading a curated speech model (Silero VAD v4 is already bundled in-app).
    pub fn start_download(&self, app: &Arc<App>, model_id: &str) -> anyhow::Result<String> {
        let spec = find_model(model_id)
            .ok_or_else(|| anyhow::anyhow!("Unknown speech model '{model_id}'"))?;
        let dl_id = format!("speech:{model_id}");
        {
            let mut active = app.downloads.lock().unwrap();
            if active.contains_key(&dl_id) {
                return Ok(dl_id);
            }
            active.insert(dl_id.clone(), Arc::new(AtomicBool::new(false)));
        }
        let cancel = app
            .downloads
            .lock()
            .unwrap()
            .get(&dl_id)
            .cloned()
            .unwrap();

        let models_dir = self.models_dir();
        let bus = self.bus.clone();
        let app_clone = Arc::clone(app);
        let dl_id_task = dl_id.clone();

        tokio::spawn(async move {
            let hf_token = secrets::hf_token();
            let dl_name = spec.name.to_string();
            let emit_progress = |done: u64, total: u64, finished: bool, error: Option<String>| {
                let ev = DownloadEvent {
                    id: dl_id_task.clone(),
                    name: dl_name.clone(),
                    needs: Some(spec.approx_ram_bytes),
                    done,
                    total: total.max(done).max(1),
                    finished,
                    error,
                };
                app_clone.record_external_download(ev.clone());
                bus.emit(AppEvent::Download(ev));
            };

            emit_progress(0, spec.approx_bytes, false, None);

            let res = download_speech_files(
                spec,
                &models_dir,
                hf_token.as_deref(),
                cancel.clone(),
                |p| emit_progress(p.done_bytes, p.total_bytes, false, None),
            )
            .await;

            match res {
                Ok(_) => {
                    app_clone.speech.rescan_models();
                    if spec.id != SILERO_VAD_ID {
                        let _ = app_clone.speech.update_settings(|s| {
                            if s.active_model_id.is_none() {
                                s.active_model_id = Some(spec.id.to_string());
                            }
                        });
                    }
                    emit_progress(spec.approx_bytes, spec.approx_bytes, true, None);
                    app_clone.clear_external_download(&dl_id_task);
                    bus.emit(AppEvent::Speech);
                }
                Err(err) => {
                    emit_progress(0, spec.approx_bytes, true, Some(format!("{err:#}")));
                    app_clone.clear_external_download(&dl_id_task);
                    bus.emit(AppEvent::Speech);
                }
            }
        });

        Ok(dl_id)
    }

    /// Deletes a managed speech model from disk and unloads it if currently cached.
    pub async fn delete_model(&self, model_id: &str) -> anyhow::Result<()> {
        let spec = find_model(model_id)
            .ok_or_else(|| anyhow::anyhow!("Unknown speech model '{model_id}'"))?;
        {
            let mut guard = self.loaded_model.lock().await;
            if guard.as_ref().map(|m| m.id.as_str()) == Some(model_id) {
                *guard = None;
            }
        }
        delete_speech_files(spec, &self.models_dir())?;
        self.rescan_models();
        let _ = self.update_settings(|s| {
            if s.active_model_id.as_deref() == Some(model_id) {
                s.active_model_id = None;
            }
        });
        Ok(())
    }

    /// Releases any cached Whisper/Parakeet model from memory.
    pub async fn unload_model(&self) {
        let mut guard = self.loaded_model.lock().await;
        *guard = None;
    }

    /// Transcribes a single audio file on a blocking worker thread and optionally writes a
    /// timestamped Markdown transcript into `<project_root>/meetings/`.
    pub async fn transcribe_audio_file(
        &self,
        audio_path: &Path,
        language_override: Option<&str>,
        save_in_project_root: Option<&Path>,
    ) -> anyhow::Result<(FileTranscription, Option<PathBuf>)> {
        self.transcribe_audio_file_with_context(
            audio_path,
            language_override,
            save_in_project_root,
            None,
        )
        .await
    }

    async fn transcribe_audio_file_with_context(
        &self,
        audio_path: &Path,
        language_override: Option<&str>,
        save_in_project_root: Option<&Path>,
        context_hint: Option<String>,
    ) -> anyhow::Result<(FileTranscription, Option<PathBuf>)> {
        let settings = self.settings();
        let lang = language_override
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&settings.language)
            .to_string();
        let target = self.resolve_active_target(Some(&lang)).ok_or_else(|| {
            anyhow::anyhow!(
                "No local speech model is installed yet. Open Settings → Speech to download Parakeet V3 or Whisper."
            )
        })?;

        let label = audio_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("audio")
            .to_string();
        *self.transcribing_file.lock().unwrap() = Some(label.clone());
        self.bus.emit(AppEvent::Speech);

        let models_dir = self.models_dir();
        let loaded_arc = self.loaded_model.clone();
        let audio_owned = audio_path.to_path_buf();
        let cfg = TranscriptionConfig {
            language: lang.clone(),
            use_vad: settings.use_vad,
            context_hint,
            ..Default::default()
        };

        let transcribe_res = tokio::task::spawn_blocking(move || -> anyhow::Result<FileTranscription> {
            let mut guard = loaded_arc.blocking_lock();
            let needs_load = guard.as_ref().map(|m| m.id != target.id).unwrap_or(true);
            if needs_load {
                *guard = None;
                let loaded = LoadedSpeechModel::load_target(&target)?;
                *guard = Some(loaded);
            }
            let model = guard.as_mut().unwrap();
            model.transcribe_file(&audio_owned, &models_dir, &cfg)
        })
        .await
        .context("transcription worker panicked")?;

        *self.transcribing_file.lock().unwrap() = None;

        let transcription = match transcribe_res {
            Ok(t) => t,
            Err(e) => {
                self.bus.emit(AppEvent::Speech);
                return Err(e);
            }
        };

        let saved_path = if let Some(project_root) = save_in_project_root {
            let _ = ensure_git_exclude_meetings(project_root);
            let meetings_dir = project_root.join("meetings");
            std::fs::create_dir_all(&meetings_dir)
                .with_context(|| format!("creating {}", meetings_dir.display()))?;
            let stem = audio_path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("recording");
            let slug = slugify_filename(stem);
            let stamp = timestamp_file_prefix();
            let out_path = meetings_dir.join(format!("{stamp}-{slug}.md"));
            let md = render_file_transcript_markdown(audio_path, Some(project_root), &transcription);
            std::fs::write(&out_path, md)
                .with_context(|| format!("writing transcript {}", out_path.display()))?;
            Some(out_path)
        } else {
            None
        };

        self.bus.emit(AppEvent::Speech);
        Ok((transcription, saved_path))
    }

    /// Re-transcribes an existing meeting's paired audio file with the currently active local
    /// model & language, preserving the meeting title and user notes inside `transcript_path`.
    pub async fn retranscribe_meeting(
        &self,
        project_root: &Path,
        transcript_path: &Path,
        audio_path: &Path,
        language_override: Option<&str>,
    ) -> anyhow::Result<FileTranscription> {
        let existing = read_meeting_detail(transcript_path, project_root).ok();
        let context_hint = existing
            .as_ref()
            .and_then(|d| build_meeting_context_hint(&d.title, &d.notes));
        let (transcription, _) = self
            .transcribe_audio_file_with_context(audio_path, language_override, None, context_hint)
            .await?;

        let title = existing
            .as_ref()
            .map(|d| d.title.clone())
            .unwrap_or_else(|| {
                audio_path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("Meeting")
                    .to_string()
            });
        let notes = existing.as_ref().map(|d| d.notes.as_str()).unwrap_or("");
        let audio_rel = audio_path
            .strip_prefix(project_root)
            .unwrap_or(audio_path)
            .to_string_lossy()
            .to_string();

        let mut out = format!(
            "# {title}\n\n\
             - **Audio:** `{audio_rel}`\n\
             - **Duration:** {}\n\
             - **Model:** {}\n\
             - **Language:** {}\n\
             - **VAD:** {}\n\n",
            format_timestamp(transcription.duration_secs),
            transcription.model_name,
            language_label(&transcription.language),
            transcription.vad_used,
        );
        if !notes.trim().is_empty() {
            out.push_str("## Notes\n\n");
            out.push_str(notes.trim());
            out.push_str("\n\n");
        }
        out.push_str("## Transcript\n\n");
        if transcription.segments.is_empty() {
            out.push_str(&transcription.text);
            out.push('\n');
        } else {
            for seg in &transcription.segments {
                out.push_str(&format!("- **[{}]** {}\n", seg.timestamp_label(), seg.text));
            }
        }
        std::fs::write(transcript_path, out)
            .with_context(|| format!("updating transcript {}", transcript_path.display()))?;
        self.bus.emit(AppEvent::Speech);
        Ok(transcription)
    }

    /// Starts a live dual-channel meeting recording for `project` (user-initiated only).
    pub async fn start_meeting(
        &self,
        project_id: &str,
        project_root: &Path,
        title: Option<&str>,
        source_override: Option<CaptureSource>,
        language_override: Option<&str>,
    ) -> anyhow::Result<ActiveMeetingSnapshot> {
        self.pause_audio();
        if self.live_meeting.lock().unwrap().is_some() {
            bail!("A meeting recording is already in progress. Stop it before starting a new one.");
        }

        let settings = self.settings();
        let lang = language_override
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&settings.language)
            .to_string();
        let source = source_override.unwrap_or(settings.capture_source);

        let target = self.resolve_active_target(Some(&lang)).ok_or_else(|| {
            anyhow::anyhow!(
                "No local speech model is installed yet. Open Settings → Speech to download Parakeet V3 or Whisper."
            )
        })?;

        // Ensure `meetings/` is git-excluded locally in code repos (never mutates tracked files).
        let _ = ensure_git_exclude_meetings(project_root);
        let meetings_dir = project_root.join("meetings");
        std::fs::create_dir_all(&meetings_dir)
            .with_context(|| format!("creating {}", meetings_dir.display()))?;

        // Pre-load the STT model before opening the microphone so recording starts immediately.
        let loaded_arc = self.loaded_model.clone();
        let model_name_display = target.name.clone();
        let load_target = target.clone();
        tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
            let mut guard = loaded_arc.blocking_lock();
            if guard.as_ref().map(|m| m.id != load_target.id).unwrap_or(true) {
                *guard = None;
                *guard = Some(LoadedSpeechModel::load_target(&load_target)?);
            }
            Ok(())
        })
        .await
        .context("loading speech model")??;

        let now = now_unix_secs();
        let id = timestamp_file_prefix();
        let title_str = title
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| format!("Meeting {id}"));
        let slug = slugify_filename(&title_str);
        let transcript_path = meetings_dir.join(format!("{id}-{slug}.md"));
        let audio_path = settings
            .keep_raw_audio
            .then(|| meetings_dir.join(format!("{id}-{slug}.wav")));

        let (tx, mut rx) = mpsc::unbounded_channel::<CapturedChunk>();
        let capture = LiveCapture::start(source, settings.mic_device.as_deref(), tx)?;
        let meters = capture.meters();
        let warning = capture.warning.clone();

        let shared = Arc::new(Mutex::new(LiveMeetingShared {
            segments: Vec::new(),
            notes: String::new(),
            raw_samples: Vec::new(),
            keep_raw_audio: settings.keep_raw_audio,
        }));

        let audio_filename = audio_path
            .as_ref()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            .map(str::to_string);

        // Write initial transcript file immediately so the agent or user can open it right away.
        write_live_meeting_markdown(
            &transcript_path,
            &title_str,
            &lang,
            &model_name_display,
            source,
            audio_filename.as_deref(),
            "",
            &[],
        )?;

        let cfg = TranscriptionConfig {
            language: lang.clone(),
            use_vad: settings.use_vad,
            max_chunk_secs: 12.0,
            ..Default::default()
        };
        let worker_models_dir = self.models_dir();
        let worker_loaded = self.loaded_model.clone();
        let worker_shared = shared.clone();
        let worker_bus = self.bus.clone();
        let worker_transcript_path = transcript_path.clone();
        let worker_audio_path = audio_path.clone();
        let worker_audio_filename = audio_filename.clone();
        let worker_title = title_str.clone();
        let worker_lang = lang.clone();
        let worker_model_name = model_name_display.clone();

        let worker = tokio::task::spawn_blocking(move || {
            let mut guard = worker_loaded.blocking_lock();
            let Some(model) = guard.as_mut() else {
                return;
            };
            let mut mic_stream =
                model.new_live_stream(&worker_models_dir, &cfg, SpeakerChannel::You);
            let mut sys_stream =
                model.new_live_stream(&worker_models_dir, &cfg, SpeakerChannel::Other);
            drop(guard);

            while let Some(chunk) = rx.blocking_recv() {
                if chunk.samples_16k.is_empty() {
                    continue;
                }
                let latest_notes = {
                    let mut st = worker_shared.lock().unwrap();
                    if st.keep_raw_audio {
                        st.raw_samples.extend_from_slice(&chunk.samples_16k);
                    }
                    st.notes.clone()
                };
                let live_hint = build_meeting_context_hint(&worker_title, &latest_notes);
                let mut guard = worker_loaded.blocking_lock();
                let Some(model) = guard.as_mut() else {
                    break;
                };
                model.set_context_hint(live_hint.as_deref());
                let stream = match chunk.channel {
                    SpeakerChannel::You => &mut mic_stream,
                    SpeakerChannel::Other | SpeakerChannel::File => &mut sys_stream,
                };
                match model.feed_live(stream, &chunk.samples_16k) {
                    Ok(new_segs) if !new_segs.is_empty() => {
                        let (notes, all_segs) = {
                            let mut st = worker_shared.lock().unwrap();
                            st.segments.extend(new_segs);
                            (st.notes.clone(), st.segments.clone())
                        };
                        let _ = write_live_meeting_markdown(
                            &worker_transcript_path,
                            &worker_title,
                            &worker_lang,
                            &worker_model_name,
                            source,
                            worker_audio_filename.as_deref(),
                            &notes,
                            &all_segs,
                        );
                        worker_bus.emit(AppEvent::Speech);
                    }
                    Ok(_) => {}
                    Err(e) => {
                        tracing::warn!("live speech chunk failed: {e:#}");
                    }
                }
            }

            // Flush any trailing buffered speech once capture closes.
            let mut guard = worker_loaded.blocking_lock();
            if let Some(model) = guard.as_mut() {
                let mut tail = Vec::new();
                if let Ok(segs) = model.finish_live(&mut mic_stream) {
                    tail.extend(segs);
                }
                if let Ok(segs) = model.finish_live(&mut sys_stream) {
                    tail.extend(segs);
                }
                let (notes, all_segs, raw) = {
                    let mut st = worker_shared.lock().unwrap();
                    if !tail.is_empty() {
                        st.segments.extend(tail);
                    }
                    (
                        st.notes.clone(),
                        st.segments.clone(),
                        if st.keep_raw_audio {
                            Some(std::mem::take(&mut st.raw_samples))
                        } else {
                            None
                        },
                    )
                };
                let _ = write_live_meeting_markdown(
                    &worker_transcript_path,
                    &worker_title,
                    &worker_lang,
                    &worker_model_name,
                    source,
                    worker_audio_filename.as_deref(),
                    &notes,
                    &all_segs,
                );
                if let (Some(wav_path), Some(samples)) = (&worker_audio_path, raw)
                    && !samples.is_empty()
                    && let Err(e) = write_wav_16k_mono(wav_path, &samples)
                {
                    tracing::warn!("saving raw meeting WAV failed: {e:#}");
                }
            }
            worker_bus.emit(AppEvent::Speech);
        });

        let runtime = LiveMeetingRuntime {
            id,
            project_id: project_id.to_string(),
            project_root: project_root.to_path_buf(),
            title: title_str,
            started_at_unix: now,
            language: lang,
            model_name: model_name_display,
            source,
            transcript_path,
            audio_path,
            warning,
            capture: Some(capture),
            meters,
            shared,
            worker: Some(worker),
            _awake: Some(Awake::hold()),
            finalizing: false,
        };

        let snap = snapshot_from_runtime(&runtime);
        *self.live_meeting.lock().unwrap() = Some(runtime);
        self.bus.emit(AppEvent::Speech);
        Ok(snap)
    }

    /// Updates the user's live scratchpad notes for the active meeting and persists them into
    /// the rolling Markdown transcript file.
    pub fn update_meeting_notes(&self, notes: &str) {
        let write_job = {
            let guard = self.live_meeting.lock().unwrap();
            let Some(rt) = guard.as_ref() else {
                return;
            };
            let all_segs = {
                let mut st = rt.shared.lock().unwrap();
                st.notes = notes.to_string();
                st.segments.clone()
            };
            (
                rt.transcript_path.clone(),
                rt.title.clone(),
                rt.language.clone(),
                rt.model_name.clone(),
                rt.source,
                rt.audio_path
                    .as_ref()
                    .and_then(|p| p.file_name())
                    .and_then(|n| n.to_str())
                    .map(str::to_string),
                notes.to_string(),
                all_segs,
            )
        };
        let _ = write_live_meeting_markdown(
            &write_job.0,
            &write_job.1,
            &write_job.2,
            &write_job.3,
            write_job.4,
            write_job.5.as_deref(),
            &write_job.6,
            &write_job.7,
        );
    }

    /// Stops the active meeting recording, flushes any remaining speech, and returns the final
    /// snapshot.
    pub async fn stop_meeting(&self) -> anyhow::Result<Option<ActiveMeetingSnapshot>> {
        let taken = {
            let mut guard = self.live_meeting.lock().unwrap();
            let Some(mut rt) = guard.take() else {
                return Ok(None);
            };
            rt.finalizing = true;
            // Stopping capture closes the channel sender so the worker flushes and exits.
            if let Some(cap) = rt.capture.take() {
                cap.stop();
            }
            rt
        };
        self.bus.emit(AppEvent::Speech);

        let LiveMeetingRuntime {
            id,
            project_id,
            project_root,
            title,
            started_at_unix,
            language,
            model_name,
            source,
            transcript_path,
            audio_path,
            warning,
            shared,
            worker,
            _awake,
            ..
        } = taken;

        if let Some(handle) = worker {
            let _ = handle.await;
        }
        drop(_awake);

        let (segments, notes) = {
            let st = shared.lock().unwrap();
            (st.segments.clone(), st.notes.clone())
        };
        let snap = ActiveMeetingSnapshot {
            id,
            project_id,
            project_root,
            title,
            started_at_unix,
            elapsed_secs: now_unix_secs().saturating_sub(started_at_unix),
            language,
            model_name,
            source,
            transcript_path,
            audio_path,
            segments,
            notes,
            warning,
            mic_level: 0.0,
            system_level: 0.0,
            recording: false,
            finalizing: false,
        };
        *self.last_completed.lock().unwrap() = Some(snap.clone());
        self.bus.emit(AppEvent::Speech);
        Ok(Some(snap))
    }

    /// Returns the active meeting recording snapshot (if currently recording).
    pub fn active_meeting(&self) -> Option<ActiveMeetingSnapshot> {
        let guard = self.live_meeting.lock().unwrap();
        guard.as_ref().map(snapshot_from_runtime)
    }

    /// Returns the most recently completed meeting snapshot (useful right after hitting Stop).
    pub fn last_completed_meeting(&self) -> Option<ActiveMeetingSnapshot> {
        self.last_completed.lock().unwrap().clone()
    }

    /// Returns `true` if a live meeting recording is currently active.
    pub fn is_recording(&self) -> bool {
        self.live_meeting.lock().unwrap().is_some()
    }

    /// Returns `true` if quick microphone dictation into the chat composer is currently active.
    pub fn is_dictating(&self) -> bool {
        self.dictation.lock().unwrap().is_some()
    }

    /// Live microphone RMS level (`0.0..=1.0`) while dictating.
    pub fn dictation_mic_level(&self) -> f32 {
        self.dictation
            .lock()
            .unwrap()
            .as_ref()
            .map(|d| d.meters.mic_level())
            .unwrap_or(0.0)
    }

    /// Updates the title and/or user notes of a saved meeting transcript (`meetings/*.md`) while
    /// preserving its header metadata, paired audio link, and transcript body.
    pub fn update_meeting_metadata(
        &self,
        project_root: &Path,
        transcript_path: &Path,
        new_title: &str,
        new_notes: &str,
    ) -> anyhow::Result<MeetingDetail> {
        {
            let guard = self.live_meeting.lock().unwrap();
            if let Some(rt) = guard.as_ref()
                && rt.transcript_path == transcript_path
            {
                bail!("Edit live notes in the active recording panel until recording stops.");
            }
        }
        let detail = update_meeting_metadata(project_root, transcript_path, new_title, new_notes)?;
        self.bus.emit(AppEvent::Speech);
        Ok(detail)
    }

    /// Deletes a saved meeting transcript (`meetings/*.md`) and its paired in-app audio recording
    /// inside `meetings/` (if any). External audio files outside `meetings/` are never deleted.
    pub fn delete_meeting(
        &self,
        project_root: &Path,
        transcript_path: &Path,
    ) -> anyhow::Result<bool> {
        {
            let guard = self.live_meeting.lock().unwrap();
            if let Some(rt) = guard.as_ref()
                && rt.transcript_path == transcript_path
            {
                bail!("Stop the active meeting recording before deleting it.");
            }
        }
        // Stop inline playback if it currently holds this meeting's paired audio file.
        if let Some(st) = self.player.state() {
            let sibling_wav = transcript_path.with_extension("wav");
            if st.path == sibling_wav
                || (st.path.parent() == transcript_path.parent()
                    && st.path.file_stem() == transcript_path.file_stem())
            {
                self.player.stop();
            }
        }
        let deleted_audio = delete_project_meeting(project_root, transcript_path)?;
        self.bus.emit(AppEvent::Speech);
        Ok(deleted_audio)
    }

    /// Starts quick push-to-talk microphone capture for the chat composer.
    pub fn start_dictation(&self) -> anyhow::Result<()> {
        self.pause_audio();
        if self.dictation.lock().unwrap().is_some() {
            return Ok(());
        }
        if self.live_meeting.lock().unwrap().is_some() {
            bail!("Stop the active meeting recording before using voice dictation.");
        }
        let settings = self.settings();
        if self.resolve_active_target(Some(&settings.language)).is_none() {
            bail!("No local speech model installed yet. Open Settings → Speech to download Parakeet V3 or Whisper (Handy models are auto-detected).");
        }
        let (tx, mut rx) = mpsc::unbounded_channel::<CapturedChunk>();
        let capture = LiveCapture::start(
            CaptureSource::MicOnly,
            settings.mic_device.as_deref(),
            tx,
        )?;
        let meters = capture.meters();
        let samples = Arc::new(Mutex::new(Vec::<f32>::new()));
        let buf_clone = samples.clone();
        let collector = tokio::spawn(async move {
            while let Some(chunk) = rx.recv().await {
                if !chunk.samples_16k.is_empty() {
                    let mut buf = buf_clone.lock().unwrap();
                    // Cap single dictation utterance at 5 minutes (~4.8M samples) to bound RAM.
                    if buf.len() < 16_000 * 300 {
                        buf.extend_from_slice(&chunk.samples_16k);
                    }
                }
            }
        });
        *self.dictation.lock().unwrap() = Some(DictationRuntime {
            capture: Some(capture),
            meters,
            samples,
            collector: Some(collector),
        });
        self.bus.emit(AppEvent::Speech);
        Ok(())
    }

    /// Stops composer voice dictation, runs Silero VAD + active Whisper/Parakeet model, and
    /// returns the transcribed text.
    pub async fn stop_dictation_and_transcribe(&self) -> anyhow::Result<String> {
        let taken = {
            let mut guard = self.dictation.lock().unwrap();
            let Some(mut rt) = guard.take() else {
                return Ok(String::new());
            };
            if let Some(cap) = rt.capture.take() {
                cap.stop();
            }
            rt
        };
        self.bus.emit(AppEvent::Speech);

        if let Some(handle) = taken.collector {
            let _ = handle.await;
        }
        let samples = {
            let mut guard = taken.samples.lock().unwrap();
            std::mem::take(&mut *guard)
        };
        if samples.len() < 1600 {
            // Less than 0.1s of audio.
            return Ok(String::new());
        }

        let settings = self.settings();
        let target = self
            .resolve_active_target(Some(&settings.language))
            .ok_or_else(|| anyhow::anyhow!("No local speech model installed."))?;
        let models_dir = self.models_dir();
        let loaded_arc = self.loaded_model.clone();
        let cfg = TranscriptionConfig {
            language: settings.language,
            use_vad: settings.use_vad,
            context_hint: None,
            ..Default::default()
        };

        let text = tokio::task::spawn_blocking(move || -> anyhow::Result<String> {
            let mut guard = loaded_arc.blocking_lock();
            if guard.as_ref().map(|m| m.id != target.id).unwrap_or(true) {
                *guard = None;
                *guard = Some(LoadedSpeechModel::load_target(&target)?);
            }
            let model = guard.as_mut().unwrap();
            let (text, _, _) =
                model.transcribe_samples(&samples, &models_dir, &cfg, SpeakerChannel::You)?;
            Ok(text)
        })
        .await
        .context("dictation worker panicked")??;

        self.bus.emit(AppEvent::Speech);
        Ok(text)
    }
}

fn scan_managed_ids(models_dir: &Path) -> HashSet<String> {
    SPEECH_MODELS
        .iter()
        .filter(|spec| spec.is_managed_installed(models_dir))
        .map(|spec| spec.id.to_string())
        .collect()
}

fn snapshot_from_runtime(rt: &LiveMeetingRuntime) -> ActiveMeetingSnapshot {
    let (segments, notes) = {
        let st = rt.shared.lock().unwrap();
        (st.segments.clone(), st.notes.clone())
    };
    ActiveMeetingSnapshot {
        id: rt.id.clone(),
        project_id: rt.project_id.clone(),
        project_root: rt.project_root.clone(),
        title: rt.title.clone(),
        started_at_unix: rt.started_at_unix,
        elapsed_secs: now_unix_secs().saturating_sub(rt.started_at_unix),
        language: rt.language.clone(),
        model_name: rt.model_name.clone(),
        source: rt.source,
        transcript_path: rt.transcript_path.clone(),
        audio_path: rt.audio_path.clone(),
        segments,
        notes,
        warning: rt.warning.clone(),
        mic_level: rt.meters.mic_level(),
        system_level: rt.meters.system_level(),
        recording: rt.capture.is_some(),
        finalizing: rt.finalizing,
    }
}

/// Lists saved meeting transcript Markdown files in `<project_root>/meetings/`, newest first.
pub fn list_project_meetings(project_root: &Path) -> Vec<MeetingFileSummary> {
    let dir = project_root.join("meetings");
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let is_md = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.eq_ignore_ascii_case("md"))
            .unwrap_or(false);
        if !is_md {
            continue;
        }
        let filename = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default()
            .to_string();
        let meta = entry.metadata().ok();
        let size_bytes = meta.as_ref().map(|m| m.len()).unwrap_or(0);
        let modified_unix = meta
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let content = std::fs::read_to_string(&path).unwrap_or_default();
        let detail = parse_meeting_markdown(&path, project_root, &content);
        let preview = content
            .lines()
            .filter(|l| {
                let t = l.trim();
                !t.is_empty() && !t.starts_with('#') && !t.starts_with("- **")
            })
            .take(2)
            .collect::<Vec<_>>()
            .join(" ");
        out.push(MeetingFileSummary {
            filename,
            title: detail.title,
            path,
            audio_path: detail.audio_path,
            model_name: detail.model_name,
            language: detail.language,
            duration_label: detail.duration_label,
            modified_unix,
            size_bytes,
            preview: preview.chars().take(160).collect(),
        });
    }
    out.sort_by(|a, b| {
        b.modified_unix
            .cmp(&a.modified_unix)
            .then_with(|| b.filename.cmp(&a.filename))
    });
    out
}

/// Reads and parses a saved meeting transcript (`meetings/*.md`) along with its paired audio file
/// (if present) for the inline Desk viewer and audio player.
pub fn read_meeting_detail(path: &Path, project_root: &Path) -> anyhow::Result<MeetingDetail> {
    let content = std::fs::read_to_string(path)
        .with_context(|| format!("reading meeting transcript {}", path.display()))?;
    Ok(parse_meeting_markdown(path, project_root, &content))
}

/// Updates the `# Title` and `## Notes` section of a saved meeting transcript inside
/// `<project_root>/meetings/`, preserving all header metadata and the `## Transcript` section.
pub fn update_meeting_metadata(
    project_root: &Path,
    transcript_path: &Path,
    new_title: &str,
    new_notes: &str,
) -> anyhow::Result<MeetingDetail> {
    let meetings_dir = project_root.join("meetings");
    let canon_meetings = std::fs::canonicalize(&meetings_dir)
        .with_context(|| format!("locating meetings directory {}", meetings_dir.display()))?;
    let canon_transcript = std::fs::canonicalize(transcript_path)
        .with_context(|| format!("locating transcript {}", transcript_path.display()))?;
    if !canon_transcript.starts_with(&canon_meetings) || !canon_transcript.is_file() {
        bail!("Refusing to edit file outside the project's meetings/ folder.");
    }
    let is_md = canon_transcript
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("md"));
    if !is_md {
        bail!("Refusing to edit non-Markdown file as a meeting transcript.");
    }

    let content = std::fs::read_to_string(&canon_transcript)
        .with_context(|| format!("reading transcript {}", canon_transcript.display()))?;

    let mut existing_title = canon_transcript
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("Meeting")
        .to_string();
    let mut header_meta: Vec<String> = Vec::new();
    let mut transcript_section: Vec<String> = Vec::new();
    let mut other_sections: Vec<String> = Vec::new();

    #[derive(Copy, Clone, PartialEq, Eq)]
    enum Part {
        Header,
        Notes,
        Transcript,
        Other,
    }
    let mut part = Part::Header;
    let mut saw_title = false;
    let mut saw_transcript_heading = false;

    for line in content.lines() {
        let trimmed = line.trim();
        if part == Part::Header && !saw_title && let Some(h1) = trimmed.strip_prefix("# ") {
            if !h1.trim().is_empty() {
                existing_title = h1.trim().to_string();
            }
            saw_title = true;
            continue;
        }
        if let Some(h2) = trimmed.strip_prefix("## ") {
            let lower = h2.trim().to_ascii_lowercase();
            if lower.contains("note") {
                part = Part::Notes;
                continue;
            } else if lower.contains("transcript") {
                part = Part::Transcript;
                saw_transcript_heading = true;
                transcript_section.push(line.to_string());
                continue;
            } else {
                part = Part::Other;
                other_sections.push(line.to_string());
                continue;
            }
        }

        match part {
            Part::Header => {
                if !trimmed.is_empty() {
                    header_meta.push(line.to_string());
                }
            }
            Part::Notes => {
                // Replaced by `new_notes`.
            }
            Part::Transcript => {
                transcript_section.push(line.to_string());
            }
            Part::Other => {
                other_sections.push(line.to_string());
            }
        }
    }

    let clean_title = new_title
        .lines()
        .next()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&existing_title);
    let clean_notes = new_notes.trim();

    let mut out = format!("# {clean_title}\n\n");
    if !header_meta.is_empty() {
        for meta_line in &header_meta {
            out.push_str(meta_line);
            out.push('\n');
        }
        out.push('\n');
    }
    if !clean_notes.is_empty() {
        out.push_str("## Notes\n\n");
        out.push_str(clean_notes);
        out.push_str("\n\n");
    }
    if saw_transcript_heading {
        for tline in &transcript_section {
            out.push_str(tline);
            out.push('\n');
        }
    } else {
        out.push_str("## Transcript\n\n");
    }
    if !other_sections.is_empty() {
        if !out.ends_with("\n\n") {
            out.push('\n');
        }
        for oline in &other_sections {
            out.push_str(oline);
            out.push('\n');
        }
    }

    std::fs::write(&canon_transcript, &out)
        .with_context(|| format!("writing transcript {}", canon_transcript.display()))?;
    read_meeting_detail(transcript_path, project_root)
}

/// Safely deletes a saved meeting transcript inside `<project_root>/meetings/` along with any
/// paired recording audio file located inside `<project_root>/meetings/`.
///
/// External audio files located outside `meetings/` are never deleted. Returns `true` when a
/// paired recording audio file inside `meetings/` was also removed.
pub fn delete_project_meeting(project_root: &Path, transcript_path: &Path) -> anyhow::Result<bool> {
    let meetings_dir = project_root.join("meetings");
    let canon_meetings = std::fs::canonicalize(&meetings_dir)
        .with_context(|| format!("locating meetings directory {}", meetings_dir.display()))?;
    let canon_transcript = std::fs::canonicalize(transcript_path)
        .with_context(|| format!("locating transcript {}", transcript_path.display()))?;
    if !canon_transcript.starts_with(&canon_meetings) || !canon_transcript.is_file() {
        bail!("Refusing to delete file outside the project's meetings/ folder.");
    }
    let is_md = canon_transcript
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("md"));
    if !is_md {
        bail!("Refusing to delete non-Markdown file as a meeting transcript.");
    }

    // Check for any paired audio file BEFORE deleting the Markdown file (so header metadata is
    // readable), and only delete it if it resolves strictly inside `meetings/`.
    let paired_in_meetings = read_meeting_detail(&canon_transcript, project_root)
        .ok()
        .and_then(|d| d.audio_path)
        .and_then(|ap| std::fs::canonicalize(&ap).ok())
        .filter(|canon_audio| {
            canon_audio.starts_with(&canon_meetings)
                && canon_audio.is_file()
                && is_supported_audio_file(canon_audio)
        });

    std::fs::remove_file(&canon_transcript)
        .with_context(|| format!("deleting transcript {}", canon_transcript.display()))?;

    let mut deleted_audio = false;
    if let Some(audio_path) = paired_in_meetings
        && audio_path.exists()
    {
        std::fs::remove_file(&audio_path)
            .with_context(|| format!("deleting recording {}", audio_path.display()))?;
        deleted_audio = true;
    }
    Ok(deleted_audio)
}

fn parse_meeting_markdown(path: &Path, project_root: &Path, content: &str) -> MeetingDetail {
    let filename = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default()
        .to_string();
    let mut title = filename.trim_end_matches(".md").to_string();
    let mut model_name = None;
    let mut language = None;
    let mut capture_source = None;
    let mut duration_label = None;
    let mut declared_audio: Option<String> = None;
    let mut notes_lines: Vec<String> = Vec::new();
    let mut transcript_lines: Vec<ParsedTranscriptLine> = Vec::new();

    #[derive(Copy, Clone, PartialEq, Eq)]
    enum Section {
        Header,
        Notes,
        Transcript,
    }
    let mut section = Section::Header;

    for raw_line in content.lines() {
        let trimmed = raw_line.trim();
        if let Some(h1) = trimmed.strip_prefix("# ")
            && section == Section::Header
            && !h1.trim().is_empty()
        {
            title = h1.trim().to_string();
            continue;
        }
        if let Some(h2) = trimmed.strip_prefix("## ") {
            let lower = h2.trim().to_ascii_lowercase();
            if lower.contains("note") {
                section = Section::Notes;
            } else if lower.contains("transcript") {
                section = Section::Transcript;
            }
            continue;
        }

        match section {
            Section::Header => {
                if let Some(val) = extract_meta_value(trimmed, "Model") {
                    model_name = Some(val);
                } else if let Some(val) = extract_meta_value(trimmed, "Language") {
                    language = Some(val);
                } else if let Some(val) = extract_meta_value(trimmed, "Capture") {
                    capture_source = Some(val);
                } else if let Some(val) = extract_meta_value(trimmed, "Duration") {
                    duration_label = Some(val);
                } else if let Some(val) = extract_meta_value(trimmed, "Audio")
                    .or_else(|| extract_meta_value(trimmed, "Source"))
                {
                    declared_audio = Some(val.trim_matches('`').to_string());
                }
            }
            Section::Notes => {
                notes_lines.push(raw_line.to_string());
            }
            Section::Transcript => {
                if trimmed.is_empty() || trimmed == "_No speech transcribed yet._" {
                    continue;
                }
                transcript_lines.push(parse_transcript_line(trimmed));
            }
        }
    }

    let audio_path = resolve_paired_audio_path(path, project_root, declared_audio.as_deref());
    let notes = notes_lines.join("\n").trim().to_string();

    MeetingDetail {
        filename,
        title,
        path: path.to_path_buf(),
        audio_path,
        model_name,
        language,
        capture_source,
        duration_label,
        notes,
        lines: transcript_lines,
    }
}

fn extract_meta_value(line: &str, key: &str) -> Option<String> {
    let prefix = format!("- **{key}:**");
    line.strip_prefix(&prefix)
        .map(|rest| rest.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn resolve_paired_audio_path(
    transcript_path: &Path,
    project_root: &Path,
    declared: Option<&str>,
) -> Option<PathBuf> {
    // 1. Sibling `<stem>.wav` right beside the transcript (in-app recordings).
    let sibling_wav = transcript_path.with_extension("wav");
    if sibling_wav.is_file() {
        return Some(sibling_wav);
    }
    // 2. Explicit `- **Audio:**` / `- **Source:**` path from header (must be a supported audio
    //    file, and relative paths are strictly contained within `project_root`).
    let raw = declared?.trim();
    if raw.is_empty() {
        return None;
    }
    let candidate = PathBuf::from(raw);
    if candidate.is_absolute() {
        let has_parent_dir = candidate
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir));
        if !has_parent_dir && candidate.is_file() && is_supported_audio_file(&candidate) {
            return Some(candidate);
        }
        return None;
    }
    let canon_root = std::fs::canonicalize(project_root).ok()?;
    let check_contained = |p: PathBuf| -> Option<PathBuf> {
        if !p.is_file() || !is_supported_audio_file(&p) {
            return None;
        }
        let canon = std::fs::canonicalize(&p).ok()?;
        canon.starts_with(&canon_root).then_some(p)
    };
    if let Some(parent) = transcript_path.parent()
        && let Some(found) = check_contained(parent.join(raw))
    {
        return Some(found);
    }
    check_contained(project_root.join(raw))
}

fn parse_transcript_line(trimmed: &str) -> ParsedTranscriptLine {
    // Format 1: `- **[MM:SS] Speaker:** text`
    // Format 2: `- **[MM:SS]** text`
    if let Some(rest) = trimmed.strip_prefix("- **[")
        && let Some(close_bracket) = rest.find(']')
    {
        let ts = rest[..close_bracket].trim().to_string();
        let after_bracket = &rest[close_bracket + 1..];
        let start_secs = parse_timestamp_secs(&ts);
        if let Some(text) = after_bracket.strip_prefix("**") {
            return ParsedTranscriptLine {
                timestamp_label: Some(ts),
                start_secs,
                speaker: None,
                text: text.trim().to_string(),
            };
        }
        if let Some(bold_end) = after_bracket.find(":**") {
            let speaker = after_bracket[..bold_end].trim().to_string();
            let text = after_bracket[bold_end + 3..].trim().to_string();
            return ParsedTranscriptLine {
                timestamp_label: Some(ts),
                start_secs,
                speaker: (!speaker.is_empty()).then_some(speaker),
                text,
            };
        }
    }
    ParsedTranscriptLine {
        timestamp_label: None,
        start_secs: None,
        speaker: None,
        text: trimmed.trim_start_matches("- ").to_string(),
    }
}

fn parse_timestamp_secs(ts: &str) -> Option<f32> {
    let parts: Vec<u32> = ts.split(':').map(|p| p.trim().parse::<u32>().ok()).collect::<Option<_>>()?;
    match parts.as_slice() {
        [m, s] => Some((*m as f32) * 60.0 + (*s as f32)),
        [h, m, s] => Some((*h as f32) * 3600.0 + (*m as f32) * 60.0 + (*s as f32)),
        _ => None,
    }
}

/// Lists external audio files in `project_root` (top-level + one subdirectory level, excluding
/// `meetings/` which holds in-app recorded meetings already connected to their transcripts)
/// so the Desk drawer can offer one-click transcription.
pub fn list_project_audio_files(project_root: &Path) -> Vec<ProjectAudioFile> {
    let mut out = Vec::new();
    collect_audio_files(project_root, project_root, 0, &mut out);
    out.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
    out.truncate(64);
    out
}

fn collect_audio_files(root: &Path, dir: &Path, depth: usize, out: &mut Vec<ProjectAudioFile>) {
    if depth > 2 || out.len() >= 64 {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if name_str.starts_with('.')
            || matches!(
                name_str.as_ref(),
                "target" | "node_modules" | "dist" | "build" | ".git" | "meetings"
            )
        {
            continue;
        }
        if path.is_dir() {
            collect_audio_files(root, &path, depth + 1, out);
        } else if path.is_file() && is_supported_audio_file(&path) {
            let rel_path = path
                .strip_prefix(root)
                .unwrap_or(&path)
                .to_string_lossy()
                .to_string();
            let size_bytes = entry.metadata().map(|m| m.len()).unwrap_or(0);
            out.push(ProjectAudioFile {
                rel_path,
                path,
                size_bytes,
            });
        }
    }
}

/// Host-side Entropy [`ToolProvider`] exposing `transcribe_audio` and `read_meeting_transcript`,
/// strictly sandboxed to the project's allowed folders.
pub struct SpeechToolProvider {
    speech: Arc<SpeechManager>,
    project: Project,
    read_only: bool,
}

impl SpeechToolProvider {
    pub fn new(speech: Arc<SpeechManager>, project: Project, read_only: bool) -> Self {
        Self {
            speech,
            project,
            read_only,
        }
    }

    pub fn prompt_guidance(&self) -> String {
        "\n\n## Audio Transcription & Meetings\n\
         - Use `transcribe_audio` to transcribe audio files inside the workspace (`.mp3`, `.m4a`, `.wav`, `.flac`, `.ogg`, `.mp4`, `.mov`) using the user's local Whisper/Parakeet model.\n\
         - Use `read_meeting_transcript` to read an ongoing live meeting transcript (and the user's scratchpad notes) or saved transcripts in `meetings/`.\n\
         - Never ask to record the microphone yourself; recording is strictly controlled by the user in the Desk drawer."
            .to_string()
    }
}

impl ToolProvider for SpeechToolProvider {
    fn definitions(&self) -> Vec<Value> {
        vec![
            json!({
                "type": "function",
                "function": {
                    "name": TOOL_TRANSCRIBE_AUDIO,
                    "description": "Transcribe a local audio/media file inside this project using the installed local speech model (Whisper or Parakeet V3) with Silero VAD silence filtering. Returns timestamped transcript text.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "path": {
                                "type": "string",
                                "description": "Relative or absolute path to an audio file inside the project's allowed folders."
                            },
                            "language": {
                                "type": "string",
                                "description": "Optional ISO-639-1 language code (e.g. 'en', 'no', 'de') or 'auto'. Defaults to user's Speech setting."
                            },
                            "save_transcript": {
                                "type": "boolean",
                                "description": "When true (default), also saves a Markdown transcript into the project's meetings/ folder."
                            }
                        },
                        "required": ["path"]
                    }
                }
            }),
            json!({
                "type": "function",
                "function": {
                    "name": TOOL_READ_MEETING_TRANSCRIPT,
                    "description": "Read the active live meeting transcript (including the user's notes) or a saved transcript from the project's meetings/ folder.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "filename": {
                                "type": "string",
                                "description": "Optional filename inside meetings/ (e.g. '2026-12-12-standup.md'). Omit to read the active live meeting or the most recent transcript."
                            }
                        }
                    }
                }
            }),
        ]
    }

    fn handles(&self, name: &str) -> bool {
        matches!(name, TOOL_TRANSCRIBE_AUDIO | TOOL_READ_MEETING_TRANSCRIPT)
    }

    fn needs_approval(&self, _name: &str, _policy: ApprovalPolicy) -> bool {
        // Strictly scoped to project folders; never touches microphone/system audio or network.
        false
    }

    fn run(
        &self,
        name: &str,
        arguments: &str,
        _cancel: tokio::sync::watch::Receiver<bool>,
        _on_output: Option<OutputCallback>,
    ) -> Pin<Box<dyn Future<Output = String> + Send>> {
        let name = name.to_string();
        let args: Value = serde_json::from_str(arguments).unwrap_or_else(|_| json!({}));
        let speech = self.speech.clone();
        let project = self.project.clone();
        let read_only = self.read_only;
        Box::pin(async move {
            let res = match name.as_str() {
                TOOL_TRANSCRIBE_AUDIO => {
                    exec_transcribe(&speech, &project, read_only, &args).await
                }
                TOOL_READ_MEETING_TRANSCRIPT => exec_read_meeting(&speech, &project, &args),
                other => Err(anyhow::anyhow!("unknown speech tool: {other}")),
            };
            match res {
                Ok(out) => out,
                Err(err) => format!("error: {err:#}"),
            }
        })
    }
}

async fn exec_transcribe(
    speech: &Arc<SpeechManager>,
    project: &Project,
    read_only: bool,
    args: &Value,
) -> anyhow::Result<String> {
    let raw_path = args
        .get("path")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow::anyhow!("transcribe_audio requires a non-empty `path`"))?;

    let resolved = project.find(raw_path).ok_or_else(|| {
        anyhow::anyhow!(
            "Audio file '{raw_path}' was not found inside this project's allowed folders."
        )
    })?;
    if !resolved.is_file() {
        bail!("'{}' is not a file.", resolved.display());
    }
    if !is_supported_audio_file(&resolved) {
        bail!(
            "'{}' is not a supported audio format (supported: wav, mp3, m4a, aac, flac, ogg, mp4, mov, mkv, caf, aiff).",
            resolved.display()
        );
    }

    let language = args.get("language").and_then(|v| v.as_str());
    let save_req = args
        .get("save_transcript")
        .and_then(|v| v.as_bool())
        .unwrap_or(!read_only);
    let save_root = if save_req && !read_only {
        Some(project.main())
    } else {
        None
    };

    let (result, saved_path) = speech
        .transcribe_audio_file(&resolved, language, save_root)
        .await?;

    let mut out = String::new();
    out.push_str(&format!(
        "Transcribed `{}` ({}, model: {}, language: {}, VAD: {})\n",
        resolved
            .strip_prefix(project.main())
            .unwrap_or(&resolved)
            .display(),
        format_timestamp(result.duration_secs),
        result.model_name,
        language_label(&result.language),
        result.vad_used,
    ));
    if let Some(saved) = saved_path {
        let rel = saved.strip_prefix(project.main()).unwrap_or(&saved);
        out.push_str(&format!("Saved transcript: `{}`\n", rel.display()));
    }
    out.push('\n');

    let body = if !result.segments.is_empty() {
        result
            .segments
            .iter()
            .map(|s| format!("[{}] {}", s.timestamp_label(), s.text))
            .collect::<Vec<_>>()
            .join("\n")
    } else {
        result.text.clone()
    };

    if body.is_empty() {
        out.push_str("(No speech detected in audio.)");
    } else if body.len() > MAX_TOOL_TRANSCRIPT_CHARS {
        let truncated: String = body.chars().take(MAX_TOOL_TRANSCRIPT_CHARS).collect();
        out.push_str(&truncated);
        out.push_str("\n\n[Transcript truncated for context window; read the saved Markdown file for the full text.]");
    } else {
        out.push_str(&body);
    }

    Ok(out)
}

fn exec_read_meeting(
    speech: &Arc<SpeechManager>,
    project: &Project,
    args: &Value,
) -> anyhow::Result<String> {
    let filename = args
        .get("filename")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());

    if filename.is_none()
        && let Some(active) = speech.active_meeting()
        && active.project_id == project.id
    {
        return Ok(format_active_meeting_for_tool(&active));
    }

    let meetings = list_project_meetings(project.main());
    if meetings.is_empty() {
        return Ok(
            "No meeting transcripts found in `meetings/` yet. The user can start a live recording in Desk mode or ask to transcribe an audio file."
                .to_string(),
        );
    }

    let chosen = if let Some(name) = filename {
        meetings
            .iter()
            .find(|m| m.filename == name || m.title.eq_ignore_ascii_case(name))
            .ok_or_else(|| {
                let available: Vec<&str> =
                    meetings.iter().take(10).map(|m| m.filename.as_str()).collect();
                anyhow::anyhow!(
                    "Meeting transcript '{name}' not found. Available: {}",
                    available.join(", ")
                )
            })?
    } else {
        &meetings[0]
    };

    let content = std::fs::read_to_string(&chosen.path)
        .with_context(|| format!("reading {}", chosen.path.display()))?;
    if content.len() > MAX_TOOL_TRANSCRIPT_CHARS {
        let truncated: String = content.chars().take(MAX_TOOL_TRANSCRIPT_CHARS).collect();
        Ok(format!(
            "File: `meetings/{}`\n\n{}\n\n[Truncated — use `read` with line offsets on `meetings/{}` to inspect further.]",
            chosen.filename, truncated, chosen.filename
        ))
    } else {
        Ok(format!("File: `meetings/{}`\n\n{}", chosen.filename, content))
    }
}

fn format_active_meeting_for_tool(active: &ActiveMeetingSnapshot) -> String {
    let mut out = format!(
        "# {} (Live Recording · {})\n- **Status:** {}\n- **Model:** {} ({})\n- **File:** `{}`\n\n",
        active.title,
        format_timestamp(active.elapsed_secs as f32),
        if active.recording {
            "Recording in progress"
        } else {
            "Stopped"
        },
        active.model_name,
        language_label(&active.language),
        active
            .transcript_path
            .strip_prefix(&active.project_root)
            .unwrap_or(&active.transcript_path)
            .display(),
    );
    if !active.notes.trim().is_empty() {
        out.push_str("## User Notes\n\n");
        out.push_str(active.notes.trim());
        out.push_str("\n\n");
    }
    out.push_str("## Transcript So Far\n\n");
    if active.segments.is_empty() {
        out.push_str("(Waiting for speech segments…)");
    } else {
        for seg in &active.segments {
            out.push_str(&format!(
                "- **[{}] {}:** {}\n",
                seg.timestamp_label(),
                seg.speaker.label(),
                seg.text
            ));
        }
    }
    out
}

fn render_file_transcript_markdown(
    audio_path: &Path,
    project_root: Option<&Path>,
    result: &FileTranscription,
) -> String {
    let title = audio_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("Audio Transcript");
    let source_display = project_root
        .and_then(|root| audio_path.strip_prefix(root).ok())
        .map(|rel| rel.to_string_lossy().to_string())
        .unwrap_or_else(|| audio_path.to_string_lossy().to_string());
    let mut out = format!(
        "# {title}\n\n\
         - **Source:** `{source_display}`\n\
         - **Duration:** {}\n\
         - **Model:** {}\n\
         - **Language:** {}\n\
         - **VAD:** {}\n\n\
         ## Transcript\n\n",
        format_timestamp(result.duration_secs),
        result.model_name,
        language_label(&result.language),
        result.vad_used,
    );
    if result.segments.is_empty() {
        out.push_str(&result.text);
        out.push('\n');
    } else {
        for seg in &result.segments {
            out.push_str(&format!("- **[{}]** {}\n", seg.timestamp_label(), seg.text));
        }
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn write_live_meeting_markdown(
    path: &Path,
    title: &str,
    language: &str,
    model_name: &str,
    source: CaptureSource,
    audio_filename: Option<&str>,
    notes: &str,
    segments: &[TranscriptSegment],
) -> anyhow::Result<()> {
    let mut out = format!(
        "# {title}\n\n\
         - **Capture:** {}\n\
         - **Model:** {model_name}\n\
         - **Language:** {}\n",
        source.label(),
        language_label(language),
    );
    if let Some(af) = audio_filename {
        out.push_str(&format!("- **Audio:** `{af}`\n"));
    }
    out.push('\n');
    if !notes.trim().is_empty() {
        out.push_str("## Notes\n\n");
        out.push_str(notes.trim());
        out.push_str("\n\n");
    }
    out.push_str("## Transcript\n\n");
    if segments.is_empty() {
        out.push_str("_No speech transcribed yet._\n");
    } else {
        for seg in segments {
            out.push_str(&format!(
                "- **[{}] {}:** {}\n",
                seg.timestamp_label(),
                seg.speaker.label(),
                seg.text
            ));
        }
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, out)?;
    Ok(())
}

fn build_meeting_context_hint(title: &str, notes: &str) -> Option<String> {
    let mut parts = Vec::new();
    let trimmed_title = title.trim();
    // Skip auto-generated timestamp titles (`Meeting 2026-12-12-...`) so they don't bias speech.
    if !trimmed_title.is_empty() && !trimmed_title.starts_with("Meeting 20") {
        parts.push(trimmed_title.to_string());
    }
    let trimmed_notes = notes.trim();
    if !trimmed_notes.is_empty() {
        parts.push(trimmed_notes.to_string());
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("\n"))
    }
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn timestamp_file_prefix() -> String {
    let secs = now_unix_secs();
    // Deterministic compact UTC timestamp `YYYYMMDD-HHMMSS` without extra timezone deps.
    let days = secs / 86_400;
    let sod = secs % 86_400;
    let (year, month, day) = civil_from_days(days as i64);
    let hour = sod / 3600;
    let min = (sod % 3600) / 60;
    let sec = sod % 60;
    format!("{year:04}-{month:02}-{day:02}-{hour:02}{min:02}{sec:02}")
}

/// Howard Hinnant's civil-from-days algorithm (days since 1970-01-01).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    (y, m as u32, d as u32)
}

fn slugify_filename(raw: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = false;
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
    }
    let trimmed = out.trim_matches('-');
    if trimmed.is_empty() {
        "meeting".to_string()
    } else {
        trimmed.chars().take(48).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn speech_tool_provider_declares_both_tools() {
        let dir = std::env::temp_dir().join(format!("superviser-speech-tp-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let manager = Arc::new(SpeechManager::new(Paths::at(&dir), EventBus::new()));
        let project = Project::new(dir.clone());
        let provider = SpeechToolProvider::new(manager, project, false);
        assert!(provider.handles(TOOL_TRANSCRIBE_AUDIO));
        assert!(provider.handles(TOOL_READ_MEETING_TRANSCRIPT));
        assert_eq!(provider.definitions().len(), 2);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn lists_meetings_and_audio_files() {
        let dir = std::env::temp_dir().join(format!("superviser-speech-list-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("meetings")).unwrap();
        std::fs::write(
            dir.join("meetings/2026-12-12-sync.md"),
            "# Weekly Sync\n\n- **Model:** Parakeet\n- **Language:** English\n\n## Notes\n\nCheck timeline\n\n## Transcript\n\n- **[00:02] You:** Hello team.\n- **[01:15]** External clip line.\n",
        )
        .unwrap();
        // Paired recording inside meetings/ must NOT show up under external audio files.
        std::fs::write(dir.join("meetings/2026-12-12-sync.wav"), b"dummywav").unwrap();
        std::fs::write(dir.join("call.m4a"), b"dummy").unwrap();

        let meetings = list_project_meetings(&dir);
        assert_eq!(meetings.len(), 1);
        assert_eq!(meetings[0].title, "Weekly Sync");
        assert_eq!(
            meetings[0].audio_path.as_deref(),
            Some(dir.join("meetings/2026-12-12-sync.wav").as_path())
        );

        let detail = read_meeting_detail(&meetings[0].path, &dir).unwrap();
        assert_eq!(detail.notes, "Check timeline");
        assert_eq!(detail.lines.len(), 2);
        assert_eq!(detail.lines[0].speaker.as_deref(), Some("You"));
        assert_eq!(detail.lines[0].start_secs, Some(2.0));
        assert_eq!(detail.lines[1].speaker, None);
        assert_eq!(detail.lines[1].start_secs, Some(75.0));

        let audio = list_project_audio_files(&dir);
        assert_eq!(audio.len(), 1);
        assert_eq!(audio[0].rel_path, "call.m4a");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn deletes_meeting_and_paired_recording_safely() {
        let dir =
            std::env::temp_dir().join(format!("superviser-speech-del-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("meetings")).unwrap();

        // 1. In-app meeting with sibling .wav inside meetings/ -> deletes both.
        let md_inapp = dir.join("meetings/2026-12-12-test.md");
        let wav_inapp = dir.join("meetings/2026-12-12-test.wav");
        std::fs::write(&md_inapp, "# Test\n\n- **Audio:** `2026-12-12-test.wav`\n\n## Transcript\n\n- **[00:01] You:** Hi\n").unwrap();
        std::fs::write(&wav_inapp, b"wav").unwrap();

        let deleted_audio = delete_project_meeting(&dir, &md_inapp).unwrap();
        assert!(deleted_audio);
        assert!(!md_inapp.exists());
        assert!(!wav_inapp.exists());

        // 2. Transcript linked to an external audio file -> deletes ONLY .md, keeps original audio.
        let external_audio = dir.join("interview.m4a");
        let md_ext = dir.join("meetings/2026-12-12-interview.md");
        std::fs::write(&external_audio, b"m4a").unwrap();
        std::fs::write(&md_ext, "# Interview\n\n- **Source:** `interview.m4a`\n\n## Transcript\n\n- **[00:01]** Hello\n").unwrap();

        let deleted_ext_audio = delete_project_meeting(&dir, &md_ext).unwrap();
        assert!(!deleted_ext_audio);
        assert!(!md_ext.exists());
        assert!(external_audio.exists());

        // 3. Rejects files outside meetings/.
        let outside = dir.join("README.md");
        std::fs::write(&outside, "# Readme").unwrap();
        assert!(delete_project_meeting(&dir, &outside).is_err());
        assert!(outside.exists());

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn updates_meeting_title_and_notes_preserving_metadata_and_transcript() {
        let dir =
            std::env::temp_dir().join(format!("superviser-speech-meta-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("meetings")).unwrap();

        let md = dir.join("meetings/2026-12-12-raw.md");
        let wav = dir.join("meetings/2026-12-12-raw.wav");
        std::fs::write(
            &md,
            "# Meeting 2026-12-12-raw\n\n- **Capture:** Mic only\n- **Model:** Whisper Base\n- **Audio:** `2026-12-12-raw.wav`\n\n## Transcript\n\n- **[00:02] You:** First sentence.\n",
        )
        .unwrap();
        std::fs::write(&wav, b"wav").unwrap();

        let updated = update_meeting_metadata(
            &dir,
            &md,
            "Q4 Planning Call",
            "Follow up with design team on Friday.",
        )
        .unwrap();
        assert_eq!(updated.title, "Q4 Planning Call");
        assert_eq!(updated.notes, "Follow up with design team on Friday.");
        assert_eq!(updated.model_name.as_deref(), Some("Whisper Base"));
        assert_eq!(updated.audio_path.as_deref(), Some(wav.as_path()));
        assert_eq!(updated.lines.len(), 1);
        assert_eq!(updated.lines[0].text, "First sentence.");

        // Clearing notes removes the ## Notes section cleanly while keeping title & transcript.
        let cleared = update_meeting_metadata(&dir, &md, "Q4 Planning Call", "   ").unwrap();
        assert_eq!(cleared.notes, "");
        assert_eq!(cleared.lines.len(), 1);

        // Rejects paths outside meetings/.
        let outside = dir.join("other.md");
        std::fs::write(&outside, "# Outside").unwrap();
        assert!(update_meeting_metadata(&dir, &outside, "Hacked", "Note").is_err());

        std::fs::remove_dir_all(&dir).ok();
    }
}
