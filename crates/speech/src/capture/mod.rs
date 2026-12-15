//! Cross-platform live audio capture (microphone + system audio loopback).
//!
//! - Microphone capture uses `cpal` everywhere (CoreAudio on macOS, PipeWire/ALSA on Linux, WASAPI on Windows).
//! - System audio loopback uses:
//!   - macOS 14.2+: CoreAudio Process Tap (`CATapDescription` + private aggregate device)
//!   - Linux: PipeWire sink-monitor capture (`stream.capture.sink = true`)
//!
//! Mic and system streams are delivered on separate [`SpeakerChannel`] labels (`You` vs `Other`)
//! so meeting transcripts get clean speaker attribution without heavy neural diarization.

mod mic;
#[cfg(target_os = "macos")]
mod macos_system;
#[cfg(target_os = "linux")]
mod linux_system;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use anyhow::bail;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;

use crate::engine::SpeakerChannel;

/// Which audio sources to record during a meeting session.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CaptureSource {
    /// Record both local microphone (`You`) and system audio (`Other`).
    MicAndSystem,
    /// Record microphone only (`You`).
    #[default]
    MicOnly,
    /// Record system audio only (`Other`).
    SystemOnly,
}

impl CaptureSource {
    pub fn label(self) -> &'static str {
        match self {
            Self::MicAndSystem => "Mic + System",
            Self::MicOnly => "Mic only",
            Self::SystemOnly => "System only",
        }
    }

    pub fn includes_mic(self) -> bool {
        matches!(self, Self::MicAndSystem | Self::MicOnly)
    }

    pub fn includes_system(self) -> bool {
        matches!(self, Self::MicAndSystem | Self::SystemOnly)
    }
}

/// A real-time 16 kHz mono `f32` audio chunk tagged with its speaker channel.
#[derive(Debug, Clone)]
pub struct CapturedChunk {
    pub channel: SpeakerChannel,
    pub samples_16k: Vec<f32>,
}

/// Summary of an available microphone input device.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InputDeviceInfo {
    pub name: String,
    pub is_default: bool,
}

/// Shared real-time RMS audio level meters (`0.0..=1.0`, stored as `f32::to_bits`).
#[derive(Debug, Default)]
pub struct CaptureMeters {
    mic_rms_bits: AtomicU32,
    system_rms_bits: AtomicU32,
}

impl CaptureMeters {
    pub fn set(&self, channel: SpeakerChannel, rms: f32) {
        let clamped = if rms.is_finite() {
            rms.clamp(0.0, 1.0)
        } else {
            0.0
        }
        .to_bits();
        match channel {
            SpeakerChannel::You => self.mic_rms_bits.store(clamped, Ordering::Relaxed),
            SpeakerChannel::Other => self.system_rms_bits.store(clamped, Ordering::Relaxed),
            SpeakerChannel::File => {}
        }
    }

    pub fn mic_level(&self) -> f32 {
        f32::from_bits(self.mic_rms_bits.load(Ordering::Relaxed))
    }

    pub fn system_level(&self) -> f32 {
        f32::from_bits(self.system_rms_bits.load(Ordering::Relaxed))
    }
}

/// Computes normalized RMS amplitude in `0.0..=1.0` for UI level meters.
pub(crate) fn chunk_rms(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    let mut sum_sq = 0.0f32;
    let mut count = 0usize;
    for &s in samples {
        if s.is_finite() {
            sum_sq += s * s;
            count += 1;
        }
    }
    if count == 0 {
        return 0.0;
    }
    let val = (sum_sq / count as f32).sqrt() * 3.5;
    if val.is_finite() {
        val.clamp(0.0, 1.0)
    } else {
        0.0
    }
}

/// Lists available microphone input devices on this machine.
pub fn list_input_devices() -> Vec<InputDeviceInfo> {
    mic::list_input_devices()
}

/// Returns `true` when native system-audio loopback capture is compiled in on this platform.
pub fn system_audio_supported() -> bool {
    cfg!(any(target_os = "macos", target_os = "linux"))
}

/// Active capture handle; dropping or calling [`LiveCapture::stop`] cleanly stops all audio
/// streams and releases OS audio taps.
pub struct LiveCapture {
    stop_flag: Arc<AtomicBool>,
    meters: Arc<CaptureMeters>,
    mic_handle: Option<mic::MicCapture>,
    #[cfg(target_os = "macos")]
    sys_handle: Option<macos_system::MacSystemCapture>,
    #[cfg(target_os = "linux")]
    sys_handle: Option<linux_system::LinuxSystemCapture>,
    /// Non-fatal warning (for example, if system audio failed and recording fell back to mic-only).
    pub warning: Option<String>,
}

impl LiveCapture {
    /// Starts capturing the requested [`CaptureSource`] and sends 16 kHz mono chunks on `tx`.
    ///
    /// When `source` is [`CaptureSource::MicAndSystem`] and system-audio capture fails (e.g.
    /// permission not yet granted), recording degrades gracefully to microphone-only and records
    /// a user-facing `warning` instead of aborting the whole meeting.
    pub fn start(
        source: CaptureSource,
        mic_device_name: Option<&str>,
        tx: mpsc::UnboundedSender<CapturedChunk>,
    ) -> anyhow::Result<Self> {
        let stop_flag = Arc::new(AtomicBool::new(false));
        let meters = Arc::new(CaptureMeters::default());
        let mut warning: Option<String> = None;

        let mic_handle = if source.includes_mic() {
            Some(mic::MicCapture::start(
                mic_device_name,
                tx.clone(),
                stop_flag.clone(),
                meters.clone(),
            )?)
        } else {
            None
        };

        #[cfg(target_os = "macos")]
        let sys_handle = if source.includes_system() {
            match macos_system::MacSystemCapture::start(
                tx.clone(),
                stop_flag.clone(),
                meters.clone(),
            ) {
                Ok(cap) => Some(cap),
                Err(err) => {
                    if source == CaptureSource::SystemOnly {
                        return Err(err);
                    }
                    tracing::warn!("macOS system audio capture unavailable: {err:#}");
                    warning = Some(format!(
                        "System audio unavailable ({err}). Recording microphone only."
                    ));
                    None
                }
            }
        } else {
            None
        };

        #[cfg(target_os = "linux")]
        let sys_handle = if source.includes_system() {
            match linux_system::LinuxSystemCapture::start(
                tx.clone(),
                stop_flag.clone(),
                meters.clone(),
            ) {
                Ok(cap) => Some(cap),
                Err(err) => {
                    if source == CaptureSource::SystemOnly {
                        return Err(err);
                    }
                    tracing::warn!("Linux PipeWire system audio capture unavailable: {err:#}");
                    warning = Some(format!(
                        "System audio unavailable ({err}). Recording microphone only."
                    ));
                    None
                }
            }
        } else {
            None
        };

        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        if source.includes_system() {
            if source == CaptureSource::SystemOnly {
                bail!("System audio capture is not yet supported on this platform.");
            }
            warning = Some("System audio capture is not yet supported on this platform; recording microphone only.".to_string());
        }

        if mic_handle.is_none() && !source.includes_system() {
            bail!("No audio capture source was enabled.");
        }

        Ok(Self {
            stop_flag,
            meters,
            mic_handle,
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            sys_handle,
            warning,
        })
    }

    pub fn meters(&self) -> Arc<CaptureMeters> {
        self.meters.clone()
    }

    /// Returns the actual active capture source after any fallback (e.g. `MicOnly` if
    /// `MicAndSystem` degraded because system audio was unavailable).
    pub fn effective_source(&self) -> CaptureSource {
        let has_mic = self.mic_handle.is_some();
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        let has_sys = self.sys_handle.is_some();
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        let has_sys = false;
        match (has_mic, has_sys) {
            (true, true) => CaptureSource::MicAndSystem,
            (false, true) => CaptureSource::SystemOnly,
            _ => CaptureSource::MicOnly,
        }
    }

    /// Stops all active audio streams immediately.
    pub fn stop(mut self) {
        self.stop_flag.store(true, Ordering::SeqCst);
        drop(self.mic_handle.take());
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        drop(self.sys_handle.take());
    }
}

impl Drop for LiveCapture {
    fn drop(&mut self) {
        self.stop_flag.store(true, Ordering::SeqCst);
        drop(self.mic_handle.take());
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        drop(self.sys_handle.take());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn meters_and_chunk_rms_ignore_nan_samples() {
        let meters = CaptureMeters::default();
        meters.set(SpeakerChannel::You, f32::NAN);
        assert_eq!(meters.mic_level(), 0.0);
        meters.set(SpeakerChannel::Other, f32::INFINITY);
        assert_eq!(meters.system_level(), 0.0);
        assert_eq!(chunk_rms(&[f32::NAN, f32::INFINITY]), 0.0);
        let rms = chunk_rms(&[f32::NAN, 0.25, -0.25]);
        assert!(rms.is_finite() && rms > 0.0 && rms <= 1.0);
    }
}
