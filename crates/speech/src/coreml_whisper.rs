//! Apple Neural Engine (Core ML) Whisper runner backed by `whisper.cpp`'s `whisper-server`
//! sidecar (`-DWHISPER_COREML=1`).
//!
//! Architecture:
//! - `superviser-speech` already statically links `transcribe-cpp` (which bundles its own `ggml`
//!   with unprefixed `ggml_*` symbols), so linking `whisper-rs` in-process would cause duplicate
//!   symbol linker failures.
//! - Running a dedicated, crash-isolated `whisper-server` sidecar over `127.0.0.1` avoids all
//!   symbol conflicts, keeps the compiled Core ML encoder + GGML decoder warm in memory across
//!   VAD chunks and live meeting segments, and isolates Apple's Core ML / ANE compiler.
//! - We launch `whisper-server` with `--no-gpu` and `WHISPER_COREML_COMPUTE_UNITS=cpu_and_ane`:
//!   the heavy Whisper audio encoder runs on the Apple Neural Engine via Core ML
//!   (`MLComputeUnitsCPUAndNeuralEngine`), while the lightweight text decoder runs on CPU —
//!   leaving the Metal GPU 100% free for local LLMs.

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use serde::Deserialize;
use transcribe_rs::{
    ModelCapabilities, SpeechModel, TranscribeError, TranscribeOptions, TranscriptionResult,
    TranscriptionSegment,
};

/// Environment variable overriding the `whisper-server` binary path.
pub const WHISPER_SERVER_ENV: &str = "SUPERVISER_WHISPER_SERVER";

/// Environment variable consumed by our bundled `whisper-server` build to pick `MLComputeUnits`.
pub const WHISPER_COREML_UNITS_ENV: &str = "WHISPER_COREML_COMPUTE_UNITS";

/// Bundled resource folder inside `Agent Superviser.app/Contents/Resources/`.
pub const BUNDLED_WHISPER_FOLDER: &str = "whisper.cpp";

pub const SAMPLE_RATE: u32 = 16_000;

const MULTIPART_BOUNDARY: &str = "----SuperviserWhisperCoreMlBoundary9f8a7b6c5d4e";
const STARTUP_TIMEOUT: Duration = Duration::from_secs(120);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(180);
const MAX_STDERR_LINES: usize = 64;

/// Resolved `whisper-server` executable along with its optional `VERSION` tag and discovery source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WhisperServerInfo {
    pub path: PathBuf,
    pub version: Option<String>,
    pub source: String,
}

/// Returns `true` when this machine supports `whisper.cpp` Core ML ANE offload (Apple Silicon
/// macOS), or when [`WHISPER_SERVER_ENV`] is explicitly configured.
pub fn is_supported_platform() -> bool {
    if std::env::var_os(WHISPER_SERVER_ENV).is_some_and(|v| !v.is_empty()) {
        return true;
    }
    cfg!(all(target_os = "macos", target_arch = "aarch64"))
}

/// Derives the Core ML encoder directory path expected by `whisper.cpp` for a GGML `.bin` model,
/// mirroring upstream `whisper_get_coreml_path_encoder()` in `src/whisper.cpp`:
///
/// - Strips the file extension (e.g. `.bin`)
/// - Strips a trailing 5-byte quantization suffix matching `-qx_x` (e.g. `-q5_0`, `-q5_1`, `-q8_0`)
/// - Appends `-encoder.mlmodelc`
pub fn expected_coreml_encoder_path(model_bin: &Path) -> Option<PathBuf> {
    let fname = model_bin.file_name()?.to_str()?;
    let stem = match fname.rfind('.') {
        Some(pos) => &fname[..pos],
        None => fname,
    };
    let base = match stem.rfind('-') {
        Some(pos) => {
            let suffix = &stem[pos..];
            let bytes = suffix.as_bytes();
            if bytes.len() == 5 && bytes[1] == b'q' && bytes[3] == b'_' {
                &stem[..pos]
            } else {
                stem
            }
        }
        None => stem,
    };
    let encoder_name = format!("{base}-encoder.mlmodelc");
    Some(match model_bin.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(encoder_name),
        _ => PathBuf::from(encoder_name),
    })
}

/// Returns `true` if `dir` looks like a compiled Apple Core ML `.mlmodelc` bundle.
pub fn is_valid_mlmodelc_dir(dir: &Path) -> bool {
    dir.is_dir()
        && (dir.join("coremldata.bin").is_file()
            || dir.join("model.mil").is_file()
            || dir.join("model.espresso.net").is_file())
}

/// Validated on-disk layout for a `whisper.cpp` Core ML ANE model (`.bin` + `-encoder.mlmodelc`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WhisperCoreMlLayout {
    pub model_bin: PathBuf,
    pub encoder_mlmodelc: PathBuf,
}

impl WhisperCoreMlLayout {
    /// Resolves a `WhisperCoreMlLayout` from either a direct `.bin` path or a model directory
    /// containing a `.bin` file alongside its matching `*-encoder.mlmodelc` bundle.
    pub fn resolve(path: &Path) -> anyhow::Result<Self> {
        let model_bin = if path.is_file() {
            path.to_path_buf()
        } else if path.is_dir() {
            find_whisper_bin_in_dir(path).with_context(|| {
                format!(
                    "missing Whisper GGML .bin model file in {}",
                    path.display()
                )
            })?
        } else {
            bail!("Whisper Core ML model path does not exist: {}", path.display());
        };

        let encoder_mlmodelc = expected_coreml_encoder_path(&model_bin).ok_or_else(|| {
            anyhow::anyhow!(
                "could not derive Core ML encoder path from {}",
                model_bin.display()
            )
        })?;
        if !is_valid_mlmodelc_dir(&encoder_mlmodelc) {
            bail!(
                "missing compiled Core ML encoder bundle `{}` beside `{}`",
                encoder_mlmodelc
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("*-encoder.mlmodelc"),
                model_bin.display()
            );
        }

        Ok(Self {
            model_bin,
            encoder_mlmodelc,
        })
    }

    pub fn is_valid(path: &Path) -> bool {
        Self::resolve(path).is_ok()
    }
}

fn find_whisper_bin_in_dir(dir: &Path) -> Option<PathBuf> {
    let mut bins: Vec<PathBuf> = std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.is_file()
                && p.extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case("bin"))
                && std::fs::metadata(p).map(|m| m.len() > 0).unwrap_or(false)
        })
        .collect();
    bins.sort();
    bins.into_iter().next()
}

fn read_version_file(dir: &Path) -> Option<String> {
    std::fs::read_to_string(dir.join("VERSION"))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Locates the `whisper-server` executable, checking:
/// 1. [`WHISPER_SERVER_ENV`] (`SUPERVISER_WHISPER_SERVER`)
/// 2. Bundled `Contents/Resources/whisper.cpp/whisper-server` (or dev `app-gpui/binaries/whisper.cpp/`)
/// 3. System `PATH` and standard macOS Homebrew binary directories
pub fn resolve_whisper_server() -> Option<WhisperServerInfo> {
    if let Some(raw) = std::env::var_os(WHISPER_SERVER_ENV).filter(|v| !v.is_empty()) {
        let path = PathBuf::from(raw);
        if path.is_file() {
            let version = path.parent().and_then(read_version_file);
            return Some(WhisperServerInfo {
                path,
                version,
                source: WHISPER_SERVER_ENV.to_string(),
            });
        }
    }

    if let Ok(exe) = std::env::current_exe()
        && let Some(exe_dir) = exe.parent()
    {
        let mut bundled_candidates = vec![
            exe_dir.join("../Resources").join(BUNDLED_WHISPER_FOLDER).join("whisper-server"),
            exe_dir.join(BUNDLED_WHISPER_FOLDER).join("whisper-server"),
        ];
        // Dev convenience: `target/debug/<exe>` or `target/<triple>/debug/<exe>` -> repo `app-gpui/binaries/`
        for ancestor in exe_dir.ancestors().skip(1).take(4) {
            bundled_candidates.push(
                ancestor
                    .join("app-gpui/binaries")
                    .join(BUNDLED_WHISPER_FOLDER)
                    .join("whisper-server"),
            );
        }
        for candidate in bundled_candidates {
            if candidate.is_file() {
                let version = candidate.parent().and_then(read_version_file);
                return Some(WhisperServerInfo {
                    path: candidate,
                    version,
                    source: "bundled".to_string(),
                });
            }
        }
    }

    if let Some(path) = find_on_path("whisper-server") {
        let version = path.parent().and_then(read_version_file);
        return Some(WhisperServerInfo {
            path,
            version,
            source: "system PATH".to_string(),
        });
    }

    None
}

fn find_on_path(program: &str) -> Option<PathBuf> {
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let candidate = dir.join(program);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    #[cfg(target_os = "macos")]
    {
        for dir in ["/opt/homebrew/bin", "/usr/local/bin"] {
            let candidate = Path::new(dir).join(program);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

/// Encodes 16 kHz mono `f32` samples (`-1.0..=1.0`) into an in-memory 16-bit PCM WAV buffer.
pub fn encode_wav_16k_mono_pcm16(samples: &[f32]) -> anyhow::Result<Vec<u8>> {
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: SAMPLE_RATE,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut cursor = std::io::Cursor::new(Vec::with_capacity(44 + samples.len() * 2));
    {
        let mut writer =
            hound::WavWriter::new(&mut cursor, spec).context("initializing WAV header")?;
        for &s in samples {
            let clamped = if s.is_finite() {
                s.clamp(-1.0, 1.0)
            } else {
                0.0
            };
            let pcm = (clamped * i16::MAX as f32).round() as i16;
            writer.write_sample(pcm).context("writing WAV sample")?;
        }
        writer.finalize().context("finalizing WAV buffer")?;
    }
    Ok(cursor.into_inner())
}

/// Builds an RFC 7578 `multipart/form-data` payload for `whisper-server`'s `POST /inference`.
pub fn build_inference_multipart_body(
    wav_bytes: &[u8],
    language: Option<&str>,
    prompt: Option<&str>,
) -> Vec<u8> {
    let mut body = Vec::with_capacity(wav_bytes.len() + 512);

    let push_field = |buf: &mut Vec<u8>, name: &str, value: &str| {
        buf.extend_from_slice(b"--");
        buf.extend_from_slice(MULTIPART_BOUNDARY.as_bytes());
        buf.extend_from_slice(b"\r\nContent-Disposition: form-data; name=\"");
        buf.extend_from_slice(name.as_bytes());
        buf.extend_from_slice(b"\"\r\n\r\n");
        buf.extend_from_slice(value.as_bytes());
        buf.extend_from_slice(b"\r\n");
    };

    // File part
    body.extend_from_slice(b"--");
    body.extend_from_slice(MULTIPART_BOUNDARY.as_bytes());
    body.extend_from_slice(
        b"\r\nContent-Disposition: form-data; name=\"file\"; filename=\"chunk.wav\"\r\nContent-Type: audio/wav\r\n\r\n",
    );
    body.extend_from_slice(wav_bytes);
    body.extend_from_slice(b"\r\n");

    push_field(&mut body, "response_format", "verbose_json");
    push_field(&mut body, "temperature", "0.0");

    let lang = language
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("auto");
    push_field(&mut body, "language", lang);

    if let Some(p) = prompt.map(str::trim).filter(|s| !s.is_empty()) {
        push_field(&mut body, "prompt", p);
    }

    body.extend_from_slice(b"--");
    body.extend_from_slice(MULTIPART_BOUNDARY.as_bytes());
    body.extend_from_slice(b"--\r\n");
    body
}

#[derive(Debug, Deserialize)]
struct WhisperVerboseJson {
    #[serde(default)]
    text: String,
    #[serde(default)]
    segments: Vec<WhisperVerboseSegment>,
}

#[derive(Debug, Deserialize)]
struct WhisperVerboseSegment {
    #[serde(default)]
    start: f32,
    #[serde(default)]
    end: f32,
    #[serde(default)]
    text: String,
}

/// Parses `whisper-server`'s `verbose_json` response body into a [`TranscriptionResult`].
pub fn parse_verbose_json_response(raw: &[u8]) -> anyhow::Result<TranscriptionResult> {
    let parsed: WhisperVerboseJson = serde_json::from_slice(raw)
        .context("parsing whisper-server verbose_json response")?;
    let segments: Vec<TranscriptionSegment> = parsed
        .segments
        .into_iter()
        .filter(|s| !s.text.trim().is_empty())
        .map(|s| {
            let start = if s.start.is_finite() {
                s.start.max(0.0)
            } else {
                0.0
            };
            let end = if s.end.is_finite() {
                s.end.max(start)
            } else {
                start
            };
            TranscriptionSegment {
                start,
                end,
                text: s.text,
            }
        })
        .collect();

    Ok(TranscriptionResult {
        text: parsed.text,
        segments: (!segments.is_empty()).then_some(segments),
    })
}

/// Minimal synchronous HTTP/1.1 client for localhost `whisper-server` (zero extra deps,
/// safe to invoke inside `tokio::task::spawn_blocking`).
#[derive(Debug, Clone)]
pub struct WhisperServerClient {
    addr: SocketAddr,
}

impl WhisperServerClient {
    pub fn new(port: u16) -> Self {
        Self {
            addr: SocketAddr::from(([127, 0, 0, 1], port)),
        }
    }

    pub fn health_ok(&self) -> bool {
        let Ok(mut stream) = TcpStream::connect_timeout(&self.addr, Duration::from_millis(500))
        else {
            return false;
        };
        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
        let req = format!(
            "GET /health HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nConnection: close\r\n\r\n",
            self.addr.port()
        );
        if stream.write_all(req.as_bytes()).is_err() {
            return false;
        }
        matches!(read_http_response(&mut stream), Ok((200, _)))
    }

    pub fn transcribe_samples(
        &self,
        samples: &[f32],
        language: Option<&str>,
        prompt: Option<&str>,
    ) -> anyhow::Result<TranscriptionResult> {
        if samples.is_empty() {
            return Ok(TranscriptionResult {
                text: String::new(),
                segments: None,
            });
        }
        let wav = encode_wav_16k_mono_pcm16(samples)?;
        let body = build_inference_multipart_body(&wav, language, prompt);

        let mut stream = TcpStream::connect_timeout(&self.addr, Duration::from_secs(5))
            .with_context(|| format!("connecting to whisper-server at {}", self.addr))?;
        stream
            .set_read_timeout(Some(REQUEST_TIMEOUT))
            .context("setting whisper-server read timeout")?;
        stream
            .set_write_timeout(Some(Duration::from_secs(30)))
            .context("setting whisper-server write timeout")?;

        let header = format!(
            "POST /inference HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nContent-Type: multipart/form-data; boundary={}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            self.addr.port(),
            MULTIPART_BOUNDARY,
            body.len()
        );
        let mut req = Vec::with_capacity(header.len() + body.len());
        req.extend_from_slice(header.as_bytes());
        req.extend_from_slice(&body);
        stream
            .write_all(&req)
            .context("writing inference request to whisper-server")?;
        stream.flush().ok();

        let (status, resp_body) = read_http_response(&mut stream)
            .context("reading inference response from whisper-server")?;
        if !(200..300).contains(&status) {
            let detail = String::from_utf8_lossy(&resp_body);
            bail!(
                "whisper-server returned HTTP {status}: {}",
                detail.trim().chars().take(300).collect::<String>()
            );
        }
        parse_verbose_json_response(&resp_body)
    }
}

/// Hard cap on localhost `whisper-server` HTTP responses (16 MiB) to avoid unbounded reads.
const MAX_HTTP_RESPONSE_BYTES: u64 = 16 * 1024 * 1024;

fn read_http_response(stream: &mut impl Read) -> anyhow::Result<(u16, Vec<u8>)> {
    let mut raw = Vec::new();
    stream
        .take(MAX_HTTP_RESPONSE_BYTES + 1)
        .read_to_end(&mut raw)
        .context("reading HTTP response")?;
    if raw.len() as u64 > MAX_HTTP_RESPONSE_BYTES {
        bail!(
            "whisper-server HTTP response exceeded {} MiB safety limit",
            MAX_HTTP_RESPONSE_BYTES / (1024 * 1024)
        );
    }
    parse_http_response_bytes(&raw)
}

fn parse_http_response_bytes(raw: &[u8]) -> anyhow::Result<(u16, Vec<u8>)> {
    let header_end = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .context("malformed HTTP response (missing header terminator)")?;
    let header_str = std::str::from_utf8(&raw[..header_end])
        .context("non-UTF-8 HTTP response headers")?;
    let mut lines = header_str.split("\r\n");
    let status_line = lines.next().context("empty HTTP response")?;
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse().ok())
        .with_context(|| format!("invalid HTTP status line: {status_line}"))?;

    let mut is_chunked = false;
    let mut content_length: Option<usize> = None;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim();
            let val = v.trim();
            if key.eq_ignore_ascii_case("transfer-encoding")
                && val.to_ascii_lowercase().contains("chunked")
            {
                is_chunked = true;
            } else if key.eq_ignore_ascii_case("content-length") {
                content_length = val.parse::<usize>().ok();
            }
        }
    }

    let body_slice = &raw[header_end + 4..];
    let body = if is_chunked {
        decode_chunked_body(body_slice)?
    } else if let Some(len) = content_length {
        if body_slice.len() < len {
            bail!(
                "truncated HTTP response body: got {} of {len} bytes",
                body_slice.len()
            );
        }
        body_slice[..len].to_vec()
    } else {
        body_slice.to_vec()
    };
    Ok((status, body))
}

fn decode_chunked_body(mut data: &[u8]) -> anyhow::Result<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let line_end = data
            .windows(2)
            .position(|w| w == b"\r\n")
            .context("malformed chunked HTTP body (missing size CRLF)")?;
        let size_line = std::str::from_utf8(&data[..line_end])
            .context("non-UTF-8 chunk size")?
            .split(';')
            .next()
            .unwrap_or("")
            .trim();
        let chunk_len = usize::from_str_radix(size_line, 16)
            .with_context(|| format!("invalid chunk size `{size_line}`"))?;
        data = &data[line_end + 2..];
        if chunk_len == 0 {
            break;
        }
        let Some(need) = chunk_len.checked_add(2) else {
            bail!("chunked HTTP body size overflow");
        };
        if data.len() < need {
            bail!("truncated chunked HTTP body");
        }
        out.extend_from_slice(&data[..chunk_len]);
        data = &data[need..];
    }
    Ok(out)
}

fn pick_ephemeral_port() -> anyhow::Result<u16> {
    let listener = TcpListener::bind("127.0.0.1:0")
        .context("binding ephemeral localhost port for whisper-server")?;
    let port = listener
        .local_addr()
        .context("reading ephemeral whisper-server port")?
        .port();
    drop(listener);
    Ok(port)
}

fn format_stderr_tail(tail: &Arc<Mutex<VecDeque<String>>>) -> String {
    let guard = tail.lock().unwrap_or_else(|e| e.into_inner());
    guard.iter().cloned().collect::<Vec<_>>().join("\n")
}

fn port_owned_by_child(port: u16, expected_pid: u32) -> bool {
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    if TcpStream::connect_timeout(&addr, Duration::from_millis(100)).is_err() {
        return false;
    }
    #[cfg(target_os = "macos")]
    {
        let lsof = Path::new("/usr/sbin/lsof");
        if !lsof.is_file() {
            return true;
        }
        let Ok(out) = Command::new(lsof)
            .args(["-nP", &format!("-iTCP:{port}"), "-sTCP:LISTEN", "-F", "p"])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
        else {
            return false;
        };
        let stdout = String::from_utf8_lossy(&out.stdout);
        let mut saw_owned = false;
        for line in stdout.lines() {
            if let Some(rest) = line.strip_prefix('p')
                && let Ok(owner_pid) = rest.trim().parse::<u32>()
            {
                let owned = if owner_pid == expected_pid {
                    true
                } else {
                    Command::new("/bin/ps")
                        .args(["-o", "pgid=", "-p", &owner_pid.to_string()])
                        .stdin(Stdio::null())
                        .stderr(Stdio::null())
                        .output()
                        .ok()
                        .and_then(|ps| {
                            String::from_utf8_lossy(&ps.stdout)
                                .trim()
                                .parse::<u32>()
                                .ok()
                        })
                        == Some(expected_pid)
                };
                if !owned {
                    return false;
                }
                saw_owned = true;
            }
        }
        saw_owned
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = expected_pid;
        true
    }
}

/// Loaded `whisper.cpp` Core ML (Apple Neural Engine) speech model supervised via a local
/// `whisper-server` child process.
pub struct WhisperCoreMlModel {
    child: Child,
    client: WhisperServerClient,
    stderr_tail: Arc<Mutex<VecDeque<String>>>,
    stderr_thread: Option<std::thread::JoinHandle<()>>,
    context_hint: Arc<Mutex<Option<String>>>,
    model_bin: PathBuf,
    name: String,
}

impl WhisperCoreMlModel {
    /// Starts a supervised `whisper-server` loading `path` (`.bin` + sibling `-encoder.mlmodelc`)
    /// with Core ML ANE encoder offload and CPU decoding (`--no-gpu`, 0% GPU usage).
    pub fn load(
        path: &Path,
        name: &str,
        context_hint: Arc<Mutex<Option<String>>>,
    ) -> anyhow::Result<Self> {
        if !is_supported_platform() {
            bail!(
                "{name} uses whisper.cpp Core ML (Apple Neural Engine), which is only available on macOS with Apple Silicon."
            );
        }

        let layout = WhisperCoreMlLayout::resolve(path)
            .with_context(|| format!("invalid Whisper Core ML bundle for {name}"))?;

        let server = resolve_whisper_server().ok_or_else(|| {
            anyhow::anyhow!(
                "{name} requires the whisper.cpp Core ML server binary (`whisper-server`), which was not found. \
                 Build it with `./scripts/fetch-whisper-cpp.sh` (or set {WHISPER_SERVER_ENV}), or select a standard Metal Whisper model."
            )
        })?;

        let port = pick_ephemeral_port()?;
        let threads = std::thread::available_parallelism()
            .map(|n| n.get().clamp(1, 6))
            .unwrap_or(4);

        let mut cmd = Command::new(&server.path);
        cmd.arg("--host")
            .arg("127.0.0.1")
            .arg("--port")
            .arg(port.to_string())
            .arg("-m")
            .arg(&layout.model_bin)
            .arg("--no-gpu")
            .arg("--no-language-probabilities")
            .arg("-l")
            .arg("auto")
            .arg("-t")
            .arg(threads.to_string())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());

        // Pin Core ML encoder strictly to CPU + Apple Neural Engine (0% Metal GPU contention
        // alongside local LLMs) unless the user explicitly overrides the env var.
        if std::env::var_os(WHISPER_COREML_UNITS_ENV).is_none() {
            cmd.env(WHISPER_COREML_UNITS_ENV, "cpu_and_ane");
        }

        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
        }

        tracing::info!(
            "starting whisper-server ({}, {}) on 127.0.0.1:{port} for {name} (Core ML ANE encoder + CPU decoder, 0% GPU)",
            server.path.display(),
            server.source
        );

        let mut child = cmd.spawn().with_context(|| {
            format!(
                "spawning whisper-server ({}) for {name}",
                server.path.display()
            )
        })?;

        let stderr_tail: Arc<Mutex<VecDeque<String>>> =
            Arc::new(Mutex::new(VecDeque::with_capacity(MAX_STDERR_LINES)));
        let stderr_thread = child.stderr.take().and_then(|stderr| {
            let tail = stderr_tail.clone();
            std::thread::Builder::new()
                .name("whisper-server-stderr".into())
                .spawn(move || {
                    let reader = BufReader::new(stderr);
                    for line in reader.lines().map_while(Result::ok) {
                        let mut guard = tail.lock().unwrap_or_else(|e| e.into_inner());
                        if guard.len() >= MAX_STDERR_LINES {
                            guard.pop_front();
                        }
                        guard.push_back(line);
                    }
                })
                .ok()
        });

        let client = WhisperServerClient::new(port);
        let mut instance = Self {
            child,
            client,
            stderr_tail,
            stderr_thread,
            context_hint,
            model_bin: layout.model_bin,
            name: name.to_string(),
        };

        let deadline = Instant::now() + STARTUP_TIMEOUT;
        loop {
            if let Ok(Some(status)) = instance.child.try_wait() {
                if let Some(handle) = instance.stderr_thread.take() {
                    let _ = handle.join();
                }
                let logs = format_stderr_tail(&instance.stderr_tail);
                bail!(
                    "whisper-server exited prematurely ({status}) while loading {name}:\n{logs}"
                );
            }
            if port_owned_by_child(port, instance.child.id()) && instance.client.health_ok() {
                let logs = format_stderr_tail(&instance.stderr_tail);
                if logs.contains("Core ML model loaded") {
                    tracing::info!("{name}: Core ML ANE encoder loaded cleanly");
                } else if logs.contains("failed to load Core ML model") {
                    tracing::warn!(
                        "{name}: Core ML encoder failed to load; whisper-server fell back to CPU"
                    );
                }
                return Ok(instance);
            }
            if Instant::now() >= deadline {
                let logs = format_stderr_tail(&instance.stderr_tail);
                bail!(
                    "timed out waiting for whisper-server to load {name} (Core ML ANE compilation):\n{logs}"
                );
            }
            std::thread::sleep(Duration::from_millis(120));
        }
    }
}

impl Drop for WhisperCoreMlModel {
    fn drop(&mut self) {
        if matches!(self.child.try_wait(), Ok(Some(_))) {
            return;
        }
        #[cfg(unix)]
        {
            let pid = self.child.id() as libc::pid_t;
            if pid > 0 {
                // Terminate the dedicated process group cleanly first.
                unsafe {
                    libc::kill(-pid, libc::SIGTERM);
                }
                let deadline = Instant::now() + Duration::from_millis(500);
                while Instant::now() < deadline {
                    if matches!(self.child.try_wait(), Ok(Some(_))) {
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(25));
                }
                unsafe {
                    libc::kill(-pid, libc::SIGKILL);
                }
            }
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl SpeechModel for WhisperCoreMlModel {
    fn capabilities(&self) -> ModelCapabilities {
        ModelCapabilities {
            name: "whisper.cpp (Core ML · ANE)",
            engine_id: "whisper_coreml",
            sample_rate: SAMPLE_RATE,
            languages: crate::catalog::WHISPER_ALL_LANGUAGES,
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
        if let Ok(Some(status)) = self.child.try_wait() {
            if let Some(handle) = self.stderr_thread.take() {
                let _ = handle.join();
            }
            let logs = format_stderr_tail(&self.stderr_tail);
            tracing::warn!(
                "whisper-server for {} stopped unexpectedly ({status}); restarting automatically:\n{logs}",
                self.name
            );
            let restarted =
                Self::load(&self.model_bin, &self.name, Arc::clone(&self.context_hint)).map_err(
                    |err| {
                        TranscribeError::Inference(format!(
                            "whisper-server for {} stopped unexpectedly ({status}) and failed to restart: {err:#}",
                            self.name
                        ))
                    },
                )?;
            *self = restarted;
        }
        let hint = self
            .context_hint
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let prompt = hint
            .as_deref()
            .and_then(crate::engine::compact_context_prompt);
        self.client
            .transcribe_samples(samples, options.language.as_deref(), prompt.as_deref())
            .map_err(|e| TranscribeError::Inference(format!("{e:#}")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn derives_whisper_cpp_coreml_encoder_paths_for_quantized_and_f16_bins() {
        assert_eq!(
            expected_coreml_encoder_path(Path::new("/models/ggml-large-v3-turbo-q5_0.bin")),
            Some(PathBuf::from("/models/ggml-large-v3-turbo-encoder.mlmodelc"))
        );
        assert_eq!(
            expected_coreml_encoder_path(Path::new("/models/ggml-large-v3-turbo.bin")),
            Some(PathBuf::from("/models/ggml-large-v3-turbo-encoder.mlmodelc"))
        );
        assert_eq!(
            expected_coreml_encoder_path(Path::new("/models/ggml-medium-q5_0.bin")),
            Some(PathBuf::from("/models/ggml-medium-encoder.mlmodelc"))
        );
        assert_eq!(
            expected_coreml_encoder_path(Path::new("/models/ggml-small-q5_1.bin")),
            Some(PathBuf::from("/models/ggml-small-encoder.mlmodelc"))
        );
        assert_eq!(
            expected_coreml_encoder_path(Path::new("/models/ggml-base.bin")),
            Some(PathBuf::from("/models/ggml-base-encoder.mlmodelc"))
        );
    }

    #[test]
    fn layout_validates_bin_and_compiled_mlmodelc_bundle() {
        let base = std::env::temp_dir().join(format!(
            "superviser-whisper-coreml-layout-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();

        let bin = base.join("ggml-large-v3-turbo-q5_0.bin");
        std::fs::write(&bin, b"lmgg").unwrap();

        // Missing .mlmodelc must fail validation
        assert!(WhisperCoreMlLayout::resolve(&bin).is_err());
        assert!(WhisperCoreMlLayout::resolve(&base).is_err());

        let enc = base.join("ggml-large-v3-turbo-encoder.mlmodelc");
        std::fs::create_dir_all(&enc).unwrap();
        std::fs::write(enc.join("coremldata.bin"), b"coreml").unwrap();

        let from_file = WhisperCoreMlLayout::resolve(&bin).expect("resolve from .bin");
        assert_eq!(from_file.model_bin, bin);
        assert_eq!(from_file.encoder_mlmodelc, enc);

        let from_dir = WhisperCoreMlLayout::resolve(&base).expect("resolve from dir");
        assert_eq!(from_dir, from_file);

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn encodes_wav_and_parses_chunked_verbose_json_over_localhost() {
        let wav = encode_wav_16k_mono_pcm16(&[0.0, 0.5, -0.5, f32::NAN, 2.0]).unwrap();
        assert_eq!(&wav[..4], b"RIFF");
        assert_eq!(&wav[8..12], b"WAVE");

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let captured = Arc::new(Mutex::new(String::new()));
        let captured_srv = captured.clone();

        let handle = std::thread::spawn(move || {
            // Serve /health then /inference
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut raw = Vec::new();
                let mut tmp = [0u8; 4096];
                let mut expected_total: Option<usize> = None;
                loop {
                    let n = stream.read(&mut tmp).unwrap();
                    if n == 0 {
                        break;
                    }
                    raw.extend_from_slice(&tmp[..n]);
                    if expected_total.is_none()
                        && let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n")
                    {
                        let hdr = String::from_utf8_lossy(&raw[..pos]);
                        let cl = hdr
                            .lines()
                            .find_map(|l| {
                                let (k, v) = l.split_once(':')?;
                                k.trim()
                                    .eq_ignore_ascii_case("content-length")
                                    .then(|| v.trim().parse::<usize>().ok())
                                    .flatten()
                            })
                            .unwrap_or(0);
                        expected_total = Some(pos + 4 + cl);
                    }
                    if let Some(need) = expected_total
                        && raw.len() >= need
                    {
                        break;
                    }
                }
                let req = String::from_utf8_lossy(&raw).to_string();
                if req.starts_with("GET /health ") {
                    let resp = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 15\r\nConnection: close\r\n\r\n{\"status\":\"ok\"}";
                    stream.write_all(resp.as_bytes()).unwrap();
                } else {
                    *captured_srv.lock().unwrap() = req;
                    let json = r#"{"task":"transcribe","language":"no","duration":1.5,"text":" Hei verden","segments":[{"id":0,"start":0.12,"end":1.48,"text":" Hei verden"}]}"#;
                    let chunk = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x}\r\n{}\r\n0\r\n\r\n",
                        json.len(),
                        json
                    );
                    stream.write_all(chunk.as_bytes()).unwrap();
                }
            }
        });

        let client = WhisperServerClient::new(port);
        assert!(client.health_ok());

        let result = client
            .transcribe_samples(&vec![0.0f32; 1600], Some("no"), Some("Aagedal Superviser"))
            .expect("inference should succeed");
        handle.join().unwrap();

        assert_eq!(result.text, " Hei verden");
        let segs = result.segments.expect("segments expected");
        assert_eq!(segs.len(), 1);
        assert!((segs[0].start - 0.12).abs() < 1e-4);
        assert!((segs[0].end - 1.48).abs() < 1e-4);
        assert_eq!(segs[0].text, " Hei verden");

        let req_dump = captured.lock().unwrap();
        assert!(req_dump.contains("POST /inference HTTP/1.1"));
        assert!(req_dump.contains("name=\"language\"\r\n\r\nno\r\n"));
        assert!(req_dump.contains("name=\"prompt\"\r\n\r\nAagedal Superviser\r\n"));
        assert!(req_dump.contains("name=\"response_format\"\r\n\r\nverbose_json\r\n"));
    }

    #[test]
    fn rejects_truncated_content_length_http_response() {
        let truncated = b"HTTP/1.1 200 OK\r\nContent-Length: 50\r\n\r\n{\"text\":\"cut\"}";
        assert!(parse_http_response_bytes(truncated).is_err());
    }
}
