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
        || filename == "packed_quant_config.json"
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
    /// True when `config.json` includes a `vision_config` block (e.g. Qwen4, Gemma 4, Qwen3-VL).
    pub has_vision: bool,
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

        const MAX_REASONABLE_CONTEXT: u64 = 64_000_000;
        let ctx_field = |map: &serde_json::Map<String, Value>, key: &str| {
            u64_field(map, key).filter(|&n| (1..=MAX_REASONABLE_CONTEXT).contains(&n))
        };
        let context_length = ctx_field(text, "max_position_embeddings")
            .or_else(|| ctx_field(obj, "max_position_embeddings"))
            .or_else(|| ctx_field(text, "max_sequence_length"))
            .or_else(|| ctx_field(obj, "max_sequence_length"))
            .or_else(|| ctx_field(text, "n_positions"))
            .or_else(|| ctx_field(text, "seq_length"))
            .or_else(|| ctx_field(text, "model_max_length"))
            .or_else(|| ctx_field(obj, "model_max_length"));

        let (bits, quant_label) = detect_quant(obj, text, name_hint);
        let kv = estimate_kv_cache(text, obj, &arch);
        let has_vision = obj.get("vision_config").is_some_and(Value::is_object);

        Ok(Self { arch, context_length, bits, quant_label, kv, has_vision })
    }

    pub fn is_non_chat(&self) -> bool {
        let lower = self.arch.to_ascii_lowercase();
        let tokens: Vec<&str> = lower
            .split(|c: char| !c.is_ascii_alphanumeric())
            .filter(|t| !t.is_empty())
            .collect();
        const CLASS_SUFFIXES: &[&str] = &[
            "for", "model", "encoder", "decoder", "lm", "vision", "audio", "text",
        ];
        NON_CHAT_ARCHS.iter().any(|bad| {
            if lower == *bad {
                return true;
            }
            let bad_tokens: Vec<&str> = bad
                .split(|c: char| !c.is_ascii_alphanumeric())
                .filter(|t| !t.is_empty())
                .collect();
            if !bad_tokens.is_empty()
                && tokens.windows(bad_tokens.len()).any(|w| w == bad_tokens.as_slice())
            {
                return true;
            }
            if let Some(rest) = lower.strip_prefix(bad)
                && CLASS_SUFFIXES.iter().any(|s| rest.starts_with(s))
            {
                return true;
            }
            false
        })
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
            .or_else(|| {
                v.as_f64()
                    .filter(|&f| f.is_finite() && f >= 0.0 && f < (u64::MAX as f64) && f.fract() == 0.0)
                    .map(|f| f as u64)
            })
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
                        Some("nvfp4") => "MLX-NVFP4".to_string(),
                        Some("mxfp8") => "MLX-MXFP8".to_string(),
                        _ => format!("MLX-{bits}bit"),
                    };
                    return (Some(bits), label);
                }
                if matches!(mode.as_deref(), Some("mxfp4")) {
                    return (Some(4), "MLX-MXFP4".to_string());
                }
                if matches!(mode.as_deref(), Some("nvfp4")) {
                    return (Some(4), "MLX-NVFP4".to_string());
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
        ("nvfp4", 4, "MLX-NVFP4"),
        ("mxfp8", 8, "MLX-MXFP8"),
        ("32bit", 32, "MLX-FP32"),
        ("32-bit", 32, "MLX-FP32"),
        ("16bit", 16, "MLX-FP16"),
        ("16-bit", 16, "MLX-FP16"),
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
        ("fp32", 32, "MLX-FP32"),
    ] {
        if contains_quant_hint(&lower, pat) {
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

/// Matches a quantization hint token on word/digit boundaries so `"32bit"` does not match
/// `"2bit"` and `"16bit"` does not match `"6bit"`.
fn contains_quant_hint(haystack: &str, needle: &str) -> bool {
    let bytes = haystack.as_bytes();
    let starts_digit = needle.as_bytes().first().is_some_and(u8::is_ascii_digit);
    let mut from = 0;
    while let Some(pos) = haystack[from..].find(needle) {
        let start = from + pos;
        let end = start + needle.len();
        let before_ok = start == 0
            || if starts_digit {
                !bytes[start - 1].is_ascii_digit()
            } else {
                !bytes[start - 1].is_ascii_alphanumeric()
            };
        let after_ok = end == bytes.len() || !bytes[end].is_ascii_alphanumeric();
        if before_ok && after_ok {
            return true;
        }
        from = start + 1;
    }
    false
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

    // Multi-head latent attention (DeepSeek-style, including DSA sparse indexer cache if present).
    if let Some(rank) = u64_field(text, "kv_lora_rank").or_else(|| u64_field(root, "kv_lora_rank")) {
        let rope = u64_field(text, "qk_rope_head_dim").unwrap_or(64);
        let dsa_index = u64_field(text, "index_head_dim")
            .or_else(|| u64_field(text, "indexer_head_dim"))
            .unwrap_or(0);
        let per_layer = rank
            .checked_mul(2)?
            .checked_add(rope)?
            .checked_add(dsa_index)?
            .checked_mul(F16)?;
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
    let swa_kv_heads = u64_field(text, "swa_num_key_value_heads")
        .or_else(|| u64_field(root, "swa_num_key_value_heads"))
        .unwrap_or(kv_heads);
    let swa_head_dim = u64_field(text, "swa_head_dim")
        .or_else(|| u64_field(root, "swa_head_dim"))
        .unwrap_or(head_dim);
    let window = u64_field(text, "sliding_window")
        .filter(|&w| w > 0)
        .or_else(|| u64_field(root, "sliding_window").filter(|&w| w > 0))
        .or_else(|| u64_field(text, "sliding_window_size").filter(|&w| w > 0))
        .or_else(|| u64_field(root, "sliding_window_size").filter(|&w| w > 0));
    let window_cells = match window {
        Some(w) => Some(w.checked_add(SWA_BATCH)?),
        None => None,
    };

    // Explicit local sliding-window layer indices (e.g. `inkling2_loop` `local_layer_ids`).
    let local_layer_ids: Option<std::collections::HashSet<usize>> = text
        .get("local_layer_ids")
        .or_else(|| root.get("local_layer_ids"))
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_u64)
                .filter_map(|v| usize::try_from(v).ok())
                .collect::<std::collections::HashSet<_>>()
        })
        .filter(|set| !set.is_empty());

    // Looped models (`inkling2_loop`) execute layers `core_start..core_end` `num_passes` times
    // and keep a separate KV cache entry per pass (matching `gguf.rs`).
    const MAX_LOOP_COUNT: u64 = 64;
    let mut slots: Vec<usize> = (0..active_layers as usize).collect();
    if let Some(loop_cfg) = text
        .get("loop_config")
        .or_else(|| root.get("loop_config"))
        .and_then(Value::as_object)
        && let (Some(start), Some(end), Some(passes)) = (
            u64_field(loop_cfg, "core_start"),
            u64_field(loop_cfg, "core_end"),
            u64_field(loop_cfg, "num_passes"),
        )
    {
        if passes > MAX_LOOP_COUNT {
            return None;
        }
        let start = usize::try_from(start).ok()?;
        let end = usize::try_from(end).ok()?.min(active_layers as usize);
        if start < end && passes > 1 {
            for _ in 1..passes {
                slots.extend(start..end);
            }
        }
    }

    // Sparse-attention block indexer cache per full-attention layer (e.g. Qwen4 QSA stores raw keys
    // and pooled block keys in the indexer cache alongside the main attention KV cache).
    let indexer_per_token = u64_field(text, "indexer_head_dim")
        .or_else(|| u64_field(root, "indexer_head_dim"))
        .and_then(|dim| {
            let idx_kv = u64_field(text, "indexer_kv_heads")
                .or_else(|| u64_field(root, "indexer_kv_heads"))
                .unwrap_or(1);
            idx_kv.checked_mul(dim)?.checked_mul(2)?.checked_mul(F16)
        })
        .unwrap_or(0);

    let layer_types: Option<Vec<&str>> = text
        .get("layer_types")
        .or_else(|| root.get("layer_types"))
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_str).collect::<Vec<_>>())
        .filter(|arr| !arr.is_empty());

    let arch_lower = arch.to_ascii_lowercase();
    // Qwen4 (`qwen4_exp`) defaults to 1 full/sparse QSA layer every 4 layers when `layer_types`
    // and `full_attention_interval` are omitted from `config.json`.
    let full_interval = u64_field(text, "full_attention_interval")
        .or_else(|| u64_field(root, "full_attention_interval"))
        .or_else(|| (layer_types.is_none() && arch_lower.starts_with("qwen4")).then_some(4));
    let swa_pattern = u64_field(text, "sliding_window_pattern");

    let mut cache = KvCache::default();
    for idx in slots {
        if let Some(types) = &layer_types
            && let Some(kind) = types.get(idx)
        {
            match *kind {
                "linear_attention" | "mamba" | "mamba2" | "gated_delta_net" | "recurrent" => continue,
                "sliding_attention" => {
                    if let Some(cells) = window_cells {
                        let delta = swa_kv_heads
                            .checked_mul(swa_head_dim)?
                            .checked_mul(2)?
                            .checked_mul(F16)?
                            .checked_mul(cells)?;
                        cache.fixed = cache.fixed.checked_add(delta)?;
                        continue;
                    }
                }
                _ => {
                    let delta = kv_heads
                        .checked_mul(global_head_dim)?
                        .checked_mul(2)?
                        .checked_mul(F16)?
                        .checked_add(indexer_per_token)?;
                    cache.per_token = cache.per_token.checked_add(delta)?;
                    continue;
                }
            }
        }

        // Qwen3.5 / Qwen4 hybrid architectures: only every `full_attention_interval`-th layer keeps KV cache.
        if let Some(n) = full_interval
            && n > 0
            && !(idx as u64 + 1).is_multiple_of(n)
        {
            continue;
        }

        let sliding = if let Some(local_ids) = &local_layer_ids {
            local_ids.contains(&idx)
        } else if let Some(pat) = swa_pattern
            && pat > 0
        {
            !(idx as u64 + 1).is_multiple_of(pat)
        } else {
            (arch_lower == "gpt_oss" || arch_lower == "gpt-oss") && idx % 2 == 0
        };

        if sliding && let Some(cells) = window_cells {
            let delta = swa_kv_heads
                .checked_mul(swa_head_dim)?
                .checked_mul(2)?
                .checked_mul(F16)?
                .checked_mul(cells)?;
            cache.fixed = cache.fixed.checked_add(delta)?;
        } else {
            let delta = kv_heads
                .checked_mul(global_head_dim)?
                .checked_mul(2)?
                .checked_mul(F16)?
                .checked_add(indexer_per_token)?;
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
    let size = files.iter().fold(0u64, |acc, f| acc.saturating_add(f.size));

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
    /// Human-readable origin (`"auto-updated"`, `"managed venv"`, `"bundled"`, `"system PATH"`, `"SUPERVISER_MLX_SERVER"`).
    pub source: String,
    /// Detected `mlx-lm` version when known (e.g. `"0.30.4"`).
    pub version: Option<String>,
    /// Detected core `mlx` version when known (e.g. `"0.33.0"`).
    pub mlx_version: Option<String>,
}

/// Status of the MLX runtime reported to Settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum MlxRuntimeStatus {
    Ready {
        backend: MlxBackendKind,
        label: String,
        source: String,
        version: Option<String>,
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

/// Parses a dotted Python / SemVer string (e.g. `"0.30.4"`, `"v0.30.4.post1"`) into comparable
/// numeric components.
pub fn parse_version_parts(raw: &str) -> Option<Vec<u64>> {
    let trimmed = raw.trim().trim_start_matches(['v', 'V']);
    if trimmed.is_empty() {
        return None;
    }
    let mut parts = Vec::new();
    for seg in trimmed.split('.') {
        let digits: String = seg.chars().take_while(|c| c.is_ascii_digit()).collect();
        if digits.is_empty() {
            break;
        }
        parts.push(digits.parse::<u64>().ok()?);
    }
    if parts.is_empty() { None } else { Some(parts) }
}

/// Extracts PEP-440 pre/dev/post stage ordering `(rank, num)` after the numeric release segments:
/// `dev` (0) < `a` (1) < `b` (2) < `rc` (3) < final release (4) < `post` (5).
fn version_stage(raw: &str) -> (u8, u64) {
    let base = raw.trim().trim_start_matches(['v', 'V']);
    // Drop local version suffix (`+g3c5fda5c`) before checking PEP-440 stage markers.
    let base = base.split('+').next().unwrap_or(base).to_ascii_lowercase();
    for seg in base.split('.') {
        let rest = seg.trim_start_matches(|c: char| c.is_ascii_digit());
        if rest.is_empty() {
            continue;
        }
        for (prefix, rank) in [
            ("dev", 0u8),
            ("alpha", 1),
            ("a", 1),
            ("beta", 2),
            ("b", 2),
            ("rc", 3),
            ("post", 5),
        ] {
            if let Some(after) = rest.strip_prefix(prefix) {
                let digits: String = after.chars().take_while(|c| c.is_ascii_digit()).collect();
                let num = digits.parse::<u64>().unwrap_or(0);
                return (rank, num);
            }
        }
    }
    (4, 0)
}

/// Returns true if `candidate` is strictly newer than `current` (PEP-440 aware:
/// `0.32.3` > `0.32.3.dev42` > `0.32.2`, and `0.32.3.post1` > `0.32.3`).
pub fn is_newer_version(candidate: &str, current: &str) -> bool {
    let (Some(a), Some(b)) = (parse_version_parts(candidate), parse_version_parts(current)) else {
        return false;
    };
    let len = a.len().max(b.len());
    for i in 0..len {
        let av = a.get(i).copied().unwrap_or(0);
        let bv = b.get(i).copied().unwrap_or(0);
        if av != bv {
            return av > bv;
        }
    }
    version_stage(candidate) > version_stage(current)
}

fn read_dist_info_version_in_site_packages(py_root: &Path, prefix: &str) -> Option<String> {
    let lib = py_root.join("lib");
    let entries = std::fs::read_dir(&lib).ok()?;
    let mut best: Option<String> = None;
    for entry in entries.flatten() {
        let site = entry.path().join("site-packages");
        let Ok(pkgs) = std::fs::read_dir(&site) else { continue };
        for pkg in pkgs.flatten() {
            let name = pkg.file_name();
            let Some(name_str) = name.to_str() else { continue };
            if let Some(rest) = name_str.strip_prefix(prefix).and_then(|s| s.strip_suffix(".dist-info"))
                && !rest.is_empty()
                && rest.as_bytes().first().is_some_and(u8::is_ascii_digit)
                && parse_version_parts(rest).is_some()
                && best.as_deref().is_none_or(|cur| is_newer_version(rest, cur))
            {
                best = Some(rest.to_string());
            }
        }
    }
    best
}

fn read_mlx_version_in_site_packages(py_root: &Path) -> Option<String> {
    read_dist_info_version_in_site_packages(py_root, "mlx_lm-")
}

fn read_mlx_core_version_in_site_packages(py_root: &Path) -> Option<String> {
    read_dist_info_version_in_site_packages(py_root, "mlx-")
}

/// Reads the installed `mlx-lm` version from a `VERSION` marker file or `site-packages/*.dist-info`.
pub fn read_mlx_lm_version(root: &Path) -> Option<String> {
    if let Ok(raw) = std::fs::read_to_string(root.join("VERSION")) {
        let v = raw.trim();
        if !v.is_empty() {
            return Some(v.to_string());
        }
    }
    read_mlx_version_in_site_packages(root)
        .or_else(|| read_mlx_version_in_site_packages(&root.join("python")))
}

/// Reads the installed core `mlx` version from an `MLX_VERSION` marker file or `site-packages/mlx-*.dist-info`.
pub fn read_mlx_core_version(root: &Path) -> Option<String> {
    if let Ok(raw) = std::fs::read_to_string(root.join("MLX_VERSION")) {
        let v = raw.trim();
        if !v.is_empty() {
            return Some(v.to_string());
        }
    }
    read_mlx_core_version_in_site_packages(root)
        .or_else(|| read_mlx_core_version_in_site_packages(&root.join("python")))
}

fn write_version_marker(root: &Path) -> Option<String> {
    if let Some(mlx_ver) = read_mlx_core_version_in_site_packages(root) {
        let _ = std::fs::write(root.join("MLX_VERSION"), format!("{mlx_ver}\n"));
    }
    let version = read_mlx_version_in_site_packages(root)?;
    let _ = std::fs::write(root.join("VERSION"), format!("{version}\n"));
    Some(version)
}

/// Locates the bundled MLX runtime inside the `.app` bundle (`Contents/Resources/mlx/`).
pub fn bundled_mlx_runtime() -> Option<MlxRuntime> {
    if let Some(mlx_dir) = crate::paths::bundled_folder(BUNDLED_FOLDER) {
        let py_dir = mlx_dir.join("python");
        let py_bin = py_dir.join("bin").join("python3");
        if py_bin.is_file() && venv_has_mlx_lm(&py_dir) {
            return Some(MlxRuntime {
                kind: MlxBackendKind::MlxLm,
                program: py_bin,
                prefix_args: vec!["-m".into(), "mlx_lm.server".into()],
                source: "bundled".into(),
                version: read_mlx_lm_version(&mlx_dir),
                mlx_version: read_mlx_core_version(&mlx_dir),
            });
        }
    }
    if let Some(bundled) = crate::paths::bundled_in(BUNDLED_FOLDER, "mlx-server")
        .or_else(|| crate::paths::bundled("mlx-server"))
    {
        let version = bundled.parent().and_then(read_mlx_lm_version);
        let mlx_version = bundled.parent().and_then(read_mlx_core_version);
        return Some(MlxRuntime {
            kind: MlxBackendKind::Custom,
            program: bundled,
            prefix_args: Vec::new(),
            source: "bundled".into(),
            version,
            mlx_version,
        });
    }
    None
}

fn pick_newer_mlx(managed: Option<MlxRuntime>, bundled: Option<MlxRuntime>) -> Option<MlxRuntime> {
    match (managed, bundled) {
        (Some(mut m), Some(b)) => {
            let prefer_managed = match (m.version.as_deref(), b.version.as_deref()) {
                (Some(mv), Some(bv)) => {
                    if is_newer_version(mv, bv) {
                        true
                    } else if is_newer_version(bv, mv) {
                        false
                    } else {
                        match (m.mlx_version.as_deref(), b.mlx_version.as_deref()) {
                            (Some(mm), Some(bm)) => is_newer_version(mm, bm),
                            (Some(_), None) => true,
                            _ => false,
                        }
                    }
                }
                (Some(_), None) => true,
                _ => false,
            };
            if prefer_managed {
                m.source = "auto-updated".into();
                Some(m)
            } else {
                Some(b)
            }
        }
        (Some(m), None) => Some(m),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

/// Finds the best available MLX server runtime:
/// 1. `SUPERVISER_MLX_SERVER` env override
/// 2. The newer of the app-managed venv (`paths.mlx_venv()`) and the bundled MLX runtime (`Contents/Resources/mlx`)
/// 3. System `PATH` (`vllm-mlx`, `mlx_lm.server`, `mlx_lm`)
pub fn find_mlx_runtime(paths: &Paths) -> Option<MlxRuntime> {
    if let Some(override_path) = std::env::var_os(BINARY_ENV).filter(|v| !v.is_empty()) {
        let program = PathBuf::from(override_path);
        let kind = classify_binary(&program);
        let prefix_args = if program.file_name().and_then(|n| n.to_str()) == Some("mlx_lm") {
            vec!["server".into()]
        } else {
            Vec::new()
        };
        return Some(MlxRuntime {
            kind,
            program,
            prefix_args,
            source: BINARY_ENV.into(),
            version: None,
            mlx_version: None,
        });
    }

    if let Some(rt) = pick_newer_mlx(find_managed_venv_runtime(paths), bundled_mlx_runtime()) {
        return Some(rt);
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
                version: None,
                mlx_version: None,
            });
        }
    }

    None
}

pub fn find_managed_venv_runtime(paths: &Paths) -> Option<MlxRuntime> {
    let venv = paths.mlx_venv();
    let venv_bin = venv.join("bin");
    let version = read_mlx_lm_version(&venv);
    let mlx_version = read_mlx_core_version(&venv);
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
                version,
                mlx_version,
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
            version,
            mlx_version,
        });
    }
    None
}

pub fn find_uv(paths: &Paths) -> Option<PathBuf> {
    crate::paths::find_program("uv")
        .or_else(|| crate::paths::bundled_in(BUNDLED_FOLDER, "uv"))
        .or_else(|| {
            let managed = paths.managed_uv();
            managed.is_file().then_some(managed)
        })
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
            version: rt.version,
        };
    }
    MlxRuntimeStatus::NotInstalled {
        has_uv: find_uv(paths).is_some(),
        has_python: crate::paths::find_program("python3").is_some(),
    }
}

/// Pinned `uv` release version and verified SHA-256 digests for reproducible bootstrapping.
const UV_PINNED_VERSION: &str = "0.13.11";
const UV_ARCHIVE_NAME_ARM64: &str = "uv-aarch64-apple-darwin.tar.gz";
const UV_PINNED_SHA256_ARM64: &str =
    "616883f2325f29ae6788147da00ad262cadd54eae17c8c79c61f848697deefbd";
const UV_ARCHIVE_NAME_LINUX_X64: &str = "uv-x86_64-unknown-linux-gnu.tar.gz";
const UV_PINNED_SHA256_LINUX_X64: &str =
    "302504ac093f11a479d0618c2ebacd08ebeae16eb396b95a306a303a1a5ae6e3";
const UV_ARCHIVE_NAME_LINUX_ARM64: &str = "uv-aarch64-unknown-linux-gnu.tar.gz";
const UV_PINNED_SHA256_LINUX_ARM64: &str =
    "93abb5e26e6230ed38085027eb0bea73304c157d0313607a662bc92dbdd1b64c";
const UV_ARCHIVE_NAME_WINDOWS_X64: &str = "uv-x86_64-pc-windows-msvc.zip";
const UV_PINNED_SHA256_WINDOWS_X64: &str =
    "a3d41202a941be98284f1bd00dd469e9a2450e2207885b1db85b8680ba843b8b";
const UV_ARCHIVE_NAME_WINDOWS_ARM64: &str = "uv-aarch64-pc-windows-msvc.zip";
const UV_PINNED_SHA256_WINDOWS_ARM64: &str =
    "5713e09f307eca35e4dbf01decf0890938286837746995b43c818f2ad9930ab0";

fn uv_target_archive() -> Option<(&'static str, &'static str)> {
    if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        Some((UV_ARCHIVE_NAME_ARM64, UV_PINNED_SHA256_ARM64))
    } else if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        Some((UV_ARCHIVE_NAME_LINUX_X64, UV_PINNED_SHA256_LINUX_X64))
    } else if cfg!(all(target_os = "linux", target_arch = "aarch64")) {
        Some((UV_ARCHIVE_NAME_LINUX_ARM64, UV_PINNED_SHA256_LINUX_ARM64))
    } else if cfg!(all(target_os = "windows", target_arch = "x86_64")) {
        Some((UV_ARCHIVE_NAME_WINDOWS_X64, UV_PINNED_SHA256_WINDOWS_X64))
    } else if cfg!(all(target_os = "windows", target_arch = "aarch64")) {
        Some((UV_ARCHIVE_NAME_WINDOWS_ARM64, UV_PINNED_SHA256_WINDOWS_ARM64))
    } else {
        None
    }
}

/// First official PyPI `mlx-lm` release expected to include `qwen4_exp` (Qwen4-35B-A3B).
/// Until PyPI publishes this version or newer, managed installs/upgrades pull the pinned upstream
/// commit below when `git` is available (falling back to PyPI `mlx-lm` otherwise).
pub const QWEN4_MIN_PYPI_VERSION: &str = "0.32.3";
/// Lower-bound dev version tag corresponding to `MLX_LM_QWEN4_GIT_SPEC` (strictly > `0.32.2`
/// and strictly < `0.32.3`, so the updater upgrades `0.32.2` → pinned commit and later upgrades
/// cleanly to stable PyPI `0.32.3+`).
pub const QWEN4_DEV_VERSION_FLOOR: &str = "0.32.3.dev0";
const MLX_LM_QWEN4_GIT_SPEC: &str =
    "mlx-lm @ git+https://github.com/ml-explore/mlx-lm.git@3c5fda5c25b7a0822fbd5db7d4b9223a6f9a18ca";

/// Chooses the `mlx-lm` pip requirement spec: uses PyPI `"mlx-lm"` once PyPI has
/// `QWEN4_MIN_PYPI_VERSION` or newer (or when `git` is unavailable), otherwise uses the pinned
/// upstream commit that includes `qwen4_exp`.
async fn preferred_mlx_lm_spec() -> &'static str {
    if crate::paths::find_program("git").is_none() {
        return "mlx-lm";
    }
    if let Ok(client) = crate::app_update::build_trusted_updater_http_client(
        Duration::from_secs(5),
        true,
    )
        && let Ok(resp) = client.get("https://pypi.org/pypi/mlx-lm/json").send().await
        && resp.status().is_success()
        && let Ok(json) = resp.json::<Value>().await
        && let Some(ver) = json.get("info").and_then(|i| i.get("version")).and_then(Value::as_str)
        && !is_newer_version(QWEN4_MIN_PYPI_VERSION, ver)
    {
        return "mlx-lm";
    }
    MLX_LM_QWEN4_GIT_SPEC
}

fn find_extracted_uv(root: &Path) -> Option<PathBuf> {
    let bin_name = if cfg!(windows) { "uv.exe" } else { "uv" };
    let direct = root.join(bin_name);
    if direct.is_file() {
        return Some(direct);
    }
    for entry in std::fs::read_dir(root).ok()?.flatten() {
        let nested = entry.path().join(bin_name);
        if nested.is_file() {
            return Some(nested);
        }
    }
    None
}

fn uv_install_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

pub async fn ensure_uv(paths: &Paths) -> anyhow::Result<PathBuf> {
    if let Some(existing) = find_uv(paths) {
        return Ok(existing);
    }
    let _install_guard = uv_install_lock().lock().await;
    if let Some(existing) = find_uv(paths) {
        return Ok(existing);
    }
    let (archive_name, expected_sha) = uv_target_archive()
        .context("automatic uv download is not supported on this platform; install uv manually from https://docs.astral.sh/uv/")?;
    let target = paths.managed_uv();
    if let Some(parent) = target.parent() {
        crate::paths::private_dir(parent)?;
    }
    std::fs::create_dir_all(&paths.cache)?;

    let nonce_hex = crate::managed::random_nonce_hex(6)?;
    struct TempCleanup {
        path: PathBuf,
        is_dir: bool,
        armed: bool,
    }
    impl Drop for TempCleanup {
        fn drop(&mut self) {
            if self.armed {
                if self.is_dir {
                    let _ = std::fs::remove_dir_all(&self.path);
                } else {
                    let _ = std::fs::remove_file(&self.path);
                }
            }
        }
    }

    let tmp_dir = paths.cache.join(format!("uv-bootstrap-{nonce_hex}"));
    std::fs::create_dir_all(&tmp_dir)?;
    let _tmp_guard = TempCleanup { path: tmp_dir.clone(), is_dir: true, armed: true };

    let result: anyhow::Result<PathBuf> = async {
        let download_url = format!(
            "https://github.com/astral-sh/uv/releases/download/{UV_PINNED_VERSION}/{archive_name}"
        );
        tracing::info!(
            "bootstrapping pinned standalone uv {UV_PINNED_VERSION} into {}",
            target.display()
        );
        let client = crate::app_update::build_trusted_updater_http_client(
            Duration::from_secs(120),
            false,
        )
        .context("creating HTTP client for uv download")?;

        let resp = client
            .get(&download_url)
            .send()
            .await
            .context("downloading uv release archive")?
            .error_for_status()
            .context("uv release download returned error status")?;
        const MAX_UV_ARCHIVE_BYTES: u64 = 128 * 1024 * 1024;
        if let Some(len) = resp.content_length()
            && len > MAX_UV_ARCHIVE_BYTES
        {
            bail!("uv release archive is unexpectedly large ({len} bytes)");
        }
        let archive = tmp_dir.join(archive_name);
        let actual_sha = {
            use sha2::{Digest, Sha256};
            use tokio::io::AsyncWriteExt;
            let mut file = tokio::fs::File::create(&archive)
                .await
                .context("creating uv archive temp file")?;
            let mut hasher = Sha256::new();
            let mut written: u64 = 0;
            let mut stream = resp.bytes_stream();
            while let Some(chunk) = futures_util::StreamExt::next(&mut stream).await {
                let chunk = chunk.context("reading uv release archive")?;
                written = written.saturating_add(chunk.len() as u64);
                if written > MAX_UV_ARCHIVE_BYTES {
                    bail!(
                        "uv release archive exceeded {} MiB safety cap",
                        MAX_UV_ARCHIVE_BYTES / (1024 * 1024)
                    );
                }
                hasher.update(&chunk);
                file.write_all(&chunk)
                    .await
                    .context("writing uv archive chunk")?;
            }
            file.flush().await.context("flushing uv archive")?;
            hex::encode(hasher.finalize())
        };
        if actual_sha != expected_sha {
            bail!(
                "SHA-256 mismatch for uv {UV_PINNED_VERSION}: expected {expected_sha}, got {actual_sha}"
            );
        }

        let extract_dir = tmp_dir.join("extracted");
        std::fs::create_dir_all(&extract_dir)?;
        if archive_name.ends_with(".zip") {
            let out = tokio::process::Command::new("powershell")
                .args([
                    "-NoProfile",
                    "-NonInteractive",
                    "-Command",
                    "Expand-Archive -LiteralPath $env:SUPERVISER_ARCHIVE -DestinationPath $env:SUPERVISER_DEST -Force",
                ])
                .env("SUPERVISER_ARCHIVE", &archive)
                .env("SUPERVISER_DEST", &extract_dir)
                .kill_on_drop(true)
                .output()
                .await
                .context("extracting uv zip archive")?;
            if !out.status.success() {
                bail!(
                    "PowerShell Expand-Archive failed extracting uv: {}",
                    String::from_utf8_lossy(&out.stderr).trim()
                );
            }
        } else {
            let tar_bin = if Path::new("/usr/bin/tar").is_file() {
                "/usr/bin/tar"
            } else {
                "tar"
            };
            let tar = tokio::process::Command::new(tar_bin)
                .args(["-xzf"])
                .arg(&archive)
                .arg("-C")
                .arg(&extract_dir)
                .kill_on_drop(true)
                .output()
                .await
                .context("extracting uv archive")?;
            if !tar.status.success() {
                bail!(
                    "tar failed extracting uv: {}",
                    String::from_utf8_lossy(&tar.stderr).trim()
                );
            }
        }

        let canon_extract = std::fs::canonicalize(&extract_dir)?;
        let extracted = find_extracted_uv(&extract_dir)
            .context("downloaded uv archive did not contain a `uv` binary")?;
        let canon_extracted = std::fs::canonicalize(&extracted)?;
        anyhow::ensure!(
            canon_extracted.starts_with(&canon_extract),
            "extracted uv binary points outside extraction directory"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&canon_extracted, std::fs::Permissions::from_mode(0o755));
        }

        let staged = target.with_extension(format!("tmp-{nonce_hex}"));
        let mut staged_guard = TempCleanup { path: staged.clone(), is_dir: false, armed: true };
        std::fs::copy(&canon_extracted, &staged).context("staging uv binary")?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o755));
        }
        std::fs::rename(&staged, &target).context("installing managed uv binary")?;
        staged_guard.armed = false;
        Ok(target)
    }
    .await;

    result
}

async fn python_supports_mlx(python: &Path) -> bool {
    let check = tokio::process::Command::new(python)
        .args(["-c", "import sys; raise SystemExit(0 if sys.version_info >= (3, 11) else 1)"])
        .kill_on_drop(true)
        .output();
    tokio::time::timeout(Duration::from_secs(5), check)
        .await
        .ok()
        .and_then(Result::ok)
        .is_some_and(|out| out.status.success())
}

/// Installs `mlx-lm` into an isolated app-managed virtual environment (`paths.mlx_venv()`),
/// using `uv` (bootstrapping a standalone `uv` binary automatically when not on `PATH` so no
/// system Python or Homebrew is required) and falling back to Python >= 3.11 if needed.
pub async fn install_managed_runtime(paths: &Paths) -> anyhow::Result<MlxRuntime> {
    install_managed_runtime_with_progress(paths, |_, _| {}).await
}

fn install_lock() -> &'static tokio::sync::Mutex<()> {
    static INSTALL_LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();
    INSTALL_LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

async fn run_uv_pip_install<F>(
    uv: &Path,
    py: &Path,
    spec: &str,
    on_progress: &mut F,
) -> anyhow::Result<()>
where
    F: FnMut(f32, &str),
{
    let mut child = tokio::process::Command::new(uv)
        .args(["pip", "install", "--python"])
        .arg(py)
        .args(["--upgrade", spec, "mlx"])
        .env("PATH", crate::sandbox::seatbelt::login_path())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .context("installing mlx-lm with uv")?;
    let stderr = child.stderr.take();
    let mut stderr_tail = String::new();
    let mut frac: f32 = 0.24;
    if let Some(err_stream) = stderr {
        use tokio::io::{AsyncBufReadExt, BufReader};
        let mut lines = BufReader::new(err_stream).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let trimmed = line.trim();
            if !trimmed.is_empty() {
                if stderr_tail.len() > 4096 {
                    let mut cut = stderr_tail.len() - 2048;
                    while cut < stderr_tail.len() && !stderr_tail.is_char_boundary(cut) {
                        cut += 1;
                    }
                    stderr_tail.drain(..cut);
                }
                stderr_tail.push_str(trimmed);
                stderr_tail.push('\n');
                let lower = trimmed.to_ascii_lowercase();
                if lower.starts_with("resolved ") {
                    frac = frac.max(0.26);
                    on_progress(frac, "Installing Apple MLX runtime — downloading packages…");
                } else if lower.starts_with("downloading ") || lower.starts_with("downloaded ") {
                    frac = (frac + 0.008).min(0.34);
                    let pkg = trimmed.split_whitespace().nth(1).unwrap_or("packages");
                    on_progress(frac, &format!("Installing Apple MLX runtime — {pkg}…"));
                } else if lower.starts_with("prepared ") || lower.starts_with("installed ") {
                    frac = frac.max(0.36);
                    on_progress(frac, "Finalizing Apple MLX runtime…");
                }
            }
        }
    }
    let status = child
        .wait()
        .await
        .context("waiting for uv pip install mlx-lm")?;
    if !status.success() {
        bail!("uv pip install {spec} failed: {}", stderr_tail.trim());
    }
    Ok(())
}

fn swap_dir_atomically(staging: &Path, target: &Path) -> anyhow::Result<()> {
    let mut nonce = [0u8; 6];
    let _ = getrandom::fill(&mut nonce);
    let target_name = target
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("mlx-venv");

    if target.exists() {
        let backup = target.with_file_name(format!("{target_name}.old-{}", hex::encode(nonce)));
        std::fs::rename(target, &backup).with_context(|| {
            format!(
                "moving previous venv {} aside to {}",
                target.display(),
                backup.display()
            )
        })?;
        if let Err(err) = std::fs::rename(staging, target) {
            // Roll back so an existing working venv is never lost.
            let _ = std::fs::rename(&backup, target);
            return Err(err).with_context(|| {
                format!(
                    "swapping staged venv {} into {}",
                    staging.display(),
                    target.display()
                )
            });
        }
        let _ = std::fs::remove_dir_all(&backup);
    } else {
        std::fs::rename(staging, target).with_context(|| {
            format!(
                "moving staged venv {} into {}",
                staging.display(),
                target.display()
            )
        })?;
    }
    Ok(())
}

fn venv_has_server_entrypoint(venv: &Path) -> bool {
    let bin = venv.join("bin");
    bin.join("vllm-mlx").is_file()
        || bin.join("mlx_lm.server").is_file()
        || bin.join("mlx_lm").is_file()
        || (bin.join("python3").is_file() && venv_has_mlx_lm(venv))
}

async fn install_venv_fresh<F>(
    paths: &Paths,
    on_progress: &mut F,
    is_mlx_in_use: impl Fn() -> bool,
) -> anyhow::Result<bool>
where
    F: FnMut(f32, &str),
{
    let venv = paths.mlx_venv();
    if let Some(parent) = venv.parent() {
        std::fs::create_dir_all(parent)?;
    }

    let mut nonce = [0u8; 6];
    let _ = getrandom::fill(&mut nonce);
    let venv_name = venv
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("mlx-venv");
    let staging = venv.with_file_name(format!("{venv_name}.staging-{}", hex::encode(nonce)));
    let mut staging_guard = crate::managed::StagingDirGuard::new(staging.clone());

    let uv_result = match find_uv(paths) {
        Some(uv) => Ok(uv),
        None => {
            on_progress(0.06, "Downloading uv for automatic MLX setup (first time only)…");
            ensure_uv(paths).await
        }
    };
    let spec = preferred_mlx_lm_spec().await;

    let install_res: anyhow::Result<()> = async {
        match uv_result {
            Ok(uv) => {
                tracing::info!("installing {spec} into {} via uv ({})", staging.display(), uv.display());
                on_progress(0.14, "Preparing isolated Python environment for MLX…");
                let create = tokio::process::Command::new(&uv)
                    .env("UV_PYTHON_DOWNLOADS", "automatic")
                    .args(["venv", "--python", ">=3.11", "--relocatable", "--clear"])
                    .arg(&staging)
                    .kill_on_drop(true)
                    .output()
                    .await
                    .context("creating MLX virtual environment with uv")?;
                if !create.status.success() {
                    bail!(
                        "uv venv failed: {}",
                        String::from_utf8_lossy(&create.stderr).trim()
                    );
                }
                let py = staging.join("bin").join("python");
                on_progress(0.24, "Installing Apple MLX runtime (mlx-lm)…");
                if let Err(err) = run_uv_pip_install(&uv, &py, spec, on_progress).await {
                    if spec != "mlx-lm" {
                        tracing::warn!("git mlx-lm install failed ({err:#}); falling back to PyPI mlx-lm");
                        run_uv_pip_install(&uv, &py, "mlx-lm", on_progress).await?;
                    } else {
                        return Err(err);
                    }
                }
                Ok(())
            }
            Err(uv_err) => {
                tracing::warn!("automatic uv bootstrap unavailable ({uv_err:#}); trying python3 fallback");
                let python = crate::paths::find_program("python3").with_context(|| {
                    format!(
                        "automatic MLX setup could not download `uv` ({uv_err:#}) and no `python3` was found on PATH"
                    )
                })?;
                if !python_supports_mlx(&python).await {
                    bail!(
                        "automatic MLX setup could not download `uv` ({uv_err:#}), and {} is older than Python 3.11 (required by mlx-lm)",
                        python.display()
                    );
                }
                tracing::info!("installing {spec} into {} via python3 -m venv", staging.display());
                on_progress(0.14, "Creating isolated Python environment for MLX…");
                let create = tokio::process::Command::new(&python)
                    .args(["-m", "venv", "--clear"])
                    .arg(&staging)
                    .kill_on_drop(true)
                    .output()
                    .await
                    .context("creating MLX virtual environment with python3")?;
                if !create.status.success() {
                    bail!(
                        "python3 -m venv failed: {}",
                        String::from_utf8_lossy(&create.stderr).trim()
                    );
                }
                let py = staging.join("bin").join("python");
                on_progress(0.24, "Installing Apple MLX runtime (mlx-lm)…");
                let install = tokio::process::Command::new(&py)
                    .args(["-m", "pip", "install", "--upgrade", spec, "mlx"])
                    .env("PATH", crate::sandbox::seatbelt::login_path())
                    .kill_on_drop(true)
                    .output()
                    .await
                    .context("installing mlx-lm with pip")?;
                if !install.status.success() {
                    if spec != "mlx-lm" {
                        tracing::warn!(
                            "pip install {spec} failed ({}); falling back to PyPI mlx-lm",
                            String::from_utf8_lossy(&install.stderr).trim()
                        );
                        let fallback = tokio::process::Command::new(&py)
                            .args(["-m", "pip", "install", "--upgrade", "mlx-lm", "mlx"])
                            .env("PATH", crate::sandbox::seatbelt::login_path())
                            .kill_on_drop(true)
                            .output()
                            .await
                            .context("installing mlx-lm with pip")?;
                        if !fallback.status.success() {
                            bail!(
                                "pip install mlx-lm failed: {}",
                                String::from_utf8_lossy(&fallback.stderr).trim()
                            );
                        }
                    } else {
                        bail!(
                            "pip install mlx-lm failed: {}",
                            String::from_utf8_lossy(&install.stderr).trim()
                        );
                    }
                }
                // `python3 -m venv` + `pip` hardcodes the staging venv path in `#!` shebangs and
                // `activate` scripts; rewrite them to the final `venv` path before swapping.
                relocate_venv_scripts(&staging, &venv);
                Ok(())
            }
        }
    }
    .await;

    install_res?;
    if !venv_has_server_entrypoint(&staging) {
        bail!("mlx-lm installed into staging venv, but no mlx_lm.server executable was found");
    }
    let staged_version = write_version_marker(&staging);
    // Do not overwrite an existing working venv if a PyPI fallback produced an older `mlx-lm`
    // than what is already installed.
    if venv.is_dir()
        && let (Some(existing_lm), Some(staged_lm)) =
            (read_mlx_lm_version(&venv), staged_version.as_deref())
        && is_newer_version(&existing_lm, staged_lm)
    {
        bail!(
            "refusing to downgrade managed mlx-lm from {existing_lm} to {staged_lm}"
        );
    }
    // Re-check immediately before swapping so an MLX server started during the download/install
    // window never has its active venv deleted out from under it.
    if is_mlx_in_use() {
        return Ok(false);
    }
    swap_dir_atomically(&staging, &venv)?;
    staging_guard.disarm();
    Ok(true)
}

/// Same as [`install_managed_runtime`], reporting stage-by-stage progress fractions (`0.0..=0.4`)
/// suitable for surfacing inside model-loading UI banners.
pub async fn install_managed_runtime_with_progress<F>(
    paths: &Paths,
    mut on_progress: F,
) -> anyhow::Result<MlxRuntime>
where
    F: FnMut(f32, &str),
{
    if !is_supported_platform() {
        bail!("MLX requires a Mac with Apple Silicon.");
    }
    let _guard = install_lock().lock().await;

    // Re-check inside the lock in case a concurrent download or load already finished setup.
    if let Some(existing) = find_mlx_runtime(paths) {
        on_progress(0.38, "MLX runtime ready — starting MLX server…");
        return Ok(existing);
    }

    let _ = install_venv_fresh(paths, &mut on_progress, || false).await?;

    on_progress(0.38, "MLX runtime ready — starting MLX server…");
    find_managed_venv_runtime(paths)
        .context("mlx-lm installed, but no mlx_lm.server executable was found in the venv")
}

/// Upgrades `mlx-lm` in the app-managed venv (`paths.mlx_venv()`) atomically by building a
/// staged fresh venv and swapping it into place so an existing working venv is never corrupted
/// if the upgrade fails mid-flight.
pub async fn upgrade_managed_runtime(paths: &Paths) -> anyhow::Result<MlxRuntime> {
    upgrade_managed_runtime_if_unused(paths, || false)
        .await?
        .context("mlx-lm upgrade was deferred unexpectedly")
}

/// Like [`upgrade_managed_runtime`], re-checking `is_mlx_in_use` immediately before swapping the
/// staged venv into `paths.mlx_venv()` and returning `Ok(None)` if an MLX server became active
/// while the upgrade was building.
pub async fn upgrade_managed_runtime_if_unused(
    paths: &Paths,
    is_mlx_in_use: impl Fn() -> bool,
) -> anyhow::Result<Option<MlxRuntime>> {
    if !is_supported_platform() {
        bail!("MLX requires a Mac with Apple Silicon.");
    }
    let _guard = install_lock().lock().await;
    if is_mlx_in_use() {
        return Ok(None);
    }

    if !install_venv_fresh(paths, &mut |_, _| {}, &is_mlx_in_use).await? {
        return Ok(None);
    }

    find_managed_venv_runtime(paths)
        .context("mlx-lm upgraded, but no mlx_lm.server executable was found in the venv")
        .map(Some)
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
            if matches!(config.kv, KvType::Q8 | KvType::Q8K4V | KvType::Q4) {
                // Attention on a quantized MLX KV cache is unfused, allocating a
                // `prefill_step_size × context_length` score matrix; keeping step size at 512
                // avoids eating back the memory saved by 8-bit KV quantization (per mlx-lm SERVER.md).
                out.extend([
                    "--kv-bits".into(),
                    "8".into(),
                    "--prefill-step-size".into(),
                    "512".into(),
                ]);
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

/// Detects fatal startup errors written to the MLX server log (for example when `mlx_lm.server`'s
/// background generation thread crashes on an unsupported `model_type` while its HTTP server
/// stays alive returning 503 on `/health` and 200 on `/v1/models`).
pub fn parse_fatal_load_error(log: &str) -> Option<String> {
    for line in log.lines() {
        if let Some(idx) = line.find("generation thread died:") {
            let detail = line[idx + "generation thread died:".len()..].trim();
            if let Some(rest) = detail.strip_prefix("Model type ")
                && let Some(arch) = rest.strip_suffix(" not supported.")
            {
                return Some(format!(
                    "MLX runtime (mlx-lm) does not support model architecture `{arch}` yet — check Settings → Models → On this Mac for an update."
                ));
            }
            if !detail.is_empty() {
                return Some(format!("MLX server failed to load model: {detail}"));
            }
            return Some("MLX server generation thread died while loading the model.".into());
        }
        if let Some(idx) = line.find("ValueError: Model type ") {
            let rest = &line[idx + "ValueError: Model type ".len()..];
            if let Some(arch) = rest.trim().strip_suffix(" not supported.") {
                return Some(format!(
                    "MLX runtime (mlx-lm) does not support model architecture `{arch}` yet — check Settings → Models → On this Mac for an update."
                ));
            }
        }
    }
    None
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
    pgid: Option<u32>,
    stopped: bool,
    pub kind: MlxBackendKind,
    pub port: u16,
    pub alias: String,
    pub context: u64,
    api_key: Option<String>,
    _ephemeral_key_file: Option<crate::secrets::EphemeralKeyFile>,
    client: reqwest::Client,
    log_file: PathBuf,
}

impl Drop for MlxServer {
    fn drop(&mut self) {
        if !self.stopped && self.child.id().is_some() {
            crate::runtime::kill_process_group_sync(self.pgid);
        }
    }
}

/// Tiny inline Python launcher that enforces constant-time Bearer / `x-api-key` authentication
/// on `mlx_lm.server.APIHandler` (reading the secret from `SUPERVISER_MLX_API_KEY_FILE` so it
/// never appears in `ps` argv) so sandboxed agents on localhost cannot bypass the guard, and
/// registers a clean compatibility bridge for Qwen4 MoE checkpoints (`qwen4_moe` → `qwen4_exp`)
/// on `mlx-lm` builds prior to native `qwen4_moe` remapping.
const MLX_LM_AUTH_WRAPPER: &str = r#"import hmac, importlib.util, os, sys
from pathlib import Path
import mlx_lm.server as s
key_path = os.environ.get("SUPERVISER_MLX_API_KEY_FILE", "")
expected = open(key_path, "r", encoding="utf-8").read().strip() if key_path else ""
if not expected:
    raise SystemExit("SUPERVISER_MLX_API_KEY_FILE is missing or empty; refusing to start unauthenticated")
try:
    import mlx_lm.utils as _u
    if importlib.util.find_spec("mlx_lm.models.qwen4_exp") and not importlib.util.find_spec("mlx_lm.models.qwen4_moe"):
        _u.MODEL_REMAPPING.setdefault("qwen4_moe", "qwen4_exp")
        _u.MODEL_REMAPPING.setdefault("qwen4_moe_text", "qwen4_exp")
        from mlx_lm.models.qwen4_exp import config as _q4c
        _orig_from_dict = _q4c.ModelArgs.from_dict
        @classmethod
        def _q4_from_dict(cls, params):
            if isinstance(params, dict):
                params = dict(params)
                if "text_config" not in params:
                    params = {"model_type": params.get("model_type", "qwen4_moe"), "text_config": params}
                tc = params.get("text_config")
                if isinstance(tc, dict) and isinstance(tc.get("layer_types"), list):
                    tc = dict(tc)
                    tc["layer_types"] = ["full_attention" if t == "indexed_attention" else t for t in tc["layer_types"]]
                    params["text_config"] = tc
            return _orig_from_dict(params)
        _q4c.ModelArgs.from_dict = _q4_from_dict
except Exception:
    pass
try:
    import mlx_lm.tokenizer_utils as _tu
    _orig_load_tok = _tu.load
    def _compat_load_tok(model_path, *a, **kw):
        p = Path(model_path)
        compat = p / "tokenizer-compat"
        if not (p / "tokenizer.json").is_file() and (compat / "tokenizer.json").is_file():
            model_path = compat
        return _orig_load_tok(model_path, *a, **kw)
    _tu.load = _compat_load_tok
except Exception:
    pass
def _ok(h):
    auth = h.headers.get("Authorization") or ""
    tok = auth[7:] if auth.lower().startswith("bearer ") else (h.headers.get("x-api-key") or "")
    return hmac.compare_digest(tok, expected)
def _wrap(fn):
    def inner(self, *a, **kw):
        if not _ok(self):
            body = b'{"error":{"message":"unauthorized"}}'
            self.send_response(401)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.send_header("Connection", "close")
            self.end_headers()
            self.wfile.write(body)
            self.close_connection = True
            return
        return fn(self, *a, **kw)
    return inner
for m in ("do_GET", "do_POST", "do_PUT", "do_DELETE", "do_OPTIONS"):
    if hasattr(s.APIHandler, m):
        setattr(s.APIHandler, m, _wrap(getattr(s.APIHandler, m)))
sys.argv = ["mlx_lm.server"] + sys.argv[1:]
s.main()
"#;

/// Rewrites hardcoded staging-directory paths in `#!` console script shebangs and `activate*`
/// shims inside `staging/bin/` to point at `final_venv` before atomically renaming `staging`.
fn relocate_venv_scripts(staging: &Path, final_venv: &Path) {
    let Some(staging_str) = staging.to_str() else { return };
    let Some(final_str) = final_venv.to_str() else { return };
    if staging_str == final_str {
        return;
    }
    let bin_dir = staging.join("bin");
    let Ok(entries) = std::fs::read_dir(&bin_dir) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else { continue };
        if !meta.file_type().is_file() || meta.len() > 256 * 1024 {
            continue;
        }
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        let Ok(bytes) = std::fs::read(&path) else { continue };
        let is_script = bytes.starts_with(b"#!") || name.starts_with("activate");
        if !is_script {
            continue;
        }
        let Ok(text) = std::str::from_utf8(&bytes) else { continue };
        if !text.contains(staging_str) {
            continue;
        }
        let updated = text.replace(staging_str, final_str);
        let _ = std::fs::write(&path, updated.as_bytes());
    }
}

/// Parses a `#!` Python shebang (including pip/`uv`'s polyglot `#!/bin/sh\n'''exec' '<python>' ...`
/// shims for paths with spaces) from an entrypoint script so we invoke the exact virtualenv Python
/// that has `mlx_lm` installed.
fn shebang_python(script: &Path) -> Option<PathBuf> {
    use std::io::BufRead;
    let file = std::fs::File::open(script).ok()?;
    let mut reader = std::io::BufReader::new(file);
    let mut first = String::new();
    let n = reader.read_line(&mut first).ok()?;
    if n == 0 {
        return None;
    }
    let rest = first.strip_prefix("#!")?.trim();
    if rest.is_empty() {
        return None;
    }
    let mut parts = rest.split_whitespace();
    let interp = parts.next()?;
    let candidate = if interp.ends_with("/env") {
        // `#!/usr/bin/env [-S] python3` — ignore flags and resolve binary on PATH if present.
        let bin = parts.find(|p| !p.starts_with('-'))?;
        if bin == "sh" {
            parse_polyglot_exec_python(&mut reader, script)?
        } else if bin.contains('/') {
            PathBuf::from(bin)
        } else {
            crate::paths::find_program(bin)?
        }
    } else if interp == "/bin/sh" || interp.ends_with("/sh") {
        parse_polyglot_exec_python(&mut reader, script)?
    } else {
        PathBuf::from(interp)
    };
    let name = candidate.file_name().and_then(|n| n.to_str()).unwrap_or("");
    (name.starts_with("python") && candidate.is_file()).then_some(candidate)
}

/// Parses pip/`uv`'s space-safe polyglot wrapper line 2:
/// `'''exec' '/path/with spaces/bin/python' "$0" "$@"` or `uv venv --relocatable`'s
/// `'''exec' "$(dirname -- "$(realpath -- "$0")")/python3" "$0" "$@"`.
fn parse_polyglot_exec_python<R: std::io::BufRead>(reader: &mut R, script: &Path) -> Option<PathBuf> {
    let mut second = String::new();
    if reader.read_line(&mut second).ok()? == 0 {
        return None;
    }
    let trimmed = second.trim();
    let after_exec = trimmed
        .strip_prefix("'''exec'")
        .or_else(|| trimmed.strip_prefix("\"\"\"exec\""))
        .or_else(|| trimmed.strip_prefix("exec"))?
        .trim_start();
    let path_str = if let Some(rest) = after_exec.strip_prefix('\'') {
        // Proper single-quote shell unquoting up to first unescaped closing `'`.
        let mut parsed = String::new();
        let mut s = rest;
        loop {
            let idx = s.find('\'')?;
            parsed.push_str(&s[..idx]);
            let tail = &s[idx + 1..];
            if let Some(after_esc) = tail.strip_prefix("\\''") {
                parsed.push('\'');
                s = after_esc;
            } else {
                break;
            }
        }
        parsed
    } else if let Some(rest) = after_exec.strip_prefix('"') {
        // Handle `uv venv --relocatable` nested `$(dirname ...)/python*` expressions.
        if rest.starts_with("$(dirname ")
            && let Some(rel_idx) = rest.find(")/")
        {
            let after_slash = &rest[rel_idx + 2..];
            if let Some(end_q) = after_slash.find('"') {
                let bin_name = &after_slash[..end_q];
                let script_dir = std::fs::canonicalize(script)
                    .ok()
                    .and_then(|p| p.parent().map(Path::to_path_buf))
                    .or_else(|| script.parent().map(Path::to_path_buf))?;
                return Some(script_dir.join(bin_name));
            }
        }
        let end = rest.find('"')?;
        rest[..end].to_string()
    } else {
        after_exec.split_whitespace().next()?.to_string()
    };
    (!path_str.is_empty()).then(|| PathBuf::from(path_str))
}

/// Locates the Python interpreter backing an `MlxLm` runtime so we can launch `mlx_lm.server`
/// through [`MLX_LM_AUTH_WRAPPER`].
fn mlx_lm_python(runtime: &MlxRuntime) -> Option<PathBuf> {
    if runtime.prefix_args.len() == 2
        && runtime.prefix_args[0] == "-m"
        && runtime.prefix_args[1] == "mlx_lm.server"
    {
        return Some(runtime.program.clone());
    }
    let canonical = std::fs::canonicalize(&runtime.program).ok();
    if let Some(py) = shebang_python(&runtime.program).or_else(|| canonical.as_deref().and_then(shebang_python)) {
        return Some(py);
    }
    for path in [canonical.as_deref(), Some(runtime.program.as_path())].into_iter().flatten() {
        if let Some(dir) = path.parent() {
            // Only pick a sibling `python3`/`python` when its parent venv actually has `mlx_lm`,
            // preventing a wrapper script in `/opt/homebrew/bin` or `/usr/local/bin` from picking
            // an unrelated global Python interpreter.
            if !dir.parent().is_some_and(venv_has_mlx_lm) {
                continue;
            }
            for name in ["python3", "python"] {
                let candidate = dir.join(name);
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
    }
    None
}

impl MlxServer {
    pub async fn start(config: MlxServerConfig) -> anyhow::Result<Self> {
        if let Some(parent) = config.log_file.parent() {
            crate::paths::private_dir(parent)?;
        }
        let api_key = std::fs::read_to_string(&config.api_key_file)
            .with_context(|| format!("reading MLX upstream API key file {}", config.api_key_file.display()))?
            .trim()
            .to_string();
        anyhow::ensure!(
            !api_key.is_empty(),
            "MLX upstream API key file {} is empty; refusing to start unauthenticated",
            config.api_key_file.display()
        );
        let log = {
            let mut opts = std::fs::OpenOptions::new();
            opts.create(true).write(true).truncate(true);
            #[cfg(unix)]
            std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
            opts.open(&config.log_file)?
        };
        let full_args = args(&config);
        let mut cmd = if config.runtime.kind == MlxBackendKind::MlxLm {
            let py = mlx_lm_python(&config.runtime).ok_or_else(|| {
                anyhow::anyhow!(
                    "could not locate Python interpreter for {} to enforce upstream authentication",
                    config.runtime.program.display()
                )
            })?;
            let server_args = &full_args[config.runtime.prefix_args.len()..];
            let mut c = tokio::process::Command::new(&py);
            c.arg("-c")
                .arg(MLX_LM_AUTH_WRAPPER)
                .args(server_args)
                .env("SUPERVISER_MLX_API_KEY_FILE", &config.api_key_file);
            c
        } else {
            let mut c = tokio::process::Command::new(&config.runtime.program);
            c.args(&full_args);
            c
        };
        cmd
            // Keep MLX servers strictly offline and isolated from user site-packages.
            .env("HF_HUB_OFFLINE", "1")
            .env("TRANSFORMERS_OFFLINE", "1")
            .env("TOKENIZERS_PARALLELISM", "false")
            .env("PYTHONNOUSERSITE", "1")
            .stdin(Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log)
            .kill_on_drop(true);
        // Pass the upstream API key via environment (never CLI args, so it stays out of `ps`)
        // for vllm-mlx / OpenAI-compatible MLX servers that honor `VLLM_API_KEY`.
        if matches!(config.runtime.kind, MlxBackendKind::VllmMlx) {
            cmd.env("VLLM_API_KEY", &api_key);
        }
        #[cfg(unix)]
        cmd.process_group(0);
        let child = cmd
            .spawn()
            .with_context(|| format!("starting {}", config.runtime.program.display()))?;
        let pgid = child.id();
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .context("building loopback HTTP client for MLX server")?;
        Ok(Self {
            child,
            pgid,
            stopped: false,
            kind: config.runtime.kind,
            port: config.port,
            alias: config.alias,
            context: config.context,
            api_key: Some(api_key),
            _ephemeral_key_file: None,
            client,
            log_file: config.log_file,
        })
    }

    /// Attaches an ephemeral key file whose lifetime is tied to this server instance.
    pub fn with_ephemeral_key_file(mut self, key_file: crate::secrets::EphemeralKeyFile) -> Self {
        self.api_key = Some(key_file.key().to_string());
        self._ephemeral_key_file = Some(key_file);
        self
    }

    pub fn api_key(&self) -> Option<&str> {
        self.api_key.as_deref()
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

    /// Waits until the MLX server answers 200 on `/health` (falling back to `/v1/models` only
    /// when `/health` is absent with 404/405), or fails immediately on fatal load errors / exit.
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
            if let Ok(log) = crate::runtime::read_log_tail(&self.log_file, 128 * 1024) {
                if let Some(fatal) = parse_fatal_load_error(&log) {
                    bail!("{fatal}");
                }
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
            if let Some(status) = self.child.try_wait()? {
                crate::runtime::kill_process_group_sync(self.pgid);
                self.pgid = None;
                self.stopped = true;
                if let Ok(log) = crate::runtime::read_log_tail(&self.log_file, 128 * 1024)
                    && let Some(fatal) = parse_fatal_load_error(&log)
                {
                    bail!("{fatal}");
                }
                if let Some(snippet) = crate::runtime::format_log_tail_snippet(&self.log_file) {
                    bail!("{} exited while loading ({status}):\n{snippet}", self.kind.label());
                }
                bail!("{} exited while loading ({status})", self.kind.label());
            }
            if crate::runtime::port_owned_by_child(self.port, self.child.id(), self.pgid).await
                && let Ok(resp) = self
                    .authorized(self.client.get(&health_url).timeout(Duration::from_secs(2)))
                    .send()
                    .await
            {
                if resp.status().is_success() {
                    return Ok(());
                }
                // `mlx_lm.server` returns 503 on `/health` while the model is still loading or
                // when its generation thread crashed; only fall back to `/v1/models` if `/health`
                // does not exist (404 / 405).
                if matches!(
                    resp.status(),
                    reqwest::StatusCode::NOT_FOUND | reqwest::StatusCode::METHOD_NOT_ALLOWED
                ) && let Ok(models_resp) = self
                    .authorized(self.client.get(&models_url).timeout(Duration::from_secs(2)))
                    .send()
                    .await
                    && models_resp.status().is_success()
                {
                    return Ok(());
                }
            }
            if start.elapsed() > timeout {
                if let Some(snippet) = crate::runtime::format_log_tail_snippet(&self.log_file) {
                    bail!(
                        "{} did not load the model within {}s:\n{snippet}",
                        self.kind.label(),
                        timeout.as_secs()
                    );
                }
                bail!("{} did not load the model within {}s", self.kind.label(), timeout.as_secs());
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }

    pub fn pid(&self) -> Option<u32> {
        self.child.id()
    }

    pub fn is_running(&mut self) -> bool {
        match self.child.try_wait() {
            Ok(None) => true,
            Ok(Some(_)) => {
                crate::runtime::kill_process_group_sync(self.pgid);
                self.pgid = None;
                self.stopped = true;
                false
            }
            Err(_) => false,
        }
    }

    pub async fn stop(&mut self) {
        crate::runtime::stop_child_group(&mut self.child, self.pgid).await;
        self.stopped = true;
        self.pgid = None;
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
    fn parses_qwen4_exp_sparse_qsa_and_nvfp4() {
        let qwen4 = json!({
            "model_type": "qwen4_exp",
            "text_config": {
                "num_hidden_layers": 16,
                "num_attention_heads": 24,
                "num_key_value_heads": 2,
                "head_dim": 256,
                "indexer_n_heads": 8,
                "indexer_kv_heads": 1,
                "indexer_head_dim": 128,
                "layer_types": [],
                "max_position_embeddings": 262144
            },
            "quantization": { "mode": "nvfp4" }
        });
        let parsed = MlxConfig::parse(&qwen4, "mlx-community/Qwen4-Flash-NVFP4").unwrap();
        assert_eq!(parsed.arch, "qwen4_exp");
        assert_eq!(parsed.bits, Some(4));
        assert_eq!(parsed.quant_label, "MLX-NVFP4");
        assert!(parsed.is_quant_allowed());
        // 16 layers with default full_attention_interval=4 -> 4 QSA layers.
        // Each QSA layer: main KV (2 * 256 * 2 * 2 = 2048) + indexer KV (1 * 128 * 2 * 2 = 512) = 2560 B/tok.
        assert_eq!(parsed.kv, Some(KvCache { per_token: 4 * (2 * 256 * 4 + 128 * 4), fixed: 0 }));

        // Name-hint fallback for NVFP4 when config.json has no quantization block.
        let hint_only = json!({
            "model_type": "muse_spark",
            "num_hidden_layers": 2,
            "num_attention_heads": 8,
            "num_key_value_heads": 2,
            "head_dim": 128
        });
        let parsed_hint = MlxConfig::parse(&hint_only, "meta-models/Muse-Spark-Open-816B-A42B-NVFP4").unwrap();
        assert_eq!(parsed_hint.bits, Some(4));
        assert_eq!(parsed_hint.quant_label, "MLX-NVFP4");
        assert!(parsed_hint.is_quant_allowed());

        // Real Qwen4-35B-A3B (`qwen4_moe` / `qwen4_moe_text`) layout with 40 hybrid layers.
        let mut layer_types = Vec::new();
        for i in 0..40 {
            layer_types.push(if (i + 1) % 4 == 0 { "full_attention" } else { "linear_attention" });
        }
        let qwen4_moe = json!({
            "model_type": "qwen4_moe",
            "quantization": { "group_size": 64, "bits": 4, "mode": "affine" },
            "vision_config": { "model_type": "qwen4_moe_vision", "depth": 27 },
            "text_config": {
                "model_type": "qwen4_moe_text",
                "num_hidden_layers": 40,
                "num_attention_heads": 16,
                "num_key_value_heads": 2,
                "head_dim": 256,
                "indexer_n_heads": 4,
                "indexer_kv_heads": 1,
                "indexer_head_dim": 128,
                "layer_types": layer_types,
                "max_position_embeddings": 1_048_576
            }
        });
        let parsed_moe = MlxConfig::parse(&qwen4_moe, "unsloth/Qwen4-35B-A3B-MLX-4bit").unwrap();
        assert_eq!(parsed_moe.arch, "qwen4_moe_text");
        assert_eq!(parsed_moe.context_length, Some(1_048_576));
        assert_eq!(parsed_moe.bits, Some(4));
        assert_eq!(parsed_moe.quant_label, "MLX-4bit");
        assert!(parsed_moe.has_vision);
        assert!(!parsed_hint.has_vision);
        // 10 QSA layers × (2*256*4 + 1*128*4) = 10 × 2560 = 25,600 B/token (matches GGUF).
        assert_eq!(parsed_moe.kv, Some(KvCache { per_token: 25_600, fixed: 0 }));

        // Inkling 2 Mini MLX (`inkling2_loop` with `text_config.model_max_length`,
        // `local_layer_ids`, `sliding_window_size`, and `loop_config`).
        let inkling = json!({
            "model_type": "inkling2_loop",
            "quantization_config": { "group_size": 64, "bits": 4, "mode": "affine" },
            "vision_config": { "model_type": "inkling2_vision" },
            "text_config": {
                "model_type": "inkling2_loop_text",
                "model_max_length": 1_048_576,
                "hidden_size": 2304,
                "num_hidden_layers": 24,
                "num_attention_heads": 24,
                "num_key_value_heads": 8,
                "head_dim": 128,
                "swa_head_dim": 128,
                "swa_num_key_value_heads": 8,
                "sliding_window_size": 1024,
                "local_layer_ids": [0, 1, 2, 3, 4, 6, 7, 8, 9, 10, 12, 13, 14, 15, 16, 18, 19, 20, 21, 22],
                "loop_config": { "core_start": 6, "core_end": 18, "num_passes": 3 }
            }
        });
        let parsed_inkling =
            MlxConfig::parse(&inkling, "mlx-community/Inkling-2-Mini-oQ4e-mtp").unwrap();
        assert_eq!(parsed_inkling.context_length, Some(1_048_576));
        assert!(parsed_inkling.has_vision);
        // 8 global layer-passes × 4,096 B/tok = 32,768; 40 local layer-passes × 4,096 × 1,536 = 251,658,240 (matches GGUF).
        assert_eq!(
            parsed_inkling.kv,
            Some(KvCache { per_token: 32_768, fixed: 251_658_240 })
        );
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
                version: Some("0.30.4".into()),
                mlx_version: None,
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
            ["--prefill-step-size", "512"],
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
                version: None,
                mlx_version: None,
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
                version: None,
                mlx_version: None,
            },
            ..MlxServerConfig {
                runtime: MlxRuntime {
                    kind: MlxBackendKind::Custom,
                    program: "/opt/bin/mlx-server".into(),
                    prefix_args: Vec::new(),
                    source: "SUPERVISER_MLX_SERVER".into(),
                    version: None,
                    mlx_version: None,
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

    #[test]
    fn finds_extracted_uv_in_flat_or_nested_archive_layout() {
        let bin_name = if cfg!(windows) { "uv.exe" } else { "uv" };
        let root = std::env::temp_dir().join(format!("superviser-uv-layout-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let nested = root.join("uv-aarch64-apple-darwin");
        std::fs::create_dir_all(&nested).unwrap();
        let nested_uv = nested.join(bin_name);
        std::fs::write(&nested_uv, b"#!/bin/sh\n").unwrap();
        assert_eq!(find_extracted_uv(&root), Some(nested_uv));

        let direct_uv = root.join(bin_name);
        std::fs::write(&direct_uv, b"#!/bin/sh\n").unwrap();
        assert_eq!(find_extracted_uv(&root), Some(direct_uv));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn install_managed_runtime_reuses_existing_managed_venv() {
        if !is_supported_platform() {
            return;
        }
        let root = std::env::temp_dir().join(format!("superviser-mlx-reuse-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let paths = Paths::at(&root);
        let bin = paths.mlx_venv().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let server_bin = bin.join("mlx_lm.server");
        std::fs::write(&server_bin, b"#!/bin/sh\n").unwrap();

        let mut stages: Vec<(f32, String)> = Vec::new();
        let rt = install_managed_runtime_with_progress(&paths, |frac, stage| {
            stages.push((frac, stage.to_string()));
        })
        .await
        .unwrap();
        assert_eq!(rt.kind, MlxBackendKind::MlxLm);
        assert!(!stages.is_empty());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn compares_mlx_versions_and_picks_newer_runtime() {
        assert_eq!(parse_version_parts("0.30.4"), Some(vec![0, 30, 4]));
        assert_eq!(parse_version_parts("v0.31.0.post1"), Some(vec![0, 31, 0]));
        assert!(is_newer_version("0.31.0", "0.30.4"));
        assert!(is_newer_version("0.30.10", "0.30.4"));
        assert!(!is_newer_version("0.30.4", "0.30.4"));
        assert!(!is_newer_version("0.29.9", "0.30.4"));
        // PEP-440 dev/final/post ordering (so pinned Qwen4 dev commits upgrade cleanly to 0.32.3+).
        assert!(is_newer_version("0.32.3.dev0", "0.32.2"));
        assert!(is_newer_version("0.32.3.dev42+g3c5fda5c", "0.32.3.dev0"));
        assert!(!is_newer_version("0.32.3.dev0", "0.32.3.dev42+g3c5fda5c"));
        assert!(is_newer_version("0.32.3", "0.32.3.dev42+g3c5fda5c"));
        assert!(!is_newer_version("0.32.3.dev42+g3c5fda5c", "0.32.3"));
        assert!(is_newer_version("0.32.3.post1", "0.32.3"));

        let bundled = MlxRuntime {
            kind: MlxBackendKind::MlxLm,
            program: "/app/mlx/python/bin/python3".into(),
            prefix_args: vec!["-m".into(), "mlx_lm.server".into()],
            source: "bundled".into(),
            version: Some("0.30.4".into()),
            mlx_version: Some("0.32.5".into()),
        };
        let newer_managed = MlxRuntime {
            kind: MlxBackendKind::MlxLm,
            program: "/data/mlx-venv/bin/mlx_lm.server".into(),
            prefix_args: Vec::new(),
            source: "managed venv".into(),
            version: Some("0.31.0".into()),
            mlx_version: Some("0.32.5".into()),
        };
        let chosen = pick_newer_mlx(Some(newer_managed), Some(bundled.clone())).unwrap();
        assert_eq!(chosen.source, "auto-updated");
        assert_eq!(chosen.version.as_deref(), Some("0.31.0"));

        // Same mlx-lm version, newer core mlx (e.g. 0.33.0 > 0.32.5) prefers auto-updated venv.
        let newer_core_managed = MlxRuntime {
            kind: MlxBackendKind::MlxLm,
            program: "/data/mlx-venv/bin/mlx_lm.server".into(),
            prefix_args: Vec::new(),
            source: "managed venv".into(),
            version: Some("0.30.4".into()),
            mlx_version: Some("0.33.0".into()),
        };
        let chosen = pick_newer_mlx(Some(newer_core_managed), Some(bundled.clone())).unwrap();
        assert_eq!(chosen.source, "auto-updated");
        assert_eq!(chosen.mlx_version.as_deref(), Some("0.33.0"));

        let older_managed = MlxRuntime {
            kind: MlxBackendKind::MlxLm,
            program: "/data/mlx-venv/bin/mlx_lm.server".into(),
            prefix_args: Vec::new(),
            source: "managed venv".into(),
            version: Some("0.29.0".into()),
            mlx_version: Some("0.33.0".into()),
        };
        let chosen = pick_newer_mlx(Some(older_managed), Some(bundled)).unwrap();
        assert_eq!(chosen.source, "bundled");
        assert_eq!(chosen.version.as_deref(), Some("0.30.4"));

        // Reads mlx_lm and core mlx versions from dist-info without confusing mlx_metal or mlx_lm.
        let root = std::env::temp_dir().join(format!("superviser-mlx-ver-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let site = root.join("lib/python3.12/site-packages");
        std::fs::create_dir_all(site.join("mlx_lm-0.30.4.dist-info")).unwrap();
        std::fs::create_dir_all(site.join("mlx-0.33.0.dist-info")).unwrap();
        std::fs::create_dir_all(site.join("mlx_metal-0.33.1.dist-info")).unwrap();
        assert_eq!(read_mlx_lm_version(&root).as_deref(), Some("0.30.4"));
        assert_eq!(read_mlx_core_version(&root).as_deref(), Some("0.33.0"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn detects_fatal_mlx_generation_thread_errors() {
        let log = "2026-12-01 01:12:07,209 - ERROR - mlx_lm.server generation thread died: Model type inkling2_loop not supported.\nValueError: Model type inkling2_loop not supported.\n";
        let err = parse_fatal_load_error(log).unwrap();
        assert!(err.contains("inkling2_loop"), "got: {err}");
        assert!(err.contains("does not support"), "got: {err}");

        let generic = "ERROR - mlx_lm.server generation thread died: Out of memory\n";
        let err2 = parse_fatal_load_error(generic).unwrap();
        assert!(err2.contains("Out of memory"), "got: {err2}");

        assert_eq!(parse_fatal_load_error("INFO - Starting httpd at 127.0.0.1 on port 51223...\n"), None);
    }

    #[test]
    fn swap_dir_atomically_replaces_target_and_keeps_pinned_uv_sha_valid() {
        assert_eq!(UV_PINNED_SHA256_ARM64.len(), 64);
        assert!(UV_PINNED_SHA256_ARM64.bytes().all(|b| b.is_ascii_hexdigit()));

        let root = std::env::temp_dir().join(format!("superviser-mlx-swap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let staging = root.join("mlx-venv.staging");
        let target = root.join("mlx-venv");
        std::fs::create_dir_all(&staging).unwrap();
        std::fs::write(staging.join("VERSION"), "0.32.3\n").unwrap();

        // Swap into absent target.
        swap_dir_atomically(&staging, &target).unwrap();
        assert!(!staging.exists());
        assert_eq!(std::fs::read_to_string(target.join("VERSION")).unwrap(), "0.32.3\n");

        // Swap over existing target replaces it cleanly and deletes backup.
        let staging2 = root.join("mlx-venv.staging2");
        std::fs::create_dir_all(&staging2).unwrap();
        std::fs::write(staging2.join("VERSION"), "0.33.0\n").unwrap();
        swap_dir_atomically(&staging2, &target).unwrap();
        assert!(!staging2.exists());
        assert_eq!(std::fs::read_to_string(target.join("VERSION")).unwrap(), "0.33.0\n");

        // Failed swap restores original target.
        let missing_staging = root.join("does-not-exist");
        assert!(swap_dir_atomically(&missing_staging, &target).is_err());
        assert_eq!(std::fs::read_to_string(target.join("VERSION")).unwrap(), "0.33.0\n");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn shebang_python_parses_uv_polyglot_shim_and_avoids_unrelated_sibling_python() {
        let root = std::env::temp_dir().join(format!("superviser-mlx-shim-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let venv_bin = root.join("Jane Doe/venv/bin");
        let shared_bin = root.join("shared/bin");
        std::fs::create_dir_all(&venv_bin).unwrap();
        std::fs::create_dir_all(&shared_bin).unwrap();

        let venv_py = venv_bin.join("python3");
        std::fs::write(&venv_py, "#!/bin/sh\n").unwrap();
        let shim = shared_bin.join("mlx_lm.server");
        std::fs::write(
            &shim,
            format!("#!/bin/sh\n'''exec' '{}' \"$0\" \"$@\"\n", venv_py.display()),
        )
        .unwrap();
        assert_eq!(shebang_python(&shim), Some(venv_py.clone()));

        // A wrapper in a shared bin dir without mlx_lm in `../lib` must NOT pick an unrelated sibling python3.
        let unrelated_py = shared_bin.join("python3");
        std::fs::write(&unrelated_py, "#!/bin/sh\n").unwrap();
        let opaque_wrapper = shared_bin.join("opaque-mlx");
        std::fs::write(&opaque_wrapper, "#!/bin/sh\necho hi\n").unwrap();
        let rt = MlxRuntime {
            kind: MlxBackendKind::MlxLm,
            program: opaque_wrapper,
            prefix_args: Vec::new(),
            source: "test".into(),
            version: None,
            mlx_version: None,
        };
        assert_eq!(mlx_lm_python(&rt), None);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn detect_quant_respects_digit_boundaries_for_16bit_and_32bit() {
        let empty = serde_json::Map::new();
        assert_eq!(detect_quant(&empty, &empty, "mlx-community/Model-32bit"), (Some(32), "MLX-FP32".into()));
        assert_eq!(detect_quant(&empty, &empty, "mlx-community/Model-32-bit"), (Some(32), "MLX-FP32".into()));
        assert_eq!(detect_quant(&empty, &empty, "mlx-community/Model-16bit"), (Some(16), "MLX-FP16".into()));
        assert_eq!(detect_quant(&empty, &empty, "mlx-community/Model-16-bit"), (Some(16), "MLX-FP16".into()));
        assert_eq!(detect_quant(&empty, &empty, "mlx-community/Model-2bit"), (Some(2), "MLX-2bit".into()));
        assert_eq!(detect_quant(&empty, &empty, "mlx-community/Model-6bit"), (Some(6), "MLX-6bit".into()));
        assert_eq!(detect_quant(&empty, &empty, "mlx-community/Model-4bit-DWQ"), (Some(4), "MLX-4bit".into()));
    }

    #[test]
    fn is_non_chat_uses_token_boundaries_not_raw_substrings() {
        let cfg = |arch: &str| MlxConfig {
            arch: arch.to_string(),
            context_length: Some(32768),
            bits: Some(4),
            quant_label: "MLX-4bit".into(),
            kv: None,
            has_vision: false,
        };
        assert!(!cfg("gpt5").is_non_chat());
        assert!(!cfg("gpt5_moe").is_non_chat());
        assert!(!cfg("GPT5ForCausalLM").is_non_chat());
        assert!(!cfg("qwen3_5_moe").is_non_chat());
        assert!(!cfg("gemma4").is_non_chat());

        assert!(cfg("t5").is_non_chat());
        assert!(cfg("mt5").is_non_chat());
        assert!(cfg("T5ForConditionalGeneration").is_non_chat());
        assert!(cfg("ViTModel").is_non_chat());
        assert!(cfg("CLIPVisionModel").is_non_chat());
        assert!(cfg("BertForMaskedLM").is_non_chat());
        assert!(cfg("deberta-v2").is_non_chat());
        assert!(cfg("xlm_roberta_large").is_non_chat());
        assert!(cfg("stable_diffusion_xl").is_non_chat());
    }

    #[test]
    fn auth_wrapper_401_sets_content_length_and_connection_close() {
        assert!(MLX_LM_AUTH_WRAPPER.contains(r#"send_header("Content-Length""#));
        assert!(MLX_LM_AUTH_WRAPPER.contains(r#"send_header("Connection", "close")"#));
        assert!(MLX_LM_AUTH_WRAPPER.contains("self.close_connection = True"));
    }

    #[test]
    fn relocate_venv_scripts_rewrites_staging_shebangs_and_activate() {
        let root = std::env::temp_dir().join(format!("superviser-mlx-reloc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let staging = root.join("mlx-venv.staging-abc123");
        let final_venv = root.join("mlx-venv");
        std::fs::create_dir_all(staging.join("bin")).unwrap();

        let script = staging.join("bin/mlx_lm.server");
        std::fs::write(
            &script,
            format!("#!{}/bin/python\nimport sys\n", staging.display()),
        )
        .unwrap();
        let activate = staging.join("bin/activate");
        std::fs::write(
            &activate,
            format!("VIRTUAL_ENV=\"{}\"\nexport VIRTUAL_ENV\n", staging.display()),
        )
        .unwrap();

        relocate_venv_scripts(&staging, &final_venv);

        let updated_script = std::fs::read_to_string(&script).unwrap();
        assert!(
            updated_script.starts_with(&format!("#!{}/bin/python\n", final_venv.display())),
            "unexpected shebang: {updated_script}"
        );
        let updated_activate = std::fs::read_to_string(&activate).unwrap();
        assert!(
            updated_activate.contains(&format!("VIRTUAL_ENV=\"{}\"", final_venv.display())),
            "unexpected activate: {updated_activate}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn ignores_hf_sentinel_model_max_length_and_zero_sliding_window() {
        let json = r#"{
            "model_type": "qwen2",
            "model_max_length": 1000000000000000019884624838656,
            "num_hidden_layers": 4,
            "hidden_size": 512,
            "num_attention_heads": 8,
            "num_key_value_heads": 2,
            "head_dim": 64,
            "sliding_window": 0,
            "sliding_window_size": 1024,
            "local_layer_ids": [0, 1]
        }"#;
        let val: Value = serde_json::from_str(json).unwrap();
        let cfg = MlxConfig::parse(&val, "test-model").expect("valid config");
        assert_eq!(cfg.context_length, None, "HF 1e30 sentinel must not saturate to u64::MAX");
        let kv = cfg.kv.expect("kv estimate");
        // Layers 0, 1 use sliding_window_size=1024 (+ 512 batch = 1536 cells), layers 2, 3 full attention.
        assert!(kv.fixed > 0, "sliding_window: 0 must not shadow sliding_window_size");
        assert!(kv.per_token > 0);
    }

    #[test]
    fn dist_info_version_reader_ignores_non_numeric_sibling_packages() {
        let root = std::env::temp_dir().join(format!("superviser-mlx-distinfo-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let site = root.join("lib/python3.12/site-packages");
        std::fs::create_dir_all(site.join("mlx-foo-1.0.dist-info")).unwrap();
        std::fs::create_dir_all(site.join("mlx-0.33.0.dist-info")).unwrap();
        std::fs::create_dir_all(site.join("mlx-metal-0.33.0.dist-info")).unwrap();
        assert_eq!(
            read_mlx_core_version_in_site_packages(&root).as_deref(),
            Some("0.33.0")
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn parses_muse_glimmer_1_5_mlx_config_and_recognizes_packed_quant_config() {
        assert!(is_mlx_repo_file("packed_quant_config.json"));
        let mut layer_types = Vec::new();
        for i in 0..52 {
            layer_types.push(if i % 4 == 3 { "full_attention" } else { "sliding_attention" });
        }
        let val = serde_json::json!({
            "model_type": "muse_glimmer",
            "quantization": { "group_size": 64, "bits": 4, "mode": "affine" },
            "vision_config": { "hidden_size": 1408 },
            "text_config": {
                "model_type": "muse_glimmer_text",
                "num_hidden_layers": 52,
                "num_attention_heads": 32,
                "num_key_value_heads": 2,
                "head_dim": 128,
                "hidden_size": 6656,
                "max_position_embeddings": 1048576,
                "sliding_window": 2048,
                "layer_types": layer_types
            }
        });
        let cfg = MlxConfig::parse(&val, "mlx-community/Muse-Glimmer-1.5-30B-MLX-4bit").unwrap();
        assert_eq!(cfg.arch, "muse_glimmer_text");
        assert_eq!(cfg.context_length, Some(1_048_576));
        assert_eq!(cfg.bits, Some(4));
        assert!(cfg.has_vision);
        let kv = cfg.kv.expect("kv estimate");
        // 13 full-attention layers × 2 kv_heads × 128 head_dim × 2 (K+V) × 2 (F16) = 13,312 B/token.
        assert_eq!(kv.per_token, 13 * 2 * 128 * 2 * 2);
        // 39 sliding-window layers × (2048 + 512) cells × 2 × 128 × 2 × 2 = 102,236,160 B.
        assert_eq!(kv.fixed, 39 * (2048 + SWA_BATCH) * 2 * 128 * 2 * 2);
    }
}
