//! Subtle pure-Rust synthesized audio chimes ("earcons") for hands-free Voice Live mode.
//!
//! Zero external sound files or subprocesses: generates gentle sine + soft-harmonic notes with
//! smooth attack/decay envelopes and plays them asynchronously via `cpal` on a tiny detached
//! thread so UI rendering and meeting audio playback are never interrupted.

use std::f32::consts::TAU;
use std::sync::mpsc;
use std::sync::OnceLock;
use std::time::Duration;

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};

/// Distinct subtle acoustic cues for the Voice Live lifecycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChimeKind {
    /// Soft rising two-note interval (C5 → G5) indicating the mic is live.
    ListeningStarted,
    /// Brief crisp confirmation blip (A5) when a directed voice command is accepted.
    HeardActing,
    /// Soft inquisitive rising interval (D5 → E5) when Smart Listen is unsure if speech was for the assistant.
    Uncertain,
    /// Warm resolved chord shimmer (G5 → C6) when a voice-triggered action completes.
    Done,
    /// Gentle descending two-note close (G5 → C5) when Voice Live stops.
    ListeningStopped,
}

struct ToneNote {
    start_secs: f32,
    duration_secs: f32,
    freq_hz: f32,
    gain: f32,
}

impl ChimeKind {
    fn notes(self) -> &'static [ToneNote] {
        match self {
            Self::ListeningStarted => &[
                ToneNote { start_secs: 0.00, duration_secs: 0.11, freq_hz: 523.25, gain: 0.11 }, // C5
                ToneNote { start_secs: 0.07, duration_secs: 0.15, freq_hz: 783.99, gain: 0.12 }, // G5
            ],
            Self::HeardActing => &[
                ToneNote { start_secs: 0.00, duration_secs: 0.085, freq_hz: 880.0, gain: 0.09 }, // A5
            ],
            Self::Uncertain => &[
                ToneNote { start_secs: 0.00, duration_secs: 0.085, freq_hz: 587.33, gain: 0.085 }, // D5
                ToneNote { start_secs: 0.075, duration_secs: 0.115, freq_hz: 659.25, gain: 0.09 }, // E5 (inquisitive lift)
            ],
            Self::Done => &[
                ToneNote { start_secs: 0.00, duration_secs: 0.11, freq_hz: 783.99, gain: 0.09 },  // G5
                ToneNote { start_secs: 0.06, duration_secs: 0.18, freq_hz: 1046.50, gain: 0.10 }, // C6
            ],
            Self::ListeningStopped => &[
                ToneNote { start_secs: 0.00, duration_secs: 0.09, freq_hz: 783.99, gain: 0.09 }, // G5
                ToneNote { start_secs: 0.06, duration_secs: 0.13, freq_hz: 523.25, gain: 0.09 }, // C5
            ],
        }
    }
}

/// Synthesizes mono `f32` samples in `-1.0..=1.0` at `sample_rate` Hz for `kind`.
pub fn synthesize_chime(kind: ChimeKind, sample_rate: u32) -> Vec<f32> {
    let sr = sample_rate.max(8_000) as f32;
    let notes = kind.notes();
    let total_secs = notes
        .iter()
        .map(|n| n.start_secs + n.duration_secs)
        .fold(0.0f32, f32::max)
        + 0.03;
    let len = (total_secs * sr).ceil() as usize;
    let mut out = vec![0.0f32; len];

    for note in notes {
        let start_idx = (note.start_secs * sr) as usize;
        let note_len = (note.duration_secs * sr).max(1.0) as usize;
        let attack = (0.008 * sr).max(1.0);
        for i in 0..note_len {
            let idx = start_idx + i;
            if idx >= out.len() {
                break;
            }
            let t = i as f32 / sr;
            let prog = i as f32 / note_len as f32;
            let env_in = (i as f32 / attack).min(1.0);
            let env_out = (-5.2 * prog).exp() * (1.0 - prog).sqrt().max(0.0);
            let env = env_in * env_out;
            // Warm fundamental + very gentle octave harmonic
            let fundamental = (TAU * note.freq_hz * t).sin();
            let harmonic = 0.18 * (TAU * note.freq_hz * 2.0 * t).sin();
            out[idx] = (out[idx] + (fundamental + harmonic) * note.gain * env).clamp(-0.9, 0.9);
        }
    }
    out
}

static CHIME_TX: OnceLock<mpsc::Sender<ChimeKind>> = OnceLock::new();

/// Plays a subtle non-blocking acoustic chime on the default audio output device.
/// Failures (e.g., headless environments without audio hardware) are silently ignored.
pub fn play_chime(kind: ChimeKind) {
    let tx = CHIME_TX.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<ChimeKind>();
        let _ = std::thread::Builder::new()
            .name("superviser-chimes".into())
            .spawn(move || chime_worker(rx));
        tx
    });
    let _ = tx.send(kind);
}

fn chime_worker(rx: mpsc::Receiver<ChimeKind>) {
    while let Ok(mut kind) = rx.recv() {
        // Coalesce bursty back-to-back cues so rapid start/stop plays only the latest cue.
        while let Ok(newer) = rx.try_recv() {
            kind = newer;
        }
        let _ = play_chime_blocking(kind);
    }
}

fn play_chime_blocking(kind: ChimeKind) -> anyhow::Result<()> {
    let host = cpal::default_host();
    let Some(device) = host.default_output_device() else {
        return Ok(());
    };
    let supported = device.default_output_config()?;
    let sample_rate = supported.sample_rate();
    let channels = supported.channels().max(1) as usize;
    let sample_format = supported.sample_format();
    let config: cpal::StreamConfig = supported.into();

    let samples = synthesize_chime(kind, sample_rate);
    let duration_ms = ((samples.len() as f64 / sample_rate as f64) * 1000.0).ceil() as u64;
    let mut cursor = 0usize;
    let next_sample = move || -> f32 {
        if cursor < samples.len() {
            let s = samples[cursor];
            cursor += 1;
            s
        } else {
            0.0
        }
    };
    let err_fn = |err| tracing::debug!("chime audio stream error: {err}");

    let stream = match sample_format {
        cpal::SampleFormat::F32 => {
            let mut next = next_sample;
            device.build_output_stream(
                config,
                move |data: &mut [f32], _| {
                    for frame in data.chunks_mut(channels) {
                        let s = next();
                        for ch in frame.iter_mut() {
                            *ch = s;
                        }
                    }
                },
                err_fn,
                None,
            )?
        }
        cpal::SampleFormat::I16 => {
            let mut next = next_sample;
            device.build_output_stream(
                config,
                move |data: &mut [i16], _| {
                    for frame in data.chunks_mut(channels) {
                        let s = (next().clamp(-1.0, 1.0) * i16::MAX as f32) as i16;
                        for ch in frame.iter_mut() {
                            *ch = s;
                        }
                    }
                },
                err_fn,
                None,
            )?
        }
        cpal::SampleFormat::U16 => {
            let mut next = next_sample;
            device.build_output_stream(
                config,
                move |data: &mut [u16], _| {
                    for frame in data.chunks_mut(channels) {
                        let s = (((next().clamp(-1.0, 1.0) + 1.0) * 0.5) * u16::MAX as f32) as u16;
                        for ch in frame.iter_mut() {
                            *ch = s;
                        }
                    }
                },
                err_fn,
                None,
            )?
        }
        cpal::SampleFormat::I32 => {
            let mut next = next_sample;
            device.build_output_stream(
                config,
                move |data: &mut [i32], _| {
                    for frame in data.chunks_mut(channels) {
                        let s = (next().clamp(-1.0, 1.0) as f64 * i32::MAX as f64) as i32;
                        for ch in frame.iter_mut() {
                            *ch = s;
                        }
                    }
                },
                err_fn,
                None,
            )?
        }
        cpal::SampleFormat::F64 => {
            let mut next = next_sample;
            device.build_output_stream(
                config,
                move |data: &mut [f64], _| {
                    for frame in data.chunks_mut(channels) {
                        let s = next().clamp(-1.0, 1.0) as f64;
                        for ch in frame.iter_mut() {
                            *ch = s;
                        }
                    }
                },
                err_fn,
                None,
            )?
        }
        _ => return Ok(()),
    };

    stream.play()?;
    std::thread::sleep(Duration::from_millis(duration_ms + 35));
    drop(stream);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn synthesize_chimes_produce_bounded_non_silent_pcm() {
        for kind in [
            ChimeKind::ListeningStarted,
            ChimeKind::HeardActing,
            ChimeKind::Uncertain,
            ChimeKind::Done,
            ChimeKind::ListeningStopped,
        ] {
            let pcm = synthesize_chime(kind, 44_100);
            assert!(pcm.len() > 2_000, "{kind:?} should be at least ~50ms");
            let peak = pcm.iter().map(|s| s.abs()).fold(0.0f32, f32::max);
            assert!(peak > 0.02 && peak <= 0.9, "{kind:?} peak {peak} out of expected gentle range");
            assert!(pcm.iter().all(|s| s.is_finite()));
        }
    }
}
