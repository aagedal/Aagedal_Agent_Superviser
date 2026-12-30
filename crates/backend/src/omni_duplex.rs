//! Pure-Rust full-duplex Omni-modal client for `OpenBMB/llama.cpp-omni` (`llama-omni-server`)
//! powering native **MiniCPM-o 5.5** (`openbmb/MiniCPM-o-5_5-gguf`) audio+vision streaming
//! with TTS disabled (`use_tts: false`) and zero Python dependencies.
//!
//! Architecture:
//! 1. Spawns a supervised loopback-only `OmniServer` (or connects to a validated loopback
//!    `SUPERVISER_OMNI_URL`).
//! 2. Calls `POST /v1/stream/omni_init` with `duplex_mode: true, use_tts: false`.
//! 3. Captures live 16 kHz mono microphone audio via `LiveCapture`, slicing into 1-second TDM
//!    frames alongside any newly dragged/pasted image (`push_image`), writing each slice into a
//!    private `0700` temp dir, sending `POST /v1/stream/prefill`, and deleting the slice WAV
//!    immediately after prefill (zero audio retention on disk).
//! 4. Streams `POST /v1/stream/decode` SSE responses, filtering out native `<|listen|>` / silent
//!    TDM frames and emitting `VoiceAssistantEvent::OmniResponse` only when the model chooses to
//!    respond or act — and automatically calling `POST /v1/stream/break` on live user barge-in.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, bail};
use futures_util::StreamExt;
use serde_json::{Value, json};
use superviser_core::omni::{self, OmniRuntimeInfo, OmniServer, OmniStatus};
use superviser_core::paths::Paths;
use superviser_speech::{CaptureMeters, CaptureSource, CapturedChunk, LiveCapture, write_wav_16k_mono};
use tokio::sync::mpsc;

use crate::events::{AppEvent, EventBus, VoiceAssistantEvent};

/// 1-second TDM audio slice at 16 kHz mono.
const TDM_SLICE_SAMPLES: usize = 16_000;

static SESSION_SEQ: AtomicU64 = AtomicU64::new(1);

struct ActiveOmniSession {
    capture: Option<LiveCapture>,
    meters: Arc<CaptureMeters>,
    stop_flag: Arc<AtomicBool>,
    hearing_speech: Arc<AtomicBool>,
    base_url: String,
    model_name: String,
    pending_images: Arc<Mutex<VecDeque<PathBuf>>>,
    session_dir: PathBuf,
    server: Option<OmniServer>,
    worker: Option<tokio::task::JoinHandle<()>>,
}

/// Manages Phase 2 native full-duplex Omni sessions (`MiniCPM-o 5.5` via `llama-omni-server`).
pub struct OmniDuplexManager {
    paths: Paths,
    bus: EventBus,
    starting: AtomicBool,
    installing: AtomicBool,
    session: Mutex<Option<ActiveOmniSession>>,
    http: reqwest::Client,
}

impl OmniDuplexManager {
    pub fn new(paths: Paths, bus: EventBus) -> Self {
        let http = reqwest::Client::builder()
            .no_proxy()
            .connect_timeout(Duration::from_secs(5))
            .build()
            .unwrap_or_default();
        Self {
            paths,
            bus,
            starting: AtomicBool::new(false),
            installing: AtomicBool::new(false),
            session: Mutex::new(None),
            http,
        }
    }

    /// Returns the current availability of `llama-omni-server` and local MiniCPM-o GGUF models.
    pub fn status(&self) -> OmniStatus {
        omni::status(&self.paths)
    }

    pub fn is_installing(&self) -> bool {
        self.installing.load(Ordering::Acquire)
    }

    /// Clones and compiles `OpenBMB/llama.cpp-omni` (`llama-omni-server`) into the app's managed
    /// runtimes directory (Metal auto-enabled on macOS Apple Silicon).
    pub async fn install_runtime(&self) -> anyhow::Result<OmniRuntimeInfo> {
        if self
            .installing
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            bail!("llama-omni-server build is already in progress.");
        }
        struct InstallGuard<'a>(&'a AtomicBool);
        impl Drop for InstallGuard<'_> {
            fn drop(&mut self) {
                self.0.store(false, Ordering::Release);
            }
        }
        let _guard = InstallGuard(&self.installing);
        self.bus.emit(AppEvent::Speech);
        let res = omni::install_omni_runtime(&self.paths).await;
        self.bus.emit(AppEvent::Speech);
        res
    }

    pub fn is_active(&self) -> bool {
        self.session
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
    }

    pub fn mic_level(&self) -> f32 {
        self.session
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|s| s.meters.mic_level())
            .unwrap_or(0.0)
    }

    pub fn hearing_speech(&self) -> bool {
        self.session
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|s| s.hearing_speech.load(Ordering::Relaxed))
            .unwrap_or(false)
    }

    pub fn active_model_name(&self) -> Option<String> {
        self.session
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|s| s.model_name.clone())
    }

    /// Queues a dragged or pasted image path to be injected into the very next TDM prefill slice
    /// alongside live speech.
    pub fn push_image(&self, path: PathBuf) {
        if let Some(sess) = self.session.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
            let mut q = sess
                .pending_images
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if q.len() >= 8 {
                q.pop_front();
            }
            q.push_back(path);
        }
    }

    /// Fires a non-blocking full-duplex barge-in (`POST /v1/stream/break`) on the active session.
    pub fn interrupt(&self) {
        let base_url = self
            .session
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|s| s.base_url.clone());
        let Some(url) = base_url else {
            return;
        };
        let http = self.http.clone();
        tokio::spawn(async move {
            let _ = http
                .post(format!("{url}/v1/stream/break"))
                .timeout(Duration::from_secs(2))
                .json(&json!({}))
                .send()
                .await;
        });
    }

    /// Starts a native full-duplex Omni session (TTS disabled: text + tool-calling only).
    pub async fn start(
        &self,
        mic_device: Option<String>,
        model_dir_override: Option<PathBuf>,
    ) -> anyhow::Result<String> {
        if self
            .starting
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            if let Some(name) = self.active_model_name() {
                return Ok(name);
            }
            bail!("Omni Duplex session is already starting.");
        }
        struct StartGuard<'a>(&'a AtomicBool);
        impl Drop for StartGuard<'_> {
            fn drop(&mut self) {
                self.0.store(false, Ordering::Release);
            }
        }
        let _guard = StartGuard(&self.starting);

        if let Some(name) = self.active_model_name() {
            return Ok(name);
        }

        let status = self.status();
        let chosen_model = if let Some(dir) = model_dir_override {
            let name = dir
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("MiniCPM-o")
                .to_string();
            Some((name, dir))
        } else {
            status
                .models
                .first()
                .map(|m| (m.name.clone(), m.dir.clone()))
        };

        let (base_url, mut server, model_name, model_dir) = if let Some(ext) = status.external_url {
            let (name, dir) = chosen_model.unwrap_or_else(|| {
                ("MiniCPM-o Duplex (external)".to_string(), PathBuf::new())
            });
            (ext, None, name, dir)
        } else {
            let runtime = status.runtime.ok_or_else(|| {
                anyhow::anyhow!(
                    "llama-omni-server is not installed yet. Click Build llama-omni-server in the Voice Live bar (or set SUPERVISER_OMNI_SERVER / SUPERVISER_OMNI_URL)."
                )
            })?;
            let (name, dir) = chosen_model.ok_or_else(|| {
                anyhow::anyhow!(
                    "No local MiniCPM-o GGUF model found. Download `openbmb/MiniCPM-o-5_5-gguf` into your models folder or HF cache (or set SUPERVISER_OMNI_MODEL_DIR)."
                )
            })?;
            let log_path = self.paths.logs().join("llama-omni-server.log");
            let srv = OmniServer::start(&runtime.path, log_path).await?;
            let url = srv.base_url.clone();
            (url, Some(srv), name, dir)
        };

        // Private 0700 temp directory for transient 1-second TDM WAV slices (deleted immediately
        // after each prefill and removed entirely on stop).
        let seq = SESSION_SEQ.fetch_add(1, Ordering::Relaxed);
        let session_dir = self
            .paths
            .data
            .join("tmp")
            .join(format!("omni-session-{}-{seq}", std::process::id()));
        std::fs::create_dir_all(&session_dir)
            .with_context(|| format!("creating {}", session_dir.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&session_dir, std::fs::Permissions::from_mode(0o700));
        }

        // Initialize full-duplex mode with TTS explicitly disabled (`use_tts: false`).
        let mut init_body = json!({
            "media_type": 2,
            "use_tts": false,
            "duplex_mode": true,
            "output_dir": session_dir.display().to_string(),
        });
        if !model_dir.as_os_str().is_empty() {
            init_body["model_dir"] = json!(model_dir.display().to_string());
        }

        let init_resp = self
            .http
            .post(format!("{base_url}/v1/stream/omni_init"))
            .timeout(Duration::from_secs(90))
            .json(&init_body)
            .send()
            .await;
        match init_resp {
            Ok(resp) if resp.status().is_success() => {}
            Ok(resp) => {
                let code = resp.status();
                let body = resp.text().await.unwrap_or_default();
                if let Some(mut s) = server.take() {
                    s.stop().await;
                }
                let _ = std::fs::remove_dir_all(&session_dir);
                bail!("llama-omni-server /v1/stream/omni_init failed ({code}): {body}");
            }
            Err(e) => {
                if let Some(mut s) = server.take() {
                    s.stop().await;
                }
                let _ = std::fs::remove_dir_all(&session_dir);
                bail!("Could not initialize llama-omni-server: {e}");
            }
        }

        let (tx, mut rx) = mpsc::unbounded_channel::<CapturedChunk>();
        let capture = match LiveCapture::start(CaptureSource::MicOnly, mic_device.as_deref(), tx) {
            Ok(c) => c,
            Err(e) => {
                if let Some(mut s) = server.take() {
                    s.stop().await;
                }
                let _ = std::fs::remove_dir_all(&session_dir);
                return Err(e);
            }
        };
        let meters = capture.meters();
        let stop_flag = Arc::new(AtomicBool::new(false));
        let hearing_speech = Arc::new(AtomicBool::new(false));
        let pending_images = Arc::new(Mutex::new(VecDeque::<PathBuf>::new()));

        let worker_stop = stop_flag.clone();
        let worker_hearing = hearing_speech.clone();
        let worker_images = pending_images.clone();
        let worker_http = self.http.clone();
        let worker_url = base_url.clone();
        let worker_dir = session_dir.clone();
        let worker_bus = self.bus.clone();

        let worker = tokio::spawn(async move {
            let mut pcm_buf: Vec<f32> = Vec::with_capacity(TDM_SLICE_SAMPLES * 2);
            let mut slice_cnt: u64 = 0;
            let mut active_speech_hold = 0u8;
            let decoding_in_flight = Arc::new(AtomicBool::new(false));

            while let Some(chunk) = rx.recv().await {
                if worker_stop.load(Ordering::Acquire) {
                    break;
                }
                if chunk.samples_16k.is_empty() {
                    continue;
                }
                let rms = (chunk.samples_16k.iter().map(|s| s * s).sum::<f32>()
                    / chunk.samples_16k.len().max(1) as f32)
                    .sqrt();
                if rms > 0.015 {
                    active_speech_hold = 6;
                    worker_hearing.store(true, Ordering::Relaxed);
                    // True full-duplex barge-in: interrupt any concurrent decode stream immediately.
                    if decoding_in_flight
                        .compare_exchange(true, false, Ordering::AcqRel, Ordering::Acquire)
                        .is_ok()
                    {
                        let brk_http = worker_http.clone();
                        let brk_url = worker_url.clone();
                        tokio::spawn(async move {
                            let _ = brk_http
                                .post(format!("{brk_url}/v1/stream/break"))
                                .timeout(Duration::from_secs(2))
                                .json(&json!({}))
                                .send()
                                .await;
                        });
                    }
                } else if active_speech_hold > 0 {
                    active_speech_hold -= 1;
                    if active_speech_hold == 0 {
                        worker_hearing.store(false, Ordering::Relaxed);
                    }
                }

                pcm_buf.extend_from_slice(&chunk.samples_16k);
                while pcm_buf.len() >= TDM_SLICE_SAMPLES {
                    if worker_stop.load(Ordering::Acquire) {
                        break;
                    }
                    let slice: Vec<f32> = pcm_buf.drain(..TDM_SLICE_SAMPLES).collect();
                    slice_cnt += 1;

                    let wav_path = worker_dir.join(format!("slice-{slice_cnt}.wav"));
                    if let Err(e) = write_wav_16k_mono(&wav_path, &slice) {
                        tracing::warn!("failed writing TDM audio slice: {e:#}");
                        continue;
                    }

                    let img_opt = worker_images
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .pop_front();

                    let mut prefill_body = json!({
                        "audio_path_prefix": wav_path.display().to_string(),
                        "cnt": slice_cnt,
                    });
                    if let Some(img) = &img_opt {
                        prefill_body["img_path_prefix"] = json!(img.display().to_string());
                    }

                    let prefill_res = worker_http
                        .post(format!("{worker_url}/v1/stream/prefill"))
                        .timeout(Duration::from_secs(15))
                        .json(&prefill_body)
                        .send()
                        .await;
                    // Immediately delete transient audio slice from disk.
                    let _ = std::fs::remove_file(&wav_path);

                    match prefill_res {
                        Ok(resp) if resp.status().is_success() => {}
                        Ok(resp) => {
                            let code = resp.status();
                            let body = resp.text().await.unwrap_or_default();
                            worker_bus.emit(AppEvent::VoiceAssistant(
                                VoiceAssistantEvent::Error {
                                    message: format!("Omni prefill failed ({code}): {body}"),
                                },
                            ));
                            continue;
                        }
                        Err(e) => {
                            worker_bus.emit(AppEvent::VoiceAssistant(
                                VoiceAssistantEvent::Error {
                                    message: format!("Omni prefill error: {e}"),
                                },
                            ));
                            continue;
                        }
                    }

                    // Spawn streaming decode concurrently so mic chunks keep draining for live
                    // full-duplex barge-in (`POST /v1/stream/break`).
                    if decoding_in_flight
                        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                        .is_ok()
                    {
                        let dec_http = worker_http.clone();
                        let dec_url = worker_url.clone();
                        let dec_dir = worker_dir.clone();
                        let dec_stop = worker_stop.clone();
                        let dec_bus = worker_bus.clone();
                        let dec_flag = decoding_in_flight.clone();
                        tokio::spawn(async move {
                            match run_omni_decode_slice(&dec_http, &dec_url, &dec_dir, &dec_stop)
                                .await
                            {
                                Ok(Some(text)) => {
                                    dec_bus.emit(AppEvent::VoiceAssistant(
                                        VoiceAssistantEvent::OmniResponse { text },
                                    ));
                                }
                                Ok(None) => {}
                                Err(e) => {
                                    tracing::debug!("omni decode slice note: {e:#}");
                                }
                            }
                            dec_flag.store(false, Ordering::Release);
                        });
                    }
                }
            }
            worker_hearing.store(false, Ordering::Relaxed);
        });

        let mut guard = self.session.lock().unwrap_or_else(|e| e.into_inner());
        *guard = Some(ActiveOmniSession {
            capture: Some(capture),
            meters,
            stop_flag,
            hearing_speech,
            base_url,
            model_name: model_name.clone(),
            pending_images,
            session_dir,
            server,
            worker: Some(worker),
        });
        drop(guard);

        self.bus
            .emit(AppEvent::VoiceAssistant(VoiceAssistantEvent::StateChanged {
                active: true,
            }));
        self.bus.emit(AppEvent::Speech);
        Ok(model_name)
    }

    /// Stops the active Omni Duplex session, tears down the supervised `llama-omni-server`,
    /// releases the microphone, and removes the private session temp directory.
    pub fn stop(&self) {
        let mut taken = {
            let mut guard = self.session.lock().unwrap_or_else(|e| e.into_inner());
            let Some(sess) = guard.take() else {
                return;
            };
            sess
        };
        taken.stop_flag.store(true, Ordering::Release);
        taken.hearing_speech.store(false, Ordering::Relaxed);
        if let Some(cap) = taken.capture.take() {
            cap.stop();
        }
        if let Some(handle) = taken.worker.take() {
            handle.abort();
        }
        let dir = taken.session_dir.clone();
        drop(taken.server.take());
        let _ = std::fs::remove_dir_all(&dir);
        self.bus
            .emit(AppEvent::VoiceAssistant(VoiceAssistantEvent::StateChanged {
                active: false,
            }));
        self.bus.emit(AppEvent::Speech);
    }
}

async fn run_omni_decode_slice(
    http: &reqwest::Client,
    base_url: &str,
    session_dir: &Path,
    stop_flag: &AtomicBool,
) -> anyhow::Result<Option<String>> {
    let resp = http
        .post(format!("{base_url}/v1/stream/decode"))
        .timeout(Duration::from_secs(30))
        .json(&json!({
            "debug_dir": session_dir.display().to_string(),
            "use_tts": false,
        }))
        .send()
        .await?;
    if !resp.status().is_success() {
        bail!("decode HTTP {}", resp.status());
    }

    let mut raw = String::new();
    // Buffer raw bytes and decode only complete lines, so a multi-byte UTF-8 character
    // split across network chunks isn't turned into replacement characters.
    let mut line_buf: Vec<u8> = Vec::new();
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        if stop_flag.load(Ordering::Acquire) {
            break;
        }
        let bytes = chunk?;
        line_buf.extend_from_slice(&bytes);
        while let Some(nl) = line_buf.iter().position(|&b| b == b'\n') {
            let line_bytes: Vec<u8> = line_buf.drain(..=nl).collect();
            let line = String::from_utf8_lossy(&line_bytes);
            if let Some(tok) = extract_omni_sse_token(line.trim()) {
                raw.push_str(&tok);
            }
        }
    }
    let tail = String::from_utf8_lossy(&line_buf);
    if !tail.trim().is_empty()
        && let Some(tok) = extract_omni_sse_token(tail.trim())
    {
        raw.push_str(&tok);
    }

    Ok(clean_omni_duplex_output(&raw))
}

/// Extracts a text token from a single SSE `data: ...` line (or plain JSON line) emitted by
/// `llama-omni-server` / OpenAI-compatible realtime decoders.
pub fn extract_omni_sse_token(line: &str) -> Option<String> {
    let trimmed = line.trim();
    if trimmed.is_empty() || trimmed.starts_with(':') {
        return None;
    }
    let payload = trimmed.strip_prefix("data:").map(str::trim).unwrap_or(trimmed);
    if payload.is_empty() || payload == "[DONE]" {
        return None;
    }
    if let Ok(v) = serde_json::from_str::<Value>(payload) {
        if let Some(s) = v
            .get("text")
            .or_else(|| v.get("token"))
            .or_else(|| v.get("content"))
            .or_else(|| v.get("delta"))
            .and_then(|x| x.as_str())
        {
            return Some(s.to_string());
        }
        if let Some(s) = v
            .pointer("/choices/0/delta/content")
            .or_else(|| v.pointer("/choices/0/message/content"))
            .and_then(|x| x.as_str())
        {
            return Some(s.to_string());
        }
        return None;
    }
    // Non-JSON plain text SSE line
    if trimmed.starts_with("data:") {
        Some(payload.to_string())
    } else {
        None
    }
}

/// Strips MiniCPM-o TDM listen/silent control tokens and internal `<think>...</think>` blocks,
/// returning `None` when the model chose to stay silent (`<|listen|>`).
pub fn clean_omni_duplex_output(raw: &str) -> Option<String> {
    let mut s = raw.to_string();
    // Strip any `<think>...</think>` internal reasoning spans.
    while let Some(start) = s.find("<think>") {
        if let Some(end_rel) = s[start..].find("</think>") {
            s.replace_range(start..start + end_rel + "</think>".len(), "");
        } else {
            s.truncate(start);
            break;
        }
    }
    for ctrl in [
        "<|listen|>",
        "<|silent|>",
        "<|wait|>",
        "<|spk_end|>",
        "<|turn_end|>",
        "<|im_end|>",
        "<|endoftext|>",
    ] {
        s = s.replace(ctrl, "");
    }
    let trimmed = s.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_omni_sse_token_parses_llama_omni_and_openai_shapes() {
        assert_eq!(
            extract_omni_sse_token(r#"data: {"text": "Added "}"#).as_deref(),
            Some("Added ")
        );
        assert_eq!(
            extract_omni_sse_token(r#"data: {"choices":[{"delta":{"content":"slide 3"}}]}"#)
                .as_deref(),
            Some("slide 3")
        );
        assert_eq!(extract_omni_sse_token("data: [DONE]"), None);
        assert_eq!(extract_omni_sse_token(": keepalive"), None);
    }

    #[test]
    fn clean_omni_duplex_output_filters_listen_tokens_and_think_blocks() {
        assert_eq!(clean_omni_duplex_output("<|listen|><|listen|>"), None);
        assert_eq!(
            clean_omni_duplex_output("<think>user is just coughing</think><|listen|>"),
            None
        );
        assert_eq!(
            clean_omni_duplex_output(
                "<think>add chart to slide 2</think>Added the chart to slide 2.<|im_end|>"
            )
            .as_deref(),
            Some("Added the chart to slide 2.")
        );
    }
}
