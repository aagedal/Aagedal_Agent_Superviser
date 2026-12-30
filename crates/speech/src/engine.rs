//! Unified speech transcription engine supporting Whisper (`whisper.cpp`), Parakeet TDT v3
//! (ONNX), and Silero VAD silence filtering (with energy-VAD fallback).

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{Context, bail};
use lct_engine::lmdec::LmOpts;
use lct_engine::model::{Kernel as LctKernel, Model as LctModel};
use lct_engine::spm::Spm as LctSpm;
use lct_engine::tlm::Tlm as LctTlm;
use lct_engine::{Decoder as LctDecoder, Opts as LctOpts};
use serde::{Deserialize, Serialize};
use transcribe_cpp::{
    Feature as TranscribeCppFeature, Model as TranscribeCppModel, RunExtension,
    RunOptions as TranscribeCppRunOptions, WhisperRunOptions,
};
use transcribe_rs::onnx::Quantization;
use transcribe_rs::onnx::canary::CanaryModel;
use transcribe_rs::onnx::cohere::CohereModel;
use transcribe_rs::onnx::moonshine::{MoonshineModel, MoonshineVariant};
use transcribe_rs::onnx::parakeet::ParakeetModel;
use transcribe_rs::onnx::sense_voice::SenseVoiceModel;
use transcribe_rs::transcriber::{Transcriber, VadChunked, VadChunkedConfig};
use transcribe_rs::vad::{EnergyVad, SileroVad, SmoothedVad, Vad};
use transcribe_rs::{
    ModelCapabilities, SpeechModel, TranscribeError, TranscribeOptions, TranscriptionResult,
    TranscriptionSegment,
};

use crate::catalog::{
    DiscoveredSpeechModel, SpeechBackend, ensure_bundled_silero_vad, find_model,
};
use crate::decode::decode_audio_file_to_16k_mono;

/// Speaker / source channel label for meeting transcripts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpeakerChannel {
    /// Local user's microphone.
    You,
    /// System audio (other participants in Zoom/Meet/Teams/etc.).
    Other,
    /// Single-track recorded audio file.
    File,
}

impl SpeakerChannel {
    pub fn label(self) -> &'static str {
        match self {
            Self::You => "You",
            Self::Other => "Other",
            Self::File => "Speaker",
        }
    }
}

/// One timestamped transcript segment.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TranscriptSegment {
    /// Segment start offset in seconds.
    pub start_secs: f32,
    /// Segment end offset in seconds.
    pub end_secs: f32,
    /// Source speaker channel (`You`, `Other`, or `File`).
    pub speaker: SpeakerChannel,
    /// Optional diarized or custom speaker label (e.g. `"Speaker 1"`, `"Other 2"`).
    /// When `None`, falls back to [`SpeakerChannel::label`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speaker_label: Option<String>,
    /// Transcribed text.
    pub text: String,
}

impl TranscriptSegment {
    /// Formats `start_secs` as `[MM:SS]` or `[H:MM:SS]`.
    pub fn timestamp_label(&self) -> String {
        format_timestamp(self.start_secs)
    }

    /// Returns the display speaker name (diarized label when available, else channel label).
    pub fn display_speaker(&self) -> &str {
        self.speaker_label
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| self.speaker.label())
    }
}

/// Complete transcription output for an audio file.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileTranscription {
    pub model_id: String,
    pub model_name: String,
    pub language: String,
    pub duration_secs: f32,
    pub vad_used: String,
    /// Optional diarization summary (number of distinct speakers detected, if diarization ran).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speaker_count: Option<usize>,
    pub text: String,
    pub segments: Vec<TranscriptSegment>,
}

/// Options controlling VAD and language behavior for transcription.
#[derive(Debug, Clone)]
pub struct TranscriptionConfig {
    /// ISO-639-1 language code (e.g. `"en"`, `"no"`, `"de"`) or `"auto"`.
    pub language: String,
    /// Whether to run Silero VAD silence filtering & chunking before transcription.
    pub use_vad: bool,
    /// Silero VAD speech probability threshold (default `0.3`).
    pub vad_threshold: f32,
    /// Maximum chunk duration in seconds when force-splitting long monologues.
    pub max_chunk_secs: f32,
    /// Optional user-supplied context (meeting title, notes, attendee names, acronyms, domain terms)
    /// forwarded to models that support prompting or custom vocabulary biasing.
    pub context_hint: Option<String>,
}

impl Default for TranscriptionConfig {
    fn default() -> Self {
        Self {
            language: "auto".to_string(),
            use_vad: true,
            vad_threshold: 0.3,
            max_chunk_secs: 25.0,
            context_hint: None,
        }
    }
}

impl TranscriptionConfig {
    /// Converts to `transcribe-rs`'s `TranscribeOptions`.
    pub fn to_transcribe_options(&self, supports_language_hint: bool) -> TranscribeOptions {
        let lang = self.language.trim().to_ascii_lowercase();
        let language = if !supports_language_hint || lang.is_empty() || lang == "auto" {
            None
        } else {
            Some(lang)
        };
        TranscribeOptions {
            language,
            translate: false,
            ..Default::default()
        }
    }
}

/// Descriptor of a concrete on-disk speech model ready to be loaded (either curated or external).
#[derive(Debug, Clone)]
pub struct SpeechModelLoadTarget {
    pub id: String,
    pub name: String,
    pub backend: SpeechBackend,
    pub load_path: PathBuf,
    pub is_fp32: bool,
    pub is_int4: bool,
    pub supports_language_hint: bool,
}

impl SpeechModelLoadTarget {
    pub fn from_discovered(d: &DiscoveredSpeechModel) -> Self {
        Self {
            id: d.id.clone(),
            name: d.name.clone(),
            backend: d.backend,
            load_path: d.load_path.clone(),
            is_fp32: d.is_fp32,
            is_int4: d.is_int4,
            supports_language_hint: d.supports_language_hint,
        }
    }
}

/// Silero/energy VAD hangover (30 ms frames) used by Voice Live before a speech chunk is closed.
const VOICE_ASSISTANT_VAD_HANGOVER_FRAMES: usize = 20;

/// Loaded local speech model (`WhisperEngine`, `ParakeetModel`, `SenseVoiceModel`, `CanaryModel`,
/// `MoonshineModel`, or `CohereModel`) kept in memory for reuse.
pub struct LoadedSpeechModel {
    pub id: String,
    pub name: String,
    pub backend: SpeechBackend,
    pub supports_language_hint: bool,
    context_hint: Option<Arc<Mutex<Option<String>>>>,
    model: Box<dyn SpeechModel + Send>,
}

/// Adapter bridging `transcribe-cpp` (`handy-computer/transcribe.cpp` — supports Whisper `.bin`
/// and all Handy GGUF speech models: Parakeet, Canary, Nemotron, Qwen3-ASR, etc.) into
/// `transcribe-rs`'s `SpeechModel` trait so it shares our Silero VAD chunking & live pipeline.
struct TranscribeCppAdapter {
    _model: TranscribeCppModel,
    session: transcribe_cpp::Session,
    supports_context_prompt: bool,
    supports_initial_prompt: bool,
    supports_vocabulary: bool,
    supported_languages: Vec<String>,
    context_hint: Arc<Mutex<Option<String>>>,
}

impl TranscribeCppAdapter {
    fn load(
        path: &Path,
        name: &str,
        context_hint: Arc<Mutex<Option<String>>>,
    ) -> anyhow::Result<Self> {
        let model = TranscribeCppModel::load(path)
            .map_err(|e| anyhow::anyhow!("failed to load {name}: {e}"))?;
        let supports_context_prompt = model.supports(TranscribeCppFeature::ContextPrompt);
        let supports_initial_prompt = model.supports(TranscribeCppFeature::InitialPrompt);
        let supports_vocabulary = model.supports(TranscribeCppFeature::Vocabulary);
        let supported_languages = model
            .capabilities()
            .map(|c| c.languages)
            .unwrap_or_default();
        let session = model
            .session()
            .map_err(|e| anyhow::anyhow!("failed to open session for {name}: {e}"))?;
        Ok(Self {
            _model: model,
            session,
            supports_context_prompt,
            supports_initial_prompt,
            supports_vocabulary,
            supported_languages,
            context_hint,
        })
    }
}

fn resolve_transcribe_cpp_language(
    requested: Option<&str>,
    supported_languages: &[String],
) -> Option<String> {
    let lang = requested?.trim();
    if lang.is_empty() || lang.eq_ignore_ascii_case("auto") {
        return None;
    }
    if supported_languages.is_empty()
        || supported_languages
            .iter()
            .any(|s| s.eq_ignore_ascii_case(lang))
    {
        Some(lang.to_string())
    } else {
        tracing::warn!(
            "requested language '{lang}' is not supported by transcribe.cpp model (supported: {:?}); falling back to auto-detect",
            supported_languages
        );
        None
    }
}

fn recover_transcribe_cpp_run(
    result: Result<transcribe_cpp::Transcript, transcribe_cpp::Error>,
) -> Result<transcribe_cpp::Transcript, TranscribeError> {
    match result {
        Ok(t) => Ok(t),
        Err(transcribe_cpp::Error::OutputTruncated {
            partial: Some(t),
            message,
        }) => {
            tracing::warn!("transcribe.cpp output truncated ({message}); using partial transcript");
            Ok(*t)
        }
        Err(transcribe_cpp::Error::OutputRepetition {
            partial: Some(t),
            message,
        }) => {
            tracing::warn!(
                "transcribe.cpp output repetition ({message}); using partial transcript"
            );
            Ok(*t)
        }
        Err(e) => Err(TranscribeError::Inference(e.to_string())),
    }
}

impl SpeechModel for TranscribeCppAdapter {
    fn capabilities(&self) -> ModelCapabilities {
        ModelCapabilities {
            name: "transcribe.cpp",
            engine_id: "transcribe_cpp",
            sample_rate: 16_000,
            languages: &[],
            supports_timestamps: true,
            supports_translation: false,
            supports_streaming: false,
        }
    }

    fn transcribe_raw(
        &mut self,
        samples: &[f32],
        options: &TranscribeOptions,
    ) -> Result<TranscriptionResult, TranscribeError> {
        let mut opts = TranscribeCppRunOptions {
            language: resolve_transcribe_cpp_language(
                options.language.as_deref(),
                &self.supported_languages,
            ),
            ..Default::default()
        };
        let hint = self
            .context_hint
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(raw_hint) = hint
            && let Some(compact) = compact_context_prompt(&raw_hint)
        {
            if self.supports_context_prompt {
                opts.prompt = Some(compact);
            } else if self.supports_initial_prompt {
                opts.family = Some(RunExtension::Whisper(WhisperRunOptions {
                    initial_prompt: Some(compact),
                    ..Default::default()
                }));
            }
            if self.supports_vocabulary {
                let terms = extract_vocabulary_terms(&raw_hint);
                if !terms.is_empty() {
                    opts.vocabulary = terms;
                }
            }
        }
        let has_prompting =
            opts.prompt.is_some() || opts.family.is_some() || !opts.vocabulary.is_empty();
        let raw_res = match self.session.run(samples, &opts) {
            Err(transcribe_cpp::Error::InvalidArgument(msg)) if has_prompting => {
                tracing::warn!(
                    "transcribe.cpp rejected prompt/vocabulary ({msg}); retrying chunk without context hint"
                );
                opts.prompt = None;
                opts.family = None;
                opts.vocabulary.clear();
                self.session.run(samples, &opts)
            }
            other => other,
        };
        let res = recover_transcribe_cpp_run(raw_res)?;
        Ok(build_transcribe_cpp_result(res, samples.len()))
    }
}

fn build_transcribe_cpp_result(
    res: transcribe_cpp::Transcript,
    sample_count: usize,
) -> TranscriptionResult {
    let segments = if !res.segments.is_empty() {
        Some(
            res.segments
                .into_iter()
                .map(|s| TranscriptionSegment {
                    start: (s.t0_ms.max(0) as f32) / 1000.0,
                    end: (s.t1_ms.max(s.t0_ms.max(0)) as f32) / 1000.0,
                    text: s.text,
                })
                .collect(),
        )
    } else if !res.text.trim().is_empty() {
        // Models without native token/segment timestamps (such as Voxtral Mini 4B Realtime)
        // emit plain text per chunk; synthesize a chunk-span segment so `VadChunked` preserves
        // VAD chunk timestamps for seeking, live transcripts, and speaker diarization.
        Some(vec![TranscriptionSegment {
            start: 0.0,
            end: sample_count as f32 / 16_000.0,
            text: res.text.clone(),
        }])
    } else {
        None
    };
    TranscriptionResult {
        text: res.text,
        segments,
    }
}

/// Adapter bridging Freya Voice's pure-Rust `lct-engine` (Miskal tiny looped-Conformer +
/// optional ternary Transformer LM) into `transcribe-rs`'s `SpeechModel` trait.
struct MiskalAdapter {
    model: LctModel,
    spm: LctSpm,
    opts: LctOpts,
}

impl MiskalAdapter {
    fn load(dir: &Path, name: &str) -> anyhow::Result<Self> {
        let find_file = |preferred: &str, exts: &[&str]| -> Option<PathBuf> {
            let direct = dir.join(preferred);
            if direct.is_file() {
                return Some(direct);
            }
            std::fs::read_dir(dir)
                .ok()?
                .flatten()
                .map(|e| e.path())
                .find(|p| {
                    p.is_file()
                        && p.extension()
                            .and_then(|e| e.to_str())
                            .is_some_and(|e| exts.iter().any(|want| e.eq_ignore_ascii_case(want)))
                })
        };

        let model_path = find_file("miskal-en.lct2", &["lct2", "lct3"]).ok_or_else(|| {
            anyhow::anyhow!("failed to load {name}: missing .lct2/.lct3 weights in {}", dir.display())
        })?;
        let spm_path = find_file("spm-en-1024-v1.model", &["model"]).ok_or_else(|| {
            anyhow::anyhow!("failed to load {name}: missing SentencePiece .model in {}", dir.display())
        })?;
        let lm_path = find_file("miskal-en-lm.tlm", &["tlm"]);

        let model_str = model_path
            .to_str()
            .ok_or_else(|| anyhow::anyhow!("non-UTF-8 Miskal model path: {}", model_path.display()))?;
        let spm_str = spm_path
            .to_str()
            .ok_or_else(|| anyhow::anyhow!("non-UTF-8 Miskal tokenizer path: {}", spm_path.display()))?;

        // Miskal's 3-pass LM preset parallelizes across up to 3 threads (more doesn't help).
        let threads = std::thread::available_parallelism()
            .map(|n| n.get().clamp(1, 3))
            .unwrap_or(1);
        lct_engine::kernels::set_threads(threads);

        let mut model = LctModel::load_with(model_str, LctKernel::Int8, false)
            .map_err(|e| anyhow::anyhow!("failed to load {name}: {e}"))?;
        model.fb_skip = 1e-4;

        let mut opts = LctOpts {
            loops: model.cfg.loops_eval,
            decoder: if model.rnnt.is_some() {
                LctDecoder::RnntGreedy
            } else {
                LctDecoder::Ctc
            },
            blank_bias: 0.0,
            max_sym: 3,
            lm: None,
        };

        if let Some(ref lp) = lm_path
            && let Some(lm_str) = lp.to_str()
        {
            let lm = LctTlm::read(lm_str, LctKernel::Int8)
                .map_err(|e| anyhow::anyhow!("failed to load {name} LM: {e}"))?;
            if lm.cfg.vocab != model.cfg.vocab_size {
                bail!(
                    "failed to load {name}: LM vocabulary ({}) does not match model vocabulary ({})",
                    lm.cfg.vocab,
                    model.cfg.vocab_size
                );
            }
            model.xlm = Some(lm);
            if model.rnnt.is_some() {
                let lo = LmOpts::en();
                opts.loops = lo.loops;
                opts.lm = Some(lo);
            }
        }

        let spm = LctSpm::load(spm_str)
            .map_err(|e| anyhow::anyhow!("failed to load {name} tokenizer: {e}"))?;

        Ok(Self { model, spm, opts })
    }
}

fn build_miskal_result(text: String, sample_count: usize) -> TranscriptionResult {
    let segments = if !text.trim().is_empty() {
        Some(vec![TranscriptionSegment {
            start: 0.0,
            end: sample_count as f32 / 16_000.0,
            text: text.clone(),
        }])
    } else {
        None
    };
    TranscriptionResult { text, segments }
}

impl SpeechModel for MiskalAdapter {
    fn capabilities(&self) -> ModelCapabilities {
        ModelCapabilities {
            name: "miskal",
            engine_id: "miskal",
            sample_rate: 16_000,
            languages: &["en"],
            supports_timestamps: false,
            supports_translation: false,
            supports_streaming: false,
        }
    }

    fn transcribe_raw(
        &mut self,
        samples: &[f32],
        _options: &TranscribeOptions,
    ) -> Result<TranscriptionResult, TranscribeError> {
        // Miskal's stride-8 convolutional stem requires at least 512 samples (32 ms at 16 kHz).
        if samples.len() < 512 {
            return Ok(TranscriptionResult {
                text: String::new(),
                segments: None,
            });
        }
        let ids = lct_engine::decode_ids(&self.model, samples, &self.opts, None);
        let text = self.spm.decode(&ids);
        Ok(build_miskal_result(text, samples.len()))
    }
}

impl LoadedSpeechModel {
    /// Loads a curated Whisper or Parakeet model from `speech_models_dir` (or in place from Handy).
    pub fn load(model_id: &str, speech_models_dir: &Path) -> anyhow::Result<Self> {
        let spec = find_model(model_id)
            .ok_or_else(|| anyhow::anyhow!("Unknown speech model '{model_id}'"))?;
        let resolved = spec.resolve_location(speech_models_dir).ok_or_else(|| {
            anyhow::anyhow!(
                "Speech model '{}' is not downloaded yet. Download it in Settings → Speech.",
                spec.name
            )
        })?;
        Self::load_target(&SpeechModelLoadTarget {
            id: spec.id.to_string(),
            name: spec.name.to_string(),
            backend: spec.backend,
            load_path: resolved.load_path,
            is_fp32: false,
            is_int4: false,
            supports_language_hint: spec.supports_language_hint,
        })
    }

    /// Loads any curated or dynamically discovered external speech model from its on-disk target.
    pub fn load_target(target: &SpeechModelLoadTarget) -> anyhow::Result<Self> {
        let quant = if target.is_fp32 {
            Quantization::FP32
        } else if target.is_int4 {
            Quantization::Int4
        } else {
            Quantization::Int8
        };
        let mut context_hint = None;
        let model: Box<dyn SpeechModel + Send> = match target.backend {
            SpeechBackend::Whisper | SpeechBackend::TranscribeCpp => {
                let shared = Arc::new(Mutex::new(None));
                context_hint = Some(shared.clone());
                Box::new(TranscribeCppAdapter::load(
                    &target.load_path,
                    &target.name,
                    shared,
                )?)
            }
            SpeechBackend::WhisperCoreMl => {
                let shared = Arc::new(Mutex::new(None));
                context_hint = Some(shared.clone());
                Box::new(crate::coreml_whisper::WhisperCoreMlModel::load(
                    &target.load_path,
                    &target.name,
                    shared,
                )?)
            }
            SpeechBackend::Parakeet => {
                let engine = ParakeetModel::load(&target.load_path, &quant)
                    .map_err(|e| anyhow::anyhow!("failed to load {}: {e}", target.name))?;
                Box::new(engine)
            }
            SpeechBackend::ParakeetCoreMl => Box::new(
                crate::coreml_parakeet::ParakeetCoreMlModel::load(&target.load_path, &target.name)?,
            ),
            SpeechBackend::SenseVoice => {
                let engine = SenseVoiceModel::load(&target.load_path, &quant)
                    .map_err(|e| anyhow::anyhow!("failed to load {}: {e}", target.name))?;
                Box::new(engine)
            }
            SpeechBackend::Canary => {
                let engine = CanaryModel::load(&target.load_path, &quant)
                    .map_err(|e| anyhow::anyhow!("failed to load {}: {e}", target.name))?;
                Box::new(engine)
            }
            SpeechBackend::Moonshine => {
                let variant = if target.name.to_ascii_lowercase().contains("tiny") {
                    MoonshineVariant::Tiny
                } else {
                    MoonshineVariant::Base
                };
                let engine = MoonshineModel::load(&target.load_path, variant, &quant)
                    .map_err(|e| anyhow::anyhow!("failed to load {}: {e}", target.name))?;
                Box::new(engine)
            }
            SpeechBackend::Cohere => {
                let engine = CohereModel::load(&target.load_path, &quant)
                    .map_err(|e| anyhow::anyhow!("failed to load {}: {e}", target.name))?;
                Box::new(engine)
            }
            SpeechBackend::Miskal => Box::new(MiskalAdapter::load(&target.load_path, &target.name)?),
            SpeechBackend::SileroVad => {
                bail!("Silero VAD is a voice-activity model, not a transcription model.");
            }
        };

        Ok(Self {
            id: target.id.clone(),
            name: target.name.clone(),
            backend: target.backend,
            supports_language_hint: target.supports_language_hint,
            context_hint,
            model,
        })
    }

    /// Runs one throw-away inference on a short burst of faint noise so lazy initialization
    /// (CoreML / Neural Engine graph compilation, ONNX session setup, allocator warm-up) happens
    /// while the UI still shows a loading state instead of delaying the user's first utterance.
    /// Errors are ignored: warming is best-effort and never blocks listening.
    pub fn warm_up(&mut self, config: &TranscriptionConfig) {
        // ~1.5 s of low-amplitude deterministic noise: long enough to exercise the full encoder
        // path, quiet enough that no real text is produced.
        let mut seed = 0x9E37_79B9u32;
        let samples: Vec<f32> = (0..24_000)
            .map(|_| {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                ((seed >> 16) as f32 / 32_768.0 - 1.0) * 0.004
            })
            .collect();
        let opts = config.to_transcribe_options(self.supports_language_hint);
        let started = std::time::Instant::now();
        let res = self.model.transcribe_raw(&samples, &opts);
        tracing::debug!(
            "speech model '{}' warm-up finished in {} ms (ok={})",
            self.name,
            started.elapsed().as_millis(),
            res.is_ok()
        );
    }

    /// Updates the dynamic transcription context hint (meeting title, attendee names, acronyms,
    /// and notes) forwarded to prompting/vocabulary-capable models (such as Whisper and Handy
    /// GGUF models) on subsequent chunks.
    pub fn set_context_hint(&self, hint: Option<&str>) {
        if let Some(slot) = &self.context_hint {
            let cleaned = hint
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            *slot.lock().unwrap_or_else(|e| e.into_inner()) = cleaned;
        }
    }

    /// Transcribes a decoded 16 kHz mono `f32` buffer using bundled Silero VAD (when enabled)
    /// or smoothed energy VAD chunking, reporting normalized progress (`0.0..=1.0`) and honoring
    /// cooperative cancellation between chunks.
    pub fn transcribe_samples_with_progress(
        &mut self,
        samples_16k: &[f32],
        speech_models_dir: &Path,
        config: &TranscriptionConfig,
        speaker: SpeakerChannel,
        cancel: Option<&AtomicBool>,
        mut on_progress: impl FnMut(f32),
    ) -> anyhow::Result<(String, Vec<TranscriptSegment>, String)> {
        if samples_16k.is_empty() {
            on_progress(1.0);
            return Ok((String::new(), Vec::new(), "none".to_string()));
        }

        self.set_context_hint(config.context_hint.as_deref());
        let opts = config.to_transcribe_options(self.supports_language_hint);

        if config.use_vad {
            let (vad, vad_label) = build_vad(speech_models_dir, config.vad_threshold);
            let chunk_cfg = VadChunkedConfig {
                min_chunk_secs: 0.8,
                max_chunk_secs: config.max_chunk_secs.clamp(8.0, 30.0),
                padding_secs: 0.25,
                smart_split_search_secs: Some(3.0),
                merge_separator: " ".to_string(),
            };
            let mut chunker = VadChunked::new(vad, chunk_cfg, opts);
            let total_len = samples_16k.len();
            // Feed in ~8-second windows so long recordings update progress smoothly and cancel fast.
            let window_samples = 16_000 * 8;
            let mut pos = 0usize;
            while pos < total_len {
                if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                    bail!("Transcription cancelled.");
                }
                let end = (pos + window_samples).min(total_len);
                let _ = chunker
                    .feed(self.model.as_mut(), &samples_16k[pos..end])
                    .map_err(|e| anyhow::anyhow!("transcription failed: {e}"))?;
                pos = end;
                on_progress((pos as f32 / total_len as f32).clamp(0.0, 0.96));
            }
            if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                bail!("Transcription cancelled.");
            }
            let result = chunker
                .finish(self.model.as_mut())
                .map_err(|e| anyhow::anyhow!("transcription failed: {e}"))?;
            on_progress(1.0);
            // Models without timestamps get one segment spanning the whole buffer, not 0.0–0.0 s.
            let mut segments =
                convert_segments_with_fallback(&result, speaker, total_len as f32 / 16_000.0);
            merge_continuation_segments(&mut segments);
            let text = clean_transcript_text(&result.text);
            return Ok((text, segments, vad_label));
        }

        // Even with VAD disabled, chunk long buffers into bounded windows so models with
        // quadratic encoder attention (like Voxtral Mini 4B Realtime) or 30s limits (Whisper)
        // never OOM or become uncancellable on multi-minute recordings.
        let max_window_samples =
            ((config.max_chunk_secs.clamp(8.0, 30.0)) * 16_000.0).round() as usize;
        if samples_16k.len() <= max_window_samples {
            if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                bail!("Transcription cancelled.");
            }
            let result = self
                .model
                .transcribe(samples_16k, &opts)
                .map_err(|e| anyhow::anyhow!("transcription failed: {e}"))?;
            on_progress(1.0);
            // Same fallback as the multi-window path below: span the buffer, not 0.0–0.0 s.
            let mut segments =
                convert_segments_with_fallback(&result, speaker, samples_16k.len() as f32 / 16_000.0);
            merge_continuation_segments(&mut segments);
            let text = clean_transcript_text(&result.text);
            return Ok((text, segments, "disabled".to_string()));
        }

        let total_len = samples_16k.len();
        let mut all_segments = Vec::new();
        let mut full_text = String::new();
        let mut pos = 0usize;
        while pos < total_len {
            if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                bail!("Transcription cancelled.");
            }
            let end = (pos + max_window_samples).min(total_len);
            let offset_secs = pos as f32 / 16_000.0;
            let chunk_dur_secs = (end - pos) as f32 / 16_000.0;
            let result = self
                .model
                .transcribe(&samples_16k[pos..end], &opts)
                .map_err(|e| anyhow::anyhow!("transcription failed: {e}"))?;
            let mut chunk_segs = convert_segments_with_fallback(&result, speaker, chunk_dur_secs);
            for seg in &mut chunk_segs {
                seg.start_secs += offset_secs;
                seg.end_secs += offset_secs;
            }
            all_segments.extend(chunk_segs);
            let chunk_text = clean_transcript_text(&result.text);
            if !chunk_text.is_empty() {
                if !full_text.is_empty() {
                    full_text.push(' ');
                }
                full_text.push_str(&chunk_text);
            }
            pos = end;
            on_progress((pos as f32 / total_len as f32).clamp(0.0, 1.0));
        }
        on_progress(1.0);
        merge_continuation_segments(&mut all_segments);
        Ok((full_text, all_segments, "disabled".to_string()))
    }

    /// Transcribes a decoded 16 kHz mono `f32` buffer using bundled Silero VAD (when enabled)
    /// or smoothed energy VAD chunking.
    pub fn transcribe_samples(
        &mut self,
        samples_16k: &[f32],
        speech_models_dir: &Path,
        config: &TranscriptionConfig,
        speaker: SpeakerChannel,
    ) -> anyhow::Result<(String, Vec<TranscriptSegment>, String)> {
        self.transcribe_samples_with_progress(
            samples_16k,
            speech_models_dir,
            config,
            speaker,
            None,
            |_| {},
        )
    }

    /// Decodes an audio file in pure Rust and transcribes it end-to-end with progress & cancel.
    pub fn transcribe_file_with_progress(
        &mut self,
        audio_path: &Path,
        speech_models_dir: &Path,
        config: &TranscriptionConfig,
        cancel: Option<&AtomicBool>,
        mut on_progress: impl FnMut(f32),
    ) -> anyhow::Result<FileTranscription> {
        on_progress(0.03);
        let decoded = decode_audio_file_to_16k_mono(audio_path)
            .with_context(|| format!("decoding {}", audio_path.display()))?;
        on_progress(0.08);
        let (text, segments, vad_used) = self.transcribe_samples_with_progress(
            &decoded.samples_16k,
            speech_models_dir,
            config,
            SpeakerChannel::File,
            cancel,
            |p| on_progress(0.08 + p * 0.92),
        )?;
        Ok(FileTranscription {
            model_id: self.id.clone(),
            model_name: self.name.clone(),
            language: config.language.clone(),
            duration_secs: decoded.duration_secs,
            vad_used,
            speaker_count: None,
            text,
            segments,
        })
    }

    /// Like [`Self::transcribe_file_with_progress`], optionally running pure-Rust acoustic
    /// speaker diarization on the decoded 16 kHz audio buffer when `diarize` is `Some`.
    pub fn transcribe_file_with_diarization(
        &mut self,
        audio_path: &Path,
        speech_models_dir: &Path,
        config: &TranscriptionConfig,
        diarize: Option<&crate::diarize::DiarizationConfig>,
        cancel: Option<&AtomicBool>,
        mut on_progress: impl FnMut(f32),
    ) -> anyhow::Result<FileTranscription> {
        on_progress(0.03);
        let decoded = decode_audio_file_to_16k_mono(audio_path)
            .with_context(|| format!("decoding {}", audio_path.display()))?;
        on_progress(0.08);
        let (text, mut segments, vad_used) = self.transcribe_samples_with_progress(
            &decoded.samples_16k,
            speech_models_dir,
            config,
            SpeakerChannel::File,
            cancel,
            |p| on_progress(0.08 + p * 0.88),
        )?;
        let speaker_count = if let Some(d_cfg) = diarize
            && segments.len() >= 2
        {
            let summary = crate::diarize::diarize_segments(
                &decoded.samples_16k,
                &mut segments,
                Some(SpeakerChannel::File),
                d_cfg,
            );
            Some(summary.speaker_count)
        } else {
            None
        };
        on_progress(1.0);
        Ok(FileTranscription {
            model_id: self.id.clone(),
            model_name: self.name.clone(),
            language: config.language.clone(),
            duration_secs: decoded.duration_secs,
            vad_used,
            speaker_count,
            text,
            segments,
        })
    }

    /// Decodes an audio file in pure Rust and transcribes it end-to-end.
    pub fn transcribe_file(
        &mut self,
        audio_path: &Path,
        speech_models_dir: &Path,
        config: &TranscriptionConfig,
    ) -> anyhow::Result<FileTranscription> {
        self.transcribe_file_with_progress(audio_path, speech_models_dir, config, None, |_| {})
    }

    /// Creates a streaming VAD-chunked session for one live audio channel (`You` or `Other`).
    pub fn new_live_stream(
        &self,
        speech_models_dir: &Path,
        config: &TranscriptionConfig,
        speaker: SpeakerChannel,
    ) -> LiveChannelStream {
        if let Some(slot) = &self.context_hint {
            *slot.lock().unwrap_or_else(|e| e.into_inner()) = config.context_hint.clone();
        }
        let (vad, vad_label) = if config.use_vad {
            build_vad(speech_models_dir, config.vad_threshold)
        } else {
            (
                Box::new(SmoothedVad::new(Box::new(EnergyVad::new(480, 0.008)), 15, 15, 2))
                    as Box<dyn Vad>,
                "energy-vad".to_string(),
            )
        };
        let chunk_cfg = VadChunkedConfig {
            min_chunk_secs: 1.0,
            // Shorter chunks in live mode so transcript lines appear promptly during meetings.
            max_chunk_secs: config.max_chunk_secs.clamp(6.0, 15.0),
            padding_secs: 0.2,
            smart_split_search_secs: Some(2.0),
            merge_separator: " ".to_string(),
        };
        let opts = config.to_transcribe_options(self.supports_language_hint);
        LiveChannelStream {
            speaker,
            vad_label,
            chunker: VadChunked::new(vad, chunk_cfg, opts),
            emitted_segments: 0,
            emitted_text_chunks: Vec::new(),
            processed_samples: 0,
            last_emitted_end_secs: 0.0,
        }
    }

    /// Creates a low-latency conversational VAD-chunked stream tuned for hands-free Voice Live
    /// commands (snappier end-of-utterance turnaround than long-form meeting recording).
    pub fn new_voice_assistant_stream(
        &self,
        speech_models_dir: &Path,
        config: &TranscriptionConfig,
    ) -> LiveChannelStream {
        if let Some(slot) = &self.context_hint {
            *slot.lock().unwrap_or_else(|e| e.into_inner()) = config.context_hint.clone();
        }
        let (vad, vad_label) = if config.use_vad {
            // ~0.6s hangover (20 frames × 30 ms). Slow speakers are still protected by the
            // backend's adaptive pause window (which waits longer after dangling words), so the
            // VAD itself can end a chunk quickly and keep turnaround snappy.
            build_vad_with_hangover(speech_models_dir, config.vad_threshold, VOICE_ASSISTANT_VAD_HANGOVER_FRAMES)
        } else {
            (
                Box::new(SmoothedVad::new(
                    Box::new(EnergyVad::new(480, 0.008)),
                    15,
                    VOICE_ASSISTANT_VAD_HANGOVER_FRAMES,
                    2,
                ))
                    as Box<dyn Vad>,
                "energy-vad".to_string(),
            )
        };
        let chunk_cfg = VadChunkedConfig {
            min_chunk_secs: 1.0,
            max_chunk_secs: 18.0,
            padding_secs: 0.24,
            smart_split_search_secs: Some(1.6),
            merge_separator: " ".to_string(),
        };
        let opts = config.to_transcribe_options(self.supports_language_hint);
        LiveChannelStream {
            speaker: SpeakerChannel::You,
            vad_label,
            chunker: VadChunked::new(vad, chunk_cfg, opts),
            emitted_segments: 0,
            emitted_text_chunks: Vec::new(),
            processed_samples: 0,
            last_emitted_end_secs: 0.0,
        }
    }

    /// Feeds live 16 kHz mono samples into a [`LiveChannelStream`], returning any completed
    /// speech chunks immediately.
    pub fn feed_live(
        &mut self,
        stream: &mut LiveChannelStream,
        samples_16k: &[f32],
    ) -> anyhow::Result<Vec<TranscriptSegment>> {
        if samples_16k.is_empty() {
            return Ok(Vec::new());
        }
        let chunk_start_secs = stream.processed_samples as f32 / 16_000.0;
        stream.processed_samples = stream.processed_samples.saturating_add(samples_16k.len() as u64);
        let chunk_end_secs = stream.processed_samples as f32 / 16_000.0;
        let completed = stream
            .chunker
            .feed(self.model.as_mut(), samples_16k)
            .map_err(|e| anyhow::anyhow!("live transcription failed: {e}"))?;
        let mut out = Vec::new();
        for res in completed {
            let has_real_segments = res.segments.as_ref().is_some_and(|s| !s.is_empty());
            if has_real_segments {
                let real_non_empty_count = res
                    .segments
                    .as_ref()
                    .map(|segs| {
                        segs.iter()
                            .filter(|s| !clean_transcript_text(&s.text).is_empty())
                            .count()
                    })
                    .unwrap_or(0);
                let segs = convert_segments(&res, stream.speaker);
                if let Some(last) = segs.last() {
                    stream.last_emitted_end_secs = stream.last_emitted_end_secs.max(last.end_secs);
                }
                // Count only segments produced from `res.segments` (not the `res.text` fallback)
                // so `finish_live`'s `.skip(emitted_segments)` never drops a real final segment.
                stream.emitted_segments += real_non_empty_count;
                out.extend(segs);
            } else {
                let raw_trimmed = res.text.trim();
                if !raw_trimmed.is_empty() {
                    // Always track raw trimmed chunks (including filtered artifacts like
                    // `[BLANK_AUDIO]`) so `finish_live` can strip the exact already-processed
                    // prefix from `VadChunked::finish`'s merged text.
                    stream.emitted_text_chunks.push(raw_trimmed.to_string());
                }
                let text = clean_transcript_text(&res.text);
                if !text.is_empty() {
                    let start_secs = live_fallback_start_secs(
                        stream.last_emitted_end_secs,
                        chunk_start_secs,
                        chunk_end_secs,
                    );
                    out.push(TranscriptSegment {
                        start_secs,
                        end_secs: chunk_end_secs,
                        speaker: stream.speaker,
                        speaker_label: None,
                        text,
                    });
                }
                stream.last_emitted_end_secs = chunk_end_secs;
            }
        }
        merge_continuation_segments(&mut out);
        Ok(out)
    }

    /// Flushes any trailing buffered speech at the end of a live recording session, returning only
    /// segments that were not already emitted by [`Self::feed_live`].
    pub fn finish_live(
        &mut self,
        stream: &mut LiveChannelStream,
    ) -> anyhow::Result<Vec<TranscriptSegment>> {
        let final_res = stream
            .chunker
            .finish(self.model.as_mut())
            .map_err(|e| anyhow::anyhow!("finalizing live transcription: {e}"))?;
        let emitted_segments = std::mem::take(&mut stream.emitted_segments);
        let emitted_text_chunks = std::mem::take(&mut stream.emitted_text_chunks);
        let end_secs = stream.processed_samples as f32 / 16_000.0;
        let tail_start_secs = stream.last_emitted_end_secs.min(end_secs).max(0.0);
        let mut tail = extract_unemitted_live_tail_with_span(
            &final_res,
            stream.speaker,
            emitted_segments,
            &emitted_text_chunks,
            tail_start_secs,
            end_secs,
        );
        merge_continuation_segments(&mut tail);
        Ok(tail)
    }
}

/// Stateful per-channel live VAD chunker (`You` from mic, `Other` from system audio).
pub struct LiveChannelStream {
    pub speaker: SpeakerChannel,
    pub vad_label: String,
    chunker: VadChunked,
    emitted_segments: usize,
    emitted_text_chunks: Vec<String>,
    processed_samples: u64,
    last_emitted_end_secs: f32,
}

fn live_fallback_start_secs(
    last_emitted_end_secs: f32,
    chunk_start_secs: f32,
    chunk_end_secs: f32,
) -> f32 {
    chunk_start_secs
        .max(last_emitted_end_secs)
        .min(chunk_end_secs)
}

#[cfg(test)]
fn extract_unemitted_live_tail(
    final_res: &transcribe_rs::TranscriptionResult,
    speaker: SpeakerChannel,
    emitted_segments: usize,
    emitted_text_chunks: &[String],
    fallback_secs: f32,
) -> Vec<TranscriptSegment> {
    extract_unemitted_live_tail_with_span(
        final_res,
        speaker,
        emitted_segments,
        emitted_text_chunks,
        fallback_secs,
        fallback_secs,
    )
}

fn extract_unemitted_live_tail_with_span(
    final_res: &transcribe_rs::TranscriptionResult,
    speaker: SpeakerChannel,
    emitted_segments: usize,
    emitted_text_chunks: &[String],
    start_secs: f32,
    end_secs: f32,
) -> Vec<TranscriptSegment> {
    if let Some(segs) = final_res.segments.as_ref().filter(|s| !s.is_empty()) {
        // `emitted_segments` counts raw non-empty segments (before mid-word glue), so skip in
        // raw terms and only convert what was never emitted.
        let unemitted = segs
            .iter()
            .filter(|s| !clean_transcript_text(&s.text).is_empty())
            .skip(emitted_segments);
        return convert_raw_segments(unemitted, speaker);
    }
    let raw_full = final_res.text.trim();
    if raw_full.is_empty() {
        return Vec::new();
    }
    let raw_prefix = emitted_text_chunks.join(" ");
    let owned_tail: String;
    let raw_tail = if raw_prefix.is_empty() {
        raw_full
    } else if let Some(rest) = raw_full.strip_prefix(&raw_prefix) {
        rest.trim()
    } else {
        // Fallback: compare normalized whitespace word sequences so minor spacing differences
        // at chunk boundaries don't duplicate the already-emitted transcript at finish.
        let prefix_words: Vec<&str> = raw_prefix.split_whitespace().collect();
        let full_words: Vec<&str> = raw_full.split_whitespace().collect();
        if !prefix_words.is_empty() && full_words.starts_with(&prefix_words) {
            owned_tail = full_words[prefix_words.len()..].join(" ");
            owned_tail.as_str()
        } else if prefix_words == full_words {
            ""
        } else {
            let common = prefix_words
                .iter()
                .zip(full_words.iter())
                .take_while(|(a, b)| a == b)
                .count();
            if common >= prefix_words.len().saturating_mul(3) / 4 && common > 0 {
                owned_tail = full_words[common..].join(" ");
                owned_tail.as_str()
            } else {
                raw_full
            }
        }
    };
    let tail = clean_transcript_text(raw_tail);
    if tail.is_empty() {
        Vec::new()
    } else {
        vec![TranscriptSegment {
            start_secs: start_secs.max(0.0).min(end_secs.max(0.0)),
            end_secs: end_secs.max(0.0),
            speaker,
            speaker_label: None,
            text: tail,
        }]
    }
}

/// Builds a smoothed Silero VAD from the bundled `silero_vad_v4.onnx` weights (materializing
/// them into `speech_models_dir` on first use), falling back to smoothed energy VAD only if
/// disk write or ONNX initialization fails.
pub fn build_vad(speech_models_dir: &Path, threshold: f32) -> (Box<dyn Vad>, String) {
    // Handy's recommended Silero smoothing: 15 prefill (450ms), 15 hangover (450ms), 2 onset (60ms).
    build_vad_with_hangover(speech_models_dir, threshold, 15)
}

pub fn build_vad_with_hangover(
    speech_models_dir: &Path,
    threshold: f32,
    hangover_frames: usize,
) -> (Box<dyn Vad>, String) {
    if let Ok(silero_path) = ensure_bundled_silero_vad(speech_models_dir) {
        match SileroVad::new(&silero_path, threshold.clamp(0.05, 0.95)) {
            Ok(silero) => {
                let smoothed = SmoothedVad::new(Box::new(silero), 15, hangover_frames, 2);
                return (Box::new(smoothed), "silero-v4".to_string());
            }
            Err(err) => {
                tracing::warn!(
                    "failed to initialize bundled Silero VAD at {} ({err}); falling back to EnergyVad",
                    silero_path.display()
                );
            }
        }
    }
    let energy = EnergyVad::new(480, 0.012);
    let smoothed = SmoothedVad::new(Box::new(energy), 15, hangover_frames, 2);
    (Box::new(smoothed), "energy-vad".to_string())
}

fn convert_segments(
    result: &transcribe_rs::TranscriptionResult,
    speaker: SpeakerChannel,
) -> Vec<TranscriptSegment> {
    convert_segments_with_fallback(result, speaker, 0.0)
}

fn convert_segments_with_fallback(
    result: &transcribe_rs::TranscriptionResult,
    speaker: SpeakerChannel,
    fallback_duration_secs: f32,
) -> Vec<TranscriptSegment> {
    if let Some(segs) = &result.segments {
        let out = convert_raw_segments(segs.iter(), speaker);
        if !out.is_empty() {
            return out;
        }
    }
    let text = clean_transcript_text(&result.text);
    if text.is_empty() {
        Vec::new()
    } else {
        vec![TranscriptSegment {
            start_secs: 0.0,
            end_secs: fallback_duration_secs.max(0.0),
            speaker,
            speaker_label: None,
            text,
        }]
    }
}

/// Converts a model's raw timestamped segments, skipping empty ones and gluing mid-word
/// continuations back onto the segment they were cut from.
///
/// Whisper-style tokenizers mark a word start with a leading space, so a raw segment that starts
/// without one (`"oster dette?"` after `" Hvor mye k"`) continues the previous word. Whisper
/// (notably NB-Whisper) places its timestamp tokens mid-word often enough that keeping such
/// fragments as their own lines splits words across transcript rows. The glue only applies when
/// the model follows that convention, i.e. some segment in the batch starts with whitespace.
fn convert_raw_segments<'a>(
    segs: impl Iterator<Item = &'a transcribe_rs::TranscriptionSegment> + Clone,
    speaker: SpeakerChannel,
) -> Vec<TranscriptSegment> {
    let marks_word_starts = segs
        .clone()
        .any(|s| s.text.starts_with(char::is_whitespace));
    let mut out: Vec<TranscriptSegment> = Vec::new();
    let mut prev_raw: Option<&str> = None;
    for seg in segs {
        let text = clean_transcript_text(&seg.text);
        if text.is_empty() {
            continue;
        }
        let start_secs = seg.start.max(0.0);
        let end_secs = seg.end.max(start_secs);
        let continues_word = marks_word_starts
            && prev_raw.is_some_and(|p| p.ends_with(char::is_alphanumeric))
            && seg.text.starts_with(char::is_alphanumeric);
        prev_raw = Some(seg.text.as_str());
        if continues_word && let Some(last) = out.last_mut() {
            last.text.push_str(&text);
            last.end_secs = last.end_secs.max(end_secs);
            continue;
        }
        out.push(TranscriptSegment {
            start_secs,
            end_secs,
            speaker,
            speaker_label: None,
            text,
        });
    }
    out
}

/// Longest pause bridged when a segment's sentence clearly continues into the next one.
const CONTINUATION_MAX_GAP_SECS: f32 = 1.2;
/// Longest pause between two finished sentences of one speaker that still reads as one paragraph.
const PARAGRAPH_MAX_GAP_SECS: f32 = 1.0;
/// Upper bound on a merged segment, so a long monologue still gets periodic timestamps.
const MAX_MERGED_SEGMENT_SECS: f32 = 45.0;

/// Whether `text` ends a sentence (`.`, `!`, `?`, `…`, ignoring closing quotes/brackets).
fn ends_sentence(text: &str) -> bool {
    text.trim_end()
        .trim_end_matches(['"', '\'', '»', '”', '’', ')', ']'])
        .ends_with(['.', '!', '?', '…', '。', '！', '？'])
}

fn same_speaker(a: &TranscriptSegment, b: &TranscriptSegment) -> bool {
    a.speaker == b.speaker && a.speaker_label == b.speaker_label
}

fn merge_adjacent_segments(
    segments: &mut Vec<TranscriptSegment>,
    should_merge: impl Fn(&TranscriptSegment, &TranscriptSegment) -> bool,
) -> bool {
    if segments.len() < 2 {
        return false;
    }
    let before = segments.len();
    let mut merged: Vec<TranscriptSegment> = Vec::with_capacity(before);
    for seg in segments.drain(..) {
        if let Some(last) = merged.last_mut()
            && same_speaker(last, &seg)
            && seg.end_secs.max(last.end_secs) - last.start_secs <= MAX_MERGED_SEGMENT_SECS
            && should_merge(last, &seg)
        {
            if !last.text.is_empty() && !seg.text.is_empty() {
                last.text.push(' ');
            }
            last.text.push_str(&seg.text);
            last.end_secs = last.end_secs.max(seg.end_secs);
            continue;
        }
        merged.push(seg);
    }
    *segments = merged;
    segments.len() != before
}

/// Joins segments of one speaker channel whose sentence runs on into the next segment (no
/// sentence-ending punctuation and at most a short pause between them).
///
/// Safe to run before diarization: a sentence that continues without a pause belongs to the same
/// speaker, and longer segments give the diarizer steadier voiceprints than clause fragments.
/// Segments must be in chronological order; returns whether anything was merged.
pub fn merge_continuation_segments(segments: &mut Vec<TranscriptSegment>) -> bool {
    merge_adjacent_segments(segments, |prev, next| {
        !ends_sentence(&prev.text) && next.start_secs - prev.end_secs <= CONTINUATION_MAX_GAP_SECS
    })
}

/// Groups consecutive segments of the same speaker (channel and diarized label) into paragraphs
/// when the pause between them is short, on top of [`merge_continuation_segments`].
///
/// Run after diarization, since a merged segment carries a single speaker label. Segments must be
/// in chronological order; returns whether anything was merged.
pub fn merge_into_paragraphs(segments: &mut Vec<TranscriptSegment>) -> bool {
    merge_adjacent_segments(segments, |prev, next| {
        let gap = next.start_secs - prev.end_secs;
        gap <= PARAGRAPH_MAX_GAP_SECS
            || (!ends_sentence(&prev.text) && gap <= CONTINUATION_MAX_GAP_SECS)
    })
}

/// Strips Whisper/Parakeet bracketed silence artifacts and collapses redundant whitespace.
pub fn clean_transcript_text(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let lower = trimmed.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "[blank_audio]" | "(blank audio)" | "[silence]" | "(silence)" | "[music]" | "(music)"
    ) {
        return String::new();
    }
    trimmed.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Compacts free-form meeting notes / names / terms into a clean single-line conditioning prompt
/// bounded to ~350 characters so Whisper / prompting-capable models stay well inside their prompt
/// token budget.
pub(crate) fn compact_context_prompt(raw: &str) -> Option<String> {
    let cleaned = raw
        .replace('\0', "")
        .lines()
        .map(|l| l.trim().trim_start_matches(['-', '*', '•', '#']).trim())
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join("; ");
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        return None;
    }
    let bounded: String = collapsed.chars().take(350).collect();
    Some(bounded)
}

/// Extracts up to 32 concise custom vocabulary terms (names, acronyms, domain phrases) from
/// meeting notes for models that expose `Feature::Vocabulary`.
fn extract_vocabulary_terms(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let sanitized = raw.replace('\0', "");
    for part in sanitized.split(['\n', ',', ';']) {
        let term = part
            .trim()
            .trim_start_matches(['-', '*', '•', '#'])
            .trim();
        if term.len() < 2 || term.len() > 64 {
            continue;
        }
        let key = term.to_ascii_lowercase();
        if seen.insert(key) {
            out.push(term.to_string());
            if out.len() >= 32 {
                break;
            }
        }
    }
    out
}

/// Formats seconds as `MM:SS` (or `H:MM:SS` for recordings >= 1 hour).
pub fn format_timestamp(secs: f32) -> String {
    let total = secs.max(0.0).floor() as u64;
    let h = total / 3600;
    let m = (total % 3600) / 60;
    let s = total % 60;
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m:02}:{s:02}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_timestamps_and_cleans_blank_artifacts() {
        assert_eq!(format_timestamp(0.0), "00:00");
        assert_eq!(format_timestamp(65.9), "01:05");
        assert_eq!(format_timestamp(3661.0), "1:01:01");
        assert_eq!(clean_transcript_text("  [BLANK_AUDIO] "), "");
        assert_eq!(clean_transcript_text("  hello   world \n "), "hello world");
    }

    #[test]
    fn compacts_context_prompt_and_extracts_vocabulary_terms() {
        let notes = "- Truls Aagedal, Silero VAD\n- GPUI; Parakeet V3\n- truls aagedal\n";
        let prompt = compact_context_prompt(notes).unwrap();
        assert_eq!(prompt, "Truls Aagedal, Silero VAD; GPUI; Parakeet V3; truls aagedal");

        let terms = extract_vocabulary_terms(notes);
        assert_eq!(terms, vec!["Truls Aagedal", "Silero VAD", "GPUI", "Parakeet V3"]);
    }

    #[test]
    fn bundled_silero_vad_loads_and_classifies_silence() {
        let dir = std::env::temp_dir().join(format!("superviser-silero-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (mut vad, label) = build_vad(&dir, 0.3);
        assert_eq!(label, "silero-v4");
        let silence = vec![0.0f32; 480];
        assert!(!vad.is_speech(&silence).unwrap());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn extract_unemitted_live_tail_skips_already_emitted_segments_and_text() {
        let res_with_segs = TranscriptionResult {
            text: "one two three".into(),
            segments: Some(vec![
                TranscriptionSegment {
                    start: 0.0,
                    end: 1.0,
                    text: "one".into(),
                },
                TranscriptionSegment {
                    start: 1.0,
                    end: 2.0,
                    text: "two".into(),
                },
                TranscriptionSegment {
                    start: 2.0,
                    end: 3.0,
                    text: "three".into(),
                },
            ]),
        };
        let tail = extract_unemitted_live_tail(&res_with_segs, SpeakerChannel::You, 2, &[], 3.0);
        assert_eq!(tail.len(), 1);
        assert_eq!(tail[0].text, "three");
        assert!(extract_unemitted_live_tail(&res_with_segs, SpeakerChannel::You, 3, &[], 3.0).is_empty());

        let text_only = TranscriptionResult {
            text: "hello world goodbye".into(),
            segments: None,
        };
        let emitted = vec!["hello".to_string(), "world".to_string()];
        let tail2 = extract_unemitted_live_tail(&text_only, SpeakerChannel::Other, 0, &emitted, 12.5);
        assert_eq!(tail2.len(), 1);
        assert_eq!(tail2[0].text, "goodbye");
        assert!((tail2[0].start_secs - 12.5).abs() < 0.01);

        let exact = TranscriptionResult {
            text: "hello world".into(),
            segments: None,
        };
        assert!(extract_unemitted_live_tail(&exact, SpeakerChannel::Other, 0, &emitted, 12.5).is_empty());

        // Whitespace normalization avoids duplicating the full transcript on minor spacing shifts.
        let spaced = TranscriptionResult {
            text: "hello   world  trailing words".into(),
            segments: None,
        };
        let tail3 = extract_unemitted_live_tail(&spaced, SpeakerChannel::Other, 0, &emitted, 12.5);
        assert_eq!(tail3.len(), 1);
        assert_eq!(tail3[0].text, "trailing words");
    }

    #[test]
    fn live_fallback_start_secs_does_not_absorb_silence_gaps() {
        // Silence gap between 2.0s and 12.0s must keep utterance start at 12.0s.
        assert!((live_fallback_start_secs(2.0, 12.0, 15.0) - 12.0).abs() < 1e-6);
        // If previous segment end slightly overshot chunk_start, stay monotonic without exceeding end.
        assert!((live_fallback_start_secs(13.0, 12.0, 15.0) - 13.0).abs() < 1e-6);
        assert!((live_fallback_start_secs(16.0, 12.0, 15.0) - 15.0).abs() < 1e-6);
    }

    #[test]
    fn transcribe_cpp_language_filter_and_partial_recovery() {
        let limited = vec!["en".to_string(), "fr".to_string(), "ar".to_string()];
        assert_eq!(
            resolve_transcribe_cpp_language(Some("EN"), &limited),
            Some("EN".to_string())
        );
        assert_eq!(resolve_transcribe_cpp_language(Some("no"), &limited), None);
        assert_eq!(resolve_transcribe_cpp_language(Some("auto"), &limited), None);
        assert_eq!(resolve_transcribe_cpp_language(None, &limited), None);
        // Models reporting an empty supported-language list accept any explicit language code.
        assert_eq!(
            resolve_transcribe_cpp_language(Some("no"), &[]),
            Some("no".to_string())
        );

        let partial = transcribe_cpp::Transcript {
            text: "partial utterance".to_string(),
            ..Default::default()
        };
        let recovered_trunc = recover_transcribe_cpp_run(Err(
            transcribe_cpp::Error::OutputTruncated {
                message: "budget hit".into(),
                partial: Some(Box::new(partial.clone())),
            },
        ))
        .expect("OutputTruncated with partial must recover");
        assert_eq!(recovered_trunc.text, "partial utterance");

        let recovered_rep = recover_transcribe_cpp_run(Err(
            transcribe_cpp::Error::OutputRepetition {
                message: "loop detected".into(),
                partial: Some(Box::new(partial)),
            },
        ))
        .expect("OutputRepetition with partial must recover");
        assert_eq!(recovered_rep.text, "partial utterance");

        assert!(
            recover_transcribe_cpp_run(Err(transcribe_cpp::Error::OutputTruncated {
                message: "empty".into(),
                partial: None,
            }))
            .is_err()
        );
    }

    #[test]
    fn miskal_result_emits_timed_segment_for_non_empty_text() {
        let non_empty = build_miskal_result("hello world".to_string(), 24_000);
        assert_eq!(non_empty.text, "hello world");
        let segs = non_empty.segments.expect("non-empty Miskal result must emit segment");
        assert_eq!(segs.len(), 1);
        assert!((segs[0].start - 0.0).abs() < 1e-6);
        assert!((segs[0].end - 1.5).abs() < 1e-6);
        assert_eq!(segs[0].text, "hello world");

        let blank = build_miskal_result("   ".to_string(), 24_000);
        assert!(blank.segments.is_none());
    }

    #[test]
    fn transcribe_cpp_result_synthesizes_chunk_segment_when_model_omits_timestamps() {
        // Models like Voxtral Mini 4B Realtime return plain text with no native segments.
        let no_ts = transcribe_cpp::Transcript {
            text: "bonjour le monde".to_string(),
            segments: Vec::new(),
            ..Default::default()
        };
        let res = build_transcribe_cpp_result(no_ts, 32_000);
        assert_eq!(res.text, "bonjour le monde");
        let segs = res
            .segments
            .expect("timestamp-less transcribe.cpp result must synthesize a chunk segment");
        assert_eq!(segs.len(), 1);
        assert!((segs[0].start - 0.0).abs() < 1e-6);
        assert!((segs[0].end - 2.0).abs() < 1e-6);
        assert_eq!(segs[0].text, "bonjour le monde");

        // Blank text stays segment-free.
        let empty = transcribe_cpp::Transcript {
            text: "  ".to_string(),
            segments: Vec::new(),
            ..Default::default()
        };
        assert!(build_transcribe_cpp_result(empty, 32_000).segments.is_none());
    }

    fn raw(start: f32, end: f32, text: &str) -> transcribe_rs::TranscriptionSegment {
        transcribe_rs::TranscriptionSegment {
            start,
            end,
            text: text.to_string(),
        }
    }

    fn seg(start: f32, end: f32, text: &str) -> TranscriptSegment {
        TranscriptSegment {
            start_secs: start,
            end_secs: end,
            speaker: SpeakerChannel::You,
            speaker_label: None,
            text: text.to_string(),
        }
    }

    #[test]
    fn glues_whisper_mid_word_segment_splits() {
        // Real NB-Whisper output: timestamp tokens placed inside "koster" and "fremtiden".
        let segs = [
            raw(0.0, 4.2, " Og det de må finne ut av, det er jo blant annet: Hvor mye k"),
            raw(4.2, 5.6, "oster dette?"),
            raw(5.6, 9.0, " Dette kan oppsummere møter for fremt"),
            raw(9.0, 10.0, "iden."),
            raw(10.0, 12.0, " Og det jeg lurer på, det er jo hvordan vi skal komme frem "),
            raw(12.0, 14.0, "til et resultat."),
        ];
        let out = convert_raw_segments(segs.iter(), SpeakerChannel::You);
        let texts: Vec<&str> = out.iter().map(|s| s.text.as_str()).collect();
        assert_eq!(
            texts,
            [
                "Og det de må finne ut av, det er jo blant annet: Hvor mye koster dette?",
                "Dette kan oppsummere møter for fremtiden.",
                "Og det jeg lurer på, det er jo hvordan vi skal komme frem",
                "til et resultat.",
            ]
        );
        assert_eq!((out[0].start_secs, out[0].end_secs), (0.0, 5.6));
    }

    #[test]
    fn leaves_segments_alone_when_model_does_not_mark_word_starts() {
        let segs = [raw(0.0, 2.0, "Hello there"), raw(2.0, 4.0, "general Kenobi")];
        let out = convert_raw_segments(segs.iter(), SpeakerChannel::You);
        assert_eq!(out.len(), 2);
    }

    #[test]
    fn merges_run_on_sentences_but_keeps_finished_ones_and_long_pauses_apart() {
        let mut segs = vec![
            seg(0.0, 5.7, "Ja, hei og velkommen til dagens møte."),
            seg(5.8, 10.4, "Dette er en liten test av vårt verktøy, der"),
            seg(10.4, 15.9, "vi skal se hvor bra dette er."),
            seg(17.4, 23.0, "Og det jeg lurer på, det er jo hvordan vi skal komme frem"),
            // Unfinished, but after a 3 s pause: a new thought, not a continuation.
            seg(26.0, 28.0, "til slutt."),
        ];
        assert!(merge_continuation_segments(&mut segs));
        let texts: Vec<&str> = segs.iter().map(|s| s.text.as_str()).collect();
        assert_eq!(
            texts,
            [
                "Ja, hei og velkommen til dagens møte.",
                "Dette er en liten test av vårt verktøy, der vi skal se hvor bra dette er.",
                "Og det jeg lurer på, det er jo hvordan vi skal komme frem",
                "til slutt.",
            ]
        );
        assert_eq!((segs[1].start_secs, segs[1].end_secs), (5.8, 15.9));
    }

    #[test]
    fn never_merges_across_speakers_or_an_interleaved_turn() {
        let mut other = seg(3.0, 4.0, "Ja");
        other.speaker = SpeakerChannel::Other;
        let mut labeled = seg(6.0, 7.0, "og så videre.");
        labeled.speaker_label = Some("Speaker 2".to_string());
        let mut segs = vec![
            seg(0.0, 2.9, "Så det vi gjør er"),
            other,
            seg(4.1, 5.9, "at vi tester"),
            labeled,
        ];
        assert!(!merge_continuation_segments(&mut segs));
        assert!(!merge_into_paragraphs(&mut segs));
        assert_eq!(segs.len(), 4);
    }

    #[test]
    fn groups_same_speaker_sentences_into_paragraphs_up_to_a_cap() {
        let mut segs = vec![
            seg(0.0, 5.7, "Ja, hei og velkommen."),
            seg(5.8, 15.9, "Dette er en test."),
            seg(17.4, 30.0, "Ny tanke etter en pause."),
        ];
        assert!(merge_into_paragraphs(&mut segs));
        assert_eq!(segs.len(), 2);
        assert_eq!(segs[0].text, "Ja, hei og velkommen. Dette er en test.");

        let mut long: Vec<TranscriptSegment> = (0..12)
            .map(|i| seg(i as f32 * 5.0, i as f32 * 5.0 + 4.8, "Setning."))
            .collect();
        merge_into_paragraphs(&mut long);
        assert!(long.len() >= 2);
        assert!(long.iter().all(|s| s.end_secs - s.start_secs <= MAX_MERGED_SEGMENT_SECS));
    }
}
