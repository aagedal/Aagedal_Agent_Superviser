//! Cross-platform pure-Rust audio player (`symphonia` + `cpal`) for inline meeting & transcript
//! playback with instant seeking (zero external binaries, macOS + Linux + Windows).

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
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
        reply: mpsc::Sender<anyhow::Result<()>>,
    },
    Stop,
}

/// Thread-safe cross-platform inline audio player.
///
/// The underlying `cpal::Stream` lives on a tiny dedicated worker thread (so `AudioPlayer` is
/// `Send + Sync` everywhere) and is only opened while audio is actively playing.
pub struct AudioPlayer {
    track: Mutex<Option<LoadedTrack>>,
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
        let _ = std::thread::Builder::new()
            .name("superviser-audio-player".into())
            .spawn(move || playback_worker(cmd_rx));
        Self {
            track: Mutex::new(None),
            cmd_tx,
        }
    }

    /// Returns a lock-free snapshot of the currently loaded track (if any).
    pub fn state(&self) -> Option<PlaybackState> {
        let guard = self.track.lock().unwrap();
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
        })
    }

    /// Returns `true` if audio is currently playing.
    pub fn is_playing(&self) -> bool {
        let guard = self.track.lock().unwrap();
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
        let already_loaded = {
            let guard = self.track.lock().unwrap();
            guard.as_ref().is_some_and(|t| t.path == path)
        };

        if !already_loaded {
            let decoded = decode_audio_file_to_16k_mono(path)?;
            if decoded.samples_16k.is_empty() {
                bail!("Audio file {} contains no playable audio.", path.display());
            }
            let _ = self.cmd_tx.send(WorkerCmd::Stop);
            let track = LoadedTrack {
                path: path.to_path_buf(),
                samples_16k: Arc::new(decoded.samples_16k),
                duration_secs: decoded.duration_secs,
                pos_ms: Arc::new(AtomicU64::new(0)),
                playing: Arc::new(AtomicBool::new(false)),
            };
            *self.track.lock().unwrap() = Some(track);
        }

        let (samples_16k, pos_ms, playing, duration_secs) = {
            let guard = self.track.lock().unwrap();
            let t = guard.as_ref().expect("track loaded above");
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

        // If already playing this exact track, updating `pos_ms` above already sought seamlessly.
        if !playing.load(Ordering::Relaxed) {
            playing.store(true, Ordering::Relaxed);
            let (reply_tx, reply_rx) = mpsc::channel();
            self.cmd_tx
                .send(WorkerCmd::Play {
                    samples_16k,
                    pos_ms: pos_ms.clone(),
                    playing: playing.clone(),
                    reply: reply_tx,
                })
                .context("audio player thread stopped")?;
            if let Err(err) = reply_rx
                .recv()
                .context("audio player failed to start")?
            {
                playing.store(false, Ordering::Relaxed);
                return Err(err);
            }
        }

        let position_secs = (pos_ms.load(Ordering::Relaxed) as f32 / 1000.0).clamp(0.0, duration_secs);
        Ok(PlaybackState {
            path: path.to_path_buf(),
            playing: true,
            position_secs,
            duration_secs,
            progress: if duration_secs > 0.0 {
                (position_secs / duration_secs).clamp(0.0, 1.0)
            } else {
                0.0
            },
        })
    }

    /// Toggles play/pause for `path`. If `path` is currently playing, pauses it; otherwise loads
    /// (if needed) and resumes/starts playback.
    pub fn toggle_play_pause(&self, path: &Path) -> anyhow::Result<PlaybackState> {
        let should_pause = {
            let guard = self.track.lock().unwrap();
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
        if let Some(track) = self.track.lock().unwrap().as_ref() {
            track.playing.store(false, Ordering::Relaxed);
        }
        let _ = self.cmd_tx.send(WorkerCmd::Stop);
    }

    /// Stops playback and releases the decoded audio buffer.
    pub fn stop(&self) {
        if let Some(track) = self.track.lock().unwrap().take() {
            track.playing.store(false, Ordering::Relaxed);
        }
        let _ = self.cmd_tx.send(WorkerCmd::Stop);
    }

    /// Seeks the currently loaded track to `secs` (clamped to track duration).
    pub fn seek_secs(&self, secs: f32) -> Option<PlaybackState> {
        {
            let guard = self.track.lock().unwrap();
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
        let _ = self.cmd_tx.send(WorkerCmd::Stop);
    }
}

fn playback_worker(rx: mpsc::Receiver<WorkerCmd>) {
    let mut _active_stream: Option<cpal::Stream> = None;
    while let Ok(cmd) = rx.recv() {
        match cmd {
            WorkerCmd::Stop => {
                _active_stream = None;
            }
            WorkerCmd::Play {
                samples_16k,
                pos_ms,
                playing,
                reply,
            } => {
                _active_stream = None;
                match open_output_stream(samples_16k, pos_ms, playing) {
                    Ok(stream) => {
                        _active_stream = Some(stream);
                        let _ = reply.send(Ok(()));
                    }
                    Err(e) => {
                        let _ = reply.send(Err(e));
                    }
                }
            }
        }
    }
}

fn open_output_stream(
    samples_16k: Arc<Vec<f32>>,
    pos_ms: Arc<AtomicU64>,
    playing: Arc<AtomicBool>,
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
    let err_fn = move |err: cpal::StreamError| {
        tracing::warn!("Audio playback stream error: {err}");
        err_playing.store(false, Ordering::Relaxed);
    };

    // Track local cursor in fractional 16 kHz samples, resyncing whenever `pos_ms` is externally
    // sought by more than 40 ms.
    let step_per_out_frame = TARGET_SAMPLE_RATE as f64 / out_rate.max(1.0);
    let initial_ms = pos_ms.load(Ordering::Relaxed);
    let mut frac_idx = (initial_ms as f64 / 1000.0) * TARGET_SAMPLE_RATE as f64;
    let mut last_written_ms = initial_ms;

    let mut fill_next_sample = move || -> f32 {
        if !playing.load(Ordering::Relaxed) {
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
            playing.store(false, Ordering::Relaxed);
            pos_ms.store(0, Ordering::Relaxed);
            last_written_ms = 0;
            return 0.0;
        }
        let frac = (frac_idx - i0 as f64) as f32;
        let s0 = samples_16k[i0];
        let s1 = samples_16k.get(i0 + 1).copied().unwrap_or(s0);
        let sample = s0 + (s1 - s0) * frac;

        frac_idx += step_per_out_frame;
        let new_ms = ((frac_idx / TARGET_SAMPLE_RATE as f64) * 1000.0) as u64;
        if new_ms != last_written_ms {
            pos_ms.store(new_ms, Ordering::Relaxed);
            last_written_ms = new_ms;
        }
        sample
    };

    let stream = match sample_format {
        cpal::SampleFormat::F32 => device.build_output_stream(
            &config,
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
            &config,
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
            &config,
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
        other => bail!("Unsupported audio output sample format: {other:?}"),
    };

    stream.play().context("starting audio output stream")?;
    Ok(stream)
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
}
