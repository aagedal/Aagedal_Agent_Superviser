//! Backend runtime for local speech-to-text (Whisper + Parakeet V3 + Silero VAD),
//! live dual-channel meeting recording (Mic + System Audio), project `meetings/` files,
//! and the host-side Entropy [`ToolProvider`] (`transcribe_audio`, `read_meeting_transcript`).

use std::collections::HashSet;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, bail};
use entropy::{ApprovalPolicy, OutputCallback, ToolProvider};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use superviser_core::awake::Awake;
use superviser_core::paths::{Paths, write_private};
use superviser_core::project::{Project, ProjectKind, ensure_git_exclude_meetings};
use superviser_core::secrets;
use superviser_speech::{
    AcousticEchoCanceller, AudioPlayer, CaptureMeters, CaptureSource, CapturedChunk, ChimeKind,
    DiarizationConfig, DiscoveredSpeechModel, FileTranscription, LiveCapture, LoadedSpeechModel,
    PlaybackState, ResolvedSpeechModel, SILERO_VAD_ID, SPEECH_MODELS, SpeakerChannel,
    SpeechModelLoadTarget, SpeechModelSource, StreamingWavWriter, TranscriptSegment,
    TranscriptionConfig, decode_audio_file_to_16k_mono, decode_wav_stereo_16k,
    delete_model as delete_speech_files, diarize_segments, discover_external_speech_models,
    download_model as download_speech_files, find_model, format_timestamp, is_supported_audio_file,
    language_label, merge_continuation_segments, merge_into_paragraphs, models_for_language,
    normalize_speech_chunk, play_chime as play_speech_chime,
};
use tokio::sync::mpsc;

use crate::events::{AppEvent, DownloadEvent, EventBus, VoiceAssistantEvent};
use crate::state::App;

pub const TOOL_TRANSCRIBE_AUDIO: &str = "transcribe_audio";
pub const TOOL_READ_MEETING_TRANSCRIPT: &str = "read_meeting_transcript";
pub const TOOL_SEARCH_MEETINGS: &str = "search_meetings";

const MAX_TOOL_TRANSCRIPT_CHARS: usize = 24_000;
const MAX_VOCAB_TERMS_PER_SCOPE: usize = 200;
const MAX_VOCAB_IMPORT_BYTES: u64 = 1024 * 1024;
const MAX_MEETING_SEARCH_FILE_BYTES: u64 = 8 * 1024 * 1024;

fn default_true() -> bool {
    true
}

fn default_auto() -> String {
    "auto".to_string()
}

/// Bucket separating custom vocabulary terms by workflow so technical coding jargon (`PR`, `Git`,
/// `SwiftUI`) doesn't bias Office/document dictation and vice versa, while `Shared` always applies.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VocabularyScope {
    #[default]
    Shared,
    Coding,
    Office,
}

impl VocabularyScope {
    pub const ALL: &'static [Self] = &[Self::Shared, Self::Coding, Self::Office];

    pub fn label(self) -> &'static str {
        match self {
            Self::Shared => "Shared (All)",
            Self::Coding => "Coding",
            Self::Office => "Office",
        }
    }

    pub fn from_project_kind(kind: ProjectKind) -> Self {
        match kind {
            ProjectKind::Develop => Self::Coding,
            ProjectKind::Office => Self::Office,
        }
    }
}

/// Multi-scope JSON export/import bundle for custom vocabulary.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VocabularyBundle {
    #[serde(default)]
    pub shared: Vec<String>,
    #[serde(default)]
    pub coding: Vec<String>,
    #[serde(default)]
    pub office: Vec<String>,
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
    /// When `true`, also save a 16 kHz `.wav` recording alongside the `.md` transcript
    /// (stereo dual-channel for `Mic + System`, mono for `Mic only`).
    #[serde(default = "default_true")]
    pub keep_raw_audio: bool,
    /// Apply pure-Rust acoustic echo cancellation (NLMS) during `Mic + System` recordings.
    #[serde(default = "default_true")]
    pub enable_aec: bool,
    /// Opt-in desktop notification when a video/audio call app becomes active (never auto-records).
    #[serde(default)]
    pub notify_on_call_detected: bool,
    /// Enable pure-Rust acoustic speaker diarization to distinguish multiple voices (`Speaker 1`,
    /// `Speaker 2`, ... on single-track audio, or `Other 1`, `Other 2`, ... on multi-person remote
    /// tracks while preserving `You` on the microphone channel).
    #[serde(default = "default_true")]
    pub enable_diarization: bool,
    /// Optional upper bound on detected speakers per track (`None` = automatic up to 6).
    #[serde(default)]
    pub max_speakers: Option<u8>,
    /// Shared custom vocabulary always applied to both coding and office transcription/dictation
    /// (e.g. your name, teammate names, company name).
    #[serde(default)]
    pub custom_vocabulary: Vec<String>,
    /// Coding-only custom vocabulary applied in Develop/Build projects & coding dictation
    /// (e.g. `PR`, `Git`, `SwiftUI`, `GPUI`, `Tokio`).
    #[serde(default)]
    pub coding_vocabulary: Vec<String>,
    /// Office-only custom vocabulary applied in Office/Desk projects & document/meeting work
    /// (e.g. client names, domain acronyms, business terms).
    #[serde(default)]
    pub office_vocabulary: Vec<String>,
}

impl SpeechSettings {
    pub fn vocabulary_for_scope(&self, scope: VocabularyScope) -> &[String] {
        match scope {
            VocabularyScope::Shared => &self.custom_vocabulary,
            VocabularyScope::Coding => &self.coding_vocabulary,
            VocabularyScope::Office => &self.office_vocabulary,
        }
    }

    pub fn vocabulary_for_scope_mut(&mut self, scope: VocabularyScope) -> &mut Vec<String> {
        match scope {
            VocabularyScope::Shared => &mut self.custom_vocabulary,
            VocabularyScope::Coding => &mut self.coding_vocabulary,
            VocabularyScope::Office => &mut self.office_vocabulary,
        }
    }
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
            enable_aec: true,
            notify_on_call_detected: false,
            enable_diarization: true,
            max_speakers: None,
            custom_vocabulary: Vec::new(),
            coding_vocabulary: Vec::new(),
            office_vocabulary: Vec::new(),
        }
    }
}

/// Structured meeting summary templates selectable in Desk mode (inspired by Anarlog).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MeetingSummaryTemplate {
    #[default]
    Standard,
    OneOnOne,
    Standup,
    CustomerCall,
    TechnicalReview,
    ExecutiveBrief,
}

impl MeetingSummaryTemplate {
    pub const ALL: &'static [Self] = &[
        Self::Standard,
        Self::OneOnOne,
        Self::Standup,
        Self::CustomerCall,
        Self::TechnicalReview,
        Self::ExecutiveBrief,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Standard => "Standard notes",
            Self::OneOnOne => "1:1 check-in",
            Self::Standup => "Daily standup",
            Self::CustomerCall => "Customer / Discovery",
            Self::TechnicalReview => "Technical / Architecture",
            Self::ExecutiveBrief => "Executive brief",
        }
    }

    pub fn short_label(self) -> &'static str {
        match self {
            Self::Standard => "Standard",
            Self::OneOnOne => "1:1",
            Self::Standup => "Standup",
            Self::CustomerCall => "Customer",
            Self::TechnicalReview => "Tech review",
            Self::ExecutiveBrief => "Exec brief",
        }
    }

    pub fn prompt_instructions(self) -> &'static str {
        match self {
            Self::Standard => {
                "Structure the summary with: ### Key Takeaways, ### Decisions Made, \
                 ### Action Items (owner + due date when mentioned), and ### Open Questions."
            }
            Self::OneOnOne => {
                "Structure this 1:1 summary with: ### Wins & Progress, ### Blockers & Support Needed, \
                 ### Feedback & Growth Topics, and ### Commitments Before Next 1:1."
            }
            Self::Standup => {
                "Structure this standup concisely by person or workstream: ### Completed, \
                 ### In Progress / Today, ### Blockers, and ### Follow-ups."
            }
            Self::CustomerCall => {
                "Structure this customer call summary with: ### Customer Context & Goals, \
                 ### Pain Points & Requirements, ### Objections / Risks, and ### Next Steps & Owners."
            }
            Self::TechnicalReview => {
                "Structure this technical review with: ### Architecture & Design Decisions, \
                 ### Trade-offs & Risks, ### Benchmarks / Constraints Mentioned, and ### Engineering Action Items."
            }
            Self::ExecutiveBrief => {
                "Produce a crisp half-page executive brief: ### Bottom Line (2-3 sentences), \
                 ### Strategic Decisions, ### Risks & Dependencies, and ### Immediate Next Actions."
            }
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
    pub paused: bool,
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
    pub summary: String,
    pub lines: Vec<ParsedTranscriptLine>,
}

/// Summary of an audio file discovered in a project folder (ready to transcribe).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectAudioFile {
    pub rel_path: String,
    pub path: PathBuf,
    pub size_bytes: u64,
}

/// One matching excerpt snippet from a project-locked full-text meeting search.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MeetingSearchSnippet {
    /// `"Title"`, `"Summary"`, `"Notes"`, or `"Transcript"`.
    pub section: String,
    pub timestamp_label: Option<String>,
    pub start_secs: Option<f32>,
    pub speaker: Option<String>,
    pub line: String,
}

/// Ranked full-text search hit confined strictly to `<project_root>/meetings/`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MeetingSearchHit {
    pub filename: String,
    pub title: String,
    pub path: PathBuf,
    pub audio_path: Option<PathBuf>,
    pub duration_label: Option<String>,
    pub modified_unix: u64,
    pub total_matches: usize,
    pub snippets: Vec<MeetingSearchSnippet>,
}

struct LiveMeetingRuntime {
    id: String,
    project_id: String,
    project_root: PathBuf,
    started_at_unix: u64,
    paused_started_at: Option<u64>,
    accumulated_paused_secs: u64,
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
    paused: Arc<AtomicBool>,
    discard_on_stop: Arc<AtomicBool>,
    _awake: Option<Awake>,
    finalizing: bool,
}

struct LiveMeetingShared {
    title: String,
    segments: Vec<TranscriptSegment>,
    notes: String,
    write_lock: Arc<Mutex<()>>,
}

static TRANSCRIBE_JOB_SEQ: AtomicU64 = AtomicU64::new(1);

struct TranscribingJob {
    id: u64,
    label: String,
    progress: f32,
    cancel: Arc<AtomicBool>,
}

struct DictationRuntime {
    capture: Option<LiveCapture>,
    meters: Arc<CaptureMeters>,
    samples: Arc<Mutex<Vec<f32>>>,
    collector: Option<tokio::task::JoinHandle<()>>,
}

struct VoiceAssistantRuntime {
    capture: Option<LiveCapture>,
    meters: Arc<CaptureMeters>,
    stop_flag: Arc<AtomicBool>,
    hearing_speech: Arc<AtomicBool>,
    model_name: String,
    worker: Option<tokio::task::JoinHandle<()>>,
}

/// Manages local speech models (Whisper + Parakeet V3 + bundled Silero VAD), external Handy
/// discovery, file transcription, quick composer voice dictation, live meeting recording,
/// and hands-free Voice Live listening.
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
    meeting_starting: AtomicBool,
    dictation_starting: AtomicBool,
    dictation: Mutex<Option<DictationRuntime>>,
    voice_assistant_starting: AtomicBool,
    voice_assistant: Mutex<Option<VoiceAssistantRuntime>>,
    /// Epoch-millis deadline while an earcon chime is playing so the live mic ignores our own chime.
    chime_mute_until_ms: Arc<AtomicU64>,
    /// `true` while the app itself is playing audio through the speakers (Read Aloud / voice-memo
    /// playback) so Voice Live never transcribes its own output.
    speaker_active: Arc<AtomicBool>,
    last_completed: Mutex<Option<ActiveMeetingSnapshot>>,
    /// Serializes post-meeting markdown finalization against concurrent `delete_meeting` calls so
    /// a deleted meeting is never resurrected on disk or in `last_completed`.
    meeting_io_lock: Arc<Mutex<()>>,
    transcribing: Arc<Mutex<Option<TranscribingJob>>>,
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
            meeting_starting: AtomicBool::new(false),
            dictation_starting: AtomicBool::new(false),
            dictation: Mutex::new(None),
            voice_assistant_starting: AtomicBool::new(false),
            voice_assistant: Mutex::new(None),
            chime_mute_until_ms: Arc::new(AtomicU64::new(0)),
            speaker_active: Arc::new(AtomicBool::new(false)),
            last_completed: Mutex::new(None),
            meeting_io_lock: Arc::new(Mutex::new(())),
            transcribing: Arc::new(Mutex::new(None)),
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
        let was_playing = self.player.is_playing();
        self.player.pause();
        if was_playing {
            self.bus.emit(AppEvent::Speech);
        }
    }

    pub fn stop_audio(&self) {
        let had_track = self.player.state().is_some();
        self.player.stop();
        if had_track {
            self.bus.emit(AppEvent::Speech);
        }
    }

    /// Stops any active live recording, inline audio playback, or cached completion belonging to
    /// `project_id` / `project_root` (e.g., when a project is deleted).
    pub fn stop_for_project(&self, project_id: &str, project_root: Option<&Path>) {
        let mut changed = false;
        let stopped_capture = {
            let mut guard = self.live_meeting.lock().unwrap_or_else(|e| e.into_inner());
            if guard.as_ref().is_some_and(|rt| rt.project_id == project_id)
                && let Some(mut rt) = guard.take()
            {
                rt.discard_on_stop.store(true, Ordering::Relaxed);
                changed = true;
                rt.capture.take()
            } else {
                None
            }
        };
        if let Some(cap) = stopped_capture {
            cap.stop();
        }
        {
            let mut last = self.last_completed.lock().unwrap_or_else(|e| e.into_inner());
            if last.as_ref().is_some_and(|s| s.project_id == project_id) {
                *last = None;
                changed = true;
            }
        }
        if let Some(root) = project_root
            && let Some(st) = self.player.state()
            && let Ok(canon_root) = std::fs::canonicalize(root)
            && std::fs::canonicalize(&st.path)
                .map(|p| p.starts_with(&canon_root))
                .unwrap_or_else(|_| st.path.starts_with(root))
        {
            self.player.stop();
            changed = true;
        }
        if changed {
            self.bus.emit(AppEvent::Speech);
        }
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

    pub fn playback_rate(&self) -> f32 {
        self.player.playback_rate()
    }

    pub fn set_playback_rate(&self, rate: f32) -> f32 {
        let clamped = self.player.set_playback_rate(rate);
        self.bus.emit(AppEvent::Speech);
        clamped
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
            let mut s = self.settings.lock().unwrap_or_else(|e| e.into_inner());
            mutate(&mut s);
            s.custom_vocabulary = normalize_vocabulary_terms(&s.custom_vocabulary);
            s.coding_vocabulary = normalize_vocabulary_terms(&s.coding_vocabulary);
            s.office_vocabulary = normalize_vocabulary_terms(&s.office_vocabulary);
            s.max_speakers = s.max_speakers.map(|n| n.clamp(2, 12));
            s.clone()
        };
        write_private(
            &self.paths.speech_state(),
            serde_json::to_string_pretty(&updated)?.as_bytes(),
        )?;
        self.bus.emit(AppEvent::Speech);
        Ok(updated)
    }

    /// Parses one or more terms (comma/newline/semicolon separated) and appends them into `scope`.
    pub fn add_vocabulary_terms(
        &self,
        scope: VocabularyScope,
        raw: &str,
    ) -> anyhow::Result<Vec<String>> {
        let incoming = parse_flat_vocabulary(raw);
        if incoming.is_empty() {
            return Ok(self.settings().vocabulary_for_scope(scope).to_vec());
        }
        let updated = self.update_settings(|s| {
            s.vocabulary_for_scope_mut(scope).extend(incoming);
        })?;
        Ok(updated.vocabulary_for_scope(scope).to_vec())
    }

    /// Removes one term (case-insensitive) from `scope`.
    pub fn remove_vocabulary_term(
        &self,
        scope: VocabularyScope,
        term: &str,
    ) -> anyhow::Result<Vec<String>> {
        let needle = term.trim();
        let updated = self.update_settings(|s| {
            s.vocabulary_for_scope_mut(scope)
                .retain(|t| !t.eq_ignore_ascii_case(needle));
        })?;
        Ok(updated.vocabulary_for_scope(scope).to_vec())
    }

    /// Clears all saved vocabulary terms in `scope`.
    pub fn clear_vocabulary(&self, scope: VocabularyScope) -> anyhow::Result<()> {
        self.update_settings(|s| {
            s.vocabulary_for_scope_mut(scope).clear();
        })?;
        Ok(())
    }

    /// Imports custom vocabulary from a local `.json`, `.csv`, `.tsv`, or `.txt` file.
    ///
    /// If the file is a multi-scope JSON bundle (`{ "shared": [...], "coding": [...], "office": [...] }`),
    /// all present buckets are imported at once. Otherwise, flat terms are imported into `target_scope`.
    /// Returns `(added_count, total_in_affected_scopes)`.
    pub fn import_vocabulary_file(
        &self,
        path: &Path,
        target_scope: VocabularyScope,
        replace: bool,
    ) -> anyhow::Result<(usize, usize)> {
        let meta = std::fs::symlink_metadata(path)
            .with_context(|| format!("inspecting vocabulary file {}", path.display()))?;
        if meta.file_type().is_symlink() || !meta.is_file() {
            bail!("Refusing to import symlinked or non-regular vocabulary file.");
        }
        if meta.len() > MAX_VOCAB_IMPORT_BYTES {
            bail!("Vocabulary file exceeds the 1 MiB safety size limit.");
        }
        let raw = std::fs::read_to_string(path)
            .with_context(|| format!("reading vocabulary file {}", path.display()))?;
        match parse_vocabulary_import(&raw)? {
            ParsedVocabularyImport::Bundle(bundle) => {
                let prev = self.settings();
                let prev_total = if replace {
                    0
                } else {
                    prev.custom_vocabulary.len()
                        + prev.coding_vocabulary.len()
                        + prev.office_vocabulary.len()
                };
                let updated = self.update_settings(|s| {
                    if replace {
                        s.custom_vocabulary = bundle.shared;
                        s.coding_vocabulary = bundle.coding;
                        s.office_vocabulary = bundle.office;
                    } else {
                        s.custom_vocabulary.extend(bundle.shared);
                        s.coding_vocabulary.extend(bundle.coding);
                        s.office_vocabulary.extend(bundle.office);
                    }
                })?;
                let total = updated.custom_vocabulary.len()
                    + updated.coding_vocabulary.len()
                    + updated.office_vocabulary.len();
                Ok((total.saturating_sub(prev_total), total))
            }
            ParsedVocabularyImport::Flat(terms) => {
                if terms.is_empty() {
                    bail!("No valid vocabulary terms were found in {}.", path.display());
                }
                let prev_len = if replace {
                    0
                } else {
                    self.settings().vocabulary_for_scope(target_scope).len()
                };
                let updated = self.update_settings(|s| {
                    let bucket = s.vocabulary_for_scope_mut(target_scope);
                    if replace {
                        *bucket = terms;
                    } else {
                        bucket.extend(terms);
                    }
                })?;
                let total = updated.vocabulary_for_scope(target_scope).len();
                Ok((total.saturating_sub(prev_len), total))
            }
        }
    }

    /// Exports one vocabulary scope (`.json` array or plain-text `.txt` one per line) or all three
    /// scopes as a multi-scope JSON bundle when `scope` is `None`. Returns the number of exported terms.
    pub fn export_vocabulary_file(
        &self,
        path: &Path,
        scope: Option<VocabularyScope>,
    ) -> anyhow::Result<usize> {
        let s = self.settings();
        let (body, count) = match scope {
            None => {
                let bundle = VocabularyBundle {
                    shared: s.custom_vocabulary,
                    coding: s.coding_vocabulary,
                    office: s.office_vocabulary,
                };
                let n = bundle.shared.len() + bundle.coding.len() + bundle.office.len();
                (export_vocabulary_bundle_json(&bundle), n)
            }
            Some(sc) => {
                let terms = s.vocabulary_for_scope(sc);
                let is_json = path
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case("json"));
                let txt = if is_json {
                    export_vocabulary_json(terms)
                } else {
                    export_vocabulary_txt(terms)
                };
                (txt, terms.len())
            }
        };
        atomic_write_text(path, &body)
            .with_context(|| format!("writing vocabulary file {}", path.display()))?;
        Ok(count)
    }

    /// Merges the active vocabulary (`Shared` + optional `Coding` or `Office` bucket) with optional
    /// per-meeting context (title + notes) for speech prompting & vocabulary biasing.
    pub fn compose_context_hint(
        &self,
        scope: Option<VocabularyScope>,
        extra: Option<&str>,
    ) -> Option<String> {
        let s = self.settings();
        let mut combined: Vec<String> = Vec::new();
        combined.extend(s.custom_vocabulary.iter().cloned());
        match scope {
            Some(VocabularyScope::Coding) => combined.extend(s.coding_vocabulary.iter().cloned()),
            Some(VocabularyScope::Office) => combined.extend(s.office_vocabulary.iter().cloned()),
            Some(VocabularyScope::Shared) | None => {}
        }
        let vocab = normalize_vocabulary_terms(&combined);
        let mut parts: Vec<String> = Vec::new();
        if !vocab.is_empty() {
            parts.push(vocab.join(", "));
        }
        if let Some(ex) = extra.map(str::trim).filter(|s| !s.is_empty()) {
            parts.push(ex.to_string());
        }
        if parts.is_empty() {
            None
        } else {
            Some(parts.join("\n"))
        }
    }

    /// Pure in-memory lookup (safe to call inside UI `render()` with zero disk I/O).
    pub fn model_location(&self, model_id: &str) -> Option<ResolvedSpeechModel> {
        if self.managed_installed.lock().unwrap().contains(model_id)
            && let Some(spec) = find_model(model_id)
        {
            return Some(ResolvedSpeechModel {
                load_path: spec.managed_load_path(&self.models_dir()),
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
                return Some(SpeechModelLoadTarget {
                    id: spec.id.to_string(),
                    name: spec.name.to_string(),
                    backend: spec.backend,
                    load_path: spec.managed_load_path(&self.models_dir()),
                    is_fp32: false,
                    is_int4: false,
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
        self.transcribing
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|j| j.label.clone())
    }

    /// Returns `(label, progress_0_to_1)` for any active file transcription or re-transcription.
    pub fn transcribing_progress(&self) -> Option<(String, f32)> {
        self.transcribing
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|j| (j.label.clone(), j.progress))
    }

    /// Signals cooperative cancellation for an in-flight file transcription / re-transcription.
    pub fn cancel_transcription(&self) {
        let cancelled = {
            let guard = self.transcribing.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(job) = guard.as_ref() {
                job.cancel.store(true, Ordering::Relaxed);
                true
            } else {
                false
            }
        };
        if cancelled {
            self.bus.emit(AppEvent::Speech);
        }
    }

    /// Starts downloading a curated speech model (Silero VAD v4 is already bundled in-app).
    pub fn start_download(&self, app: &Arc<App>, model_id: &str) -> anyhow::Result<String> {
        let spec = find_model(model_id)
            .ok_or_else(|| anyhow::anyhow!("Unknown speech model '{model_id}'"))?;
        let dl_id = format!("speech:{model_id}");
        let cancel = {
            let mut active = app.downloads.lock().unwrap();
            if active.contains_key(&dl_id) {
                return Ok(dl_id);
            }
            let flag = Arc::new(AtomicBool::new(false));
            active.insert(dl_id.clone(), flag.clone());
            flag
        };

        let models_dir = self.models_dir();
        let bus = self.bus.clone();
        let app_clone = Arc::clone(app);
        let dl_id_task = dl_id.clone();

        tokio::spawn(async move {
            struct SpeechDownloadCleanup {
                app: Arc<App>,
                dl_id: String,
            }
            impl Drop for SpeechDownloadCleanup {
                fn drop(&mut self) {
                    self.app.clear_external_download(&self.dl_id);
                }
            }
            let _awake = Awake::hold();
            let _cleanup = SpeechDownloadCleanup {
                app: Arc::clone(&app_clone),
                dl_id: dl_id_task.clone(),
            };

            let hf_token = secrets::hf_token();
            let dl_name = spec.name.to_string();
            let last_emit = Mutex::new(
                std::time::Instant::now()
                    .checked_sub(std::time::Duration::from_millis(250))
                    .unwrap_or_else(std::time::Instant::now),
            );
            let emit_progress = |done: u64, total: u64, finished: bool, error: Option<String>| {
                if !finished && error.is_none() {
                    let mut last = last_emit.lock().unwrap_or_else(|e| e.into_inner());
                    if last.elapsed() < std::time::Duration::from_millis(250) {
                        return;
                    }
                    *last = std::time::Instant::now();
                }
                let ev = DownloadEvent {
                    id: dl_id_task.clone(),
                    name: dl_name.clone(),
                    needs: Some(spec.approx_ram_bytes),
                    done,
                    total: total.max(done).max(1),
                    finished,
                    error,
                    paused: false,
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
                    let app_rescan = app_clone.clone();
                    let _ = tokio::task::spawn_blocking(move || app_rescan.speech.rescan_models()).await;
                    if spec.id != SILERO_VAD_ID {
                        let _ = app_clone.speech.update_settings(|s| {
                            if s.active_model_id.is_none() {
                                s.active_model_id = Some(spec.id.to_string());
                            }
                        });
                    }
                    emit_progress(spec.approx_bytes, spec.approx_bytes, true, None);
                    bus.emit(AppEvent::Speech);
                }
                Err(err) => {
                    emit_progress(0, spec.approx_bytes, false, Some(format!("{err:#}")));
                    bus.emit(AppEvent::Speech);
                }
            }
        });

        Ok(dl_id)
    }

    /// Deletes a managed speech model from disk and unloads it if currently cached.
    pub async fn delete_model(&self, model_id: &str) -> anyhow::Result<()> {
        if self.meeting_starting.load(Ordering::Acquire) || self.is_recording() {
            bail!("Stop the active meeting recording before deleting a speech model.");
        }
        let spec = find_model(model_id)
            .ok_or_else(|| anyhow::anyhow!("Unknown speech model '{model_id}'"))?;
        {
            let mut guard = self.loaded_model.lock().await;
            if guard.as_ref().map(|m| m.id.as_str()) == Some(model_id) {
                *guard = None;
            }
        }
        let models_dir = self.models_dir();
        tokio::task::spawn_blocking(move || delete_speech_files(spec, &models_dir))
            .await
            .context("speech model deletion task panicked")??;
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
        if self.meeting_starting.load(Ordering::Acquire) || self.is_recording() {
            return;
        }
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
        self.transcribe_audio_file_for_scope(
            audio_path,
            language_override,
            save_in_project_root,
            Some(VocabularyScope::Office),
        )
        .await
    }

    /// Like [`Self::transcribe_audio_file`], selecting which custom vocabulary scope (`Coding` vs
    /// `Office`) is merged with `Shared` terms during transcription.
    pub async fn transcribe_audio_file_for_scope(
        &self,
        audio_path: &Path,
        language_override: Option<&str>,
        save_in_project_root: Option<&Path>,
        vocab_scope: Option<VocabularyScope>,
    ) -> anyhow::Result<(FileTranscription, Option<PathBuf>)> {
        self.transcribe_audio_file_with_context(
            audio_path,
            language_override,
            save_in_project_root,
            vocab_scope,
            None,
            false,
            None,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn transcribe_audio_file_with_context(
        &self,
        audio_path: &Path,
        language_override: Option<&str>,
        save_in_project_root: Option<&Path>,
        vocab_scope: Option<VocabularyScope>,
        context_hint: Option<String>,
        prefer_stereo_speakers: bool,
        external_cancel: Option<Arc<AtomicBool>>,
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
        let job_id = TRANSCRIBE_JOB_SEQ.fetch_add(1, Ordering::Relaxed);
        let cancel_flag = external_cancel.unwrap_or_else(|| Arc::new(AtomicBool::new(false)));
        struct TranscribingGuard<'a> {
            slot: &'a Arc<Mutex<Option<TranscribingJob>>>,
            bus: &'a EventBus,
            job_id: u64,
        }
        impl Drop for TranscribingGuard<'_> {
            fn drop(&mut self) {
                let mut guard = self.slot.lock().unwrap_or_else(|e| e.into_inner());
                if guard.as_ref().is_some_and(|j| j.id == self.job_id) {
                    *guard = None;
                }
                drop(guard);
                self.bus.emit(AppEvent::Speech);
            }
        }
        {
            let mut guard = self.transcribing.lock().unwrap_or_else(|e| e.into_inner());
            if guard.is_none() {
                *guard = Some(TranscribingJob {
                    id: job_id,
                    label: label.clone(),
                    progress: 0.0,
                    cancel: cancel_flag.clone(),
                });
            }
        }
        self.bus.emit(AppEvent::Speech);
        let _transcribing_guard = TranscribingGuard {
            slot: &self.transcribing,
            bus: &self.bus,
            job_id,
        };

        let models_dir = self.models_dir();
        let loaded_arc = self.loaded_model.clone();
        let audio_owned = audio_path.to_path_buf();
        let transcribing_slot = self.transcribing.clone();
        let progress_bus = self.bus.clone();
        let worker_cancel = cancel_flag.clone();
        let merged_context_hint = self.compose_context_hint(vocab_scope, context_hint.as_deref());
        let enable_diarization = settings.enable_diarization;
        let max_speakers = settings.max_speakers.map(usize::from);
        let cfg = TranscriptionConfig {
            language: lang.clone(),
            use_vad: settings.use_vad,
            context_hint: merged_context_hint,
            ..Default::default()
        };

        let transcribe_res = tokio::task::spawn_blocking(move || -> anyhow::Result<FileTranscription> {
            let mut last_emitted = -1.0f32;
            let mut report_progress = |p: f32| {
                let clamped = p.clamp(0.0, 1.0);
                if (clamped - last_emitted).abs() >= 0.02 || clamped >= 0.99 {
                    last_emitted = clamped;
                    if let Some(job) = transcribing_slot
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .as_mut()
                        .filter(|j| j.id == job_id)
                    {
                        job.progress = clamped;
                    }
                    progress_bus.emit(AppEvent::Speech);
                }
            };

            let mut guard = loaded_arc.blocking_lock();
            let needs_load = guard.as_ref().map(|m| m.id != target.id).unwrap_or(true);
            if needs_load {
                *guard = None;
                let loaded = LoadedSpeechModel::load_target(&target)?;
                *guard = Some(loaded);
            }
            let model = guard.as_mut().unwrap();

            // In-app dual-channel `Mic + System` recordings are saved as 2-channel WAVs
            // (Left = You, Right = Other). Re-transcribe each channel separately so speaker
            // labels are preserved instead of collapsing to mono.
            if prefer_stereo_speakers
                && let Ok(Some(stereo)) = decode_wav_stereo_16k(&audio_owned)
            {
                report_progress(0.05);
                let (left_text, left_segs, vad_used) = model.transcribe_samples_with_progress(
                    &stereo.left_16k,
                    &models_dir,
                    &cfg,
                    SpeakerChannel::You,
                    Some(&worker_cancel),
                    |p| report_progress(0.05 + p * 0.46),
                )?;
                let (right_text, mut right_segs, _) = model.transcribe_samples_with_progress(
                    &stereo.right_16k,
                    &models_dir,
                    &cfg,
                    SpeakerChannel::Other,
                    Some(&worker_cancel),
                    |p| report_progress(0.51 + p * 0.45),
                )?;
                let mut speaker_count = None;
                if enable_diarization && right_segs.len() >= 2 {
                    let d_cfg = DiarizationConfig {
                        max_speakers,
                        label_prefix: "Other".to_string(),
                        preserve_single_speaker: true,
                        ..Default::default()
                    };
                    let summary = diarize_segments(
                        &stereo.right_16k,
                        &mut right_segs,
                        Some(SpeakerChannel::Other),
                        &d_cfg,
                    );
                    if summary.speaker_count > 1 {
                        let mic_present = usize::from(!left_segs.is_empty());
                        speaker_count = Some(summary.speaker_count + mic_present);
                    }
                }
                let mut segments = left_segs;
                segments.extend(right_segs);
                segments.sort_by(|a, b| a.start_secs.total_cmp(&b.start_secs));
                let text = if !segments.is_empty() {
                    segments
                        .iter()
                        .map(|s| s.text.as_str())
                        .collect::<Vec<_>>()
                        .join(" ")
                } else {
                    [left_text.as_str(), right_text.as_str()]
                        .into_iter()
                        .filter(|s| !s.is_empty())
                        .collect::<Vec<_>>()
                        .join(" ")
                };
                report_progress(1.0);
                return Ok(FileTranscription {
                    model_id: model.id.clone(),
                    model_name: model.name.clone(),
                    language: cfg.language.clone(),
                    duration_secs: stereo.duration_secs,
                    vad_used,
                    speaker_count,
                    text,
                    segments,
                });
            }

            let file_diarize = enable_diarization.then(|| DiarizationConfig {
                max_speakers,
                label_prefix: "Speaker".to_string(),
                preserve_single_speaker: true,
                ..Default::default()
            });
            model.transcribe_file_with_diarization(
                &audio_owned,
                &models_dir,
                &cfg,
                file_diarize.as_ref(),
                Some(&worker_cancel),
                report_progress,
            )
        })
        .await
        .context("transcription worker panicked")?;

        let mut transcription = transcribe_res?;
        // Diarization has labeled each segment, so same-speaker sentences can now be grouped.
        merge_into_paragraphs(&mut transcription.segments);

        let saved_path = if let Some(project_root) = save_in_project_root {
            let _ = ensure_git_exclude_meetings(project_root);
            let meetings_dir = ensure_meetings_dir(project_root, true)?;
            let stem = audio_path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("recording");
            let slug = slugify_filename(stem);
            let stamp = timestamp_file_prefix();
            let out_path = meetings_dir.join(format!("{stamp}-{slug}.md"));
            let md = render_file_transcript_markdown(audio_path, Some(project_root), &transcription);
            atomic_write_text(&out_path, &md)
                .with_context(|| format!("writing transcript {}", out_path.display()))?;
            Some(out_path)
        } else {
            None
        };

        drop(_transcribing_guard);
        Ok((transcription, saved_path))
    }

    /// Re-transcribes an existing meeting's paired audio file with the currently active local
    /// model & language, preserving the meeting title, user notes, summary, extra sections, and
    /// header metadata inside `transcript_path`. When the paired recording is a dual-channel
    /// stereo WAV inside `meetings/`, Left (`You`) and Right (`Other`) speaker attribution is
    /// preserved.
    pub async fn retranscribe_meeting(
        &self,
        project_root: &Path,
        transcript_path: &Path,
        audio_path: &Path,
        language_override: Option<&str>,
    ) -> anyhow::Result<FileTranscription> {
        self.retranscribe_meeting_for_scope(
            project_root,
            transcript_path,
            audio_path,
            language_override,
            Some(VocabularyScope::Office),
        )
        .await
    }

    pub async fn retranscribe_meeting_for_scope(
        &self,
        project_root: &Path,
        transcript_path: &Path,
        audio_path: &Path,
        language_override: Option<&str>,
        vocab_scope: Option<VocabularyScope>,
    ) -> anyhow::Result<FileTranscription> {
        let (_, canon_transcript) = validate_meeting_transcript_path(project_root, transcript_path)?;
        let canon_audio = validate_project_audio_path(project_root, audio_path)?;
        {
            let guard = self.live_meeting.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(rt) = guard.as_ref()
                && paths_match_canon(&rt.transcript_path, &canon_transcript)
            {
                bail!("Stop the active meeting recording before re-transcribing it.");
            }
        }

        let existing = read_meeting_detail(&canon_transcript, project_root).ok();
        let context_hint = existing
            .as_ref()
            .and_then(|d| build_meeting_context_hint(&d.title, &d.notes));
        let prefer_stereo = canon_audio.parent() == canon_transcript.parent();
        let (transcription, _) = self
            .transcribe_audio_file_with_context(
                &canon_audio,
                language_override,
                None,
                vocab_scope,
                context_hint,
                prefer_stereo,
                None,
            )
            .await?;

        // Re-verify the meeting was not deleted while transcription ran, and re-read latest
        // title/notes/summary/metadata/extra sections so concurrent edits are never clobbered.
        if !canon_transcript.is_file() {
            bail!("Meeting transcript was deleted while re-transcription was running.");
        }
        let latest_content = std::fs::read_to_string(&canon_transcript)
            .with_context(|| format!("reading transcript {}", canon_transcript.display()))?;
        let parsed = parse_editable_meeting_parts(&canon_transcript, &latest_content);

        let canon_root = std::fs::canonicalize(project_root).unwrap_or_else(|_| project_root.to_path_buf());
        let audio_rel = canon_audio
            .strip_prefix(&canon_root)
            .unwrap_or(&canon_audio)
            .to_string_lossy()
            .to_string();

        // Preserve extra header lines like `- **Capture:** ...` while updating transcription fields.
        let mut header_meta: Vec<String> = parsed
            .header_meta
            .into_iter()
            .filter(|line| {
                let t = line.trim();
                !t.starts_with("- **Audio:**")
                    && !t.starts_with("- **Source:**")
                    && !t.starts_with("- **Duration:**")
                    && !t.starts_with("- **Model:**")
                    && !t.starts_with("- **Language:**")
                    && !t.starts_with("- **VAD:**")
                    && !t.starts_with("- **Diarization:**")
            })
            .collect();
        header_meta.push(format!("- **Audio:** `{audio_rel}`"));
        header_meta.push(format!("- **Duration:** {}", format_timestamp(transcription.duration_secs)));
        header_meta.push(format!("- **Model:** {}", transcription.model_name));
        header_meta.push(format!("- **Language:** {}", language_label(&transcription.language)));
        header_meta.push(format!("- **VAD:** {}", transcription.vad_used));
        if let Some(n) = transcription.speaker_count
            && n > 1
        {
            header_meta.push(format!("- **Diarization:** {n} speakers detected"));
        }

        let mut transcript_section = vec!["## Transcript".to_string(), String::new()];
        if transcription.segments.is_empty() {
            transcript_section.push(transcription.text.clone());
        } else {
            for seg in &transcription.segments {
                if seg.speaker_label.is_some()
                    || matches!(seg.speaker, SpeakerChannel::You | SpeakerChannel::Other)
                {
                    transcript_section.push(format!(
                        "- **[{}] {}:** {}",
                        seg.timestamp_label(),
                        seg.display_speaker(),
                        seg.text
                    ));
                } else {
                    transcript_section
                        .push(format!("- **[{}]** {}", seg.timestamp_label(), seg.text));
                }
            }
        }
        let out = render_editable_meeting_parts(&EditableMeetingParts {
            title: parsed.title,
            header_meta,
            summary: parsed.summary,
            notes: parsed.notes,
            transcript_section,
            saw_transcript_heading: true,
            other_sections: parsed.other_sections,
        });
        atomic_write_text(&canon_transcript, &out)
            .with_context(|| format!("updating transcript {}", canon_transcript.display()))?;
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
        self.start_meeting_for_scope(
            project_id,
            project_root,
            title,
            source_override,
            language_override,
            Some(VocabularyScope::Office),
        )
        .await
    }

    pub async fn start_meeting_for_scope(
        &self,
        project_id: &str,
        project_root: &Path,
        title: Option<&str>,
        source_override: Option<CaptureSource>,
        language_override: Option<&str>,
        vocab_scope: Option<VocabularyScope>,
    ) -> anyhow::Result<ActiveMeetingSnapshot> {
        self.pause_audio();
        if self
            .meeting_starting
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            bail!("A meeting recording is already starting.");
        }
        struct StartGuard<'a>(&'a AtomicBool);
        impl Drop for StartGuard<'_> {
            fn drop(&mut self) {
                self.0.store(false, Ordering::Release);
            }
        }
        let _start_guard = StartGuard(&self.meeting_starting);

        if self.live_meeting.lock().unwrap_or_else(|e| e.into_inner()).is_some() {
            bail!("A meeting recording is already in progress. Stop it before starting a new one.");
        }
        if self.dictation_starting.load(Ordering::Acquire)
            || self.dictation.lock().unwrap_or_else(|e| e.into_inner()).is_some()
        {
            bail!("Stop active voice dictation before starting a meeting recording.");
        }
        // Automatically stop hands-free Voice Live so the meeting recorder owns the mic cleanly.
        if self.is_voice_assistant_active() {
            self.stop_voice_assistant();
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
        let meetings_dir = ensure_meetings_dir(project_root, true)?;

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
        if self.dictation_starting.load(Ordering::Acquire)
            || self.dictation.lock().unwrap_or_else(|e| e.into_inner()).is_some()
        {
            bail!("Stop active voice dictation before starting a meeting recording.");
        }
        // Automatically stop hands-free Voice Live so the meeting recorder owns the mic cleanly.
        if self.is_voice_assistant_active() {
            self.stop_voice_assistant();
        }
        let capture = LiveCapture::start(source, settings.mic_device.as_deref(), tx)?;
        let effective_source = capture.effective_source();
        let meters = capture.meters();
        let warning = capture.warning.clone();

        let write_lock = Arc::new(Mutex::new(()));
        let shared = Arc::new(Mutex::new(LiveMeetingShared {
            title: title_str.clone(),
            segments: Vec::new(),
            notes: String::new(),
            write_lock: write_lock.clone(),
        }));

        let audio_filename = audio_path
            .as_ref()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            .map(str::to_string);

        // Write initial transcript file immediately so the agent or user can open it right away.
        {
            let _wl = write_lock.lock().unwrap_or_else(|e| e.into_inner());
            write_live_meeting_markdown(
                &transcript_path,
                &title_str,
                &lang,
                &model_name_display,
                effective_source,
                audio_filename.as_deref(),
                "",
                &[],
            )?;
        }

        let live_context_hint = self.compose_context_hint(
            vocab_scope,
            build_meeting_context_hint(&title_str, "").as_deref(),
        );
        let cfg = TranscriptionConfig {
            language: lang.clone(),
            use_vad: settings.use_vad,
            max_chunk_secs: 12.0,
            context_hint: live_context_hint,
            ..Default::default()
        };
        let worker_models_dir = self.models_dir();
        let worker_loaded = self.loaded_model.clone();
        let worker_shared = shared.clone();
        let worker_write_lock = write_lock.clone();
        let worker_bus = self.bus.clone();
        let worker_transcript_path = transcript_path.clone();
        let worker_audio_path = audio_path.clone();
        let worker_audio_filename = audio_filename.clone();
        let worker_lang = lang.clone();
        let worker_model_name = model_name_display.clone();
        let enable_aec = settings.enable_aec && effective_source == CaptureSource::MicAndSystem;
        let stereo_wav = effective_source == CaptureSource::MicAndSystem;
        let paused = Arc::new(AtomicBool::new(false));
        let worker_paused = paused.clone();
        let discard_on_stop = Arc::new(AtomicBool::new(false));
        let worker_discard = discard_on_stop.clone();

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

            // Decouple lightweight AEC + WAV capture from potentially slow STT inference via a
            // bounded channel (64 chunks ≈ 6–12 s of audio), preventing unbounded RAM growth and
            // keeping WAV recording lossless even when a heavy Whisper model competes with an LLM.
            let (stt_tx, stt_rx) = std::sync::mpsc::sync_channel::<(SpeakerChannel, Vec<f32>)>(64);
            let stt_loaded = worker_loaded.clone();
            let stt_shared = worker_shared.clone();
            let stt_write_lock = worker_write_lock.clone();
            let stt_bus = worker_bus.clone();
            let stt_transcript_path = worker_transcript_path.clone();
            let stt_audio_filename = worker_audio_filename.clone();
            let stt_lang = worker_lang.clone();
            let stt_model_name = worker_model_name.clone();
            let stt_discard = worker_discard.clone();
            let stt_handle = std::thread::Builder::new()
                .name("superviser-meeting-stt".into())
                .spawn(move || {
                    // Rewriting the whole Markdown file is O(transcript), so doing it per chunk
                    // makes a long meeting O(n²) in disk writes. The UI reads segments from
                    // `stt_shared`, not this file, so rewrite at most every few seconds; the
                    // final write after the loop always runs, so nothing is lost at the end.
                    const LIVE_REWRITE_INTERVAL: Duration = Duration::from_secs(5);
                    let mut last_rewrite: Option<Instant> = None;
                    while let Ok((channel, samples)) = stt_rx.recv() {
                        if stt_discard.load(Ordering::Relaxed) {
                            return;
                        }
                        let (latest_title, latest_notes) = {
                            let st = stt_shared.lock().unwrap_or_else(|e| e.into_inner());
                            (st.title.clone(), st.notes.clone())
                        };
                        let live_hint = build_meeting_context_hint(&latest_title, &latest_notes);
                        let feed_res = {
                            let mut guard = stt_loaded.blocking_lock();
                            let Some(model) = guard.as_mut() else {
                                continue;
                            };
                            model.set_context_hint(live_hint.as_deref());
                            let stream = match channel {
                                SpeakerChannel::You => &mut mic_stream,
                                SpeakerChannel::Other | SpeakerChannel::File => &mut sys_stream,
                            };
                            model.feed_live(stream, &samples)
                        };
                        match feed_res {
                            Ok(new_segs) if !new_segs.is_empty() => {
                                if stt_discard.load(Ordering::Relaxed) {
                                    return;
                                }
                                let _wl = stt_write_lock.lock().unwrap_or_else(|e| e.into_inner());
                                let rewrite_due = last_rewrite.is_none_or(|t| t.elapsed() >= LIVE_REWRITE_INTERVAL);
                                let snapshot = {
                                    let mut st = stt_shared.lock().unwrap_or_else(|e| e.into_inner());
                                    st.segments.extend(new_segs);
                                    st.segments
                                        .sort_by(|a, b| a.start_secs.total_cmp(&b.start_secs));
                                    // Rejoin a sentence that a chunk boundary cut in two.
                                    merge_continuation_segments(&mut st.segments);
                                    rewrite_due.then(|| (st.title.clone(), st.notes.clone(), st.segments.clone()))
                                };
                                if let Some((title, notes, all_segs)) = snapshot {
                                    last_rewrite = Some(Instant::now());
                                    let _ = write_live_meeting_markdown(
                                        &stt_transcript_path,
                                        &title,
                                        &stt_lang,
                                        &stt_model_name,
                                        effective_source,
                                        stt_audio_filename.as_deref(),
                                        &notes,
                                        &all_segs,
                                    );
                                }
                                stt_bus.emit(AppEvent::Speech);
                            }
                            Ok(_) => {}
                            Err(e) => {
                                tracing::warn!("live speech chunk failed: {e:#}");
                            }
                        }
                    }

                    if stt_discard.load(Ordering::Relaxed) {
                        return;
                    }
                    let mut tail = Vec::new();
                    {
                        let mut guard = stt_loaded.blocking_lock();
                        if let Some(model) = guard.as_mut() {
                            if let Ok(segs) = model.finish_live(&mut mic_stream) {
                                tail.extend(segs);
                            }
                            if let Ok(segs) = model.finish_live(&mut sys_stream) {
                                tail.extend(segs);
                            }
                        }
                    }
                    let _wl = stt_write_lock.lock().unwrap_or_else(|e| e.into_inner());
                    let (title, notes, all_segs) = {
                        let mut st = stt_shared.lock().unwrap_or_else(|e| e.into_inner());
                        if !tail.is_empty() {
                            st.segments.extend(tail);
                            st.segments
                                .sort_by(|a, b| a.start_secs.total_cmp(&b.start_secs));
                            merge_continuation_segments(&mut st.segments);
                        }
                        (st.title.clone(), st.notes.clone(), st.segments.clone())
                    };
                    let _ = write_live_meeting_markdown(
                        &stt_transcript_path,
                        &title,
                        &stt_lang,
                        &stt_model_name,
                        effective_source,
                        stt_audio_filename.as_deref(),
                        &notes,
                        &all_segs,
                    );
                });

            // Incremental crash-safe WAV writer (stereo Left=You/Right=Other for Mic+System,
            // mono for Mic-only) so long calls keep bounded RAM and retain audio on crash.
            let mut wav_writer = worker_audio_path.as_ref().and_then(|p| {
                match StreamingWavWriter::create(p, stereo_wav) {
                    Ok(w) => Some(w),
                    Err(e) => {
                        tracing::warn!("creating streaming meeting WAV failed: {e:#}");
                        None
                    }
                }
            });
            let mut aec = enable_aec.then(AcousticEchoCanceller::new);
            let mut was_paused = false;
            let mut dropped_stt_chunks: u64 = 0;

            while let Some(chunk) = rx.blocking_recv() {
                if worker_discard.load(Ordering::Relaxed) {
                    break;
                }
                if worker_paused.load(Ordering::Relaxed) {
                    if !was_paused {
                        was_paused = true;
                        if let Some(ref mut canceller) = aec {
                            canceller.reset_stream_state();
                        }
                    }
                    continue;
                }
                if was_paused {
                    was_paused = false;
                    if let Some(ref mut canceller) = aec {
                        canceller.reset_stream_state();
                    }
                }
                if chunk.samples_16k.is_empty() {
                    continue;
                }

                // Feed system audio as far-end echo reference; apply NLMS AEC + gentle gain
                // normalization to microphone chunks before WAV capture and STT.
                let processed_samples: Vec<f32> = match chunk.channel {
                    SpeakerChannel::Other | SpeakerChannel::File => {
                        if let Some(ref mut canceller) = aec {
                            canceller.feed_far_end(&chunk.samples_16k);
                        }
                        chunk.samples_16k
                    }
                    SpeakerChannel::You => {
                        let echo_cleaned = if let Some(ref mut canceller) = aec {
                            canceller.process_near_end(&chunk.samples_16k)
                        } else {
                            chunk.samples_16k
                        };
                        normalize_speech_chunk(&echo_cleaned, 0.10, 3.0)
                    }
                };

                if let Some(ref mut writer) = wav_writer {
                    let is_left = chunk.channel == SpeakerChannel::You;
                    if let Err(e) = writer.push_channel(is_left, &processed_samples) {
                        tracing::warn!("writing streaming meeting WAV failed: {e:#}");
                        wav_writer = None;
                    }
                }

                if stt_tx.try_send((chunk.channel, processed_samples)).is_err() {
                    dropped_stt_chunks += 1;
                    if dropped_stt_chunks == 1 || dropped_stt_chunks.is_multiple_of(50) {
                        tracing::warn!(
                            "live meeting STT fell behind capture (dropped {dropped_stt_chunks} chunks; WAV recording unaffected)"
                        );
                    }
                }
            }

            // Close the STT queue so the STT worker flushes its trailing buffer, while finalizing
            // the streaming WAV immediately without waiting on slow STT inference.
            drop(stt_tx);
            if worker_discard.load(Ordering::Relaxed) {
                drop(wav_writer);
                if let Some(wav_path) = &worker_audio_path {
                    let _ = std::fs::remove_file(wav_path);
                }
                if let Ok(handle) = stt_handle {
                    let _ = handle.join();
                }
                return;
            }
            if let Some(writer) = wav_writer.take()
                && let Err(e) = writer.finalize()
            {
                tracing::warn!("finalizing streaming meeting WAV failed: {e:#}");
            }
            if let Ok(handle) = stt_handle {
                let _ = handle.join();
            }
            worker_bus.emit(AppEvent::Speech);
        });

        let runtime = LiveMeetingRuntime {
            id,
            project_id: project_id.to_string(),
            project_root: project_root.to_path_buf(),
            started_at_unix: now,
            paused_started_at: None,
            accumulated_paused_secs: 0,
            language: lang,
            model_name: model_name_display,
            source: effective_source,
            transcript_path,
            audio_path,
            warning,
            capture: Some(capture),
            meters,
            shared,
            worker: Some(worker),
            paused,
            discard_on_stop,
            _awake: Some(Awake::hold()),
            finalizing: false,
        };

        let snap = snapshot_from_runtime(&runtime);
        *self.live_meeting.lock().unwrap() = Some(runtime);
        self.bus.emit(AppEvent::Speech);
        Ok(snap)
    }

    /// Pauses or resumes audio ingestion during an active live meeting recording.
    /// Returns the resulting paused state (`false` if no recording is active).
    pub fn set_meeting_paused(&self, paused: bool) -> bool {
        let now = now_unix_secs();
        let (changed, state) = {
            let mut guard = self.live_meeting.lock().unwrap_or_else(|e| e.into_inner());
            let Some(rt) = guard.as_mut() else {
                return false;
            };
            let prev = rt.paused.swap(paused, Ordering::Relaxed);
            if paused && !prev {
                rt.paused_started_at = Some(now);
            } else if !paused
                && prev
                && let Some(since) = rt.paused_started_at.take()
            {
                rt.accumulated_paused_secs = rt
                    .accumulated_paused_secs
                    .saturating_add(now.saturating_sub(since));
            }
            (prev != paused, paused)
        };
        if changed {
            self.bus.emit(AppEvent::Speech);
        }
        state
    }

    /// Toggles pause/resume on the active live meeting recording.
    pub fn toggle_meeting_paused(&self) -> bool {
        let current = {
            let guard = self.live_meeting.lock().unwrap_or_else(|e| e.into_inner());
            guard
                .as_ref()
                .map(|rt| rt.paused.load(Ordering::Relaxed))
                .unwrap_or(false)
        };
        self.set_meeting_paused(!current)
    }

    /// Updates the title of an ongoing live meeting recording in memory (safe on UI thread).
    pub fn set_live_meeting_title(&self, title: &str) {
        let clean = title.lines().next().map(str::trim).unwrap_or("");
        if clean.is_empty() {
            return;
        }
        let guard = self.live_meeting.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(rt) = guard.as_ref() {
            rt.shared
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .title = clean.to_string();
        }
    }

    /// Updates the user's live scratchpad notes in memory (zero disk I/O; safe on UI thread).
    pub fn set_live_notes_memory(&self, notes: &str) {
        let guard = self.live_meeting.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(rt) = guard.as_ref() {
            rt.shared.lock().unwrap_or_else(|e| e.into_inner()).notes = notes.to_string();
        }
    }

    /// Persists the latest in-memory live scratchpad notes and title into the rolling Markdown
    /// transcript file.
    pub fn flush_live_notes_disk(&self) {
        let write_job = {
            let guard = self.live_meeting.lock().unwrap_or_else(|e| e.into_inner());
            let Some(rt) = guard.as_ref() else {
                return;
            };
            let write_lock = rt
                .shared
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .write_lock
                .clone();
            (
                write_lock,
                rt.shared.clone(),
                rt.transcript_path.clone(),
                rt.language.clone(),
                rt.model_name.clone(),
                rt.source,
                rt.audio_path
                    .as_ref()
                    .and_then(|p| p.file_name())
                    .and_then(|n| n.to_str())
                    .map(str::to_string),
            )
        };
        let _wl = write_job.0.lock().unwrap_or_else(|e| e.into_inner());
        let (latest_title, latest_notes, all_segs) = {
            let st = write_job.1.lock().unwrap_or_else(|e| e.into_inner());
            (st.title.clone(), st.notes.clone(), st.segments.clone())
        };
        let _ = write_live_meeting_markdown(
            &write_job.2,
            &latest_title,
            &write_job.3,
            &write_job.4,
            write_job.5,
            write_job.6.as_deref(),
            &latest_notes,
            &all_segs,
        );
    }

    /// Updates the user's live scratchpad notes for the active meeting and persists them into
    /// the rolling Markdown transcript file.
    pub fn update_meeting_notes(&self, notes: &str) {
        self.set_live_notes_memory(notes);
        self.flush_live_notes_disk();
    }

    /// Stops the active meeting recording, flushes any remaining speech, and returns the final
    /// snapshot.
    pub async fn stop_meeting(&self) -> anyhow::Result<Option<ActiveMeetingSnapshot>> {
        let (meeting_id, stopped_capture, worker) = {
            let mut guard = self.live_meeting.lock().unwrap_or_else(|e| e.into_inner());
            let Some(rt) = guard.as_mut() else {
                return Ok(None);
            };
            if rt.finalizing {
                return Ok(None);
            }
            rt.finalizing = true;
            // Stopping capture closes the channel sender so the worker flushes and exits.
            // Keep `LiveMeetingRuntime` in `self.live_meeting` with `finalizing = true` until
            // the worker completes so concurrent delete/start/unload calls cannot race with the
            // final markdown/WAV flush.
            (rt.id.clone(), rt.capture.take(), rt.worker.take())
        };
        if let Some(cap) = stopped_capture {
            cap.stop();
        }
        self.bus.emit(AppEvent::Speech);

        struct ClearFinalizingGuard<'a> {
            live_meeting: &'a Mutex<Option<LiveMeetingRuntime>>,
            bus: &'a EventBus,
            meeting_id: String,
            armed: bool,
        }
        impl Drop for ClearFinalizingGuard<'_> {
            fn drop(&mut self) {
                if self.armed {
                    let mut guard = self.live_meeting.lock().unwrap_or_else(|e| e.into_inner());
                    if guard.as_ref().is_some_and(|rt| rt.id == self.meeting_id) {
                        *guard = None;
                    }
                    drop(guard);
                    self.bus.emit(AppEvent::Speech);
                }
            }
        }
        let mut clear_guard = ClearFinalizingGuard {
            live_meeting: &self.live_meeting,
            bus: &self.bus,
            meeting_id: meeting_id.clone(),
            armed: true,
        };

        if let Some(handle) = worker {
            let _ = handle.await;
        }

        let taken = {
            let mut guard = self.live_meeting.lock().unwrap_or_else(|e| e.into_inner());
            if guard.as_ref().is_some_and(|rt| rt.id == meeting_id) {
                guard.take()
            } else {
                None
            }
        };
        clear_guard.armed = false;
        let Some(taken) = taken else {
            self.bus.emit(AppEvent::Speech);
            return Ok(None);
        };

        let LiveMeetingRuntime {
            id,
            project_id,
            project_root,
            started_at_unix,
            paused_started_at,
            accumulated_paused_secs,
            language,
            model_name,
            source,
            transcript_path,
            audio_path,
            warning,
            shared,
            _awake,
            ..
        } = taken;

        drop(_awake);

        let now = now_unix_secs();
        let total_paused = accumulated_paused_secs
            .saturating_add(paused_started_at.map(|s| now.saturating_sub(s)).unwrap_or(0));
        let elapsed_secs = now
            .saturating_sub(started_at_unix)
            .saturating_sub(total_paused);

        let (title, mut segments, notes) = {
            let st = shared.lock().unwrap_or_else(|e| e.into_inner());
            (st.title.clone(), st.segments.clone(), st.notes.clone())
        };

        // Run a fast post-meeting acoustic diarization pass on the saved WAV so multi-person
        // meetings separate speakers (`Other 1`, `Other 2`, ... on dual-channel calls, or
        // `Speaker 1`, `Speaker 2`, ... on single-channel room recordings) immediately on Stop.
        let settings_after = self.settings();
        let mut rewrite_transcript = false;
        if settings_after.enable_diarization
            && segments.len() >= 2
            && let Some(ref wav_path) = audio_path
            && wav_path.is_file()
        {
            let wav_owned = wav_path.clone();
            let mut segs_bg = segments.clone();
            let max_speakers = settings_after.max_speakers.map(usize::from);
            let diarized = tokio::task::spawn_blocking(move || -> Option<Vec<TranscriptSegment>> {
                match source {
                    CaptureSource::MicAndSystem => {
                        let stereo = decode_wav_stereo_16k(&wav_owned).ok().flatten()?;
                        let d_cfg = DiarizationConfig {
                            max_speakers,
                            label_prefix: "Other".to_string(),
                            preserve_single_speaker: true,
                            ..Default::default()
                        };
                        let sum = diarize_segments(
                            &stereo.right_16k,
                            &mut segs_bg,
                            Some(SpeakerChannel::Other),
                            &d_cfg,
                        );
                        (sum.speaker_count > 1).then_some(segs_bg)
                    }
                    CaptureSource::MicOnly | CaptureSource::SystemOnly => {
                        let decoded = decode_audio_file_to_16k_mono(&wav_owned).ok()?;
                        let prefix = if source == CaptureSource::SystemOnly {
                            "Other"
                        } else {
                            "Speaker"
                        };
                        let d_cfg = DiarizationConfig {
                            max_speakers,
                            label_prefix: prefix.to_string(),
                            preserve_single_speaker: true,
                            ..Default::default()
                        };
                        let sum = diarize_segments(&decoded.samples_16k, &mut segs_bg, None, &d_cfg);
                        (sum.speaker_count > 1).then_some(segs_bg)
                    }
                }
            })
            .await
            .ok()
            .flatten();

            if let Some(updated_segs) = diarized {
                segments = updated_segs;
                rewrite_transcript = true;
            }
        }
        // With speakers settled, group each speaker's consecutive sentences into paragraphs.
        rewrite_transcript |= merge_into_paragraphs(&mut segments);
        if rewrite_transcript {
            let audio_filename = audio_path
                .as_ref()
                .and_then(|p| p.file_name())
                .and_then(|n| n.to_str())
                .map(str::to_string);
            let tp = transcript_path.clone();
            let title_w = title.clone();
            let lang_w = language.clone();
            let model_w = model_name.clone();
            let notes_w = notes.clone();
            let segs_w = segments.clone();
            let io_lock = Arc::clone(&self.meeting_io_lock);
            let _ = tokio::task::spawn_blocking(move || {
                let _guard = io_lock.lock().unwrap_or_else(|e| e.into_inner());
                // Only overwrite if the meeting transcript still exists (don't resurrect a
                // meeting the user deleted while diarization was running).
                if !tp.is_file() {
                    return Ok(());
                }
                write_live_meeting_markdown(
                    &tp,
                    &title_w,
                    &lang_w,
                    &model_w,
                    source,
                    audio_filename.as_deref(),
                    &notes_w,
                    &segs_w,
                )
            })
            .await;
        }
        let _io_guard = self.meeting_io_lock.lock().unwrap_or_else(|e| e.into_inner());
        if !transcript_path.is_file() {
            return Ok(None);
        }
        let snap = ActiveMeetingSnapshot {
            id,
            project_id,
            project_root,
            title,
            started_at_unix,
            elapsed_secs,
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
            paused: false,
            finalizing: false,
        };
        *self.last_completed.lock().unwrap_or_else(|e| e.into_inner()) = Some(snap.clone());
        drop(_io_guard);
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
            let guard = self.live_meeting.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(rt) = guard.as_ref()
                && paths_match_canon(&rt.transcript_path, transcript_path)
            {
                bail!("Edit live notes in the active recording panel until recording stops.");
            }
        }
        let detail = update_meeting_metadata(project_root, transcript_path, new_title, new_notes)?;
        self.bus.emit(AppEvent::Speech);
        Ok(detail)
    }

    /// Saves or updates the durable `## Summary` section of a meeting transcript (`meetings/*.md`).
    pub fn save_meeting_summary(
        &self,
        project_root: &Path,
        transcript_path: &Path,
        summary: &str,
    ) -> anyhow::Result<MeetingDetail> {
        {
            let guard = self.live_meeting.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(rt) = guard.as_ref()
                && paths_match_canon(&rt.transcript_path, transcript_path)
            {
                bail!("Stop the active meeting recording before saving a summary into it.");
            }
        }
        let detail = save_meeting_summary(project_root, transcript_path, summary)?;
        self.bus.emit(AppEvent::Speech);
        Ok(detail)
    }

    /// Renames all occurrences of `old_speaker` to `new_speaker` inside a saved meeting transcript.
    pub fn rename_meeting_speaker(
        &self,
        project_root: &Path,
        transcript_path: &Path,
        old_speaker: &str,
        new_speaker: &str,
    ) -> anyhow::Result<MeetingDetail> {
        {
            let guard = self.live_meeting.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(rt) = guard.as_ref()
                && paths_match_canon(&rt.transcript_path, transcript_path)
            {
                bail!("Stop the active meeting recording before renaming speakers.");
            }
        }
        let detail =
            rename_meeting_speaker(project_root, transcript_path, old_speaker, new_speaker)?;
        self.bus.emit(AppEvent::Speech);
        Ok(detail)
    }

    /// Edits the text of one transcript line (`line_index` matching `MeetingDetail::lines`) in a
    /// saved meeting transcript. Passing empty/whitespace text removes that line.
    pub fn edit_meeting_segment(
        &self,
        project_root: &Path,
        transcript_path: &Path,
        line_index: usize,
        new_text: &str,
    ) -> anyhow::Result<MeetingDetail> {
        {
            let guard = self.live_meeting.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(rt) = guard.as_ref()
                && paths_match_canon(&rt.transcript_path, transcript_path)
            {
                bail!("Stop the active meeting recording before editing transcript lines.");
            }
        }
        let detail = edit_meeting_segment(project_root, transcript_path, line_index, new_text)?;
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
            let guard = self.live_meeting.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(rt) = guard.as_ref()
                && paths_match_canon(&rt.transcript_path, transcript_path)
            {
                bail!("Stop the active meeting recording before deleting it.");
            }
        }
        // Resolve the paired audio path before deletion so we can stop playback even for
        // differently-named or external audio files referenced by this meeting.
        let paired_audio = read_meeting_detail(transcript_path, project_root)
            .ok()
            .and_then(|d| d.audio_path);
        if let Some(st) = self.player.state() {
            let sibling_wav = transcript_path.with_extension("wav");
            let matches_paired = paired_audio
                .as_deref()
                .is_some_and(|ap| paths_match_canon(&st.path, ap));
            if matches_paired
                || paths_match_canon(&st.path, &sibling_wav)
                || (st.path.parent() == transcript_path.parent()
                    && st.path.file_stem() == transcript_path.file_stem())
            {
                self.player.stop();
            }
        }
        let _io_guard = self.meeting_io_lock.lock().unwrap_or_else(|e| e.into_inner());
        let deleted_audio = delete_project_meeting(project_root, transcript_path)?;
        {
            let mut last = self.last_completed.lock().unwrap_or_else(|e| e.into_inner());
            if last
                .as_ref()
                .is_some_and(|s| paths_match_canon(&s.transcript_path, transcript_path))
            {
                *last = None;
            }
        }
        drop(_io_guard);
        self.bus.emit(AppEvent::Speech);
        Ok(deleted_audio)
    }

        /// Prunes old voice-draft WAV files in `drafts_dir` (older than `max_age` or beyond `max_keep`
    /// newest files) so dictation drafts never grow without bound on disk.
    fn prune_stale_voice_drafts(drafts_dir: &Path, max_keep: usize, max_age: std::time::Duration) {
    let Ok(entries) = std::fs::read_dir(drafts_dir) else {
        return;
    };
    let now = SystemTime::now();
    let mut files: Vec<(PathBuf, SystemTime)> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if !name_str.starts_with("voice-draft-") || !name_str.ends_with(".wav") {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let mtime = meta.modified().unwrap_or(UNIX_EPOCH);
        if now.duration_since(mtime).is_ok_and(|age| age > max_age) {
            let _ = std::fs::remove_file(&path);
        } else {
            files.push((path, mtime));
        }
    }
    if files.len() > max_keep {
        files.sort_by_key(|a| std::cmp::Reverse(a.1));
        for (path, _) in files.into_iter().skip(max_keep) {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Starts quick push-to-talk microphone capture for the chat composer.
    pub fn start_dictation(&self) -> anyhow::Result<()> {
        self.pause_audio();
        if self
            .dictation_starting
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Ok(());
        }
        struct DictationStartGuard<'a>(&'a AtomicBool);
        impl Drop for DictationStartGuard<'_> {
            fn drop(&mut self) {
                self.0.store(false, Ordering::Release);
            }
        }
        let _start_guard = DictationStartGuard(&self.dictation_starting);

        if self.dictation.lock().unwrap_or_else(|e| e.into_inner()).is_some() {
            return Ok(());
        }
        if self.is_voice_assistant_active() {
            self.stop_voice_assistant();
        }
        if self.meeting_starting.load(Ordering::Acquire)
            || self.live_meeting.lock().unwrap_or_else(|e| e.into_inner()).is_some()
        {
            bail!("Stop the active meeting recording before using voice dictation.");
        }
        let settings = self.settings();
        if self.resolve_active_target(Some(&settings.language)).is_none() {
            bail!("No local speech model installed yet. Open Settings → Speech to download Parakeet V3 or Whisper (Handy models are auto-detected).");
        }
        let rt_handle = tokio::runtime::Handle::try_current()
            .context("voice dictation must be started from an active async runtime")?;
        let (tx, mut rx) = mpsc::unbounded_channel::<CapturedChunk>();
        let capture = LiveCapture::start(
            CaptureSource::MicOnly,
            settings.mic_device.as_deref(),
            tx,
        )?;
        let meters = capture.meters();
        let samples = Arc::new(Mutex::new(Vec::<f32>::new()));
        let buf_clone = samples.clone();
        let collector = rt_handle.spawn(async move {
            while let Some(chunk) = rx.recv().await {
                if !chunk.samples_16k.is_empty() {
                    let mut buf = buf_clone.lock().unwrap_or_else(|e| e.into_inner());
                    // Cap single dictation utterance at 5 minutes (~4.8M samples) to bound RAM.
                    if buf.len() < 16_000 * 300 {
                        buf.extend_from_slice(&chunk.samples_16k);
                    }
                }
            }
        });
        let mut dict_guard = self.dictation.lock().unwrap_or_else(|e| e.into_inner());
        if dict_guard.is_some()
            || self.meeting_starting.load(Ordering::Acquire)
            || self.live_meeting.lock().unwrap_or_else(|e| e.into_inner()).is_some()
        {
            capture.stop();
            collector.abort();
            bail!("Stop the active meeting recording before using voice dictation.");
        }
        *dict_guard = Some(DictationRuntime {
            capture: Some(capture),
            meters,
            samples,
            collector: Some(collector),
        });
        drop(dict_guard);
        self.bus.emit(AppEvent::Speech);
        Ok(())
    }

    /// Stops composer voice dictation, runs Silero VAD + active Whisper/Parakeet model, and
    /// returns the transcribed text.
    pub async fn stop_dictation_and_transcribe(&self) -> anyhow::Result<String> {
        self.stop_dictation_and_transcribe_for_scope(Some(VocabularyScope::Coding))
            .await
    }

    /// Like [`Self::stop_dictation_and_transcribe`], choosing which vocabulary scope (`Coding` vs
    /// `Office`) is merged with `Shared` terms for the dictation pass.
    pub async fn stop_dictation_and_transcribe_for_scope(
        &self,
        vocab_scope: Option<VocabularyScope>,
    ) -> anyhow::Result<String> {
        let mut taken = {
            let mut guard = self.dictation.lock().unwrap_or_else(|e| e.into_inner());
            let Some(rt) = guard.take() else {
                return Ok(String::new());
            };
            rt
        };
        if let Some(cap) = taken.capture.take() {
            cap.stop();
        }
        self.bus.emit(AppEvent::Speech);

        if let Some(handle) = taken.collector {
            let _ = handle.await;
        }
        let samples = {
            let mut guard = taken.samples.lock().unwrap_or_else(|e| e.into_inner());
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
            context_hint: self.compose_context_hint(vocab_scope, None),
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

/// Outcome of stopping composer voice dictation when preserving the captured audio as a resumable
/// draft WAV (so switching speech models or retrying a failed pass never loses the recording).
#[derive(Debug, Clone)]
pub struct DictationDraftOutcome {
    pub text: String,
    pub wav_path: Option<PathBuf>,
    pub duration_secs: f32,
    pub error: Option<String>,
}

impl SpeechManager {
    /// Stops dictation, saves the captured 16 kHz audio to `<data_dir>/speech/drafts/`, and
    /// transcribes it with the active speech model. Even if transcription fails or returns empty
    /// text, the saved WAV path is returned so the user can replay or re-transcribe it.
    pub async fn stop_dictation_preserving_draft(
        &self,
        vocab_scope: Option<VocabularyScope>,
    ) -> DictationDraftOutcome {
        let mut taken = {
            let mut guard = self.dictation.lock().unwrap_or_else(|e| e.into_inner());
            let Some(rt) = guard.take() else {
                return DictationDraftOutcome {
                    text: String::new(),
                    wav_path: None,
                    duration_secs: 0.0,
                    error: None,
                };
            };
            rt
        };
        if let Some(cap) = taken.capture.take() {
            cap.stop();
        }
        self.bus.emit(AppEvent::Speech);

        if let Some(handle) = taken.collector {
            let _ = handle.await;
        }
        let samples = {
            let mut guard = taken.samples.lock().unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut *guard)
        };
        if samples.len() < 1600 {
            return DictationDraftOutcome {
                text: String::new(),
                wav_path: None,
                duration_secs: 0.0,
                error: None,
            };
        }
        let duration_secs = samples.len() as f32 / 16_000.0;
        let drafts_dir = self.paths.data.join("speech").join("drafts");
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        let draft_path = drafts_dir.join(format!("voice-draft-{stamp}.wav"));
        let wav_path = {
            let samples_for_wav = samples.clone();
            let path_for_wav = draft_path.clone();
            let drafts_dir_for_prune = drafts_dir.clone();
            tokio::task::spawn_blocking(move || {
                if let Err(e) = superviser_core::paths::private_dir(&drafts_dir_for_prune) {
                    tracing::warn!("creating private speech drafts dir failed: {e}");
                    return None;
                }
                let ok = superviser_speech::write_wav_16k_mono(&path_for_wav, &samples_for_wav).is_ok();
                if ok {
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        let _ = std::fs::set_permissions(
                            &path_for_wav,
                            std::fs::Permissions::from_mode(0o600),
                        );
                    }
                    Self::prune_stale_voice_drafts(
                        &drafts_dir_for_prune,
                        20,
                        std::time::Duration::from_secs(24 * 3600),
                    );
                    Some(path_for_wav)
                } else {
                    None
                }
            })
            .await
            .ok()
            .flatten()
        };

        let settings = self.settings();
        let Some(target) = self.resolve_active_target(Some(&settings.language)) else {
            self.bus.emit(AppEvent::Speech);
            return DictationDraftOutcome {
                text: String::new(),
                wav_path,
                duration_secs,
                error: Some("No local speech model installed. Download one in Settings → Speech and click Retry.".to_string()),
            };
        };
        let models_dir = self.models_dir();
        let loaded_arc = self.loaded_model.clone();
        let cfg = TranscriptionConfig {
            language: settings.language,
            use_vad: settings.use_vad,
            context_hint: self.compose_context_hint(vocab_scope, None),
            ..Default::default()
        };

        let transcribed = tokio::task::spawn_blocking(move || -> anyhow::Result<String> {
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
        .map_err(|e| anyhow::anyhow!("dictation worker panicked: {e}"))
        .and_then(|r| r);

        self.bus.emit(AppEvent::Speech);
        match transcribed {
            Ok(text) => DictationDraftOutcome {
                text,
                wav_path,
                duration_secs,
                error: None,
            },
            Err(e) => DictationDraftOutcome {
                text: String::new(),
                wav_path,
                duration_secs,
                error: Some(format!("{e:#}")),
            },
        }
    }

    /// Re-transcribes a preserved voice draft WAV file using the currently active speech model.
    pub async fn retranscribe_voice_draft(
        &self,
        wav_path: PathBuf,
        vocab_scope: Option<VocabularyScope>,
    ) -> anyhow::Result<String> {
        let settings = self.settings();
        let target = self
            .resolve_active_target(Some(&settings.language))
            .ok_or_else(|| anyhow::anyhow!("No local speech model installed."))?;
        let models_dir = self.models_dir();
        let loaded_arc = self.loaded_model.clone();
        let cfg = TranscriptionConfig {
            language: settings.language,
            use_vad: settings.use_vad,
            context_hint: self.compose_context_hint(vocab_scope, None),
            ..Default::default()
        };

        let text = tokio::task::spawn_blocking(move || -> anyhow::Result<String> {
            let decoded = superviser_speech::decode_audio_file_to_16k_mono(&wav_path)?;
            let mut guard = loaded_arc.blocking_lock();
            if guard.as_ref().map(|m| m.id != target.id).unwrap_or(true) {
                *guard = None;
                *guard = Some(LoadedSpeechModel::load_target(&target)?);
            }
            let model = guard.as_mut().unwrap();
            let (text, _, _) = model.transcribe_samples(
                &decoded.samples_16k,
                &models_dir,
                &cfg,
                SpeakerChannel::You,
            )?;
            Ok(text)
        })
        .await
        .context("voice draft worker panicked")??;
        self.bus.emit(AppEvent::Speech);
        Ok(text)
    }
}

impl SpeechManager {
    /// Cancels active composer voice dictation and discards all captured audio without transcribing.
    pub fn cancel_dictation(&self) {
        let mut taken = {
            let mut guard = self.dictation.lock().unwrap_or_else(|e| e.into_inner());
            let Some(rt) = guard.take() else {
                return;
            };
            rt
        };
        if let Some(cap) = taken.capture.take() {
            cap.stop();
        }
        if let Some(handle) = taken.collector.take() {
            handle.abort();
        }
        drop(taken);
        self.bus.emit(AppEvent::Speech);
    }

    /// Plays a subtle non-blocking earcon chime and briefly gates Voice Live mic ingestion (~280 ms)
    /// so the local speech model never mistakes our own chime for user speech.
    pub fn play_chime(&self, kind: ChimeKind) {
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        self.chime_mute_until_ms
            .store(now_ms.saturating_add(280), Ordering::Release);
        play_speech_chime(kind);
    }

    /// Tells Voice Live whether the app is currently playing audio (text-to-speech, voice-memo
    /// playback). While `true` the live mic is gated so the speaker output is never transcribed
    /// as user speech; after playback ends the gate stays closed for a short room-reverb tail.
    pub fn set_speaker_active(&self, active: bool) {
        let was = self.speaker_active.swap(active, Ordering::AcqRel);
        if was && !active {
            let now_ms = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0);
            self.chime_mute_until_ms
                .fetch_max(now_ms.saturating_add(600), Ordering::AcqRel);
        }
    }

    /// Returns `true` while hands-free Voice Live listening is actively capturing from the mic.
    pub fn is_voice_assistant_active(&self) -> bool {
        self.voice_assistant
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
    }

    /// Live microphone RMS level (`0.0..=1.0`) while Voice Live is active.
    pub fn voice_assistant_mic_level(&self) -> f32 {
        self.voice_assistant
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|va| va.meters.mic_level())
            .unwrap_or(0.0)
    }

    /// Returns `true` when Voice Live is currently detecting speech energy above the floor.
    pub fn voice_assistant_hearing_speech(&self) -> bool {
        self.voice_assistant
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|va| va.hearing_speech.load(Ordering::Relaxed))
            .unwrap_or(false)
    }

    /// Display name of the local speech model driving the active Voice Live session.
    pub fn voice_assistant_model_name(&self) -> Option<String> {
        self.voice_assistant
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|va| va.model_name.clone())
    }

    /// Starts continuous local microphone listening for hands-free Voice Live mode.
    ///
    /// Audio stays strictly in memory (nothing is written to disk) and is segmented via
    /// Silero VAD + the active local speech model, emitting [`VoiceAssistantEvent::Utterance`]
    /// on the event bus whenever the user finishes speaking a phrase.
    pub async fn start_voice_assistant(
        &self,
        vocab_scope: Option<VocabularyScope>,
    ) -> anyhow::Result<String> {
        self.pause_audio();
        if self
            .voice_assistant_starting
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            if let Some(name) = self.voice_assistant_model_name() {
                return Ok(name);
            }
            bail!("Voice Live is already starting.");
        }
        struct VaStartGuard<'a>(&'a AtomicBool);
        impl Drop for VaStartGuard<'_> {
            fn drop(&mut self) {
                self.0.store(false, Ordering::Release);
            }
        }
        let _start_guard = VaStartGuard(&self.voice_assistant_starting);

        if let Some(name) = self.voice_assistant_model_name() {
            return Ok(name);
        }
        if self.meeting_starting.load(Ordering::Acquire)
            || self
                .live_meeting
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_some()
        {
            bail!("Stop the active meeting recording before starting Voice Live.");
        }
        if self.dictation_starting.load(Ordering::Acquire)
            || self
                .dictation
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_some()
        {
            self.cancel_dictation();
        }

        let settings = self.settings();
        let target = self
            .resolve_active_target(Some(&settings.language))
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "No local speech model installed yet. Open Settings → Speech to download Parakeet V3 or Whisper."
                )
            })?;

        let emit_stage = |bus: &EventBus, stage: &str| {
            bus.emit(AppEvent::VoiceAssistant(VoiceAssistantEvent::Starting {
                stage: stage.to_string(),
            }));
        };
        let loaded_arc = self.loaded_model.clone();
        let load_target = target.clone();
        let model_name = target.name.clone();
        let vocab_hint = self.compose_context_hint(vocab_scope, None);
        let cfg = TranscriptionConfig {
            language: settings.language.clone(),
            use_vad: settings.use_vad,
            context_hint: vocab_hint,
            ..Default::default()
        };
        let prep_cfg = cfg.clone();
        let prep_models_dir = self.paths.speech_models();
        let prep_bus = self.bus.clone();
        emit_stage(&self.bus, &format!("Loading {model_name}…"));
        // Load the model, build the VAD, and run a throw-away warm-up inference *before*
        // reporting "listening", so the first real utterance doesn't pay for lazy CoreML /
        // ONNX initialization while the UI claims it is already live.
        let mut stream = tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
            let mut guard = loaded_arc.blocking_lock();
            if guard.as_ref().map(|m| m.id != load_target.id).unwrap_or(true) {
                *guard = None;
                *guard = Some(LoadedSpeechModel::load_target(&load_target)?);
            }
            let model = guard
                .as_mut()
                .ok_or_else(|| anyhow::anyhow!("speech model unavailable"))?;
            prep_bus.emit(AppEvent::VoiceAssistant(VoiceAssistantEvent::Starting {
                stage: "Warming up speech model…".to_string(),
            }));
            model.warm_up(&prep_cfg);
            Ok(model.new_voice_assistant_stream(&prep_models_dir, &prep_cfg))
        })
        .await
        .context("loading speech model for Voice Live")??;
        emit_stage(&self.bus, "Starting microphone…");

        let (tx, mut rx) = mpsc::unbounded_channel::<CapturedChunk>();
        let capture = LiveCapture::start(
            CaptureSource::MicOnly,
            settings.mic_device.as_deref(),
            tx,
        )?;
        let meters = capture.meters();
        let stop_flag = Arc::new(AtomicBool::new(false));
        let hearing_speech = Arc::new(AtomicBool::new(false));

        let worker_loaded = self.loaded_model.clone();
        let worker_bus = self.bus.clone();
        let worker_stop = stop_flag.clone();
        let worker_hearing = hearing_speech.clone();
        let worker_chime_mute = self.chime_mute_until_ms.clone();
        let worker_speaker_active = self.speaker_active.clone();

        let worker = tokio::task::spawn_blocking(move || {
            let (stt_tx, stt_rx) = std::sync::mpsc::sync_channel::<Vec<f32>>(48);
            let stt_loaded = worker_loaded.clone();
            let stt_bus = worker_bus.clone();
            let stt_stop = worker_stop.clone();
            let stt_hearing = worker_hearing.clone();

            let stt_handle = std::thread::Builder::new()
                .name("superviser-voice-live-stt".into())
                .spawn(move || {
                    let mut pending_text = String::new();
                    let mut pending_duration = 0.0f32;
                    let mut last_voice_activity = std::time::Instant::now();
                    let mut pending_started_at = std::time::Instant::now();

                    let flush_pending = |text: &mut String, dur: &mut f32| {
                        let out = text.trim().to_string();
                        text.clear();
                        let d = (*dur).max(0.2);
                        *dur = 0.0;
                        if !out.is_empty() {
                            stt_bus.emit(AppEvent::VoiceAssistant(
                                VoiceAssistantEvent::Utterance {
                                    text: out,
                                    duration_secs: d,
                                },
                            ));
                        }
                    };

                    loop {
                        if stt_stop.load(Ordering::Acquire) {
                            break;
                        }
                        match stt_rx.recv_timeout(std::time::Duration::from_millis(120)) {
                            Ok(samples) => {
                                if stt_stop.load(Ordering::Acquire) {
                                    break;
                                }
                                if stt_hearing.load(Ordering::Relaxed) {
                                    last_voice_activity = std::time::Instant::now();
                                }
                                let feed_res = {
                                    let mut guard = stt_loaded.blocking_lock();
                                    let Some(model) = guard.as_mut() else {
                                        continue;
                                    };
                                    model.feed_live(&mut stream, &samples)
                                };
                                match feed_res {
                                    Ok(segs) if !segs.is_empty() => {
                                        if stt_stop.load(Ordering::Acquire) {
                                            break;
                                        }
                                        let merged = segs
                                            .iter()
                                            .map(|s| s.text.trim())
                                            .filter(|s| !s.is_empty())
                                            .collect::<Vec<_>>()
                                            .join(" ");
                                        if !merged.is_empty() {
                                            let seg_dur = segs
                                                .last()
                                                .zip(segs.first())
                                                .map(|(l, f)| (l.end_secs - f.start_secs).max(0.2))
                                                .unwrap_or(0.5);
                                            if pending_text.is_empty() {
                                                pending_started_at = std::time::Instant::now();
                                            } else {
                                                pending_text.push(' ');
                                            }
                                            pending_text.push_str(&merged);
                                            pending_duration += seg_dur;
                                            last_voice_activity = std::time::Instant::now();
                                            stt_bus.emit(AppEvent::VoiceAssistant(
                                                VoiceAssistantEvent::Partial {
                                                    text: pending_text.clone(),
                                                },
                                            ));
                                        }
                                    }
                                    Ok(_) => {}
                                    Err(e) => {
                                        tracing::warn!("voice live transcription chunk failed: {e:#}");
                                        stt_bus.emit(AppEvent::VoiceAssistant(
                                            VoiceAssistantEvent::Error {
                                                message: format!("Voice Live transcription error: {e:#}"),
                                            },
                                        ));
                                    }
                                }
                            }
                            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                                flush_pending(&mut pending_text, &mut pending_duration);
                                break;
                            }
                        }

                        if !pending_text.is_empty() {
                            if stt_hearing.load(Ordering::Relaxed) {
                                last_voice_activity = std::time::Instant::now();
                            } else {
                                let wait = voice_live_pause_window(&pending_text);
                                let timed_out = pending_started_at.elapsed()
                                    >= std::time::Duration::from_secs(24);
                                if last_voice_activity.elapsed() >= wait || timed_out {
                                    flush_pending(&mut pending_text, &mut pending_duration);
                                }
                            }
                        }
                    }
                });

            let mut active_speech_hold = 0u8;
            while let Some(chunk) = rx.blocking_recv() {
                if worker_stop.load(Ordering::Acquire) {
                    break;
                }
                if chunk.samples_16k.is_empty() {
                    continue;
                }
                // Mute mic frames while our own chime / TTS / playback is audible so we never
                // self-trigger.
                let now_ms = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map(|d| d.as_millis() as u64)
                    .unwrap_or(0);
                let muted_for_chime = now_ms < worker_chime_mute.load(Ordering::Acquire)
                    || worker_speaker_active.load(Ordering::Acquire);
                let samples = if muted_for_chime {
                    vec![0.0f32; chunk.samples_16k.len()]
                } else {
                    chunk.samples_16k
                };
                // Quick energy check for responsive UI "hearing speech" indicator.
                let rms = (samples.iter().map(|s| s * s).sum::<f32>()
                    / samples.len().max(1) as f32)
                    .sqrt();
                if rms > 0.014 {
                    active_speech_hold = 6;
                    worker_hearing.store(true, Ordering::Relaxed);
                } else if active_speech_hold > 0 {
                    active_speech_hold -= 1;
                    if active_speech_hold == 0 {
                        worker_hearing.store(false, Ordering::Relaxed);
                    }
                }
                if stt_tx.try_send(samples).is_err() {
                    tracing::debug!("voice live STT queue full; dropping frame");
                }
            }
            worker_hearing.store(false, Ordering::Relaxed);
            drop(stt_tx);
            if let Ok(h) = stt_handle {
                let _ = h.join();
            }
        });

        let mut guard = self
            .voice_assistant
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if self.meeting_starting.load(Ordering::Acquire)
            || self
                .live_meeting
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_some()
        {
            stop_flag.store(true, Ordering::Release);
            capture.stop();
            worker.abort();
            bail!("Stop the active meeting recording before starting Voice Live.");
        }
        *guard = Some(VoiceAssistantRuntime {
            capture: Some(capture),
            meters,
            stop_flag,
            hearing_speech,
            model_name: model_name.clone(),
            worker: Some(worker),
        });
        drop(guard);

        self.bus
            .emit(AppEvent::VoiceAssistant(VoiceAssistantEvent::StateChanged {
                active: true,
            }));
        self.bus.emit(AppEvent::Speech);
        Ok(model_name)
    }

    /// Stops continuous hands-free Voice Live listening immediately and releases the microphone.
    pub fn stop_voice_assistant(&self) {
        let mut taken = {
            let mut guard = self
                .voice_assistant
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let Some(rt) = guard.take() else {
                return;
            };
            rt
        };
        taken.stop_flag.store(true, Ordering::Release);
        taken.hearing_speech.store(false, Ordering::Relaxed);
        if let Some(cap) = taken.capture.take() {
            cap.stop();
        }
        if let Some(handle) = taken.worker.take() {
            handle.abort();
        }
        drop(taken);
        self.bus
            .emit(AppEvent::VoiceAssistant(VoiceAssistantEvent::StateChanged {
                active: false,
            }));
        self.bus.emit(AppEvent::Speech);
    }
}

/// Computes how long Voice Live waits in silence after a VAD chunk before finalizing the
/// utterance so slow or thoughtful speakers aren't cut off mid-sentence.
fn voice_live_pause_window(accumulated: &str) -> std::time::Duration {
    let trimmed = accumulated.trim();
    if trimmed.is_empty() {
        return std::time::Duration::from_millis(800);
    }
    let lower = trimmed.to_lowercase();
    let norm = lower
        .chars()
        .map(|c| if c.is_alphanumeric() || c.is_whitespace() { c } else { ' ' })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    // Instant short confirmations / stop commands shouldn't feel sluggish.
    if matches!(
        norm.as_str(),
        "yes"
            | "yeah"
            | "yep"
            | "no"
            | "nope"
            | "stop"
            | "cancel"
            | "undo that"
            | "send it"
            | "yes send it"
            | "that was for you"
    ) {
        return std::time::Duration::from_millis(300);
    }
    // Trailing comma or dangling connector/preposition strongly signals the speaker paused to think.
    if trimmed.ends_with(',') || trimmed.ends_with("...") || trimmed.ends_with('…') {
        return std::time::Duration::from_millis(1_600);
    }
    let last_word = lower
        .split_whitespace()
        .last()
        .unwrap_or("")
        .trim_matches(|c: char| !c.is_alphanumeric());
    if matches!(
        last_word,
        "and"
            | "or"
            | "but"
            | "to"
            | "for"
            | "in"
            | "on"
            | "into"
            | "with"
            | "of"
            | "the"
            | "a"
            | "an"
            | "this"
            | "that"
            | "which"
            | "because"
            | "so"
            | "if"
            | "when"
            | "my"
            | "our"
            | "from"
            | "at"
            | "by"
            | "about"
            | "then"
    ) {
        return std::time::Duration::from_millis(1_600);
    }
    // Standard pause window (~0.8s on top of the ~0.6s VAD hangover ≈ 1.4s end-of-speech to send).
    std::time::Duration::from_millis(800)
}

fn scan_managed_ids(models_dir: &Path) -> HashSet<String> {
    SPEECH_MODELS
        .iter()
        .filter(|spec| spec.is_managed_installed(models_dir))
        .map(|spec| spec.id.to_string())
        .collect()
}

fn snapshot_from_runtime(rt: &LiveMeetingRuntime) -> ActiveMeetingSnapshot {
    let (title, segments, notes) = {
        let st = rt.shared.lock().unwrap_or_else(|e| e.into_inner());
        (st.title.clone(), st.segments.clone(), st.notes.clone())
    };
    let paused = rt.paused.load(Ordering::Relaxed);
    let now = now_unix_secs();
    let total_paused = rt.accumulated_paused_secs.saturating_add(
        rt.paused_started_at
            .map(|s| now.saturating_sub(s))
            .unwrap_or(0),
    );
    let elapsed_secs = now
        .saturating_sub(rt.started_at_unix)
        .saturating_sub(total_paused);
    ActiveMeetingSnapshot {
        id: rt.id.clone(),
        project_id: rt.project_id.clone(),
        project_root: rt.project_root.clone(),
        title,
        started_at_unix: rt.started_at_unix,
        elapsed_secs,
        language: rt.language.clone(),
        model_name: rt.model_name.clone(),
        source: rt.source,
        transcript_path: rt.transcript_path.clone(),
        audio_path: rt.audio_path.clone(),
        segments,
        notes,
        warning: rt.warning.clone(),
        mic_level: if paused { 0.0 } else { rt.meters.mic_level() },
        system_level: if paused { 0.0 } else { rt.meters.system_level() },
        recording: rt.capture.is_some(),
        paused,
        finalizing: rt.finalizing,
    }
}

static SPEECH_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

fn atomic_write_text(target: &Path, content: &str) -> anyhow::Result<()> {
    if let Ok(meta) = std::fs::symlink_metadata(target)
        && meta.file_type().is_symlink()
    {
        bail!("Refusing to overwrite symlinked file {}", target.display());
    }
    let parent = target
        .parent()
        .ok_or_else(|| anyhow::anyhow!("target has no parent directory: {}", target.display()))?;
    if !parent.as_os_str().is_empty() {
        std::fs::create_dir_all(parent)?;
    }
    let seq = SPEECH_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = parent.join(format!(".superviser-speech-{}-{seq}.tmp", std::process::id()));
    if let Err(err) = std::fs::write(&tmp, content) {
        let _ = std::fs::remove_file(&tmp);
        return Err(err.into());
    }
    if let Err(err) = std::fs::rename(&tmp, target) {
        let _ = std::fs::remove_file(&tmp);
        return Err(err.into());
    }
    Ok(())
}

fn paths_match_canon(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => false,
    }
}

fn ensure_meetings_dir(project_root: &Path, create: bool) -> anyhow::Result<PathBuf> {
    let canon_root = std::fs::canonicalize(project_root)
        .with_context(|| format!("locating project root {}", project_root.display()))?;
    let dir = project_root.join("meetings");
    match std::fs::symlink_metadata(&dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                bail!("Refusing to follow symlinked meetings/ folder.");
            }
            if !meta.is_dir() {
                bail!("Expected meetings/ to be a directory.");
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if create {
                std::fs::create_dir_all(&dir)
                    .with_context(|| format!("creating {}", dir.display()))?;
            } else {
                return Err(e).with_context(|| format!("locating meetings directory {}", dir.display()));
            }
        }
        Err(e) => return Err(e).with_context(|| format!("inspecting {}", dir.display())),
    }
    let canon_dir = std::fs::canonicalize(&dir)
        .with_context(|| format!("locating meetings directory {}", dir.display()))?;
    if !canon_dir.starts_with(&canon_root) {
        bail!("Refusing to access meetings/ outside project root.");
    }
    Ok(dir)
}

fn validate_meeting_transcript_path(
    project_root: &Path,
    transcript_path: &Path,
) -> anyhow::Result<(PathBuf, PathBuf)> {
    let meetings_dir = ensure_meetings_dir(project_root, false)?;
    let canon_meetings = std::fs::canonicalize(&meetings_dir)
        .with_context(|| format!("locating meetings directory {}", meetings_dir.display()))?;
    let meta = std::fs::symlink_metadata(transcript_path)
        .with_context(|| format!("inspecting transcript {}", transcript_path.display()))?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        bail!("Refusing to access symlinked or non-regular meeting transcript.");
    }
    let canon_transcript = std::fs::canonicalize(transcript_path)
        .with_context(|| format!("locating transcript {}", transcript_path.display()))?;
    if canon_transcript.parent() != Some(canon_meetings.as_path()) || !canon_transcript.is_file() {
        bail!("Refusing to access file outside the project's meetings/ folder.");
    }
    let is_md = canon_transcript
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("md"));
    if !is_md {
        bail!("Refusing to operate on non-Markdown file as a meeting transcript.");
    }
    Ok((canon_meetings, canon_transcript))
}

fn validate_project_audio_path(project_root: &Path, audio_path: &Path) -> anyhow::Result<PathBuf> {
    let canon_root = std::fs::canonicalize(project_root)
        .with_context(|| format!("locating project root {}", project_root.display()))?;
    let meta = std::fs::symlink_metadata(audio_path)
        .with_context(|| format!("inspecting audio file {}", audio_path.display()))?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        bail!("Refusing to access symlinked or non-regular audio file.");
    }
    let canon_audio = std::fs::canonicalize(audio_path)
        .with_context(|| format!("locating audio file {}", audio_path.display()))?;
    if !canon_audio.starts_with(&canon_root) {
        bail!("Refusing to access audio file outside the project root.");
    }
    if !is_supported_audio_file(&canon_audio) {
        bail!("Unsupported audio format: {}", audio_path.display());
    }
    Ok(canon_audio)
}

fn sanitize_notes_headings(notes: &str) -> String {
    notes
        .lines()
        .map(|line| {
            if let Some(rest) = line.trim_start().strip_prefix("## ") {
                format!("### {rest}")
            } else {
                line.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

struct EditableMeetingParts {
    title: String,
    header_meta: Vec<String>,
    summary: String,
    notes: String,
    transcript_section: Vec<String>,
    saw_transcript_heading: bool,
    other_sections: Vec<String>,
}

fn render_editable_meeting_parts(parts: &EditableMeetingParts) -> String {
    let mut out = format!("# {}\n\n", parts.title);
    if !parts.header_meta.is_empty() {
        for meta_line in &parts.header_meta {
            out.push_str(meta_line);
            out.push('\n');
        }
        out.push('\n');
    }
    let clean_summary = sanitize_notes_headings(parts.summary.trim());
    if !clean_summary.is_empty() {
        out.push_str("## Summary\n\n");
        out.push_str(&clean_summary);
        out.push_str("\n\n");
    }
    let clean_notes = sanitize_notes_headings(parts.notes.trim());
    if !clean_notes.is_empty() {
        out.push_str("## Notes\n\n");
        out.push_str(&clean_notes);
        out.push_str("\n\n");
    }
    if parts.saw_transcript_heading {
        for tline in &parts.transcript_section {
            out.push_str(tline);
            out.push('\n');
        }
    } else {
        out.push_str("## Transcript\n\n");
    }
    if !parts.other_sections.is_empty() {
        if !out.ends_with("\n\n") {
            out.push('\n');
        }
        for oline in &parts.other_sections {
            out.push_str(oline);
            out.push('\n');
        }
    }
    out
}

fn parse_editable_meeting_parts(path: &Path, content: &str) -> EditableMeetingParts {
    let mut existing_title = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("Meeting")
        .to_string();
    let mut header_meta: Vec<String> = Vec::new();
    let mut summary_lines: Vec<String> = Vec::new();
    let mut notes_lines: Vec<String> = Vec::new();
    let mut transcript_section: Vec<String> = Vec::new();
    let mut other_sections: Vec<String> = Vec::new();

    #[derive(Copy, Clone, PartialEq, Eq)]
    enum Part {
        Header,
        Summary,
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
            if lower.contains("summary") {
                part = Part::Summary;
                continue;
            } else if lower.contains("note") {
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
            Part::Summary => {
                summary_lines.push(line.to_string());
            }
            Part::Notes => {
                notes_lines.push(line.to_string());
            }
            Part::Transcript => {
                transcript_section.push(line.to_string());
            }
            Part::Other => {
                other_sections.push(line.to_string());
            }
        }
    }

    EditableMeetingParts {
        title: existing_title,
        header_meta,
        summary: summary_lines.join("\n").trim().to_string(),
        notes: notes_lines.join("\n").trim().to_string(),
        transcript_section,
        saw_transcript_heading,
        other_sections,
    }
}

/// Lightweight check for whether `<project_root>/meetings/` contains at least one regular `.md`
/// transcript file (without reading file contents).
pub fn has_project_meetings(project_root: &Path) -> bool {
    let Ok(dir) = ensure_meetings_dir(project_root, false) else {
        return false;
    };
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return false;
    };
    entries.flatten().any(|entry| {
        entry
            .file_type()
            .map(|ft| !ft.is_symlink() && ft.is_file())
            .unwrap_or(false)
            && entry
                .path()
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("md"))
    })
}

/// Lists saved meeting transcript Markdown files in `<project_root>/meetings/`, newest first.
pub fn list_project_meetings(project_root: &Path) -> Vec<MeetingFileSummary> {
    let Ok(dir) = ensure_meetings_dir(project_root, false) else {
        return Vec::new();
    };
    let Ok(canon_meetings) = std::fs::canonicalize(&dir) else {
        return Vec::new();
    };
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_symlink() || !ft.is_file() {
            continue;
        }
        let path = entry.path();
        let Ok(canon_path) = std::fs::canonicalize(&path) else {
            continue;
        };
        if canon_path.parent() != Some(canon_meetings.as_path()) {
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
        let meta = std::fs::metadata(&canon_path).ok();
        let size_bytes = meta.as_ref().map(|m| m.len()).unwrap_or(0);
        let modified_unix = meta
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let content = std::fs::read_to_string(&canon_path).unwrap_or_default();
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

/// Full-text search across saved meeting transcripts strictly locked to `<project_root>/meetings/`.
///
/// Never follows symlinks and never traverses outside `<project_root>/meetings/`. Multi-word
/// queries match case-insensitively across title, summary, notes, and transcript lines (ranking
/// exact phrase matches, title/summary matches, frequency, and recency). An optional `speaker_filter`
/// restricts transcript-line matches to lines attributed to that speaker (case-insensitive substring).
pub fn search_project_meetings(
    project_root: &Path,
    query: &str,
    speaker_filter: Option<&str>,
    limit: usize,
) -> Vec<MeetingSearchHit> {
    let trimmed = query.trim();
    let speaker_needle = speaker_filter
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase);
    if (trimmed.is_empty() && speaker_needle.is_none()) || limit == 0 {
        return Vec::new();
    }
    let Ok(dir) = ensure_meetings_dir(project_root, false) else {
        return Vec::new();
    };
    let Ok(canon_meetings) = std::fs::canonicalize(&dir) else {
        return Vec::new();
    };
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };

    let phrase_lower = trimmed.to_ascii_lowercase();
    let terms: Vec<String> = phrase_lower
        .split_whitespace()
        .filter(|t| !t.is_empty())
        .map(str::to_string)
        .collect();

    let mut scored: Vec<(usize, MeetingSearchHit)> = Vec::new();

    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_symlink() || !ft.is_file() {
            continue;
        }
        let path = entry.path();
        let Ok(canon_path) = std::fs::canonicalize(&path) else {
            continue;
        };
        if canon_path.parent() != Some(canon_meetings.as_path()) {
            continue;
        }
        let is_md = path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("md"));
        if !is_md {
            continue;
        }
        let Ok(meta) = std::fs::metadata(&canon_path) else {
            continue;
        };
        if meta.len() > MAX_MEETING_SEARCH_FILE_BYTES {
            continue;
        }
        let modified_unix = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let Ok(content) = std::fs::read_to_string(&canon_path) else {
            continue;
        };

        let detail = parse_meeting_markdown(&path, project_root, &content);
        let filename = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default()
            .to_string();

        let mut total_matches = 0usize;
        let mut score = 0usize;
        let mut snippets: Vec<MeetingSearchSnippet> = Vec::new();
        let mut seen_terms: HashSet<usize> = HashSet::new();

        let matches_text = |text_lower: &str, seen: &mut HashSet<usize>| -> (bool, usize) {
            if terms.is_empty() {
                return (true, 1);
            }
            let mut local_hits = 0usize;
            for (ti, term) in terms.iter().enumerate() {
                if text_lower.contains(term.as_str()) {
                    seen.insert(ti);
                    local_hits += 1;
                }
            }
            let exact = !phrase_lower.is_empty() && text_lower.contains(&phrase_lower);
            if exact {
                (true, local_hits + 3)
            } else if local_hits > 0 {
                (true, local_hits)
            } else {
                (false, 0)
            }
        };

        // Check Title, Summary, and Notes when no speaker filter is restricting strictly to speaker turns.
        if speaker_needle.is_none() {
            let title_lower = detail.title.to_ascii_lowercase();
            let (hit, bonus) = matches_text(&title_lower, &mut seen_terms);
            if hit {
                total_matches += 1;
                score += bonus * 6;
                snippets.push(MeetingSearchSnippet {
                    section: "Title".to_string(),
                    timestamp_label: None,
                    start_secs: None,
                    speaker: None,
                    line: detail.title.clone(),
                });
            }

            for line in detail.summary.lines() {
                let t = line.trim();
                if t.is_empty() {
                    continue;
                }
                let lower = t.to_ascii_lowercase();
                let (hit, bonus) = matches_text(&lower, &mut seen_terms);
                if hit {
                    total_matches += 1;
                    score += bonus * 4;
                    if snippets.len() < 4 {
                        snippets.push(MeetingSearchSnippet {
                            section: "Summary".to_string(),
                            timestamp_label: None,
                            start_secs: None,
                            speaker: None,
                            line: t.chars().take(220).collect(),
                        });
                    }
                }
            }

            for line in detail.notes.lines() {
                let t = line.trim();
                if t.is_empty() {
                    continue;
                }
                let lower = t.to_ascii_lowercase();
                let (hit, bonus) = matches_text(&lower, &mut seen_terms);
                if hit {
                    total_matches += 1;
                    score += bonus * 3;
                    if snippets.len() < 4 {
                        snippets.push(MeetingSearchSnippet {
                            section: "Notes".to_string(),
                            timestamp_label: None,
                            start_secs: None,
                            speaker: None,
                            line: t.chars().take(220).collect(),
                        });
                    }
                }
            }
        }

        // Check every transcript line (supports both speaker filter and query terms).
        for line in &detail.lines {
            if let Some(ref sp_need) = speaker_needle {
                let matches_sp = line
                    .speaker
                    .as_deref()
                    .is_some_and(|s| s.to_ascii_lowercase().contains(sp_need.as_str()));
                if !matches_sp {
                    continue;
                }
            }
            let combined_lower = match &line.speaker {
                Some(sp) => format!("{} {}", sp.to_ascii_lowercase(), line.text.to_ascii_lowercase()),
                None => line.text.to_ascii_lowercase(),
            };
            let (hit, bonus) = matches_text(&combined_lower, &mut seen_terms);
            if hit {
                total_matches += 1;
                score += bonus * 2;
                if snippets.len() < 4 {
                    snippets.push(MeetingSearchSnippet {
                        section: "Transcript".to_string(),
                        timestamp_label: line.timestamp_label.clone(),
                        start_secs: line.start_secs,
                        speaker: line.speaker.clone(),
                        line: line.text.chars().take(220).collect(),
                    });
                }
            }
        }

        // For multi-term queries, require every query term to appear somewhere in the meeting.
        if total_matches == 0 || (!terms.is_empty() && seen_terms.len() < terms.len()) {
            continue;
        }

        scored.push((
            score,
            MeetingSearchHit {
                filename,
                title: detail.title,
                path,
                audio_path: detail.audio_path,
                duration_label: detail.duration_label,
                modified_unix,
                total_matches,
                snippets,
            },
        ));
    }

    scored.sort_by(|(sa, ha), (sb, hb)| {
        sb.cmp(sa)
            .then_with(|| hb.modified_unix.cmp(&ha.modified_unix))
            .then_with(|| hb.filename.cmp(&ha.filename))
    });
    scored.into_iter().take(limit).map(|(_, h)| h).collect()
}

/// Reads and parses a saved meeting transcript (`meetings/*.md`) along with its paired audio file
/// (if present) for the inline Desk viewer and audio player.
pub fn read_meeting_detail(path: &Path, project_root: &Path) -> anyhow::Result<MeetingDetail> {
    let (_, canon_transcript) = validate_meeting_transcript_path(project_root, path)?;
    let content = std::fs::read_to_string(&canon_transcript)
        .with_context(|| format!("reading meeting transcript {}", path.display()))?;
    Ok(parse_meeting_markdown(path, project_root, &content))
}

/// Updates the `# Title` and `## Notes` section of a saved meeting transcript inside
/// `<project_root>/meetings/`, preserving all header metadata, `## Summary`, and `## Transcript`.
pub fn update_meeting_metadata(
    project_root: &Path,
    transcript_path: &Path,
    new_title: &str,
    new_notes: &str,
) -> anyhow::Result<MeetingDetail> {
    let (_, canon_transcript) = validate_meeting_transcript_path(project_root, transcript_path)?;

    let content = std::fs::read_to_string(&canon_transcript)
        .with_context(|| format!("reading transcript {}", canon_transcript.display()))?;
    let mut parsed = parse_editable_meeting_parts(&canon_transcript, &content);

    let clean_title = new_title
        .lines()
        .next()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&parsed.title)
        .to_string();
    parsed.title = clean_title;
    parsed.notes = new_notes.trim().to_string();

    let out = render_editable_meeting_parts(&parsed);
    atomic_write_text(&canon_transcript, &out)
        .with_context(|| format!("writing transcript {}", canon_transcript.display()))?;
    read_meeting_detail(transcript_path, project_root)
}

/// Saves or replaces the durable `## Summary` section of a meeting transcript inside
/// `<project_root>/meetings/`, preserving title, header metadata, notes, and transcript.
pub fn save_meeting_summary(
    project_root: &Path,
    transcript_path: &Path,
    summary: &str,
) -> anyhow::Result<MeetingDetail> {
    let (_, canon_transcript) = validate_meeting_transcript_path(project_root, transcript_path)?;

    let content = std::fs::read_to_string(&canon_transcript)
        .with_context(|| format!("reading transcript {}", canon_transcript.display()))?;
    let mut parsed = parse_editable_meeting_parts(&canon_transcript, &content);
    parsed.summary = summary.trim().to_string();

    let out = render_editable_meeting_parts(&parsed);
    atomic_write_text(&canon_transcript, &out)
        .with_context(|| format!("writing transcript {}", canon_transcript.display()))?;
    read_meeting_detail(transcript_path, project_root)
}

/// Renames all occurrences of `old_speaker` to `new_speaker` inside the `## Transcript` section
/// of a saved meeting transcript (`meetings/*.md`).
pub fn rename_meeting_speaker(
    project_root: &Path,
    transcript_path: &Path,
    old_speaker: &str,
    new_speaker: &str,
) -> anyhow::Result<MeetingDetail> {
    let (_, canon_transcript) = validate_meeting_transcript_path(project_root, transcript_path)?;
    let old_clean = old_speaker.trim();
    let new_clean = new_speaker.trim();
    if old_clean.is_empty() || new_clean.is_empty() {
        bail!("Speaker name cannot be empty.");
    }
    if new_clean.contains('\n')
        || new_clean.contains('\r')
        || new_clean.contains(":**")
        || new_clean.contains(']')
    {
        bail!("Speaker name contains unsupported characters.");
    }

    let content = std::fs::read_to_string(&canon_transcript)
        .with_context(|| format!("reading transcript {}", canon_transcript.display()))?;
    let mut parsed = parse_editable_meeting_parts(&canon_transcript, &content);
    for line in &mut parsed.transcript_section {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("- **[")
            && let Some(close_bracket) = rest.find(']')
        {
            let ts = &rest[..close_bracket];
            let after_bracket = &rest[close_bracket + 1..];
            if let Some(bold_end) = after_bracket.find(":**") {
                let speaker = after_bracket[..bold_end].trim();
                if speaker == old_clean {
                    let text = after_bracket[bold_end + 3..].trim();
                    *line = format!("- **[{ts}] {new_clean}:** {text}");
                }
            }
        }
    }

    let out = render_editable_meeting_parts(&parsed);
    atomic_write_text(&canon_transcript, &out)
        .with_context(|| format!("writing transcript {}", canon_transcript.display()))?;
    read_meeting_detail(transcript_path, project_root)
}

/// Edits the text of the `line_index`-th transcript line (matching `MeetingDetail::lines`)
/// inside a saved meeting transcript (`meetings/*.md`). Passing empty text deletes that line.
pub fn edit_meeting_segment(
    project_root: &Path,
    transcript_path: &Path,
    line_index: usize,
    new_text: &str,
) -> anyhow::Result<MeetingDetail> {
    let (_, canon_transcript) = validate_meeting_transcript_path(project_root, transcript_path)?;
    let clean_text = new_text
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" ");

    let content = std::fs::read_to_string(&canon_transcript)
        .with_context(|| format!("reading transcript {}", canon_transcript.display()))?;
    let mut parsed = parse_editable_meeting_parts(&canon_transcript, &content);

    let mut seen_idx = 0usize;
    let mut target_raw_idx = None;
    for (raw_idx, line) in parsed.transcript_section.iter().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty()
            || trimmed.starts_with("## ")
            || trimmed == "_No speech transcribed yet._"
        {
            continue;
        }
        if seen_idx == line_index {
            target_raw_idx = Some(raw_idx);
            break;
        }
        seen_idx += 1;
    }

    let Some(raw_idx) = target_raw_idx else {
        bail!("Transcript line #{line_index} was not found.");
    };

    if clean_text.is_empty() {
        parsed.transcript_section.remove(raw_idx);
    } else {
        let existing = parse_transcript_line(parsed.transcript_section[raw_idx].trim());
        parsed.transcript_section[raw_idx] = match (&existing.timestamp_label, &existing.speaker) {
            (Some(ts), Some(sp)) => format!("- **[{ts}] {sp}:** {clean_text}"),
            (Some(ts), None) => format!("- **[{ts}]** {clean_text}"),
            (None, _) => format!("- {clean_text}"),
        };
    }

    let out = render_editable_meeting_parts(&parsed);
    atomic_write_text(&canon_transcript, &out)
        .with_context(|| format!("writing transcript {}", canon_transcript.display()))?;
    read_meeting_detail(transcript_path, project_root)
}

/// Safely deletes a saved meeting transcript inside `<project_root>/meetings/` along with any
/// paired recording audio file located inside `<project_root>/meetings/`.
///
/// External audio files located outside `meetings/` are never deleted. Returns `true` when a
/// paired recording audio file inside `meetings/` was also removed.
pub fn delete_project_meeting(project_root: &Path, transcript_path: &Path) -> anyhow::Result<bool> {
    let (canon_meetings, canon_transcript) =
        validate_meeting_transcript_path(project_root, transcript_path)?;

    // Check for any paired audio file BEFORE deleting the Markdown file (so header metadata is
    // readable), and only delete it if it is a regular non-symlink file strictly inside `meetings/`.
    let paired_in_meetings = read_meeting_detail(&canon_transcript, project_root)
        .ok()
        .and_then(|d| d.audio_path)
        .filter(|ap| {
            std::fs::symlink_metadata(ap)
                .map(|m| !m.file_type().is_symlink() && m.is_file())
                .unwrap_or(false)
        })
        .and_then(|ap| std::fs::canonicalize(&ap).ok())
        .filter(|canon_audio| {
            canon_audio.parent() == Some(canon_meetings.as_path())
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
    let mut summary_lines: Vec<String> = Vec::new();
    let mut notes_lines: Vec<String> = Vec::new();
    let mut transcript_lines: Vec<ParsedTranscriptLine> = Vec::new();

    #[derive(Copy, Clone, PartialEq, Eq)]
    enum Section {
        Header,
        Summary,
        Notes,
        Transcript,
        Other,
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
            if lower.contains("summary") {
                section = Section::Summary;
            } else if lower.contains("note") {
                section = Section::Notes;
            } else if lower.contains("transcript") {
                section = Section::Transcript;
            } else {
                section = Section::Other;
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
            Section::Summary => {
                summary_lines.push(raw_line.to_string());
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
            Section::Other => {}
        }
    }

    let audio_path = resolve_paired_audio_path(path, project_root, declared_audio.as_deref());
    let summary = summary_lines.join("\n").trim().to_string();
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
        summary,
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
    let canon_root = std::fs::canonicalize(project_root).ok()?;
    let check_contained = |p: PathBuf| -> Option<PathBuf> {
        let meta = std::fs::symlink_metadata(&p).ok()?;
        if meta.file_type().is_symlink() || !meta.is_file() || !is_supported_audio_file(&p) {
            return None;
        }
        let canon = std::fs::canonicalize(&p).ok()?;
        canon.starts_with(&canon_root).then_some(p)
    };

    // 1. Sibling `<stem>.wav` right beside the transcript (in-app recordings).
    let sibling_wav = transcript_path.with_extension("wav");
    if let Some(found) = check_contained(sibling_wav) {
        return Some(found);
    }
    // 2. Explicit `- **Audio:**` / `- **Source:**` path from header (must be a regular
    //    supported audio file strictly contained inside `project_root`).
    let raw = declared?.trim();
    if raw.is_empty() {
        return None;
    }
    let candidate = PathBuf::from(raw);
    if candidate.is_absolute() {
        let has_parent_dir = candidate
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir));
        if has_parent_dir {
            return None;
        }
        return check_contained(candidate);
    }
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
        text: trimmed.strip_prefix("- ").unwrap_or(trimmed).to_string(),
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
    let Ok(canon_root) = std::fs::canonicalize(project_root) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    collect_audio_files(project_root, &canon_root, project_root, 0, &mut out);
    out.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
    out.truncate(64);
    out
}

fn collect_audio_files(
    root: &Path,
    canon_root: &Path,
    dir: &Path,
    depth: usize,
    out: &mut Vec<ProjectAudioFile>,
) {
    if depth > 2 || out.len() >= 64 {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if out.len() >= 64 {
            break;
        }
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_symlink() {
            continue;
        }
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
        if ft.is_dir() {
            collect_audio_files(root, canon_root, &path, depth + 1, out);
        } else if ft.is_file() && is_supported_audio_file(&path) {
            let Ok(canon_path) = std::fs::canonicalize(&path) else {
                continue;
            };
            if !canon_path.starts_with(canon_root) {
                continue;
            }
            let rel_path = path
                .strip_prefix(root)
                .unwrap_or(&path)
                .to_string_lossy()
                .to_string();
            let size_bytes = std::fs::metadata(&canon_path).map(|m| m.len()).unwrap_or(0);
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
         - Use `transcribe_audio` to transcribe audio files inside the workspace (`.mp3`, `.m4a`, `.wav`, `.flac`, `.ogg`, `.mp4`, `.mov`) using the user's local Whisper/Parakeet model (with optional speaker diarization and custom vocabulary).\n\
         - Use `search_meetings` to full-text search saved meeting transcripts, notes, and summaries inside this project's `meetings/` folder (strictly scoped to this project; supports optional speaker filtering).\n\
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
                    "description": "Transcribe a local audio/media file inside this project using the installed local speech model (Whisper or Parakeet V3) with Silero VAD silence filtering and optional speaker diarization. Returns timestamped transcript text.",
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
                    "name": TOOL_SEARCH_MEETINGS,
                    "description": "Search across saved meeting transcripts, summaries, and notes inside THIS project's meetings/ folder (strictly locked to the current project folder). Returns ranked meetings with matching timestamped snippets.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "query": {
                                "type": "string",
                                "description": "Keywords or phrase to search for across meeting titles, summaries, notes, and transcripts."
                            },
                            "speaker": {
                                "type": "string",
                                "description": "Optional speaker name filter (e.g. 'You', 'Alice', 'Speaker 1', 'Other 2')."
                            },
                            "limit": {
                                "type": "integer",
                                "description": "Maximum number of matching meetings to return (default 10, max 25)."
                            }
                        },
                        "required": ["query"]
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
        matches!(
            name,
            TOOL_TRANSCRIBE_AUDIO | TOOL_READ_MEETING_TRANSCRIPT | TOOL_SEARCH_MEETINGS
        )
    }

    fn replay_policy(&self, name: &str) -> entropy::ReplayPolicy {
        match name {
            TOOL_READ_MEETING_TRANSCRIPT | TOOL_SEARCH_MEETINGS => entropy::ReplayPolicy::Safe,
            _ => entropy::ReplayPolicy::Unsafe,
        }
    }

    fn needs_approval(&self, _name: &str, _policy: ApprovalPolicy) -> bool {
        // Strictly scoped to project folders; never touches microphone/system audio or network.
        false
    }

    fn run(
        &self,
        name: &str,
        arguments: &str,
        cancel: tokio::sync::watch::Receiver<bool>,
        _on_output: Option<OutputCallback>,
    ) -> Pin<Box<dyn Future<Output = String> + Send>> {
        let name = name.to_string();
        let parsed_args: anyhow::Result<Value> = if arguments.trim().is_empty() {
            Ok(json!({}))
        } else {
            serde_json::from_str(arguments).context("parsing tool arguments JSON")
        };
        let speech = self.speech.clone();
        let project = self.project.clone();
        let read_only = self.read_only;
        Box::pin(async move {
            if *cancel.borrow() {
                return "error: cancelled".to_string();
            }
            let args = match parsed_args {
                Ok(v) => v,
                Err(err) => return format!("error: {err:#}"),
            };
            let res = match name.as_str() {
                TOOL_TRANSCRIBE_AUDIO => {
                    exec_transcribe(&speech, &project, read_only, &args, cancel).await
                }
                TOOL_READ_MEETING_TRANSCRIPT => {
                    tokio::task::spawn_blocking(move || exec_read_meeting(&speech, &project, &args))
                        .await
                        .unwrap_or_else(|e| Err(anyhow::anyhow!("meeting reader panicked: {e}")))
                }
                TOOL_SEARCH_MEETINGS => {
                    tokio::task::spawn_blocking(move || exec_search_meetings(&project, &args))
                        .await
                        .unwrap_or_else(|e| Err(anyhow::anyhow!("meeting search panicked: {e}")))
                }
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
    mut cancel_rx: tokio::sync::watch::Receiver<bool>,
) -> anyhow::Result<String> {
    let raw_path = args
        .get("path")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow::anyhow!("transcribe_audio requires a non-empty `path`"))?;

    let candidate = crate::docs::project_candidate_path(project, raw_path);
    crate::docs::reject_symlinks_under_project(project, &candidate)?;
    crate::docs::check_project_read_path(project, &candidate)?;
    let resolved = project.find(raw_path).ok_or_else(|| {
        anyhow::anyhow!(
            "Audio file '{raw_path}' was not found inside this project's allowed folders."
        )
    })?;
    crate::docs::check_project_read_path(project, &resolved)?;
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
        let stem = resolved
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("recording");
        let slug = slugify_filename(stem);
        let stamp = timestamp_file_prefix();
        let meetings_dir = project.main().join("meetings");
        crate::docs::check_project_write_path(project, &meetings_dir)?;
        let planned_transcript = meetings_dir.join(format!("{stamp}-{slug}.md"));
        crate::docs::check_project_write_path(project, &planned_transcript)?;
        Some(project.main())
    } else {
        None
    };

    let cancel_flag = Arc::new(AtomicBool::new(*cancel_rx.borrow()));
    let cancel_bridge_flag = cancel_flag.clone();
    let cancel_bridge = tokio::spawn(async move {
        while cancel_rx.changed().await.is_ok() {
            if *cancel_rx.borrow() {
                cancel_bridge_flag.store(true, Ordering::Relaxed);
                break;
            }
        }
    });
    struct AbortOnDrop(tokio::task::JoinHandle<()>);
    impl Drop for AbortOnDrop {
        fn drop(&mut self) {
            self.0.abort();
        }
    }
    let _bridge_guard = AbortOnDrop(cancel_bridge);

    let scope = Some(VocabularyScope::from_project_kind(project.kind));
    let (result, saved_path) = speech
        .transcribe_audio_file_with_context(
            &resolved,
            language,
            save_root,
            scope,
            None,
            false,
            Some(cancel_flag),
        )
        .await?;

    let canon_root = std::fs::canonicalize(project.main()).unwrap_or_else(|_| project.main().to_path_buf());
    let mut out = String::new();
    out.push_str(&format!(
        "Transcribed `{}` ({}, model: {}, language: {}, VAD: {})\n",
        resolved
            .strip_prefix(&canon_root)
            .or_else(|_| resolved.strip_prefix(project.main()))
            .unwrap_or(&resolved)
            .display(),
        format_timestamp(result.duration_secs),
        result.model_name,
        language_label(&result.language),
        result.vad_used,
    ));
    if let Some(saved) = saved_path {
        let rel = saved
            .strip_prefix(&canon_root)
            .or_else(|_| saved.strip_prefix(project.main()))
            .unwrap_or(&saved);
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
    } else if body.chars().nth(MAX_TOOL_TRANSCRIPT_CHARS).is_some() {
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

    crate::docs::check_project_read_path(project, &project.main().join("meetings"))?;

    if filename.is_none()
        && let Some(active) = speech.active_meeting()
        && active.project_id == project.id
    {
        crate::docs::check_project_read_path(project, &active.transcript_path)?;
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
        let found = meetings
            .iter()
            .find(|m| m.filename == name || m.title.eq_ignore_ascii_case(name))
            .ok_or_else(|| {
                let available: Vec<&str> = meetings
                    .iter()
                    .filter(|m| crate::docs::check_project_read_path(project, &m.path).is_ok())
                    .take(10)
                    .map(|m| m.filename.as_str())
                    .collect();
                anyhow::anyhow!(
                    "Meeting transcript '{name}' not found. Available: {}",
                    available.join(", ")
                )
            })?;
        crate::docs::check_project_read_path(project, &found.path)?;
        found
    } else if let Some(first_visible) = meetings
        .iter()
        .find(|m| crate::docs::check_project_read_path(project, &m.path).is_ok())
    {
        first_visible
    } else {
        // Every saved meeting matched a hidden path rule; return the policy error explicitly.
        crate::docs::check_project_read_path(project, &meetings[0].path)?;
        &meetings[0]
    };

    let (_, canon_path) = validate_meeting_transcript_path(project.main(), &chosen.path)?;
    crate::docs::check_project_read_path(project, &canon_path)?;
    let content = std::fs::read_to_string(&canon_path)
        .with_context(|| format!("reading {}", chosen.path.display()))?;
    if content.chars().nth(MAX_TOOL_TRANSCRIPT_CHARS).is_some() {
        let truncated: String = content.chars().take(MAX_TOOL_TRANSCRIPT_CHARS).collect();
        Ok(format!(
            "File: `meetings/{}`\n\n{}\n\n[Truncated — use `read` with line offsets on `meetings/{}` to inspect further.]",
            chosen.filename, truncated, chosen.filename
        ))
    } else {
        Ok(format!("File: `meetings/{}`\n\n{}", chosen.filename, content))
    }
}

fn exec_search_meetings(project: &Project, args: &Value) -> anyhow::Result<String> {
    let query = args
        .get("query")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .unwrap_or("");
    let speaker = args
        .get("speaker")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if query.is_empty() && speaker.is_none() {
        bail!("search_meetings requires a non-empty `query` (or `speaker` filter).");
    }
    let limit = args
        .get("limit")
        .and_then(|v| v.as_u64())
        .map(|n| (n as usize).clamp(1, 25))
        .unwrap_or(10);

    crate::docs::check_project_read_path(project, &project.main().join("meetings"))?;
    let mut hits = search_project_meetings(project.main(), query, speaker, limit);
    hits.retain(|h| crate::docs::check_project_read_path(project, &h.path).is_ok());
    if hits.is_empty() {
        let mut msg = format!("No meetings matched \"{query}\"");
        if let Some(sp) = speaker {
            msg.push_str(&format!(" (speaker: {sp})"));
        }
        msg.push_str(" inside this project's `meetings/` folder.");
        return Ok(msg);
    }

    let mut out = format!(
        "Found {} matching meeting{} in `meetings/`:\n\n",
        hits.len(),
        if hits.len() == 1 { "" } else { "s" }
    );
    for (idx, hit) in hits.iter().enumerate() {
        let dur = hit
            .duration_label
            .as_deref()
            .map(|d| format!(" · {d}"))
            .unwrap_or_default();
        out.push_str(&format!(
            "{}. **{}** (`meetings/{}`{dur} · {} match{})\n",
            idx + 1,
            hit.title,
            hit.filename,
            hit.total_matches,
            if hit.total_matches == 1 { "" } else { "es" },
        ));
        for snip in &hit.snippets {
            let prefix = match (&snip.timestamp_label, &snip.speaker) {
                (Some(ts), Some(sp)) => format!("[{ts}] {sp}: "),
                (Some(ts), None) => format!("[{ts}] "),
                (None, Some(sp)) => format!("[{}] {sp}: ", snip.section),
                (None, None) => format!("[{}] ", snip.section),
            };
            out.push_str(&format!("   - {prefix}{}\n", snip.line));
        }
        out.push('\n');
    }
    out.push_str("Use `read_meeting_transcript` with `filename` to read a full meeting transcript.");
    Ok(out)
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
                seg.display_speaker(),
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
         - **VAD:** {}\n",
        format_timestamp(result.duration_secs),
        result.model_name,
        language_label(&result.language),
        result.vad_used,
    );
    if let Some(n) = result.speaker_count
        && n > 1
    {
        out.push_str(&format!("- **Diarization:** {n} speakers detected\n"));
    }
    out.push_str("\n## Transcript\n\n");
    if result.segments.is_empty() {
        out.push_str(&result.text);
        out.push('\n');
    } else {
        for seg in &result.segments {
            if seg.speaker_label.is_some()
                || matches!(seg.speaker, SpeakerChannel::You | SpeakerChannel::Other)
            {
                out.push_str(&format!(
                    "- **[{}] {}:** {}\n",
                    seg.timestamp_label(),
                    seg.display_speaker(),
                    seg.text
                ));
            } else {
                out.push_str(&format!("- **[{}]** {}\n", seg.timestamp_label(), seg.text));
            }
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
    let clean_notes = sanitize_notes_headings(notes.trim());
    if !clean_notes.is_empty() {
        out.push_str("## Notes\n\n");
        out.push_str(&clean_notes);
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
                seg.display_speaker(),
                seg.text
            ));
        }
    }
    atomic_write_text(path, &out)?;
    Ok(())
}

/// Normalizes custom vocabulary terms: trims whitespace & bullet markers, deduplicates
/// case-insensitively while preserving first-seen casing and order, and enforces length/count caps.
pub fn normalize_vocabulary_terms(raw: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for item in raw {
        let term = item
            .trim()
            .trim_matches(|c| c == '"' || c == '\'')
            .trim_start_matches(['-', '*', '•', '#'])
            .trim();
        if term.is_empty() || term.chars().count() > 80 {
            continue;
        }
        // Reject control chars / newlines inside a single term.
        let clean: String = term
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        if clean.is_empty() {
            continue;
        }
        let key = clean.to_ascii_lowercase();
        if seen.insert(key) {
            out.push(clean);
            if out.len() >= MAX_VOCAB_TERMS_PER_SCOPE {
                break;
            }
        }
    }
    out
}

/// Parses free-form user input or flat text/CSV lines into normalized vocabulary terms.
pub fn parse_flat_vocabulary(raw: &str) -> Vec<String> {
    let mut collected = Vec::new();
    let mut first_non_empty = true;
    for line in raw.lines() {
        let t = line.trim();
        if t.is_empty() || t.starts_with('#') {
            continue;
        }
        // Skip common CSV/TSV header lines on the very first non-empty line.
        if first_non_empty {
            first_non_empty = false;
            let header = t
                .split([',', '\t', ';'])
                .next()
                .unwrap_or("")
                .trim()
                .trim_matches('"')
                .to_ascii_lowercase();
            if matches!(header.as_str(), "term" | "terms" | "word" | "words" | "vocabulary") {
                continue;
            }
        }
        for part in t.split([',', ';', '\t']) {
            let clean = part.trim();
            if !clean.is_empty() {
                collected.push(clean.to_string());
            }
        }
    }
    normalize_vocabulary_terms(&collected)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParsedVocabularyImport {
    Flat(Vec<String>),
    Bundle(VocabularyBundle),
}

/// Auto-detects JSON array (`["PR", "SwiftUI"]`), JSON multi-scope bundle
/// (`{"shared": [...], "coding": [...], "office": [...]}`), JSON object with `"vocabulary"` /
/// `"terms"` array, CSV/TSV, or plain text (one term per line or comma/semicolon-separated).
pub fn parse_vocabulary_import(raw: &str) -> anyhow::Result<ParsedVocabularyImport> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(ParsedVocabularyImport::Flat(Vec::new()));
    }
    if (trimmed.starts_with('[') || trimmed.starts_with('{'))
        && let Ok(val) = serde_json::from_str::<Value>(trimmed)
    {
        if let Some(arr) = val.as_array() {
            let terms: Vec<String> = arr
                .iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect();
            return Ok(ParsedVocabularyImport::Flat(normalize_vocabulary_terms(&terms)));
        }
        if let Some(obj) = val.as_object() {
            if obj.contains_key("shared")
                || obj.contains_key("coding")
                || obj.contains_key("office")
            {
                let extract = |key: &str| -> Vec<String> {
                    obj.get(key)
                        .and_then(Value::as_array)
                        .map(|arr| {
                            arr.iter()
                                .filter_map(|v| v.as_str().map(str::to_string))
                                .collect::<Vec<_>>()
                        })
                        .unwrap_or_default()
                };
                return Ok(ParsedVocabularyImport::Bundle(VocabularyBundle {
                    shared: normalize_vocabulary_terms(&extract("shared")),
                    coding: normalize_vocabulary_terms(&extract("coding")),
                    office: normalize_vocabulary_terms(&extract("office")),
                }));
            }
            for key in ["vocabulary", "terms", "words", "custom_vocabulary"] {
                if let Some(arr) = obj.get(key).and_then(Value::as_array) {
                    let terms: Vec<String> = arr
                        .iter()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .collect();
                    return Ok(ParsedVocabularyImport::Flat(normalize_vocabulary_terms(&terms)));
                }
            }
        }
    }
    Ok(ParsedVocabularyImport::Flat(parse_flat_vocabulary(trimmed)))
}

pub fn export_vocabulary_txt(terms: &[String]) -> String {
    let mut out = String::new();
    for term in terms {
        out.push_str(term);
        out.push('\n');
    }
    out
}

pub fn export_vocabulary_json(terms: &[String]) -> String {
    serde_json::to_string_pretty(terms).unwrap_or_else(|_| "[]".to_string())
}

pub fn export_vocabulary_bundle_json(bundle: &VocabularyBundle) -> String {
    serde_json::to_string_pretty(bundle).unwrap_or_else(|_| "{}".to_string())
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
    // Deterministic UTC timestamp `YYYY-MM-DD-HHMMSS` without extra timezone deps.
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
    fn speech_tool_provider_declares_all_tools() {
        let dir = std::env::temp_dir().join(format!("superviser-speech-tp-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let manager = Arc::new(SpeechManager::new(Paths::at(&dir), EventBus::new()));
        let project = Project::new(dir.clone());
        let provider = SpeechToolProvider::new(manager, project, false);
        assert!(provider.handles(TOOL_TRANSCRIBE_AUDIO));
        assert!(provider.handles(TOOL_READ_MEETING_TRANSCRIPT));
        assert!(provider.handles(TOOL_SEARCH_MEETINGS));
        assert_eq!(provider.definitions().len(), 3);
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

    #[cfg(unix)]
    #[test]
    fn speech_blocks_symlink_and_external_audio_escapes() {
        use std::os::unix::fs::symlink;

        let base = std::env::temp_dir().join(format!(
            "superviser-speech-sec-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let proj = base.join("project");
        let outside = base.join("outside");
        std::fs::create_dir_all(proj.join("meetings")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();

        let secret = outside.join("secret.txt");
        std::fs::write(&secret, "TOP SECRET").unwrap();
        symlink(&secret, proj.join("meetings/leak.md")).unwrap();

        let secret_wav = outside.join("private.wav");
        std::fs::write(&secret_wav, b"wav").unwrap();
        symlink(&secret_wav, proj.join("leak.wav")).unwrap();

        assert!(list_project_meetings(&proj).is_empty());
        assert!(!has_project_meetings(&proj));
        assert!(read_meeting_detail(&proj.join("meetings/leak.md"), &proj).is_err());
        assert!(list_project_audio_files(&proj).is_empty());

        // Absolute `- **Source:**` outside project_root must NOT resolve.
        let md = proj.join("meetings/legit.md");
        std::fs::write(
            &md,
            format!(
                "# Legit\n\n- **Source:** `{}`\n\n## Transcript\n\n- **[00:01]** Hi\n\n## Summary\n\n- Keep me\n",
                secret_wav.display()
            ),
        )
        .unwrap();
        let detail = read_meeting_detail(&md, &proj).unwrap();
        assert!(detail.audio_path.is_none());
        // `## Summary` should not pollute `detail.lines`.
        assert_eq!(detail.lines.len(), 1);
        // `## ` headings typed in notes are downgraded so they stay inside Notes.
        let updated = update_meeting_metadata(&proj, &md, "Legit", "Line 1\n## Sub\nLine 2").unwrap();
        assert!(updated.notes.contains("### Sub"));
        assert_eq!(updated.lines.len(), 1);

        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn saves_summary_renames_speakers_and_edits_segments_cleanly() {
        let dir =
            std::env::temp_dir().join(format!("superviser-speech-edit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("meetings")).unwrap();

        let md = dir.join("meetings/2026-12-12-review.md");
        std::fs::write(
            &md,
            "# Design Review\n\n- **Model:** Parakeet\n\n## Notes\n\nCheck onboarding\n\n## Transcript\n\n- **[00:02] You:** Welcome to the review.\n- **[00:10] Other:** Thanks, let's check the mockup.\n- **[00:18] Other:** Ship it Friday.\n",
        )
        .unwrap();

        // Save durable summary and verify notes + transcript remain intact.
        let with_sum =
            save_meeting_summary(&dir, &md, "### Decisions\n- Ship onboarding Friday.").unwrap();
        assert_eq!(with_sum.summary, "### Decisions\n- Ship onboarding Friday.");
        assert_eq!(with_sum.notes, "Check onboarding");
        assert_eq!(with_sum.lines.len(), 3);

        // Rename `Other` -> `Alice` across all matching lines.
        let renamed = rename_meeting_speaker(&dir, &md, "Other", "Alice").unwrap();
        assert_eq!(renamed.lines[0].speaker.as_deref(), Some("You"));
        assert_eq!(renamed.lines[1].speaker.as_deref(), Some("Alice"));
        assert_eq!(renamed.lines[2].speaker.as_deref(), Some("Alice"));
        assert_eq!(renamed.summary, "### Decisions\n- Ship onboarding Friday.");

        // Edit line 1 text while keeping timestamp & speaker.
        let edited = edit_meeting_segment(&dir, &md, 1, "Thanks, let's review the final mockup.").unwrap();
        assert_eq!(edited.lines[1].timestamp_label.as_deref(), Some("00:10"));
        assert_eq!(edited.lines[1].speaker.as_deref(), Some("Alice"));
        assert_eq!(edited.lines[1].text, "Thanks, let's review the final mockup.");

        // Deleting a segment by passing blank text removes just that line.
        let deleted = edit_meeting_segment(&dir, &md, 2, "   ").unwrap();
        assert_eq!(deleted.lines.len(), 2);

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn scoped_vocabulary_import_export_and_context_hint() {
        let dir =
            std::env::temp_dir().join(format!("superviser-vocab-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let paths = Paths::at(dir.clone());
        let speech = SpeechManager::new(paths, EventBus::new());

        speech
            .add_vocabulary_terms(VocabularyScope::Shared, "Truls Aagedal, Agent Superviser")
            .unwrap();
        speech
            .add_vocabulary_terms(VocabularyScope::Coding, "PR, Git, SwiftUI, pr")
            .unwrap();
        speech
            .add_vocabulary_terms(VocabularyScope::Office, "EBITDA, Q4 Roadmap")
            .unwrap();

        let s = speech.settings();
        assert_eq!(s.custom_vocabulary, vec!["Truls Aagedal", "Agent Superviser"]);
        assert_eq!(s.coding_vocabulary, vec!["PR", "Git", "SwiftUI"]);
        assert_eq!(s.office_vocabulary, vec!["EBITDA", "Q4 Roadmap"]);

        // Coding context gets Shared + Coding (not Office); Office context gets Shared + Office (not Coding).
        let coding_hint = speech
            .compose_context_hint(Some(VocabularyScope::Coding), None)
            .unwrap();
        assert!(coding_hint.contains("SwiftUI"));
        assert!(coding_hint.contains("Truls Aagedal"));
        assert!(!coding_hint.contains("EBITDA"));

        let office_hint = speech
            .compose_context_hint(Some(VocabularyScope::Office), Some("Board sync"))
            .unwrap();
        assert!(office_hint.contains("EBITDA"));
        assert!(office_hint.contains("Truls Aagedal"));
        assert!(office_hint.contains("Board sync"));
        assert!(!office_hint.contains("SwiftUI"));

        // Export multi-scope JSON bundle and import into a fresh SpeechManager.
        let bundle_path = dir.join("vocab-all.json");
        let exported = speech.export_vocabulary_file(&bundle_path, None).unwrap();
        assert_eq!(exported, 7);

        let dir2 =
            std::env::temp_dir().join(format!("superviser-vocab-test2-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir2);
        std::fs::create_dir_all(&dir2).unwrap();
        let speech2 = SpeechManager::new(Paths::at(dir2.clone()), EventBus::new());
        let (added, total) = speech2
            .import_vocabulary_file(&bundle_path, VocabularyScope::Shared, false)
            .unwrap();
        assert_eq!((added, total), (7, 7));
        assert_eq!(speech2.settings().coding_vocabulary, vec!["PR", "Git", "SwiftUI"]);
        assert_eq!(speech2.settings().office_vocabulary, vec!["EBITDA", "Q4 Roadmap"]);

        // CSV import into Office scope skips header row and merges cleanly.
        let csv_path = dir.join("office.csv");
        std::fs::write(&csv_path, "term\nOKR\nARR, MRR\n").unwrap();
        let (added_csv, total_csv) = speech2
            .import_vocabulary_file(&csv_path, VocabularyScope::Office, false)
            .unwrap();
        assert_eq!(added_csv, 3);
        assert_eq!(total_csv, 5);

        std::fs::remove_dir_all(&dir).ok();
        std::fs::remove_dir_all(&dir2).ok();
    }

    #[test]
    fn search_project_meetings_is_locked_to_project_meetings_dir() {
        let base =
            std::env::temp_dir().join(format!("superviser-msearch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let proj_a = base.join("proj-a");
        let proj_b = base.join("proj-b");
        std::fs::create_dir_all(proj_a.join("meetings")).unwrap();
        std::fs::create_dir_all(proj_b.join("meetings")).unwrap();

        std::fs::write(
            proj_a.join("meetings/2026-12-10-arch.md"),
            "# Architecture Sync\n\n- **Duration:** 15:00\n\n## Summary\n\nDecided on SQLite cache.\n\n## Transcript\n\n- **[00:12] You:** Let's review SwiftUI rendering.\n- **[01:05] Alice:** The SQLite cache cut latency by half.\n",
        )
        .unwrap();
        std::fs::write(
            proj_a.join("meetings/2026-12-11-budget.md"),
            "# Q4 Budget\n\n## Transcript\n\n- **[00:05] Bob:** Revenue targets look solid.\n",
        )
        .unwrap();
        // Another project's secret meeting (must NEVER appear in proj_a search).
        let secret_b = proj_b.join("meetings/2026-12-12-secret.md");
        std::fs::write(
            &secret_b,
            "# Secret Project B\n\n## Transcript\n\n- **[00:01] Eve:** SQLite cache secret token.\n",
        )
        .unwrap();
        // Even a symlink planted inside proj_a/meetings pointing to proj_b must be ignored.
        #[cfg(unix)]
        let _ = std::os::unix::fs::symlink(
            &secret_b,
            proj_a.join("meetings/2026-12-12-escape.md"),
        );

        let hits = search_project_meetings(&proj_a, "SQLite cache", None, 10);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].filename, "2026-12-10-arch.md");
        assert!(hits[0].total_matches >= 2);
        assert!(hits[0].snippets.iter().any(|s| s.timestamp_label.as_deref() == Some("01:05")));

        // Speaker filter narrows matches to that speaker's lines only.
        let alice_hits = search_project_meetings(&proj_a, "SQLite", Some("Alice"), 10);
        assert_eq!(alice_hits.len(), 1);
        let bob_hits = search_project_meetings(&proj_a, "SQLite", Some("Bob"), 10);
        assert!(bob_hits.is_empty());

        std::fs::remove_dir_all(&base).ok();
    }

    #[tokio::test]
    async fn speech_tools_enforce_hidden_write_protected_paths_and_symlinks() {
        let base = std::env::temp_dir().join(format!(
            "superviser-speech-policy-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let data_dir = base.join("data");
        let proj_dir = base.join("proj");
        std::fs::create_dir_all(proj_dir.join("secrets")).unwrap();
        std::fs::create_dir_all(proj_dir.join("public")).unwrap();
        std::fs::create_dir_all(proj_dir.join("meetings")).unwrap();
        std::fs::write(proj_dir.join("secrets/call.wav"), b"RIFF0000WAVE").unwrap();
        std::fs::write(proj_dir.join("public/ok.wav"), b"RIFF0000WAVE").unwrap();
        std::fs::write(
            proj_dir.join("meetings/2026-12-12-secret.md"),
            "# Secret Board\n\n## Transcript\n\n- **[00:01] Alice:** confidential roadmap\n",
        )
        .unwrap();
        std::fs::write(
            proj_dir.join("meetings/2026-12-11-public.md"),
            "# Public Sync\n\n## Transcript\n\n- **[00:01] Bob:** public roadmap\n",
        )
        .unwrap();

        let speech = Arc::new(SpeechManager::new(
            Paths::at(&data_dir),
            EventBus::new(),
        ));
        let (_tx, cancel_rx) = tokio::sync::watch::channel(false);

        let mut project = Project::new(proj_dir.clone());
        project.hidden_paths = vec!["secrets/".into(), "meetings/*secret*.md".into()];
        project.write_protected_paths = vec!["meetings/".into()];

        // 1. Hidden audio file is rejected before transcription.
        let err_hidden_audio = exec_transcribe(
            &speech,
            &project,
            false,
            &json!({ "path": "secrets/call.wav", "save_transcript": false }),
            cancel_rx.clone(),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(
            err_hidden_audio.contains("hidden path rule"),
            "got: {err_hidden_audio}"
        );

        // 2. Write-protected meetings/ blocks saving transcripts via transcribe_audio.
        let err_wp = exec_transcribe(
            &speech,
            &project,
            false,
            &json!({ "path": "public/ok.wav", "save_transcript": true }),
            cancel_rx.clone(),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err_wp.contains("write-protected"), "got: {err_wp}");

        // 3. Symlinked audio file and symlinked parent segment are rejected.
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            symlink(proj_dir.join("secrets/call.wav"), proj_dir.join("public/link.wav")).unwrap();
            symlink(proj_dir.join("secrets"), proj_dir.join("sym_dir")).unwrap();

            assert!(
                exec_transcribe(
                    &speech,
                    &project,
                    false,
                    &json!({ "path": "public/link.wav", "save_transcript": false }),
                    cancel_rx.clone(),
                )
                .await
                .is_err()
            );
            assert!(
                exec_transcribe(
                    &speech,
                    &project,
                    false,
                    &json!({ "path": "sym_dir/call.wav", "save_transcript": false }),
                    cancel_rx.clone(),
                )
                .await
                .is_err()
            );
        }

        // 4. Hidden individual meeting file is blocked by read_meeting_transcript and omitted from search_meetings.
        let err_hidden_meeting = exec_read_meeting(
            &speech,
            &project,
            &json!({ "filename": "2026-12-12-secret.md" }),
        )
        .unwrap_err()
        .to_string();
        assert!(
            err_hidden_meeting.contains("hidden path rule"),
            "got: {err_hidden_meeting}"
        );

        let search_out = exec_search_meetings(&project, &json!({ "query": "roadmap" })).unwrap();
        assert!(search_out.contains("2026-12-11-public.md"));
        assert!(!search_out.contains("2026-12-12-secret.md"));

        // 5. Hiding the entire meetings/ directory blocks both read_meeting_transcript and search_meetings.
        project.hidden_paths = vec!["meetings/".into()];
        assert!(exec_read_meeting(&speech, &project, &json!({})).is_err());
        assert!(exec_search_meetings(&project, &json!({ "query": "roadmap" })).is_err());

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn voice_live_pause_window_gives_slow_and_dangling_speech_more_time() {
        let short_confirm = voice_live_pause_window("Yes, send it.");
        let normal_sentence = voice_live_pause_window("Put this into the presentation");
        let dangling_thought = voice_live_pause_window("Put this into the");
        let trailing_comma = voice_live_pause_window("Put this into the presentation,");

        assert!(short_confirm < normal_sentence);
        assert!(normal_sentence < dangling_thought);
        assert_eq!(dangling_thought, trailing_comma);
    }
}
