//! Native Apple Core ML runner for NVIDIA Parakeet TDT 0.6B v3 (`FluidInference/parakeet-tdt-0.6b-v3-coreml`),
//! targeting Apple's Neural Engine (`MLComputeUnitsCPUAndNeuralEngine`) on macOS Apple Silicon so
//! speech transcription runs with **0% GPU contention** alongside local LLMs.
//!
//! Pipeline (verified directly against FluidInference's compiled `.mlmodelc` MIL graphs):
//! 1. `Preprocessor.mlmodelc`: `audio_signal [1, 240000] f32`, `audio_length [1] i32`
//!    → `mel [1, 128, 1501] f32`, `mel_length [1] i32`
//! 2. `Encoder.mlmodelc` (or `Encoder_v2.mlmodelc`): `mel [1, 128, 1501] f32`, `mel_length [1] i32`
//!    → `encoder [1, 1024, 188] f32`, `encoder_length [1] i32` (80 ms per frame)
//! 3. `Decoder.mlmodelc`: `targets [1, 1] i32`, `target_length [1] i32`,
//!    `h_in [2, 1, 640] f32`, `c_in [2, 1, 640] f32`
//!    → `decoder [1, 640, 1] f32`, `h_out [2, 1, 640] f32`, `c_out [2, 1, 640] f32`
//! 4. `JointDecision.mlmodelc` (or `JointDecisionv2.mlmodelc`):
//!    `encoder_step [1, 1024, 1] f32`, `decoder_step [1, 640, 1] f32`
//!    → `token_id [1, 1, 1] i32` (`0..8191` vocab, `8192` blank), `token_prob [1, 1, 1] f32`,
//!    `duration [1, 1, 1] i32` (`0..=4` frame advance)

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use transcribe_rs::{
    ModelCapabilities, SpeechModel, TranscribeError, TranscribeOptions, TranscriptionResult,
    TranscriptionSegment,
};

pub const SAMPLE_RATE: usize = 16_000;
/// Fixed 15.0-second window expected by `Preprocessor.mlmodelc` (`audio_signal [1, 240000]`).
pub const CHUNK_SAMPLES: usize = 240_000;
/// 2.0-second overlap between consecutive 15-second windows when transcribing audio > 15s.
pub const OVERLAP_SAMPLES: usize = 32_000;
pub const MEL_BINS: usize = 128;
pub const MEL_FRAMES: usize = 1501;
pub const ENC_DIM: usize = 1024;
pub const ENC_FRAMES: usize = 188;
pub const DEC_DIM: usize = 640;
pub const LSTM_LAYERS: usize = 2;
pub const LSTM_STATE_LEN: usize = LSTM_LAYERS * DEC_DIM;
pub const VOCAB_SIZE: usize = 8192;
/// Blank token index in Parakeet TDT v3's 8193-entry token head (`0..=8191` vocab, `8192` blank).
pub const BLANK_ID: i32 = 8192;
/// Safety cap on consecutive zero-duration token emissions at a single encoder frame.
pub const MAX_SYMBOLS_PER_FRAME: usize = 10;
/// Duration of one FastConformer encoder frame (8× subsampling of 10 ms mel frames = 80 ms).
pub const FRAME_DURATION_SECS: f32 = 0.08;

/// Resolved paths for all required bundles inside a Parakeet TDT v3 Core ML model directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParakeetCoreMlLayout {
    pub preprocessor: PathBuf,
    pub encoder: PathBuf,
    pub decoder: PathBuf,
    pub joint: PathBuf,
    pub vocab: PathBuf,
}

impl ParakeetCoreMlLayout {
    /// Checks whether `dir` contains a complete set of Parakeet TDT v3 Core ML `.mlmodelc` bundles
    /// and its JSON vocabulary file.
    pub fn resolve(dir: &Path) -> anyhow::Result<Self> {
        let preprocessor = dir.join("Preprocessor.mlmodelc");
        let encoder = if dir.join("Encoder_v2.mlmodelc").is_dir() {
            dir.join("Encoder_v2.mlmodelc")
        } else {
            dir.join("Encoder.mlmodelc")
        };
        let decoder = dir.join("Decoder.mlmodelc");
        let joint = if dir.join("JointDecision.mlmodelc").is_dir() {
            dir.join("JointDecision.mlmodelc")
        } else {
            dir.join("JointDecisionv2.mlmodelc")
        };
        let vocab = if dir.join("parakeet_vocab.json").is_file() {
            dir.join("parakeet_vocab.json")
        } else {
            dir.join("parakeet_v3_vocab.json")
        };

        for (label, path) in [
            ("Preprocessor.mlmodelc", &preprocessor),
            ("Encoder.mlmodelc", &encoder),
            ("Decoder.mlmodelc", &decoder),
            ("JointDecision.mlmodelc", &joint),
        ] {
            if !path.is_dir() || !path.join("model.mil").is_file() {
                bail!("missing Core ML bundle `{label}` in {}", dir.display());
            }
        }
        if !vocab.is_file() {
            bail!(
                "missing `parakeet_vocab.json` in {}",
                dir.display()
            );
        }
        Ok(Self {
            preprocessor,
            encoder,
            decoder,
            joint,
            vocab,
        })
    }

    pub fn is_valid_dir(dir: &Path) -> bool {
        Self::resolve(dir).is_ok()
    }
}

/// SentencePiece vocabulary for Parakeet TDT v3 (`parakeet_vocab.json`).
#[derive(Debug, Clone)]
pub struct ParakeetVocab {
    tokens: Vec<String>,
}

impl ParakeetVocab {
    pub fn load(path: &Path) -> anyhow::Result<Self> {
        let raw = std::fs::read_to_string(path)
            .with_context(|| format!("reading Parakeet vocab {}", path.display()))?;
        Self::parse_json(&raw)
    }

    pub fn parse_json(raw: &str) -> anyhow::Result<Self> {
        let val: serde_json::Value =
            serde_json::from_str(raw).context("parsing parakeet_vocab.json")?;
        if let Some(arr) = val.as_array() {
            let tokens = arr
                .iter()
                .map(|v| v.as_str().unwrap_or_default().to_string())
                .collect();
            return Ok(Self { tokens });
        }
        if let Some(map) = val.as_object() {
            const MAX_VOCAB_ID: usize = 1_000_000;
            let mut by_id: HashMap<usize, String> = HashMap::with_capacity(map.len());
            let mut max_id = 0usize;
            for (k, v) in map {
                if let Ok(id) = k.parse::<usize>() {
                    if id > MAX_VOCAB_ID {
                        bail!("parakeet_vocab.json token id {id} exceeds safety limit ({MAX_VOCAB_ID})");
                    }
                    max_id = max_id.max(id);
                    by_id.insert(id, v.as_str().unwrap_or_default().to_string());
                }
            }
            let len = max_id
                .checked_add(1)
                .context("parakeet_vocab.json token id overflow")?;
            let mut tokens = vec![String::new(); len];
            for (id, tok) in by_id {
                tokens[id] = tok;
            }
            return Ok(Self { tokens });
        }
        bail!("unsupported parakeet_vocab.json format (expected object or array)")
    }

    pub fn token(&self, id: i32) -> Option<&str> {
        usize::try_from(id)
            .ok()
            .and_then(|idx| self.tokens.get(idx))
            .map(String::as_str)
    }

    /// Detokenizes a sequence of emitted `(token_id, start_secs)` pairs into clean text and
    /// word-level segments (supporting both SentencePiece `▁` and pre-decoded leading ASCII space
    /// word-boundary markers used by FluidInference's Core ML `parakeet_vocab.json`).
    pub fn decode_tokens(&self, emitted: &[(i32, f32)]) -> (String, Vec<TranscriptionSegment>) {
        let mut words: Vec<(String, f32, f32)> = Vec::new();
        let mut pending_space = false;
        for &(id, t_secs) in emitted {
            let Some(piece) = self.token(id) else {
                continue;
            };
            if is_special_token(piece) {
                continue;
            }
            let starts_word = piece
                .chars()
                .next()
                .is_some_and(|c| c == '\u{2581}' || c.is_whitespace());
            let cleaned = piece.replace('\u{2581}', " ");
            let trimmed = cleaned.trim();
            if trimmed.is_empty() {
                if piece.chars().any(|c| c == '\u{2581}' || c.is_whitespace()) {
                    pending_space = true;
                }
                continue;
            }
            if starts_word || pending_space || words.is_empty() {
                words.push((
                    trimmed.to_string(),
                    t_secs,
                    t_secs + FRAME_DURATION_SECS,
                ));
            } else if let Some(last) = words.last_mut() {
                last.0.push_str(trimmed);
                last.2 = (t_secs + FRAME_DURATION_SECS).max(last.2);
            }
            pending_space = false;
        }
        let text = words
            .iter()
            .map(|(w, _, _)| w.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        let segments = words
            .into_iter()
            .map(|(w, start, end)| TranscriptionSegment {
                start,
                end,
                text: w,
            })
            .collect();
        (text, segments)
    }
}

fn is_special_token(piece: &str) -> bool {
    piece.is_empty()
        || piece == "<unk>"
        || piece == "<pad>"
        || piece == "<blk>"
        || (piece.starts_with("<|") && piece.ends_with("|>"))
}

/// Copies a dense 3D `[d0, d1, d2]` slice from a stride-padded flat buffer (such as an Apple ANE
/// `IOSurface`-backed `MLMultiArray` whose innermost stride may be rounded up for 64-byte alignment).
pub fn copy_strided_3d<T: Copy>(
    src: &[T],
    shape: [usize; 3],
    strides: [usize; 3],
) -> anyhow::Result<Vec<T>> {
    let total = shape[0]
        .checked_mul(shape[1])
        .and_then(|v| v.checked_mul(shape[2]))
        .context("3D tensor shape overflow")?;
    if total == 0 {
        return Ok(Vec::new());
    }
    let max_offset = (shape[0] - 1)
        .checked_mul(strides[0])
        .and_then(|v| v.checked_add((shape[1] - 1).checked_mul(strides[1])?))
        .and_then(|v| v.checked_add((shape[2] - 1).checked_mul(strides[2])?))
        .context("3D tensor stride overflow")?;
    if max_offset >= src.len() {
        bail!(
            "strided 3D read out of bounds: max_offset={max_offset}, len={}",
            src.len()
        );
    }
    let mut out = Vec::with_capacity(total);
    for i0 in 0..shape[0] {
        let b0 = i0 * strides[0];
        for i1 in 0..shape[1] {
            let b1 = b0 + i1 * strides[1];
            if strides[2] == 1 {
                out.extend_from_slice(&src[b1..b1 + shape[2]]);
            } else {
                for i2 in 0..shape[2] {
                    out.push(src[b1 + i2 * strides[2]]);
                }
            }
        }
    }
    Ok(out)
}

/// Writes a dense 3D `[d0, d1, d2]` source slice into a stride-padded flat destination buffer.
pub fn write_strided_3d<T: Copy>(
    dst: &mut [T],
    src: &[T],
    shape: [usize; 3],
    strides: [usize; 3],
) -> anyhow::Result<()> {
    let total = shape[0]
        .checked_mul(shape[1])
        .and_then(|v| v.checked_mul(shape[2]))
        .context("3D tensor shape overflow")?;
    if src.len() != total {
        bail!(
            "strided 3D write length mismatch: got {}, expected {total}",
            src.len()
        );
    }
    if total == 0 {
        return Ok(());
    }
    let max_offset = (shape[0] - 1)
        .checked_mul(strides[0])
        .and_then(|v| v.checked_add((shape[1] - 1).checked_mul(strides[1])?))
        .and_then(|v| v.checked_add((shape[2] - 1).checked_mul(strides[2])?))
        .context("3D tensor stride overflow")?;
    if max_offset >= dst.len() {
        bail!(
            "strided 3D write out of bounds: max_offset={max_offset}, len={}",
            dst.len()
        );
    }
    let mut pos = 0usize;
    for i0 in 0..shape[0] {
        let b0 = i0 * strides[0];
        for i1 in 0..shape[1] {
            let b1 = b0 + i1 * strides[1];
            if strides[2] == 1 {
                dst[b1..b1 + shape[2]].copy_from_slice(&src[pos..pos + shape[2]]);
                pos += shape[2];
            } else {
                for i2 in 0..shape[2] {
                    dst[b1 + i2 * strides[2]] = src[pos];
                    pos += 1;
                }
            }
        }
    }
    Ok(())
}

/// Abstract backend for the 4 compiled Parakeet TDT v3 Core ML networks so TDT greedy decoding
/// and window stitching can be thoroughly unit-tested on non-macOS hosts as well.
pub trait ParakeetCoreMlOps: Send {
    /// `audio_240k` has length `CHUNK_SAMPLES` (zero-padded); returns `(mel [128*1501], mel_len)`.
    fn run_preprocessor(&mut self, audio_240k: &[f32], audio_len: i32) -> anyhow::Result<(Vec<f32>, i32)>;
    /// `mel` has length `MEL_BINS * MEL_FRAMES`; returns `(encoder [1024*188], enc_len)`.
    fn run_encoder(&mut self, mel: &[f32], mel_len: i32) -> anyhow::Result<(Vec<f32>, i32)>;
    /// Runs the 2-layer LSTM prediction network for one token id; returns `(dec [640], h_out [1280], c_out [1280])`.
    fn run_decoder(
        &mut self,
        token_id: i32,
        h_in: &[f32],
        c_in: &[f32],
    ) -> anyhow::Result<(Vec<f32>, Vec<f32>, Vec<f32>)>;
    /// Runs the fused Joint + Argmax + Duration head; returns `(token_id, token_prob, duration_step)`.
    fn run_joint(
        &mut self,
        enc_step_1024: &[f32],
        dec_step_640: &[f32],
    ) -> anyhow::Result<(i32, f32, i32)>;
}

/// Runs greedy Token-and-Duration Transducer (TDT) decoding over one encoded window
/// (`encoder` layout `[ENC_DIM, ENC_FRAMES]`, row-major so feature `d` at frame `t` is
/// `encoder[d * ENC_FRAMES + t]`).
pub fn decode_tdt_frames<O: ParakeetCoreMlOps + ?Sized>(
    ops: &mut O,
    encoder: &[f32],
    enc_len: usize,
    chunk_offset_secs: f32,
) -> anyhow::Result<Vec<(i32, f32)>> {
    let valid_frames = enc_len.min(ENC_FRAMES);
    if valid_frames == 0 {
        return Ok(Vec::new());
    }
    if encoder.len() < ENC_DIM * ENC_FRAMES {
        bail!(
            "encoder output too short: {} < {}",
            encoder.len(),
            ENC_DIM * ENC_FRAMES
        );
    }

    let mut h = vec![0.0f32; LSTM_STATE_LEN];
    let mut c = vec![0.0f32; LSTM_STATE_LEN];
    let (mut dec_step, mut h_next, mut c_next) = ops.run_decoder(BLANK_ID, &h, &c)?;

    let mut emitted: Vec<(i32, f32)> = Vec::new();
    let mut enc_step = vec![0.0f32; ENC_DIM];
    let mut t = 0usize;
    let mut symbols_on_frame = 0usize;

    while t < valid_frames {
        for (d, slot) in enc_step.iter_mut().enumerate() {
            *slot = encoder[d * ENC_FRAMES + t];
        }
        let (token_id, _prob, raw_dur) = ops.run_joint(&enc_step, &dec_step)?;
        let step = raw_dur.clamp(0, 4) as usize;

        if token_id == BLANK_ID || token_id < 0 || token_id as usize >= VOCAB_SIZE {
            t += step.max(1);
            symbols_on_frame = 0;
        } else {
            let timestamp = chunk_offset_secs + (t as f32) * FRAME_DURATION_SECS;
            emitted.push((token_id, timestamp));
            // Commit LSTM state from the previous decoder evaluation and advance decoder for next step.
            h = h_next;
            c = c_next;
            let (next_dec, next_h, next_c) = ops.run_decoder(token_id, &h, &c)?;
            dec_step = next_dec;
            h_next = next_h;
            c_next = next_c;

            if step > 0 {
                t += step;
                symbols_on_frame = 0;
            } else {
                symbols_on_frame += 1;
                if symbols_on_frame >= MAX_SYMBOLS_PER_FRAME {
                    t += 1;
                    symbols_on_frame = 0;
                }
            }
        }
    }
    Ok(emitted)
}

/// Transcribes arbitrary-length 16 kHz mono `f32` audio using fixed 15-second Core ML windows
/// with 2-second overlap and midpoint boundary stitching.
pub fn transcribe_samples_with<O: ParakeetCoreMlOps + ?Sized>(
    ops: &mut O,
    vocab: &ParakeetVocab,
    samples: &[f32],
) -> anyhow::Result<TranscriptionResult> {
    if samples.is_empty() {
        return Ok(TranscriptionResult {
            text: String::new(),
            segments: None,
        });
    }

    let stride = CHUNK_SAMPLES - OVERLAP_SAMPLES;
    let mut all_tokens: Vec<(i32, f32)> = Vec::new();
    let mut offset = 0usize;
    let mut window_idx = 0usize;
    let mut padded = vec![0.0f32; CHUNK_SAMPLES];

    while offset < samples.len() {
        let end = (offset + CHUNK_SAMPLES).min(samples.len());
        let len = end - offset;
        let is_last = end >= samples.len();

        padded[..len].copy_from_slice(&samples[offset..end]);
        padded[len..].fill(0.0);

        let (mel, mel_len) = ops.run_preprocessor(&padded, len as i32)?;
        let (encoder, enc_len) = ops.run_encoder(&mel, mel_len)?;
        let chunk_offset_secs = offset as f32 / SAMPLE_RATE as f32;
        let enc_frames = enc_len.max(0) as usize;
        let window_tokens = decode_tdt_frames(ops, &encoder, enc_frames, chunk_offset_secs)?;

        // Keep tokens inside each window's non-overlapping midpoint ownership band so overlap
        // regions never duplicate words at chunk boundaries.
        let keep_start = if window_idx == 0 {
            f32::NEG_INFINITY
        } else {
            (offset + OVERLAP_SAMPLES / 2) as f32 / SAMPLE_RATE as f32
        };
        let keep_end = if is_last {
            f32::INFINITY
        } else {
            (offset + CHUNK_SAMPLES - OVERLAP_SAMPLES / 2) as f32 / SAMPLE_RATE as f32
        };

        for (tok, ts) in window_tokens {
            if ts >= keep_start && ts < keep_end {
                all_tokens.push((tok, ts));
            }
        }

        if is_last {
            break;
        }
        offset += stride;
        window_idx += 1;
    }

    let (text, word_segments) = vocab.decode_tokens(&all_tokens);
    let segments = group_word_segments_into_utterances(word_segments);
    Ok(TranscriptionResult {
        text,
        segments: (!segments.is_empty()).then_some(segments),
    })
}

/// Groups word-level Parakeet segments into natural sentence/pause-delimited utterances so saved
/// meeting transcripts are readable and acoustic speaker diarization receives multi-second spans.
pub fn group_word_segments_into_utterances(
    words: Vec<TranscriptionSegment>,
) -> Vec<TranscriptionSegment> {
    const MAX_PAUSE_GAP_SECS: f32 = 0.80;
    const MAX_UTTERANCE_SECS: f32 = 10.0;
    const MAX_UTTERANCE_WORDS: usize = 28;

    let mut out: Vec<TranscriptionSegment> = Vec::new();
    let mut cur_start = 0.0f32;
    let mut cur_end = 0.0f32;
    let mut cur_words: Vec<String> = Vec::new();

    let flush = |out: &mut Vec<TranscriptionSegment>,
                 words: &mut Vec<String>,
                 start: f32,
                 end: f32| {
        if !words.is_empty() {
            out.push(TranscriptionSegment {
                start,
                end: end.max(start),
                text: words.join(" "),
            });
            words.clear();
        }
    };

    for seg in words {
        let word = seg.text.trim();
        if word.is_empty() {
            continue;
        }
        let gap = if cur_words.is_empty() {
            0.0
        } else {
            (seg.start - cur_end).max(0.0)
        };
        let duration = if cur_words.is_empty() {
            0.0
        } else {
            (seg.end - cur_start).max(0.0)
        };
        if !cur_words.is_empty()
            && (gap >= MAX_PAUSE_GAP_SECS
                || duration >= MAX_UTTERANCE_SECS
                || cur_words.len() >= MAX_UTTERANCE_WORDS)
        {
            flush(&mut out, &mut cur_words, cur_start, cur_end);
        }
        if cur_words.is_empty() {
            cur_start = seg.start;
            cur_end = seg.end;
        } else {
            cur_end = cur_end.max(seg.end);
        }
        let ends_sentence = word
            .trim_end_matches(['"', '\'', ')', ']'])
            .ends_with(['.', '?', '!', '…']);
        cur_words.push(word.to_string());
        if ends_sentence {
            flush(&mut out, &mut cur_words, cur_start, cur_end);
        }
    }
    flush(&mut out, &mut cur_words, cur_start, cur_end);
    out
}

/// Loaded native macOS Core ML (Apple Neural Engine) Parakeet TDT 0.6B v3 speech model.
pub struct ParakeetCoreMlModel {
    vocab: ParakeetVocab,
    ops: Box<dyn ParakeetCoreMlOps>,
}

impl ParakeetCoreMlModel {
    pub fn load(dir: &Path, name: &str) -> anyhow::Result<Self> {
        let layout = ParakeetCoreMlLayout::resolve(dir)
            .with_context(|| format!("invalid Parakeet Core ML bundle for {name}"))?;
        let vocab = ParakeetVocab::load(&layout.vocab)?;
        let ops = load_platform_ops(&layout, name)?;
        Ok(Self { vocab, ops })
    }
}

impl SpeechModel for ParakeetCoreMlModel {
    fn capabilities(&self) -> ModelCapabilities {
        ModelCapabilities {
            name: "Parakeet TDT 0.6B v3 (Core ML · ANE)",
            engine_id: "parakeet_coreml",
            sample_rate: SAMPLE_RATE as u32,
            languages: crate::catalog::PARAKEET_V3_LANGUAGES,
            supports_timestamps: true,
            supports_translation: false,
            supports_streaming: false,
        }
    }

    fn transcribe_raw(
        &mut self,
        samples: &[f32],
        _options: &TranscribeOptions,
    ) -> Result<TranscriptionResult, TranscribeError> {
        transcribe_samples_with(&mut *self.ops, &self.vocab, samples)
            .map_err(|e| TranscribeError::Inference(format!("{e:#}")))
    }
}

#[cfg(not(target_os = "macos"))]
fn load_platform_ops(
    _layout: &ParakeetCoreMlLayout,
    name: &str,
) -> anyhow::Result<Box<dyn ParakeetCoreMlOps>> {
    bail!(
        "{name} uses Apple Core ML (Neural Engine), which is only available on macOS with Apple Silicon."
    )
}

#[cfg(target_os = "macos")]
fn load_platform_ops(
    layout: &ParakeetCoreMlLayout,
    name: &str,
) -> anyhow::Result<Box<dyn ParakeetCoreMlOps>> {
    Ok(Box::new(macos_coreml::MacOsCoreMlOps::load(layout, name)?))
}

#[cfg(target_os = "macos")]
mod macos_coreml {
    use std::ffi::c_void;
    use std::path::Path;

    use anyhow::{Context, bail};
    use objc2::msg_send;
    use objc2::rc::{Allocated, Retained, autoreleasepool};
    use objc2::runtime::{AnyClass, AnyObject};
    use objc2_foundation::{NSArray, NSDictionary, NSError, NSNumber, NSString, NSURL};

    use super::{
        CHUNK_SAMPLES, DEC_DIM, ENC_DIM, ENC_FRAMES, LSTM_LAYERS, MEL_BINS, MEL_FRAMES,
        ParakeetCoreMlLayout, ParakeetCoreMlOps, copy_strided_3d, write_strided_3d,
    };

    #[link(name = "CoreML", kind = "framework")]
    unsafe extern "C" {}

    /// `MLComputeUnitsCPUAndNeuralEngine = 3` from Apple's `<CoreML/MLModelConfiguration.h>`.
    /// Explicitly excludes the GPU so local LLMs have 100% uncontested Metal bandwidth.
    const ML_COMPUTE_UNITS_CPU_AND_NEURAL_ENGINE: isize = 3;
    /// `MLMultiArrayDataTypeFloat32 = 0x10000 | 32` from `<CoreML/MLMultiArray.h>`.
    const ML_DATA_TYPE_FLOAT32: isize = 0x10000 | 32;
    /// `MLMultiArrayDataTypeInt32 = 0x20000 | 32` from `<CoreML/MLMultiArray.h>`.
    const ML_DATA_TYPE_INT32: isize = 0x20000 | 32;

    /// Retain-managed handle to an Objective-C `MLModel` instance.
    struct MlModel {
        raw: Retained<AnyObject>,
    }

    // Apple documents `MLModel` as thread-safe for concurrent predictions, and our wrapper holds
    // exclusive `&mut self` access while running inference.
    unsafe impl Send for MlModel {}

    impl MlModel {
        fn load(path: &Path, label: &str) -> anyhow::Result<Self> {
            autoreleasepool(|_| {
                let path_str = path.to_string_lossy();
                let ns_path = NSString::from_str(&path_str);
                let url = NSURL::fileURLWithPath_isDirectory(&ns_path, true);

                let cfg_cls = AnyClass::get(c"MLModelConfiguration")
                    .context("CoreML MLModelConfiguration class unavailable")?;
                let cfg: Retained<AnyObject> = unsafe { msg_send![cfg_cls, new] };
                let _: () = unsafe {
                    msg_send![&cfg, setComputeUnits: ML_COMPUTE_UNITS_CPU_AND_NEURAL_ENGINE]
                };

                let model_cls =
                    AnyClass::get(c"MLModel").context("CoreML MLModel class unavailable")?;
                let model: Result<Retained<AnyObject>, Retained<NSError>> = unsafe {
                    msg_send![
                        model_cls,
                        modelWithContentsOfURL: &*url,
                        configuration: &*cfg,
                        error: _
                    ]
                };
                match model {
                    Ok(raw) => Ok(Self { raw }),
                    Err(err) => bail!(
                        "loading Core ML bundle {label} ({}): {}",
                        path.display(),
                        err.localizedDescription()
                    ),
                }
            })
        }

        fn predict(
            &self,
            inputs: &[(&str, Retained<AnyObject>)],
        ) -> anyhow::Result<Retained<AnyObject>> {
            let feat_cls = AnyClass::get(c"MLFeatureValue")
                .context("CoreML MLFeatureValue class unavailable")?;
            let mut keys: Vec<Retained<NSString>> = Vec::with_capacity(inputs.len());
            let mut vals: Vec<Retained<AnyObject>> = Vec::with_capacity(inputs.len());
            for (k, v) in inputs {
                keys.push(NSString::from_str(k));
                let fv: Retained<AnyObject> =
                    unsafe { msg_send![feat_cls, featureValueWithMultiArray: &**v] };
                vals.push(fv);
            }
            let key_refs: Vec<&NSString> = keys.iter().map(|k| &**k).collect();
            let val_refs: Vec<&AnyObject> = vals.iter().map(|v| &**v).collect();
            let dict = NSDictionary::from_slices(&key_refs, &val_refs);

            let prov_cls = AnyClass::get(c"MLDictionaryFeatureProvider")
                .context("CoreML MLDictionaryFeatureProvider class unavailable")?;
            let alloc: Allocated<AnyObject> = unsafe { msg_send![prov_cls, alloc] };
            let provider: Result<Retained<AnyObject>, Retained<NSError>> = unsafe {
                msg_send![alloc, initWithDictionary: &*dict, error: _]
            };
            let provider = provider.map_err(|err| {
                anyhow::anyhow!(
                    "building Core ML input feature provider: {}",
                    err.localizedDescription()
                )
            })?;

            let output: Result<Retained<AnyObject>, Retained<NSError>> = unsafe {
                msg_send![
                    &self.raw,
                    predictionFromFeatures: &*provider,
                    error: _
                ]
            };
            output.map_err(|err| {
                anyhow::anyhow!("Core ML prediction failed: {}", err.localizedDescription())
            })
        }
    }

    struct MultiArrayInfo {
        ptr: *mut c_void,
        span: usize,
        shape: Vec<usize>,
        strides: Vec<usize>,
        data_type: isize,
    }

    fn make_multi_array_f32(shape: &[usize], data: &[f32]) -> anyhow::Result<Retained<AnyObject>> {
        let arr = alloc_multi_array(shape, ML_DATA_TYPE_FLOAT32)?;
        let info = inspect_multi_array(&arr)?;
        anyhow::ensure!(
            info.data_type == ML_DATA_TYPE_FLOAT32,
            "allocated MLMultiArray had unexpected dataType {} (expected Float32)",
            info.data_type
        );
        anyhow::ensure!(
            info.shape == shape && info.strides.len() == shape.len(),
            "allocated MLMultiArray shape/strides mismatch: expected {shape:?}, got shape {:?} strides {:?}",
            info.shape,
            info.strides
        );
        let dst = unsafe { std::slice::from_raw_parts_mut(info.ptr.cast::<f32>(), info.span) };
        match shape.len() {
            1 => {
                write_strided_3d(dst, data, [1, 1, shape[0]], [0, 0, info.strides[0]])?;
            }
            2 => {
                write_strided_3d(dst, data, [1, shape[0], shape[1]], [0, info.strides[0], info.strides[1]])?;
            }
            3 => {
                write_strided_3d(
                    dst,
                    data,
                    [shape[0], shape[1], shape[2]],
                    [info.strides[0], info.strides[1], info.strides[2]],
                )?;
            }
            n => bail!("unsupported f32 MLMultiArray rank {n}"),
        }
        Ok(arr)
    }

    fn make_multi_array_i32(shape: &[usize], data: &[i32]) -> anyhow::Result<Retained<AnyObject>> {
        let arr = alloc_multi_array(shape, ML_DATA_TYPE_INT32)?;
        let info = inspect_multi_array(&arr)?;
        anyhow::ensure!(
            info.data_type == ML_DATA_TYPE_INT32,
            "allocated MLMultiArray had unexpected dataType {} (expected Int32)",
            info.data_type
        );
        anyhow::ensure!(
            info.shape == shape && info.strides.len() == shape.len(),
            "allocated MLMultiArray shape/strides mismatch: expected {shape:?}, got shape {:?} strides {:?}",
            info.shape,
            info.strides
        );
        let dst = unsafe { std::slice::from_raw_parts_mut(info.ptr.cast::<i32>(), info.span) };
        match shape.len() {
            1 => {
                write_strided_3d(dst, data, [1, 1, shape[0]], [0, 0, info.strides[0]])?;
            }
            2 => {
                write_strided_3d(dst, data, [1, shape[0], shape[1]], [0, info.strides[0], info.strides[1]])?;
            }
            3 => {
                write_strided_3d(
                    dst,
                    data,
                    [shape[0], shape[1], shape[2]],
                    [info.strides[0], info.strides[1], info.strides[2]],
                )?;
            }
            n => bail!("unsupported i32 MLMultiArray rank {n}"),
        }
        Ok(arr)
    }

    fn alloc_multi_array(shape: &[usize], data_type: isize) -> anyhow::Result<Retained<AnyObject>> {
        let nums: Vec<Retained<NSNumber>> = shape
            .iter()
            .map(|&d| NSNumber::numberWithInteger(d as isize))
            .collect();
        let num_refs: Vec<&NSNumber> = nums.iter().map(|n| &**n).collect();
        let ns_shape = NSArray::from_slice(&num_refs);

        let arr_cls =
            AnyClass::get(c"MLMultiArray").context("CoreML MLMultiArray class unavailable")?;
        let alloc: Allocated<AnyObject> = unsafe { msg_send![arr_cls, alloc] };
        let arr: Result<Retained<AnyObject>, Retained<NSError>> = unsafe {
            msg_send![
                alloc,
                initWithShape: &*ns_shape,
                dataType: data_type,
                error: _
            ]
        };
        arr.map_err(|err| {
            anyhow::anyhow!(
                "allocating MLMultiArray {shape:?}: {}",
                err.localizedDescription()
            )
        })
    }

    fn inspect_multi_array(arr: &AnyObject) -> anyhow::Result<MultiArrayInfo> {
        let ptr: *mut c_void = unsafe { msg_send![arr, dataPointer] };
        if ptr.is_null() {
            bail!("MLMultiArray returned null dataPointer");
        }
        let data_type: isize = unsafe { msg_send![arr, dataType] };
        let ns_strides: Retained<NSArray<NSNumber>> = unsafe { msg_send![arr, strides] };
        let ns_shape: Retained<NSArray<NSNumber>> = unsafe { msg_send![arr, shape] };
        let strides: Vec<usize> = (0..ns_strides.count())
            .map(|i| ns_strides.objectAtIndex(i).integerValue().max(0) as usize)
            .collect();
        let shape: Vec<usize> = (0..ns_shape.count())
            .map(|i| ns_shape.objectAtIndex(i).integerValue().max(0) as usize)
            .collect();
        let count_prop: isize = unsafe { msg_send![arr, count] };
        // Compute required flat buffer span accounting for ANE 64-byte IOSurface stride padding.
        let mut span = count_prop.max(0) as usize;
        if !shape.is_empty() && shape.len() == strides.len() {
            let mut max_off = 0usize;
            for (&dim, &st) in shape.iter().zip(strides.iter()) {
                if dim > 0 {
                    max_off = max_off.saturating_add((dim - 1).saturating_mul(st));
                }
            }
            span = span.max(max_off.saturating_add(1));
        }
        Ok(MultiArrayInfo {
            ptr,
            span,
            shape,
            strides,
            data_type,
        })
    }

    fn feature_multi_array(
        output: &AnyObject,
        name: &str,
    ) -> anyhow::Result<Retained<AnyObject>> {
        let ns_name = NSString::from_str(name);
        let feat: Option<Retained<AnyObject>> =
            unsafe { msg_send![output, featureValueForName: &*ns_name] };
        let Some(feat) = feat else {
            bail!("Core ML output missing feature `{name}`");
        };
        let arr: Option<Retained<AnyObject>> = unsafe { msg_send![&feat, multiArrayValue] };
        arr.ok_or_else(|| anyhow::anyhow!("Core ML feature `{name}` is not an MLMultiArray"))
    }

    fn read_output_f32_3d(
        output: &AnyObject,
        name: &str,
        shape: [usize; 3],
    ) -> anyhow::Result<Vec<f32>> {
        let arr = feature_multi_array(output, name)?;
        let info = inspect_multi_array(&arr)?;
        anyhow::ensure!(
            info.data_type == ML_DATA_TYPE_FLOAT32,
            "Core ML feature `{name}` has unexpected dataType {} (expected Float32)",
            info.data_type
        );
        if info.shape != shape.as_slice() || info.strides.len() != 3 {
            bail!(
                "Core ML feature `{name}` expected shape {shape:?}, got shape {:?} strides {:?}",
                info.shape,
                info.strides
            );
        }
        let src = unsafe { std::slice::from_raw_parts(info.ptr.cast::<f32>(), info.span) };
        copy_strided_3d(src, shape, [info.strides[0], info.strides[1], info.strides[2]])
    }

    fn read_output_scalar_i32(output: &AnyObject, name: &str) -> anyhow::Result<i32> {
        let arr = feature_multi_array(output, name)?;
        let info = inspect_multi_array(&arr)?;
        anyhow::ensure!(
            info.data_type == ML_DATA_TYPE_INT32,
            "Core ML feature `{name}` has unexpected dataType {} (expected Int32)",
            info.data_type
        );
        if info.span == 0 {
            bail!("Core ML feature `{name}` is empty");
        }
        Ok(unsafe { *info.ptr.cast::<i32>() })
    }

    fn read_output_scalar_f32(output: &AnyObject, name: &str) -> anyhow::Result<f32> {
        let arr = feature_multi_array(output, name)?;
        let info = inspect_multi_array(&arr)?;
        anyhow::ensure!(
            info.data_type == ML_DATA_TYPE_FLOAT32,
            "Core ML feature `{name}` has unexpected dataType {} (expected Float32)",
            info.data_type
        );
        if info.span == 0 {
            bail!("Core ML feature `{name}` is empty");
        }
        Ok(unsafe { *info.ptr.cast::<f32>() })
    }

    pub struct MacOsCoreMlOps {
        preprocessor: MlModel,
        encoder: MlModel,
        decoder: MlModel,
        joint: MlModel,
    }

    impl MacOsCoreMlOps {
        pub fn load(layout: &ParakeetCoreMlLayout, name: &str) -> anyhow::Result<Self> {
            tracing::info!(
                "loading {name} on Apple Neural Engine (MLComputeUnitsCPUAndNeuralEngine, 0% GPU)"
            );
            let preprocessor = MlModel::load(&layout.preprocessor, "Preprocessor.mlmodelc")?;
            let encoder = MlModel::load(&layout.encoder, "Encoder.mlmodelc")?;
            let decoder = MlModel::load(&layout.decoder, "Decoder.mlmodelc")?;
            let joint = MlModel::load(&layout.joint, "JointDecision.mlmodelc")?;
            Ok(Self {
                preprocessor,
                encoder,
                decoder,
                joint,
            })
        }
    }

    impl ParakeetCoreMlOps for MacOsCoreMlOps {
        fn run_preprocessor(
            &mut self,
            audio_240k: &[f32],
            audio_len: i32,
        ) -> anyhow::Result<(Vec<f32>, i32)> {
            autoreleasepool(|_| {
                let sig = make_multi_array_f32(&[1, CHUNK_SAMPLES], audio_240k)?;
                let len = make_multi_array_i32(&[1], &[audio_len])?;
                let out = self
                    .preprocessor
                    .predict(&[("audio_signal", sig), ("audio_length", len)])?;
                let mel = read_output_f32_3d(&out, "mel", [1, MEL_BINS, MEL_FRAMES])?;
                let mel_len = read_output_scalar_i32(&out, "mel_length")?;
                Ok((mel, mel_len))
            })
        }

        fn run_encoder(&mut self, mel: &[f32], mel_len: i32) -> anyhow::Result<(Vec<f32>, i32)> {
            autoreleasepool(|_| {
                let mel_arr = make_multi_array_f32(&[1, MEL_BINS, MEL_FRAMES], mel)?;
                let len_arr = make_multi_array_i32(&[1], &[mel_len])?;
                let out = self
                    .encoder
                    .predict(&[("mel", mel_arr), ("mel_length", len_arr)])?;
                let enc = read_output_f32_3d(&out, "encoder", [1, ENC_DIM, ENC_FRAMES])?;
                let enc_len = read_output_scalar_i32(&out, "encoder_length")?;
                Ok((enc, enc_len))
            })
        }

        fn run_decoder(
            &mut self,
            token_id: i32,
            h_in: &[f32],
            c_in: &[f32],
        ) -> anyhow::Result<(Vec<f32>, Vec<f32>, Vec<f32>)> {
            autoreleasepool(|_| {
                let targets = make_multi_array_i32(&[1, 1], &[token_id])?;
                let target_len = make_multi_array_i32(&[1], &[1])?;
                let h_arr = make_multi_array_f32(&[LSTM_LAYERS, 1, DEC_DIM], h_in)?;
                let c_arr = make_multi_array_f32(&[LSTM_LAYERS, 1, DEC_DIM], c_in)?;
                let out = self.decoder.predict(&[
                    ("targets", targets),
                    ("target_length", target_len),
                    ("h_in", h_arr),
                    ("c_in", c_arr),
                ])?;
                let dec = read_output_f32_3d(&out, "decoder", [1, DEC_DIM, 1])?;
                let h_out = read_output_f32_3d(&out, "h_out", [LSTM_LAYERS, 1, DEC_DIM])?;
                let c_out = read_output_f32_3d(&out, "c_out", [LSTM_LAYERS, 1, DEC_DIM])?;
                Ok((dec, h_out, c_out))
            })
        }

        fn run_joint(
            &mut self,
            enc_step_1024: &[f32],
            dec_step_640: &[f32],
        ) -> anyhow::Result<(i32, f32, i32)> {
            autoreleasepool(|_| {
                let enc_arr = make_multi_array_f32(&[1, ENC_DIM, 1], enc_step_1024)?;
                let dec_arr = make_multi_array_f32(&[1, DEC_DIM, 1], dec_step_640)?;
                let out = self
                    .joint
                    .predict(&[("encoder_step", enc_arr), ("decoder_step", dec_arr)])?;
                let token_id = read_output_scalar_i32(&out, "token_id")?;
                let token_prob = read_output_scalar_f32(&out, "token_prob")?;
                let duration = read_output_scalar_i32(&out, "duration")?;
                Ok((token_id, token_prob, duration))
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct MockOps {
        /// Per-frame script of `(token_id, duration_step)` emissions.
        script: Vec<(i32, i32)>,
        script_idx: usize,
        decoder_calls: Vec<i32>,
    }

    impl MockOps {
        fn new(script: Vec<(i32, i32)>) -> Self {
            Self {
                script,
                script_idx: 0,
                decoder_calls: Vec::new(),
            }
        }
    }

    impl ParakeetCoreMlOps for MockOps {
        fn run_preprocessor(
            &mut self,
            _audio_240k: &[f32],
            audio_len: i32,
        ) -> anyhow::Result<(Vec<f32>, i32)> {
            let mel_len = (audio_len / 160).max(1);
            Ok((vec![0.0; MEL_BINS * MEL_FRAMES], mel_len))
        }

        fn run_encoder(&mut self, _mel: &[f32], mel_len: i32) -> anyhow::Result<(Vec<f32>, i32)> {
            let enc_len = ((mel_len + 7) / 8).clamp(1, ENC_FRAMES as i32);
            Ok((vec![0.0; ENC_DIM * ENC_FRAMES], enc_len))
        }

        fn run_decoder(
            &mut self,
            token_id: i32,
            h_in: &[f32],
            c_in: &[f32],
        ) -> anyhow::Result<(Vec<f32>, Vec<f32>, Vec<f32>)> {
            self.decoder_calls.push(token_id);
            let mut h_out = h_in.to_vec();
            let mut c_out = c_in.to_vec();
            h_out[0] = token_id as f32;
            c_out[0] = token_id as f32;
            Ok((vec![token_id as f32; DEC_DIM], h_out, c_out))
        }

        fn run_joint(
            &mut self,
            _enc_step_1024: &[f32],
            _dec_step_640: &[f32],
        ) -> anyhow::Result<(i32, f32, i32)> {
            if let Some(&(tok, dur)) = self.script.get(self.script_idx) {
                self.script_idx += 1;
                Ok((tok, 0.99, dur))
            } else {
                Ok((BLANK_ID, 0.99, 4))
            }
        }
    }

    #[test]
    fn parses_vocab_and_detokenizes_sentencepiece_words() {
        let json = r#"{
            "0": "<unk>",
            "1": "<|nospeech|>",
            "10": "\u2581Hello",
            "11": ",",
            "12": "\u2581Neural",
            "13": "\u2581Eng",
            "14": "ine"
        }"#;
        let vocab = ParakeetVocab::parse_json(json).unwrap();
        let (text, segs) = vocab.decode_tokens(&[
            (1, 0.0),
            (10, 0.08),
            (11, 0.16),
            (12, 0.32),
            (13, 0.48),
            (14, 0.56),
        ]);
        assert_eq!(text, "Hello, Neural Engine");
        assert_eq!(segs.len(), 3);
        assert_eq!(segs[0].text, "Hello,");
        assert_eq!(segs[2].text, "Engine");
        assert!((segs[2].start - 0.48).abs() < 1e-4);
        assert!((segs[2].end - 0.64).abs() < 1e-4);
    }

    #[test]
    fn tdt_greedy_loop_advances_durations_and_updates_decoder_only_on_non_blank() {
        let vocab = ParakeetVocab::parse_json(
            r#"{"10": "\u2581Hi", "11": "\u2581there", "12": "!"}"#,
        )
        .unwrap();
        // Frame 0: blank(dur=2) -> frame 2
        // Frame 2: tok 10 (dur=0) -> same frame 2, tok 11 (dur=3) -> frame 5
        // Frame 5: tok 12 (dur=4) -> frame 9 (done)
        let mut ops = MockOps::new(vec![
            (BLANK_ID, 2),
            (10, 0),
            (11, 3),
            (12, 4),
        ]);
        let enc = vec![0.0f32; ENC_DIM * ENC_FRAMES];
        let emitted = decode_tdt_frames(&mut ops, &enc, 8, 1.0).unwrap();
        assert_eq!(emitted.len(), 3);
        assert_eq!(emitted[0].0, 10);
        assert!((emitted[0].1 - (1.0 + 2.0 * FRAME_DURATION_SECS)).abs() < 1e-4);
        assert_eq!(emitted[1].0, 11);
        assert!((emitted[1].1 - (1.0 + 2.0 * FRAME_DURATION_SECS)).abs() < 1e-4);
        assert_eq!(emitted[2].0, 12);
        assert!((emitted[2].1 - (1.0 + 5.0 * FRAME_DURATION_SECS)).abs() < 1e-4);
        // Initial blank call + 3 emitted tokens (never called again on blank emissions).
        assert_eq!(ops.decoder_calls, vec![BLANK_ID, 10, 11, 12]);
        let (text, _) = vocab.decode_tokens(&emitted);
        assert_eq!(text, "Hi there!");
    }

    #[test]
    fn strided_3d_copy_handles_64_byte_ane_iosurface_padding() {
        // Simulate [1, 3, 4] f32 tensor whose innermost stride is padded to 8 floats (32 bytes).
        let mut padded = vec![-1.0f32; 3 * 8];
        let dense_in: Vec<f32> = (1..=12).map(|v| v as f32).collect();
        write_strided_3d(&mut padded, &dense_in, [1, 3, 4], [24, 8, 1]).unwrap();
        // Padding slots stay untouched at -1.0.
        assert_eq!(padded[4], -1.0);
        assert_eq!(padded[8], 5.0);
        let roundtrip = copy_strided_3d(&padded, [1, 3, 4], [24, 8, 1]).unwrap();
        assert_eq!(roundtrip, dense_in);
    }

    #[test]
    fn layout_prefers_encoder_v2_and_validates_required_bundles() {
        let dir = std::env::temp_dir().join(format!(
            "superviser-coreml-parakeet-layout-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        for sub in [
            "Preprocessor.mlmodelc",
            "Encoder.mlmodelc",
            "Decoder.mlmodelc",
            "JointDecision.mlmodelc",
        ] {
            std::fs::create_dir_all(dir.join(sub)).unwrap();
            std::fs::write(dir.join(sub).join("model.mil"), "program(1.0){}").unwrap();
        }
        std::fs::write(dir.join("parakeet_vocab.json"), r#"{"0":"<unk>"}"#).unwrap();

        let layout = ParakeetCoreMlLayout::resolve(&dir).unwrap();
        assert!(layout.encoder.ends_with("Encoder.mlmodelc"));

        std::fs::create_dir_all(dir.join("Encoder_v2.mlmodelc")).unwrap();
        std::fs::write(dir.join("Encoder_v2.mlmodelc").join("model.mil"), "program(1.0){}")
            .unwrap();
        let layout_v2 = ParakeetCoreMlLayout::resolve(&dir).unwrap();
        assert!(layout_v2.encoder.ends_with("Encoder_v2.mlmodelc"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn vocab_rejects_oversized_ids_and_preserves_standalone_space_token() {
        assert!(ParakeetVocab::parse_json(r#"{"999999999": "boom"}"#).is_err());

        let vocab = ParakeetVocab::parse_json(
            r#"{"0": "<unk>", "1": "\u2581hello", "2": "\u2581", "3": "world"}"#,
        )
        .unwrap();
        let (text, segs) = vocab.decode_tokens(&[(1, 0.0), (2, 0.08), (3, 0.16)]);
        assert_eq!(text, "hello world");
        assert_eq!(segs.len(), 2);
    }

    #[test]
    fn detokenizes_fluidinference_ascii_space_prefixed_vocab() {
        let vocab = ParakeetVocab::parse_json(
            r#"{
                "0": "<unk>",
                "10": " Testing",
                "11": " Apple",
                "12": " Neural",
                "13": " Eng",
                "14": "ine",
                "15": ",",
                "16": " ",
                "17": "Mac",
                "18": "."
            }"#,
        )
        .unwrap();
        let (text, segs) = vocab.decode_tokens(&[
            (10, 0.08),
            (11, 0.24),
            (12, 0.40),
            (13, 0.56),
            (14, 0.64),
            (15, 0.72),
            (16, 0.80),
            (17, 0.88),
            (18, 0.96),
        ]);
        assert_eq!(text, "Testing Apple Neural Engine, Mac.");
        assert_eq!(segs.len(), 5);
        assert_eq!(segs[0].text, "Testing");
        assert_eq!(segs[3].text, "Engine,");
        assert_eq!(segs[4].text, "Mac.");
    }

    #[test]
    fn groups_word_segments_by_sentence_punctuation_and_pause_gaps() {
        let words = vec![
            TranscriptionSegment { start: 0.0, end: 0.3, text: "Hello".into() },
            TranscriptionSegment { start: 0.35, end: 0.7, text: "world.".into() },
            TranscriptionSegment { start: 0.8, end: 1.1, text: "Second".into() },
            TranscriptionSegment { start: 1.15, end: 1.5, text: "clause".into() },
            // >0.8s silence gap starts a new utterance
            TranscriptionSegment { start: 2.5, end: 2.9, text: "After".into() },
            TranscriptionSegment { start: 2.95, end: 3.3, text: "pause".into() },
        ];
        let grouped = group_word_segments_into_utterances(words);
        assert_eq!(grouped.len(), 3);
        assert_eq!(grouped[0].text, "Hello world.");
        assert!((grouped[0].start - 0.0).abs() < 1e-4);
        assert!((grouped[0].end - 0.7).abs() < 1e-4);
        assert_eq!(grouped[1].text, "Second clause");
        assert_eq!(grouped[2].text, "After pause");
    }
}
