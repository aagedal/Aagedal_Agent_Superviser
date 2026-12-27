//! Curated speech-to-text (STT) model catalog, language metadata, filtering, and downloads.
//!
//! Modeled after Handy's language-first model picker: users select a language (or Auto) and
//! immediately see which local Whisper and Parakeet V3 models support it best, along with their
//! disk size, compute backend (GPU vs CPU), and install status.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use anyhow::{Context, bail};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use tokio::io::AsyncWriteExt;

/// Bundled Silero VAD v4 ONNX weights (~1.7 MB, MIT license) embedded directly in the binary
/// so neural silence filtering works out of the box with zero downloads.
pub const BUNDLED_SILERO_VAD_V4: &[u8] = include_bytes!("../assets/silero_vad_v4.onnx");

static SILERO_TMP_SEQ: AtomicU64 = AtomicU64::new(1);
static SPEECH_DOWNLOAD_LOCKS: OnceLock<Mutex<HashMap<PathBuf, Weak<tokio::sync::Mutex<()>>>>> =
    OnceLock::new();

fn speech_download_lock(dir: &Path) -> Arc<tokio::sync::Mutex<()>> {
    let mut map = SPEECH_DOWNLOAD_LOCKS
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    map.retain(|_, v| v.strong_count() > 0);
    if let Some(existing) = map.get(dir).and_then(Weak::upgrade) {
        return existing;
    }
    let lock = Arc::new(tokio::sync::Mutex::new(()));
    map.insert(dir.to_path_buf(), Arc::downgrade(&lock));
    lock
}

/// Materializes the bundled Silero VAD v4 ONNX file into `<speech_models_dir>/silero-vad-v4/silero_vad_v4.onnx`
/// if not already present (idempotent, checked by exact byte length).
pub fn ensure_bundled_silero_vad(speech_models_dir: &Path) -> anyhow::Result<PathBuf> {
    let dest = SILERO_VAD_SPEC.primary_file(speech_models_dir);
    if let Ok(meta) = std::fs::metadata(&dest)
        && meta.is_file()
        && meta.len() == BUNDLED_SILERO_VAD_V4.len() as u64
    {
        return Ok(dest);
    }
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating {}", parent.display()))?;
    }
    let seq = SILERO_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = dest.with_extension(format!("onnx.{}.{seq}.tmp", std::process::id()));
    if let Err(err) = std::fs::write(&tmp, BUNDLED_SILERO_VAD_V4) {
        let _ = std::fs::remove_file(&tmp);
        return Err(err)
            .with_context(|| format!("writing bundled Silero VAD to {}", tmp.display()));
    }
    #[cfg(target_os = "windows")]
    let _ = std::fs::remove_file(&dest);
    if let Err(err) = std::fs::rename(&tmp, &dest) {
        let _ = std::fs::remove_file(&tmp);
        return Err(err)
            .with_context(|| format!("finalizing bundled Silero VAD at {}", dest.display()));
    }
    Ok(dest)
}

/// Engine backend for a speech-to-text model.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpeechBackend {
    /// OpenAI Whisper via `transcribe.cpp` (Metal GPU on Apple Silicon, CPU/Vulkan on Linux).
    Whisper,
    /// OpenAI Whisper via `whisper.cpp` Core ML encoder offload (Apple Neural Engine encoder +
    /// CPU decoder, 0% GPU contention on Apple Silicon Macs).
    WhisperCoreMl,
    /// Universal GGUF ASR model via `transcribe.cpp` (Cohere Transcribe 2.0, Parakeet Unified, Canary, Nemotron, Qwen3-ASR, etc.).
    TranscribeCpp,
    /// NVIDIA Parakeet TDT via ONNX Runtime (very fast on CPU; leaves GPU/VRAM free for LLMs).
    Parakeet,
    /// NVIDIA Parakeet TDT via native Apple Core ML targeting the Neural Engine
    /// (`MLComputeUnitsCPUAndNeuralEngine`, 0% GPU on Apple Silicon Macs).
    ParakeetCoreMl,
    /// FunAudioLLM SenseVoice via ONNX Runtime (fast CJK + English).
    SenseVoice,
    /// NVIDIA Canary via ONNX Runtime (multilingual European).
    Canary,
    /// Useful Sensors Moonshine via ONNX Runtime (lightweight English).
    Moonshine,
    /// Cohere Transcribe via ONNX Runtime.
    Cohere,
    /// Freya Voice Miskal (looped Conformer + ternary LM) pure-Rust CPU engine (~6–8 MB models).
    Miskal,
    /// Silero VAD v4 ONNX voice activity detector (bundled).
    SileroVad,
}

/// Hardware execution runner bucket used for filtering speech models in Settings → Speech.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpeechRunner {
    #[default]
    All,
    /// Apple Neural Engine via Core ML (0% Metal GPU contention on Apple Silicon).
    NeuralEngine,
    /// Metal GPU (macOS) or GPU/CPU via `transcribe.cpp` (Whisper GGML / GGUF ASR).
    Gpu,
    /// Fast CPU inference (ONNX Runtime / pure-Rust Miskal, 0% GPU contention).
    Cpu,
}

impl SpeechRunner {
    pub fn label(self) -> &'static str {
        match self {
            Self::All => "All runners",
            Self::NeuralEngine => "Neural Engine",
            Self::Gpu => {
                if cfg!(target_os = "macos") {
                    "Metal GPU"
                } else {
                    "GPU / CPU"
                }
            }
            Self::Cpu => "CPU",
        }
    }

    pub fn matches_backend(self, backend: SpeechBackend) -> bool {
        match self {
            Self::All => true,
            _ => backend.runner() == self,
        }
    }
}

impl SpeechBackend {
    pub fn runner(self) -> SpeechRunner {
        match self {
            Self::ParakeetCoreMl | Self::WhisperCoreMl => SpeechRunner::NeuralEngine,
            Self::Whisper | Self::TranscribeCpp => SpeechRunner::Gpu,
            Self::Parakeet
            | Self::SenseVoice
            | Self::Canary
            | Self::Moonshine
            | Self::Cohere
            | Self::Miskal
            | Self::SileroVad => SpeechRunner::Cpu,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Whisper => "Whisper",
            Self::WhisperCoreMl => "Whisper ANE",
            Self::TranscribeCpp => "GGUF",
            Self::Parakeet => "Parakeet",
            Self::ParakeetCoreMl => "Parakeet ANE",
            Self::SenseVoice => "SenseVoice",
            Self::Canary => "Canary",
            Self::Moonshine => "Moonshine",
            Self::Cohere => "Cohere",
            Self::Miskal => "Miskal",
            Self::SileroVad => "Silero VAD",
        }
    }

    pub fn hardware_badge(self) -> &'static str {
        match self {
            Self::Whisper | Self::TranscribeCpp => {
                if cfg!(target_os = "macos") {
                    "Metal GPU"
                } else {
                    "GPU / CPU"
                }
            }
            Self::Parakeet | Self::SenseVoice | Self::Canary | Self::Moonshine | Self::Cohere => {
                "Fast CPU (ONNX)"
            }
            Self::ParakeetCoreMl | Self::WhisperCoreMl => "Neural Engine (0% GPU)",
            Self::Miskal => "Ultra-light CPU",
            Self::SileroVad => "Built-in (ONNX)",
        }
    }
}

/// A speech model discovered dynamically in an external app's models folder (e.g. Handy).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoveredSpeechModel {
    /// Stable identifier (either a curated catalog ID when matched, or `external:<app>:<name>`).
    pub id: String,
    /// Human-readable display name.
    pub name: String,
    pub backend: SpeechBackend,
    /// App that owns the files on disk (e.g. `"Handy"`).
    pub app: String,
    /// Path to load: file path for Whisper GGML, directory path for ONNX engines.
    pub load_path: PathBuf,
    pub size_bytes: u64,
    /// `true` if ONNX model uses FP32 (`encoder-model.onnx`) instead of Int8 (`encoder-model.int8.onnx`).
    pub is_fp32: bool,
    /// `true` if ONNX model uses Int4 quantization (e.g. `cohere-encoder.int4.onnx`).
    #[serde(default)]
    pub is_int4: bool,
    /// Whether passing an explicit language code is supported.
    pub supports_language_hint: bool,
    /// Supported ISO-639-1 codes (`empty` = Whisper's full 99-language multilingual set).
    pub languages: Vec<String>,
    /// Optional curated catalog ID if this external model matches one of [`SPEECH_MODELS`].
    pub curated_id: Option<String>,
}

impl DiscoveredSpeechModel {
    pub fn supports_language(&self, lang_code: &str) -> bool {
        let code = lang_code.trim().to_ascii_lowercase();
        if code.is_empty() || code == "auto" {
            return true;
        }
        if self.languages.is_empty() {
            return WHISPER_ALL_LANGUAGES.contains(&code.as_str());
        }
        self.languages.iter().any(|l| l == &code)
    }
}

/// One downloadable file belonging to a speech model.
#[derive(Debug, Clone, Copy)]
pub struct ModelArtifact {
    /// Relative filename inside the model directory.
    pub filename: &'static str,
    /// Primary download URL (and optional fallback mirrors).
    pub urls: &'static [&'static str],
    /// Approximate size in bytes (used for disk-space checks and UI display).
    pub approx_bytes: u64,
}

/// Where an installed speech model lives on disk.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SpeechModelSource {
    /// Downloaded and managed by Agent Superviser inside `<data>/speech/models/`.
    Managed,
    /// Discovered in place from another installed app (e.g. Handy). Never copied or deleted.
    External { app: String },
}

/// Resolved on-disk location for an installed speech model (either managed or discovered in Handy).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedSpeechModel {
    /// Path to load: directory for Parakeet ONNX models, single file for Whisper GGML / Silero ONNX.
    pub load_path: PathBuf,
    pub source: SpeechModelSource,
    pub size_bytes: u64,
}

/// Curated speech model entry.
#[derive(Debug, Clone, Copy)]
pub struct SpeechModelSpec {
    pub id: &'static str,
    pub name: &'static str,
    pub backend: SpeechBackend,
    pub summary: &'static str,
    /// Approximate total download size in bytes.
    pub approx_bytes: u64,
    /// Estimated peak RAM while transcribing, in bytes.
    pub approx_ram_bytes: u64,
    /// Supported ISO-639-1 language codes. Empty means all 99+ Whisper languages.
    pub languages: &'static [&'static str],
    /// Whether the model supports explicit language prompting (Whisper) vs built-in multilingual auto (Parakeet v3).
    pub supports_language_hint: bool,
    /// Whether this model is highlighted as a top pick.
    pub recommended: bool,
    /// Files to download into `<speech_models_dir>/<id>/`.
    pub files: &'static [ModelArtifact],
    /// Alternate filenames/folder names used by external apps like Handy (`com.pais.handy/models/`).
    pub external_aliases: &'static [&'static str],
}

impl SpeechModelSpec {
    /// Stable family identifier used to group size/quantization/runner variants into one card
    /// with a variant dropdown in Settings → Speech → Discover.
    pub fn family_id(&self) -> &'static str {
        if self.id.starts_with("nb-whisper-") {
            "nb-whisper"
        } else if self.id.starts_with("kb-whisper-") {
            "kb-whisper"
        } else if self.id.starts_with("whisper-") {
            "whisper"
        } else if self.id.starts_with("parakeet-") {
            "parakeet-v3"
        } else if self.id.starts_with("cohere-transcribe-2") {
            "cohere-transcribe-2"
        } else if self.id.starts_with("voxtral-mini-4b-realtime") {
            "voxtral-mini-4b-realtime"
        } else if self.id.starts_with("miskal-") {
            "miskal-en"
        } else {
            self.id
        }
    }

    /// Display name for the grouped model family card.
    pub fn family_name(&self) -> &'static str {
        match self.family_id() {
            "whisper" => "Whisper Multilingual",
            "nb-whisper" => "NB-Whisper (Norwegian)",
            "kb-whisper" => "KB-Whisper (Swedish)",
            "parakeet-v3" => "Parakeet TDT 0.6B v3",
            "cohere-transcribe-2" => "Cohere Transcribe 2.0",
            "voxtral-mini-4b-realtime" => "Voxtral Mini 4B Realtime",
            "miskal-en" => "Miskal English",
            _ => self.name,
        }
    }

    /// Short variant label shown inside the family's size/runner dropdown menu.
    pub fn variant_label(&self) -> &'static str {
        match self.id {
            PARAKEET_V3_COREML_ID => "Core ML · Neural Engine (0% GPU)",
            PARAKEET_V3_ID => "Int8 · Fast CPU (ONNX)",
            COHERE_TRANSCRIBE_2_ID => "2B · Q5_K_M",
            COHERE_TRANSCRIBE_2_NANO_ID => "Nano 450M · Q8_0",
            VOXTRAL_MINI_4B_REALTIME_Q4_ID => "4B · Q4_K_M (Recommended)",
            VOXTRAL_MINI_4B_REALTIME_Q5_ID => "4B · Q5_K_M",
            VOXTRAL_MINI_4B_REALTIME_Q8_ID => "4B · Q8_0",
            MISKAL_EN_LM_ID => "English + LM · 7.7 MB CPU",
            WHISPER_TURBO_Q5_COREML_ID => "Large v3 Turbo · Q5_0 · Neural Engine",
            "whisper-large-v3-turbo-coreml" => "Large v3 Turbo · Full F16 · Neural Engine",
            WHISPER_MEDIUM_Q5_COREML_ID => "Medium · Q5_0 · Neural Engine",
            WHISPER_SMALL_Q5_COREML_ID => "Small · Q5_1 · Neural Engine",
            WHISPER_BASE_COREML_ID => "Base · F16 · Neural Engine",
            WHISPER_TURBO_Q5_ID => "Large v3 Turbo · Q5_0",
            "whisper-large-v3-turbo" => "Large v3 Turbo · Full F16",
            "whisper-medium-q5_0" => "Medium · Q5_0",
            "whisper-small-q5_1" => "Small · Q5_1",
            "whisper-base" => "Base · F16",
            NB_WHISPER_LARGE_Q5_COREML_ID => "Large · Q5_0 · Neural Engine",
            "nb-whisper-large-coreml" => "Large · Full F16 · Neural Engine",
            NB_WHISPER_LARGE_VERBATIM_Q5_COREML_ID => "Large Verbatim · Q5_0 · Neural Engine",
            "nb-whisper-large-verbatim-coreml" => "Large Verbatim · Full F16 · Neural Engine",
            NB_WHISPER_MEDIUM_Q5_COREML_ID => "Medium · Q5_0 · Neural Engine",
            NB_WHISPER_SMALL_Q5_COREML_ID => "Small · Q5_0 · Neural Engine",
            "nb-whisper-base-q5_0-coreml" => "Base · Q5_0 · Neural Engine",
            "nb-whisper-tiny-q5_0-coreml" => "Tiny · Q5_0 · Neural Engine",
            NB_WHISPER_LARGE_Q5_ID => "Large · Q5_0 (Recommended)",
            NB_WHISPER_LARGE_VERBATIM_Q5_ID => "Large Verbatim · Q5_0",
            "nb-whisper-large" => "Large · Full F16",
            NB_WHISPER_MEDIUM_Q5_ID => "Medium · Q5_0",
            NB_WHISPER_SMALL_Q5_ID => "Small · Q5_0",
            "nb-whisper-base-q5_0" => "Base · Q5_0",
            "nb-whisper-tiny-q5_0" => "Tiny · Q5_0",
            KB_WHISPER_LARGE_Q5_COREML_ID => "Large · Q5_0 · Neural Engine",
            "kb-whisper-large-coreml" => "Large · Full F16 · Neural Engine",
            KB_WHISPER_MEDIUM_Q5_COREML_ID => "Medium · Q5_0 · Neural Engine",
            KB_WHISPER_SMALL_Q5_COREML_ID => "Small · Q5_0 · Neural Engine",
            "kb-whisper-base-q5_0-coreml" => "Base · Q5_0 · Neural Engine",
            "kb-whisper-tiny-q5_0-coreml" => "Tiny · Q5_0 · Neural Engine",
            KB_WHISPER_LARGE_Q5_ID => "Large · Q5_0 (Recommended)",
            "kb-whisper-large" => "Large · Full F16",
            KB_WHISPER_MEDIUM_Q5_ID => "Medium · Q5_0",
            KB_WHISPER_SMALL_Q5_ID => "Small · Q5_0",
            "kb-whisper-base-q5_0" => "Base · Q5_0",
            "kb-whisper-tiny-q5_0" => "Tiny · Q5_0",
            _ => self.name,
        }
    }

    /// Returns `true` if this model supports `lang_code` (`"auto"` matches every STT model).
    pub fn supports_language(&self, lang_code: &str) -> bool {
        if self.backend == SpeechBackend::SileroVad {
            return true;
        }
        let code = lang_code.trim().to_ascii_lowercase();
        if code.is_empty() || code == "auto" {
            return true;
        }
        if self.languages.is_empty() {
            // Empty list denotes Whisper's full 99-language multilingual set.
            return WHISPER_ALL_LANGUAGES.contains(&code.as_str());
        }
        self.languages.contains(&code.as_str())
    }

    /// Directory where this model's files live on disk.
    pub fn dir(&self, speech_models_dir: &Path) -> PathBuf {
        speech_models_dir.join(self.id)
    }

    /// Primary file path (used for single-file Whisper GGML, GGUF, or Silero ONNX models).
    pub fn primary_file(&self, speech_models_dir: &Path) -> PathBuf {
        let dir = self.dir(speech_models_dir);
        self.files
            .first()
            .map(|f| dir.join(f.filename))
            .unwrap_or(dir)
    }

    /// Path passed to the engine loader when this curated model is installed under `speech_models_dir`:
    /// single file for Whisper / GGUF (`TranscribeCpp`) / Silero VAD, directory for multi-file ONNX & Miskal models.
    pub fn managed_load_path(&self, speech_models_dir: &Path) -> PathBuf {
        match self.backend {
            SpeechBackend::Parakeet
            | SpeechBackend::ParakeetCoreMl
            | SpeechBackend::SenseVoice
            | SpeechBackend::Canary
            | SpeechBackend::Moonshine
            | SpeechBackend::Cohere
            | SpeechBackend::Miskal => self.dir(speech_models_dir),
            SpeechBackend::Whisper
            | SpeechBackend::WhisperCoreMl
            | SpeechBackend::TranscribeCpp
            | SpeechBackend::SileroVad => self.primary_file(speech_models_dir),
        }
    }

    /// Returns `true` if every required artifact exists inside Agent Superviser's own models dir.
    pub fn is_managed_installed(&self, speech_models_dir: &Path) -> bool {
        let dir = self.dir(speech_models_dir);
        !self.files.is_empty()
            && self.files.iter().all(|f| is_artifact_present(&dir, f.filename))
    }

    /// Resolves this model on disk—checking Agent Superviser's managed directory first, then
    /// external apps like Handy and Hugging Face Hub cache directories in place (never copying or
    /// modifying external files).
    pub fn resolve_location(&self, speech_models_dir: &Path) -> Option<ResolvedSpeechModel> {
        self.resolve_location_with_dirs(
            speech_models_dir,
            &external_speech_model_dirs(),
            &hf_hub_cache_dirs(),
        )
    }

    /// Deterministic version of [`Self::resolve_location`] for testing with explicit external dirs.
    pub fn resolve_location_with_external_dirs(
        &self,
        speech_models_dir: &Path,
        external_dirs: &[(&str, PathBuf)],
    ) -> Option<ResolvedSpeechModel> {
        self.resolve_location_with_dirs(speech_models_dir, external_dirs, &[])
    }

    /// Deterministic version of [`Self::resolve_location`] accepting explicit external app and
    /// Hugging Face Hub cache directories.
    pub fn resolve_location_with_dirs(
        &self,
        speech_models_dir: &Path,
        external_dirs: &[(&str, PathBuf)],
        hf_hub_dirs: &[PathBuf],
    ) -> Option<ResolvedSpeechModel> {
        if self.is_managed_installed(speech_models_dir) {
            let load_path = self.managed_load_path(speech_models_dir);
            return Some(ResolvedSpeechModel {
                load_path,
                source: SpeechModelSource::Managed,
                size_bytes: self.managed_bytes(speech_models_dir),
            });
        }

        for (app_name, root) in external_dirs {
            if !root.is_dir() {
                continue;
            }
            if let Some(found) = self.find_in_external_dir(root, app_name) {
                return Some(found);
            }
        }

        if !hf_hub_dirs.is_empty() {
            let mut seen = std::collections::HashSet::new();
            let mut hf_found = Vec::new();
            for hub_dir in hf_hub_dirs {
                if !hub_dir.is_dir() {
                    continue;
                }
                discover_hf_hub_speech_models_in(hub_dir, &mut seen, &mut hf_found);
            }
            if let Some(found) = hf_found
                .into_iter()
                .find(|m| m.curated_id.as_deref() == Some(self.id))
            {
                return Some(ResolvedSpeechModel {
                    load_path: found.load_path,
                    source: SpeechModelSource::External { app: found.app },
                    size_bytes: found.size_bytes,
                });
            }
        }
        None
    }

    fn find_in_external_dir(&self, root: &Path, app_name: &str) -> Option<ResolvedSpeechModel> {
        match self.backend {
            SpeechBackend::ParakeetCoreMl => {
                let mut candidates: Vec<&str> = Vec::with_capacity(1 + self.external_aliases.len());
                candidates.push(self.id);
                candidates.extend_from_slice(self.external_aliases);
                for folder in candidates {
                    for dir in [root.join(folder), root.join(folder).join(folder)] {
                        if dir.is_dir()
                            && crate::coreml_parakeet::ParakeetCoreMlLayout::is_valid_dir(&dir)
                        {
                            return Some(ResolvedSpeechModel {
                                size_bytes: dir_size_bytes_recursive(&dir),
                                load_path: dir,
                                source: SpeechModelSource::External {
                                    app: (*app_name).to_string(),
                                },
                            });
                        }
                    }
                }
                None
            }
            SpeechBackend::Parakeet
            | SpeechBackend::SenseVoice
            | SpeechBackend::Canary
            | SpeechBackend::Moonshine
            | SpeechBackend::Cohere
            | SpeechBackend::Miskal => {
                // Check `<root>/<id>/` and `<root>/<alias>/` containing all required ONNX files.
                let mut candidates: Vec<&str> = Vec::with_capacity(1 + self.external_aliases.len());
                candidates.push(self.id);
                candidates.extend_from_slice(self.external_aliases);
                for folder in candidates {
                    // Also handle nested archive extraction `<root>/<folder>/<folder>/`.
                    for dir in [root.join(folder), root.join(folder).join(folder)] {
                        if dir.is_dir()
                            && self.files.iter().all(|f| {
                                std::fs::metadata(dir.join(f.filename))
                                    .map(|m| m.is_file() && m.len() > 0)
                                    .unwrap_or(false)
                            })
                        {
                            let size_bytes: u64 = self
                                .files
                                .iter()
                                .filter_map(|f| std::fs::metadata(dir.join(f.filename)).ok())
                                .map(|m| m.len())
                                .sum();
                            return Some(ResolvedSpeechModel {
                                load_path: dir,
                                source: SpeechModelSource::External {
                                    app: (*app_name).to_string(),
                                },
                                size_bytes,
                            });
                        }
                    }
                }
                None
            }
            SpeechBackend::WhisperCoreMl => {
                let mut names: Vec<&str> = Vec::new();
                if let Some(primary) = self.files.first() {
                    names.push(primary.filename);
                }
                names.extend_from_slice(self.external_aliases);
                for fname in names {
                    for candidate in [root.join(fname), root.join(self.id).join(fname)] {
                        if let Ok(layout) = crate::coreml_whisper::WhisperCoreMlLayout::resolve(&candidate) {
                            let bin_bytes = std::fs::metadata(&layout.model_bin)
                                .map(|m| m.len())
                                .unwrap_or(0);
                            let enc_bytes = dir_size_bytes_recursive(&layout.encoder_mlmodelc);
                            return Some(ResolvedSpeechModel {
                                load_path: layout.model_bin,
                                source: SpeechModelSource::External {
                                    app: (*app_name).to_string(),
                                },
                                size_bytes: bin_bytes.saturating_add(enc_bytes),
                            });
                        }
                    }
                }
                None
            }
            SpeechBackend::Whisper | SpeechBackend::TranscribeCpp | SpeechBackend::SileroVad => {
                let mut names: Vec<&str> = Vec::new();
                if let Some(primary) = self.files.first() {
                    names.push(primary.filename);
                }
                names.extend_from_slice(self.external_aliases);
                for fname in names {
                    // Check directly in `<root>/<fname>` (Handy's layout) and `<root>/<id>/<fname>`.
                    for candidate in [root.join(fname), root.join(self.id).join(fname)] {
                        if let Ok(meta) = std::fs::metadata(&candidate)
                            && meta.is_file()
                            && meta.len() > 0
                        {
                            return Some(ResolvedSpeechModel {
                                load_path: candidate,
                                source: SpeechModelSource::External {
                                    app: (*app_name).to_string(),
                                },
                                size_bytes: meta.len(),
                            });
                        }
                    }
                }
                None
            }
        }
    }

    /// Returns `true` if this model is available on disk (either managed or discovered in Handy).
    pub fn is_installed(&self, speech_models_dir: &Path) -> bool {
        self.resolve_location(speech_models_dir).is_some()
    }

    /// Total bytes occupied on disk inside Agent Superviser's managed directory.
    pub fn managed_bytes(&self, speech_models_dir: &Path) -> u64 {
        let dir = self.dir(speech_models_dir);
        self.files
            .iter()
            .map(|f| artifact_bytes(&dir, f.filename))
            .sum()
    }

    /// Total bytes occupied on disk (managed or external).
    pub fn installed_bytes(&self, speech_models_dir: &Path) -> u64 {
        self.resolve_location(speech_models_dir)
            .map(|r| r.size_bytes)
            .unwrap_or(0)
    }
}

/// Returns standard directories where external local STT apps (currently Handy) store downloaded
/// Whisper, Parakeet, SenseVoice, Canary, Moonshine, and Cohere models. Used read-only in place.
pub fn external_speech_model_dirs() -> Vec<(&'static str, PathBuf)> {
    let mut dirs: Vec<(&'static str, PathBuf)> = Vec::new();
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    let home = std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("USERPROFILE")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        });

    #[cfg(target_os = "macos")]
    {
        if let Some(ref h) = home {
            dirs.push((
                "Handy",
                h.join("Library/Application Support/com.pais.handy/models"),
            ));
            dirs.push(("Handy", h.join("Library/Application Support/Handy/models")));
            dirs.push(("Handy", h.join("Library/Caches/com.pais.handy/models")));
        }
        dirs.push((
            "Handy",
            PathBuf::from("/Applications/Handy.app/Contents/Resources/resources/models"),
        ));
    }

    #[cfg(target_os = "linux")]
    {
        if let Ok(xdg_data) = std::env::var("XDG_DATA_HOME")
            && !xdg_data.trim().is_empty()
        {
            dirs.push(("Handy", PathBuf::from(&xdg_data).join("com.pais.handy/models")));
            dirs.push(("Handy", PathBuf::from(xdg_data).join("Handy/models")));
        }
        if let Ok(xdg_cfg) = std::env::var("XDG_CONFIG_HOME")
            && !xdg_cfg.trim().is_empty()
        {
            dirs.push(("Handy", PathBuf::from(&xdg_cfg).join("com.pais.handy/models")));
            dirs.push(("Handy", PathBuf::from(xdg_cfg).join("Handy/models")));
        }
        if let Some(ref h) = home {
            dirs.push(("Handy", h.join(".local/share/com.pais.handy/models")));
            dirs.push(("Handy", h.join(".config/com.pais.handy/models")));
            dirs.push(("Handy", h.join(".local/share/Handy/models")));
            dirs.push(("Handy", h.join(".config/Handy/models")));
        }
    }

    #[cfg(target_os = "windows")]
    {
        if let Ok(appdata) = std::env::var("APPDATA")
            && !appdata.trim().is_empty()
        {
            dirs.push(("Handy", PathBuf::from(&appdata).join("com.pais.handy\\models")));
            dirs.push(("Handy", PathBuf::from(appdata).join("Handy\\models")));
        }
    }

    dirs
}

/// Returns Hugging Face Hub cache directories (`$HF_HOME/hub`, `~/.cache/huggingface/hub`)
/// where newer Handy (`transcribe.cpp`) stores downloaded `handy-computer/*-gguf` speech models.
pub fn hf_hub_cache_dirs() -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(hf_home) = std::env::var("HF_HOME")
        && !hf_home.trim().is_empty()
    {
        out.push(PathBuf::from(hf_home).join("hub"));
    }
    if let Ok(hub_cache) = std::env::var("HUGGINGFACE_HUB_CACHE")
        && !hub_cache.trim().is_empty()
    {
        let p = PathBuf::from(hub_cache);
        if !out.contains(&p) {
            out.push(p);
        }
    }
    let home = std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("USERPROFILE")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        });
    if let Some(h) = home {
        let def = h.join(".cache/huggingface/hub");
        if !out.contains(&def) {
            out.push(def);
        }
    }
    out
}

/// Scans all external STT app directories (Handy's legacy `com.pais.handy/models/` AND
/// Handy's Hugging Face Hub GGUF cache `models--handy-computer--*` / `models--ggerganov--whisper.cpp`)
/// and returns every compatible model found on disk. Never copies or modifies external files.
pub fn discover_external_speech_models() -> Vec<DiscoveredSpeechModel> {
    let mut found = discover_external_speech_models_in(&external_speech_model_dirs());
    let mut seen_paths: std::collections::HashSet<PathBuf> = found
        .iter()
        .map(|m| std::fs::canonicalize(&m.load_path).unwrap_or_else(|_| m.load_path.clone()))
        .collect();
    for hub_dir in hf_hub_cache_dirs() {
        discover_hf_hub_speech_models_in(&hub_dir, &mut seen_paths, &mut found);
    }
    found.sort_by(|a, b| a.name.cmp(&b.name));
    found
}

/// Scans one Hugging Face Hub cache root (`.../hub/`) for Handy GGUF speech repos
/// (`models--handy-computer--*`) and `models--ggerganov--whisper.cpp`.
pub fn discover_hf_hub_speech_models_in(
    hub_dir: &Path,
    seen: &mut std::collections::HashSet<PathBuf>,
    out: &mut Vec<DiscoveredSpeechModel>,
) {
    let Ok(entries) = std::fs::read_dir(hub_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let repo_dir = entry.path();
        if !repo_dir.is_dir() {
            continue;
        }
        let dir_name = entry.file_name().to_string_lossy().to_string();
        let lower_repo = dir_name.to_ascii_lowercase();
        let is_handy_gguf = lower_repo.starts_with("models--handy-computer--");
        let is_whisper_cpp = lower_repo == "models--ggerganov--whisper.cpp";
        let is_miskal = lower_repo == "models--freyavoice--miskal-en";
        if !is_handy_gguf && !is_whisper_cpp && !is_miskal {
            continue;
        }

        let snapshots_dir = repo_dir.join("snapshots");
        let Ok(snaps) = std::fs::read_dir(&snapshots_dir) else {
            continue;
        };
        for snap in snaps.flatten() {
            let snap_path = snap.path();
            if !snap_path.is_dir() {
                continue;
            }
            if is_miskal {
                let has = |f: &str| {
                    std::fs::metadata(snap_path.join(f))
                        .map(|m| m.is_file() && m.len() > 0)
                        .unwrap_or(false)
                };
                if has("miskal-en.lct2") && has("spm-en-1024-v1.model") {
                    let canon = std::fs::canonicalize(&snap_path).unwrap_or_else(|_| snap_path.clone());
                    if seen.insert(canon) {
                        let has_lm = has("miskal-en-lm.tlm");
                        let size_bytes = ["miskal-en.lct2", "spm-en-1024-v1.model", "miskal-en-lm.tlm"]
                            .iter()
                            .filter_map(|f| std::fs::metadata(snap_path.join(f)).ok())
                            .map(|m| m.len())
                            .sum();
                        out.push(DiscoveredSpeechModel {
                            id: if has_lm {
                                MISKAL_EN_LM_ID.to_string()
                            } else {
                                "external:hf-cache:miskal-en".to_string()
                            },
                            name: if has_lm {
                                "Miskal English (7.7 MB)".to_string()
                            } else {
                                "Miskal English Fast (5.9 MB)".to_string()
                            },
                            backend: SpeechBackend::Miskal,
                            app: "HF Cache".to_string(),
                            load_path: snap_path,
                            size_bytes,
                            is_fp32: false,
                            is_int4: false,
                            supports_language_hint: false,
                            languages: vec!["en".to_string()],
                            curated_id: has_lm.then(|| MISKAL_EN_LM_ID.to_string()),
                        });
                    }
                }
                continue;
            }
            let Ok(files) = std::fs::read_dir(&snap_path) else {
                continue;
            };
            for file in files.flatten() {
                let fpath = file.path();
                let fname = file.file_name().to_string_lossy().to_string();
                let lower_f = fname.to_ascii_lowercase();
                if lower_f.starts_with('.') || lower_f.ends_with(".part") || lower_f.ends_with(".partial") {
                    continue;
                }
                let Ok(meta) = std::fs::metadata(&fpath) else {
                    continue;
                };
                if !meta.is_file() || meta.len() == 0 {
                    continue;
                }
                let canon = std::fs::canonicalize(&fpath).unwrap_or_else(|_| fpath.clone());

                if is_handy_gguf
                    && lower_f.ends_with(".gguf")
                    && is_asr_gguf_filename(&lower_repo, &lower_f)
                {
                    if !seen.insert(canon) {
                        continue;
                    }
                    let model = build_handy_gguf_discovered("Handy", &fname, fpath, meta.len());
                    out.push(model);
                } else if is_whisper_cpp
                    && lower_f.ends_with(".bin")
                    && let Some(model) = inspect_whisper_bin_file("HF Cache", &fpath, &fname)
                    && seen.insert(canon)
                {
                    out.push(model);
                }
            }
        }
    }
}

/// Returns `false` for non-ASR `transcribe.cpp` auxiliary GGUFs (speaker diarization, VAD,
/// language-ID, or turn-detection models) so they never show up as transcription models.
fn is_asr_gguf_filename(repo_lower: &str, file_lower: &str) -> bool {
    const NON_ASR_PATTERNS: &[&str] = &[
        "diar",
        "sortformer",
        "silero",
        "lang-id",
        "langid",
        "voxlingua",
        "smart-turn",
        "smart_turn",
        "-turn",
        "_turn",
        "-vad",
        "_vad",
    ];
    for pat in NON_ASR_PATTERNS {
        if repo_lower.contains(pat) || file_lower.contains(pat) {
            return false;
        }
    }
    !(file_lower.starts_with("vad-") || file_lower.starts_with("vad_"))
}

fn has_gguf_magic(path: &Path) -> bool {
    use std::io::Read;
    let Ok(mut f) = std::fs::File::open(path) else {
        return false;
    };
    let mut magic = [0u8; 4];
    f.read_exact(&mut magic).is_ok() && &magic == b"GGUF"
}

fn build_handy_gguf_discovered(
    app_name: &str,
    filename: &str,
    load_path: PathBuf,
    size_bytes: u64,
) -> DiscoveredSpeechModel {
    let lower = filename.to_ascii_lowercase();
    let stem = filename.trim_end_matches(".gguf").trim_end_matches(".GGUF");
    let display = stem
        .replace(['-', '_'], " ")
        .split_whitespace()
        .map(|w| {
            let mut cs = w.chars();
            match cs.next() {
                Some(first) => format!("{}{}", first.to_ascii_uppercase(), cs.as_str()),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ");

    let curated_id = SPEECH_MODELS
        .iter()
        .find(|spec| {
            spec.backend == SpeechBackend::TranscribeCpp
                && (spec.files.iter().any(|f| f.filename.eq_ignore_ascii_case(filename))
                    || spec
                        .external_aliases
                        .iter()
                        .any(|a| a.eq_ignore_ascii_case(filename)))
        })
        .map(|s| s.id.to_string());

    let (supports_language_hint, languages) = if lower.contains("cohere") {
        (
            true,
            COHERE_TRANSCRIBE_2_LANGUAGES
                .iter()
                .map(|s| (*s).to_string())
                .collect(),
        )
    } else if lower.contains("voxtral") && lower.contains("realtime") {
        (
            false,
            VOXTRAL_MINI_4B_REALTIME_LANGUAGES
                .iter()
                .map(|s| (*s).to_string())
                .collect(),
        )
    } else if lower.contains("whisper") {
        let en_only = lower.contains("-en-") || lower.contains(".en");
        (
            !en_only,
            if en_only {
                vec!["en".to_string()]
            } else {
                Vec::new()
            },
        )
    } else if lower.contains("parakeet") && (lower.contains("en") || lower.contains("v2")) {
        (false, vec!["en".to_string()])
    } else if lower.contains("parakeet") && lower.contains("v3") {
        (
            false,
            PARAKEET_V3_LANGUAGES.iter().map(|s| (*s).to_string()).collect(),
        )
    } else if lower.contains("canary-180m") {
        (
            true,
            vec!["en".into(), "de".into(), "es".into(), "fr".into()],
        )
    } else if lower.contains("canary") {
        (
            true,
            PARAKEET_V3_LANGUAGES.iter().map(|s| (*s).to_string()).collect(),
        )
    } else if lower.contains("nemotron") || lower.contains("moonshine") {
        (false, vec!["en".to_string()])
    } else {
        (true, Vec::new())
    };

    let display_name = curated_id
        .as_deref()
        .and_then(find_model)
        .map(|s| s.name.to_string())
        .unwrap_or(display);

    DiscoveredSpeechModel {
        id: curated_id
            .clone()
            .unwrap_or_else(|| format!("external:{}:{}", slug_id(app_name), slug_id(stem))),
        name: display_name,
        backend: SpeechBackend::TranscribeCpp,
        app: app_name.to_string(),
        load_path,
        size_bytes,
        is_fp32: false,
        is_int4: false,
        supports_language_hint,
        languages,
        curated_id,
    }
}

/// Deterministic version of [`discover_external_speech_models`] for testing.
pub fn discover_external_speech_models_in(
    roots: &[(&str, PathBuf)],
) -> Vec<DiscoveredSpeechModel> {
    let mut found: Vec<DiscoveredSpeechModel> = Vec::new();
    let mut seen_paths: std::collections::HashSet<PathBuf> = std::collections::HashSet::new();

    for (app_name, root) in roots {
        if !root.is_dir() {
            continue;
        }
        scan_external_speech_dir(app_name, root, 0, &mut seen_paths, &mut found);
    }
    found.sort_by(|a, b| a.name.cmp(&b.name));
    found
}

fn scan_external_speech_dir(
    app_name: &str,
    dir: &Path,
    depth: usize,
    seen: &mut std::collections::HashSet<PathBuf>,
    out: &mut Vec<DiscoveredSpeechModel>,
) {
    if depth > 2 {
        return;
    }

    // First check if `dir` itself is a self-contained ONNX model directory.
    if depth > 0
        && let Some(model) = inspect_onnx_model_dir(app_name, dir)
    {
        let canon = std::fs::canonicalize(&model.load_path).unwrap_or_else(|_| model.load_path.clone());
        if seen.insert(canon) {
            out.push(model);
        }
        return;
    }

    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with('.') || name.ends_with(".part") || name.ends_with(".partial") {
            continue;
        }
        if path.is_dir() {
            scan_external_speech_dir(app_name, &path, depth + 1, seen, out);
        } else if path.is_file() {
            if let Some(model) = inspect_whisper_bin_file(app_name, &path, &name) {
                let canon = std::fs::canonicalize(&model.load_path)
                    .unwrap_or_else(|_| model.load_path.clone());
                if seen.insert(canon) {
                    out.push(model);
                }
            } else {
                let lower_name = name.to_ascii_lowercase();
                if lower_name.ends_with(".gguf")
                    && is_asr_gguf_filename("", &lower_name)
                    && let Ok(meta) = std::fs::metadata(&path)
                    && meta.len() > 0
                    && has_gguf_magic(&path)
                {
                    let canon = std::fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
                    if seen.insert(canon) {
                        out.push(build_handy_gguf_discovered(
                            app_name,
                            &name,
                            path,
                            meta.len(),
                        ));
                    }
                }
            }
        }
    }
}

fn inspect_whisper_bin_file(
    app_name: &str,
    path: &Path,
    filename: &str,
) -> Option<DiscoveredSpeechModel> {
    let lower = filename.to_ascii_lowercase();
    if !lower.ends_with(".bin") {
        return None;
    }
    let meta = std::fs::metadata(path).ok()?;
    if meta.len() == 0 {
        return None;
    }
    // Real Whisper GGML models are at least ~30 MB (tiny is ~75 MB; skip tiny sidecar files).
    if meta.len() < 10_000_000 && !lower.contains("whisper") && !lower.starts_with("ggml-") {
        return None;
    }
    // Verify GGML magic header (`lmgg` / `ggml`) when file has >= 4 bytes, or accept test stubs matching name.
    if meta.len() >= 10_000_000 {
        use std::io::Read;
        let mut magic = [0u8; 4];
        let mut f = std::fs::File::open(path).ok()?;
        f.read_exact(&mut magic).ok()?;
        if &magic != b"lmgg" && &magic != b"ggml" && &magic != b"GGUF" {
            return None;
        }
    }

    let coreml_layout = if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        crate::coreml_whisper::WhisperCoreMlLayout::resolve(path).ok()
    } else {
        None
    };
    let backend = if coreml_layout.is_some() {
        SpeechBackend::WhisperCoreMl
    } else {
        SpeechBackend::Whisper
    };

    let curated_id = SPEECH_MODELS
        .iter()
        .find(|spec| {
            spec.backend == backend
                && (spec.files.iter().any(|f| f.filename.eq_ignore_ascii_case(filename))
                    || spec
                        .external_aliases
                        .iter()
                        .any(|a| a.eq_ignore_ascii_case(filename)))
        })
        .map(|s| s.id.to_string());

    let english_only = lower.contains(".en.") || lower.contains("-en.") || lower.contains(".en-");
    let display_name = curated_id
        .as_deref()
        .and_then(find_model)
        .map(|s| s.name.to_string())
        .unwrap_or_else(|| format_discovered_model_name(filename, backend));
    let id = curated_id
        .clone()
        .unwrap_or_else(|| format!("external:{}:{}", app_name.to_ascii_lowercase(), slug_id(filename)));
    let size_bytes = if let Some(ref layout) = coreml_layout {
        meta.len()
            .saturating_add(dir_size_bytes_recursive(&layout.encoder_mlmodelc))
    } else {
        meta.len()
    };

    Some(DiscoveredSpeechModel {
        id,
        name: display_name,
        backend,
        app: app_name.to_string(),
        load_path: path.to_path_buf(),
        size_bytes,
        is_fp32: false,
        is_int4: false,
        supports_language_hint: !english_only,
        languages: if english_only {
            vec!["en".to_string()]
        } else {
            Vec::new()
        },
        curated_id,
    })
}

fn inspect_onnx_model_dir(app_name: &str, dir: &Path) -> Option<DiscoveredSpeechModel> {
    let folder_name = dir.file_name()?.to_string_lossy().to_string();
    let lower = folder_name.to_ascii_lowercase();

    let has = |f: &str| {
        std::fs::metadata(dir.join(f))
            .map(|m| m.is_file() && m.len() > 0)
            .unwrap_or(false)
    };

    // 0. Parakeet TDT v3 Core ML (FluidInference .mlmodelc bundles for Apple Neural Engine)
    if cfg!(all(target_os = "macos", target_arch = "aarch64"))
        && crate::coreml_parakeet::ParakeetCoreMlLayout::is_valid_dir(dir)
    {
        return Some(DiscoveredSpeechModel {
            id: PARAKEET_V3_COREML_ID.to_string(),
            name: "Parakeet TDT 0.6B v3 (Core ML · ANE)".to_string(),
            backend: SpeechBackend::ParakeetCoreMl,
            app: app_name.to_string(),
            load_path: dir.to_path_buf(),
            size_bytes: dir_size_bytes_recursive(dir),
            is_fp32: false,
            is_int4: false,
            supports_language_hint: false,
            languages: PARAKEET_V3_LANGUAGES.iter().map(|s| (*s).to_string()).collect(),
            curated_id: Some(PARAKEET_V3_COREML_ID.to_string()),
        });
    }

    // 1. Parakeet TDT (V2 or V3, Int8 or FP32)
    let parakeet_int8 = has("encoder-model.int8.onnx")
        && has("decoder_joint-model.int8.onnx")
        && has("nemo128.onnx")
        && has("vocab.txt");
    let parakeet_fp32 = has("encoder-model.onnx")
        && has("decoder_joint-model.onnx")
        && has("nemo128.onnx")
        && has("vocab.txt");
    if parakeet_int8 || parakeet_fp32 {
        let is_v2 = lower.contains("v2");
        let curated_id = if !is_v2 && parakeet_int8 {
            Some(PARAKEET_V3_ID.to_string())
        } else {
            None
        };
        let languages: Vec<String> = if is_v2 {
            vec!["en".to_string()]
        } else {
            PARAKEET_V3_LANGUAGES.iter().map(|s| (*s).to_string()).collect()
        };
        let name = if is_v2 {
            "Parakeet TDT 0.6B v2 (English)".to_string()
        } else {
            "Parakeet TDT 0.6B v3 (Int8)".to_string()
        };
        let id = curated_id
            .clone()
            .unwrap_or_else(|| format!("external:{}:{}", app_name.to_ascii_lowercase(), slug_id(&folder_name)));
        return Some(DiscoveredSpeechModel {
            id,
            name,
            backend: SpeechBackend::Parakeet,
            app: app_name.to_string(),
            load_path: dir.to_path_buf(),
            size_bytes: dir_size_bytes(dir),
            is_fp32: !parakeet_int8,
            is_int4: false,
            supports_language_hint: false,
            languages,
            curated_id,
        });
    }

    // 2. NVIDIA Canary (encoder-model + decoder-model + nemo128 + vocab.txt)
    let canary_int8 = has("encoder-model.int8.onnx")
        && has("decoder-model.int8.onnx")
        && has("nemo128.onnx")
        && has("vocab.txt");
    let canary_fp32 = has("encoder-model.onnx")
        && has("decoder-model.onnx")
        && has("nemo128.onnx")
        && has("vocab.txt");
    if canary_int8 || canary_fp32 {
        return Some(DiscoveredSpeechModel {
            id: format!("external:{}:{}", app_name.to_ascii_lowercase(), slug_id(&folder_name)),
            name: format_discovered_model_name(&folder_name, SpeechBackend::Canary),
            backend: SpeechBackend::Canary,
            app: app_name.to_string(),
            load_path: dir.to_path_buf(),
            size_bytes: dir_size_bytes(dir),
            is_fp32: !canary_int8,
            is_int4: false,
            supports_language_hint: true,
            languages: PARAKEET_V3_LANGUAGES.iter().map(|s| (*s).to_string()).collect(),
            curated_id: None,
        });
    }

    // 3. SenseVoice (`model.int8.onnx` or `model.onnx` + `tokens.txt`)
    let sv_int8 = has("model.int8.onnx") && has("tokens.txt");
    let sv_fp32 = has("model.onnx") && has("tokens.txt");
    if sv_int8 || sv_fp32 {
        return Some(DiscoveredSpeechModel {
            id: format!("external:{}:{}", app_name.to_ascii_lowercase(), slug_id(&folder_name)),
            name: format_discovered_model_name(&folder_name, SpeechBackend::SenseVoice),
            backend: SpeechBackend::SenseVoice,
            app: app_name.to_string(),
            load_path: dir.to_path_buf(),
            size_bytes: dir_size_bytes(dir),
            is_fp32: !sv_int8,
            is_int4: false,
            supports_language_hint: true,
            languages: vec![
                "en".into(),
                "zh".into(),
                "ja".into(),
                "ko".into(),
                "yue".into(),
            ],
            curated_id: None,
        });
    }

    // 4. Moonshine (`encoder_model*.onnx` + `decoder_model_merged*.onnx`)
    let ms_int8 = has("encoder_model.int8.onnx") && has("decoder_model_merged.int8.onnx");
    let ms_fp32 = has("encoder_model.onnx") && has("decoder_model_merged.onnx");
    if ms_int8 || ms_fp32 {
        return Some(DiscoveredSpeechModel {
            id: format!("external:{}:{}", app_name.to_ascii_lowercase(), slug_id(&folder_name)),
            name: format_discovered_model_name(&folder_name, SpeechBackend::Moonshine),
            backend: SpeechBackend::Moonshine,
            app: app_name.to_string(),
            load_path: dir.to_path_buf(),
            size_bytes: dir_size_bytes(dir),
            is_fp32: !ms_int8,
            is_int4: false,
            supports_language_hint: false,
            languages: vec!["en".into()],
            curated_id: None,
        });
    }

    // 5. Cohere Transcribe (`cohere-encoder*.onnx` + matching decoder + vocab)
    let has_cohere_vocab = has("tokens.txt") || has("vocabulary.txt") || has("vocab.txt");
    let cohere_int4 =
        has("cohere-encoder.int4.onnx") && has("cohere-decoder.int4.onnx") && has_cohere_vocab;
    let cohere_int8 =
        has("cohere-encoder.int8.onnx") && has("cohere-decoder.int8.onnx") && has_cohere_vocab;
    let cohere_fp32 =
        has("cohere-encoder.onnx") && has("cohere-decoder.onnx") && has_cohere_vocab;
    if cohere_int4 || cohere_int8 || cohere_fp32 {
        return Some(DiscoveredSpeechModel {
            id: format!("external:{}:{}", app_name.to_ascii_lowercase(), slug_id(&folder_name)),
            name: format_discovered_model_name(&folder_name, SpeechBackend::Cohere),
            backend: SpeechBackend::Cohere,
            app: app_name.to_string(),
            load_path: dir.to_path_buf(),
            size_bytes: dir_size_bytes(dir),
            is_fp32: cohere_fp32 && !cohere_int8 && !cohere_int4,
            is_int4: cohere_int4 && !cohere_int8,
            supports_language_hint: true,
            languages: Vec::new(),
            curated_id: None,
        });
    }

    None
}

fn is_artifact_present(dir: &Path, filename: &str) -> bool {
    let path = dir.join(filename);
    if filename.ends_with(".mlmodelc") {
        crate::coreml_whisper::is_valid_mlmodelc_dir(&path)
    } else {
        std::fs::metadata(&path)
            .map(|m| m.is_file() && m.len() > 0)
            .unwrap_or(false)
    }
}

fn artifact_bytes(dir: &Path, filename: &str) -> u64 {
    let path = dir.join(filename);
    if path.is_dir() {
        dir_size_bytes_recursive(&path)
    } else {
        std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0)
    }
}

fn dir_size_bytes(dir: &Path) -> u64 {
    std::fs::read_dir(dir)
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| e.metadata().ok())
        .filter(|m| m.is_file())
        .map(|m| m.len())
        .sum()
}

fn dir_size_bytes_recursive(dir: &Path) -> u64 {
    let mut total = 0u64;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(cur) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&cur) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_dir() {
                // Only recurse into real directories (never symlinked dirs) to avoid cycles.
                stack.push(entry.path());
            } else if ft.is_file() {
                if let Ok(meta) = entry.metadata() {
                    total = total.saturating_add(meta.len());
                }
            } else if ft.is_symlink() {
                // Follow file symlinks (e.g. Hugging Face Hub blob pointers) without following dir symlinks.
                if let Ok(meta) = std::fs::metadata(entry.path())
                    && meta.is_file()
                {
                    total = total.saturating_add(meta.len());
                }
            }
        }
    }
    total
}

fn slug_id(raw: &str) -> String {
    raw.trim_end_matches(".bin")
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect()
}

fn format_discovered_model_name(raw: &str, backend: SpeechBackend) -> String {
    let stem = raw
        .trim_end_matches(".bin")
        .trim_start_matches("ggml-")
        .trim_start_matches("whisper-")
        .replace(['-', '_'], " ");
    let titled = stem
        .split_whitespace()
        .map(|w| {
            let mut cs = w.chars();
            match cs.next() {
                Some(first) => format!("{}{}", first.to_ascii_uppercase(), cs.as_str()),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ");
    if titled.to_ascii_lowercase().contains(&backend.label().to_ascii_lowercase()) {
        titled
    } else {
        format!("{} {}", backend.label(), titled)
    }
}

/// Language option for the Handy-style language selector and model filter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LanguageOption {
    pub code: &'static str,
    pub label: &'static str,
    pub native_name: &'static str,
}

/// 25 European languages supported natively by NVIDIA Parakeet TDT 0.6B v3.
pub const PARAKEET_V3_LANGUAGES: &[&str] = &[
    "bg", "hr", "cs", "da", "nl", "en", "et", "fi", "fr", "de", "el", "hu", "it", "lv", "lt",
    "mt", "pl", "pt", "ro", "ru", "sk", "sl", "es", "sv", "uk",
];

/// 14 languages supported natively by Cohere Transcribe 2.0 (2B and Nano).
pub const COHERE_TRANSCRIBE_2_LANGUAGES: &[&str] = &[
    "ar", "de", "el", "en", "es", "fr", "it", "ja", "ko", "nl", "pl", "pt", "vi", "zh",
];

/// 13 languages supported natively by Mistral Voxtral Mini 4B Realtime (2602).
pub const VOXTRAL_MINI_4B_REALTIME_LANGUAGES: &[&str] = &[
    "ar", "de", "en", "es", "fr", "hi", "it", "ja", "ko", "nl", "pt", "ru", "zh",
];

/// Full multilingual ISO-639-1 language set supported by OpenAI Whisper.
pub const WHISPER_ALL_LANGUAGES: &[&str] = &[
    "en", "zh", "de", "es", "ru", "ko", "fr", "ja", "pt", "tr", "pl", "ca", "nl", "ar", "sv",
    "it", "id", "hi", "fi", "vi", "he", "uk", "el", "ms", "cs", "ro", "da", "hu", "ta", "no",
    "th", "ur", "hr", "bg", "lt", "la", "mi", "ml", "cy", "sk", "te", "fa", "lv", "bn", "sr",
    "az", "sl", "kn", "et", "mk", "br", "eu", "is", "hy", "ne", "mn", "bs", "kk", "sq", "sw",
    "gl", "mr", "pa", "si", "km", "sn", "yo", "so", "af", "oc", "ka", "be", "tg", "sd", "gu",
    "am", "yi", "lo", "uz", "fo", "ht", "ps", "tk", "nn", "mt", "sa", "lb", "my", "bo", "tl",
    "mg", "as", "tt", "haw", "ln", "ha", "ba", "jw", "su", "yue",
];

/// Common languages shown in the UI selector (ordered with Auto + major European/global languages).
pub const LANGUAGES: &[LanguageOption] = &[
    LanguageOption { code: "auto", label: "Auto-detect", native_name: "Automatic" },
    LanguageOption { code: "en", label: "English", native_name: "English" },
    LanguageOption { code: "no", label: "Norwegian", native_name: "Norsk" },
    LanguageOption { code: "sv", label: "Swedish", native_name: "Svenska" },
    LanguageOption { code: "da", label: "Danish", native_name: "Dansk" },
    LanguageOption { code: "de", label: "German", native_name: "Deutsch" },
    LanguageOption { code: "fr", label: "French", native_name: "Français" },
    LanguageOption { code: "es", label: "Spanish", native_name: "Español" },
    LanguageOption { code: "it", label: "Italian", native_name: "Italiano" },
    LanguageOption { code: "pt", label: "Portuguese", native_name: "Português" },
    LanguageOption { code: "nl", label: "Dutch", native_name: "Nederlands" },
    LanguageOption { code: "pl", label: "Polish", native_name: "Polski" },
    LanguageOption { code: "fi", label: "Finnish", native_name: "Suomi" },
    LanguageOption { code: "cs", label: "Czech", native_name: "Čeština" },
    LanguageOption { code: "ro", label: "Romanian", native_name: "Română" },
    LanguageOption { code: "hu", label: "Hungarian", native_name: "Magyar" },
    LanguageOption { code: "el", label: "Greek", native_name: "Ελληνικά" },
    LanguageOption { code: "uk", label: "Ukrainian", native_name: "Українська" },
    LanguageOption { code: "ru", label: "Russian", native_name: "Русский" },
    LanguageOption { code: "bg", label: "Bulgarian", native_name: "Български" },
    LanguageOption { code: "hr", label: "Croatian", native_name: "Hrvatski" },
    LanguageOption { code: "sk", label: "Slovak", native_name: "Slovenčina" },
    LanguageOption { code: "sl", label: "Slovenian", native_name: "Slovenščina" },
    LanguageOption { code: "lt", label: "Lithuanian", native_name: "Lietuvių" },
    LanguageOption { code: "lv", label: "Latvian", native_name: "Latviešu" },
    LanguageOption { code: "et", label: "Estonian", native_name: "Eesti" },
    LanguageOption { code: "ja", label: "Japanese", native_name: "日本語" },
    LanguageOption { code: "zh", label: "Chinese", native_name: "中文" },
    LanguageOption { code: "ko", label: "Korean", native_name: "한국어" },
    LanguageOption { code: "ar", label: "Arabic", native_name: "العربية" },
    LanguageOption { code: "hi", label: "Hindi", native_name: "हिन्दी" },
    LanguageOption { code: "tr", label: "Turkish", native_name: "Türkçe" },
    LanguageOption { code: "vi", label: "Vietnamese", native_name: "Tiếng Việt" },
    LanguageOption { code: "id", label: "Indonesian", native_name: "Bahasa Indonesia" },
    LanguageOption { code: "he", label: "Hebrew", native_name: "עברית" },
    LanguageOption { code: "th", label: "Thai", native_name: "ไทย" },
];

pub const SILERO_VAD_ID: &str = "silero-vad-v4";
pub const PARAKEET_V3_COREML_ID: &str = "parakeet-tdt-0.6b-v3-coreml";
pub const PARAKEET_V3_ID: &str = "parakeet-tdt-0.6b-v3-int8";
pub const WHISPER_TURBO_Q5_COREML_ID: &str = "whisper-large-v3-turbo-q5_0-coreml";
pub const WHISPER_MEDIUM_Q5_COREML_ID: &str = "whisper-medium-q5_0-coreml";
pub const WHISPER_SMALL_Q5_COREML_ID: &str = "whisper-small-q5_1-coreml";
pub const WHISPER_BASE_COREML_ID: &str = "whisper-base-coreml";
pub const WHISPER_TURBO_Q5_ID: &str = "whisper-large-v3-turbo-q5_0";
pub const NB_WHISPER_LARGE_Q5_COREML_ID: &str = "nb-whisper-large-q5_0-coreml";
pub const NB_WHISPER_LARGE_VERBATIM_Q5_COREML_ID: &str = "nb-whisper-large-verbatim-q5_0-coreml";
pub const NB_WHISPER_MEDIUM_Q5_COREML_ID: &str = "nb-whisper-medium-q5_0-coreml";
pub const NB_WHISPER_SMALL_Q5_COREML_ID: &str = "nb-whisper-small-q5_0-coreml";
pub const NB_WHISPER_LARGE_Q5_ID: &str = "nb-whisper-large-q5_0";
pub const NB_WHISPER_LARGE_VERBATIM_Q5_ID: &str = "nb-whisper-large-verbatim-q5_0";
pub const NB_WHISPER_MEDIUM_Q5_ID: &str = "nb-whisper-medium-q5_0";
pub const NB_WHISPER_SMALL_Q5_ID: &str = "nb-whisper-small-q5_0";
pub const KB_WHISPER_LARGE_Q5_COREML_ID: &str = "kb-whisper-large-q5_0-coreml";
pub const KB_WHISPER_MEDIUM_Q5_COREML_ID: &str = "kb-whisper-medium-q5_0-coreml";
pub const KB_WHISPER_SMALL_Q5_COREML_ID: &str = "kb-whisper-small-q5_0-coreml";
pub const KB_WHISPER_LARGE_Q5_ID: &str = "kb-whisper-large-q5_0";
pub const KB_WHISPER_MEDIUM_Q5_ID: &str = "kb-whisper-medium-q5_0";
pub const KB_WHISPER_SMALL_Q5_ID: &str = "kb-whisper-small-q5_0";
pub const COHERE_TRANSCRIBE_2_ID: &str = "cohere-transcribe-2.0-q5_k_m";
pub const COHERE_TRANSCRIBE_2_NANO_ID: &str = "cohere-transcribe-2.0-nano-q8_0";
pub const VOXTRAL_MINI_4B_REALTIME_Q4_ID: &str = "voxtral-mini-4b-realtime-2602-q4_k_m";
pub const VOXTRAL_MINI_4B_REALTIME_Q5_ID: &str = "voxtral-mini-4b-realtime-2602-q5_k_m";
pub const VOXTRAL_MINI_4B_REALTIME_Q8_ID: &str = "voxtral-mini-4b-realtime-2602-q8_0";
pub const MISKAL_EN_LM_ID: &str = "miskal-en-lm";

pub const NB_WHISPER_LANGUAGES: &[&str] = &["no", "nb", "nn", "en"];
pub const KB_WHISPER_LANGUAGES: &[&str] = &["sv"];

pub const SILERO_VAD_SPEC: SpeechModelSpec = SpeechModelSpec {
    id: SILERO_VAD_ID,
    name: "Silero VAD v4",
    backend: SpeechBackend::SileroVad,
    summary: "Neural voice activity detector (~1.8 MB). Strips silence before transcription to boost speed and prevent hallucinations.",
    approx_bytes: 1_810_000,
    approx_ram_bytes: 16 * 1024 * 1024,
    languages: &[],
    supports_language_hint: false,
    recommended: true,
    files: &[ModelArtifact {
        filename: "silero_vad_v4.onnx",
        urls: &[
            "https://raw.githubusercontent.com/snakers4/silero-vad/v4.0/files/silero_vad.onnx",
            "https://blob.handy.computer/silero_vad_v4.onnx",
        ],
        approx_bytes: 1_810_000,
    }],
    external_aliases: &["silero_vad.onnx"],
};

/// Curated speech-to-text models offered in Settings -> Speech.
pub const SPEECH_MODELS: &[SpeechModelSpec] = &[
    SpeechModelSpec {
        id: PARAKEET_V3_COREML_ID,
        name: "Parakeet TDT 0.6B v3 (Neural Engine)",
        backend: SpeechBackend::ParakeetCoreMl,
        summary: "Native Apple Core ML bundle running strictly on Apple Silicon Neural Engine + CPU (0% GPU usage, ~3–5 W) for 25 European languages. Leaves Metal GPU 100% free for your local LLM.",
        approx_bytes: 482_681_821,
        approx_ram_bytes: 700_000_000,
        languages: PARAKEET_V3_LANGUAGES,
        supports_language_hint: false,
        recommended: true,
        files: &[
            ModelArtifact {
                filename: "Preprocessor.mlmodelc/analytics/coremldata.bin",
                urls: &["https://huggingface.co/FluidInference/parakeet-tdt-0.6b-v3-coreml/resolve/main/Preprocessor.mlmodelc/analytics/coremldata.bin"],
                approx_bytes: 243,
            },
            ModelArtifact {
                filename: "Preprocessor.mlmodelc/coremldata.bin",
                urls: &["https://huggingface.co/FluidInference/parakeet-tdt-0.6b-v3-coreml/resolve/main/Preprocessor.mlmodelc/coremldata.bin"],
                approx_bytes: 486,
            },
            ModelArtifact {
                filename: "Preprocessor.mlmodelc/metadata.json",
                urls: &["https://huggingface.co/FluidInference/parakeet-tdt-0.6b-v3-coreml/resolve/main/Preprocessor.mlmodelc/metadata.json"],
                approx_bytes: 2_841,
            },
            ModelArtifact {
                filename: "Preprocessor.mlmodelc/model.mil",
                urls: &["https://huggingface.co/FluidInference/parakeet-tdt-0.6b-v3-coreml/resolve/main/Preprocessor.mlmodelc/model.mil"],
                approx_bytes: 28_181,
            },
            ModelArtifact {
                filename: "Preprocessor.mlmodelc/weights/weight.bin",
                urls: &["https://huggingface.co/FluidInference/parakeet-tdt-0.6b-v3-coreml/resolve/main/Preprocessor.mlmodelc/weights/weight.bin"],
                approx_bytes: 491_072,
            },
            ModelArtifact {
                filename: "Encoder.mlmodelc/analytics/coremldata.bin",
                urls: &["https://huggingface.co/FluidInference/parakeet-tdt-0.6b-v3-coreml/resolve/main/Encoder.mlmodelc/analytics/coremldata.bin"],
                approx_bytes: 243,
            },
            ModelArtifact {
                filename: "Encoder.mlmodelc/coremldata.bin",
                urls: &["https://huggingface.co/FluidInference/parakeet-tdt-0.6b-v3-coreml/resolve/main/Encoder.mlmodelc/coremldata.bin"],
                approx_bytes: 485,
            },
            ModelArtifact {
                filename: "Encoder.mlmodelc/metadata.json",
                urls: &["https://huggingface.co/FluidInference/parakeet-tdt-0.6b-v3-coreml/resolve/main/Encoder.mlmodelc/metadata.json"],
                approx_bytes: 2_921,
            },
            ModelArtifact {
                filename: "Encoder.mlmodelc/model.mil",
                urls: &["https://huggingface.co/FluidInference/parakeet-tdt-0.6b-v3-coreml/resolve/main/Encoder.mlmodelc/model.mil"],
                approx_bytes: 959_769,
            },
            ModelArtifact {
                filename: "Encoder.mlmodelc/weights/weight.bin",
                urls: &["https://huggingface.co/FluidInference/parakeet-tdt-0.6b-v3-coreml/resolve/main/Encoder.mlmodelc/weights/weight.bin"],
                approx_bytes: 445_187_200,
            },
            ModelArtifact {
                filename: "Decoder.mlmodelc/analytics/coremldata.bin",
                urls: &["https://huggingface.co/FluidInference/parakeet-tdt-0.6b-v3-coreml/resolve/main/Decoder.mlmodelc/analytics/coremldata.bin"],
                approx_bytes: 243,
            },
            ModelArtifact {
                filename: "Decoder.mlmodelc/coremldata.bin",
                urls: &["https://huggingface.co/FluidInference/parakeet-tdt-0.6b-v3-coreml/resolve/main/Decoder.mlmodelc/coremldata.bin"],
                approx_bytes: 554,
            },
            ModelArtifact {
                filename: "Decoder.mlmodelc/metadata.json",
                urls: &["https://huggingface.co/FluidInference/parakeet-tdt-0.6b-v3-coreml/resolve/main/Decoder.mlmodelc/metadata.json"],
                approx_bytes: 3_427,
            },
            ModelArtifact {
                filename: "Decoder.mlmodelc/model.mil",
                urls: &["https://huggingface.co/FluidInference/parakeet-tdt-0.6b-v3-coreml/resolve/main/Decoder.mlmodelc/model.mil"],
                approx_bytes: 13_110,
            },
            ModelArtifact {
                filename: "Decoder.mlmodelc/weights/weight.bin",
                urls: &["https://huggingface.co/FluidInference/parakeet-tdt-0.6b-v3-coreml/resolve/main/Decoder.mlmodelc/weights/weight.bin"],
                approx_bytes: 23_604_992,
            },
            ModelArtifact {
                filename: "JointDecision.mlmodelc/analytics/coremldata.bin",
                urls: &["https://huggingface.co/FluidInference/parakeet-tdt-0.6b-v3-coreml/resolve/main/JointDecision.mlmodelc/analytics/coremldata.bin"],
                approx_bytes: 243,
            },
            ModelArtifact {
                filename: "JointDecision.mlmodelc/coremldata.bin",
                urls: &["https://huggingface.co/FluidInference/parakeet-tdt-0.6b-v3-coreml/resolve/main/JointDecision.mlmodelc/coremldata.bin"],
                approx_bytes: 534,
            },
            ModelArtifact {
                filename: "JointDecision.mlmodelc/metadata.json",
                urls: &["https://huggingface.co/FluidInference/parakeet-tdt-0.6b-v3-coreml/resolve/main/JointDecision.mlmodelc/metadata.json"],
                approx_bytes: 2_936,
            },
            ModelArtifact {
                filename: "JointDecision.mlmodelc/model.mil",
                urls: &["https://huggingface.co/FluidInference/parakeet-tdt-0.6b-v3-coreml/resolve/main/JointDecision.mlmodelc/model.mil"],
                approx_bytes: 9_723,
            },
            ModelArtifact {
                filename: "JointDecision.mlmodelc/weights/weight.bin",
                urls: &["https://huggingface.co/FluidInference/parakeet-tdt-0.6b-v3-coreml/resolve/main/JointDecision.mlmodelc/weights/weight.bin"],
                approx_bytes: 12_642_764,
            },
            ModelArtifact {
                filename: "parakeet_vocab.json",
                urls: &["https://huggingface.co/FluidInference/parakeet-tdt-0.6b-v3-coreml/resolve/main/parakeet_vocab.json"],
                approx_bytes: 151_122,
            },
        ],
        external_aliases: &["parakeet-tdt-0.6b-v3-coreml"],
    },
    SpeechModelSpec {
        id: PARAKEET_V3_ID,
        name: "Parakeet TDT 0.6B v3 (Int8)",
        backend: SpeechBackend::Parakeet,
        summary: "Blazing-fast CPU model for 25 European languages with automatic language detection. Leaves GPU memory completely free for your local LLM.",
        approx_bytes: 670_000_000,
        approx_ram_bytes: 950_000_000,
        languages: PARAKEET_V3_LANGUAGES,
        supports_language_hint: false,
        recommended: true,
        files: &[
            ModelArtifact {
                filename: "encoder-model.int8.onnx",
                urls: &["https://huggingface.co/istupakov/parakeet-tdt-0.6b-v3-onnx/resolve/main/encoder-model.int8.onnx"],
                approx_bytes: 652_000_000,
            },
            ModelArtifact {
                filename: "decoder_joint-model.int8.onnx",
                urls: &["https://huggingface.co/istupakov/parakeet-tdt-0.6b-v3-onnx/resolve/main/decoder_joint-model.int8.onnx"],
                approx_bytes: 18_200_000,
            },
            ModelArtifact {
                filename: "nemo128.onnx",
                urls: &["https://huggingface.co/istupakov/parakeet-tdt-0.6b-v3-onnx/resolve/main/nemo128.onnx"],
                approx_bytes: 145_000,
            },
            ModelArtifact {
                filename: "vocab.txt",
                urls: &["https://huggingface.co/istupakov/parakeet-tdt-0.6b-v3-onnx/resolve/main/vocab.txt"],
                approx_bytes: 96_000,
            },
        ],
        external_aliases: &["parakeet-tdt-0.6b-v3-int8", "parakeet-v3-int8", "parakeet-v3"],
    },
    SpeechModelSpec {
        id: COHERE_TRANSCRIBE_2_ID,
        name: "Cohere Transcribe 2.0 (2B, Q5_K_M)",
        backend: SpeechBackend::TranscribeCpp,
        summary: "Flagship open 2B model for 14 languages—top open accuracy for Arabic, code-switching, and noisy audio, with word timestamps.",
        approx_bytes: 1_660_023_168,
        approx_ram_bytes: 2_600_000_000,
        languages: COHERE_TRANSCRIBE_2_LANGUAGES,
        supports_language_hint: true,
        recommended: true,
        files: &[ModelArtifact {
            filename: "cohere-transcribe-2.0-Q5_K_M.gguf",
            urls: &["https://huggingface.co/handy-computer/cohere-transcribe-2.0-gguf/resolve/main/cohere-transcribe-2.0-Q5_K_M.gguf"],
            approx_bytes: 1_660_023_168,
        }],
        external_aliases: &[
            "cohere-transcribe-2.0-Q5_K_M.gguf",
            "cohere-transcribe-2.0-Q8_0.gguf",
            "cohere-transcribe-2.0-Q4_K_M.gguf",
        ],
    },
    SpeechModelSpec {
        id: COHERE_TRANSCRIBE_2_NANO_ID,
        name: "Cohere Transcribe 2.0 Nano (450M, Q8_0)",
        backend: SpeechBackend::TranscribeCpp,
        summary: "Compact 450M sibling of Cohere Transcribe 2.0 for 14 languages (including Arabic & CJK) with fast Metal inference and word timestamps.",
        approx_bytes: 527_797_280,
        approx_ram_bytes: 900_000_000,
        languages: COHERE_TRANSCRIBE_2_LANGUAGES,
        supports_language_hint: true,
        recommended: true,
        files: &[ModelArtifact {
            filename: "cohere-transcribe-2.0-nano-Q8_0.gguf",
            urls: &["https://huggingface.co/handy-computer/cohere-transcribe-2.0-nano-gguf/resolve/main/cohere-transcribe-2.0-nano-Q8_0.gguf"],
            approx_bytes: 527_797_280,
        }],
        external_aliases: &[
            "cohere-transcribe-2.0-nano-Q8_0.gguf",
            "cohere-transcribe-2.0-nano-Q5_K_M.gguf",
            "cohere-transcribe-2.0-nano-Q4_K_M.gguf",
        ],
    },
    SpeechModelSpec {
        id: VOXTRAL_MINI_4B_REALTIME_Q4_ID,
        name: "Voxtral Mini 4B Realtime (Q4_K_M)",
        backend: SpeechBackend::TranscribeCpp,
        summary: "Mistral's 4B streaming audio-LLM (Apache-2.0) for 13 languages with automatic language detection, unbounded clip length, and BF16-matching accuracy (2.08% WER) at Q4_K_M.",
        approx_bytes: 2_830_493_984,
        approx_ram_bytes: 3_800_000_000,
        languages: VOXTRAL_MINI_4B_REALTIME_LANGUAGES,
        supports_language_hint: false,
        recommended: true,
        files: &[ModelArtifact {
            filename: "Voxtral-Mini-4B-Realtime-2602-Q4_K_M.gguf",
            urls: &["https://huggingface.co/handy-computer/Voxtral-Mini-4B-Realtime-2602-gguf/resolve/main/Voxtral-Mini-4B-Realtime-2602-Q4_K_M.gguf"],
            approx_bytes: 2_830_493_984,
        }],
        external_aliases: &["Voxtral-Mini-4B-Realtime-2602-Q4_K_M.gguf"],
    },
    SpeechModelSpec {
        id: VOXTRAL_MINI_4B_REALTIME_Q5_ID,
        name: "Voxtral Mini 4B Realtime (Q5_K_M)",
        backend: SpeechBackend::TranscribeCpp,
        summary: "Higher-precision Q5_K_M quantization of Mistral's Voxtral Mini 4B Realtime (Apache-2.0) for 13 languages with automatic language detection and Metal GPU acceleration.",
        approx_bytes: 3_281_439_008,
        approx_ram_bytes: 4_300_000_000,
        languages: VOXTRAL_MINI_4B_REALTIME_LANGUAGES,
        supports_language_hint: false,
        recommended: false,
        files: &[ModelArtifact {
            filename: "Voxtral-Mini-4B-Realtime-2602-Q5_K_M.gguf",
            urls: &["https://huggingface.co/handy-computer/Voxtral-Mini-4B-Realtime-2602-gguf/resolve/main/Voxtral-Mini-4B-Realtime-2602-Q5_K_M.gguf"],
            approx_bytes: 3_281_439_008,
        }],
        external_aliases: &["Voxtral-Mini-4B-Realtime-2602-Q5_K_M.gguf"],
    },
    SpeechModelSpec {
        id: VOXTRAL_MINI_4B_REALTIME_Q8_ID,
        name: "Voxtral Mini 4B Realtime (Q8_0)",
        backend: SpeechBackend::TranscribeCpp,
        summary: "Near-lossless 8-bit quantization of Mistral's Voxtral Mini 4B Realtime (Apache-2.0) for 13 languages when you have extra memory headroom.",
        approx_bytes: 4_731_791_648,
        approx_ram_bytes: 5_800_000_000,
        languages: VOXTRAL_MINI_4B_REALTIME_LANGUAGES,
        supports_language_hint: false,
        recommended: false,
        files: &[ModelArtifact {
            filename: "Voxtral-Mini-4B-Realtime-2602-Q8_0.gguf",
            urls: &["https://huggingface.co/handy-computer/Voxtral-Mini-4B-Realtime-2602-gguf/resolve/main/Voxtral-Mini-4B-Realtime-2602-Q8_0.gguf"],
            approx_bytes: 4_731_791_648,
        }],
        external_aliases: &["Voxtral-Mini-4B-Realtime-2602-Q8_0.gguf"],
    },
    SpeechModelSpec {
        id: MISKAL_EN_LM_ID,
        name: "Miskal English (7.7 MB)",
        backend: SpeechBackend::Miskal,
        summary: "Ultra-tiny pure-Rust English model (5.9 MB acoustic + 1.9 MB LM) running ~40x real-time on CPU in ~30 MB RAM with zero GPU usage.",
        approx_bytes: 7_751_628,
        approx_ram_bytes: 32 * 1024 * 1024,
        languages: &["en"],
        supports_language_hint: false,
        recommended: false,
        files: &[
            ModelArtifact {
                filename: "miskal-en.lct2",
                urls: &["https://huggingface.co/freyavoice/miskal-en/resolve/main/miskal-en.lct2"],
                approx_bytes: 5_854_208,
            },
            ModelArtifact {
                filename: "spm-en-1024-v1.model",
                urls: &["https://huggingface.co/freyavoice/miskal-en/resolve/main/spm-en-1024-v1.model"],
                approx_bytes: 15_934,
            },
            ModelArtifact {
                filename: "miskal-en-lm.tlm",
                urls: &["https://huggingface.co/freyavoice/miskal-en/resolve/main/miskal-en-lm.tlm"],
                approx_bytes: 1_881_486,
            },
        ],
        external_aliases: &["miskal-en", "miskal-en-lm"],
    },
    SpeechModelSpec {
        id: WHISPER_TURBO_Q5_COREML_ID,
        name: "Whisper Large v3 Turbo (Neural Engine)",
        backend: SpeechBackend::WhisperCoreMl,
        summary: "99-language Whisper Large v3 Turbo offloading its 32-layer encoder to Apple's Neural Engine via whisper.cpp Core ML + CPU decoder (0% GPU usage). Ideal for Norwegian, Japanese, and global languages alongside local LLMs.",
        approx_bytes: 1_747_434_209,
        approx_ram_bytes: 1_500_000_000,
        languages: &[],
        supports_language_hint: true,
        recommended: true,
        files: &[
            ModelArtifact {
                filename: "ggml-large-v3-turbo-q5_0.bin",
                urls: &["https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-large-v3-turbo-q5_0.bin"],
                approx_bytes: 574_041_195,
            },
            ModelArtifact {
                filename: "ggml-large-v3-turbo-encoder.mlmodelc",
                urls: &["https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-large-v3-turbo-encoder.mlmodelc.zip"],
                approx_bytes: 1_173_393_014,
            },
        ],
        external_aliases: &["whisper-large-v3-turbo-q5_0.bin", "ggml-turbo-q5_0.bin"],
    },
    SpeechModelSpec {
        id: "whisper-large-v3-turbo-coreml",
        name: "Whisper Large v3 Turbo (Full F16 · Neural Engine)",
        backend: SpeechBackend::WhisperCoreMl,
        summary: "Unquantized 99-language Whisper Large v3 Turbo offloading its 32-layer FP16 encoder to Apple's Neural Engine via whisper.cpp Core ML + Full F16 CPU decoder (0% GPU usage).",
        approx_bytes: 2_797_948_289,
        approx_ram_bytes: 2_600_000_000,
        languages: &[],
        supports_language_hint: true,
        recommended: false,
        files: &[
            ModelArtifact {
                filename: "ggml-large-v3-turbo.bin",
                urls: &["https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-large-v3-turbo.bin"],
                approx_bytes: 1_624_555_275,
            },
            ModelArtifact {
                filename: "ggml-large-v3-turbo-encoder.mlmodelc",
                urls: &["https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-large-v3-turbo-encoder.mlmodelc.zip"],
                approx_bytes: 1_173_393_014,
            },
        ],
        external_aliases: &["whisper-large-v3-turbo.bin", "ggml-turbo.bin"],
    },
    SpeechModelSpec {
        id: WHISPER_MEDIUM_Q5_COREML_ID,
        name: "Whisper Medium (Neural Engine)",
        backend: SpeechBackend::WhisperCoreMl,
        summary: "Balanced 99-language Whisper Medium with whisper.cpp Core ML encoder offload on Apple's Neural Engine + CPU decoder (0% GPU usage).",
        approx_bytes: 1_107_041_880,
        approx_ram_bytes: 1_200_000_000,
        languages: &[],
        supports_language_hint: true,
        recommended: false,
        files: &[
            ModelArtifact {
                filename: "ggml-medium-q5_0.bin",
                urls: &["https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-medium-q5_0.bin"],
                approx_bytes: 539_212_467,
            },
            ModelArtifact {
                filename: "ggml-medium-encoder.mlmodelc",
                urls: &["https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-medium-encoder.mlmodelc.zip"],
                approx_bytes: 567_829_413,
            },
        ],
        external_aliases: &["ggml-medium.bin", "whisper-medium.bin"],
    },
    SpeechModelSpec {
        id: WHISPER_SMALL_Q5_COREML_ID,
        name: "Whisper Small (Neural Engine)",
        backend: SpeechBackend::WhisperCoreMl,
        summary: "Compact 99-language Whisper Small (~353 MB total) offloading its encoder to Apple's Neural Engine via whisper.cpp Core ML + CPU decoder (0% GPU usage).",
        approx_bytes: 353_168_726,
        approx_ram_bytes: 600_000_000,
        languages: &[],
        supports_language_hint: true,
        recommended: false,
        files: &[
            ModelArtifact {
                filename: "ggml-small-q5_1.bin",
                urls: &["https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-small-q5_1.bin"],
                approx_bytes: 190_085_487,
            },
            ModelArtifact {
                filename: "ggml-small-encoder.mlmodelc",
                urls: &["https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-small-encoder.mlmodelc.zip"],
                approx_bytes: 163_083_239,
            },
        ],
        external_aliases: &["ggml-small.bin", "whisper-small.bin"],
    },
    SpeechModelSpec {
        id: WHISPER_BASE_COREML_ID,
        name: "Whisper Base (Neural Engine)",
        backend: SpeechBackend::WhisperCoreMl,
        summary: "Ultra-light 99-language Whisper Base (~186 MB total) with whisper.cpp Core ML ANE encoder offload + CPU decoder (0% GPU usage).",
        approx_bytes: 185_874_103,
        approx_ram_bytes: 400_000_000,
        languages: &[],
        supports_language_hint: true,
        recommended: false,
        files: &[
            ModelArtifact {
                filename: "ggml-base.bin",
                urls: &["https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-base.bin"],
                approx_bytes: 147_951_465,
            },
            ModelArtifact {
                filename: "ggml-base-encoder.mlmodelc",
                urls: &["https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-base-encoder.mlmodelc.zip"],
                approx_bytes: 37_922_638,
            },
        ],
        external_aliases: &["whisper-base.bin"],
    },
    SpeechModelSpec {
        id: WHISPER_TURBO_Q5_ID,
        name: "Whisper Large v3 Turbo (Q5_0)",
        backend: SpeechBackend::Whisper,
        summary: "Best all-round multilingual model (99 languages, including Norwegian, CJK, Arabic). Fast and accurate with quantized weights.",
        approx_bytes: 574_000_000,
        approx_ram_bytes: 950_000_000,
        languages: &[],
        supports_language_hint: true,
        recommended: true,
        files: &[ModelArtifact {
            filename: "ggml-large-v3-turbo-q5_0.bin",
            urls: &["https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-large-v3-turbo-q5_0.bin"],
            approx_bytes: 574_000_000,
        }],
        external_aliases: &["whisper-large-v3-turbo-q5_0.bin", "ggml-turbo-q5_0.bin"],
    },
    SpeechModelSpec {
        id: "whisper-large-v3-turbo",
        name: "Whisper Large v3 Turbo (Full F16)",
        backend: SpeechBackend::Whisper,
        summary: "Unquantized Whisper Large v3 Turbo for maximum multilingual accuracy when you have spare memory.",
        approx_bytes: 1_620_000_000,
        approx_ram_bytes: 2_100_000_000,
        languages: &[],
        supports_language_hint: true,
        recommended: false,
        files: &[ModelArtifact {
            filename: "ggml-large-v3-turbo.bin",
            urls: &["https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-large-v3-turbo.bin"],
            approx_bytes: 1_620_000_000,
        }],
        external_aliases: &["whisper-large-v3-turbo.bin", "ggml-turbo.bin", "whisper-turbo.bin"],
    },
    SpeechModelSpec {
        id: "whisper-medium-q5_0",
        name: "Whisper Medium (Q5_0)",
        backend: SpeechBackend::Whisper,
        summary: "Balanced 99-language Whisper model with solid accuracy and modest memory footprint.",
        approx_bytes: 539_000_000,
        approx_ram_bytes: 900_000_000,
        languages: &[],
        supports_language_hint: true,
        recommended: false,
        files: &[ModelArtifact {
            filename: "ggml-medium-q5_0.bin",
            urls: &["https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-medium-q5_0.bin"],
            approx_bytes: 539_000_000,
        }],
        external_aliases: &["whisper-medium-q4_1.bin", "ggml-medium.bin", "whisper-medium.bin"],
    },
    SpeechModelSpec {
        id: "whisper-small-q5_1",
        name: "Whisper Small (Q5_1)",
        backend: SpeechBackend::Whisper,
        summary: "Compact, fast 99-language Whisper model (~190 MB) ideal for quick drafts and low-RAM machines.",
        approx_bytes: 190_000_000,
        approx_ram_bytes: 420_000_000,
        languages: &[],
        supports_language_hint: true,
        recommended: false,
        files: &[ModelArtifact {
            filename: "ggml-small-q5_1.bin",
            urls: &["https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-small-q5_1.bin"],
            approx_bytes: 190_000_000,
        }],
        external_aliases: &["ggml-small.bin", "whisper-small.bin"],
    },
    SpeechModelSpec {
        id: "whisper-base",
        name: "Whisper Base",
        backend: SpeechBackend::Whisper,
        summary: "Ultra-light 99-language model (~148 MB) for very fast, low-resource transcription.",
        approx_bytes: 148_000_000,
        approx_ram_bytes: 320_000_000,
        languages: &[],
        supports_language_hint: true,
        recommended: false,
        files: &[ModelArtifact {
            filename: "ggml-base.bin",
            urls: &["https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-base.bin"],
            approx_bytes: 148_000_000,
        }],
        external_aliases: &["whisper-base.bin"],
    },
    // --- NB-Whisper (National Library of Norway / NbAiLab) ---
    SpeechModelSpec {
        id: NB_WHISPER_LARGE_Q5_COREML_ID,
        name: "NB-Whisper Large (Norwegian, Neural Engine)",
        backend: SpeechBackend::WhisperCoreMl,
        summary: "National Library of Norway's flagship Norwegian NB-Whisper Large (Bokmål, Nynorsk, and English) offloading its 32-layer encoder to Apple's Neural Engine via whisper.cpp Core ML + Q5_0 CPU decoder (0% GPU usage).",
        approx_bytes: 2_041_375_199,
        approx_ram_bytes: 2_200_000_000,
        languages: NB_WHISPER_LANGUAGES,
        supports_language_hint: true,
        recommended: true,
        files: &[
            ModelArtifact {
                filename: "ggml-nb-whisper-large-q5_0.bin",
                urls: &["https://huggingface.co/NbAiLab/nb-whisper-large/resolve/main/ggml-model-q5_0.bin"],
                approx_bytes: 1_081_140_203,
            },
            ModelArtifact {
                filename: "ggml-nb-whisper-large-encoder.mlmodelc",
                urls: &["https://huggingface.co/taagedal/whisper-encoders-coreml/resolve/main/ggml-nb-whisper-large-encoder.mlmodelc.zip"],
                approx_bytes: 960_234_996,
            },
        ],
        external_aliases: &["nb-whisper-large-q5_0.bin"],
    },
    SpeechModelSpec {
        id: "nb-whisper-large-coreml",
        name: "NB-Whisper Large (Norwegian, Full F16 · Neural Engine)",
        backend: SpeechBackend::WhisperCoreMl,
        summary: "Unquantized National Library of Norway NB-Whisper Large offloading its 32-layer FP16 encoder to Apple's Neural Engine via whisper.cpp Core ML + Full F16 CPU decoder (0% GPU usage) for maximum Norwegian Bokmål & Nynorsk accuracy.",
        approx_bytes: 4_055_268_479,
        approx_ram_bytes: 4_200_000_000,
        languages: NB_WHISPER_LANGUAGES,
        supports_language_hint: true,
        recommended: false,
        files: &[
            ModelArtifact {
                filename: "ggml-nb-whisper-large.bin",
                urls: &["https://huggingface.co/NbAiLab/nb-whisper-large/resolve/main/ggml-model.bin"],
                approx_bytes: 3_095_033_483,
            },
            ModelArtifact {
                filename: "ggml-nb-whisper-large-encoder.mlmodelc",
                urls: &["https://huggingface.co/taagedal/whisper-encoders-coreml/resolve/main/ggml-nb-whisper-large-encoder.mlmodelc.zip"],
                approx_bytes: 960_234_996,
            },
        ],
        external_aliases: &["nb-whisper-large.bin"],
    },
    SpeechModelSpec {
        id: NB_WHISPER_LARGE_VERBATIM_Q5_COREML_ID,
        name: "NB-Whisper Large Verbatim (Norwegian, Neural Engine)",
        backend: SpeechBackend::WhisperCoreMl,
        summary: "Verbatim Norwegian NB-Whisper Large offloading its 32-layer encoder to Apple's Neural Engine via whisper.cpp Core ML + Q5_0 CPU decoder (0% GPU usage). Preserves exact spoken wording for meetings and interviews.",
        approx_bytes: 2_041_920_648,
        approx_ram_bytes: 2_200_000_000,
        languages: NB_WHISPER_LANGUAGES,
        supports_language_hint: true,
        recommended: false,
        files: &[
            ModelArtifact {
                filename: "ggml-nb-whisper-large-verbatim-q5_0.bin",
                urls: &["https://huggingface.co/NbAiLab/nb-whisper-large-verbatim/resolve/main/ggml-model-q5_0.bin"],
                approx_bytes: 1_081_140_203,
            },
            ModelArtifact {
                filename: "ggml-nb-whisper-large-verbatim-encoder.mlmodelc",
                urls: &["https://huggingface.co/taagedal/whisper-encoders-coreml/resolve/main/ggml-nb-whisper-large-verbatim-encoder.mlmodelc.zip"],
                approx_bytes: 960_780_445,
            },
        ],
        external_aliases: &["nb-whisper-large-verbatim-q5_0.bin"],
    },
    SpeechModelSpec {
        id: "nb-whisper-large-verbatim-coreml",
        name: "NB-Whisper Large Verbatim (Norwegian, Full F16 · Neural Engine)",
        backend: SpeechBackend::WhisperCoreMl,
        summary: "Unquantized verbatim Norwegian NB-Whisper Large offloading its 32-layer FP16 encoder to Apple's Neural Engine via whisper.cpp Core ML + Full F16 CPU decoder (0% GPU usage).",
        approx_bytes: 4_055_813_928,
        approx_ram_bytes: 4_200_000_000,
        languages: NB_WHISPER_LANGUAGES,
        supports_language_hint: true,
        recommended: false,
        files: &[
            ModelArtifact {
                filename: "ggml-nb-whisper-large-verbatim.bin",
                urls: &["https://huggingface.co/NbAiLab/nb-whisper-large-verbatim/resolve/main/ggml-model.bin"],
                approx_bytes: 3_095_033_483,
            },
            ModelArtifact {
                filename: "ggml-nb-whisper-large-verbatim-encoder.mlmodelc",
                urls: &["https://huggingface.co/taagedal/whisper-encoders-coreml/resolve/main/ggml-nb-whisper-large-verbatim-encoder.mlmodelc.zip"],
                approx_bytes: 960_780_445,
            },
        ],
        external_aliases: &["nb-whisper-large-verbatim.bin"],
    },
    SpeechModelSpec {
        id: NB_WHISPER_MEDIUM_Q5_COREML_ID,
        name: "NB-Whisper Medium (Norwegian, Neural Engine)",
        backend: SpeechBackend::WhisperCoreMl,
        summary: "Balanced Norwegian NB-Whisper Medium offloading its encoder to Apple's Neural Engine via whisper.cpp Core ML + Q5_0 CPU decoder (0% GPU usage).",
        approx_bytes: 1_107_801_677,
        approx_ram_bytes: 1_300_000_000,
        languages: NB_WHISPER_LANGUAGES,
        supports_language_hint: true,
        recommended: false,
        files: &[
            ModelArtifact {
                filename: "ggml-nb-whisper-medium-q5_0.bin",
                urls: &["https://huggingface.co/NbAiLab/nb-whisper-medium/resolve/main/ggml-model-q5_0.bin"],
                approx_bytes: 539_212_484,
            },
            ModelArtifact {
                filename: "ggml-nb-whisper-medium-encoder.mlmodelc",
                urls: &["https://huggingface.co/taagedal/whisper-encoders-coreml/resolve/main/ggml-nb-whisper-medium-encoder.mlmodelc.zip"],
                approx_bytes: 568_589_193,
            },
        ],
        external_aliases: &["nb-whisper-medium-q5_0.bin"],
    },
    SpeechModelSpec {
        id: NB_WHISPER_SMALL_Q5_COREML_ID,
        name: "NB-Whisper Small (Norwegian, Neural Engine)",
        backend: SpeechBackend::WhisperCoreMl,
        summary: "Compact Norwegian NB-Whisper Small (~323 MB total) offloading its encoder to Apple's Neural Engine via whisper.cpp Core ML + Q5_0 CPU decoder (0% GPU usage).",
        approx_bytes: 338_461_619,
        approx_ram_bytes: 600_000_000,
        languages: NB_WHISPER_LANGUAGES,
        supports_language_hint: true,
        recommended: false,
        files: &[
            ModelArtifact {
                filename: "ggml-nb-whisper-small-q5_0.bin",
                urls: &["https://huggingface.co/NbAiLab/nb-whisper-small/resolve/main/ggml-model-q5_0.bin"],
                approx_bytes: 175_209_680,
            },
            ModelArtifact {
                filename: "ggml-nb-whisper-small-encoder.mlmodelc",
                urls: &["https://huggingface.co/taagedal/whisper-encoders-coreml/resolve/main/ggml-nb-whisper-small-encoder.mlmodelc.zip"],
                approx_bytes: 163_251_939,
            },
        ],
        external_aliases: &["nb-whisper-small-q5_0.bin"],
    },
    SpeechModelSpec {
        id: "nb-whisper-base-q5_0-coreml",
        name: "NB-Whisper Base (Norwegian, Neural Engine)",
        backend: SpeechBackend::WhisperCoreMl,
        summary: "Lightweight Norwegian NB-Whisper Base (~89 MB total) with Core ML Neural Engine encoder offload + Q5_0 CPU decoder (0% GPU usage).",
        approx_bytes: 93_264_311,
        approx_ram_bytes: 320_000_000,
        languages: NB_WHISPER_LANGUAGES,
        supports_language_hint: true,
        recommended: false,
        files: &[
            ModelArtifact {
                filename: "ggml-nb-whisper-base-q5_0.bin",
                urls: &["https://huggingface.co/NbAiLab/nb-whisper-base/resolve/main/ggml-model-q5_0.bin"],
                approx_bytes: 55_295_450,
            },
            ModelArtifact {
                filename: "ggml-nb-whisper-base-encoder.mlmodelc",
                urls: &["https://huggingface.co/taagedal/whisper-encoders-coreml/resolve/main/ggml-nb-whisper-base-encoder.mlmodelc.zip"],
                approx_bytes: 37_968_861,
            },
        ],
        external_aliases: &["nb-whisper-base-q5_0.bin"],
    },
    SpeechModelSpec {
        id: "nb-whisper-tiny-q5_0-coreml",
        name: "NB-Whisper Tiny (Norwegian, Neural Engine)",
        backend: SpeechBackend::WhisperCoreMl,
        summary: "Ultra-compact Norwegian NB-Whisper Tiny (~43 MB total) with Core ML Neural Engine encoder offload + Q5_0 CPU decoder (0% GPU usage).",
        approx_bytes: 44_963_983,
        approx_ram_bytes: 200_000_000,
        languages: NB_WHISPER_LANGUAGES,
        supports_language_hint: true,
        recommended: false,
        files: &[
            ModelArtifact {
                filename: "ggml-nb-whisper-tiny-q5_0.bin",
                urls: &["https://huggingface.co/NbAiLab/nb-whisper-tiny/resolve/main/ggml-model-q5_0.bin"],
                approx_bytes: 29_875_738,
            },
            ModelArtifact {
                filename: "ggml-nb-whisper-tiny-encoder.mlmodelc",
                urls: &["https://huggingface.co/taagedal/whisper-encoders-coreml/resolve/main/ggml-nb-whisper-tiny-encoder.mlmodelc.zip"],
                approx_bytes: 15_088_245,
            },
        ],
        external_aliases: &["nb-whisper-tiny-q5_0.bin"],
    },
    SpeechModelSpec {
        id: NB_WHISPER_LARGE_Q5_ID,
        name: "NB-Whisper Large (Norwegian, Q5_0)",
        backend: SpeechBackend::Whisper,
        summary: "National Library of Norway's flagship Norwegian Whisper Large (Bokmål, Nynorsk, and English) quantized to Q5_0. Dramatically higher Norwegian accuracy and dialect coverage than stock Whisper.",
        approx_bytes: 1_081_140_203,
        approx_ram_bytes: 1_750_000_000,
        languages: NB_WHISPER_LANGUAGES,
        supports_language_hint: true,
        recommended: true,
        files: &[ModelArtifact {
            filename: "ggml-nb-whisper-large-q5_0.bin",
            urls: &["https://huggingface.co/NbAiLab/nb-whisper-large/resolve/main/ggml-model-q5_0.bin"],
            approx_bytes: 1_081_140_203,
        }],
        external_aliases: &["nb-whisper-large-q5_0.bin"],
    },
    SpeechModelSpec {
        id: NB_WHISPER_LARGE_VERBATIM_Q5_ID,
        name: "NB-Whisper Large Verbatim (Norwegian, Q5_0)",
        backend: SpeechBackend::Whisper,
        summary: "Verbatim Norwegian NB-Whisper Large preserving exact spoken wording without subtitle-style summarization (ideal for meetings and interviews).",
        approx_bytes: 1_081_140_203,
        approx_ram_bytes: 1_750_000_000,
        languages: NB_WHISPER_LANGUAGES,
        supports_language_hint: true,
        recommended: false,
        files: &[ModelArtifact {
            filename: "ggml-nb-whisper-large-verbatim-q5_0.bin",
            urls: &["https://huggingface.co/NbAiLab/nb-whisper-large-verbatim/resolve/main/ggml-model-q5_0.bin"],
            approx_bytes: 1_081_140_203,
        }],
        external_aliases: &["nb-whisper-large-verbatim-q5_0.bin"],
    },
    SpeechModelSpec {
        id: "nb-whisper-large",
        name: "NB-Whisper Large (Norwegian, Full F16)",
        backend: SpeechBackend::Whisper,
        summary: "Unquantized National Library of Norway NB-Whisper Large (~2.9 GB) for maximum Norwegian Bokmål & Nynorsk accuracy.",
        approx_bytes: 3_095_033_483,
        approx_ram_bytes: 3_900_000_000,
        languages: NB_WHISPER_LANGUAGES,
        supports_language_hint: true,
        recommended: false,
        files: &[ModelArtifact {
            filename: "ggml-nb-whisper-large.bin",
            urls: &["https://huggingface.co/NbAiLab/nb-whisper-large/resolve/main/ggml-model.bin"],
            approx_bytes: 3_095_033_483,
        }],
        external_aliases: &["nb-whisper-large.bin"],
    },
    SpeechModelSpec {
        id: NB_WHISPER_MEDIUM_Q5_ID,
        name: "NB-Whisper Medium (Norwegian, Q5_0)",
        backend: SpeechBackend::Whisper,
        summary: "Balanced Norwegian NB-Whisper Medium (~514 MB) with strong dialect handling and fast Metal inference.",
        approx_bytes: 539_212_484,
        approx_ram_bytes: 950_000_000,
        languages: NB_WHISPER_LANGUAGES,
        supports_language_hint: true,
        recommended: false,
        files: &[ModelArtifact {
            filename: "ggml-nb-whisper-medium-q5_0.bin",
            urls: &["https://huggingface.co/NbAiLab/nb-whisper-medium/resolve/main/ggml-model-q5_0.bin"],
            approx_bytes: 539_212_484,
        }],
        external_aliases: &["nb-whisper-medium-q5_0.bin"],
    },
    SpeechModelSpec {
        id: NB_WHISPER_SMALL_Q5_ID,
        name: "NB-Whisper Small (Norwegian, Q5_0)",
        backend: SpeechBackend::Whisper,
        summary: "Compact Norwegian NB-Whisper Small (~167 MB) for fast dictation and low-RAM setups.",
        approx_bytes: 175_209_680,
        approx_ram_bytes: 420_000_000,
        languages: NB_WHISPER_LANGUAGES,
        supports_language_hint: true,
        recommended: false,
        files: &[ModelArtifact {
            filename: "ggml-nb-whisper-small-q5_0.bin",
            urls: &["https://huggingface.co/NbAiLab/nb-whisper-small/resolve/main/ggml-model-q5_0.bin"],
            approx_bytes: 175_209_680,
        }],
        external_aliases: &["nb-whisper-small-q5_0.bin"],
    },
    SpeechModelSpec {
        id: "nb-whisper-base-q5_0",
        name: "NB-Whisper Base (Norwegian, Q5_0)",
        backend: SpeechBackend::Whisper,
        summary: "Lightweight Norwegian NB-Whisper Base (~53 MB) for ultra-fast local dictation.",
        approx_bytes: 55_295_450,
        approx_ram_bytes: 240_000_000,
        languages: NB_WHISPER_LANGUAGES,
        supports_language_hint: true,
        recommended: false,
        files: &[ModelArtifact {
            filename: "ggml-nb-whisper-base-q5_0.bin",
            urls: &["https://huggingface.co/NbAiLab/nb-whisper-base/resolve/main/ggml-model-q5_0.bin"],
            approx_bytes: 55_295_450,
        }],
        external_aliases: &["nb-whisper-base-q5_0.bin"],
    },
    SpeechModelSpec {
        id: "nb-whisper-tiny-q5_0",
        name: "NB-Whisper Tiny (Norwegian, Q5_0)",
        backend: SpeechBackend::Whisper,
        summary: "Ultra-compact Norwegian NB-Whisper Tiny (~28 MB) for near-instant low-resource transcription.",
        approx_bytes: 29_875_738,
        approx_ram_bytes: 160_000_000,
        languages: NB_WHISPER_LANGUAGES,
        supports_language_hint: true,
        recommended: false,
        files: &[ModelArtifact {
            filename: "ggml-nb-whisper-tiny-q5_0.bin",
            urls: &["https://huggingface.co/NbAiLab/nb-whisper-tiny/resolve/main/ggml-model-q5_0.bin"],
            approx_bytes: 29_875_738,
        }],
        external_aliases: &["nb-whisper-tiny-q5_0.bin"],
    },
    // --- KB-Whisper (National Library of Sweden / KBLab) ---
    SpeechModelSpec {
        id: KB_WHISPER_LARGE_Q5_COREML_ID,
        name: "KB-Whisper Large (Swedish, Neural Engine)",
        backend: SpeechBackend::WhisperCoreMl,
        summary: "National Library of Sweden's flagship Swedish KB-Whisper Large trained on 50,000+ hours of Swedish speech, offloading its 32-layer encoder to Apple's Neural Engine via whisper.cpp Core ML + Q5_0 CPU decoder (0% GPU usage).",
        approx_bytes: 2_257_797_647,
        approx_ram_bytes: 2_200_000_000,
        languages: KB_WHISPER_LANGUAGES,
        supports_language_hint: true,
        recommended: true,
        files: &[
            ModelArtifact {
                filename: "ggml-kb-whisper-large-q5_0.bin",
                urls: &["https://huggingface.co/KBLab/kb-whisper-large/resolve/main/ggml-model-q5_0.bin"],
                approx_bytes: 1_081_140_203,
            },
            ModelArtifact {
                filename: "ggml-kb-whisper-large-encoder.mlmodelc",
                urls: &["https://huggingface.co/taagedal/whisper-encoders-coreml/resolve/main/ggml-kb-whisper-large-encoder.mlmodelc.zip"],
                approx_bytes: 1_176_657_444,
            },
        ],
        external_aliases: &["kb-whisper-large-q5_0.bin"],
    },
    SpeechModelSpec {
        id: "kb-whisper-large-coreml",
        name: "KB-Whisper Large (Swedish, Full F16 · Neural Engine)",
        backend: SpeechBackend::WhisperCoreMl,
        summary: "Unquantized National Library of Sweden KB-Whisper Large offloading its 32-layer FP16 encoder to Apple's Neural Engine via whisper.cpp Core ML + Full F16 CPU decoder (0% GPU usage) for maximum Swedish accuracy.",
        approx_bytes: 4_271_690_927,
        approx_ram_bytes: 4_200_000_000,
        languages: KB_WHISPER_LANGUAGES,
        supports_language_hint: true,
        recommended: false,
        files: &[
            ModelArtifact {
                filename: "ggml-kb-whisper-large.bin",
                urls: &["https://huggingface.co/KBLab/kb-whisper-large/resolve/main/ggml-model.bin"],
                approx_bytes: 3_095_033_483,
            },
            ModelArtifact {
                filename: "ggml-kb-whisper-large-encoder.mlmodelc",
                urls: &["https://huggingface.co/taagedal/whisper-encoders-coreml/resolve/main/ggml-kb-whisper-large-encoder.mlmodelc.zip"],
                approx_bytes: 1_176_657_444,
            },
        ],
        external_aliases: &["kb-whisper-large.bin"],
    },
    SpeechModelSpec {
        id: KB_WHISPER_MEDIUM_Q5_COREML_ID,
        name: "KB-Whisper Medium (Swedish, Neural Engine)",
        backend: SpeechBackend::WhisperCoreMl,
        summary: "Balanced Swedish KB-Whisper Medium offloading its encoder to Apple's Neural Engine via whisper.cpp Core ML + Q5_0 CPU decoder (0% GPU usage).",
        approx_bytes: 1_108_370_299,
        approx_ram_bytes: 1_300_000_000,
        languages: KB_WHISPER_LANGUAGES,
        supports_language_hint: true,
        recommended: false,
        files: &[
            ModelArtifact {
                filename: "ggml-kb-whisper-medium-q5_0.bin",
                urls: &["https://huggingface.co/KBLab/kb-whisper-medium/resolve/main/ggml-model-q5_0.bin"],
                approx_bytes: 539_212_484,
            },
            ModelArtifact {
                filename: "ggml-kb-whisper-medium-encoder.mlmodelc",
                urls: &["https://huggingface.co/taagedal/whisper-encoders-coreml/resolve/main/ggml-kb-whisper-medium-encoder.mlmodelc.zip"],
                approx_bytes: 569_157_815,
            },
        ],
        external_aliases: &["kb-whisper-medium-q5_0.bin"],
    },
    SpeechModelSpec {
        id: KB_WHISPER_SMALL_Q5_COREML_ID,
        name: "KB-Whisper Small (Swedish, Neural Engine)",
        backend: SpeechBackend::WhisperCoreMl,
        summary: "Compact Swedish KB-Whisper Small (~323 MB total) offloading its encoder to Apple's Neural Engine via whisper.cpp Core ML + Q5_0 CPU decoder (0% GPU usage).",
        approx_bytes: 338_302_773,
        approx_ram_bytes: 600_000_000,
        languages: KB_WHISPER_LANGUAGES,
        supports_language_hint: true,
        recommended: false,
        files: &[
            ModelArtifact {
                filename: "ggml-kb-whisper-small-q5_0.bin",
                urls: &["https://huggingface.co/KBLab/kb-whisper-small/resolve/main/ggml-model-q5_0.bin"],
                approx_bytes: 175_209_680,
            },
            ModelArtifact {
                filename: "ggml-kb-whisper-small-encoder.mlmodelc",
                urls: &["https://huggingface.co/taagedal/whisper-encoders-coreml/resolve/main/ggml-kb-whisper-small-encoder.mlmodelc.zip"],
                approx_bytes: 163_093_093,
            },
        ],
        external_aliases: &["kb-whisper-small-q5_0.bin"],
    },
    SpeechModelSpec {
        id: "kb-whisper-base-q5_0-coreml",
        name: "KB-Whisper Base (Swedish, Neural Engine)",
        backend: SpeechBackend::WhisperCoreMl,
        summary: "Lightweight Swedish KB-Whisper Base (~89 MB total) with Core ML Neural Engine encoder offload + Q5_0 CPU decoder (0% GPU usage).",
        approx_bytes: 93_056_980,
        approx_ram_bytes: 320_000_000,
        languages: KB_WHISPER_LANGUAGES,
        supports_language_hint: true,
        recommended: false,
        files: &[
            ModelArtifact {
                filename: "ggml-kb-whisper-base-q5_0.bin",
                urls: &["https://huggingface.co/KBLab/kb-whisper-base/resolve/main/ggml-model-q5_0.bin"],
                approx_bytes: 55_295_450,
            },
            ModelArtifact {
                filename: "ggml-kb-whisper-base-encoder.mlmodelc",
                urls: &["https://huggingface.co/taagedal/whisper-encoders-coreml/resolve/main/ggml-kb-whisper-base-encoder.mlmodelc.zip"],
                approx_bytes: 37_761_530,
            },
        ],
        external_aliases: &["kb-whisper-base-q5_0.bin"],
    },
    SpeechModelSpec {
        id: "kb-whisper-tiny-q5_0-coreml",
        name: "KB-Whisper Tiny (Swedish, Neural Engine)",
        backend: SpeechBackend::WhisperCoreMl,
        summary: "Ultra-compact Swedish KB-Whisper Tiny (~43 MB total) with Core ML Neural Engine encoder offload + Q5_0 CPU decoder (0% GPU usage).",
        approx_bytes: 44_809_007,
        approx_ram_bytes: 200_000_000,
        languages: KB_WHISPER_LANGUAGES,
        supports_language_hint: true,
        recommended: false,
        files: &[
            ModelArtifact {
                filename: "ggml-kb-whisper-tiny-q5_0.bin",
                urls: &["https://huggingface.co/KBLab/kb-whisper-tiny/resolve/main/ggml-model-q5_0.bin"],
                approx_bytes: 29_875_738,
            },
            ModelArtifact {
                filename: "ggml-kb-whisper-tiny-encoder.mlmodelc",
                urls: &["https://huggingface.co/taagedal/whisper-encoders-coreml/resolve/main/ggml-kb-whisper-tiny-encoder.mlmodelc.zip"],
                approx_bytes: 14_933_269,
            },
        ],
        external_aliases: &["kb-whisper-tiny-q5_0.bin"],
    },
    SpeechModelSpec {
        id: KB_WHISPER_LARGE_Q5_ID,
        name: "KB-Whisper Large (Swedish, Q5_0)",
        backend: SpeechBackend::Whisper,
        summary: "National Library of Sweden's flagship Swedish Whisper Large trained on 50,000+ hours of Swedish speech (Q5_0). Far higher Swedish accuracy than stock Whisper.",
        approx_bytes: 1_081_140_203,
        approx_ram_bytes: 1_750_000_000,
        languages: KB_WHISPER_LANGUAGES,
        supports_language_hint: true,
        recommended: true,
        files: &[ModelArtifact {
            filename: "ggml-kb-whisper-large-q5_0.bin",
            urls: &["https://huggingface.co/KBLab/kb-whisper-large/resolve/main/ggml-model-q5_0.bin"],
            approx_bytes: 1_081_140_203,
        }],
        external_aliases: &["kb-whisper-large-q5_0.bin"],
    },
    SpeechModelSpec {
        id: "kb-whisper-large",
        name: "KB-Whisper Large (Swedish, Full F16)",
        backend: SpeechBackend::Whisper,
        summary: "Unquantized National Library of Sweden KB-Whisper Large (~2.9 GB) for maximum Swedish transcription accuracy.",
        approx_bytes: 3_095_033_483,
        approx_ram_bytes: 3_900_000_000,
        languages: KB_WHISPER_LANGUAGES,
        supports_language_hint: true,
        recommended: false,
        files: &[ModelArtifact {
            filename: "ggml-kb-whisper-large.bin",
            urls: &["https://huggingface.co/KBLab/kb-whisper-large/resolve/main/ggml-model.bin"],
            approx_bytes: 3_095_033_483,
        }],
        external_aliases: &["kb-whisper-large.bin"],
    },
    SpeechModelSpec {
        id: KB_WHISPER_MEDIUM_Q5_ID,
        name: "KB-Whisper Medium (Swedish, Q5_0)",
        backend: SpeechBackend::Whisper,
        summary: "Balanced Swedish KB-Whisper Medium (~514 MB) with strong accuracy and fast Metal inference.",
        approx_bytes: 539_212_484,
        approx_ram_bytes: 950_000_000,
        languages: KB_WHISPER_LANGUAGES,
        supports_language_hint: true,
        recommended: false,
        files: &[ModelArtifact {
            filename: "ggml-kb-whisper-medium-q5_0.bin",
            urls: &["https://huggingface.co/KBLab/kb-whisper-medium/resolve/main/ggml-model-q5_0.bin"],
            approx_bytes: 539_212_484,
        }],
        external_aliases: &["kb-whisper-medium-q5_0.bin"],
    },
    SpeechModelSpec {
        id: KB_WHISPER_SMALL_Q5_ID,
        name: "KB-Whisper Small (Swedish, Q5_0)",
        backend: SpeechBackend::Whisper,
        summary: "Compact Swedish KB-Whisper Small (~167 MB) for fast dictation and modest memory usage.",
        approx_bytes: 175_209_680,
        approx_ram_bytes: 420_000_000,
        languages: KB_WHISPER_LANGUAGES,
        supports_language_hint: true,
        recommended: false,
        files: &[ModelArtifact {
            filename: "ggml-kb-whisper-small-q5_0.bin",
            urls: &["https://huggingface.co/KBLab/kb-whisper-small/resolve/main/ggml-model-q5_0.bin"],
            approx_bytes: 175_209_680,
        }],
        external_aliases: &["kb-whisper-small-q5_0.bin"],
    },
    SpeechModelSpec {
        id: "kb-whisper-base-q5_0",
        name: "KB-Whisper Base (Swedish, Q5_0)",
        backend: SpeechBackend::Whisper,
        summary: "Lightweight Swedish KB-Whisper Base (~53 MB) for ultra-fast local dictation.",
        approx_bytes: 55_295_450,
        approx_ram_bytes: 240_000_000,
        languages: KB_WHISPER_LANGUAGES,
        supports_language_hint: true,
        recommended: false,
        files: &[ModelArtifact {
            filename: "ggml-kb-whisper-base-q5_0.bin",
            urls: &["https://huggingface.co/KBLab/kb-whisper-base/resolve/main/ggml-model-q5_0.bin"],
            approx_bytes: 55_295_450,
        }],
        external_aliases: &["kb-whisper-base-q5_0.bin"],
    },
    SpeechModelSpec {
        id: "kb-whisper-tiny-q5_0",
        name: "KB-Whisper Tiny (Swedish, Q5_0)",
        backend: SpeechBackend::Whisper,
        summary: "Ultra-compact Swedish KB-Whisper Tiny (~28 MB) for near-instant low-resource Swedish transcription.",
        approx_bytes: 29_875_738,
        approx_ram_bytes: 160_000_000,
        languages: KB_WHISPER_LANGUAGES,
        supports_language_hint: true,
        recommended: false,
        files: &[ModelArtifact {
            filename: "ggml-kb-whisper-tiny-q5_0.bin",
            urls: &["https://huggingface.co/KBLab/kb-whisper-tiny/resolve/main/ggml-model-q5_0.bin"],
            approx_bytes: 29_875_738,
        }],
        external_aliases: &["kb-whisper-tiny-q5_0.bin"],
    },
];

/// Looks up a curated speech model (including Silero VAD) by ID.
pub fn find_model(id: &str) -> Option<&'static SpeechModelSpec> {
    if id == SILERO_VAD_ID {
        return Some(&SILERO_VAD_SPEC);
    }
    SPEECH_MODELS.iter().find(|m| m.id == id)
}

/// Looks up display metadata for an ISO language code (`"auto"` or e.g. `"no"`).
pub fn find_language(code: &str) -> Option<&'static LanguageOption> {
    let norm = code.trim().to_ascii_lowercase();
    LANGUAGES.iter().find(|l| l.code == norm)
}

/// Returns a human-readable label for a language code.
pub fn language_label(code: &str) -> String {
    if let Some(opt) = find_language(code) {
        opt.label.to_string()
    } else if code.trim().is_empty() || code.eq_ignore_ascii_case("auto") {
        "Auto-detect".to_string()
    } else {
        code.trim().to_ascii_uppercase()
    }
}

/// Returns all STT models supporting `lang_code`, ordered with recommended models first.
pub fn models_for_language(lang_code: &str) -> Vec<&'static SpeechModelSpec> {
    models_for_language_and_runner(lang_code, SpeechRunner::All)
}

/// Returns all STT models supporting `lang_code` and matching `runner`, ordered with recommended
/// picks first.
pub fn models_for_language_and_runner(
    lang_code: &str,
    runner: SpeechRunner,
) -> Vec<&'static SpeechModelSpec> {
    let apple_silicon = cfg!(all(target_os = "macos", target_arch = "aarch64"));
    let mut matching: Vec<&'static SpeechModelSpec> = SPEECH_MODELS
        .iter()
        .filter(|m| {
            m.supports_language(lang_code)
                && runner.matches_backend(m.backend)
                && (!matches!(
                    m.backend,
                    SpeechBackend::ParakeetCoreMl | SpeechBackend::WhisperCoreMl
                ) || apple_silicon)
        })
        .collect();
    let norm = lang_code.trim().to_ascii_lowercase();
    let parakeet_native =
        norm == "auto" || norm.is_empty() || PARAKEET_V3_LANGUAGES.contains(&norm.as_str());
    let arabic_preferred = norm == "ar";
    let is_norwegian = matches!(norm.as_str(), "no" | "nb" | "nn");
    let is_swedish = norm == "sv";
    matching.sort_by_key(|m| {
        let rec_rank = if m.recommended { 0 } else { 1 };
        let lang_specialist_rank = if (is_norwegian && m.family_id() == "nb-whisper")
            || (is_swedish && m.family_id() == "kb-whisper")
        {
            0
        } else if m.family_id() == "nb-whisper" || m.family_id() == "kb-whisper" {
            // Keep language-specialized NB/KB models below multilingual defaults when viewing Auto/English.
            2
        } else {
            1
        };
        let engine_rank = if arabic_preferred {
            match m.backend {
                SpeechBackend::TranscribeCpp => 0,
                SpeechBackend::WhisperCoreMl => 1,
                SpeechBackend::Whisper => 2,
                SpeechBackend::ParakeetCoreMl => 3,
                SpeechBackend::Parakeet => 4,
                SpeechBackend::Miskal => 5,
                SpeechBackend::SileroVad => 6,
                _ => 5,
            }
        } else {
            match (parakeet_native, m.backend) {
                (true, SpeechBackend::ParakeetCoreMl) => 0,
                (true, SpeechBackend::Parakeet) => 1,
                (true, SpeechBackend::TranscribeCpp) => 2,
                (true, SpeechBackend::WhisperCoreMl) => 3,
                (true, SpeechBackend::Whisper) => 4,
                (false, SpeechBackend::WhisperCoreMl) => 0,
                (false, SpeechBackend::Whisper) => 1,
                (false, SpeechBackend::TranscribeCpp) => 2,
                (false, SpeechBackend::ParakeetCoreMl) => 3,
                (false, SpeechBackend::Parakeet) => 4,
                (_, SpeechBackend::Miskal) => 5,
                (_, SpeechBackend::SileroVad) => 6,
                _ => 5,
            }
        };
        (rec_rank, engine_rank, lang_specialist_rank)
    });
    matching
}

/// Progress update emitted while downloading a speech model.
#[derive(Debug, Clone, Copy)]
pub struct SpeechDownloadProgress {
    pub done_bytes: u64,
    pub total_bytes: u64,
}

/// Downloads every artifact of `spec` into `<speech_models_dir>/<spec.id>/` with resumable
/// `.part` files, fallback mirror URLs, and cooperative cancellation.
pub async fn download_model(
    spec: &SpeechModelSpec,
    speech_models_dir: &Path,
    hf_token: Option<&str>,
    cancel: Arc<AtomicBool>,
    mut on_progress: impl FnMut(SpeechDownloadProgress),
) -> anyhow::Result<PathBuf> {
    let dir = spec.dir(speech_models_dir);
    let _guard = speech_download_lock(&dir).lock_owned().await;
    tokio::fs::create_dir_all(&dir)
        .await
        .with_context(|| format!("creating {}", dir.display()))?;

    let client = reqwest::Client::builder()
        .user_agent("AgentSuperviser/0.5")
        .connect_timeout(Duration::from_secs(30))
        .read_timeout(Duration::from_secs(60))
        .build()
        .context("building HTTP client for speech model download")?;

    let total_estimated: u64 = spec.files.iter().map(|f| f.approx_bytes).sum();
    let mut completed_before_current: u64 = 0;

    for artifact in spec.files {
        if cancel.load(Ordering::Relaxed) {
            bail!("Download cancelled");
        }
        let dest = dir.join(artifact.filename);
        let is_mlmodelc_zip = artifact.filename.ends_with(".mlmodelc")
            && artifact.urls.iter().any(|u| u.ends_with(".zip"));
        if is_artifact_present(&dir, artifact.filename) {
            let existing_len = artifact_bytes(&dir, artifact.filename);
            completed_before_current += existing_len;
            on_progress(SpeechDownloadProgress {
                done_bytes: completed_before_current,
                total_bytes: total_estimated.max(completed_before_current),
            });
            continue;
        }
        if let Some(parent) = dest.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .with_context(|| format!("creating {}", parent.display()))?;
        }

        // Smart local reuse: if a Whisper Core ML model needs a `.bin` file that the user already
        // downloaded for a standard Whisper model under `speech_models_dir`, hard-link it in place
        // (instant, zero extra disk space, independent deletion).
        if spec.backend == SpeechBackend::WhisperCoreMl
            && artifact.filename.ends_with(".bin")
            && let Some(reused) = try_hardlink_existing_whisper_bin(
                speech_models_dir,
                spec.id,
                artifact.filename,
                &dest,
            )
            .await
        {
            completed_before_current += reused;
            on_progress(SpeechDownloadProgress {
                done_bytes: completed_before_current,
                total_bytes: total_estimated.max(completed_before_current),
            });
            continue;
        }

        let download_dest = if is_mlmodelc_zip {
            dir.join(format!("{}.zip", artifact.filename))
        } else {
            dest.clone()
        };
        let part = dir.join(format!(
            "{}.part",
            if is_mlmodelc_zip {
                format!("{}.zip", artifact.filename)
            } else {
                artifact.filename.to_string()
            }
        ));
        let mut last_err: Option<anyhow::Error> = None;
        let mut downloaded_len: Option<u64> = None;

        for (mirror_idx, &url) in artifact.urls.iter().enumerate() {
            if cancel.load(Ordering::Relaxed) {
                bail!("Download cancelled");
            }
            if mirror_idx > 0 {
                // Never splice partial bytes written by a failed mirror with a different mirror.
                let _ = tokio::fs::remove_file(&part).await;
            }
            match download_single_artifact(
                &client,
                url,
                &part,
                &download_dest,
                hf_token,
                &cancel,
                completed_before_current,
                total_estimated,
                &mut on_progress,
            )
            .await
            {
                Ok(len) => {
                    downloaded_len = Some(len);
                    break;
                }
                Err(err) => {
                    if cancel.load(Ordering::Relaxed) {
                        return Err(err);
                    }
                    tracing::warn!("speech download mirror {url} failed: {err:#}");
                    last_err = Some(err);
                }
            }
        }

        let Some(len) = downloaded_len else {
            return Err(last_err.unwrap_or_else(|| {
                anyhow::anyhow!("no download URL configured for {}", artifact.filename)
            }));
        };
        if is_mlmodelc_zip {
            let zip_for_extract = download_dest.clone();
            let dest_for_extract = dest.clone();
            let cancel_for_extract = cancel.clone();
            let extract_res = tokio::task::spawn_blocking(move || {
                extract_mlmodelc_zip_cancellable(
                    &zip_for_extract,
                    &dest_for_extract,
                    &cancel_for_extract,
                )
            })
            .await
            .context("joining Core ML archive extraction task")?;
            let _ = tokio::fs::remove_file(&download_dest).await;
            extract_res?;
        }
        completed_before_current += len;
    }

    on_progress(SpeechDownloadProgress {
        done_bytes: completed_before_current,
        total_bytes: completed_before_current,
    });
    Ok(dir)
}

#[allow(clippy::too_many_arguments)]
async fn download_single_artifact(
    client: &reqwest::Client,
    url: &str,
    part: &Path,
    dest: &Path,
    hf_token: Option<&str>,
    cancel: &AtomicBool,
    base_done: u64,
    total_estimated: u64,
    on_progress: &mut impl FnMut(SpeechDownloadProgress),
) -> anyhow::Result<u64> {
    let mut existing = tokio::fs::metadata(part)
        .await
        .ok()
        .filter(|m| m.is_file())
        .map(|m| m.len())
        .unwrap_or(0);

    let mut req = client.get(url);
    if existing > 0 {
        req = req.header(reqwest::header::RANGE, format!("bytes={existing}-"));
    }
    if let Some(tok) = hf_token.map(str::trim).filter(|s| !s.is_empty())
        && url.contains("huggingface.co")
    {
        req = req.bearer_auth(tok);
    }

    let resp = req
        .send()
        .await
        .with_context(|| format!("requesting {url}"))?;
    let status = resp.status();

    let mut range_total: Option<u64> = None;
    let append = if status == reqwest::StatusCode::PARTIAL_CONTENT {
        let parsed = resp
            .headers()
            .get(reqwest::header::CONTENT_RANGE)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.strip_prefix("bytes "))
            .and_then(|s| s.split_once('/'))
            .and_then(|(span, total_str)| {
                let (start_str, end_str) = span.split_once('-')?;
                let start = start_str.trim().parse::<u64>().ok()?;
                let end = end_str.trim().parse::<u64>().ok()?;
                let total = if total_str.trim() == "*" {
                    None
                } else {
                    Some(total_str.trim().parse::<u64>().ok()?)
                };
                Some((start, end, total))
            });
        let Some((start, end, total)) = parsed else {
            let _ = tokio::fs::remove_file(part).await;
            bail!("Server returned malformed Content-Range while resuming {url}");
        };
        if start != existing || end < existing || total.is_some_and(|t| t <= end) {
            let _ = tokio::fs::remove_file(part).await;
            bail!("Server returned mismatched Content-Range while resuming {url}");
        }
        range_total = total;
        true
    } else if status.is_success() {
        existing = 0;
        false
    } else if status == reqwest::StatusCode::RANGE_NOT_SATISFIABLE && existing > 0 {
        // Only finalize if the server confirms exact total length matching `existing`.
        let remote_total = resp
            .headers()
            .get(reqwest::header::CONTENT_RANGE)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.strip_prefix("bytes */"))
            .and_then(|n| n.trim().parse::<u64>().ok());
        if remote_total == Some(existing) {
            #[cfg(target_os = "windows")]
            let _ = tokio::fs::remove_file(dest).await;
            tokio::fs::rename(part, dest)
                .await
                .with_context(|| format!("finalizing {}", dest.display()))?;
            return Ok(existing);
        }
        let _ = tokio::fs::remove_file(part).await;
        bail!(
            "HTTP 416 downloading {url} (partial size {existing} does not match remote size {remote_total:?})"
        );
    } else {
        bail!("HTTP {} downloading {}", status.as_u16(), url);
    };

    let content_len = resp.content_length().unwrap_or(0);
    let expected_file_total = range_total.unwrap_or_else(|| {
        if content_len > 0 {
            existing + content_len
        } else {
            0
        }
    });
    let effective_total = total_estimated.max(base_done + expected_file_total);

    let mut file = if append {
        tokio::fs::OpenOptions::new()
            .append(true)
            .open(part)
            .await
            .with_context(|| format!("opening {} for resume", part.display()))?
    } else {
        tokio::fs::File::create(part)
            .await
            .with_context(|| format!("creating {}", part.display()))?
    };

    let mut done_file = existing;
    let mut stream = resp.bytes_stream();
    let mut last_emit = std::time::Instant::now();
    let mut last_progress = std::time::Instant::now();
    const STALL_TIMEOUT: Duration = Duration::from_secs(60);

    loop {
        if cancel.load(Ordering::Relaxed) {
            file.flush().await.ok();
            bail!("Download cancelled");
        }
        let next = match tokio::time::timeout(Duration::from_millis(500), stream.next()).await {
            Ok(Some(chunk)) => chunk,
            Ok(None) => break,
            Err(_) => {
                if last_progress.elapsed() >= STALL_TIMEOUT {
                    file.flush().await.ok();
                    bail!("Download stalled with no data for {}s from {url}", STALL_TIMEOUT.as_secs());
                }
                continue;
            }
        };
        let chunk = next.with_context(|| format!("reading stream from {url}"))?;
        last_progress = std::time::Instant::now();
        file.write_all(&chunk)
            .await
            .with_context(|| format!("writing {}", part.display()))?;
        done_file += chunk.len() as u64;
        if last_emit.elapsed() >= Duration::from_millis(120) {
            on_progress(SpeechDownloadProgress {
                done_bytes: base_done + done_file,
                total_bytes: effective_total.max(base_done + done_file),
            });
            last_emit = std::time::Instant::now();
        }
    }

    file.flush().await?;
    drop(file);

    if done_file == 0 {
        let _ = tokio::fs::remove_file(part).await;
        bail!("downloaded file from {url} was empty");
    }
    if expected_file_total > 0 && done_file != expected_file_total {
        if done_file > expected_file_total {
            let _ = tokio::fs::remove_file(part).await;
        }
        bail!(
            "incomplete download from {url}: got {done_file} of {expected_file_total} bytes"
        );
    }

    #[cfg(target_os = "windows")]
    let _ = tokio::fs::remove_file(dest).await;
    tokio::fs::rename(part, dest)
        .await
        .with_context(|| format!("moving {} to {}", part.display(), dest.display()))?;

    on_progress(SpeechDownloadProgress {
        done_bytes: base_done + done_file,
        total_bytes: effective_total.max(base_done + done_file),
    });
    Ok(done_file)
}

/// Removes an installed speech model directory from disk.
pub fn delete_model(spec: &SpeechModelSpec, speech_models_dir: &Path) -> anyhow::Result<()> {
    let dir = spec.dir(speech_models_dir);
    if dir.exists() {
        std::fs::remove_dir_all(&dir)
            .with_context(|| format!("removing {}", dir.display()))?;
    }
    Ok(())
}

async fn try_hardlink_existing_whisper_bin(
    speech_models_dir: &Path,
    skip_id: &str,
    filename: &str,
    dest: &Path,
) -> Option<u64> {
    for other in SPEECH_MODELS {
        if other.id == skip_id
            || !matches!(
                other.backend,
                SpeechBackend::Whisper | SpeechBackend::WhisperCoreMl
            )
        {
            continue;
        }
        let candidate = other.dir(speech_models_dir).join(filename);
        let Ok(meta) = tokio::fs::metadata(&candidate).await else {
            continue;
        };
        if !meta.is_file() || meta.len() == 0 {
            continue;
        }
        if tokio::fs::hard_link(&candidate, dest).await.is_ok() {
            tracing::info!(
                "reused existing {} via hard-link at {}",
                candidate.display(),
                dest.display()
            );
            return Some(meta.len());
        }
    }
    None
}

const MAX_MLMODELC_ZIP_ENTRIES: usize = 512;
const MAX_MLMODELC_UNCOMPRESSED_BYTES: u64 = 4 * 1024 * 1024 * 1024;

/// Safely extracts a `whisper.cpp` Core ML encoder `.mlmodelc.zip` archive into `dest_dir`
/// (e.g. `<model_dir>/ggml-large-v3-turbo-encoder.mlmodelc`), enforcing zip-slip protection,
/// symlink rejection, entry-count & uncompressed-size caps, and atomic directory swap.
pub fn extract_mlmodelc_zip(zip_path: &Path, dest_dir: &Path) -> anyhow::Result<()> {
    let never = AtomicBool::new(false);
    extract_mlmodelc_zip_cancellable(zip_path, dest_dir, &never)
}

fn extract_mlmodelc_zip_cancellable(
    zip_path: &Path,
    dest_dir: &Path,
    cancel: &AtomicBool,
) -> anyhow::Result<()> {
    if cancel.load(Ordering::Relaxed) {
        bail!("Speech model download cancelled.");
    }
    let parent = dest_dir
        .parent()
        .context("Core ML encoder destination missing parent directory")?;
    let expected_bundle_name = dest_dir
        .file_name()
        .and_then(|n| n.to_str())
        .context("Core ML encoder destination missing bundle name")?;

    let file = std::fs::File::open(zip_path)
        .with_context(|| format!("opening Core ML archive {}", zip_path.display()))?;
    let mut archive = zip::ZipArchive::new(file)
        .with_context(|| format!("reading Core ML zip {}", zip_path.display()))?;

    if archive.len() > MAX_MLMODELC_ZIP_ENTRIES {
        bail!(
            "Core ML archive {} has {} entries (exceeds cap of {MAX_MLMODELC_ZIP_ENTRIES})",
            zip_path.display(),
            archive.len()
        );
    }

    let seq = SILERO_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let stage = parent.join(format!(
        ".{expected_bundle_name}.{}.{seq}.stage",
        std::process::id()
    ));
    if stage.exists() {
        let _ = std::fs::remove_dir_all(&stage);
    }
    std::fs::create_dir_all(&stage)
        .with_context(|| format!("creating staging dir {}", stage.display()))?;

    let res = (|| -> anyhow::Result<()> {
        let mut total_written = 0u64;
        for i in 0..archive.len() {
            let mut entry = archive
                .by_index(i)
                .with_context(|| format!("reading zip entry #{i}"))?;
            let entry_name = entry
                .name()
                .map(|s| s.into_owned())
                .unwrap_or_else(|_| format!("#{i}"));
            if entry.is_symlink() {
                bail!("refusing symlink entry `{entry_name}` inside Core ML archive");
            }
            let Some(enclosed) = entry.enclosed_name() else {
                bail!("refusing unsafe path `{entry_name}` inside Core ML archive");
            };
            // Skip macOS Finder metadata entries if present in third-party zips.
            if enclosed
                .components()
                .next()
                .and_then(|c| c.as_os_str().to_str())
                == Some("__MACOSX")
            {
                continue;
            }
            // Strip optional top-level `<bundle>.mlmodelc/` folder so extracted contents always
            // land directly inside `dest_dir`.
            let rel: PathBuf = {
                let mut comps = enclosed.components();
                match comps.next() {
                    Some(std::path::Component::Normal(first))
                        if first.to_str() == Some(expected_bundle_name) =>
                    {
                        comps.collect()
                    }
                    _ => enclosed,
                }
            };
            if rel.as_os_str().is_empty() {
                continue;
            }
            let out_path = stage.join(&rel);
            if entry.is_dir() {
                std::fs::create_dir_all(&out_path)
                    .with_context(|| format!("creating {}", out_path.display()))?;
                continue;
            }
            if let Some(p) = out_path.parent() {
                std::fs::create_dir_all(p)
                    .with_context(|| format!("creating {}", p.display()))?;
            }
            let mut out_file = std::fs::File::create(&out_path)
                .with_context(|| format!("creating {}", out_path.display()))?;
            let mut buf = [0u8; 64 * 1024];
            loop {
                if cancel.load(Ordering::Relaxed) {
                    bail!("Speech model download cancelled.");
                }
                let n = std::io::Read::read(&mut entry, &mut buf)
                    .with_context(|| format!("decompressing {entry_name}"))?;
                if n == 0 {
                    break;
                }
                total_written = total_written.saturating_add(n as u64);
                if total_written > MAX_MLMODELC_UNCOMPRESSED_BYTES {
                    bail!(
                        "Core ML archive exceeded uncompressed size limit ({MAX_MLMODELC_UNCOMPRESSED_BYTES} bytes)"
                    );
                }
                std::io::Write::write_all(&mut out_file, &buf[..n])
                    .with_context(|| format!("writing {}", out_path.display()))?;
            }
        }

        if cancel.load(Ordering::Relaxed) {
            bail!("Speech model download cancelled.");
        }
        if !crate::coreml_whisper::is_valid_mlmodelc_dir(&stage) {
            bail!(
                "extracted Core ML archive {} does not contain a valid .mlmodelc bundle",
                zip_path.display()
            );
        }

        if let Ok(meta) = std::fs::symlink_metadata(dest_dir) {
            if meta.is_dir() {
                std::fs::remove_dir_all(dest_dir)
                    .with_context(|| format!("replacing existing {}", dest_dir.display()))?;
            } else {
                std::fs::remove_file(dest_dir)
                    .with_context(|| format!("replacing existing {}", dest_dir.display()))?;
            }
        }
        std::fs::rename(&stage, dest_dir).with_context(|| {
            format!(
                "activating extracted Core ML bundle at {}",
                dest_dir.display()
            )
        })?;
        Ok(())
    })();

    if res.is_err() {
        let _ = std::fs::remove_dir_all(&stage);
    }
    res
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn language_filtering_includes_parakeet_for_european_and_whisper_for_norwegian_and_japanese() {
        let expected_top_parakeet = if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
            PARAKEET_V3_COREML_ID
        } else {
            PARAKEET_V3_ID
        };
        let expected_top_whisper = if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
            WHISPER_TURBO_Q5_COREML_ID
        } else {
            WHISPER_TURBO_Q5_ID
        };

        let en = models_for_language("en");
        assert_eq!(en[0].id, expected_top_parakeet);
        assert!(en.iter().any(|m| m.id == PARAKEET_V3_ID));
        assert!(en.iter().any(|m| m.id == WHISPER_TURBO_Q5_ID));

        let expected_top_norwegian = if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
            NB_WHISPER_LARGE_Q5_COREML_ID
        } else {
            NB_WHISPER_LARGE_Q5_ID
        };

        // Norwegian is not in Parakeet v3's 25-language set, so NB-Whisper Large leads (ANE first on Apple Silicon).
        let no = models_for_language("no");
        assert!(!no.iter().any(|m| m.id == PARAKEET_V3_ID));
        assert!(!no.iter().any(|m| m.id == PARAKEET_V3_COREML_ID));
        assert_eq!(no[0].id, expected_top_norwegian);

        // Japanese is Whisper/Cohere-only (no Parakeet).
        let ja = models_for_language("ja");
        assert!(!ja.iter().any(|m| m.id == PARAKEET_V3_ID));
        assert!(!ja.iter().any(|m| m.id == PARAKEET_V3_COREML_ID));
        assert_eq!(ja[0].id, expected_top_whisper);

        // Swedish IS in Parakeet v3's set.
        let sv = models_for_language("sv");
        assert_eq!(sv[0].id, expected_top_parakeet);
        assert!(sv.iter().any(|m| m.id == PARAKEET_V3_ID));

        // Arabic leads with Cohere Transcribe 2.0 (2B and Nano), followed by Whisper Turbo.
        let ar = models_for_language("ar");
        assert_eq!(ar[0].id, COHERE_TRANSCRIBE_2_ID);
        assert_eq!(ar[1].id, COHERE_TRANSCRIBE_2_NANO_ID);
        assert!(ar.iter().any(|m| m.id == WHISPER_TURBO_Q5_ID));
        assert!(!ar.iter().any(|m| m.id == PARAKEET_V3_ID));
        assert!(!ar.iter().any(|m| m.id == PARAKEET_V3_COREML_ID));
        assert!(!ar.iter().any(|m| m.id == MISKAL_EN_LM_ID));

        // Miskal English is offered for English and Auto, not for Norwegian/Arabic.
        assert!(en.iter().any(|m| m.id == MISKAL_EN_LM_ID));
        assert!(models_for_language("auto").iter().any(|m| m.id == MISKAL_EN_LM_ID));
        assert!(!no.iter().any(|m| m.id == MISKAL_EN_LM_ID));

        // Cohere Transcribe 2.0 supports Japanese and Chinese, not Norwegian.
        assert!(ja.iter().any(|m| m.id == COHERE_TRANSCRIBE_2_ID));
        assert!(!no.iter().any(|m| m.id == COHERE_TRANSCRIBE_2_ID));

        // Voxtral Mini 4B Realtime supports its 13 languages (including Hindi, Japanese, Arabic,
        // English, French, etc.) and Auto-detect, not Norwegian or Swedish.
        assert!(en.iter().any(|m| m.id == VOXTRAL_MINI_4B_REALTIME_Q4_ID));
        assert!(ja.iter().any(|m| m.id == VOXTRAL_MINI_4B_REALTIME_Q4_ID));
        assert!(ar.iter().any(|m| m.id == VOXTRAL_MINI_4B_REALTIME_Q4_ID));
        assert!(models_for_language("hi").iter().any(|m| m.id == VOXTRAL_MINI_4B_REALTIME_Q4_ID));
        assert!(!no.iter().any(|m| m.id == VOXTRAL_MINI_4B_REALTIME_Q4_ID));
        assert!(!sv.iter().any(|m| m.id == VOXTRAL_MINI_4B_REALTIME_Q4_ID));
        let voxtral = find_model(VOXTRAL_MINI_4B_REALTIME_Q4_ID).unwrap();
        assert_eq!(voxtral.family_id(), "voxtral-mini-4b-realtime");
        assert_eq!(voxtral.family_name(), "Voxtral Mini 4B Realtime");
        assert!(!voxtral.supports_language_hint);

        // NB-Whisper is offered for Norwegian/English/Auto (not Swedish/Japanese);
        // KB-Whisper is offered for Swedish/Auto (not Norwegian/English/Japanese).
        assert!(no.iter().any(|m| m.id == NB_WHISPER_LARGE_Q5_ID));
        assert!(!no.iter().any(|m| m.id == KB_WHISPER_LARGE_Q5_ID));
        assert!(sv.iter().any(|m| m.id == KB_WHISPER_LARGE_Q5_ID));
        assert!(!sv.iter().any(|m| m.id == NB_WHISPER_LARGE_Q5_ID));

        // Hardware runner filtering narrows cleanly.
        let gpu_no = models_for_language_and_runner("no", SpeechRunner::Gpu);
        assert!(gpu_no.iter().all(|m| m.backend.runner() == SpeechRunner::Gpu));
        assert_eq!(gpu_no[0].id, NB_WHISPER_LARGE_Q5_ID);
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        {
            let ane_no = models_for_language_and_runner("no", SpeechRunner::NeuralEngine);
            assert!(ane_no.iter().all(|m| m.backend.runner() == SpeechRunner::NeuralEngine));
            assert_eq!(ane_no[0].id, NB_WHISPER_LARGE_Q5_COREML_ID);
            assert!(ane_no.iter().any(|m| m.id == NB_WHISPER_MEDIUM_Q5_COREML_ID));
            assert!(ane_no.iter().any(|m| m.id == NB_WHISPER_SMALL_Q5_COREML_ID));
            let ane_sv = models_for_language_and_runner("sv", SpeechRunner::NeuralEngine);
            assert!(ane_sv.iter().all(|m| m.backend.runner() == SpeechRunner::NeuralEngine));
            assert!(ane_sv.iter().any(|m| m.id == KB_WHISPER_LARGE_Q5_COREML_ID));
            assert!(ane_sv.iter().any(|m| m.id == KB_WHISPER_MEDIUM_Q5_COREML_ID));
            assert!(ane_sv.iter().any(|m| m.id == KB_WHISPER_SMALL_Q5_COREML_ID));
        }
        let cpu_auto = models_for_language_and_runner("auto", SpeechRunner::Cpu);
        assert!(cpu_auto.iter().all(|m| m.backend.runner() == SpeechRunner::Cpu));
        assert!(cpu_auto.iter().any(|m| m.id == PARAKEET_V3_ID));
        assert!(!cpu_auto.iter().any(|m| m.id == WHISPER_TURBO_Q5_ID));
    }

    #[test]
    fn managed_load_path_distinguishes_single_file_and_directory_backends() {
        let root = Path::new("/tmp/speech-models");
        assert_eq!(
            find_model(COHERE_TRANSCRIBE_2_ID).unwrap().managed_load_path(root),
            root.join(COHERE_TRANSCRIBE_2_ID).join("cohere-transcribe-2.0-Q5_K_M.gguf")
        );
        assert_eq!(
            find_model(VOXTRAL_MINI_4B_REALTIME_Q4_ID)
                .unwrap()
                .managed_load_path(root),
            root.join(VOXTRAL_MINI_4B_REALTIME_Q4_ID)
                .join("Voxtral-Mini-4B-Realtime-2602-Q4_K_M.gguf")
        );
        assert_eq!(
            find_model(MISKAL_EN_LM_ID).unwrap().managed_load_path(root),
            root.join(MISKAL_EN_LM_ID)
        );
        assert_eq!(
            find_model(PARAKEET_V3_ID).unwrap().managed_load_path(root),
            root.join(PARAKEET_V3_ID)
        );
        assert_eq!(
            find_model(WHISPER_TURBO_Q5_ID).unwrap().managed_load_path(root),
            root.join(WHISPER_TURBO_Q5_ID).join("ggml-large-v3-turbo-q5_0.bin")
        );
    }

    #[test]
    fn silero_and_catalog_lookup_work() {
        assert!(find_model(SILERO_VAD_ID).is_some());
        assert!(find_model(PARAKEET_V3_ID).is_some());
        assert!(find_model(WHISPER_TURBO_Q5_ID).is_some());
        assert_eq!(language_label("no"), "Norwegian");
        assert_eq!(language_label("auto"), "Auto-detect");
    }

    #[test]
    fn auto_detects_handy_models_in_place_without_copying() {
        let base = std::env::temp_dir().join(format!("superviser-handy-detect-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let managed = base.join("managed");
        let handy = base.join("handy/models");
        std::fs::create_dir_all(&managed).unwrap();
        std::fs::create_dir_all(handy.join("parakeet-tdt-0.6b-v3-int8")).unwrap();

        // Populate a Handy-style Parakeet directory, Whisper file, and Silero VAD file.
        for f in [
            "encoder-model.int8.onnx",
            "decoder_joint-model.int8.onnx",
            "nemo128.onnx",
            "vocab.txt",
        ] {
            std::fs::write(handy.join("parakeet-tdt-0.6b-v3-int8").join(f), b"ok").unwrap();
        }
        std::fs::write(handy.join("ggml-large-v3-turbo.bin"), b"weights").unwrap();
        std::fs::write(handy.join("silero_vad_v4.onnx"), b"vad").unwrap();

        let ext = vec![("Handy", handy.clone())];
        let parakeet = find_model(PARAKEET_V3_ID)
            .unwrap()
            .resolve_location_with_external_dirs(&managed, &ext)
            .expect("should find Parakeet in Handy");
        assert_eq!(
            parakeet.source,
            SpeechModelSource::External {
                app: "Handy".into()
            }
        );
        assert_eq!(parakeet.load_path, handy.join("parakeet-tdt-0.6b-v3-int8"));

        let whisper = find_model("whisper-large-v3-turbo")
            .unwrap()
            .resolve_location_with_external_dirs(&managed, &ext)
            .expect("should find Whisper Turbo in Handy");
        assert_eq!(whisper.load_path, handy.join("ggml-large-v3-turbo.bin"));

        let silero = SILERO_VAD_SPEC
            .resolve_location_with_external_dirs(&managed, &ext)
            .expect("should find Silero VAD in Handy");
        assert_eq!(silero.load_path, handy.join("silero_vad_v4.onnx"));

        // Dynamic scanner also finds arbitrary Handy models (e.g. Parakeet v2, SenseVoice, Whisper medium q4_1)
        std::fs::create_dir_all(handy.join("parakeet-tdt-0.6b-v2-int8")).unwrap();
        for f in [
            "encoder-model.int8.onnx",
            "decoder_joint-model.int8.onnx",
            "nemo128.onnx",
            "vocab.txt",
        ] {
            std::fs::write(handy.join("parakeet-tdt-0.6b-v2-int8").join(f), b"ok").unwrap();
        }
        std::fs::create_dir_all(handy.join("sense-voice-int8")).unwrap();
        std::fs::write(handy.join("sense-voice-int8/model.int8.onnx"), b"sv").unwrap();
        std::fs::write(handy.join("sense-voice-int8/tokens.txt"), b"tok").unwrap();
        std::fs::write(handy.join("ggml-large-v3-q5_0.bin"), b"weights").unwrap();

        let discovered = discover_external_speech_models_in(&ext);
        assert!(discovered.iter().any(|m| m.id == PARAKEET_V3_ID));
        assert!(discovered.iter().any(|m| m.backend == SpeechBackend::Parakeet && m.name.contains("v2")));
        assert!(discovered.iter().any(|m| m.backend == SpeechBackend::SenseVoice));
        assert!(discovered.iter().any(|m| m.backend == SpeechBackend::Whisper && m.load_path.ends_with("ggml-large-v3-q5_0.bin")));

        // Newer Handy GGUF models + Cohere Transcribe 2.0 + Miskal in HF Hub cache
        let hf_hub = base.join("hf_hub");
        let snap = hf_hub
            .join("models--handy-computer--parakeet-unified-en-0.6b-gguf")
            .join("snapshots/rev1");
        std::fs::create_dir_all(&snap).unwrap();
        std::fs::write(snap.join("parakeet-unified-en-0.6b-Q8_0.gguf"), b"GGUF").unwrap();

        let cohere_snap = hf_hub
            .join("models--handy-computer--cohere-transcribe-2.0-gguf")
            .join("snapshots/rev1");
        std::fs::create_dir_all(&cohere_snap).unwrap();
        std::fs::write(cohere_snap.join("cohere-transcribe-2.0-Q5_K_M.gguf"), b"GGUF").unwrap();

        let voxtral_snap = hf_hub
            .join("models--handy-computer--Voxtral-Mini-4B-Realtime-2602-gguf")
            .join("snapshots/rev1");
        std::fs::create_dir_all(&voxtral_snap).unwrap();
        std::fs::write(
            voxtral_snap.join("Voxtral-Mini-4B-Realtime-2602-Q4_K_M.gguf"),
            b"GGUF",
        )
        .unwrap();

        let miskal_snap = hf_hub
            .join("models--freyavoice--miskal-en")
            .join("snapshots/rev1");
        std::fs::create_dir_all(&miskal_snap).unwrap();
        std::fs::write(miskal_snap.join("miskal-en.lct2"), b"LCT2").unwrap();
        std::fs::write(miskal_snap.join("spm-en-1024-v1.model"), b"SPM").unwrap();
        std::fs::write(miskal_snap.join("miskal-en-lm.tlm"), b"TLM2").unwrap();

        let mut seen = std::collections::HashSet::new();
        let mut hf_found = Vec::new();
        discover_hf_hub_speech_models_in(&hf_hub, &mut seen, &mut hf_found);
        assert_eq!(hf_found.len(), 4);
        assert!(hf_found.iter().any(|m| m.backend == SpeechBackend::TranscribeCpp && m.app == "Handy" && m.name.contains("Parakeet")));
        let cohere = hf_found
            .iter()
            .find(|m| m.curated_id.as_deref() == Some(COHERE_TRANSCRIBE_2_ID))
            .expect("should match curated Cohere Transcribe 2.0");
        assert!(cohere.supports_language("ar"));
        assert!(!cohere.supports_language("no"));
        let voxtral = hf_found
            .iter()
            .find(|m| m.curated_id.as_deref() == Some(VOXTRAL_MINI_4B_REALTIME_Q4_ID))
            .expect("should match curated Voxtral Mini 4B Realtime Q4_K_M");
        assert_eq!(voxtral.backend, SpeechBackend::TranscribeCpp);
        assert!(!voxtral.supports_language_hint);
        assert!(voxtral.supports_language("hi"));
        assert!(!voxtral.supports_language("no"));
        let miskal = hf_found
            .iter()
            .find(|m| m.curated_id.as_deref() == Some(MISKAL_EN_LM_ID))
            .expect("should match curated Miskal English");
        assert_eq!(miskal.backend, SpeechBackend::Miskal);
        assert!(miskal.supports_language("en"));
        assert!(!miskal.supports_language("ar"));

        // `resolve_location_with_dirs` resolves curated models directly from HF Hub cache too.
        let resolved_cohere = find_model(COHERE_TRANSCRIBE_2_ID)
            .unwrap()
            .resolve_location_with_dirs(&managed, &[], std::slice::from_ref(&hf_hub))
            .expect("should resolve curated Cohere Transcribe 2.0 from HF Hub cache");
        assert_eq!(
            resolved_cohere.load_path,
            cohere_snap.join("cohere-transcribe-2.0-Q5_K_M.gguf")
        );
        assert_eq!(
            resolved_cohere.source,
            SpeechModelSource::External {
                app: "Handy".into()
            }
        );

        let resolved_miskal = find_model(MISKAL_EN_LM_ID)
            .unwrap()
            .resolve_location_with_dirs(&managed, &[], std::slice::from_ref(&hf_hub))
            .expect("should resolve curated Miskal English from HF Hub cache");
        assert_eq!(resolved_miskal.load_path, miskal_snap);
        assert_eq!(
            resolved_miskal.source,
            SpeechModelSource::External {
                app: "HF Cache".into()
            }
        );

        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn extracts_mlmodelc_zip_strips_wrapper_dir_and_rejects_path_traversal() {
        use std::io::Write;

        let base = std::env::temp_dir().join(format!(
            "superviser-mlmodelc-zip-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();

        // 1. Valid whisper.cpp-style archive with top-level `ggml-base-encoder.mlmodelc/` folder.
        let good_zip = base.join("ggml-base-encoder.mlmodelc.zip");
        {
            let f = std::fs::File::create(&good_zip).unwrap();
            let mut zw = zip::ZipWriter::new(f);
            let opts = zip::write::SimpleFileOptions::default();
            zw.start_file("ggml-base-encoder.mlmodelc/coremldata.bin", opts)
                .unwrap();
            zw.write_all(b"coreml-meta").unwrap();
            zw.start_file("ggml-base-encoder.mlmodelc/weights/weight.bin", opts)
                .unwrap();
            zw.write_all(b"0123456789").unwrap();
            zw.finish().unwrap();
        }
        let model_dir = base.join(WHISPER_BASE_COREML_ID);
        std::fs::create_dir_all(&model_dir).unwrap();
        std::fs::write(model_dir.join("ggml-base.bin"), b"lmgg-weights").unwrap();
        let dest = model_dir.join("ggml-base-encoder.mlmodelc");
        extract_mlmodelc_zip(&good_zip, &dest).expect("valid .mlmodelc.zip should extract");
        assert!(dest.join("coremldata.bin").is_file());
        assert!(dest.join("weights/weight.bin").is_file());

        let spec = find_model(WHISPER_BASE_COREML_ID).unwrap();
        assert!(spec.is_managed_installed(&base));
        assert_eq!(
            spec.managed_bytes(&base),
            (b"lmgg-weights".len() + b"coreml-meta".len() + b"0123456789".len()) as u64
        );

        // 2. Zip-slip traversal archive must be rejected.
        let bad_zip = base.join("evil.zip");
        {
            let f = std::fs::File::create(&bad_zip).unwrap();
            let mut zw = zip::ZipWriter::new(f);
            let opts = zip::write::SimpleFileOptions::default();
            zw.start_file("../escape.txt", opts).unwrap();
            zw.write_all(b"pwn").unwrap();
            zw.finish().unwrap();
        }
        let bad_dest = base.join("bad-encoder.mlmodelc");
        assert!(extract_mlmodelc_zip(&bad_zip, &bad_dest).is_err());
        assert!(!bad_dest.exists());

        // 3. Replacing a leftover regular file at `dest_dir` succeeds.
        let replace_parent = base.join("replace-case");
        std::fs::create_dir_all(&replace_parent).unwrap();
        let file_dest = replace_parent.join("ggml-base-encoder.mlmodelc");
        std::fs::write(&file_dest, b"stale-file").unwrap();
        extract_mlmodelc_zip(&good_zip, &file_dest)
            .expect("should replace regular file at dest_dir");
        assert!(file_dest.is_dir());

        // 4. Cancellation aborts extraction without activating `dest_dir`.
        let cancel_parent = base.join("cancel-case");
        std::fs::create_dir_all(&cancel_parent).unwrap();
        let cancelled_dest = cancel_parent.join("ggml-base-encoder.mlmodelc");
        let cancel = AtomicBool::new(true);
        assert!(extract_mlmodelc_zip_cancellable(&good_zip, &cancelled_dest, &cancel).is_err());
        assert!(!cancelled_dest.exists());

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn filters_out_non_asr_handy_ggufs() {
        assert!(is_asr_gguf_filename(
            "models--handy-computer--voxtral-mini-4b-realtime-2602-gguf",
            "voxtral-mini-4b-realtime-2602-q4_k_m.gguf"
        ));
        assert!(!is_asr_gguf_filename(
            "models--handy-computer--sortformer",
            "diar_streaming_sortformer_4spk-v2.1-f32.gguf"
        ));
        assert!(!is_asr_gguf_filename(
            "models--handy-computer--lang-id",
            "lang-id-voxlingua107-ecapa-q8_0.gguf"
        ));
        assert!(!is_asr_gguf_filename(
            "models--handy-computer--nemotron",
            "nemotron3-diar-q8_0.gguf"
        ));
        assert!(!is_asr_gguf_filename(
            "models--handy-computer--vad",
            "silero-vad-v4.gguf"
        ));
    }
}
