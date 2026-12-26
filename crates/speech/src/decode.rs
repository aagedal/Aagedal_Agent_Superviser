//! Pure-Rust audio decoding and resampling to 16 kHz mono `f32` PCM (zero FFmpeg dependency).
//!
//! Uses `symphonia` (MP3, M4A/AAC, WAV, FLAC, OGG/Vorbis, ALAC, CAF, MP4/MOV/MKV audio tracks)
//! and `rubato` for high-quality sinc resampling across macOS, Linux, and Windows.

use std::collections::VecDeque;
use std::fs::File;
use std::io::BufWriter;
use std::path::Path;

use anyhow::{Context, bail};
use rubato::{FftFixedIn, Resampler};
use symphonia::core::audio::{AudioBufferRef, Signal};
use symphonia::core::codecs::{CODEC_TYPE_NULL, DecoderOptions};
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::FormatOptions;
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;

/// Target sample rate required by Whisper, Parakeet, and Silero VAD.
pub const TARGET_SAMPLE_RATE: u32 = 16_000;

/// Supported audio file extensions for UI pickers, drag-and-drop, and tool validation.
pub const SUPPORTED_AUDIO_EXTENSIONS: &[&str] = &[
    "wav", "mp3", "m4a", "aac", "flac", "ogg", "oga", "mp4", "mov", "mkv", "caf", "aiff", "aif",
];

/// Returns `true` if `path` has a recognized audio/media file extension.
pub fn is_supported_audio_file(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|ext| {
            let lower = ext.to_ascii_lowercase();
            SUPPORTED_AUDIO_EXTENSIONS.contains(&lower.as_str())
        })
        .unwrap_or(false)
}

/// Decoded 16 kHz mono PCM audio ready for VAD and transcription.
#[derive(Debug, Clone)]
pub struct DecodedAudio {
    /// Mono 16 kHz normalized `f32` samples in `[-1.0, 1.0]`.
    pub samples_16k: Vec<f32>,
    /// Original file sample rate before resampling.
    pub source_sample_rate: u32,
    /// Original channel count before downmixing to mono.
    pub source_channels: usize,
    /// Total duration in seconds.
    pub duration_secs: f32,
}

/// Decodes any supported audio/media file completely in pure Rust and resamples it to
/// 16 kHz mono `f32`.
pub fn decode_audio_file_to_16k_mono(path: &Path) -> anyhow::Result<DecodedAudio> {
    let file = File::open(path).with_context(|| format!("opening audio file {}", path.display()))?;
    let mss = MediaSourceStream::new(Box::new(file), Default::default());

    let mut hint = Hint::new();
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        hint.with_extension(ext);
    }

    let probed = symphonia::default::get_probe()
        .format(
            &hint,
            mss,
            &FormatOptions::default(),
            &MetadataOptions::default(),
        )
        .with_context(|| format!("unsupported or unreadable audio format: {}", path.display()))?;

    let mut format = probed.format;
    let mut selected = None;
    let mut last_codec_err: Option<SymphoniaError> = None;
    for t in format
        .tracks()
        .iter()
        .filter(|t| t.codec_params.codec != CODEC_TYPE_NULL)
    {
        match symphonia::default::get_codecs().make(&t.codec_params, &DecoderOptions::default()) {
            Ok(dec) => {
                selected = Some((t.id, t.codec_params.clone(), dec));
                break;
            }
            Err(err) => {
                last_codec_err = Some(err);
            }
        }
    }
    let (track_id, codec_params, mut decoder) = match selected {
        Some(sel) => sel,
        None => {
            if let Some(err) = last_codec_err {
                return Err(err)
                    .with_context(|| format!("unsupported audio codec in {}", path.display()));
            }
            bail!("no playable audio track found in {}", path.display());
        }
    };
    let mut source_sample_rate = codec_params.sample_rate.unwrap_or(TARGET_SAMPLE_RATE);
    let mut source_channels = codec_params.channels.map(|c| c.count()).unwrap_or(1);

    let mut mono_raw: Vec<f32> = Vec::new();

    loop {
        let packet = match format.next_packet() {
            Ok(pkt) => pkt,
            Err(SymphoniaError::IoError(err))
                if err.kind() == std::io::ErrorKind::UnexpectedEof =>
            {
                break;
            }
            Err(SymphoniaError::ResetRequired) => {
                decoder.reset();
                continue;
            }
            Err(err) => {
                if !mono_raw.is_empty() {
                    tracing::warn!("audio decode ended early on {}: {err}", path.display());
                    break;
                }
                return Err(err).with_context(|| format!("reading packet from {}", path.display()));
            }
        };

        if packet.track_id() != track_id {
            continue;
        }

        let decoded = match decoder.decode(&packet) {
            Ok(buf) => buf,
            Err(SymphoniaError::DecodeError(msg)) => {
                tracing::debug!("skipping corrupt audio frame in {}: {msg}", path.display());
                continue;
            }
            Err(SymphoniaError::IoError(err))
                if err.kind() == std::io::ErrorKind::UnexpectedEof =>
            {
                break;
            }
            Err(err) => {
                return Err(err).with_context(|| format!("decoding frame in {}", path.display()));
            }
        };

        let spec = *decoded.spec();
        source_sample_rate = spec.rate;
        source_channels = spec.channels.count().max(1);
        if !(4_000..=384_000).contains(&source_sample_rate) {
            bail!(
                "audio file {} has unsupported sample rate {} Hz",
                path.display(),
                source_sample_rate
            );
        }
        append_downmixed_mono(&decoded, &mut mono_raw);
        // Guard against compressed silence/audio bombs exhausting RAM (cap at 6 hours of audio).
        const MAX_DECODED_AUDIO_SECS: usize = 6 * 3600;
        let max_raw_samples = (source_sample_rate as usize).saturating_mul(MAX_DECODED_AUDIO_SECS);
        let max_target_samples = (TARGET_SAMPLE_RATE as usize).saturating_mul(MAX_DECODED_AUDIO_SECS);
        let projected_target = ((mono_raw.len() as u128)
            .saturating_mul(u128::from(TARGET_SAMPLE_RATE))
            / u128::from(source_sample_rate)) as usize;
        if mono_raw.len() > max_raw_samples || projected_target > max_target_samples {
            bail!(
                "audio file {} exceeds the 6-hour safety decoding limit",
                path.display()
            );
        }
    }

    if mono_raw.is_empty() {
        bail!("audio file {} contained no decodable samples", path.display());
    }

    let samples_16k = resample_mono_f32(&mono_raw, source_sample_rate, TARGET_SAMPLE_RATE)?;
    let duration_secs = samples_16k.len() as f32 / TARGET_SAMPLE_RATE as f32;

    Ok(DecodedAudio {
        samples_16k,
        source_sample_rate,
        source_channels,
        duration_secs,
    })
}

/// Resamples a mono `f32` PCM buffer from `from_rate` to `to_rate`.
pub fn resample_mono_f32(
    input: &[f32],
    from_rate: u32,
    to_rate: u32,
) -> anyhow::Result<Vec<f32>> {
    if input.is_empty() || from_rate == to_rate || from_rate == 0 || to_rate == 0 {
        return Ok(input.to_vec());
    }

    // For very short live buffers (< ~1024 samples) or extreme/coprime sample-rate ratios
    // (where `FftFixedIn` would allocate huge FFT buffers), fall back to linear interpolation.
    let rate_gcd = gcd_u32(from_rate, to_rate).max(1);
    let min_chunk = (from_rate / rate_gcd) as usize;
    if input.len() < 1024 || from_rate > 384_000 || min_chunk > 4096 {
        return Ok(resample_linear(input, from_rate, to_rate));
    }

    let sanitized: Option<Vec<f32>> = if input.iter().any(|v| !v.is_finite()) {
        Some(
            input
                .iter()
                .map(|&v| if v.is_finite() { v.clamp(-1.0, 1.0) } else { 0.0 })
                .collect(),
        )
    } else {
        None
    };
    let input = sanitized.as_deref().unwrap_or(input);

    let chunk_size = 1024usize;
    let mut resampler = FftFixedIn::<f32>::new(
        from_rate as usize,
        to_rate as usize,
        chunk_size,
        2,
        1,
    )
    .context("initializing rubato FFT resampler")?;

    let target_len = ((input.len() as f64) * (to_rate as f64) / (from_rate as f64)).round() as usize;
    let delay = resampler.output_delay();
    let mut out = Vec::with_capacity(delay + target_len + 256);

    let mut pos = 0usize;
    while pos + chunk_size <= input.len() {
        let wave = [&input[pos..pos + chunk_size]];
        let processed = resampler
            .process(&wave, None)
            .context("resampling audio chunk")?;
        if let Some(ch) = processed.first() {
            out.extend_from_slice(ch);
        }
        pos += chunk_size;
    }

    if pos < input.len() {
        let mut tail = vec![0.0f32; chunk_size];
        let rem = input.len() - pos;
        tail[..rem].copy_from_slice(&input[pos..]);
        let wave = [&tail[..]];
        let processed = resampler
            .process(&wave, None)
            .context("resampling final audio chunk")?;
        if let Some(ch) = processed.first() {
            out.extend_from_slice(ch);
        }
    }

    let zeros = vec![0.0f32; chunk_size];
    let max_empty_runs = (min_chunk / chunk_size) + 4;
    let mut empty_runs = 0usize;
    while out.len() < delay + target_len {
        let wave = [&zeros[..]];
        let processed = resampler
            .process(&wave, None)
            .context("flushing resampler delay tail")?;
        let Some(ch) = processed.first() else {
            break;
        };
        if ch.is_empty() {
            empty_runs += 1;
            if empty_runs > max_empty_runs {
                break;
            }
            continue;
        }
        empty_runs = 0;
        out.extend_from_slice(ch);
    }

    let start = delay.min(out.len());
    let end = (delay + target_len).min(out.len());
    Ok(out[start..end].to_vec())
}

fn gcd_u32(mut a: u32, mut b: u32) -> u32 {
    while b != 0 {
        let t = a % b;
        a = b;
        b = t;
    }
    a
}

/// Fast zero-latency linear resampler for one-shot buffers.
pub fn resample_linear(input: &[f32], from_rate: u32, to_rate: u32) -> Vec<f32> {
    if input.is_empty() || from_rate == to_rate || from_rate == 0 || to_rate == 0 {
        return input.to_vec();
    }
    let ratio = from_rate as f64 / to_rate as f64;
    let out_len = ((input.len() as f64) / ratio).round().max(1.0) as usize;
    let mut out = Vec::with_capacity(out_len);
    for i in 0..out_len {
        let src_pos = i as f64 * ratio;
        let idx = src_pos.floor() as usize;
        let frac = (src_pos - idx as f64) as f32;
        let a = input.get(idx).copied().unwrap_or(0.0);
        let b = input.get(idx + 1).copied().unwrap_or(a);
        out.push(a + (b - a) * frac);
    }
    out
}

/// Lightweight stateful linear resampler with an integrated 2nd-order Butterworth anti-aliasing
/// low-pass filter for real-time audio capture callbacks.
///
/// Carries filter state, fractional source sample phase, and the last boundary sample across
/// callbacks so arbitrary callback sizes (e.g., 256 or 512 frames at 48 kHz → 16 kHz) incur zero
/// cumulative sample-rate drift, zero boundary clicks, and suppress out-of-band aliasing above
/// the target Nyquist frequency with minimal CPU overhead.
#[derive(Debug, Clone)]
pub struct StreamingLinearResampler {
    from_rate: u32,
    to_rate: u32,
    step: f64,
    phase: f64,
    prev_sample: f32,
    lpf: Option<BiquadLowPass>,
}

/// Minimal Direct Form II Transposed 2nd-order Butterworth low-pass biquad (4 `f64` state vars,
/// zero heap allocations) used before decimation when `from_rate > to_rate`.
#[derive(Debug, Clone)]
struct BiquadLowPass {
    b0: f64,
    b1: f64,
    b2: f64,
    a1: f64,
    a2: f64,
    z1: f64,
    z2: f64,
}

impl BiquadLowPass {
    fn butterworth(sample_rate: u32, cutoff_hz: f64) -> Self {
        let fs = sample_rate as f64;
        let fc = cutoff_hz.clamp(100.0, fs * 0.49);
        let omega = std::f64::consts::TAU * fc / fs;
        let cos_w = omega.cos();
        let sin_w = omega.sin();
        let q = std::f64::consts::FRAC_1_SQRT_2;
        let alpha = sin_w / (2.0 * q);
        let a0 = 1.0 + alpha;
        Self {
            b0: ((1.0 - cos_w) * 0.5) / a0,
            b1: (1.0 - cos_w) / a0,
            b2: ((1.0 - cos_w) * 0.5) / a0,
            a1: (-2.0 * cos_w) / a0,
            a2: (1.0 - alpha) / a0,
            z1: 0.0,
            z2: 0.0,
        }
    }

    #[inline]
    fn tick(&mut self, x: f32) -> f32 {
        let x = if x.is_finite() { f64::from(x) } else { 0.0 };
        let y = self.b0 * x + self.z1;
        self.z1 = self.b1 * x - self.a1 * y + self.z2;
        self.z2 = self.b2 * x - self.a2 * y;
        (y as f32).clamp(-1.0, 1.0)
    }
}

impl StreamingLinearResampler {
    pub fn new(from_rate: u32, to_rate: u32) -> Self {
        let step = if from_rate > 0 && to_rate > 0 {
            from_rate as f64 / to_rate as f64
        } else {
            1.0
        };
        let lpf = (from_rate > to_rate && to_rate > 0)
            .then(|| BiquadLowPass::butterworth(from_rate, to_rate as f64 * 0.45));
        Self {
            from_rate,
            to_rate,
            step,
            phase: 0.0,
            prev_sample: 0.0,
            lpf,
        }
    }

    /// Resamples the next contiguous mono chunk, preserving filter and fractional phase across calls.
    pub fn process(&mut self, input: &[f32]) -> Vec<f32> {
        if input.is_empty() {
            return Vec::new();
        }
        if self.from_rate == self.to_rate || self.from_rate == 0 || self.to_rate == 0 {
            self.prev_sample = *input.last().unwrap();
            return input.to_vec();
        }

        let filtered_buf: Option<Vec<f32>> = self.lpf.as_mut().map(|lpf| {
            input.iter().map(|&s| lpf.tick(s)).collect()
        });
        let src: &[f32] = filtered_buf.as_deref().unwrap_or(input);

        let len = src.len();
        let max_pos = (len - 1) as f64;
        let est_cap = ((len as f64 / self.step).ceil() as usize).saturating_add(2);
        let mut out = Vec::with_capacity(est_cap);

        while self.phase <= max_pos {
            let sample = if self.phase < 0.0 {
                let frac = (self.phase + 1.0) as f32;
                let a = self.prev_sample;
                let b = src[0];
                a + (b - a) * frac
            } else {
                let idx = self.phase.floor() as usize;
                let frac = (self.phase - idx as f64) as f32;
                let a = src[idx];
                let b = src.get(idx + 1).copied().unwrap_or(a);
                a + (b - a) * frac
            };
            out.push(sample);
            self.phase += self.step;
        }

        self.phase -= len as f64;
        self.prev_sample = src[len - 1];
        out
    }
}

/// Decoded 16 kHz dual-channel stereo PCM audio (Left = `You` / mic, Right = `Other` / system).
#[derive(Debug, Clone)]
pub struct DecodedStereoAudio {
    pub left_16k: Vec<f32>,
    pub right_16k: Vec<f32>,
    pub duration_secs: f32,
}

/// Decodes a 2-channel WAV file into separate Left (`You`) and Right (`Other`) 16 kHz mono
/// tracks so re-transcription preserves dual-channel speaker attribution. Returns `Ok(None)`
/// for mono or non-WAV files.
pub fn decode_wav_stereo_16k(path: &Path) -> anyhow::Result<Option<DecodedStereoAudio>> {
    let is_wav = path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("wav"));
    if !is_wav {
        return Ok(None);
    }
    let Ok(mut reader) = hound::WavReader::open(path) else {
        return Ok(None);
    };
    let spec = reader.spec();
    if spec.channels != 2 {
        return Ok(None);
    }
    if !(4_000..=384_000).contains(&spec.sample_rate) {
        bail!(
            "stereo WAV file {} has unsupported sample rate {} Hz",
            path.display(),
            spec.sample_rate
        );
    }
    const MAX_DECODED_AUDIO_SECS: usize = 6 * 3600;
    let max_channel_samples = (spec.sample_rate as usize).saturating_mul(MAX_DECODED_AUDIO_SECS);
    let mut left_raw = Vec::new();
    let mut right_raw = Vec::new();
    match (spec.sample_format, spec.bits_per_sample) {
        (hound::SampleFormat::Int, 16) => {
            let mut is_left = true;
            for sample in reader.samples::<i16>() {
                let s = sample.context("reading stereo i16 WAV sample")? as f32 / 32768.0;
                if is_left {
                    left_raw.push(s);
                    if left_raw.len() > max_channel_samples {
                        bail!(
                            "stereo WAV file {} exceeds the 6-hour safety decoding limit",
                            path.display()
                        );
                    }
                } else {
                    right_raw.push(s);
                }
                is_left = !is_left;
            }
        }
        (hound::SampleFormat::Int, 24 | 32) => {
            let denom = (1i64 << (spec.bits_per_sample - 1)) as f32;
            let mut is_left = true;
            for sample in reader.samples::<i32>() {
                let s = sample.context("reading stereo i32 WAV sample")? as f32 / denom;
                if is_left {
                    left_raw.push(s);
                    if left_raw.len() > max_channel_samples {
                        bail!(
                            "stereo WAV file {} exceeds the 6-hour safety decoding limit",
                            path.display()
                        );
                    }
                } else {
                    right_raw.push(s);
                }
                is_left = !is_left;
            }
        }
        (hound::SampleFormat::Float, 32) => {
            let mut is_left = true;
            for sample in reader.samples::<f32>() {
                let raw_s = sample.context("reading stereo f32 WAV sample")?;
                let s = if raw_s.is_finite() {
                    raw_s.clamp(-1.0, 1.0)
                } else {
                    0.0
                };
                if is_left {
                    left_raw.push(s);
                    if left_raw.len() > max_channel_samples {
                        bail!(
                            "stereo WAV file {} exceeds the 6-hour safety decoding limit",
                            path.display()
                        );
                    }
                } else {
                    right_raw.push(s);
                }
                is_left = !is_left;
            }
        }
        _ => return Ok(None),
    }
    if left_raw.is_empty() && right_raw.is_empty() {
        return Ok(None);
    }
    let left_16k = resample_mono_f32(&left_raw, spec.sample_rate, TARGET_SAMPLE_RATE)?;
    let right_16k = resample_mono_f32(&right_raw, spec.sample_rate, TARGET_SAMPLE_RATE)?;
    let frames = left_16k.len().max(right_16k.len());
    let duration_secs = frames as f32 / TARGET_SAMPLE_RATE as f32;
    Ok(Some(DecodedStereoAudio {
        left_16k,
        right_16k,
        duration_secs,
    }))
}

/// Crash-safe incremental 16 kHz 16-bit PCM WAV writer supporting both mono (`channels = 1`)
/// and dual-channel stereo (`channels = 2`, Left = `You` / mic, Right = `Other` / system audio).
///
/// Flushes audio incrementally to disk so long meetings keep bounded RAM and retain playable audio
/// even if the app quits unexpectedly.
pub struct StreamingWavWriter {
    writer: hound::WavWriter<BufWriter<File>>,
    stereo: bool,
    left_queue: VecDeque<f32>,
    right_queue: VecDeque<f32>,
    frames_since_flush: usize,
}

impl StreamingWavWriter {
    /// Creates a new incremental 16 kHz 16-bit WAV file at `path`.
    pub fn create(path: &Path, stereo: bool) -> anyhow::Result<Self> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating {}", parent.display()))?;
        }
        let spec = hound::WavSpec {
            channels: if stereo { 2 } else { 1 },
            sample_rate: TARGET_SAMPLE_RATE,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let writer = hound::WavWriter::create(path, spec)
            .with_context(|| format!("creating streaming WAV {}", path.display()))?;
        Ok(Self {
            writer,
            stereo,
            left_queue: VecDeque::with_capacity(4096),
            right_queue: VecDeque::with_capacity(4096),
            frames_since_flush: 0,
        })
    }

    /// Appends 16 kHz mono samples (`is_left = true` for Mic/`You`, `false` for System/`Other`).
    pub fn push_channel(&mut self, is_left: bool, samples: &[f32]) -> anyhow::Result<()> {
        if samples.is_empty() {
            return Ok(());
        }
        if !self.stereo {
            for &s in samples {
                let clamped = s.clamp(-1.0, 1.0);
                self.writer.write_sample((clamped * i16::MAX as f32) as i16)?;
            }
            self.frames_since_flush += samples.len();
            if self.frames_since_flush >= TARGET_SAMPLE_RATE as usize * 2 {
                self.writer.flush()?;
                self.frames_since_flush = 0;
            }
            return Ok(());
        }

        if is_left {
            self.left_queue.extend(samples.iter().copied());
        } else {
            self.right_queue.extend(samples.iter().copied());
        }

        // Flush paired stereo frames whenever both channels have data.
        let paired = self.left_queue.len().min(self.right_queue.len());
        for _ in 0..paired {
            let l = self.left_queue.pop_front().unwrap_or(0.0).clamp(-1.0, 1.0);
            let r = self.right_queue.pop_front().unwrap_or(0.0).clamp(-1.0, 1.0);
            self.writer.write_sample((l * i16::MAX as f32) as i16)?;
            self.writer.write_sample((r * i16::MAX as f32) as i16)?;
        }
        self.frames_since_flush += paired;

        // If one channel stalls (e.g. silent system tap), cap skew to 0.5s by zero-padding the
        // missing channel so RAM stays bounded and timestamps stay aligned.
        const MAX_SKEW_SAMPLES: usize = (TARGET_SAMPLE_RATE as usize) / 2;
        while self.left_queue.len() > MAX_SKEW_SAMPLES && self.right_queue.is_empty() {
            let l = self.left_queue.pop_front().unwrap_or(0.0).clamp(-1.0, 1.0);
            self.writer.write_sample((l * i16::MAX as f32) as i16)?;
            self.writer.write_sample(0i16)?;
            self.frames_since_flush += 1;
        }
        while self.right_queue.len() > MAX_SKEW_SAMPLES && self.left_queue.is_empty() {
            let r = self.right_queue.pop_front().unwrap_or(0.0).clamp(-1.0, 1.0);
            self.writer.write_sample(0i16)?;
            self.writer.write_sample((r * i16::MAX as f32) as i16)?;
            self.frames_since_flush += 1;
        }

        if self.frames_since_flush >= TARGET_SAMPLE_RATE as usize * 2 {
            self.writer.flush()?;
            self.frames_since_flush = 0;
        }
        Ok(())
    }

    /// Flushes any trailing buffered samples and finalizes the WAV header cleanly.
    pub fn finalize(mut self) -> anyhow::Result<()> {
        if self.stereo {
            let tail = self.left_queue.len().max(self.right_queue.len());
            for _ in 0..tail {
                let l = self.left_queue.pop_front().unwrap_or(0.0).clamp(-1.0, 1.0);
                let r = self.right_queue.pop_front().unwrap_or(0.0).clamp(-1.0, 1.0);
                self.writer.write_sample((l * i16::MAX as f32) as i16)?;
                self.writer.write_sample((r * i16::MAX as f32) as i16)?;
            }
        }
        self.writer.finalize()?;
        Ok(())
    }
}

/// Writes 16 kHz mono `f32` PCM samples to a 16-bit PCM WAV file.
pub fn write_wav_16k_mono(path: &Path, samples: &[f32]) -> anyhow::Result<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating {}", parent.display()))?;
    }
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: TARGET_SAMPLE_RATE,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut writer = hound::WavWriter::create(path, spec)
        .with_context(|| format!("creating WAV file {}", path.display()))?;
    for &s in samples {
        let clamped = s.clamp(-1.0, 1.0);
        writer.write_sample((clamped * i16::MAX as f32) as i16)?;
    }
    writer.finalize()?;
    Ok(())
}

/// Downmixes any interleaved multi-channel `f32` slice into mono `f32`.
pub fn downmix_interleaved_to_mono(samples: &[f32], channels: usize) -> Vec<f32> {
    if channels <= 1 {
        return samples.to_vec();
    }
    let frames = samples.len() / channels;
    let inv = 1.0 / channels as f32;
    let mut out = Vec::with_capacity(frames);
    for frame in samples.chunks_exact(channels) {
        let sum: f32 = frame.iter().copied().sum();
        out.push(sum * inv);
    }
    out
}

fn append_downmixed_mono(buf: &AudioBufferRef<'_>, out: &mut Vec<f32>) {
    match buf {
        AudioBufferRef::F32(b) => mix_planes(b.frames(), b.spec().channels.count(), out, |ch, i| {
            b.chan(ch)[i]
        }),
        AudioBufferRef::F64(b) => mix_planes(b.frames(), b.spec().channels.count(), out, |ch, i| {
            b.chan(ch)[i] as f32
        }),
        AudioBufferRef::S16(b) => mix_planes(b.frames(), b.spec().channels.count(), out, |ch, i| {
            b.chan(ch)[i] as f32 / 32768.0
        }),
        AudioBufferRef::S24(b) => mix_planes(b.frames(), b.spec().channels.count(), out, |ch, i| {
            b.chan(ch)[i].inner() as f32 / 8_388_608.0
        }),
        AudioBufferRef::S32(b) => mix_planes(b.frames(), b.spec().channels.count(), out, |ch, i| {
            b.chan(ch)[i] as f32 / 2_147_483_648.0
        }),
        AudioBufferRef::S8(b) => mix_planes(b.frames(), b.spec().channels.count(), out, |ch, i| {
            b.chan(ch)[i] as f32 / 128.0
        }),
        AudioBufferRef::U8(b) => mix_planes(b.frames(), b.spec().channels.count(), out, |ch, i| {
            (b.chan(ch)[i] as f32 - 128.0) / 128.0
        }),
        AudioBufferRef::U16(b) => mix_planes(b.frames(), b.spec().channels.count(), out, |ch, i| {
            (b.chan(ch)[i] as f32 - 32768.0) / 32768.0
        }),
        AudioBufferRef::U24(b) => mix_planes(b.frames(), b.spec().channels.count(), out, |ch, i| {
            (b.chan(ch)[i].inner() as f32 - 8_388_608.0) / 8_388_608.0
        }),
        AudioBufferRef::U32(b) => mix_planes(b.frames(), b.spec().channels.count(), out, |ch, i| {
            (b.chan(ch)[i] as f32 - 2_147_483_648.0) / 2_147_483_648.0
        }),
    }
}

fn mix_planes(
    frames: usize,
    channels: usize,
    out: &mut Vec<f32>,
    sample_at: impl Fn(usize, usize) -> f32,
) {
    if frames == 0 || channels == 0 {
        return;
    }
    let inv = 1.0 / channels as f32;
    out.reserve(frames);
    for i in 0..frames {
        let mut sum = 0.0f32;
        for ch in 0..channels {
            let v = sample_at(ch, i);
            if v.is_finite() {
                sum += v;
            }
        }
        let mixed = sum * inv;
        out.push(if mixed.is_finite() {
            mixed.clamp(-1.0, 1.0)
        } else {
            0.0
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_and_resamples_stereo_48k_wav_to_16k_mono() {
        let dir = std::env::temp_dir().join(format!("superviser-speech-decode-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let wav_path = dir.join("tone_48k_stereo.wav");

        let spec = hound::WavSpec {
            channels: 2,
            sample_rate: 48_000,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let mut writer = hound::WavWriter::create(&wav_path, spec).unwrap();
        for i in 0..48_000 {
            let t = i as f32 / 48_000.0;
            let sample = ((t * 440.0 * std::f32::consts::TAU).sin() * 0.5 * i16::MAX as f32) as i16;
            writer.write_sample(sample).unwrap();
            writer.write_sample(sample).unwrap();
        }
        writer.finalize().unwrap();

        let decoded = decode_audio_file_to_16k_mono(&wav_path).unwrap();
        assert_eq!(decoded.source_sample_rate, 48_000);
        assert_eq!(decoded.source_channels, 2);
        assert!(
            (decoded.duration_secs - 1.0).abs() < 0.08,
            "expected ~1.0s duration, got {}",
            decoded.duration_secs
        );
        assert!(decoded.samples_16k.len() >= 15_000 && decoded.samples_16k.len() <= 17_000);
        let peak = decoded
            .samples_16k
            .iter()
            .fold(0.0f32, |m, &s| m.max(s.abs()));
        assert!(peak > 0.25 && peak <= 1.0, "unexpected peak amplitude: {peak}");

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn recognizes_audio_extensions() {
        assert!(is_supported_audio_file(Path::new("meeting.m4a")));
        assert!(is_supported_audio_file(Path::new("call.MP3")));
        assert!(is_supported_audio_file(Path::new("recording.wav")));
        assert!(!is_supported_audio_file(Path::new("notes.md")));
        assert!(!is_supported_audio_file(Path::new("main.rs")));
    }

    #[test]
    fn resample_mono_f32_preserves_length_for_44100_and_exact_chunk_multiples() {
        let samples_44k: Vec<f32> = (0..44_100)
            .map(|i| (i as f32 / 44_100.0 * 440.0 * std::f32::consts::TAU).sin() * 0.5)
            .collect();
        let out_16k = resample_mono_f32(&samples_44k, 44_100, 16_000).unwrap();
        assert_eq!(out_16k.len(), 16_000);

        let exact_chunks: Vec<f32> = (0..4096).map(|i| ((i % 32) as f32) / 32.0).collect();
        let out_exact = resample_mono_f32(&exact_chunks, 48_000, 16_000).unwrap();
        assert_eq!(out_exact.len(), ((4096.0_f64 * 16_000.0) / 48_000.0).round() as usize);
    }

    #[test]
    fn mix_planes_handles_zero_channels_without_panicking() {
        let mut out = Vec::new();
        mix_planes(16, 0, &mut out, |_, _| panic!("should not be called for 0 channels"));
        assert!(out.is_empty());
    }

    #[test]
    fn streaming_linear_resampler_has_zero_drift_across_chunk_sizes() {
        // 1 hour equivalent of 48 kHz -> 16 kHz in 512-frame callbacks vs 256-frame callbacks.
        // 300 chunks * 512 = 153,600 input frames => exact 51,200 output frames.
        let mut r512 = StreamingLinearResampler::new(48_000, 16_000);
        let mut r256 = StreamingLinearResampler::new(48_000, 16_000);
        let total_in = 512 * 300;
        let signal: Vec<f32> = (0..total_in)
            .map(|i| (i as f32 / 48_000.0 * 440.0 * std::f32::consts::TAU).sin())
            .collect();

        let mut out512 = Vec::new();
        for chunk in signal.chunks(512) {
            out512.extend(r512.process(chunk));
        }
        let mut out256 = Vec::new();
        for chunk in signal.chunks(256) {
            out256.extend(r256.process(chunk));
        }
        assert_eq!(out512.len(), 51_200);
        assert_eq!(out256.len(), 51_200);
        for (a, b) in out512.iter().zip(out256.iter()) {
            assert!((a - b).abs() < 1e-6, "chunking changed sample output: {a} vs {b}");
        }

        // Fractional ratio (44.1 kHz -> 16 kHz) in 441-frame chunks stays within 1 sample of exact.
        let mut r44 = StreamingLinearResampler::new(44_100, 16_000);
        let sig44: Vec<f32> = (0..44_100).map(|i| (i as f32) / 44_100.0).collect();
        let mut out44 = Vec::new();
        for chunk in sig44.chunks(441) {
            out44.extend(r44.process(chunk));
        }
        assert!(
            (out44.len() as isize - 16_000).abs() <= 1,
            "unexpected 44.1k->16k length: {}",
            out44.len()
        );
    }
}
