//! Apple Silicon MLX support: `config.json` inspection, KV-cache sizing, runtime discovery,
//! managed venv installation, and supervised OpenAI-compatible MLX server lifecycle.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::catalog::{KvType, Sampling};
use crate::gguf::KvCache;
use crate::hub::RemoteFile;
use crate::paths::Paths;
use crate::runtime::LoadProgress;

/// Overrides which MLX server executable is launched (also allows plugging in a native
/// Swift `mlx-swift-lm` sidecar or custom OpenAI-compatible MLX binary).
pub const BINARY_ENV: &str = "SUPERVISER_MLX_SERVER";

/// Optional bundled folder inside the app bundle (`Contents/Resources/mlx/mlx-server`).
const BUNDLED_FOLDER: &str = "mlx";

/// Extra batch tokens added to sliding-window cache estimates (matching `gguf.rs`).
const SWA_BATCH: u64 = 512;

/// Minimum quantization bit-width allowed by Agent Superviser's quality policy.
pub const MIN_BITS: u32 = 4;

/// Non-chat model architectures (embeddings, speech, vision encoders, diffusion, encoder-only).
const NON_CHAT_ARCHS: &[&str] = &[
    "bert",
    "roberta",
    "xlm-roberta",
    "mpnet",
    "nomic_bert",
    "electra",
    "deberta",
    "deberta-v2",
    "modernbert",
    "whisper",
    "wav2vec2",
    "hubert",
    "bark",
    "clip",
    "siglip",
    "vit",
    "dinov2",
    "flux",
    "stable_diffusion",
    "sdxl",
    "marian",
    "mbart",
    "t5",
    "mt5",
];

/// Files in an MLX model directory that belong to the model weights, config, or tokenizer.
pub fn is_mlx_repo_file(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    let filename = lower.rsplit('/').next().unwrap_or(&lower);
    if filename.starts_with('.') || filename.ends_with(".part") || filename == "manifest.json" {
        return false;
    }
    if matches!(filename, "readme.md" | "license" | "license.txt" | "license.md" | "notice" | "notice.md") {
        return false;
    }
    if filename.ends_with(".safetensors")
        || filename == "model.safetensors.index.json"
        || filename == "weights.safetensors.index.json"
        || filename == "config.json"
        || filename == "generation_config.json"
        || filename == "preprocessor_config.json"
        || filename == "processor_config.json"
        || filename == "video_preprocessor_config.json"
        || filename == "tokenizer.json"
        || filename == "tokenizer_config.json"
        || filename == "tokenizer.model"
        || filename == "special_tokens_map.json"
        || filename == "added_tokens.json"
        || filename == "vocab.json"
        || filename == "merges.txt"
        || filename == "chat_template.json"
        || filename.ends_with(".jinja")
        || filename.ends_with(".tiktoken")
    {
        return true;
    }
    false
}

/// Parsed MLX `config.json` metadata used to validate chat capability, quant policy, and memory fit.
#[derive(Debug, Clone, PartialEq)]
pub struct MlxConfig {
    pub arch: String,
    pub context_length: Option<u64>,
    pub bits: Option<u32>,
    pub quant_label: String,
    pub kv: Option<KvCache>,
}

impl MlxConfig {
    /// Parses a Hugging Face / MLX `config.json`, falling back to `name_hint` (repo or folder name)
    /// when quantization bits aren't explicitly written in the JSON.
    pub fn parse(root: &Value, name_hint: &str) -> anyhow::Result<Self> {
        let obj = root.as_object().context("config.json is not a JSON object")?;
        // Multimodal MLX repos (Gemma 4, Qwen3-VL, Mistral3/Devstral) nest LM params in `text_config`.
        let text = obj.get("text_config").and_then(Value::as_object).unwrap_or(obj);

        let arch = str_field(text, "model_type")
            .or_else(|| str_field(obj, "model_type"))
            .or_else(|| {
                obj.get("architectures")
                    .and_then(Value::as_array)
                    .and_then(|a| a.first())
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
            .unwrap_or_default();

        if arch.is_empty() {
            bail!("config.json has no model_type or architectures");
        }

        let context_length = u64_field(text, "max_position_embeddings")
            .or_else(|| u64_field(obj, "max_position_embeddings"))
            .or_else(|| u64_field(text, "max_sequence_length"))
            .or_else(|| u64_field(text, "n_positions"))
            .or_else(|| u64_field(text, "seq_length"))
            .or_else(|| u64_field(obj, "model_max_length"));

        let (bits, quant_label) = detect_quant(obj, text, name_hint);
        let kv = estimate_kv_cache(text, obj, &arch);

        Ok(Self { arch, context_length, bits, quant_label, kv })
    }

    pub fn is_non_chat(&self) -> bool {
        let lower = self.arch.to_ascii_lowercase();
        NON_CHAT_ARCHS.iter().any(|bad| lower == *bad || lower.contains(bad))
    }

    /// Enforces Agent Superviser's 4-bit minimum quantization policy.
    pub fn is_quant_allowed(&self) -> bool {
        self.bits.is_none_or(|b| b >= MIN_BITS)
    }
}

fn str_field(map: &serde_json::Map<String, Value>, key: &str) -> Option<String> {
    map.get(key).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string)
}

fn u64_field(map: &serde_json::Map<String, Value>, key: &str) -> Option<u64> {
    map.get(key).and_then(|v| {
        v.as_u64()
            .or_else(|| v.as_i64().filter(|&n| n >= 0).map(|n| n as u64))
            .or_else(|| v.as_f64().filter(|&f| f.is_finite() && f >= 0.0).map(|f| f as u64))
    })
}

fn detect_quant(
    root: &serde_json::Map<String, Value>,
    text: &serde_json::Map<String, Value>,
    name_hint: &str,
) -> (Option<u32>, String) {
    for map in [root, text] {
        for key in ["quantization", "quantization_config"] {
            if let Some(q) = map.get(key).and_then(Value::as_object) {
                let mode = q
                    .get("mode")
                    .or_else(|| q.get("quant_method"))
                    .and_then(Value::as_str)
                    .map(str::to_ascii_lowercase);
                if let Some(bits) = u64_field(q, "bits").and_then(|b| u32::try_from(b).ok()) {
                    let label = match mode.as_deref() {
                        Some("mxfp4") => "MLX-MXFP4".to_string(),
                        Some("mxfp8") => "MLX-MXFP8".to_string(),
                        _ => format!("MLX-{bits}bit"),
                    };
                    return (Some(bits), label);
                }
                if matches!(mode.as_deref(), Some("mxfp4")) {
                    return (Some(4), "MLX-MXFP4".to_string());
                }
                if matches!(mode.as_deref(), Some("mxfp8")) {
                    return (Some(8), "MLX-MXFP8".to_string());
                }
            }
        }
    }

    let lower = name_hint.to_ascii_lowercase();
    for (pat, bits, label) in [
        ("mxfp4", 4u32, "MLX-MXFP4"),
        ("mxfp8", 8, "MLX-MXFP8"),
        ("2bit", 2, "MLX-2bit"),
        ("2-bit", 2, "MLX-2bit"),
        ("3bit", 3, "MLX-3bit"),
        ("3-bit", 3, "MLX-3bit"),
        ("4bit", 4, "MLX-4bit"),
        ("4-bit", 4, "MLX-4bit"),
        ("5bit", 5, "MLX-5bit"),
        ("5-bit", 5, "MLX-5bit"),
        ("6bit", 6, "MLX-6bit"),
        ("6-bit", 6, "MLX-6bit"),
        ("8bit", 8, "MLX-8bit"),
        ("8-bit", 8, "MLX-8bit"),
        ("bf16", 16, "MLX-BF16"),
        ("fp16", 16, "MLX-FP16"),
    ] {
        if lower.contains(pat) {
            return (Some(bits), label.to_string());
        }
    }

    let dtype = str_field(text, "dtype")
        .or_else(|| str_field(text, "torch_dtype"))
        .or_else(|| str_field(root, "dtype"))
        .or_else(|| str_field(root, "torch_dtype"))
        .map(|s| s.to_ascii_lowercase());
    match dtype.as_deref() {
        Some("bfloat16") => (Some(16), "MLX-BF16".to_string()),
        Some("float16") => (Some(16), "MLX-FP16".to_string()),
        Some("float32") => (Some(32), "MLX-FP32".to_string()),
        _ => (None, "MLX".to_string()),
    }
}

/// Estimates the 16-bit KV cache (`per_token` + `fixed` sliding-window bytes) from `config.json`.
fn estimate_kv_cache(
    text: &serde_json::Map<String, Value>,
    root: &serde_json::Map<String, Value>,
    arch: &str,
) -> Option<KvCache> {
    const MAX_LAYERS: u64 = 4096;
    const F16: u64 = 2;

    let layers = u64_field(text, "num_hidden_layers").or_else(|| u64_field(root, "num_hidden_layers"))?;
    if layers == 0 || layers > MAX_LAYERS {
        return None;
    }

    // Gemma 4 shares KV caches across the top `num_kv_shared_layers` layers.
    let shared_layers = u64_field(text, "num_kv_shared_layers")
        .or_else(|| u64_field(root, "num_kv_shared_layers"))
        .unwrap_or(0)
        .min(layers);
    let active_layers = layers.saturating_sub(shared_layers);
    if active_layers == 0 {
        return None;
    }

    // Multi-head latent attention (DeepSeek-style).
    if let Some(rank) = u64_field(text, "kv_lora_rank").or_else(|| u64_field(root, "kv_lora_rank")) {
        let rope = u64_field(text, "qk_rope_head_dim").unwrap_or(64);
        let per_layer = rank.checked_mul(2)?.checked_add(rope)?.checked_mul(F16)?;
        return Some(KvCache { per_token: active_layers.checked_mul(per_layer)?, fixed: 0 });
    }

    let heads = u64_field(text, "num_attention_heads").or_else(|| u64_field(root, "num_attention_heads"))?;
    let kv_heads = u64_field(text, "num_key_value_heads")
        .or_else(|| u64_field(root, "num_key_value_heads"))
        .unwrap_or(heads);
    let hidden = u64_field(text, "hidden_size").or_else(|| u64_field(root, "hidden_size")).unwrap_or(0);
    let head_dim = u64_field(text, "head_dim")
        .or_else(|| u64_field(root, "head_dim"))
        .unwrap_or_else(|| hidden / heads.max(1));
    if head_dim == 0 {
        return None;
    }
    let global_head_dim = u64_field(text, "global_head_dim").unwrap_or(head_dim);
    let window = u64_field(text, "sliding_window").or_else(|| u64_field(root, "sliding_window"));
    let window_cells = window.and_then(|w| w.checked_add(SWA_BATCH));

    let layer_types: Option<Vec<&str>> = text
        .get("layer_types")
        .or_else(|| root.get("layer_types"))
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_str).collect());

    let full_interval = u64_field(text, "full_attention_interval");
    let swa_pattern = u64_field(text, "sliding_window_pattern");
    let arch_lower = arch.to_ascii_lowercase();

    let mut cache = KvCache::default();
    for idx in 0..active_layers as usize {
        if let Some(types) = &layer_types
            && let Some(kind) = types.get(idx)
        {
            match *kind {
                "linear_attention" | "mamba" | "mamba2" | "gated_delta_net" | "recurrent" => continue,
                "sliding_attention" => {
                    if let Some(cells) = window_cells {
                        let delta = kv_heads.checked_mul(head_dim)?.checked_mul(2)?.checked_mul(F16)?.checked_mul(cells)?;
                        cache.fixed = cache.fixed.checked_add(delta)?;
                        continue;
                    }
                }
                _ => {
                    let delta = kv_heads.checked_mul(global_head_dim)?.checked_mul(2)?.checked_mul(F16)?;
                    cache.per_token = cache.per_token.checked_add(delta)?;
                    continue;
                }
            }
        }

        // Qwen3.5 hybrid architectures: only every `full_attention_interval`-th layer keeps KV cache.
        if let Some(n) = full_interval
            && n > 0
            && !(idx as u64 + 1).is_multiple_of(n)
        {
            continue;
        }

        let sliding = if let Some(pat) = swa_pattern
            && pat > 0
        {
            !(idx as u64 + 1).is_multiple_of(pat)
        } else {
            (arch_lower == "gpt_oss" || arch_lower == "gpt-oss") && idx % 2 == 0
        };

        if sliding && let Some(cells) = window_cells {
            let delta = kv_heads.checked_mul(head_dim)?.checked_mul(2)?.checked_mul(F16)?.checked_mul(cells)?;
            cache.fixed = cache.fixed.checked_add(delta)?;
        } else {
            let delta = kv_heads.checked_mul(global_head_dim)?.checked_mul(2)?.checked_mul(F16)?;
            cache.per_token = cache.per_token.checked_add(delta)?;
        }
    }
    Some(cache)
}

/// Local MLX folder evaluation result.
#[derive(Debug, Clone)]
pub struct LocalMlxInfo {
    pub config: MlxConfig,
    pub files: Vec<RemoteFile>,
    pub size: u64,
}

/// Validates a local MLX model directory, checking `config.json`, shard completeness, and sizes.
pub fn evaluate_local_dir(dir: &Path, name_hint: &str) -> Result<LocalMlxInfo, String> {
    let config_path = dir.join("config.json");
    let raw = std::fs::read_to_string(&config_path).map_err(|e| format!("unreadable config.json: {e}"))?;
    let json: Value = serde_json::from_str(&raw).map_err(|e| format!("invalid config.json: {e}"))?;
    let config = MlxConfig::parse(&json, name_hint).map_err(|e| e.to_string())?;

    if config.is_non_chat() {
        return Err(format!("{} is not a chat model", config.arch));
    }
    if !config.is_quant_allowed() {
        return Err(format!("{} is below 4-bit", config.quant_label));
    }

    // Verify all shards listed in `model.safetensors.index.json` exist on disk.
    for index_name in ["model.safetensors.index.json", "weights.safetensors.index.json"] {
        let index_path = dir.join(index_name);
        if index_path.is_file()
            && let Ok(text) = std::fs::read_to_string(&index_path)
            && let Ok(idx) = serde_json::from_str::<Value>(&text)
            && let Some(weight_map) = idx.get("weight_map").and_then(Value::as_object)
        {
            let shards: HashSet<&str> = weight_map.values().filter_map(Value::as_str).collect();
            if !shards.is_empty() {
                let present = shards.iter().filter(|s| dir.join(s).is_file()).count();
                if present < shards.len() {
                    return Err(format!("incomplete download ({present} of {} shards)", shards.len()));
                }
            }
        }
    }

    let mut files = Vec::new();
    let mut has_weights = false;
    let entries = std::fs::read_dir(dir).map_err(|e| e.to_string())?;
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else { continue };
        if !is_mlx_repo_file(name) {
            continue;
        }
        if name.to_ascii_lowercase().ends_with(".safetensors") {
            has_weights = true;
        }
        let size = std::fs::metadata(&path).map_err(|e| e.to_string())?.len();
        files.push(RemoteFile { path: name.to_string(), size, sha256: None });
    }
    if !has_weights {
        return Err("no .safetensors weight files found".into());
    }
    files.sort_by(|a, b| a.path.cmp(&b.path));
    let size = files.iter().map(|f| f.size).sum();

    Ok(LocalMlxInfo { config, files, size })
}

/// Which MLX OpenAI-compatible server implementation is being launched.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MlxBackendKind {
    /// Apple's official `mlx_lm.server` (or `python -m mlx_lm.server` / `mlx_lm server`).
    MlxLm,
    /// `vllm-mlx serve` (continuous batching, `--served-model-name`).
    VllmMlx,
    /// Custom or future bundled native Swift `mlx-swift-lm` sidecar.
    Custom,
}

impl MlxBackendKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::MlxLm => "mlx-lm",
            Self::VllmMlx => "vllm-mlx",
            Self::Custom => "MLX sidecar",
        }
    }
}

/// A discovered MLX server invocation on this machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MlxRuntime {
    pub kind: MlxBackendKind,
    pub program: PathBuf,
    /// Leading arguments placed before server flags (e.g. `["-m", "mlx_lm.server"]` or `["server"]`).
    pub prefix_args: Vec<String>,
    /// Human-readable origin (`"managed venv"`, `"PATH"`, `"SUPERVISER_MLX_SERVER"`, `"bundled"`).
    pub source: String,
}

/// Status of the MLX runtime reported to Settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum MlxRuntimeStatus {
    Ready {
        backend: MlxBackendKind,
        label: String,
        source: String,
    },
    NotInstalled {
        has_uv: bool,
        has_python: bool,
    },
    UnsupportedPlatform,
}

/// MLX requires Apple Silicon (macOS on `aarch64`).
pub fn is_supported_platform() -> bool {
    cfg!(all(target_os = "macos", target_arch = "aarch64"))
}

fn classify_binary(path: &Path) -> MlxBackendKind {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("").to_ascii_lowercase();
    if name.contains("vllm-mlx") || name.contains("vllm_mlx") {
        MlxBackendKind::VllmMlx
    } else if name.contains("mlx_lm") || name.contains("mlx-lm") {
        MlxBackendKind::MlxLm
    } else {
        MlxBackendKind::Custom
    }
}

fn venv_has_mlx_lm(venv: &Path) -> bool {
    let lib = venv.join("lib");
    let Ok(entries) = std::fs::read_dir(&lib) else { return false };
    for entry in entries.flatten() {
        let site = entry.path().join("site-packages").join("mlx_lm");
        if site.is_dir() {
            return true;
        }
    }
    false
}

/// Finds the best available MLX server runtime:
/// 1. `SUPERVISER_MLX_SERVER` env override
/// 2. Bundled native sidecar (`binaries/mlx/mlx-server`)
/// 3. App-managed isolated venv (`paths.mlx_venv()`)
/// 4. System `PATH` (`vllm-mlx`, `mlx_lm.server`, `mlx_lm`)
pub fn find_mlx_runtime(paths: &Paths) -> Option<MlxRuntime> {
    if let Some(override_path) = std::env::var_os(BINARY_ENV).filter(|v| !v.is_empty()) {
        let program = PathBuf::from(override_path);
        let kind = classify_binary(&program);
        let prefix_args = if program.file_name().and_then(|n| n.to_str()) == Some("mlx_lm") {
            vec!["server".into()]
        } else {
            Vec::new()
        };
        return Some(MlxRuntime { kind, program, prefix_args, source: BINARY_ENV.into() });
    }

    if let Some(bundled) = crate::paths::bundled_in(BUNDLED_FOLDER, "mlx-server")
        .or_else(|| crate::paths::bundled("mlx-server"))
    {
        return Some(MlxRuntime {
            kind: MlxBackendKind::Custom,
            program: bundled,
            prefix_args: Vec::new(),
            source: "bundled".into(),
        });
    }

    let venv = paths.mlx_venv();
    let venv_bin = venv.join("bin");
    for (bin_name, kind, prefix) in [
        ("vllm-mlx", MlxBackendKind::VllmMlx, Vec::new()),
        ("mlx_lm.server", MlxBackendKind::MlxLm, Vec::new()),
        ("mlx_lm", MlxBackendKind::MlxLm, vec!["server".to_string()]),
    ] {
        let candidate = venv_bin.join(bin_name);
        if candidate.is_file() {
            return Some(MlxRuntime {
                kind,
                program: candidate,
                prefix_args: prefix,
                source: "managed venv".into(),
            });
        }
    }
    let venv_python = venv_bin.join("python3");
    if venv_python.is_file() && venv_has_mlx_lm(&venv) {
        return Some(MlxRuntime {
            kind: MlxBackendKind::MlxLm,
            program: venv_python,
            prefix_args: vec!["-m".into(), "mlx_lm.server".into()],
            source: "managed venv".into(),
        });
    }

    for (bin_name, kind, prefix) in [
        ("vllm-mlx", MlxBackendKind::VllmMlx, Vec::new()),
        ("mlx_lm.server", MlxBackendKind::MlxLm, Vec::new()),
        ("mlx_lm", MlxBackendKind::MlxLm, vec!["server".to_string()]),
    ] {
        if let Some(program) = crate::paths::find_program(bin_name) {
            return Some(MlxRuntime {
                kind,
                program,
                prefix_args: prefix,
                source: "system PATH".into(),
            });
        }
    }

    None
}

fn find_managed_venv_runtime(paths: &Paths) -> Option<MlxRuntime> {
    let venv = paths.mlx_venv();
    let venv_bin = venv.join("bin");
    for (bin_name, kind, prefix) in [
        ("vllm-mlx", MlxBackendKind::VllmMlx, Vec::new()),
        ("mlx_lm.server", MlxBackendKind::MlxLm, Vec::new()),
        ("mlx_lm", MlxBackendKind::MlxLm, vec!["server".to_string()]),
    ] {
        let candidate = venv_bin.join(bin_name);
        if candidate.is_file() {
            return Some(MlxRuntime {
                kind,
                program: candidate,
                prefix_args: prefix,
                source: "managed venv".into(),
            });
        }
    }
    let venv_python = venv_bin.join("python3");
    if venv_python.is_file() && venv_has_mlx_lm(&venv) {
        return Some(MlxRuntime {
            kind: MlxBackendKind::MlxLm,
            program: venv_python,
            prefix_args: vec!["-m".into(), "mlx_lm.server".into()],
            source: "managed venv".into(),
        });
    }
    None
}

pub fn runtime_status(paths: &Paths) -> MlxRuntimeStatus {
    if !is_supported_platform() {
        return MlxRuntimeStatus::UnsupportedPlatform;
    }
    if let Some(rt) = find_mlx_runtime(paths) {
        return MlxRuntimeStatus::Ready {
            backend: rt.kind,
            label: rt.kind.label().to_string(),
            source: rt.source,
        };
    }
    MlxRuntimeStatus::NotInstalled {
        has_uv: crate::paths::find_program("uv").is_some(),
        has_python: crate::paths::find_program("python3").is_some(),
    }
}

/// Installs `mlx-lm` into an isolated app-managed virtual environment (`paths.mlx_venv()`),
/// preferring `uv` when available and falling back to `python3 -m venv` + `pip`.
pub async fn install_managed_runtime(paths: &Paths) -> anyhow::Result<MlxRuntime> {
    if !is_supported_platform() {
        bail!("MLX requires a Mac with Apple Silicon.");
    }
    static INSTALL_LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();
    let _guard = INSTALL_LOCK.get_or_init(|| tokio::sync::Mutex::new(())).lock().await;
    let venv = paths.mlx_venv();
    if let Some(parent) = venv.parent() {
        std::fs::create_dir_all(parent)?;
    }

    if let Some(uv) = crate::paths::find_program("uv") {
        tracing::info!("installing mlx-lm into {} via uv", venv.display());
        let create = tokio::process::Command::new(&uv)
            .args(["venv", "--clear"])
            .arg(&venv)
            .output()
            .await
            .context("creating MLX virtual environment with uv")?;
        if !create.status.success() {
            bail!(
                "uv venv failed: {}",
                String::from_utf8_lossy(&create.stderr).trim()
            );
        }
        let py = venv.join("bin").join("python");
        let install = tokio::process::Command::new(&uv)
            .args(["pip", "install", "--python"])
            .arg(&py)
            .arg("mlx-lm")
            .output()
            .await
            .context("installing mlx-lm with uv")?;
        if !install.status.success() {
            bail!(
                "uv pip install mlx-lm failed: {}",
                String::from_utf8_lossy(&install.stderr).trim()
            );
        }
    } else if let Some(python) = crate::paths::find_program("python3") {
        tracing::info!("installing mlx-lm into {} via python3 -m venv", venv.display());
        let create = tokio::process::Command::new(&python)
            .args(["-m", "venv", "--clear"])
            .arg(&venv)
            .output()
            .await
            .context("creating MLX virtual environment with python3")?;
        if !create.status.success() {
            bail!(
                "python3 -m venv failed: {}",
                String::from_utf8_lossy(&create.stderr).trim()
            );
        }
        let pip = venv.join("bin").join("pip");
        let install = tokio::process::Command::new(&pip)
            .args(["install", "--upgrade", "mlx-lm"])
            .output()
            .await
            .context("installing mlx-lm with pip")?;
        if !install.status.success() {
            bail!(
                "pip install mlx-lm failed: {}",
                String::from_utf8_lossy(&install.stderr).trim()
            );
        }
    } else {
        bail!("Neither `uv` nor `python3` was found on PATH. Install `uv` (`brew install uv`) or Python 3 first.");
    }

    find_managed_venv_runtime(paths).context("mlx-lm installed, but no mlx_lm.server executable was found in the venv")
}

#[derive(Debug, Clone)]
pub struct MlxServerConfig {
    pub runtime: MlxRuntime,
    pub model_dir: PathBuf,
    pub alias: String,
    pub context: u64,
    pub port: u16,
    pub api_key_file: PathBuf,
    pub log_file: PathBuf,
    pub sampling: Option<Sampling>,
    pub kv: KvType,
}

/// Builds the CLI arguments for the selected MLX backend.
pub fn args(config: &MlxServerConfig) -> Vec<String> {
    let mut out = config.runtime.prefix_args.clone();
    match config.runtime.kind {
        MlxBackendKind::MlxLm => {
            out.extend([
                "--model".into(),
                config.model_dir.display().to_string(),
                "--host".into(),
                "127.0.0.1".into(),
                "--port".into(),
                config.port.to_string(),
                "--log-level".into(),
                "INFO".into(),
            ]);
            if config.kv == KvType::Q8 {
                out.extend(["--kv-bits".into(), "8".into()]);
            }
            if let Some(s) = config.sampling {
                out.extend(["--temp".into(), s.temperature.to_string()]);
                out.extend(["--top-p".into(), s.top_p.to_string()]);
                if s.top_k > 0 {
                    out.extend(["--top-k".into(), s.top_k.to_string()]);
                }
                if s.min_p > 0.0 {
                    out.extend(["--min-p".into(), s.min_p.to_string()]);
                }
            }
        }
        MlxBackendKind::VllmMlx => {
            out.extend([
                "serve".into(),
                config.model_dir.display().to_string(),
                "--host".into(),
                "127.0.0.1".into(),
                "--port".into(),
                config.port.to_string(),
                "--served-model-name".into(),
                config.alias.clone(),
            ]);
        }
        MlxBackendKind::Custom => {
            out.extend([
                "--model".into(),
                config.model_dir.display().to_string(),
                "--alias".into(),
                config.alias.clone(),
                "--host".into(),
                "127.0.0.1".into(),
                "--port".into(),
                config.port.to_string(),
                "--api-key-file".into(),
                config.api_key_file.display().to_string(),
            ]);
        }
    }
    out
}

/// Estimates MLX server loading progress from its log output.
pub fn parse_load_progress(log: &str) -> LoadProgress {
    let lower = log.to_ascii_lowercase();
    let mut fraction: f32 = 0.06;
    let mut stage = "Starting MLX server…".to_string();

    if lower.contains("loading model") || lower.contains("fetching") || lower.contains("config.json") {
        fraction = fraction.max(0.25);
        stage = "Loading MLX weights…".into();
    }
    if lower.contains("tokenizer") || lower.contains("chat template") {
        fraction = fraction.max(0.65);
        stage = "Initializing tokenizer…".into();
    }
    if lower.contains("starting httpd")
        || lower.contains("uvicorn running")
        || lower.contains("server is listening")
        || lower.contains("serving on")
    {
        fraction = fraction.max(0.95);
        stage = "Finishing startup…".into();
    }

    LoadProgress { fraction: fraction.clamp(0.0, 0.99), stage }
}

pub struct MlxServer {
    child: tokio::process::Child,
    pub kind: MlxBackendKind,
    pub port: u16,
    pub alias: String,
    pub context: u64,
    api_key: Option<String>,
    client: reqwest::Client,
    log_file: PathBuf,
}

impl MlxServer {
    pub async fn start(config: MlxServerConfig) -> anyhow::Result<Self> {
        if let Some(parent) = config.log_file.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let api_key = std::fs::read_to_string(&config.api_key_file)
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let log = std::fs::File::create(&config.log_file)?;
        let mut cmd = tokio::process::Command::new(&config.runtime.program);
        cmd.args(args(&config))
            // Keep MLX servers strictly offline so they never download unverified weights at runtime.
            .env("HF_HUB_OFFLINE", "1")
            .env("TRANSFORMERS_OFFLINE", "1")
            .env("TOKENIZERS_PARALLELISM", "false")
            .stdin(Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log)
            .kill_on_drop(true);
        // Pass the upstream API key via environment (never CLI args, so it stays out of `ps`)
        // for vllm-mlx / OpenAI-compatible MLX servers that honor `VLLM_API_KEY`.
        if let Some(key) = &api_key
            && matches!(config.runtime.kind, MlxBackendKind::VllmMlx)
        {
            cmd.env("VLLM_API_KEY", key);
        }
        #[cfg(unix)]
        cmd.process_group(0);
        let child = cmd
            .spawn()
            .with_context(|| format!("starting {}", config.runtime.program.display()))?;
        Ok(Self {
            child,
            kind: config.runtime.kind,
            port: config.port,
            alias: config.alias,
            context: config.context,
            api_key,
            client: reqwest::Client::new(),
            log_file: config.log_file,
        })
    }

    fn authorized(&self, request: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        match &self.api_key {
            Some(key) => request.bearer_auth(key),
            None => request,
        }
    }

    pub fn base_url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    /// Model name the guard should substitute into forwarded request bodies so the MLX server
    /// always routes to its preloaded local weights (and can never dynamically pull a remote repo).
    pub fn upstream_model_override(&self) -> Option<&'static str> {
        match self.kind {
            MlxBackendKind::MlxLm => Some("default_model"),
            MlxBackendKind::VllmMlx | MlxBackendKind::Custom => None,
        }
    }

    /// Waits until the MLX server answers 200 on `/health` or `/v1/models`, or exits.
    pub async fn wait_ready_with_progress(
        &mut self,
        timeout: Duration,
        mut on_progress: impl FnMut(LoadProgress),
    ) -> anyhow::Result<()> {
        let health_url = format!("{}/health", self.base_url());
        let models_url = format!("{}/v1/models", self.base_url());
        let start = Instant::now();
        let mut last_frac: f32 = -1.0;
        let mut last_stage = String::new();
        loop {
            if let Some(status) = self.child.try_wait()? {
                bail!("{} exited while loading ({status})", self.kind.label());
            }
            for url in [&health_url, &models_url] {
                if let Ok(resp) = self.authorized(self.client.get(url).timeout(Duration::from_secs(2))).send().await
                    && resp.status().is_success()
                {
                    return Ok(());
                }
            }
            if let Ok(log) = crate::runtime::read_log_tail(&self.log_file, 128 * 1024) {
                let mut progress = parse_load_progress(&log);
                if progress.fraction < last_frac {
                    progress.fraction = last_frac;
                }
                if (progress.fraction - last_frac) >= 0.01 || progress.stage != last_stage {
                    last_frac = progress.fraction;
                    last_stage = progress.stage.clone();
                    on_progress(progress);
                }
            }
            if start.elapsed() > timeout {
                bail!("{} did not load the model within {}s", self.kind.label(), timeout.as_secs());
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }

    pub fn pid(&self) -> Option<u32> {
        self.child.id()
    }

    pub fn is_running(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    pub async fn stop(&mut self) {
        crate::runtime::stop_child_group(&mut self.child).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_standard_qwen_mlx_config_and_kv_cache() {
        let cfg = json!({
            "model_type": "qwen3",
            "hidden_size": 4096,
            "num_hidden_layers": 36,
            "num_attention_heads": 32,
            "num_key_value_heads": 8,
            "head_dim": 128,
            "max_position_embeddings": 131072,
            "quantization": { "group_size": 64, "bits": 4 }
        });
        let parsed = MlxConfig::parse(&cfg, "mlx-community/Qwen3-8B-4bit").unwrap();
        assert_eq!(parsed.arch, "qwen3");
        assert_eq!(parsed.context_length, Some(131_072));
        assert_eq!(parsed.bits, Some(4));
        assert_eq!(parsed.quant_label, "MLX-4bit");
        assert!(parsed.is_quant_allowed());
        assert!(!parsed.is_non_chat());
        // 36 layers * 8 kv_heads * 128 head_dim * 2 (K+V) * 2 bytes (f16) = 147,456 bytes/token
        assert_eq!(parsed.kv, Some(KvCache { per_token: 36 * 8 * 128 * 4, fixed: 0 }));
    }

    #[test]
    fn parses_nested_vlm_and_sliding_window_and_rejects_low_bit() {
        let gemma4 = json!({
            "model_type": "gemma4",
            "text_config": {
                "model_type": "gemma4_text",
                "num_hidden_layers": 30,
                "num_kv_shared_layers": 6,
                "num_attention_heads": 16,
                "num_key_value_heads": 4,
                "head_dim": 256,
                "global_head_dim": 512,
                "sliding_window": 1024,
                "sliding_window_pattern": 6,
                "max_position_embeddings": 131072
            },
            "quantization": { "bits": 4, "mode": "mxfp4" }
        });
        let parsed = MlxConfig::parse(&gemma4, "mlx-community/gemma-4-12b-it-mxfp4").unwrap();
        assert_eq!(parsed.quant_label, "MLX-MXFP4");
        assert!(parsed.is_quant_allowed());
        let kv = parsed.kv.unwrap();
        // 24 active layers: 4 full (indices 5,11,17,23) with global_head_dim=512, 20 sliding with head_dim=256
        assert_eq!(kv.per_token, 4 * 4 * 512 * 4);
        assert_eq!(kv.fixed, 20 * 4 * 256 * 4 * (1024 + SWA_BATCH));

        let low_bit = json!({
            "model_type": "qwen3",
            "num_hidden_layers": 32,
            "num_attention_heads": 32,
            "hidden_size": 4096,
            "max_position_embeddings": 65536,
            "quantization": { "bits": 3 }
        });
        let low = MlxConfig::parse(&low_bit, "mlx-community/Qwen3-8B-3bit").unwrap();
        assert!(!low.is_quant_allowed());
        assert_eq!(low.quant_label, "MLX-3bit");
    }

    #[test]
    fn parses_hybrid_layer_types_for_qwen35() {
        let hybrid = json!({
            "model_type": "qwen3_5",
            "num_hidden_layers": 4,
            "num_attention_heads": 16,
            "num_key_value_heads": 4,
            "head_dim": 128,
            "max_position_embeddings": 262144,
            "layer_types": ["linear_attention", "linear_attention", "linear_attention", "full_attention"],
            "quantization": { "bits": 4 }
        });
        let parsed = MlxConfig::parse(&hybrid, "mlx-community/Qwen3.5-9B-4bit").unwrap();
        // Only 1 full_attention layer keeps variable KV cache.
        assert_eq!(parsed.kv, Some(KvCache { per_token: 4 * 128 * 4, fixed: 0 }));
    }

    #[test]
    fn evaluates_local_mlx_dir_and_catches_missing_shards() {
        let dir = std::env::temp_dir().join(format!("superviser-mlx-eval-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let cfg = json!({
            "model_type": "qwen3",
            "hidden_size": 2048,
            "num_hidden_layers": 24,
            "num_attention_heads": 16,
            "num_key_value_heads": 4,
            "max_position_embeddings": 65536,
            "quantization": { "bits": 4 }
        });
        std::fs::write(dir.join("config.json"), cfg.to_string()).unwrap();
        std::fs::write(dir.join("model-00001-of-00002.safetensors"), vec![0u8; 64]).unwrap();
        let idx = json!({
            "weight_map": {
                "a": "model-00001-of-00002.safetensors",
                "b": "model-00002-of-00002.safetensors"
            }
        });
        std::fs::write(dir.join("model.safetensors.index.json"), idx.to_string()).unwrap();

        // Missing shard 2 is caught.
        let err = evaluate_local_dir(&dir, "Qwen3-4bit").unwrap_err();
        assert!(err.contains("incomplete download"), "got: {err}");

        // Adding shard 2 succeeds.
        std::fs::write(dir.join("model-00002-of-00002.safetensors"), vec![0u8; 64]).unwrap();
        let info = evaluate_local_dir(&dir, "Qwen3-4bit").unwrap();
        assert_eq!(info.config.quant_label, "MLX-4bit");
        assert!(info.size >= 128);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn builds_mlx_lm_and_vllm_mlx_args() {
        let cfg = MlxServerConfig {
            runtime: MlxRuntime {
                kind: MlxBackendKind::MlxLm,
                program: "/venv/bin/mlx_lm.server".into(),
                prefix_args: Vec::new(),
                source: "managed venv".into(),
            },
            model_dir: "/models/qwen3-4bit".into(),
            alias: "qwen3-4bit-mlx".into(),
            context: 65536,
            port: 9001,
            api_key_file: "/keys/up".into(),
            log_file: "/logs/mlx.log".into(),
            sampling: Some(Sampling {
                temperature: 0.7,
                top_p: 0.9,
                top_k: 20,
                min_p: 0.05,
                presence_penalty: 0.0,
                repeat_penalty: 1.0,
            }),
            kv: KvType::Q8,
        };
        let built = args(&cfg);
        for pair in [
            ["--model", "/models/qwen3-4bit"],
            ["--host", "127.0.0.1"],
            ["--port", "9001"],
            ["--kv-bits", "8"],
            ["--temp", "0.7"],
            ["--top-p", "0.9"],
            ["--top-k", "20"],
            ["--min-p", "0.05"],
        ] {
            assert!(built.windows(2).any(|w| w == pair), "{pair:?} in {built:?}");
        }

        let vllm = args(&MlxServerConfig {
            runtime: MlxRuntime {
                kind: MlxBackendKind::VllmMlx,
                program: "/usr/local/bin/vllm-mlx".into(),
                prefix_args: Vec::new(),
                source: "system PATH".into(),
            },
            ..cfg
        });
        assert_eq!(vllm[0], "serve");
        assert_eq!(vllm[1], "/models/qwen3-4bit");
        assert!(vllm.windows(2).any(|w| w == ["--served-model-name", "qwen3-4bit-mlx"]));

        let custom = args(&MlxServerConfig {
            runtime: MlxRuntime {
                kind: MlxBackendKind::Custom,
                program: "/opt/bin/mlx-server".into(),
                prefix_args: Vec::new(),
                source: "SUPERVISER_MLX_SERVER".into(),
            },
            ..MlxServerConfig {
                runtime: MlxRuntime {
                    kind: MlxBackendKind::Custom,
                    program: "/opt/bin/mlx-server".into(),
                    prefix_args: Vec::new(),
                    source: "SUPERVISER_MLX_SERVER".into(),
                },
                model_dir: "/models/qwen3-4bit".into(),
                alias: "qwen3-4bit-mlx".into(),
                context: 65536,
                port: 9001,
                api_key_file: "/keys/up".into(),
                log_file: "/logs/mlx.log".into(),
                sampling: None,
                kv: KvType::Q8,
            }
        });
        assert!(custom.windows(2).any(|w| w == ["--api-key-file", "/keys/up"]));
    }

    #[test]
    fn parses_mlx_load_progress_stages_monotonically() {
        let p0 = parse_load_progress("");
        let p1 = parse_load_progress("INFO loading model weights from disk\n");
        let p2 = parse_load_progress("INFO loading model\nINFO initialized tokenizer\n");
        let p3 = parse_load_progress("INFO tokenizer ready\nINFO Starting httpd at 127.0.0.1:9001\n");
        assert!(p0.fraction < p1.fraction);
        assert!(p1.fraction < p2.fraction);
        assert!(p2.fraction < p3.fraction);
        assert!(p3.fraction <= 0.99);
    }
}
