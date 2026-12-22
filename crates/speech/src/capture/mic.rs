//! Cross-platform microphone capture using `cpal` (CoreAudio on macOS, PipeWire/ALSA on Linux,
//! WASAPI on Windows).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;

use anyhow::{Context, bail};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{SampleFormat, StreamConfig};
use tokio::sync::mpsc;

use super::{CaptureMeters, CapturedChunk, InputDeviceInfo, chunk_rms};
use crate::decode::{StreamingLinearResampler, TARGET_SAMPLE_RATE, downmix_interleaved_to_mono};
use crate::engine::SpeakerChannel;

pub fn list_input_devices() -> Vec<InputDeviceInfo> {
    let host = cpal::default_host();
    let default_name = host
        .default_input_device()
        .and_then(|d| d.description().ok())
        .map(|d| d.name().to_string());
    let Ok(devices) = host.input_devices() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for dev in devices {
        if let Ok(desc) = dev.description() {
            let name = desc.name().to_string();
            let is_default = default_name.as_deref() == Some(name.as_str());
            out.push(InputDeviceInfo { name, is_default });
        }
    }
    out.sort_by(|a, b| b.is_default.cmp(&a.is_default).then_with(|| a.name.cmp(&b.name)));
    out
}

/// Runs the `cpal::Stream` on a dedicated OS thread (since `cpal::Stream` is `!Send` on some
/// platforms) and stops cleanly when `stop_flag` flips.
pub struct MicCapture {
    stop_flag: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl MicCapture {
    pub fn start(
        device_name: Option<&str>,
        tx: mpsc::UnboundedSender<CapturedChunk>,
        stop_flag: Arc<AtomicBool>,
        meters: Arc<CaptureMeters>,
    ) -> anyhow::Result<Self> {
        let wanted = device_name
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<anyhow::Result<()>>(1);
        let worker_stop = stop_flag.clone();

        let worker = std::thread::Builder::new()
            .name("superviser-mic-capture".into())
            .spawn(move || {
                let host = cpal::default_host();
                let device = match &wanted {
                    Some(name) => host
                        .input_devices()
                        .ok()
                        .and_then(|mut ds| {
                            ds.find(|d| {
                                d.description()
                                    .ok()
                                    .map(|desc| desc.name() == name.as_str())
                                    .unwrap_or(false)
                            })
                        })
                        .or_else(|| host.default_input_device()),
                    None => host.default_input_device(),
                };
                let Some(device) = device else {
                    let _ = ready_tx.send(Err(anyhow::anyhow!(
                        "No microphone input device found. Check your OS sound settings."
                    )));
                    return;
                };

                let supported = match device.default_input_config() {
                    Ok(cfg) => cfg,
                    Err(e) => {
                        let _ = ready_tx.send(Err(anyhow::anyhow!(
                            "Could not query microphone configuration: {e}"
                        )));
                        return;
                    }
                };

                let sample_rate = supported.sample_rate();
                let channels = supported.channels() as usize;
                let sample_format = supported.sample_format();
                let stream_cfg: StreamConfig = supported.into();

                let err_fn = |err| {
                    tracing::warn!("microphone stream error: {err}");
                };

                let tx_cb = tx.clone();
                let stop_cb = worker_stop.clone();
                let meters_cb = meters.clone();
                let mut resampler = StreamingLinearResampler::new(sample_rate, TARGET_SAMPLE_RATE);

                let build_res = match sample_format {
                    SampleFormat::F32 => device.build_input_stream(
                        stream_cfg,
                        move |data: &[f32], _| {
                            if stop_cb.load(Ordering::Relaxed) {
                                return;
                            }
                            emit_mic_chunk(data, channels, &mut resampler, &tx_cb, &meters_cb);
                        },
                        err_fn,
                        None,
                    ),
                    SampleFormat::I16 => device.build_input_stream(
                        stream_cfg,
                        move |data: &[i16], _| {
                            if stop_cb.load(Ordering::Relaxed) {
                                return;
                            }
                            let f32s: Vec<f32> = data
                                .iter()
                                .map(|&s| (s as f32 / 32768.0).clamp(-1.0, 1.0))
                                .collect();
                            emit_mic_chunk(&f32s, channels, &mut resampler, &tx_cb, &meters_cb);
                        },
                        err_fn,
                        None,
                    ),
                    SampleFormat::U16 => device.build_input_stream(
                        stream_cfg,
                        move |data: &[u16], _| {
                            if stop_cb.load(Ordering::Relaxed) {
                                return;
                            }
                            let f32s: Vec<f32> = data
                                .iter()
                                .map(|&s| (s as f32 - 32768.0) / 32768.0)
                                .collect();
                            emit_mic_chunk(&f32s, channels, &mut resampler, &tx_cb, &meters_cb);
                        },
                        err_fn,
                        None,
                    ),
                    SampleFormat::I32 => device.build_input_stream(
                        stream_cfg,
                        move |data: &[i32], _| {
                            if stop_cb.load(Ordering::Relaxed) {
                                return;
                            }
                            let f32s: Vec<f32> = data
                                .iter()
                                .map(|&s| (s as f64 / 2_147_483_648.0).clamp(-1.0, 1.0) as f32)
                                .collect();
                            emit_mic_chunk(&f32s, channels, &mut resampler, &tx_cb, &meters_cb);
                        },
                        err_fn,
                        None,
                    ),
                    SampleFormat::F64 => device.build_input_stream(
                        stream_cfg,
                        move |data: &[f64], _| {
                            if stop_cb.load(Ordering::Relaxed) {
                                return;
                            }
                            let f32s: Vec<f32> = data.iter().map(|&s| s as f32).collect();
                            emit_mic_chunk(&f32s, channels, &mut resampler, &tx_cb, &meters_cb);
                        },
                        err_fn,
                        None,
                    ),
                    other => {
                        let _ = ready_tx.send(Err(anyhow::anyhow!(
                            "Unsupported microphone sample format: {other:?}"
                        )));
                        return;
                    }
                };

                let stream = match build_res {
                    Ok(s) => s,
                    Err(e) => {
                        let _ = ready_tx.send(Err(anyhow::anyhow!(
                            "Could not open microphone stream (check microphone permission): {e}"
                        )));
                        return;
                    }
                };

                if let Err(e) = stream.play() {
                    let _ = ready_tx.send(Err(anyhow::anyhow!(
                        "Could not start microphone capture: {e}"
                    )));
                    return;
                }

                let _ = ready_tx.send(Ok(()));

                while !worker_stop.load(Ordering::Relaxed) {
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
                drop(stream);
                meters.set(SpeakerChannel::You, 0.0);
            })
            .context("spawning microphone capture thread")?;

        match ready_rx.recv() {
            Ok(Ok(())) => Ok(Self {
                stop_flag,
                worker: Some(worker),
            }),
            Ok(Err(e)) => {
                let _ = worker.join();
                Err(e)
            }
            Err(_) => {
                let _ = worker.join();
                bail!("microphone capture thread exited unexpectedly");
            }
        }
    }
}

impl Drop for MicCapture {
    fn drop(&mut self) {
        self.stop_flag.store(true, Ordering::SeqCst);
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

fn emit_mic_chunk(
    interleaved: &[f32],
    channels: usize,
    resampler: &mut StreamingLinearResampler,
    tx: &mpsc::UnboundedSender<CapturedChunk>,
    meters: &CaptureMeters,
) {
    let mono = downmix_interleaved_to_mono(interleaved, channels);
    let resampled = resampler.process(&mono);
    if resampled.is_empty() {
        return;
    }
    meters.set(SpeakerChannel::You, chunk_rms(&resampled));
    let _ = tx.send(CapturedChunk {
        channel: SpeakerChannel::You,
        samples_16k: resampled,
    });
}
