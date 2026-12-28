//! Linux PipeWire sink-monitor capture for bot-free system audio recording.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;

use anyhow::{Context, bail};
use pipewire as pw;
use pw::properties::properties;
use pw::spa;
use tokio::sync::mpsc;

use super::{CaptureMeters, CapturedChunk, chunk_rms};
use crate::decode::TARGET_SAMPLE_RATE;
use crate::engine::SpeakerChannel;

pub struct LinuxSystemCapture {
    stop_flag: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl LinuxSystemCapture {
    pub fn start(
        tx: mpsc::UnboundedSender<CapturedChunk>,
        stop_flag: Arc<AtomicBool>,
        meters: Arc<CaptureMeters>,
    ) -> anyhow::Result<Self> {
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<anyhow::Result<()>>(1);
        let worker_stop = stop_flag.clone();

        let worker = std::thread::Builder::new()
            .name("superviser-pw-system-capture".into())
            .spawn(move || {
                pw::init();
                let mainloop = match pw::main_loop::MainLoopBox::new(None) {
                    Ok(ml) => ml,
                    Err(e) => {
                        let _ = ready_tx.send(Err(anyhow::anyhow!(
                            "Could not initialize PipeWire main loop: {e}"
                        )));
                        return;
                    }
                };
                let context = match pw::context::ContextBox::new(mainloop.loop_(), None) {
                    Ok(c) => c,
                    Err(e) => {
                        let _ = ready_tx.send(Err(anyhow::anyhow!(
                            "Could not create PipeWire context: {e}"
                        )));
                        return;
                    }
                };
                let core = match context.connect(None) {
                    Ok(c) => c,
                    Err(e) => {
                        let _ = ready_tx.send(Err(anyhow::anyhow!(
                            "Could not connect to PipeWire daemon: {e}"
                        )));
                        return;
                    }
                };

                let props = properties! {
                    *pw::keys::MEDIA_TYPE => "Audio",
                    *pw::keys::MEDIA_CATEGORY => "Capture",
                    *pw::keys::MEDIA_ROLE => "Communication",
                    *pw::keys::STREAM_CAPTURE_SINK => "true",
                };

                let stream = match pw::stream::StreamBox::new(
                    &core,
                    "agent-superviser-system-audio",
                    props,
                ) {
                    Ok(s) => s,
                    Err(e) => {
                        let _ = ready_tx.send(Err(anyhow::anyhow!(
                            "Could not create PipeWire capture stream: {e}"
                        )));
                        return;
                    }
                };

                let tx_cb = tx.clone();
                let stop_cb = worker_stop.clone();
                let meters_cb = meters.clone();
                let _listener = match stream
                    .add_local_listener_with_user_data(())
                    .process(move |stream, _| {
                        if stop_cb.load(Ordering::Relaxed) {
                            return;
                        }
                        if let Some(mut buf) = stream.dequeue_buffer() {
                            let datas = buf.datas_mut();
                            if let Some(data) = datas.first_mut() {
                                let offset = data.chunk().offset() as usize;
                                let size = data.chunk().size() as usize;
                                if let Some(slice) = data.data() {
                                    let start = offset.min(slice.len());
                                    let end = offset.saturating_add(size).min(slice.len());
                                    let bytes = &slice[start..end];
                                    let samples: Vec<f32> = bytes
                                        .as_chunks::<4>()
                                        .0
                                        .iter()
                                        .copied()
                                        .map(f32::from_le_bytes)
                                        .collect();
                                    if !samples.is_empty() {
                                        meters_cb.set(SpeakerChannel::Other, chunk_rms(&samples));
                                        let _ = tx_cb.send(CapturedChunk {
                                            channel: SpeakerChannel::Other,
                                            samples_16k: samples,
                                        });
                                    }
                                }
                            }
                        }
                    })
                    .register()
                {
                    Ok(listener) => listener,
                    Err(e) => {
                        let _ = ready_tx.send(Err(anyhow::anyhow!(
                            "Could not register PipeWire stream listener: {e}"
                        )));
                        return;
                    }
                };

                let mut audio_info = spa::param::audio::AudioInfoRaw::new();
                audio_info.set_format(spa::param::audio::AudioFormat::F32LE);
                audio_info.set_rate(TARGET_SAMPLE_RATE);
                audio_info.set_channels(1);

                let obj = spa::pod::Object {
                    type_: spa::utils::SpaTypes::ObjectParamFormat.as_raw(),
                    id: spa::param::ParamType::EnumFormat.as_raw(),
                    properties: audio_info.into(),
                };
                let values = match spa::pod::serialize::PodSerializer::serialize(
                    std::io::Cursor::new(Vec::new()),
                    &spa::pod::Value::Object(obj),
                ) {
                    Ok((cursor, _)) => cursor.into_inner(),
                    Err(e) => {
                        let _ = ready_tx.send(Err(anyhow::anyhow!(
                            "Could not serialize PipeWire format pod: {e:?}"
                        )));
                        return;
                    }
                };
                let Some(pod) = spa::pod::Pod::from_bytes(&values) else {
                    let _ = ready_tx.send(Err(anyhow::anyhow!(
                        "Serialized PipeWire format pod was invalid"
                    )));
                    return;
                };
                let mut params = [pod];

                if let Err(e) = stream.connect(
                    spa::utils::Direction::Input,
                    None,
                    pw::stream::StreamFlags::AUTOCONNECT | pw::stream::StreamFlags::MAP_BUFFERS,
                    &mut params,
                ) {
                    let _ = ready_tx.send(Err(anyhow::anyhow!(
                        "Could not connect PipeWire sink-monitor stream: {e}"
                    )));
                    return;
                }

                let _ = ready_tx.send(Ok(()));

                let ml_loop = mainloop.loop_();
                while !worker_stop.load(Ordering::Relaxed) {
                    ml_loop.iterate(pw::loop_::Timeout::Finite(
                        std::time::Duration::from_millis(50),
                    ));
                }
                let _ = stream.disconnect();
                drop(_listener);
                drop(stream);
                meters.set(SpeakerChannel::Other, 0.0);
            })
            .context("spawning Linux PipeWire capture thread")?;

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
                bail!("PipeWire capture thread exited unexpectedly");
            }
        }
    }
}

impl Drop for LinuxSystemCapture {
    fn drop(&mut self) {
        self.stop_flag.store(true, Ordering::SeqCst);
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}
