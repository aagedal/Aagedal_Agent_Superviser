//! Cross-platform pure-Rust audio player (`symphonia` + `cpal`) for inline meeting & transcript
//! playback with instant seeking (zero external binaries, macOS + Linux + Windows).

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};

use anyhow::{Context, bail};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};

use crate::decode::{TARGET_SAMPLE_RATE, decode_audio_file_to_16k_mono};

/// Snapshot of the current inline audio player state (safe to poll from UI `render()`).
#[derive(Debug, Clone, PartialEq)]
pub struct PlaybackState {
    pub path: PathBuf,
    pub playing: bool,
    pub position_secs: f32,
    pub duration_secs: f32,
    /// Normalized playback progress in `0.0..=1.0`.
    pub progress: f32,
    /// Playback speed multiplier (`0.5..=2.5`, default `1.0`).
    pub rate: f32,
}

struct LoadedTrack {
    path: PathBuf,
    /// 16 kHz mono PCM samples.
    samples_16k: Arc<Vec<f32>>,
    duration_secs: f32,
    /// Current playback position in **milliseconds** (lock-free, updated by audio callback).
    pos_ms: Arc<AtomicU64>,
    playing: Arc<AtomicBool>,
}

enum WorkerCmd {
    Play {
        samples_16k: Arc<Vec<f32>>,
        pos_ms: Arc<AtomicU64>,
        playing: Arc<AtomicBool>,
        rate_bits: Arc<AtomicU32>,
        reply: mpsc::Sender<anyhow::Result<()>>,
    },
    Stop,
    StopIfCurrent(u64),
    Shutdown,
}

/// Thread-safe cross-platform inline audio player.
///
/// The underlying `cpal::Stream` lives on a tiny dedicated worker thread (so `AudioPlayer` is
/// `Send + Sync` everywhere) and is only opened while audio is actively playing.
pub struct AudioPlayer {
    track: Mutex<Option<LoadedTrack>>,
    rate_bits: Arc<AtomicU32>,
    cmd_tx: mpsc::Sender<WorkerCmd>,
}

impl Default for AudioPlayer {
    fn default() -> Self {
        Self::new()
    }
}

impl AudioPlayer {
    pub fn new() -> Self {
        let (cmd_tx, cmd_rx) = mpsc::channel::<WorkerCmd>();
        let worker_tx = cmd_tx.clone();
        let _ = std::thread::Builder::new()
            .name("superviser-audio-player".into())
            .spawn(move || playback_worker(cmd_rx, worker_tx));
        Self {
            track: Mutex::new(None),
            rate_bits: Arc::new(AtomicU32::new(1.0f32.to_bits())),
            cmd_tx,
        }
    }

    /// Current playback speed multiplier (`0.5..=2.5`, default `1.0`).
    pub fn playback_rate(&self) -> f32 {
        sanitize_playback_rate(f32::from_bits(self.rate_bits.load(Ordering::Relaxed)))
    }

    /// Updates playback speed multiplier (`0.5..=2.5`) live without restarting the audio stream.
    pub fn set_playback_rate(&self, rate: f32) -> f32 {
        let clamped = sanitize_playback_rate(rate);
        self.rate_bits.store(clamped.to_bits(), Ordering::Relaxed);
        clamped
    }

    /// Returns a lock-free snapshot of the currently loaded track (if any).
    pub fn state(&self) -> Option<PlaybackState> {
        let guard = self.track.lock().unwrap_or_else(|e| e.into_inner());
        let track = guard.as_ref()?;
        let pos_ms = track.pos_ms.load(Ordering::Relaxed);
        let playing = track.playing.load(Ordering::Relaxed);
        let duration_secs = track.duration_secs.max(0.0);
        let position_secs = (pos_ms as f32 / 1000.0).clamp(0.0, duration_secs);
        let progress = if duration_secs > 0.0 {
            (position_secs / duration_secs).clamp(0.0, 1.0)
        } else {
            0.0
        };
        Some(PlaybackState {
            path: track.path.clone(),
            playing,
            position_secs,
            duration_secs,
            progress,
            rate: self.playback_rate(),
        })
    }

    /// Returns `true` if audio is currently playing.
    pub fn is_playing(&self) -> bool {
        let guard = self.track.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .as_ref()
            .map(|t| t.playing.load(Ordering::Relaxed))
            .unwrap_or(false)
    }

    /// Ensures `path` is decoded and loaded, optionally seeks to `start_secs`, and starts
    /// playback. Call from a background thread when loading a new file so decoding doesn't block
    /// the UI thread.
    pub fn play_file(
        &self,
        path: &Path,
        start_secs: Option<f32>,
    ) -> anyhow::Result<PlaybackState> {
        let apply_start = |t: &LoadedTrack| {
            if let Some(secs) = start_secs {
                let clamped_ms = (secs.clamp(0.0, t.duration_secs) * 1000.0) as u64;
                t.pos_ms.store(clamped_ms, Ordering::Relaxed);
            } else {
                // If already at the very end, restart from 0.
                let cur_ms = t.pos_ms.load(Ordering::Relaxed);
                let dur_ms = (t.duration_secs * 1000.0) as u64;
                if dur_ms > 0 && cur_ms + 150 >= dur_ms {
                    t.pos_ms.store(0, Ordering::Relaxed);
                }
            }
            (
                t.samples_16k.clone(),
                t.pos_ms.clone(),
                t.playing.clone(),
                t.duration_secs,
            )
        };

        let loaded = {
            let guard = self.track.lock().unwrap_or_else(|e| e.into_inner());
            guard
                .as_ref()
                .filter(|t| t.path == path)
                .map(apply_start)
        };

        let (samples_16k, pos_ms, playing, duration_secs) = match loaded {
            Some(parts) => parts,
            None => {
                let decoded = decode_audio_file_to_16k_mono(path)?;
                if decoded.samples_16k.is_empty() {
                    bail!("Audio file {} contains no playable audio.", path.display());
                }
                let track = LoadedTrack {
                    path: path.to_path_buf(),
                    samples_16k: Arc::new(decoded.samples_16k),
                    duration_secs: decoded.duration_secs,
                    pos_ms: Arc::new(AtomicU64::new(0)),
                    playing: Arc::new(AtomicBool::new(false)),
                };
                let parts = apply_start(&track);
                {
                    let mut guard = self.track.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(old) = guard.replace(track) {
                        old.playing.store(false, Ordering::Relaxed);
                    }
                    let _ = self.cmd_tx.send(WorkerCmd::Stop);
                }
                parts
            }
        };

        // If already playing this exact track, updating `pos_ms` above already sought seamlessly.
        // Hold `self.track` across the liveness check, `compare_exchange`, and `WorkerCmd::Play`
        // enqueue so a concurrent `stop()` or replacement `play_file()` cannot leave an evicted
        // track playing with no way for the UI to stop it.
        let reply_rx = {
            let guard = self.track.lock().unwrap_or_else(|e| e.into_inner());
            let still_current = guard
                .as_ref()
                .is_some_and(|cur| Arc::ptr_eq(&cur.playing, &playing));
            if !still_current {
                None
            } else if playing
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                let (reply_tx, reply_rx) = mpsc::channel();
                if let Err(err) = self.cmd_tx.send(WorkerCmd::Play {
                    samples_16k,
                    pos_ms: pos_ms.clone(),
                    playing: playing.clone(),
                    rate_bits: self.rate_bits.clone(),
                    reply: reply_tx,
                }) {
                    playing.store(false, Ordering::Relaxed);
                    return Err(anyhow::anyhow!("audio player thread stopped: {err}"));
                }
                Some(reply_rx)
            } else {
                None
            }
        };
        if let Some(reply_rx) = reply_rx {
            match reply_rx.recv() {
                Ok(Ok(())) => {}
                Ok(Err(err)) => {
                    playing.store(false, Ordering::Relaxed);
                    return Err(err);
                }
                Err(err) => {
                    playing.store(false, Ordering::Relaxed);
                    return Err(anyhow::anyhow!("audio player failed to start: {err}"));
                }
            }
        }

        let position_secs = (pos_ms.load(Ordering::Relaxed) as f32 / 1000.0).clamp(0.0, duration_secs);
        Ok(PlaybackState {
            path: path.to_path_buf(),
            playing: playing.load(Ordering::Relaxed),
            position_secs,
            duration_secs,
            progress: if duration_secs > 0.0 {
                (position_secs / duration_secs).clamp(0.0, 1.0)
            } else {
                0.0
            },
            rate: self.playback_rate(),
        })
    }

    /// Toggles play/pause for `path`. If `path` is currently playing, pauses it; otherwise loads
    /// (if needed) and resumes/starts playback.
    pub fn toggle_play_pause(&self, path: &Path) -> anyhow::Result<PlaybackState> {
        let should_pause = {
            let guard = self.track.lock().unwrap_or_else(|e| e.into_inner());
            guard
                .as_ref()
                .is_some_and(|t| t.path == path && t.playing.load(Ordering::Relaxed))
        };
        if should_pause {
            self.pause();
            if let Some(st) = self.state() {
                return Ok(st);
            }
        }
        self.play_file(path, None)
    }

    /// Pauses playback without losing the current position or decoded buffer.
    pub fn pause(&self) {
        let guard = self.track.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(track) = guard.as_ref() {
            track.playing.store(false, Ordering::Relaxed);
        }
        let _ = self.cmd_tx.send(WorkerCmd::Stop);
    }

    /// Stops playback and releases the decoded audio buffer.
    pub fn stop(&self) {
        let mut guard = self.track.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(track) = guard.take() {
            track.playing.store(false, Ordering::Relaxed);
        }
        let _ = self.cmd_tx.send(WorkerCmd::Stop);
    }

    /// Seeks the currently loaded track to `secs` (clamped to track duration).
    pub fn seek_secs(&self, secs: f32) -> Option<PlaybackState> {
        {
            let guard = self.track.lock().unwrap_or_else(|e| e.into_inner());
            let track = guard.as_ref()?;
            let ms = (secs.clamp(0.0, track.duration_secs) * 1000.0) as u64;
            track.pos_ms.store(ms, Ordering::Relaxed);
        }
        self.state()
    }

    /// Shifts playback position by `delta_secs` (e.g. `-10.0` or `+10.0`).
    pub fn seek_relative(&self, delta_secs: f32) -> Option<PlaybackState> {
        let cur = self.state()?;
        self.seek_secs(cur.position_secs + delta_secs)
    }
}

impl Drop for AudioPlayer {
    fn drop(&mut self) {
        if let Some(track) = self.track.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
            track.playing.store(false, Ordering::Relaxed);
        }
        let _ = self.cmd_tx.send(WorkerCmd::Shutdown);
    }
}

fn playback_worker(rx: mpsc::Receiver<WorkerCmd>, self_tx: mpsc::Sender<WorkerCmd>) {
    let mut active_stream: Option<(u64, Arc<AtomicBool>, cpal::Stream)> = None;
    let mut next_gen: u64 = 1;
    while let Ok(cmd) = rx.recv() {
        match cmd {
            WorkerCmd::Shutdown => break,
            WorkerCmd::Stop => {
                if let Some((_, alive, stream)) = active_stream.take() {
                    alive.store(false, Ordering::Relaxed);
                    drop(stream);
                }
            }
            WorkerCmd::StopIfCurrent(stream_gen) => {
                if active_stream.as_ref().is_some_and(|(g, _, _)| *g == stream_gen)
                    && let Some((_, alive, stream)) = active_stream.take()
                {
                    alive.store(false, Ordering::Relaxed);
                    drop(stream);
                }
            }
            WorkerCmd::Play {
                samples_16k,
                pos_ms,
                playing,
                rate_bits,
                reply,
            } => {
                if let Some((_, alive, stream)) = active_stream.take() {
                    alive.store(false, Ordering::Relaxed);
                    drop(stream);
                }
                let stream_gen = next_gen;
                next_gen = next_gen.wrapping_add(1).max(1);
                let alive = Arc::new(AtomicBool::new(true));
                match open_output_stream(
                    samples_16k,
                    pos_ms,
                    playing,
                    rate_bits,
                    alive.clone(),
                    stream_gen,
                    self_tx.clone(),
                ) {
                    Ok(stream) => {
                        active_stream = Some((stream_gen, alive, stream));
                        let _ = reply.send(Ok(()));
                    }
                    Err(e) => {
                        alive.store(false, Ordering::Relaxed);
                        let _ = reply.send(Err(e));
                    }
                }
            }
        }
    }
    if let Some((_, alive, stream)) = active_stream.take() {
        alive.store(false, Ordering::Relaxed);
        drop(stream);
    }
}

fn open_output_stream(
    samples_16k: Arc<Vec<f32>>,
    pos_ms: Arc<AtomicU64>,
    playing: Arc<AtomicBool>,
    rate_bits: Arc<AtomicU32>,
    stream_alive: Arc<AtomicBool>,
    stream_gen: u64,
    eof_tx: mpsc::Sender<WorkerCmd>,
) -> anyhow::Result<cpal::Stream> {
    let host = cpal::default_host();
    let device = host
        .default_output_device()
        .context("No audio output device available")?;
    let supported = device
        .default_output_config()
        .context("Could not query default audio output format")?;
    let sample_format = supported.sample_format();
    let out_rate = supported.sample_rate() as f64;
    let channels = supported.channels() as usize;
    let config: cpal::StreamConfig = supported.into();

    let err_playing = playing.clone();
    let err_alive = stream_alive.clone();
    let err_tx = eof_tx.clone();
    let err_fn = move |err: cpal::Error| {
        tracing::warn!("Audio playback stream error: {err}");
        if err_alive.swap(false, Ordering::Relaxed) {
            err_playing.store(false, Ordering::Relaxed);
            let _ = err_tx.send(WorkerCmd::StopIfCurrent(stream_gen));
        }
    };

    // Track local cursor in fractional 16 kHz samples, resyncing whenever `pos_ms` no longer
    // matches the last value this callback wrote (i.e. it was sought externally).
    let step_per_out_frame = TARGET_SAMPLE_RATE as f64 / out_rate.max(1.0);
    let initial_ms = pos_ms.load(Ordering::Relaxed);
    let mut frac_idx = (initial_ms as f64 / 1000.0) * TARGET_SAMPLE_RATE as f64;
    let mut last_written_ms = initial_ms;

    let mut fill_next_sample = move || -> f32 {
        if !stream_alive.load(Ordering::Relaxed) || !playing.load(Ordering::Relaxed) {
            return 0.0;
        }
        let external_ms = pos_ms.load(Ordering::Relaxed);
        if external_ms != last_written_ms {
            frac_idx = (external_ms as f64 / 1000.0) * TARGET_SAMPLE_RATE as f64;
            last_written_ms = external_ms;
        }

        let len = samples_16k.len();
        let i0 = frac_idx as usize;
        if i0 >= len {
            if stream_alive.swap(false, Ordering::Relaxed) {
                playing.store(false, Ordering::Relaxed);
                pos_ms.store(0, Ordering::Relaxed);
                let _ = eof_tx.send(WorkerCmd::StopIfCurrent(stream_gen));
            }
            last_written_ms = 0;
            return 0.0;
        }
        let frac = (frac_idx - i0 as f64) as f32;
        let s0 = samples_16k[i0];
        let s1 = samples_16k.get(i0 + 1).copied().unwrap_or(s0);
        let sample = s0 + (s1 - s0) * frac;

        let rate = sanitize_playback_rate(f32::from_bits(rate_bits.load(Ordering::Relaxed))) as f64;
        frac_idx += step_per_out_frame * rate;
        let new_ms = ((frac_idx / TARGET_SAMPLE_RATE as f64) * 1000.0) as u64;
        if new_ms != last_written_ms
            && pos_ms
                .compare_exchange(last_written_ms, new_ms, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
        {
            last_written_ms = new_ms;
        }
        sample
    };

    let stream = match sample_format {
        cpal::SampleFormat::F32 => device.build_output_stream(
            config,
            move |data: &mut [f32], _| {
                for frame in data.chunks_mut(channels.max(1)) {
                    let s = fill_next_sample();
                    for ch in frame.iter_mut() {
                        *ch = s;
                    }
                }
            },
            err_fn,
            None,
        )?,
        cpal::SampleFormat::I16 => device.build_output_stream(
            config,
            move |data: &mut [i16], _| {
                for frame in data.chunks_mut(channels.max(1)) {
                    let s = (fill_next_sample().clamp(-1.0, 1.0) * i16::MAX as f32) as i16;
                    for ch in frame.iter_mut() {
                        *ch = s;
                    }
                }
            },
            err_fn,
            None,
        )?,
        cpal::SampleFormat::U16 => device.build_output_stream(
            config,
            move |data: &mut [u16], _| {
                for frame in data.chunks_mut(channels.max(1)) {
                    let s = (((fill_next_sample().clamp(-1.0, 1.0) + 1.0) * 0.5) * u16::MAX as f32)
                        as u16;
                    for ch in frame.iter_mut() {
                        *ch = s;
                    }
                }
            },
            err_fn,
            None,
        )?,
        cpal::SampleFormat::I32 => device.build_output_stream(
            config,
            move |data: &mut [i32], _| {
                for frame in data.chunks_mut(channels.max(1)) {
                    let s = (fill_next_sample().clamp(-1.0, 1.0) as f64 * i32::MAX as f64) as i32;
                    for ch in frame.iter_mut() {
                        *ch = s;
                    }
                }
            },
            err_fn,
            None,
        )?,
        cpal::SampleFormat::F64 => device.build_output_stream(
            config,
            move |data: &mut [f64], _| {
                for frame in data.chunks_mut(channels.max(1)) {
                    let s = fill_next_sample().clamp(-1.0, 1.0) as f64;
                    for ch in frame.iter_mut() {
                        *ch = s;
                    }
                }
            },
            err_fn,
            None,
        )?,
        other => bail!("Unsupported audio output sample format: {other:?}"),
    };

    stream.play().context("starting audio output stream")?;
    Ok(stream)
}

fn sanitize_playback_rate(rate: f32) -> f32 {
    if rate.is_finite() {
        rate.clamp(0.5, 2.5)
    } else {
        1.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_player_reports_no_state_and_is_not_playing() {
        let player = AudioPlayer::new();
        assert!(player.state().is_none());
        assert!(!player.is_playing());
        assert!(player.seek_secs(5.0).is_none());
        assert!(player.seek_relative(10.0).is_none());
        player.pause();
        player.stop();
    }

    #[test]
    fn sanitize_playback_rate_guards_non_finite_and_out_of_bounds_values() {
        assert_eq!(sanitize_playback_rate(f32::NAN), 1.0);
        assert_eq!(sanitize_playback_rate(f32::INFINITY), 1.0);
        assert_eq!(sanitize_playback_rate(f32::NEG_INFINITY), 1.0);
        assert_eq!(sanitize_playback_rate(0.1), 0.5);
        assert_eq!(sanitize_playback_rate(5.0), 2.5);
        assert_eq!(sanitize_playback_rate(1.5), 1.5);
    }
}
