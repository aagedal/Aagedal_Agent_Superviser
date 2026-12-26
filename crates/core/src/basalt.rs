//! NVIDIA Blackwell Basalt (`jesdga95/basalt`) runtime support:
//! - Hardware/OS eligibility checks (NVIDIA Blackwell `sm_120`/`sm_121` on Linux or Windows),
//! - Pure-Rust `.basalt` (`BASALTMF` v2/v3) binary header & `meta.gguf_kv` inspection,
//! - On-demand GitHub Releases download, SHA-256 verification, and `uv sync` provisioning,
//! - Supervised local `basalt serve --config ... --api-key-file ...` lifecycle behind the guard.

use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::catalog::{KvType, Sampling};
use crate::gguf::{GgufInfo, KvCache, LAZY_PLE_MIN_BYTES};
use crate::paths::Paths;
use crate::runtime::{
    LoadProgress, kill_process_group_sync, port_owned_by_child, read_log_tail, stop_child_group,
};

/// Overrides where the `basalt` executable is found.
pub const BINARY_ENV: &str = "SUPERVISER_BASALT_SERVER";

const RELEASES_API: &str = "https://api.github.com/repos/jesdga95/basalt/releases?per_page=10";
const DOWNLOAD_PREFIX: &str = "https://github.com/jesdga95/basalt/releases/download/";

/// `BASALTMF` container magic and fixed header geometry (`include/basalt/core/model_format.hpp`).
pub const BASALT_MAGIC: &[u8; 8] = b"BASALTMF";
pub const BASALT_HEADER_BYTES: usize = 64 * 1024;
const FILE_HEADER_LEN: usize = 64;
const SECTION_ENTRY_LEN: usize = 128;
const PART_ENTRY_LEN: usize = 40;
const MAX_SECTIONS: usize = (BASALT_HEADER_BYTES - FILE_HEADER_LEN) / SECTION_ENTRY_LEN;
const MAX_META_SECTION_BYTES: u64 = 64 << 20;

/// Default VRAM headroom reserved for CUDA graphs, scratch buffers, and desktop compositor.
const DEFAULT_VRAM_RESERVE_MIB: u64 = 512;
/// Default Basalt conversation disk cache cap when saved conversations are enabled.
const DEFAULT_CONVERSATION_CACHE_DISK_MIB: u64 = 10 * 1024;

/// Human-readable reason shown if Basalt is queried on unsupported hardware or OS.
pub fn unsupported_reason() -> &'static str {
    "Requires an NVIDIA Blackwell GPU (RTX 50-series sm_120 or DGX/RTX Spark sm_121) on Linux or Windows with NVIDIA R580+ driver and CUDA 13."
}

fn target_asset_suffix() -> Option<&'static str> {
    if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        Some("-linux-x64.tar.gz")
    } else if cfg!(all(target_os = "linux", target_arch = "aarch64")) {
        Some("-linux-arm64.tar.gz")
    } else if cfg!(all(target_os = "windows", target_arch = "x86_64")) {
        Some("-windows-x64.zip")
    } else if cfg!(all(target_os = "windows", target_arch = "aarch64")) {
        Some("-windows-arm64.zip")
    } else {
        None
    }
}

fn probe_blackwell_gpu() -> bool {
    if target_asset_suffix().is_none() {
        return false;
    }
    std::process::Command::new("nvidia-smi")
        .args(["--query-gpu=compute_cap", "--format=csv,noheader,nounits"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .is_some_and(|o| {
            crate::hardware::parse_nvidia_blackwell_support(&String::from_utf8_lossy(&o.stdout))
        })
}

/// Returns `true` when this machine has an NVIDIA Blackwell GPU on Linux or Windows, or when the
/// user explicitly configured [`BINARY_ENV`].
pub fn is_supported_platform() -> bool {
    if std::env::var_os(BINARY_ENV).is_some_and(|v| !v.is_empty()) {
        return true;
    }
    static SUPPORTED: OnceLock<bool> = OnceLock::new();
    *SUPPORTED.get_or_init(probe_blackwell_gpu)
}

/// Resolved `basalt` executable along with its detected version and source.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BasaltRuntimeInfo {
    pub path: PathBuf,
    pub version: Option<String>,
    pub source: String,
}

/// Status of the Basalt runtime reported to Settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum BasaltRuntimeStatus {
    Ready {
        version: Option<String>,
        source: String,
    },
    NotInstalled,
    UnsupportedPlatform {
        reason: String,
    },
}

// ---------------------------------------------------------------------------
// `.basalt` (`BASALTMF`) pack naming & binary header inspection
// ---------------------------------------------------------------------------

fn strip_basalt_suffix(file: &str) -> Option<&str> {
    let b = file.as_bytes();
    if b.len() >= 7 && b[b.len() - 7..].eq_ignore_ascii_case(b".basalt") {
        // Safe: matching the 7-byte ASCII suffix guarantees `b.len() - 7` is a UTF-8 char boundary.
        Some(&file[..b.len() - 7])
    } else {
        None
    }
}

/// Splits a multi-part `.basalt` filename such as `"Model-NVFP4-01.basalt"` into
/// `(stem_without_part, part_number_1_based)` (e.g. `("Model-NVFP4", 1)`).
pub fn basalt_part_number(path: &str) -> Option<(&str, u32)> {
    let file = path.rsplit(['/', '\\']).next().unwrap_or(path);
    let stem = strip_basalt_suffix(file)?;
    let (prefix, tail) = stem.rsplit_once('-')?;
    if !prefix.is_empty() && tail.len() == 2 && tail.bytes().all(|b| b.is_ascii_digit()) {
        let num = tail.parse::<u32>().ok()?;
        if (1..=99).contains(&num) {
            return Some((prefix, num));
        }
    }
    None
}

/// Whether `path` is a `.basalt` model pack file.
pub fn is_basalt_file(path: &str) -> bool {
    let file = path.rsplit(['/', '\\']).next().unwrap_or(path);
    !file.starts_with('.') && strip_basalt_suffix(file).is_some()
}

/// Whether `path` is the entry file Basalt accepts for `--model` / config `"model"`:
/// either a single-file `NAME.basalt` or Part 1 (`NAME-01.basalt`) of a multi-part pack.
pub fn is_basalt_entry_file(path: &str) -> bool {
    if !is_basalt_file(path) {
        return false;
    }
    match basalt_part_number(path) {
        Some((_, num)) => num == 1,
        None => true,
    }
}

/// Stable pack stem grouping single-file and multi-part `.basalt` packs
/// (e.g. `"Qwen4-35B-A3B-NVFP4.basalt"` → `"Qwen4-35B-A3B-NVFP4"`,
/// `"DeepSeek-V4.1-Flash-MXFP4-02.basalt"` → `"DeepSeek-V4.1-Flash-MXFP4"`).
pub fn basalt_pack_stem(path: &str) -> Option<String> {
    if !is_basalt_file(path) {
        return None;
    }
    let file = path.rsplit(['/', '\\']).next().unwrap_or(path);
    if let Some((prefix, _)) = basalt_part_number(file) {
        return Some(prefix.to_string());
    }
    let stem = strip_basalt_suffix(file)?;
    (!stem.is_empty()).then(|| stem.to_string())
}

/// Extracts a concise quantization label from a `.basalt` filename (e.g. `"NVFP4"`, `"MXFP4"`,
/// `"NVFP4-F8"`, `"MXFP8"`, `"F8"`, falling back to `"BASALT"`).
pub fn basalt_quant_label(path: &str) -> String {
    let Some(stem) = basalt_pack_stem(path) else {
        return "BASALT".into();
    };
    let upper = stem.to_ascii_uppercase();
    for pat in [
        "NVFP4-MX8",
        "NVFP4-F8",
        "NVFP4_F8",
        "MXFP4-MX8",
        "MXFP4-F8",
        "NVFP4",
        "MXFP4",
        "MXFP8",
        "FP8",
        "F8",
        "INT8",
        "BF16",
        "FP16",
        "Q4_K_M",
        "Q4_K_XL",
        "Q8_0",
    ] {
        if upper.ends_with(&format!("-{pat}"))
            || upper.ends_with(&format!("_{pat}"))
            || upper == pat
        {
            return pat.replace('_', "-");
        }
    }
    if upper.contains("NVFP4") {
        return "NVFP4".into();
    }
    if upper.contains("MXFP4") {
        return "MXFP4".into();
    }
    if upper.contains("MXFP8") {
        return "MXFP8".into();
    }
    if upper.contains("STQ") || upper.contains("TRELLIS") {
        return "STQ".into();
    }
    "BASALT".into()
}

fn contains_low_quant_token(haystack: &str, needle: &str) -> bool {
    let bytes = haystack.as_bytes();
    let mut start = 0;
    while let Some(rel) = haystack[start..].find(needle) {
        let idx = start + rel;
        let end = idx + needle.len();
        let left_ok = idx == 0 || {
            let b = bytes[idx - 1];
            !b.is_ascii_alphanumeric() && b != b'.'
        };
        let right_ok = needle.ends_with('_')
            || end == bytes.len()
            || !bytes[end].is_ascii_alphanumeric();
        if left_ok && right_ok {
            return true;
        }
        start = idx + 1;
    }
    false
}

/// Whether a `.basalt` pack's quantization meets Agent Superviser's 4-bit quality policy.
/// Sub-4-bit STQ-Trellis / IQ1–IQ3 packs are excluded from automatic offers.
pub fn is_basalt_quant_allowed(path: &str) -> bool {
    let file = path.rsplit(['/', '\\']).next().unwrap_or(path);
    let stem = strip_basalt_suffix(file).unwrap_or(file);
    let lower = stem.to_ascii_lowercase();
    for low in [
        "iq1", "iq2", "iq3", "q1_", "q2_", "q3_", "tq1", "tq2", "trellis", "stq", "1.5bpw",
        "2bpw", "2.5bpw", "3bpw", "3.5bpw",
    ] {
        if contains_low_quant_token(&lower, low) {
            return false;
        }
    }
    true
}

/// Preference rank for choosing a default `.basalt` pack inside a Hugging Face repository
/// (lower is better: NVFP4 / MXFP4 first, then F8/MXFP8, then other packs).
pub fn basalt_quant_rank(label: &str) -> u8 {
    match label.to_ascii_uppercase().as_str() {
        "NVFP4" => 0,
        "NVFP4-MX8" => 1,
        "NVFP4-F8" => 2,
        "MXFP4" => 3,
        "MXFP4-MX8" | "MXFP4-F8" => 4,
        "F8" | "FP8" => 5,
        "MXFP8" => 6,
        "Q4-K-M" | "Q4-K-XL" => 7,
        "INT8" | "Q8-0" => 8,
        "BF16" | "FP16" => 9,
        _ => 10,
    }
}

/// One section entry from a `BASALTMF` 64 KiB header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BasaltSection {
    pub name: String,
    pub part: u8,
    pub offset: u64,
    pub bytes: u64,
}

/// Parsed 64 KiB `BASALTMF` header (v2 single-file or v3 single/multi-part).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BasaltHeader {
    pub version: u32,
    pub file_bytes: u64,
    pub part: u8,
    pub extra_parts: u8,
    pub total_pack_bytes: u64,
    pub sections: Vec<BasaltSection>,
}

impl BasaltHeader {
    /// Parses a `BASALTMF` header from the first 64 KiB (or as many bytes as cover `FileHeader` +
    /// its section & part tables) of a `.basalt` file.
    pub fn parse(data: &[u8]) -> anyhow::Result<Self> {
        anyhow::ensure!(
            data.len() >= FILE_HEADER_LEN,
            "file is shorter than a 64-byte BASALTMF header"
        );
        anyhow::ensure!(
            &data[..8] == BASALT_MAGIC,
            "not a .basalt model file (missing BASALTMF magic)"
        );
        let version = u32::from_le_bytes(data[8..12].try_into().unwrap());
        anyhow::ensure!(
            matches!(version, 2 | 3),
            "unsupported .basalt format version {version} (expected 2 or 3)"
        );
        let n_sections = u32::from_le_bytes(data[12..16].try_into().unwrap()) as usize;
        anyhow::ensure!(
            n_sections <= MAX_SECTIONS,
            "invalid .basalt section count {n_sections} (max {MAX_SECTIONS})"
        );
        let file_bytes = u64::from_le_bytes(data[16..24].try_into().unwrap());
        let part = data[24];
        let extra_parts = data[25];
        anyhow::ensure!(
            part == 0,
            "not part 1 of a .basalt pack (part index {part})"
        );

        let sections_end = FILE_HEADER_LEN + n_sections * SECTION_ENTRY_LEN;
        let parts_end = sections_end + (extra_parts as usize) * PART_ENTRY_LEN;
        anyhow::ensure!(
            parts_end <= BASALT_HEADER_BYTES && parts_end <= data.len(),
            ".basalt header truncated (need {parts_end} bytes, have {})",
            data.len()
        );

        let mut sections = Vec::with_capacity(n_sections);
        for i in 0..n_sections {
            let base = FILE_HEADER_LEN + i * SECTION_ENTRY_LEN;
            let name_raw = &data[base..base + 64];
            let name_len = name_raw.iter().position(|&b| b == 0).unwrap_or(64);
            let name = std::str::from_utf8(&name_raw[..name_len])
                .context("non-UTF-8 section name in .basalt header")?
                .to_string();
            let offset = u64::from_le_bytes(data[base + 64..base + 72].try_into().unwrap());
            let bytes = u64::from_le_bytes(data[base + 72..base + 80].try_into().unwrap());
            let sec_part = data[base + 112];
            sections.push(BasaltSection {
                name,
                part: sec_part,
                offset,
                bytes,
            });
        }

        let mut total_pack_bytes = file_bytes;
        for i in 0..extra_parts as usize {
            let base = sections_end + i * PART_ENTRY_LEN;
            let part_bytes = u64::from_le_bytes(data[base..base + 8].try_into().unwrap());
            total_pack_bytes = total_pack_bytes.saturating_add(part_bytes);
        }

        Ok(Self {
            version,
            file_bytes,
            part,
            extra_parts,
            total_pack_bytes,
            sections,
        })
    }

    pub fn section(&self, name: &str) -> Option<&BasaltSection> {
        self.sections.iter().find(|s| s.name == name)
    }

    /// Bytes of routed MoE experts (`experts` section) that Basalt can keep in VRAM or offload to
    /// pinned host RAM when VRAM is smaller than the full model.
    pub fn experts_bytes(&self) -> u64 {
        self.sections
            .iter()
            .filter(|s| s.name == "experts")
            .map(|s| s.bytes)
            .fold(0u64, u64::saturating_add)
    }

    /// Bytes of standalone Engram / PLE lookup tables stored in an `engram` section.
    pub fn engram_section_bytes(&self) -> u64 {
        self.sections
            .iter()
            .filter(|s| s.name == "engram")
            .map(|s| s.bytes)
            .fold(0u64, u64::saturating_add)
    }

    /// Bytes of vision projector/encoder data (`vision/*`). With `--vision dynamic`, these stay
    /// off the GPU at rest and borrow expert-cache slots only when an image is encoded.
    pub fn vision_bytes(&self) -> u64 {
        self.sections
            .iter()
            .filter(|s| s.name.starts_with("vision/"))
            .map(|s| s.bytes)
            .fold(0u64, u64::saturating_add)
    }

    pub fn has_vision(&self) -> bool {
        self.sections.iter().any(|s| s.name.starts_with("vision/"))
    }

    pub fn has_drafter(&self) -> bool {
        self.sections.iter().any(|s| {
            s.name.starts_with("mtp/")
                || s.name.starts_with("dflash")
                || s.name.starts_with("dspark/")
        })
    }

    /// Non-expert weights that stay VRAM-resident (dense projections, embeddings, LM head,
    /// hyper-connections, and built-in drafters), excluding routed MoE experts, Engram/PLE
    /// lookup tables, dynamic vision sidecars, tokenizer files, and JSON metadata.
    pub fn vram_core_bytes(&self, ple_lazy_bytes: u64) -> u64 {
        let mut core = 0u64;
        let mut remaining_ple = ple_lazy_bytes;
        for s in &self.sections {
            if s.name == "meta"
                || s.name == "experts"
                || s.name == "experts.layout"
                || s.name == "engram"
                || s.name.starts_with("tokenizer/")
                || s.name.starts_with("vision/")
            {
                continue;
            }
            if s.name == "gguf" && remaining_ple > 0 {
                let deduct = remaining_ple.min(s.bytes);
                core = core.saturating_add(s.bytes - deduct);
                remaining_ple -= deduct;
            } else {
                core = core.saturating_add(s.bytes);
            }
        }
        core
    }
}

/// Parsed metadata extracted from a `.basalt` pack's `BASALTMF` header and `meta` JSON section.
#[derive(Debug, Clone, PartialEq)]
pub struct BasaltFileInfo {
    pub header: BasaltHeader,
    pub arch: String,
    pub name: Option<String>,
    pub context_length: Option<u64>,
    pub kv: Option<KvCache>,
    pub sampling: Option<Sampling>,
    /// Bytes of `per_layer_token_embd.weight` / `engram` lookup tables streamed from disk/RAM.
    pub lazy_bytes: u64,
    /// Bytes of routed MoE experts offloadable to host RAM (`0` for dense models).
    pub experts_bytes: u64,
    /// Minimum VRAM-resident core weights (dense layers + embeddings + head + drafters).
    pub vram_core_bytes: u64,
    pub has_vision: bool,
    pub has_drafter: bool,
}

fn json_u64(val: &Value) -> Option<u64> {
    val.as_u64()
        .or_else(|| val.as_i64().filter(|&n| n >= 0).map(|n| n as u64))
        .or_else(|| val.as_bool().map(u64::from))
        .or_else(|| {
            val.as_f64()
                .filter(|&f| f.is_finite() && f >= 0.0 && f < (u64::MAX as f64) && f.fract() == 0.0)
                .map(|f| f as u64)
        })
}

fn json_f32(val: &Value) -> Option<f32> {
    val.as_f64()
        .filter(|f| f.is_finite())
        .map(|f| f as f32)
}

/// Converts a `.basalt` `meta["gguf_kv"]` JSON map into a [`GgufInfo`] so KV-cache sizing reuses
/// the exact architecture rules in [`crate::gguf`].
pub fn gguf_info_from_meta(meta: &Value) -> anyhow::Result<GgufInfo> {
    let kv = meta
        .get("gguf_kv")
        .and_then(Value::as_object)
        .context(".basalt meta JSON is missing `gguf_kv`")?;

    let arch = kv
        .get("general.architecture")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .context(".basalt meta `gguf_kv` has no `general.architecture`")?
        .to_string();

    let name = kv
        .get("general.name")
        .and_then(Value::as_str)
        .or_else(|| meta.get("name").and_then(Value::as_str))
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let kind = kv
        .get("general.type")
        .and_then(Value::as_str)
        .map(str::to_string);

    let file_type = kv.get("general.file_type").and_then(json_u64);

    let prefix = format!("{arch}.");
    let mut ints = HashMap::new();
    let mut int_arrays = HashMap::new();

    for (key, val) in kv {
        let Some(rest) = key.strip_prefix(&prefix) else {
            continue;
        };
        if let Some(n) = json_u64(val) {
            ints.insert(rest.to_string(), n);
        } else if let Some(arr) = val.as_array()
            && !arr.is_empty()
            && arr.len() <= 4096
            && matches!(
                rest,
                "attention.head_count" | "attention.head_count_kv" | "attention.sliding_window_pattern"
            )
        {
            let parsed: Option<Vec<u64>> = arr.iter().map(json_u64).collect();
            if let Some(v) = parsed {
                int_arrays.insert(rest.to_string(), v);
            }
        }
    }

    Ok(GgufInfo {
        arch,
        name,
        kind,
        file_type,
        ints,
        int_arrays,
    })
}

fn sampling_from_meta(meta: &Value) -> Option<Sampling> {
    let kv = meta.get("gguf_kv")?.as_object()?;
    let temperature = kv.get("general.sampling.temp").and_then(json_f32)?;
    let top_p = kv
        .get("general.sampling.top_p")
        .and_then(json_f32)
        .unwrap_or(1.0);
    let top_k = kv
        .get("general.sampling.top_k")
        .and_then(json_u64)
        .and_then(|v| u32::try_from(v).ok())
        .unwrap_or(0);
    let min_p = kv
        .get("general.sampling.min_p")
        .and_then(json_f32)
        .unwrap_or(0.0);
    let presence_penalty = kv
        .get("general.sampling.presence_penalty")
        .and_then(json_f32)
        .unwrap_or(0.0);
    let repeat_penalty = kv
        .get("general.sampling.repeat_penalty")
        .and_then(json_f32)
        .unwrap_or(1.0);
    Some(Sampling {
        temperature,
        top_p,
        top_k,
        min_p,
        presence_penalty,
        repeat_penalty,
    })
}

fn ple_lazy_bytes_from_meta(meta: &Value, gguf: &GgufInfo, has_engram_section: bool) -> u64 {
    if !gguf.has_lazy_ple_arch() {
        return 0;
    }
    let Some(tensors) = meta.get("tensors").and_then(Value::as_object) else {
        return 0;
    };
    let Some(entry) = tensors
        .get("per_layer_token_embd.weight")
        .and_then(Value::as_object)
    else {
        return 0;
    };
    if has_engram_section && entry.get("section").and_then(Value::as_str) != Some("gguf") {
        return 0;
    }
    let bytes = entry
        .get("size")
        .or_else(|| entry.get("bytes"))
        .and_then(json_u64)
        .unwrap_or(0);
    if bytes >= LAZY_PLE_MIN_BYTES {
        bytes
    } else {
        0
    }
}

fn meta_has_vision(meta: &Value) -> bool {
    meta.get("gguf_kv")
        .and_then(Value::as_object)
        .is_some_and(|kv| {
            kv.keys()
                .any(|k| k.ends_with(".vision.block_count") || k.starts_with("clip.vision."))
        })
}

/// Combines a parsed [`BasaltHeader`] with its `meta` JSON payload into [`BasaltFileInfo`].
pub fn parse_file_info(header: BasaltHeader, meta_bytes: &[u8]) -> anyhow::Result<BasaltFileInfo> {
    let meta: Value =
        serde_json::from_slice(meta_bytes).context("parsing .basalt `meta` JSON section")?;
    let gguf = gguf_info_from_meta(&meta)?;
    let engram_sec = header.engram_section_bytes();
    let ple_in_gguf = ple_lazy_bytes_from_meta(&meta, &gguf, engram_sec > 0);
    let lazy_bytes = ple_in_gguf.saturating_add(engram_sec);
    let experts_bytes = header.experts_bytes();
    let vram_core_bytes = header.vram_core_bytes(ple_in_gguf);
    let has_vision = header.has_vision() || meta_has_vision(&meta);
    let has_drafter = header.has_drafter() || meta.get("drafter").is_some_and(Value::is_object);
    let context_length = gguf.context_length();
    let kv = gguf.kv_cache();
    let sampling = sampling_from_meta(&meta);
    let arch = gguf.arch;
    let name = gguf.name;

    Ok(BasaltFileInfo {
        header,
        arch,
        name,
        context_length,
        kv,
        sampling,
        lazy_bytes,
        experts_bytes,
        vram_core_bytes,
        has_vision,
        has_drafter,
    })
}

/// Reads and parses a local `.basalt` Part 1 file's 64 KiB header and `meta` section.
pub fn read_local_file(path: &Path) -> anyhow::Result<BasaltFileInfo> {
    let mut file =
        std::fs::File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let mut hdr_buf = Vec::with_capacity(BASALT_HEADER_BYTES);
    (&mut file)
        .take(BASALT_HEADER_BYTES as u64)
        .read_to_end(&mut hdr_buf)?;
    let header = BasaltHeader::parse(&hdr_buf)?;
    let meta_sec = header
        .section("meta")
        .context(".basalt header has no `meta` section")?;
    anyhow::ensure!(
        meta_sec.part == 0,
        ".basalt `meta` section is not in part 1 (part {})",
        meta_sec.part
    );
    anyhow::ensure!(
        meta_sec.bytes > 0 && meta_sec.bytes <= MAX_META_SECTION_BYTES,
        ".basalt `meta` section size {} out of range",
        meta_sec.bytes
    );
    file.seek(SeekFrom::Start(meta_sec.offset))?;
    let mut meta_buf = vec![0u8; meta_sec.bytes as usize];
    file.read_exact(&mut meta_buf)
        .context("reading .basalt `meta` section")?;
    parse_file_info(header, &meta_buf)
}

// ---------------------------------------------------------------------------
// Managed runtime resolution, download, `uv sync`, and updates
// ---------------------------------------------------------------------------

fn binary_filename() -> &'static str {
    if cfg!(windows) {
        "basalt.exe"
    } else {
        "basalt"
    }
}

fn read_version_file(dir: &Path) -> Option<String> {
    std::fs::read_to_string(dir.join("VERSION"))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn is_safe_basalt_tag(tag: &str) -> bool {
    if tag != tag.trim() {
        return false;
    }
    let trimmed = tag.strip_prefix(['v', 'V']).unwrap_or(tag);
    !trimmed.is_empty()
        && !tag.contains('/')
        && !tag.contains('\\')
        && !tag.contains("..")
        && !tag.contains('\0')
        && trimmed
            .split('.')
            .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
}

fn is_safe_asset_name(name: &str) -> bool {
    !name.is_empty()
        && !name.contains('/')
        && !name.contains('\\')
        && !name.contains("..")
        && !name.contains('\0')
}

pub fn parse_basalt_version(raw: &str) -> Option<(u64, u64, u64)> {
    let trimmed = raw
        .trim()
        .trim_start_matches("Basalt")
        .trim_start_matches("basalt")
        .trim();
    let trimmed = trimmed.strip_prefix(['v', 'V']).unwrap_or(trimmed);
    let core = trimmed.split(['-', ' ', '+']).next()?;
    let mut nums = core.split('.');
    let major = nums.next()?.parse::<u64>().ok()?;
    let minor = nums.next().unwrap_or("0").parse::<u64>().ok()?;
    let patch = nums.next().unwrap_or("0").parse::<u64>().ok()?;
    Some((major, minor, patch))
}

pub fn is_newer_basalt_version(candidate: &str, current: &str) -> bool {
    match (parse_basalt_version(candidate), parse_basalt_version(current)) {
        (Some(a), Some(b)) => a > b,
        (Some(_), None) => true,
        _ => false,
    }
}

/// Locates the app-managed Basalt build in `<data>/basalt/<tag>/bin/basalt` pointed to by
/// `<data>/basalt/current`.
pub fn managed_basalt(paths: &Paths) -> Option<(PathBuf, String)> {
    let root = paths.managed_basalt_dir();
    let tag = std::fs::read_to_string(root.join("current"))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| is_safe_basalt_tag(s))?;
    let dir = root.join(&tag);
    let bin = dir.join("bin").join(binary_filename());
    if !bin.is_file() {
        return None;
    }
    let version = read_version_file(&dir).unwrap_or(tag);
    Some((bin, version))
}

/// Resolves the active `basalt` executable, preferring:
/// 1. [`BINARY_ENV`] (`SUPERVISER_BASALT_SERVER`)
/// 2. App-managed on-demand build (`<data>/basalt/current`)
/// 3. System `PATH` (`basalt`)
pub fn resolve_basalt(paths: Option<&Paths>) -> Option<BasaltRuntimeInfo> {
    if let Some(path) = std::env::var_os(BINARY_ENV).filter(|v| !v.is_empty()) {
        return Some(BasaltRuntimeInfo {
            path: PathBuf::from(path),
            version: None,
            source: BINARY_ENV.into(),
        });
    }
    if let Some((path, version)) = paths.and_then(managed_basalt) {
        return Some(BasaltRuntimeInfo {
            path,
            version: Some(version),
            source: "managed".into(),
        });
    }
    crate::paths::find_program("basalt").map(|path| {
        let version = path
            .parent()
            .and_then(|p| read_version_file(p).or_else(|| p.parent().and_then(read_version_file)));
        BasaltRuntimeInfo {
            path,
            version,
            source: "system PATH".into(),
        }
    })
}

pub fn runtime_status(paths: &Paths) -> BasaltRuntimeStatus {
    if !is_supported_platform() {
        return BasaltRuntimeStatus::UnsupportedPlatform {
            reason: unsupported_reason().into(),
        };
    }
    match resolve_basalt(Some(paths)) {
        Some(info) => BasaltRuntimeStatus::Ready {
            version: info.version,
            source: info.source,
        },
        None => BasaltRuntimeStatus::NotInstalled,
    }
}

static BASALT_REMOVE_GEN: AtomicU64 = AtomicU64::new(0);

fn basalt_activation_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

fn install_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

/// Removes the app-managed Basalt runtime (`<data>/basalt`) and its disk conversation cache
/// (`<cache>/basalt-conversations`). Returns `true` if anything was removed.
pub fn remove_managed_runtime(paths: &Paths) -> anyhow::Result<bool> {
    let _guard = basalt_activation_lock()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    BASALT_REMOVE_GEN.fetch_add(1, Ordering::AcqRel);
    let mut removed = false;
    for dir in [paths.managed_basalt_dir(), paths.basalt_cache_dir()] {
        if dir.exists() {
            std::fs::remove_dir_all(&dir)
                .with_context(|| format!("removing {}", dir.display()))?;
            removed = true;
        }
    }
    Ok(removed)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct BasaltReleaseAsset {
    tag: String,
    name: String,
    url: String,
    sha256: String,
}

#[derive(Debug, Deserialize)]
struct GitHubRelease {
    tag_name: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    assets: Vec<GitHubAsset>,
}

#[derive(Debug, Deserialize)]
struct GitHubAsset {
    name: String,
    browser_download_url: String,
    #[serde(default)]
    digest: Option<String>,
}

fn select_latest_basalt_release(
    releases: &[GitHubRelease],
    asset_suffix: &str,
) -> Option<BasaltReleaseAsset> {
    let mut best: Option<BasaltReleaseAsset> = None;
    for r in releases {
        if r.draft || r.prerelease || !is_safe_basalt_tag(&r.tag_name) {
            continue;
        }
        let Some(asset) = r.assets.iter().find(|a| {
            is_safe_asset_name(&a.name)
                && a.name.starts_with("basalt-")
                && a.name.ends_with(asset_suffix)
                && crate::app_update::is_trusted_url(&a.browser_download_url, DOWNLOAD_PREFIX)
        }) else {
            continue;
        };
        let Some(sha256) = asset
            .digest
            .as_deref()
            .and_then(|d| d.strip_prefix("sha256:"))
            .map(|h| h.trim().to_ascii_lowercase())
            .filter(|h| h.len() == 64 && h.chars().all(|c| c.is_ascii_hexdigit()))
        else {
            continue;
        };
        let candidate = BasaltReleaseAsset {
            tag: r.tag_name.clone(),
            name: asset.name.clone(),
            url: asset.browser_download_url.clone(),
            sha256,
        };
        let replace = match &best {
            None => true,
            Some(prev) => is_newer_basalt_version(&candidate.tag, &prev.tag),
        };
        if replace {
            best = Some(candidate);
        }
    }
    best
}

fn find_extracted_basalt_root(extract_dir: &Path) -> Option<PathBuf> {
    let bin_rel = Path::new("bin").join(binary_filename());
    if extract_dir.join(&bin_rel).is_file() {
        return Some(extract_dir.to_path_buf());
    }
    for entry in std::fs::read_dir(extract_dir).ok()?.flatten() {
        let p = entry.path();
        if p.is_dir() && p.join(&bin_rel).is_file() {
            return Some(p);
        }
    }
    None
}

pub(crate) fn verify_no_escaping_symlinks(root: &Path, dir: &Path) -> anyhow::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let meta = std::fs::symlink_metadata(&path)?;
        if meta.file_type().is_symlink() {
            let raw_target = std::fs::read_link(&path).with_context(|| {
                format!("reading symlink {} in Basalt archive", path.display())
            })?;
            anyhow::ensure!(
                !raw_target.is_absolute(),
                "Basalt archive symlink {} uses an absolute target",
                path.display()
            );
            let target = std::fs::canonicalize(&path).with_context(|| {
                format!("resolving symlink {} in Basalt archive", path.display())
            })?;
            anyhow::ensure!(
                target.starts_with(root),
                "Basalt archive symlink {} escapes extraction root",
                path.display()
            );
        } else if meta.is_dir() {
            verify_no_escaping_symlinks(root, &path)?;
        }
    }
    Ok(())
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> anyhow::Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let from = entry.path();
        let to = dst.join(entry.file_name());
        let meta = std::fs::symlink_metadata(&from)?;
        if meta.file_type().is_symlink() {
            #[cfg(unix)]
            {
                let link_target = std::fs::read_link(&from)?;
                std::os::unix::fs::symlink(link_target, &to)?;
            }
            #[cfg(not(unix))]
            {
                if from.is_dir() {
                    copy_dir_recursive(&from, &to)?;
                } else {
                    std::fs::copy(&from, &to)?;
                }
            }
        } else if meta.is_dir() {
            copy_dir_recursive(&from, &to)?;
        } else {
            std::fs::copy(&from, &to)?;
            #[cfg(unix)]
            {
                let _ = std::fs::set_permissions(&to, meta.permissions());
            }
        }
    }
    Ok(())
}

fn prune_old_basalt_versions(managed_root: &Path, keep_tag: &str) {
    let Ok(entries) = std::fs::read_dir(managed_root) else {
        return;
    };
    let mut others = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if name_str == "current" || name_str == keep_tag || name_str.starts_with('.') {
            continue;
        }
        let path = entry.path();
        if path.is_dir() {
            others.push((parse_basalt_version(name_str), name_str.to_string(), path));
        }
    }
    // Keep one previous version alongside the active version so an in-flight Basalt server
    // using dynamic vision or `.venv` imports isn't broken by a background auto-update.
    others.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
    for (_, _, path) in others.into_iter().skip(1) {
        let _ = std::fs::remove_dir_all(&path);
    }
}

struct StagingDirGuard(Option<PathBuf>);
impl Drop for StagingDirGuard {
    fn drop(&mut self) {
        if let Some(dir) = self.0.take() {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

async fn download_and_activate_basalt(
    paths: &Paths,
    only_if_newer: bool,
    mut on_progress: impl FnMut(f32, &str),
) -> anyhow::Result<Option<BasaltRuntimeInfo>> {
    if !is_supported_platform() {
        bail!("{}", unsupported_reason());
    }
    let asset_suffix = target_asset_suffix().context(unsupported_reason())?;

    let start_remove_gen = BASALT_REMOVE_GEN.load(Ordering::Acquire);
    on_progress(0.02, "Checking latest Basalt release…");

    let client = crate::app_update::build_trusted_updater_http_client(
        Duration::from_secs(600),
        false,
    )
    .context("building HTTP client for Basalt")?;

    let releases: Vec<GitHubRelease> = client
        .get(RELEASES_API)
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
        .context("fetching Basalt GitHub releases")?
        .error_for_status()
        .context("Basalt GitHub releases request failed")?
        .json()
        .await
        .context("parsing Basalt GitHub releases JSON")?;

    let latest = select_latest_basalt_release(&releases, asset_suffix)
        .with_context(|| format!("no verified Basalt release asset found for {asset_suffix}"))?;

    if only_if_newer
        && let Some((_, current_ver)) = managed_basalt(paths)
        && !is_newer_basalt_version(&latest.tag, &current_ver)
    {
        return Ok(None);
    }

    let managed_root = paths.managed_basalt_dir();
    let mut nonce = [0u8; 6];
    let _ = getrandom::fill(&mut nonce);
    let nonce_hex = hex::encode(nonce);

    let tmp_root = paths.cache.join(format!("basalt-update-{nonce_hex}"));
    tokio::fs::create_dir_all(&tmp_root).await?;
    let _tmp_guard = StagingDirGuard(Some(tmp_root.clone()));

    let install_result: anyhow::Result<Option<BasaltRuntimeInfo>> = async {
        on_progress(0.05, &format!("Downloading Basalt {}…", latest.tag));
        let archive_path = tmp_root.join(&latest.name);
        let resp = client
            .get(&latest.url)
            .send()
            .await
            .with_context(|| format!("downloading {}", latest.url))?
            .error_for_status()
            .with_context(|| format!("download failed for {}", latest.url))?;

        const MAX_ARCHIVE_BYTES: u64 = 1024 * 1024 * 1024;
        let total_len = resp.content_length();
        if let Some(len) = total_len
            && len > MAX_ARCHIVE_BYTES
        {
            bail!(
                "Basalt archive {} is too large ({len} bytes > {MAX_ARCHIVE_BYTES} bytes)",
                latest.name
            );
        }

        let mut downloaded: u64 = 0;
        let mut hasher = Sha256::new();
        let mut file = tokio::fs::File::create(&archive_path)
            .await
            .context("creating Basalt download file")?;
        let mut stream = resp.bytes_stream();
        let mut last_reported = Instant::now();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.context("reading Basalt archive chunk")?;
            downloaded = downloaded.saturating_add(chunk.len() as u64);
            if downloaded > MAX_ARCHIVE_BYTES {
                bail!(
                    "Basalt archive {} exceeded maximum allowed size ({MAX_ARCHIVE_BYTES} bytes)",
                    latest.name
                );
            }
            hasher.update(&chunk);
            tokio::io::AsyncWriteExt::write_all(&mut file, &chunk)
                .await
                .context("writing Basalt archive")?;
            if last_reported.elapsed() >= Duration::from_millis(120) {
                last_reported = Instant::now();
                let frac = match total_len {
                    Some(total) if total > 0 => {
                        0.06 + (downloaded as f32 / total as f32).clamp(0.0, 1.0) * 0.48
                    }
                    _ => 0.30,
                };
                let mb = downloaded as f64 / (1024.0 * 1024.0);
                let msg = match total_len {
                    Some(total) if total > 0 => format!(
                        "Downloading Basalt {} ({mb:.0} / {:.0} MB)…",
                        latest.tag,
                        total as f64 / (1024.0 * 1024.0)
                    ),
                    _ => format!("Downloading Basalt {} ({mb:.0} MB)…", latest.tag),
                };
                on_progress(frac, &msg);
            }
        }
        tokio::io::AsyncWriteExt::flush(&mut file).await?;
        drop(file);

        on_progress(0.56, "Verifying Basalt checksum…");
        let actual_sha = hex::encode(hasher.finalize());
        if actual_sha != latest.sha256 {
            bail!(
                "SHA-256 mismatch for {}: expected {}, got {actual_sha}",
                latest.name,
                latest.sha256
            );
        }

        on_progress(0.60, "Extracting Basalt runtime…");
        let extract_dir = tmp_root.join("extracted");
        tokio::fs::create_dir_all(&extract_dir).await?;
        if latest.name.ends_with(".zip") {
            let out = tokio::process::Command::new("powershell")
                .args([
                    "-NoProfile",
                    "-NonInteractive",
                    "-Command",
                    "Expand-Archive -LiteralPath $env:SUPERVISER_ARCHIVE -DestinationPath $env:SUPERVISER_DEST -Force",
                ])
                .env("SUPERVISER_ARCHIVE", &archive_path)
                .env("SUPERVISER_DEST", &extract_dir)
                .kill_on_drop(true)
                .output()
                .await
                .context("extracting Basalt zip archive")?;
            if !out.status.success() {
                bail!(
                    "PowerShell Expand-Archive failed extracting Basalt: {}",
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
                .arg(&archive_path)
                .arg("-C")
                .arg(&extract_dir)
                .kill_on_drop(true)
                .output()
                .await
                .context("extracting Basalt archive")?;
            if !tar.status.success() {
                bail!(
                    "tar failed extracting Basalt: {}",
                    String::from_utf8_lossy(&tar.stderr).trim()
                );
            }
        }

        let verify_dir = tmp_root.join("staged");
        let extract_dir_for_copy = extract_dir.clone();
        let staging_dir_for_copy = verify_dir.clone();
        let tag_for_copy = latest.tag.clone();

        let staged_bin = tokio::task::spawn_blocking(move || -> anyhow::Result<PathBuf> {
            let canon_extract = std::fs::canonicalize(&extract_dir_for_copy)?;
            let src_root = find_extracted_basalt_root(&extract_dir_for_copy)
                .context("downloaded Basalt archive did not contain bin/basalt")?;
            let canon_src = std::fs::canonicalize(&src_root)?;
            anyhow::ensure!(
                canon_src.starts_with(&canon_extract),
                "extracted Basalt root escapes extraction directory"
            );
            verify_no_escaping_symlinks(&canon_src, &canon_src)?;

            if let Some(parent) = staging_dir_for_copy.parent() {
                std::fs::create_dir_all(parent)?;
            }
            if staging_dir_for_copy.exists() {
                let _ = std::fs::remove_dir_all(&staging_dir_for_copy);
            }
            copy_dir_recursive(&canon_src, &staging_dir_for_copy)?;

            let staged_bin = staging_dir_for_copy.join("bin").join(binary_filename());
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                for rel in ["bin/basalt", "bin/basalt-vision", "bin/basalt-bench"] {
                    let p = staging_dir_for_copy.join(rel);
                    if p.is_file() {
                        let _ = std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755));
                    }
                }
            }
            std::fs::write(
                staging_dir_for_copy.join("VERSION"),
                format!("{tag_for_copy}\n"),
            )?;
            Ok(staged_bin)
        })
        .await
        .context("staging Basalt task panicked")??;

        // Basalt's prebuilt release archives require `uv sync` in the unpacked folder to create
        // `.venv` with the pinned Python 3.12+ server packages. Pre-create `.venv` with
        // `--relocatable` so moving/copying `verify_dir` into `<data>/basalt/<tag>` preserves
        // valid console entrypoints after `tmp_root` is deleted.
        if verify_dir.join("pyproject.toml").is_file() {
            on_progress(0.68, "Setting up Basalt Python environment (uv sync)…");
            let uv = crate::mlx::ensure_uv(paths)
                .await
                .context("bootstrapping uv for Basalt server environment")?;
            let venv_out = tokio::time::timeout(
                Duration::from_secs(120),
                tokio::process::Command::new(&uv)
                    .args(["venv", "--relocatable", "--allow-existing", ".venv"])
                    .current_dir(&verify_dir)
                    .kill_on_drop(true)
                    .output(),
            )
            .await;
            if let Ok(Ok(out)) = venv_out
                && !out.status.success()
            {
                tracing::debug!(
                    "uv venv --relocatable exited with {}: {}",
                    out.status,
                    String::from_utf8_lossy(&out.stderr).trim()
                );
            }
            let mut sync_args = vec!["sync"];
            if verify_dir.join("uv.lock").is_file() {
                sync_args.extend(["--locked", "--inexact"]);
            }
            let sync_fut = tokio::process::Command::new(&uv)
                .args(&sync_args)
                .current_dir(&verify_dir)
                .kill_on_drop(true)
                .output();
            let sync_out = match tokio::time::timeout(Duration::from_secs(600), sync_fut).await {
                Ok(Ok(out)) => out,
                Ok(Err(e)) => return Err(e).context("running `uv sync` for Basalt"),
                Err(_) => bail!("timed out after 10m running `uv sync` for Basalt"),
            };
            if !sync_out.status.success() {
                bail!(
                    "`uv sync` failed preparing Basalt's Python environment ({}): {}",
                    sync_out.status,
                    String::from_utf8_lossy(&sync_out.stderr).trim()
                );
            }
        }

        on_progress(0.90, "Verifying Basalt binary…");
        let mut check_cmd = tokio::process::Command::new(&staged_bin);
        check_cmd
            .arg("--version")
            .current_dir(&verify_dir)
            .env_clear()
            .kill_on_drop(true);
        for key in ["PATH", "SYSTEMROOT", "WINDIR", "TEMP", "TMP", "HOME", "USERPROFILE"] {
            if let Some(val) = std::env::var_os(key) {
                check_cmd.env(key, val);
            }
        }
        let check = check_cmd.output();
        let out = match tokio::time::timeout(Duration::from_secs(15), check).await {
            Ok(Ok(out)) => out,
            Ok(Err(e)) => return Err(e).context("failed executing downloaded basalt --version"),
            Err(_) => bail!("timed out verifying downloaded basalt --version"),
        };
        if !out.status.success() {
            bail!(
                "downloaded basalt --version failed ({}): {}",
                out.status,
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }

        on_progress(0.95, "Activating Basalt runtime…");
        let managed_root_for_swap = managed_root.clone();
        let tag_for_swap = latest.tag.clone();
        let verify_dir_for_swap = verify_dir.clone();
        let final_bin = tokio::task::spawn_blocking(move || -> anyhow::Result<Option<PathBuf>> {
            let _act_guard = basalt_activation_lock()
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if BASALT_REMOVE_GEN.load(Ordering::Acquire) != start_remove_gen {
                tracing::info!(
                    "skipping Basalt {} activation because runtime was removed during download",
                    tag_for_swap
                );
                return Ok(None);
            }
            std::fs::create_dir_all(&managed_root_for_swap)?;
            let staging_dir = managed_root_for_swap.join(format!(".staging-{nonce_hex}"));
            let mut staging_guard = StagingDirGuard(Some(staging_dir.clone()));
            copy_dir_recursive(&verify_dir_for_swap, &staging_dir)?;

            let dest_dir = crate::updates::swap_versioned_dir_and_activate(
                &managed_root_for_swap,
                &staging_dir,
                &tag_for_swap,
                &nonce_hex,
                "activating Basalt release",
            )?;
            staging_guard.0 = None;
            prune_old_basalt_versions(&managed_root_for_swap, &tag_for_swap);
            Ok(Some(dest_dir.join("bin").join(binary_filename())))
        })
        .await
        .context("activating Basalt task panicked")??;

        let Some(final_bin) = final_bin else {
            return Ok(None);
        };
        tracing::info!("activated Basalt {}", latest.tag);
        Ok(Some(BasaltRuntimeInfo {
            path: final_bin,
            version: Some(latest.tag.clone()),
            source: "managed".into(),
        }))
    }
    .await;

    let _ = std::fs::remove_dir_all(&tmp_root);
    install_result
}

/// Ensures Basalt is installed on demand (downloading from GitHub Releases + running `uv sync`).
pub async fn install_managed_runtime_with_progress(
    paths: &Paths,
    on_progress: impl FnMut(f32, &str),
) -> anyhow::Result<BasaltRuntimeInfo> {
    if let Some(existing) = resolve_basalt(Some(paths)) {
        return Ok(existing);
    }
    let _guard = install_lock().lock().await;
    if let Some(existing) = resolve_basalt(Some(paths)) {
        return Ok(existing);
    }
    download_and_activate_basalt(paths, false, on_progress)
        .await?
        .context("Basalt installation returned no runtime")
}

/// Updates the app-managed Basalt build when a newer release exists on GitHub.
/// Never downloads Basalt if the user has not already installed the managed Basalt runtime
/// or if `SUPERVISER_BASALT_SERVER` overrides it.
pub async fn update_basalt_if_installed(paths: &Paths) -> anyhow::Result<Option<String>> {
    if std::env::var_os(BINARY_ENV).is_some_and(|v| !v.is_empty()) {
        return Ok(None);
    }
    if !is_supported_platform() || managed_basalt(paths).is_none() {
        return Ok(None);
    }
    let _guard = install_lock().lock().await;
    if managed_basalt(paths).is_none() {
        return Ok(None);
    }
    Ok(download_and_activate_basalt(paths, true, |_, _| {})
        .await?
        .and_then(|info| info.version))
}

// ---------------------------------------------------------------------------
// Supervised `basalt serve` server lifecycle
// ---------------------------------------------------------------------------

/// Maps Agent Superviser's `(arch, KvType)` to Basalt's model-specific `kv` config value.
///
/// Basalt models validate their accepted KV types strictly (e.g. Qwen models accept `int8` / `k8v4`
/// / `fp16`, while Gemma 4, DeepSeek, Mistral 5 Nano, Inkling 2 Mini, Hy4-flash, and ERNIE-5.5
/// use `fp8` for 8-bit KV storage).
pub fn kv_flag_for_arch(arch: &str, kv: KvType) -> &'static str {
    let lower = arch.to_ascii_lowercase();
    let prefers_fp8 = lower.contains("gemma")
        || lower.contains("deepseek")
        || lower.contains("nemochonk")
        || lower.contains("mistral")
        || lower.contains("inkling")
        || lower.contains("hy4")
        || lower.contains("ernie");
    let is_muse_glimmer = lower.contains("muse-glimmer")
        || lower.contains("muse_glimmer")
        || lower.contains("museglimmer");
    match kv {
        KvType::F16 => "fp16",
        KvType::Q8 => {
            if prefers_fp8 {
                "fp8"
            } else {
                "int8"
            }
        }
        KvType::Q8K4V => {
            if lower.contains("qwen4") || lower.contains("qwen3") {
                "k8v4"
            } else if prefers_fp8 {
                "fp8"
            } else {
                "int8"
            }
        }
        KvType::Q4 => {
            if is_muse_glimmer {
                "nvfp4"
            } else if lower.contains("qwen4") || lower.contains("qwen3") {
                "k8v4"
            } else if prefers_fp8 {
                "fp8"
            } else {
                "int8"
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct BasaltServerConfig {
    pub binary: PathBuf,
    /// Path to the `.basalt` Part 1 model file.
    pub model_path: PathBuf,
    /// Model architecture from `meta.gguf_kv` (used to pick `int8` vs `fp8` KV storage).
    pub arch: String,
    /// Served model alias announced by `/v1/models` and matched by the guard.
    pub alias: String,
    /// Maximum context length (`max-context`).
    pub context: u64,
    pub port: u16,
    /// Ephemeral per-launch API key file passed via `--api-key-file` (never on argv).
    pub api_key_file: PathBuf,
    pub log_file: PathBuf,
    /// Directory where the temporary v2 `basalt_config.json` is written (mode 0600).
    pub run_dir: PathBuf,
    /// Optional disk conversation cache folder (`conversation-cache-dir`). When `None`, disables
    /// disk caching (`conversation-cache-disk-mib: 0`).
    pub cache_dir: Option<PathBuf>,
    pub sampling: Option<Sampling>,
    pub reasoning_budget: Option<u32>,
    pub kv: KvType,
    /// Enable Basalt's dynamic vision sidecar (`vision: "dynamic"`) when the pack includes vision.
    pub has_vision: bool,
}

/// Builds Basalt's v2 JSON config object (`basalt_config.json`) conforming strictly to
/// `docs/configuration/basalt_config.schema.json`.
pub fn build_config_json(config: &BasaltServerConfig) -> Value {
    let mut server = Map::new();
    server.insert("host".into(), Value::from("127.0.0.1"));
    server.insert("port".into(), Value::from(config.port));
    server.insert("health-loading".into(), Value::from(503));
    server.insert("max-loaded-models".into(), Value::from(1));

    let mut engine = Map::new();
    engine.insert(
        "vram-reserve-mib".into(),
        Value::from(DEFAULT_VRAM_RESERVE_MIB),
    );
    if let Some(cache_dir) = &config.cache_dir {
        engine.insert(
            "conversation-cache-disk-mib".into(),
            Value::from(DEFAULT_CONVERSATION_CACHE_DISK_MIB),
        );
        engine.insert(
            "conversation-cache-dir".into(),
            Value::from(cache_dir.display().to_string()),
        );
    } else {
        engine.insert("conversation-cache-disk-mib".into(), Value::from(0));
    }

    let mut model = Map::new();
    model.insert(
        "model".into(),
        Value::from(config.model_path.display().to_string()),
    );
    model.insert("alias".into(), Value::from(config.alias.clone()));
    model.insert("max-context".into(), Value::from(config.context));
    model.insert(
        "kv".into(),
        Value::from(kv_flag_for_arch(&config.arch, config.kv)),
    );
    if config.has_vision {
        model.insert("vision".into(), Value::from("dynamic"));
    }
    if let Some(budget) = config.reasoning_budget {
        model.insert("reasoning-budget-tokens".into(), Value::from(budget));
    }
    if let Some(s) = config.sampling {
        model.insert("temperature".into(), Value::from(f64::from(s.temperature)));
        model.insert("top-p".into(), Value::from(f64::from(s.top_p)));
        if s.top_k > 0 {
            model.insert("top-k".into(), Value::from(s.top_k));
        }
        if s.min_p > 0.0 {
            model.insert("min-p".into(), Value::from(f64::from(s.min_p)));
        }
        if s.presence_penalty != 0.0 {
            model.insert(
                "presence-penalty".into(),
                Value::from(f64::from(s.presence_penalty)),
            );
        }
        if (s.repeat_penalty - 1.0).abs() > f32::EPSILON {
            model.insert(
                "repetition-penalty".into(),
                Value::from(f64::from(s.repeat_penalty)),
            );
        }
    }

    let mut root = Map::new();
    root.insert("version".into(), Value::from(2));
    root.insert("server".into(), Value::Object(server));
    root.insert("engine".into(), Value::Object(engine));
    root.insert("models".into(), Value::Array(vec![Value::Object(model)]));
    Value::Object(root)
}

/// Builds the command-line arguments passed to `basalt serve`.
/// The upstream API key is passed exclusively via `--api-key-file` so it never appears on `argv`.
pub fn args(config_path: &Path, api_key_file: &Path) -> Vec<String> {
    vec![
        "serve".into(),
        "--config".into(),
        config_path.display().to_string(),
        "--api-key-file".into(),
        api_key_file.display().to_string(),
    ]
}

/// Parses Basalt's `/health` JSON response while loading (`--health-loading 503` returns
/// `{ "progress": 0.42, "load": { "percent": 42, "gib": 14.5 }, "message": "..." }`).
pub fn parse_health_progress(body: &str) -> Option<LoadProgress> {
    let val: Value = serde_json::from_str(body).ok()?;
    let pct = val
        .get("progress")
        .and_then(Value::as_f64)
        .map(|p| p as f32)
        .or_else(|| {
            val.pointer("/load/percent")
                .and_then(Value::as_f64)
                .map(|p| (p / 100.0) as f32)
        })?;
    let gib = val.pointer("/load/gib").and_then(Value::as_f64);
    let msg = val
        .get("message")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let stage = match (msg, gib) {
        (Some(m), _) => m.to_string(),
        (None, Some(g)) if g > 0.0 => {
            format!("Loading weights into Blackwell GPU ({g:.1} GiB)…")
        }
        _ => "Loading Basalt model…".to_string(),
    };
    Some(LoadProgress {
        fraction: pct.clamp(0.05, 0.99),
        stage,
    })
}

/// Fallback progress estimate from Basalt's server log before `/health` begins answering.
pub fn parse_load_progress(log: &str) -> LoadProgress {
    let mut fraction: f32 = 0.05;
    let mut stage = "Starting Basalt…".to_string();
    let lower = log.to_ascii_lowercase();
    if lower.contains("doctor") || lower.contains("cublas") || lower.contains("probe") {
        fraction = fraction.max(0.12);
        stage = "Checking Blackwell GPU & CUDA…".into();
    }
    if lower.contains("loading") || lower.contains("experts") || lower.contains("vram") {
        fraction = fraction.max(0.35);
        stage = "Loading weights into VRAM & RAM…".into();
    }
    if lower.contains("kv pool") || lower.contains("cuda graph") || lower.contains("capture") {
        fraction = fraction.max(0.75);
        stage = "Allocating KV pool & CUDA graphs…".into();
    }
    if lower.contains("ready") || lower.contains("listening") {
        fraction = fraction.max(0.95);
        stage = "Finishing startup…".into();
    }
    LoadProgress {
        fraction: fraction.clamp(0.0, 0.99),
        stage,
    }
}

struct EphemeralConfigFile(PathBuf);
impl Drop for EphemeralConfigFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

pub struct BasaltServer {
    child: tokio::process::Child,
    pgid: Option<u32>,
    stopped: bool,
    pub port: u16,
    pub alias: String,
    pub context: u64,
    api_key: Option<String>,
    _ephemeral_key_file: Option<crate::secrets::EphemeralKeyFile>,
    _ephemeral_config: EphemeralConfigFile,
    client: reqwest::Client,
    log_file: PathBuf,
}

impl Drop for BasaltServer {
    fn drop(&mut self) {
        if !self.stopped && self.child.id().is_some() {
            kill_process_group_sync(self.pgid);
        }
    }
}

impl BasaltServer {
    pub async fn start(config: BasaltServerConfig) -> anyhow::Result<Self> {
        if let Some(parent) = config.log_file.parent() {
            crate::paths::private_dir(parent)?;
        }
        crate::paths::private_dir(&config.run_dir)?;
        if let Some(cache_dir) = &config.cache_dir {
            crate::paths::private_dir(cache_dir)?;
        }

        let api_key = std::fs::read_to_string(&config.api_key_file)
            .with_context(|| {
                format!(
                    "reading Basalt upstream API key file {}",
                    config.api_key_file.display()
                )
            })?
            .trim()
            .to_string();
        anyhow::ensure!(
            !api_key.is_empty(),
            "Basalt upstream API key file {} is empty; refusing to start unauthenticated",
            config.api_key_file.display()
        );

        let mut nonce = [0u8; 6];
        let _ = getrandom::fill(&mut nonce);
        let cfg_path = config
            .run_dir
            .join(format!("basalt-{}-{}.json", config.port, hex::encode(nonce)));
        let cfg_bytes = serde_json::to_vec_pretty(&build_config_json(&config))?;
        crate::paths::write_private(&cfg_path, &cfg_bytes)
            .with_context(|| format!("writing Basalt config {}", cfg_path.display()))?;
        let ephemeral_config = EphemeralConfigFile(cfg_path.clone());

        let log = {
            let mut opts = std::fs::OpenOptions::new();
            opts.create(true).write(true).truncate(true);
            #[cfg(unix)]
            std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
            opts.open(&config.log_file)?
        };

        // Resolve relative binary paths containing a directory (e.g. `bin/basalt`) before
        // changing `current_dir` so exec does not look for `bin/bin/basalt`.
        let binary = if config.binary.is_absolute()
            || config
                .binary
                .parent()
                .is_none_or(|p| p.as_os_str().is_empty())
        {
            config.binary.clone()
        } else {
            std::env::current_dir()
                .map(|cwd| cwd.join(&config.binary))
                .unwrap_or_else(|_| config.binary.clone())
        };

        let mut cmd = tokio::process::Command::new(&binary);
        cmd.args(args(&cfg_path, &config.api_key_file))
            .env("HF_HUB_OFFLINE", "1")
            .env("PYTHONDONTWRITEBYTECODE", "1")
            .stdin(Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log)
            .kill_on_drop(true);
        // Set working directory to the Basalt installation root (`<root>/bin/basalt` → `<root>`)
        // so Basalt locates its sibling `.venv` automatically. Ignore empty parent paths when
        // `SUPERVISER_BASALT_SERVER` is a bare binary name resolved via `PATH`.
        if let Some(bin_dir) = binary
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
        {
            let root = if bin_dir
                .file_name()
                .is_some_and(|n| n.eq_ignore_ascii_case("bin"))
            {
                bin_dir
                    .parent()
                    .filter(|p| !p.as_os_str().is_empty())
                    .unwrap_or(bin_dir)
            } else {
                bin_dir
            };
            cmd.current_dir(root);
        }
        #[cfg(unix)]
        cmd.process_group(0);

        let child = cmd
            .spawn()
            .with_context(|| format!("starting {}", config.binary.display()))?;
        let pgid = child.id();

        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .context("building loopback HTTP client for Basalt")?;

        Ok(Self {
            child,
            pgid,
            stopped: false,
            port: config.port,
            alias: config.alias,
            context: config.context,
            api_key: Some(api_key),
            _ephemeral_key_file: None,
            _ephemeral_config: ephemeral_config,
            client,
            log_file: config.log_file,
        })
    }

    pub fn with_ephemeral_key_file(mut self, key_file: crate::secrets::EphemeralKeyFile) -> Self {
        self.api_key = Some(key_file.key().to_string());
        self._ephemeral_key_file = Some(key_file);
        self
    }

    pub fn api_key(&self) -> Option<&str> {
        self.api_key.as_deref()
    }

    pub fn base_url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    pub fn pid(&self) -> Option<u32> {
        self.child.id()
    }

    pub fn is_running(&mut self) -> bool {
        match self.child.try_wait() {
            Ok(None) => true,
            Ok(Some(_)) => {
                kill_process_group_sync(self.pgid);
                self.pgid = None;
                self.stopped = true;
                false
            }
            Err(_) => false,
        }
    }

    pub async fn stop(&mut self) {
        stop_child_group(&mut self.child, self.pgid).await;
        self.stopped = true;
        self.pgid = None;
    }

    /// Waits until Basalt reports ready (`GET /health` returns 200) or exits.
    /// While loading (`--health-loading 503`), reads live `load.percent` / `load.gib` progress
    /// from `/health` JSON and falls back to server log parsing before HTTP binds.
    pub async fn wait_ready_with_progress(
        &mut self,
        timeout: Duration,
        mut on_progress: impl FnMut(LoadProgress),
    ) -> anyhow::Result<()> {
        let health_url = format!("{}/health", self.base_url());
        let start = Instant::now();
        let mut last_frac: f32 = -1.0;
        let mut last_stage = String::new();
        loop {
            if let Some(status) = self.child.try_wait()? {
                kill_process_group_sync(self.pgid);
                self.pgid = None;
                self.stopped = true;
                if let Some(snippet) = crate::runtime::format_log_tail_snippet(&self.log_file) {
                    bail!("Basalt exited while loading ({status}):\n{snippet}");
                }
                bail!("Basalt exited while loading ({status})");
            }
            let mut got_http_progress = false;
            if port_owned_by_child(self.port, self.child.id(), self.pgid).await {
                let mut req = self.client.get(&health_url).timeout(Duration::from_secs(2));
                if let Some(key) = self.api_key.as_deref() {
                    req = req.bearer_auth(key);
                }
                if let Ok(resp) = req.send().await {
                    let is_ok = resp.status().is_success();
                    let body = resp.text().await.unwrap_or_default();
                    let still_loading = serde_json::from_str::<Value>(&body)
                        .ok()
                        .and_then(|v| v.get("loaded").and_then(Value::as_bool))
                        == Some(false);
                    if is_ok && !still_loading {
                        return Ok(());
                    }
                    if let Some(mut progress) = parse_health_progress(&body) {
                        got_http_progress = true;
                        if progress.fraction < last_frac {
                            progress.fraction = last_frac;
                        }
                        if (progress.fraction - last_frac) >= 0.01 || progress.stage != last_stage {
                            last_frac = progress.fraction;
                            last_stage = progress.stage.clone();
                            on_progress(progress);
                        }
                    }
                }
            }
            if !got_http_progress && let Ok(log) = read_log_tail(&self.log_file, 128 * 1024) {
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
                if let Some(snippet) = crate::runtime::format_log_tail_snippet(&self.log_file) {
                    bail!(
                        "Basalt did not finish loading within {}s:\n{snippet}",
                        timeout.as_secs()
                    );
                }
                bail!(
                    "Basalt did not finish loading within {}s",
                    timeout.as_secs()
                );
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_fake_basalt_header(
        version: u32,
        part: u8,
        extra_parts: u8,
        file_bytes: u64,
        sections: &[(&str, u8, u64, u64)],
        extra_part_sizes: &[u64],
    ) -> Vec<u8> {
        let mut buf = vec![0u8; BASALT_HEADER_BYTES];
        buf[0..8].copy_from_slice(BASALT_MAGIC);
        buf[8..12].copy_from_slice(&version.to_le_bytes());
        buf[12..16].copy_from_slice(&(sections.len() as u32).to_le_bytes());
        buf[16..24].copy_from_slice(&file_bytes.to_le_bytes());
        buf[24] = part;
        buf[25] = extra_parts;
        for (i, &(name, sec_part, offset, bytes)) in sections.iter().enumerate() {
            let base = FILE_HEADER_LEN + i * SECTION_ENTRY_LEN;
            let nb = name.as_bytes();
            buf[base..base + nb.len()].copy_from_slice(nb);
            buf[base + 64..base + 72].copy_from_slice(&offset.to_le_bytes());
            buf[base + 72..base + 80].copy_from_slice(&bytes.to_le_bytes());
            buf[base + 112] = sec_part;
        }
        let parts_base = FILE_HEADER_LEN + sections.len() * SECTION_ENTRY_LEN;
        for (i, &sz) in extra_part_sizes.iter().enumerate() {
            let base = parts_base + i * PART_ENTRY_LEN;
            buf[base..base + 8].copy_from_slice(&sz.to_le_bytes());
        }
        buf
    }

    #[test]
    fn parses_v2_and_v3_basalt_headers_and_meta() {
        let hdr_bytes = build_fake_basalt_header(
            2,
            0,
            0,
            34_000_000_000,
            &[
                ("dense", 0, 2 << 20, 1_500_000_000),
                ("experts", 0, 16 << 20, 18_000_000_000),
                ("gguf", 0, 18 << 30, 12_000_000_000),
                ("vision/mmproj", 0, 30 << 30, 900_000_000),
                ("dflash2", 0, 31 << 30, 500_000_000),
                ("meta", 0, 32 << 30, 1024),
            ],
            &[],
        );
        let hdr = BasaltHeader::parse(&hdr_bytes).unwrap();
        assert_eq!(hdr.version, 2);
        assert_eq!(hdr.experts_bytes(), 18_000_000_000);
        assert_eq!(hdr.vision_bytes(), 900_000_000);
        assert!(hdr.has_vision());
        assert!(hdr.has_drafter());

        let meta = serde_json::json!({
            "format": "basalt",
            "version": 2,
            "name": "Qwen4-35B-A3B",
            "gguf_kv": {
                "general.architecture": "qwen4exp",
                "general.sampling.temp": 1.0,
                "general.sampling.top_p": 0.95,
                "general.sampling.top_k": 20,
                "qwen4exp.block_count": 40,
                "qwen4exp.context_length": 1048576,
                "qwen4exp.embedding_length": 2048,
                "qwen4exp.attention.head_count": 16,
                "qwen4exp.attention.head_count_kv": 2,
                "qwen4exp.attention.key_length": 256,
                "qwen4exp.attention.value_length": 256,
                "qwen4exp.full_attention_interval": 4
            },
            "tensors": {
                "per_layer_token_embd.weight": { "size": 11_500_000_000u64 }
            }
        });
        let info = parse_file_info(hdr, &serde_json::to_vec(&meta).unwrap()).unwrap();
        assert_eq!(info.arch, "qwen4exp");
        assert_eq!(info.context_length, Some(1_048_576));
        assert_eq!(info.lazy_bytes, 11_500_000_000);
        assert_eq!(info.experts_bytes, 18_000_000_000);
        // dense (1.5G) + non-PLE gguf (0.5G) + dflash2 (0.5G) = 2.5G
        assert_eq!(info.vram_core_bytes, 2_500_000_000);
        assert_eq!(info.kv.unwrap().per_token, 10 * 2 * 512 * 2);
        assert_eq!(info.sampling.unwrap().top_k, 20);

        // Multi-part v3 header sums extra parts; part 2 is rejected as entry file.
        let v3_part1 = build_fake_basalt_header(
            3,
            0,
            1,
            400_000_000_000,
            &[("experts", 0, 2 << 20, 350_000_000_000)],
            &[120_000_000_000],
        );
        let h3 = BasaltHeader::parse(&v3_part1).unwrap();
        assert_eq!(h3.total_pack_bytes, 520_000_000_000);

        let v3_part2 = build_fake_basalt_header(3, 1, 0, 120_000_000_000, &[], &[]);
        assert!(BasaltHeader::parse(&v3_part2).is_err());

        // Integrated vision tower (`*.vision.block_count`) and top-level `drafter` in `meta`
        // (as in Muse Glimmer 1.5 packs without a separate `vision/*` section) are detected.
        let integrated_hdr = BasaltHeader::parse(&build_fake_basalt_header(
            2,
            0,
            0,
            19_300_000_000,
            &[("gguf", 0, 16 << 20, 19_275_000_000), ("meta", 0, 19_295_000_000, 1024)],
            &[],
        ))
        .unwrap();
        let integrated_meta = serde_json::json!({
            "format": "basalt",
            "version": 2,
            "name": "Muse Glimmer 1.5 30B NVFP4",
            "drafter": { "dir": "assistant" },
            "gguf_kv": {
                "general.architecture": "museglimmer",
                "museglimmer.block_count": 52,
                "museglimmer.context_length": 1048576,
                "museglimmer.embedding_length": 6656,
                "museglimmer.attention.head_count": 32,
                "museglimmer.attention.head_count_kv": 2,
                "museglimmer.attention.key_length": 128,
                "museglimmer.attention.value_length": 128,
                "museglimmer.vision.block_count": 27
            }
        });
        let integrated = parse_file_info(
            integrated_hdr,
            &serde_json::to_vec(&integrated_meta).unwrap(),
        )
        .unwrap();
        assert!(integrated.has_vision);
        assert!(integrated.has_drafter);
    }

    #[test]
    fn pack_naming_and_quant_policy() {
        assert!(is_basalt_entry_file("Qwen4-35B-A3B-NVFP4.basalt"));
        assert!(is_basalt_entry_file("DeepSeek-MXFP4-01.basalt"));
        assert!(!is_basalt_entry_file("DeepSeek-MXFP4-02.basalt"));
        assert_eq!(
            basalt_pack_stem("DeepSeek-MXFP4-02.basalt").as_deref(),
            Some("DeepSeek-MXFP4")
        );
        assert_eq!(basalt_quant_label("Qwen4-35B-A3B-NVFP4.basalt"), "NVFP4");
        assert_eq!(
            basalt_quant_label("Gemma-4-26B-A4B-it-NVFP4-F8.basalt"),
            "NVFP4-F8"
        );
        assert_eq!(
            basalt_quant_label("Inkling-2-Mini-NVFP4-MX8.basalt"),
            "NVFP4-MX8"
        );
        assert!(is_basalt_quant_allowed("Qwen4-35B-A3B-NVFP4.basalt"));
        assert!(!is_basalt_quant_allowed("DeepSeek-STQ-Trellis-2.5bpw.basalt"));
        assert!(!is_basalt_quant_allowed("Model-IQ1_M.basalt"));
    }

    #[test]
    fn builds_v2_config_and_selects_kv_flag_per_arch() {
        assert_eq!(kv_flag_for_arch("qwen4exp", KvType::Q8), "int8");
        assert_eq!(kv_flag_for_arch("qwen4exp", KvType::Q8K4V), "k8v4");
        assert_eq!(kv_flag_for_arch("museglimmer", KvType::Q8), "int8");
        assert_eq!(kv_flag_for_arch("museglimmer", KvType::Q4), "nvfp4");
        assert_eq!(kv_flag_for_arch("muse-glimmer", KvType::Q4), "nvfp4");
        assert_eq!(kv_flag_for_arch("gemma4", KvType::Q8), "fp8");
        assert_eq!(kv_flag_for_arch("nemochonk", KvType::Q8), "fp8");
        assert_eq!(kv_flag_for_arch("inkling2_loop", KvType::Q8), "fp8");
        assert_eq!(kv_flag_for_arch("qwen4exp", KvType::F16), "fp16");

        let cfg = BasaltServerConfig {
            binary: "/opt/basalt/bin/basalt".into(),
            model_path: "/models/Qwen4-35B-A3B-NVFP4.basalt".into(),
            arch: "qwen4exp".into(),
            alias: "qwen4-35b-a3b-basalt".into(),
            context: 131_072,
            port: 18442,
            api_key_file: "/run/key".into(),
            log_file: "/logs/basalt.log".into(),
            run_dir: "/run".into(),
            cache_dir: Some("/cache/basalt".into()),
            sampling: Some(Sampling {
                temperature: 1.0,
                top_p: 0.95,
                top_k: 20,
                min_p: 0.0,
                presence_penalty: 0.0,
                repeat_penalty: 1.0,
            }),
            reasoning_budget: Some(16384),
            kv: KvType::Q8,
            has_vision: true,
        };
        let json = build_config_json(&cfg);
        assert_eq!(json["version"], 2);
        assert_eq!(json["server"]["host"], "127.0.0.1");
        assert_eq!(json["server"]["port"], 18442);
        assert_eq!(json["server"]["health-loading"], 503);
        assert_eq!(json["models"][0]["alias"], "qwen4-35b-a3b-basalt");
        assert_eq!(json["models"][0]["kv"], "int8");
        assert_eq!(json["models"][0]["vision"], "dynamic");
        assert_eq!(json["models"][0]["reasoning-budget-tokens"], 16384);

        let cli = args(Path::new("/run/cfg.json"), Path::new("/run/key"));
        assert!(cli.windows(2).any(|w| w == ["--api-key-file", "/run/key"]));
        assert!(!cli.iter().any(|a| a == "--api-key"));
    }

    #[test]
    fn selects_latest_verified_release_and_parses_health_progress() {
        let releases = vec![
            GitHubRelease {
                tag_name: "v0.8.2".into(),
                draft: false,
                prerelease: false,
                assets: vec![GitHubAsset {
                    name: "basalt-v0.8.2-linux-x64.tar.gz".into(),
                    browser_download_url:
                        "https://github.com/jesdga95/basalt/releases/download/v0.8.2/basalt-v0.8.2-linux-x64.tar.gz"
                            .into(),
                    digest: Some(format!("sha256:{}", "a".repeat(64))),
                }],
            },
            GitHubRelease {
                tag_name: "v0.9.0".into(),
                draft: false,
                prerelease: false,
                assets: vec![GitHubAsset {
                    name: "basalt-v0.9.0-linux-x64.tar.gz".into(),
                    browser_download_url:
                        "https://github.com/jesdga95/basalt/releases/download/v0.9.0/basalt-v0.9.0-linux-x64.tar.gz"
                            .into(),
                    digest: Some(format!("sha256:{}", "b".repeat(64))),
                }],
            },
        ];
        let picked = select_latest_basalt_release(&releases, "-linux-x64.tar.gz").unwrap();
        assert_eq!(picked.tag, "v0.9.0");

        let p = parse_health_progress(
            r#"{"loaded":false,"progress":0.42,"load":{"percent":42,"gib":14.5}}"#,
        )
        .unwrap();
        assert!((p.fraction - 0.42).abs() < 0.01);
        assert!(p.stage.contains("14.5 GiB"));
    }

    #[test]
    fn basalt_path_quant_tag_and_prune_edge_cases() {
        // Windows path separators, mixed-case `.Basalt` suffix, and non-ASCII filenames must not panic.
        assert!(is_basalt_file(r"C:\models\Model-NVFP4-01.Basalt"));
        assert!(!is_basalt_file(r"C:\models\.hidden.basalt"));
        assert!(!is_basalt_file("éééé.txt"));
        assert!(is_basalt_file("modèle-NVFP4.basalt"));
        assert_eq!(
            basalt_part_number(r"C:\models\Model-NVFP4-01.Basalt"),
            Some(("Model-NVFP4", 1))
        );
        assert_eq!(
            basalt_pack_stem(r"C:\models\Model-NVFP4-02.Basalt").as_deref(),
            Some("Model-NVFP4")
        );

        // 4.2bpw / 4.3bpw and parent directory names must NOT trigger sub-4-bit rejection.
        assert!(is_basalt_quant_allowed("Model-4.2bpw.basalt"));
        assert!(is_basalt_quant_allowed("Model-4.3bpw.basalt"));
        assert!(is_basalt_quant_allowed("/fastquant/2026_q2_models/Model-NVFP4.basalt"));
        assert!(!is_basalt_quant_allowed("Model-STQ-2.5bpw.basalt"));
        assert!(!is_basalt_quant_allowed("Model-IQ3_XXS.basalt"));
        assert!(!is_basalt_quant_allowed("Model-2bpw.basalt"));

        // Safe tag validation rejects malformed tags like `.1.0` or `vvv1.0.0`.
        assert!(is_safe_basalt_tag("v0.9.0"));
        assert!(is_safe_basalt_tag("1.2.3"));
        assert!(!is_safe_basalt_tag(".1.0"));
        assert!(!is_safe_basalt_tag("1.0."));
        assert!(!is_safe_basalt_tag("vvv1.0.0"));

        // Pruning retains active version + 1 previous version and ignores dot-prefixed dirs.
        let root = std::env::temp_dir().join(format!("superviser-basalt-prune-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for d in ["v0.7.0", "v0.8.0", "v0.9.0", ".backup-123"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        prune_old_basalt_versions(&root, "v0.9.0");
        assert!(root.join("v0.9.0").is_dir());
        assert!(root.join("v0.8.0").is_dir(), "should keep 1 previous version");
        assert!(!root.join("v0.7.0").exists(), "should prune older versions");
        assert!(root.join(".backup-123").is_dir(), "should skip dot-prefixed entries");
        let _ = std::fs::remove_dir_all(&root);
    }
}
