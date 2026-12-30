//! Runs llama.cpp's `llama-server` for one model, on a private port behind the guard.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use serde::Serialize;

use crate::basalt::BasaltServer;
use crate::catalog::{KvType, Sampling};
use crate::gguf::{self, DraftKind};
use crate::mlx::MlxServer;
use crate::moeshift::MoeshiftServer;
use crate::quant;
use crate::splash::SplashServer;

/// Overrides where llama-server is found.
pub const BINARY_ENV: &str = "SUPERVISER_LLAMA_SERVER";

/// Unsloth's recommended draft depth (`--spec-draft-n-max`) for MTP and DSpark on local GPUs
/// and Apple Silicon: keeps draft latency low while still delivering 1.4x–2.2x decode speedups.
pub const DEFAULT_SPEC_DRAFT_N_MAX: u32 = 2;

/// Upper bound on auto-scaled concurrent `llama-server --parallel` slots (paired with
/// `--kv-unified` so single-thread requests still get the full context window).
pub const MAX_PARALLEL_SLOTS: u32 = 4;

/// Chooses `(parallel_slots, extra_slot_reserve_bytes)` for a GGUF `llama-server` instance
/// given remaining GPU/unified memory headroom (`spare_budget`), capped at `max_slots`
/// (which itself is clamped to `1..=MAX_PARALLEL_SLOTS`).
///
/// With `--kv-unified`, full-attention KV cells are shared dynamically across slots up to
/// `--ctx-size`, while sliding-window caches (`kv_fixed_bytes`), linear-attention recurrent
/// states, and batched scratch scale per slot. Leaves at least 512 MiB of headroom untouched so
/// tight models stay at 1 slot instead of risking OOM.
pub fn recommended_parallel_slots_capped(
    model: &crate::catalog::CatalogModel,
    fit: &crate::catalog::Fit,
    spare_budget: u64,
    max_slots: u32,
) -> (u32, u64) {
    let cap = max_slots.clamp(1, MAX_PARALLEL_SLOTS);
    if cap <= 1
        || !model.format.is_gguf()
        || fit.ram_offload_bytes > 0
        || model.arch.eq_ignore_ascii_case("dory2")
    {
        return (1, 0);
    }
    const HEADROOM_FLOOR: u64 = 512 << 20;
    let usable = spare_budget.saturating_sub(HEADROOM_FLOOR);
    if usable == 0 {
        return (1, 0);
    }
    let fixed_per_slot = fit.kv.bytes(model.kv_fixed_bytes);
    let per_extra_slot = fixed_per_slot.max(256 << 20).saturating_add(128 << 20);
    let extra = (usable / per_extra_slot).min(u64::from(cap - 1)) as u32;
    (1 + extra, u64::from(extra).saturating_mul(per_extra_slot))
}

/// Chooses `(parallel_slots, extra_slot_reserve_bytes)` for a GGUF `llama-server` instance
/// given remaining GPU/unified memory headroom (`spare_budget`).
pub fn recommended_parallel_slots(
    model: &crate::catalog::CatalogModel,
    fit: &crate::catalog::Fit,
    spare_budget: u64,
) -> (u32, u64) {
    recommended_parallel_slots_capped(model, fit, spare_budget, MAX_PARALLEL_SLOTS)
}

/// Extra headroom reserved beyond a companion draft file's weights for its KV cache and buffers.
const DRAFT_OVERHEAD_BYTES: u64 = 256 << 20;

/// Placement of split per-layer n-gram embedding (`per_layer_token_embd`) shards in `llama.cpp`
/// (e.g. Qwen4-35B-A3B's ~11.5 GB Engram shard).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LazyEngram {
    /// Model does not have a split Engram/PLE shard (or defer to `llama-server` defaults).
    #[default]
    None,
    /// Stream the Engram shard lazily from SSD via mmap and keep it off GPU memory
    /// (`--load-mode mmap --lazy-mode on -ot per_layer_token_embd=CPU`).
    StreamFromDisk,
    /// Keep the Engram shard resident in RAM for lower lookup latency (`--lazy-mode off`)
    /// when the machine has ample spare memory.
    KeepInRam,
}

impl LazyEngram {
    /// Steps down to a safer placement if `llama-server` rejects the current flags on load:
    /// `KeepInRam` → `StreamFromDisk` → `None`.
    pub fn downgrade(self) -> Option<Self> {
        match self {
            Self::KeepInRam => Some(Self::StreamFromDisk),
            Self::StreamFromDisk => Some(Self::None),
            Self::None => None,
        }
    }

    pub fn label(self) -> Option<&'static str> {
        match self {
            Self::None => None,
            Self::StreamFromDisk => Some("lazy engram"),
            Self::KeepInRam => Some("RAM engram"),
        }
    }
}

/// Speculative decoding strategy passed to `llama-server`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum Speculative {
    #[default]
    None,
    /// Draft from n-grams already in the conversation (`--spec-type ngram-mod`). Zero extra
    /// memory; speeds up code edits that re-emit existing text ~6–7x with identical output.
    Ngram,
    /// Neural drafter (embedded MTP head or companion MTP / DSpark / DFlash / Eagle-3 file),
    /// optionally stacked with `ngram-mod` so both new-code generation and code edits accelerate.
    Draft {
        kind: DraftKind,
        model_path: Option<PathBuf>,
        n_max: u32,
        with_ngram: bool,
    },
}

impl Speculative {
    /// Steps down to the next safer strategy if `llama-server` rejects the current one on load:
    /// `Draft + ngram-mod` → `Draft` → `ngram-mod` → `None`.
    pub fn downgrade(&self) -> Option<Self> {
        match self {
            Self::Draft { kind, model_path, n_max, with_ngram: true } => Some(Self::Draft {
                kind: *kind,
                model_path: model_path.clone(),
                n_max: *n_max,
                with_ngram: false,
            }),
            Self::Draft { with_ngram: false, .. } => Some(Self::Ngram),
            Self::Ngram => Some(Self::None),
            Self::None => None,
        }
    }

    /// Short human-readable label for logs and UI indicators (e.g. `"MTP + n-gram"`, `"n-gram"`).
    pub fn label(&self) -> Option<String> {
        match self {
            Self::None => None,
            Self::Ngram => Some("n-gram".into()),
            Self::Draft { kind, with_ngram, .. } => Some(if *with_ngram {
                format!("{} + n-gram", kind.label())
            } else {
                kind.label().into()
            }),
        }
    }

    /// Extra disk/weight bytes occupied by an external companion draft file, if any.
    pub fn draft_bytes(&self) -> u64 {
        match self {
            Self::Draft { model_path: Some(path), .. } => {
                std::fs::metadata(path).map_or(0, |m| m.len())
            }
            _ => 0,
        }
    }
}

/// A companion speculative-decoding draft GGUF discovered next to a main model on disk
/// (for example Unsloth's `mtp-Qwen3.8-27B.gguf` or a DSpark drafter).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompanionDraft {
    pub kind: DraftKind,
    pub path: PathBuf,
    pub size: u64,
}

/// Which sibling files in a model's directory may be attached to it as companions.
enum CompanionScope {
    /// Dedicated per-model directory (e.g. app-managed `models/<repo>/`, HF snapshot, LM Studio repo).
    DedicatedDir,
    /// Shared flat directory (e.g. `llama.cpp/` cache) where `llama-server -hf` prefixes every file
    /// from the same repo with `OWNER_REPO_`.
    SharedFlatWithPrefix(String),
    /// Shared flat directory where `entry_path` has no recognizable `OWNER_REPO_` prefix; never
    /// attach arbitrary sibling files from unrelated models.
    SharedFlatUnscoped,
}

fn companion_scope(dir: &Path, entry_path: &Path) -> CompanionScope {
    let dir_name = dir
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if dir_name != "llama.cpp" {
        return CompanionScope::DedicatedDir;
    }
    let entry_name = entry_path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let mut parts = entry_name.splitn(3, '_');
    if let (Some(owner), Some(repo), Some(rest)) = (parts.next(), parts.next(), parts.next())
        && !owner.is_empty()
        && !repo.is_empty()
        && !rest.is_empty()
    {
        return CompanionScope::SharedFlatWithPrefix(format!(
            "{}_{}_",
            owner.to_ascii_lowercase(),
            repo.to_ascii_lowercase()
        ));
    }
    CompanionScope::SharedFlatUnscoped
}

fn strip_companion_scope<'a>(scope: &CompanionScope, filename: &'a str) -> Option<&'a str> {
    match scope {
        CompanionScope::DedicatedDir => Some(filename),
        CompanionScope::SharedFlatWithPrefix(prefix) => {
            let lower = filename.to_ascii_lowercase();
            if lower.starts_with(prefix) {
                Some(&filename[prefix.len()..])
            } else {
                None
            }
        }
        CompanionScope::SharedFlatUnscoped => None,
    }
}

/// Searches the main model's directory (and its immediate parent if the model lives in a
/// subfolder like `Q4_K_M/` or `Mainline_Support/`) for a companion DSpark, MTP, DFlash, or
/// Eagle-3 draft GGUF.
pub fn find_companion_draft(entry_path: &Path) -> Option<CompanionDraft> {
    let entry_canon = std::fs::canonicalize(entry_path).unwrap_or_else(|_| entry_path.to_path_buf());
    let main_arch = gguf::read_file(entry_path)
        .ok()
        .map(|info| info.arch.to_ascii_lowercase());
    let mut dirs: Vec<PathBuf> = Vec::new();
    if let Some(dir) = entry_path.parent() {
        dirs.push(dir.to_path_buf());
        if let Some(parent) = dir.parent() {
            let folder_name = dir
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            // Only climb out of quant/layout subdirs, never out of a shared flat directory like `llama.cpp/`.
            let is_model_subdir = folder_name == "mainline_support"
                || quant::allowed(&folder_name)
                || folder_name.starts_with("ud-");
            if is_model_subdir {
                dirs.push(parent.to_path_buf());
            }
        }
    }

    let mut found: Vec<CompanionDraft> = Vec::new();
    for dir in dirs {
        let scope = companion_scope(&dir, entry_path);
        if matches!(scope, CompanionScope::SharedFlatUnscoped) {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            if !path.extension().is_some_and(|e| e.eq_ignore_ascii_case("gguf")) {
                continue;
            }
            let canon = std::fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
            if canon == entry_canon {
                continue;
            }
            let filename = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            let Some(scoped_name) = strip_companion_scope(&scope, filename) else {
                continue;
            };
            if quant::is_auxiliary(scoped_name) || !quant::is_entry_file(scoped_name) {
                continue;
            }
            let Ok(info) = gguf::read_file(&path) else { continue };
            let Some(kind) = info.draft_kind(scoped_name) else { continue };
            if kind == DraftKind::Mtp
                && let Some(ref main_arch) = main_arch
            {
                let draft_arch = info.arch.to_ascii_lowercase();
                let compatible = draft_arch == *main_arch
                    || draft_arch == format!("{main_arch}-assistant");
                if !compatible {
                    continue;
                }
            }
            let size = std::fs::metadata(&path).map_or(0, |m| m.len());
            found.push(CompanionDraft { kind, path, size });
        }
    }
    // Prefer DSpark > MTP > DFlash2 > DFlash > Eagle3, then smaller draft file for lowest latency.
    found.sort_by_key(|d| {
        let rank = match d.kind {
            DraftKind::Dspark => 0u8,
            DraftKind::Mtp => 1,
            DraftKind::Dflash2 => 2,
            DraftKind::Dflash => 3,
            DraftKind::Eagle3 => 4,
        };
        (rank, d.size)
    });
    found.into_iter().next()
}

/// Chooses the best speculative-decoding configuration for `entry_path` given `spare_memory`
/// (unused bytes of `model_budget`). Returns the strategy and any extra memory it reserves.
pub fn detect_speculative(entry_path: &Path, spare_memory: u64, n_max: u32) -> (Speculative, u64) {
    if let Some(draft) = find_companion_draft(entry_path) {
        let reserve = draft.size.saturating_add(DRAFT_OVERHEAD_BYTES);
        if reserve <= spare_memory {
            return (
                Speculative::Draft {
                    kind: draft.kind,
                    model_path: Some(draft.path),
                    n_max,
                    with_ngram: true,
                },
                reserve,
            );
        }
        tracing::info!(
            "skipping companion {} draft ({:.1} GB): only {:.1} GB spare memory",
            draft.kind.label(),
            reserve as f64 / 1e9,
            spare_memory as f64 / 1e9
        );
    }
    if gguf::read_file(entry_path).is_ok_and(|info| info.has_embedded_mtp()) {
        return (
            Speculative::Draft {
                kind: DraftKind::Mtp,
                model_path: None,
                n_max,
                with_ngram: true,
            },
            0,
        );
    }
    (Speculative::Ngram, 0)
}

/// Searches the main model's directory (and its immediate parent if the model lives in a
/// subfolder like `Q4_K_M/` or `Mainline_Support/`) for a companion multimodal vision projector
/// GGUF (`mmproj*.gguf`) so `llama-server` can read pasted/dropped images.
pub fn find_companion_mmproj(entry_path: &Path) -> Option<PathBuf> {
    let entry_canon = std::fs::canonicalize(entry_path).unwrap_or_else(|_| entry_path.to_path_buf());
    let mut dirs: Vec<PathBuf> = Vec::new();
    if let Some(dir) = entry_path.parent() {
        dirs.push(dir.to_path_buf());
        if let Some(parent) = dir.parent() {
            let folder_name = dir
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            let is_model_subdir = folder_name == "mainline_support"
                || quant::allowed(&folder_name)
                || folder_name.starts_with("ud-");
            if is_model_subdir {
                dirs.push(parent.to_path_buf());
            }
        }
    }

    let mut found: Vec<(u8, u64, PathBuf)> = Vec::new();
    for dir in dirs {
        let scope = companion_scope(&dir, entry_path);
        if matches!(scope, CompanionScope::SharedFlatUnscoped) {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            if !path.extension().is_some_and(|e| e.eq_ignore_ascii_case("gguf")) {
                continue;
            }
            let canon = std::fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
            if canon == entry_canon {
                continue;
            }
            let raw_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            let Some(scoped_name) = strip_companion_scope(&scope, raw_name) else {
                continue;
            };
            let filename = scoped_name.to_ascii_lowercase();
            if !filename.starts_with("mmproj") {
                continue;
            }
            let rank = if filename.contains("bf16") {
                0
            } else if filename.contains("f16") {
                1
            } else if filename.contains("q8") {
                2
            } else {
                3
            };
            let size = std::fs::metadata(&path).map_or(0, |m| m.len());
            found.push((rank, size, path));
        }
    }
    found.sort_by_key(|(rank, size, _)| (*rank, *size));
    found.into_iter().next().map(|(_, _, path)| path)
}

/// A standalone companion Engram / per-layer n-gram embedding table discovered alongside a model
/// (e.g. `engram/Qwen4-35B-A3B-engram-Q8_0.gguf_file`) that can override the model's built-in
/// Engram shard via `llama-server --ple`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompanionEngram {
    pub path: PathBuf,
    pub size: u64,
    pub label: Option<String>,
}

/// Searches the main model's directory, its `engram/` subfolder, and its immediate parent (plus
/// parent's `engram/` subfolder when the model lives in a quant directory such as `UD-Q4_K_M/`)
/// for a standalone PLE-only Engram lookup table (`per_layer_token_embd.weight`), preferring
/// higher precision (`BF16` > `F16` > `Q8_0` > `Q6_K` > `Q5_K` > `Q4`).
pub fn find_companion_engram(entry_path: &Path) -> Option<CompanionEngram> {
    let entry_canon = std::fs::canonicalize(entry_path).unwrap_or_else(|_| entry_path.to_path_buf());
    let mut dirs: Vec<(PathBuf, bool)> = Vec::new();
    if let Some(dir) = entry_path.parent() {
        dirs.push((dir.to_path_buf(), false));
        dirs.push((dir.join("engram"), true));
        if let Some(parent) = dir.parent() {
            let folder_name = dir
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            let is_model_subdir = folder_name == "mainline_support"
                || quant::allowed(&folder_name)
                || folder_name.starts_with("ud-");
            if is_model_subdir {
                dirs.push((parent.to_path_buf(), false));
                dirs.push((parent.join("engram"), true));
            }
        }
    }

    let mut found: Vec<(u8, u64, CompanionEngram)> = Vec::new();
    for (dir, in_engram_dir) in dirs {
        let scope = if in_engram_dir {
            match dir.parent().map(|p| companion_scope(p, entry_path)) {
                Some(CompanionScope::DedicatedDir) | None => CompanionScope::DedicatedDir,
                Some(other) => other,
            }
        } else {
            companion_scope(&dir, entry_path)
        };
        if matches!(scope, CompanionScope::SharedFlatUnscoped) {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let ext_ok = path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("gguf") || e.eq_ignore_ascii_case("gguf_file"));
            if !ext_ok {
                continue;
            }
            let canon = std::fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
            if canon == entry_canon {
                continue;
            }
            let raw_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            let Some(filename) = strip_companion_scope(&scope, raw_name) else {
                continue;
            };
            let lower = filename.to_ascii_lowercase();
            // Never pick up the model's own numbered shard (`-00002-of-00002.gguf`) as an override.
            if quant::shard(filename).is_some() {
                continue;
            }
            if !in_engram_dir && !lower.contains("engram") && !lower.contains("-ple-") && !lower.contains("_ple_") {
                continue;
            }
            if !gguf::read_ple_only_shard(&path) {
                continue;
            }
            let rank = if lower.contains("bf16") {
                0u8
            } else if lower.contains("f16") {
                1
            } else if lower.contains("q8") {
                2
            } else if lower.contains("q6") {
                3
            } else if lower.contains("q5") {
                4
            } else if lower.contains("q4") || lower.contains("iq4") {
                5
            } else {
                6
            };
            let size = std::fs::metadata(&path).map_or(0, |m| m.len());
            let label = quant::label(filename);
            found.push((rank, size, CompanionEngram { path, size, label }));
        }
    }
    found.sort_by_key(|(rank, size, _)| (*rank, std::cmp::Reverse(*size)));
    found.into_iter().next().map(|(_, _, engram)| engram)
}

/// Placement of Mixture-of-Experts weights on discrete-GPU machines when the full model
/// exceeds VRAM (`llama.cpp` hybrid VRAM + host RAM offloading).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum MoeOffload {
    /// Keep all model weights in GPU memory (default).
    #[default]
    None,
    /// Let `llama-server --fit on --fit-ctx <ctx>` pack as many MoE expert layers as fit
    /// into VRAM and spill only overflow experts to host RAM.
    AutoFit,
    /// Fallback for older `llama-server` builds without `--fit`: keep all routed MoE
    /// expert tensors in host RAM (`--cpu-moe`) while keeping attention and KV on GPU.
    AllExpertsInRam,
}

#[derive(Debug, Clone)]
pub struct ServerConfig {
    pub binary: PathBuf,
    pub model_path: PathBuf,
    /// Optional multimodal projector GGUF (`--mmproj`) for vision-capable models.
    pub mmproj_path: Option<PathBuf>,
    /// Optional standalone Engram / PLE lookup table (`--ple`) overriding the built-in table.
    pub ple_path: Option<PathBuf>,
    /// The model name the API answers to.
    pub alias: String,
    pub context: u64,
    pub port: u16,
    pub api_key_file: PathBuf,
    pub log_file: PathBuf,
    /// Bytes of RAM for saved conversations; llama-server's own default is 8 GiB.
    pub prompt_cache: u64,
    /// A decision model reads its whole input in one batch: `context` tokens.
    pub decision: bool,
    /// The server's defaults; requests can still set their own.
    pub sampling: Option<Sampling>,
    /// Speculative decoding strategy (MTP / DSpark / n-gram).
    pub speculative: Speculative,
    /// Placement of split Engram / PLE shards (`per_layer_token_embd.weight`) for Qwen4-class models.
    pub lazy_engram: LazyEngram,
    /// Thinking tokens before the model is told to answer; `None` is unlimited.
    pub reasoning_budget: Option<u32>,
    pub kv: KvType,
    /// When true, keep the KV cache in host system RAM (`--no-kv-offload`) rather than GPU VRAM.
    pub kv_in_ram: bool,
    /// Hybrid VRAM + host RAM MoE expert offloading mode for oversized MoE models on discrete GPUs.
    pub moe_offload: MoeOffload,
    /// Thermal / speed-limit mode applied to `llama-server` flags (`--poll`, `--prio`, prefill
    /// batch & CPU thread caps in Quiet / Cool modes).
    pub thermal_mode: crate::hardware::ThermalMode,
    /// Optional micro-batch size (`--ubatch-size`) to keep prefill scratch memory lean when GPU headroom is tight.
    pub ubatch_size: Option<u32>,
    /// Disable automatic context shifting (`--no-context-shift`), required by hybrid looped
    /// recurrent models such as Dory 2.0 (`dory2`).
    pub no_context_shift: bool,
    /// Optional GGUF metadata overrides passed via `--override-kv k1=t1:v1,k2=t2:v2`
    /// (e.g. `dory2.num_loops=int:4`, `dory2.recurrent_kv_cache_mode=str:last_loop`).
    pub override_kv: Vec<String>,
    /// Number of concurrent inference slots (`--parallel N`, clamped to `>= 1`).
    pub parallel: u32,
    /// Pass `--kv-unified` when `parallel > 1` so all slots dynamically share the full `--ctx-size`
    /// KV pool instead of statically splitting context per slot.
    pub kv_unified: bool,
    /// Where it may save its conversation and load it back ([`LlamaServer::save_slot`]).
    pub slot_dir: Option<PathBuf>,
}

pub struct LlamaServer {
    child: tokio::process::Child,
    pgid: Option<u32>,
    stopped: bool,
    pub port: u16,
    pub alias: String,
    pub context: u64,
    pub parallel: u32,
    api_key: Option<String>,
    _ephemeral_key_file: Option<crate::secrets::EphemeralKeyFile>,
    client: reqwest::Client,
    log_file: PathBuf,
}

impl Drop for LlamaServer {
    fn drop(&mut self) {
        if !self.stopped && self.child.id().is_some() {
            kill_process_group_sync(self.pgid);
        }
    }
}

/// Progress reported while `llama-server` loads a model into memory.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct LoadProgress {
    /// Progress fraction in `0.0..=1.0`.
    pub fraction: f32,
    /// Human-readable loading stage.
    pub stage: String,
}

/// Estimates `llama-server` loading progress from its log output.
pub fn parse_load_progress(log: &str) -> LoadProgress {
    let mut fraction: f32 = 0.04;
    let mut stage = "Starting llama-server…".to_string();

    if log.contains("llama_model_loader:") || log.contains("print_info:") {
        fraction = fraction.max(0.08);
        stage = "Reading model metadata…".into();
    }

    if let Some(idx) = log.find("load_tensors:") {
        let after = &log[idx..];
        // llama.cpp prints one `.` per 1% in its default progress callback on lines after
        // `load_tensors: loading model tensors, this can take a while...`.
        let mut dots: usize = 0;
        let mut saw_header = false;
        for line in after.lines() {
            let trimmed = line.trim();
            if !saw_header {
                if trimmed.contains("loading model tensors") {
                    saw_header = true;
                }
                continue;
            }
            if trimmed.is_empty() {
                continue;
            }
            if trimmed.bytes().all(|b| b == b'.') {
                dots += trimmed.len();
            } else if trimmed.starts_with('.') {
                let run = trimmed.bytes().take_while(|&b| b == b'.').count();
                dots += run;
                break;
            } else {
                break;
            }
        }
        let clamped_dots = dots.min(100);
        let weight_frac = 0.12 + (clamped_dots as f32 / 100.0) * 0.66;
        if weight_frac > fraction {
            fraction = weight_frac;
        }
        stage = if clamped_dots > 0 && clamped_dots < 100 {
            format!("Loading weights ({clamped_dots}%)…")
        } else {
            "Loading weights…".into()
        };

        if after.contains("offloaded ") || after.contains("model buffer size") {
            fraction = fraction.max(0.78);
            stage = "Loading weights…".into();
        }
    }

    if log.contains("llama_context:") || log.contains("llama_kv_cache") || log.contains("sched_reserve:") || log.contains("graph_reserve:") {
        fraction = fraction.max(0.86);
        stage = "Allocating context & KV cache…".into();
    }

    if log.contains("warmup:") {
        fraction = fraction.max(0.92);
        stage = "Warming up…".into();
    }

    if log.contains("server is listening") || log.contains("starting the main loop") {
        fraction = fraction.max(0.95);
        stage = "Finishing startup…".into();
    }

    LoadProgress {
        fraction: fraction.clamp(0.0, 0.99),
        stage,
    }
}

/// Its conversation as `/slots` describes it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Slot {
    pub id: usize,
    pub tokens: u64,
    pub busy: bool,
}

/// A conversation written to the slot folder.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Saved {
    pub tokens: u64,
    pub bytes: u64,
}

/// Saving waits for a reply in progress; restoring reads a few GB at most.
const SLOT_TIMEOUT: Duration = Duration::from_secs(60);

/// The folder the app bundles llama.cpp's build in, with its libraries.
const BUNDLED_FOLDER: &str = "llama.cpp";

/// Resolved `llama-server` executable along with its detected build tag and source.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LlamaRuntimeInfo {
    pub path: PathBuf,
    pub version: Option<String>,
    pub source: String,
}

/// Extracts a numeric `llama.cpp` build number from a tag (`"b12870"`) or `--version` output
/// (`"version: 12870 (abcdef)"`, `"build 12870"`).
pub fn parse_llama_build(text: &str) -> Option<u64> {
    let trimmed = text.trim();
    if let Some(rest) = trimmed.strip_prefix('b').or_else(|| trimmed.strip_prefix('B')) {
        let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
        if !digits.is_empty()
            && let Ok(n) = digits.parse::<u64>()
        {
            return Some(n);
        }
    }
    for line in trimmed.lines() {
        let lower = line.to_ascii_lowercase();
        for prefix in ["(build ", "(b", "build ", "build:", "version:"] {
            if let Some(idx) = lower.find(prefix) {
                let after = lower[idx + prefix.len()..].trim_start();
                let after = after.strip_prefix('b').unwrap_or(after);
                let digits: String = after.chars().take_while(|c| c.is_ascii_digit()).collect();
                // Skip semantic version prefixes like `version: 1.1.0-dev` so `(build 12870)` matches instead.
                if prefix == "version:" && after[digits.len()..].starts_with('.') {
                    continue;
                }
                if !digits.is_empty()
                    && let Ok(n) = digits.parse::<u64>()
                {
                    return Some(n);
                }
            }
        }
    }
    None
}

fn llama_binary_name() -> &'static str {
    if cfg!(windows) { "llama-server.exe" } else { "llama-server" }
}

use crate::managed::read_version_file;

/// Locates the bundled `llama-server` inside the `.app` bundle (or beside the executable in dev),
/// along with its `VERSION` tag when present.
pub fn bundled_llama_server() -> Option<(PathBuf, Option<String>)> {
    let name = llama_binary_name();
    let path = crate::paths::bundled_in(BUNDLED_FOLDER, name)
        .or_else(|| crate::paths::bundled(name))?;
    let version = path.parent().and_then(read_version_file);
    Some((path, version))
}

/// Locates the app-managed auto-updated `llama-server` in `<data>/llama.cpp/<tag>/llama-server`
/// pointed to by `<data>/llama.cpp/current`.
pub fn managed_llama_server(paths: &crate::paths::Paths) -> Option<(PathBuf, String)> {
    let root = paths.managed_llama_dir();
    let tag = std::fs::read_to_string(root.join("current"))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| {
            !s.is_empty()
                && !s.contains('/')
                && !s.contains('\\')
                && !s.contains("..")
        })?;
    let dir = root.join(&tag);
    let bin = dir.join(llama_binary_name());
    if !bin.is_file() {
        return None;
    }
    let version = read_version_file(&dir).unwrap_or(tag);
    Some((bin, version))
}

fn pick_newer_llama(
    managed: Option<(PathBuf, String)>,
    bundled: Option<(PathBuf, Option<String>)>,
) -> Option<LlamaRuntimeInfo> {
    match (managed, bundled) {
        (Some((m_path, m_ver)), Some((b_path, b_ver))) => {
            let m_num = parse_llama_build(&m_ver);
            let b_num = b_ver.as_deref().and_then(parse_llama_build);
            let prefer_managed = match (m_num, b_num) {
                (Some(m), Some(b)) => m > b,
                (Some(_), None) => true,
                _ => false,
            };
            if prefer_managed {
                Some(LlamaRuntimeInfo {
                    path: m_path,
                    version: Some(m_ver),
                    source: "auto-updated".into(),
                })
            } else {
                Some(LlamaRuntimeInfo {
                    path: b_path,
                    version: b_ver,
                    source: "bundled".into(),
                })
            }
        }
        (Some((m_path, m_ver)), None) => Some(LlamaRuntimeInfo {
            path: m_path,
            version: Some(m_ver),
            source: "auto-updated".into(),
        }),
        (None, Some((b_path, b_ver))) => Some(LlamaRuntimeInfo {
            path: b_path,
            version: b_ver,
            source: "bundled".into(),
        }),
        (None, None) => None,
    }
}

/// Resolves the active `llama-server` executable, preferring:
/// 1. [`BINARY_ENV`] (`SUPERVISER_LLAMA_SERVER`)
/// 2. The newer of the app-managed auto-updated build (`<data>/llama.cpp`) and the bundled build
/// 3. `PATH` (including login shell `PATH`)
pub fn resolve_llama_server(paths: Option<&crate::paths::Paths>) -> Option<LlamaRuntimeInfo> {
    if let Some(path) = std::env::var_os(BINARY_ENV).filter(|v| !v.is_empty()) {
        return Some(LlamaRuntimeInfo {
            path: PathBuf::from(path),
            version: None,
            source: BINARY_ENV.into(),
        });
    }
    let managed = paths.and_then(managed_llama_server);
    let bundled = bundled_llama_server();
    if let Some(info) = pick_newer_llama(managed, bundled) {
        return Some(info);
    }
    crate::paths::find_program("llama-server").map(|path| LlamaRuntimeInfo {
        path,
        version: None,
        source: "system PATH".into(),
    })
}

/// Like [`find_llama_server`], also considering auto-updated builds stored under `paths`.
pub fn find_llama_server_in(paths: &crate::paths::Paths) -> Option<PathBuf> {
    resolve_llama_server(Some(paths)).map(|r| r.path)
}

/// [`BINARY_ENV`], then the build bundled with the app, then `PATH` (including login shell `PATH`).
pub fn find_llama_server() -> Option<PathBuf> {
    resolve_llama_server(None).map(|r| r.path)
}

/// Reads at most the last `max_bytes` of a log file so startup progress polling stays O(1)
/// even on large logs.
pub(crate) fn read_log_tail(path: &Path, max_bytes: u64) -> std::io::Result<String> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::File::open(path)?;
    let len = file.metadata()?.len();
    let start = len.saturating_sub(max_bytes);
    if start > 0 {
        file.seek(SeekFrom::Start(start))?;
    }
    let mut buf = Vec::with_capacity((len - start) as usize);
    file.read_to_end(&mut buf)?;
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

/// Formats the last few non-empty lines of a runtime log file for inclusion in startup errors.
pub(crate) fn format_log_tail_snippet(log_file: &Path) -> Option<String> {
    let tail = read_log_tail(log_file, 16 * 1024).ok()?;
    let lines: Vec<&str> = tail
        .lines()
        .map(str::trim_end)
        .filter(|l| !l.trim().is_empty())
        .collect();
    if lines.is_empty() {
        return None;
    }
    let start = lines.len().saturating_sub(12);
    Some(lines[start..].join("\n"))
}

/// `SIGTERM` / `SIGKILL` (the same numbers on macOS and Linux).
pub const SIGTERM: i32 = 15;
pub const SIGKILL: i32 = 9;

/// Sends `sig` to process group `pgid` with `kill(2)` directly — no `/bin/kill` subprocess, so it
/// never blocks an async worker on fork/exec. `sig` 0 probes whether any member is alive.
/// Returns `true` if the signal was delivered.
#[cfg(unix)]
pub fn signal_group(pgid: u32, sig: i32) -> bool {
    unix_kill_pgid(pgid, sig) == 0
}

/// Sends `sig` to the single process `pid` with `kill(2)`. Returns `true` if delivered.
#[cfg(unix)]
pub fn signal_pid(pid: u32, sig: i32) -> bool {
    unsafe extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }
    match i32::try_from(pid) {
        Ok(p) if p > 0 => unsafe { kill(p, sig) == 0 },
        _ => false,
    }
}

/// No POSIX signals off Unix: nothing is sent (callers have their own Windows paths).
#[cfg(not(unix))]
pub fn signal_group(_pgid: u32, _sig: i32) -> bool {
    false
}

/// No POSIX signals off Unix: nothing is sent (callers have their own Windows paths).
#[cfg(not(unix))]
pub fn signal_pid(_pid: u32, _sig: i32) -> bool {
    false
}

#[cfg(unix)]
fn unix_kill_pgid(pgid: u32, sig: i32) -> i32 {
    unsafe extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }
    let Ok(pgid_i32) = i32::try_from(pgid) else {
        return -1;
    };
    if pgid_i32 <= 0 {
        return -1;
    }
    unsafe { kill(-pgid_i32, sig) }
}

/// Synchronously sends `SIGKILL` to a child's Unix process group from a `Drop` impl so
/// descendant workers never outlive a dropped server handle, without spawning a subprocess.
pub(crate) fn kill_process_group_sync(pgid: Option<u32>) {
    #[cfg(unix)]
    if let Some(pid) = pgid {
        const SIGKILL: i32 = 9;
        let _ = unix_kill_pgid(pid, SIGKILL);
    }
    #[cfg(not(unix))]
    let _ = pgid;
}

/// Gracefully terminates a child's entire Unix process group (SIGTERM → brief wait → SIGKILL)
/// so helper/worker descendants (such as Python MLX multiprocessing workers) never outlive it.
pub(crate) async fn stop_child_group(child: &mut tokio::process::Child, pgid: Option<u32>) {
    // Only signal the process group while `child` has not yet been reaped (`child.id().is_some()`),
    // preventing a PID-reuse kill race against an unrelated process.
    #[cfg(unix)]
    if let Some(pid) = child.id() {
        const SIGTERM: i32 = 15;
        const SIGKILL: i32 = 9;
        let target_pgid = pgid.unwrap_or(pid);
        let _ = unix_kill_pgid(target_pgid, SIGTERM);
        if tokio::time::timeout(Duration::from_secs(2), child.wait()).await.is_ok() {
            // Leader exited; verify whether any descendant in the process group is still alive
            // (`kill(-pgid, 0) == 0`) and escalate to SIGKILL after a short grace period.
            if unix_kill_pgid(target_pgid, 0) == 0 {
                tokio::time::sleep(Duration::from_millis(250)).await;
                if unix_kill_pgid(target_pgid, 0) == 0 {
                    let _ = unix_kill_pgid(target_pgid, SIGKILL);
                }
            }
            return;
        }
        let _ = unix_kill_pgid(target_pgid, SIGKILL);
    }
    #[cfg(not(unix))]
    let _ = pgid;
    let _ = child.kill().await;
}

/// Verifies that `port` is bound in LISTEN state by `expected_pid` (or a member of `expected_pgid`)
/// before sending an authenticated readiness probe. Prevents a sandboxed local process from
/// hijacking the port during model loading to capture the upstream bearer key or impersonate
/// the model server.
pub(crate) async fn port_owned_by_child(port: u16, expected_pid: Option<u32>, expected_pgid: Option<u32>) -> bool {
    let Some(pid) = expected_pid else {
        return false;
    };
    // Cheap TCP probe first: avoid forking `/usr/sbin/lsof` on every readiness tick while the
    // server is still loading weights and has not opened its listening socket yet.
    if tokio::time::timeout(
        Duration::from_millis(100),
        tokio::net::TcpStream::connect(("127.0.0.1", port)),
    )
    .await
    .map_or(true, |r| r.is_err())
    {
        return false;
    }
    #[cfg(target_os = "macos")]
    {
        let lsof = Path::new("/usr/sbin/lsof");
        if !lsof.is_file() {
            return true;
        }
        let Ok(out) = tokio::process::Command::new(lsof)
            .args(["-nP", &format!("-iTCP:{port}"), "-sTCP:LISTEN", "-F", "p"])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .await
        else {
            return false;
        };
        let stdout = String::from_utf8_lossy(&out.stdout);
        let mut saw_owned = false;
        for line in stdout.lines() {
            if let Some(rest) = line.strip_prefix('p')
                && let Ok(owner_pid) = rest.trim().parse::<u32>()
            {
                let owned = if owner_pid == pid {
                    true
                } else if let Some(pgid) = expected_pgid {
                    tokio::process::Command::new("/bin/ps")
                        .args(["-o", "pgid=", "-p", &owner_pid.to_string()])
                        .stdin(Stdio::null())
                        .stderr(Stdio::null())
                        .output()
                        .await
                        .ok()
                        .and_then(|ps_out| String::from_utf8_lossy(&ps_out.stdout).trim().parse::<u32>().ok())
                        == Some(pgid)
                } else {
                    false
                };
                if !owned {
                    return false;
                }
                saw_owned = true;
            }
        }
        saw_owned
    }
    #[cfg(target_os = "linux")]
    {
        linux_port_owned_by_child(port, pid, expected_pgid)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = (port, pid, expected_pgid);
        true
    }
}

#[cfg(target_os = "linux")]
fn linux_port_owned_by_child(port: u16, expected_pid: u32, expected_pgid: Option<u32>) -> bool {
    let Ok(table) = std::fs::read_to_string("/proc/net/tcp") else {
        return false;
    };
    let mut inodes: Vec<String> = Vec::new();
    for line in table.lines().skip(1) {
        let mut cols = line.split_whitespace();
        let _slot = cols.next();
        let Some(local_addr) = cols.next() else { continue };
        let _rem_addr = cols.next();
        let Some(state) = cols.next() else { continue };
        if state != "0A" {
            // 0A = TCP_LISTEN
            continue;
        }
        let Some((ip_hex, port_hex)) = local_addr.split_once(':') else { continue };
        let Ok(listen_port) = u16::from_str_radix(port_hex, 16) else { continue };
        // Match 127.0.0.1 (0100007F on little-endian, 7F000001 on big-endian) or 0.0.0.0.
        if listen_port != port
            || !matches!(ip_hex, "0100007F" | "7F000001" | "00000000")
        {
            continue;
        }
        // Columns after state (idx 3): tx_queue:rx_queue(4), tr:tm(5), retrnsmt(6), uid(7), timeout(8), inode(9)
        if let Some(inode) = cols.nth(5)
            && inode != "0"
        {
            inodes.push(format!("socket:[{inode}]"));
        }
    }
    if inodes.is_empty() {
        return false;
    }

    let mut candidate_pids = vec![expected_pid];
    if let Some(pgid) = expected_pgid
        && let Ok(entries) = std::fs::read_dir("/proc")
    {
        for entry in entries.flatten() {
            let Ok(other_pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
                continue;
            };
            if other_pid == expected_pid {
                continue;
            }
            if linux_pid_pgid(other_pid) == Some(pgid) {
                candidate_pids.push(other_pid);
            }
        }
    }

    let mut matched = 0usize;
    for target in &inodes {
        let owned = candidate_pids.iter().any(|cand| {
            let Ok(fds) = std::fs::read_dir(format!("/proc/{cand}/fd")) else {
                return false;
            };
            fds.flatten().any(|fd| {
                std::fs::read_link(fd.path())
                    .ok()
                    .and_then(|p| p.to_str().map(str::to_string))
                    .is_some_and(|link| link == *target)
            })
        });
        if !owned {
            return false;
        }
        matched += 1;
    }
    matched > 0
}

#[cfg(target_os = "linux")]
fn linux_pid_pgid(pid: u32) -> Option<u32> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let after_comm = stat.rsplit_once(')')?.1;
    // After `)`, fields are: state(0), ppid(1), pgrp(2)
    after_comm.split_whitespace().nth(2)?.parse::<u32>().ok()
}

/// What a model reads when its reasoning budget runs out, before thinking ends: a nudge to act
/// rather than an abrupt cut mid-sentence.
const BUDGET_MESSAGE: &str = "\n\nI've thought about this long enough, so I'll act on what I have now.\n";

/// A port nothing listens on right now.
pub fn free_port() -> std::io::Result<u16> {
    Ok(std::net::TcpListener::bind("127.0.0.1:0")?.local_addr()?.port())
}

pub fn args(config: &ServerConfig) -> Vec<String> {
    let mut args = vec![
        "--model".into(),
        config.model_path.display().to_string(),
        "--alias".into(),
        config.alias.clone(),
        "--host".into(),
        "127.0.0.1".into(),
        "--port".into(),
        config.port.to_string(),
        "--ctx-size".into(),
        config.context.to_string(),
        "--parallel".into(),
        config.parallel.max(1).to_string(),
        "--cache-ram".into(),
        (config.prompt_cache >> 20).to_string(),
        "--jinja".into(),
        "--no-webui".into(),
        "--api-key-file".into(),
        config.api_key_file.display().to_string(),
    ];
    if config.parallel.max(1) > 1 && config.kv_unified {
        args.push("--kv-unified".into());
    }
    if config.kv != KvType::F16 {
        args.extend([
            "--flash-attn".into(),
            "on".into(),
            "--cache-type-k".into(),
            config.kv.llama_k_name().to_string(),
            "--cache-type-v".into(),
            config.kv.llama_v_name().to_string(),
        ]);
    }
    if config.kv_in_ram {
        args.push("--no-kv-offload".into());
    }
    if config.no_context_shift {
        args.push("--no-context-shift".into());
    }
    if !config.override_kv.is_empty() {
        args.extend(["--override-kv".into(), config.override_kv.join(",")]);
    }
    match config.moe_offload {
        MoeOffload::None => {}
        MoeOffload::AutoFit => {
            args.extend([
                "--fit".into(),
                "on".into(),
                "--fit-ctx".into(),
                config.context.to_string(),
            ]);
        }
        MoeOffload::AllExpertsInRam => {
            args.push("--cpu-moe".into());
        }
    }
    if let Some(dir) = &config.slot_dir {
        args.extend(["--slot-save-path".into(), dir.display().to_string()]);
    }
    if let Some(mmproj) = &config.mmproj_path {
        args.extend(["--mmproj".into(), mmproj.display().to_string()]);
    }
    if let Some(ple) = &config.ple_path {
        args.extend(["--ple".into(), ple.display().to_string()]);
    }
    if config.decision {
        for flag in ["--batch-size", "--ubatch-size"] {
            args.extend([flag.to_string(), config.context.to_string()]);
        }
    } else if let Some((cool_batch, cool_ubatch)) = config.thermal_mode.cool_batch_sizes() {
        let effective_ubatch = config.ubatch_size.map_or(cool_ubatch, |u| u.min(cool_ubatch));
        args.extend([
            "--batch-size".into(),
            cool_batch.to_string(),
            "--ubatch-size".into(),
            effective_ubatch.to_string(),
        ]);
    } else if let Some(ub) = config.ubatch_size {
        args.extend(["--ubatch-size".into(), ub.to_string()]);
    }
    if config.thermal_mode.uses_cool_runtime_flags() {
        args.extend(["--poll".into(), "0".into(), "--prio".into(), "-1".into()]);
        if !config.decision {
            let cpus = std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(8);
            if let Some(threads) = config.thermal_mode.cool_threads(cpus) {
                args.extend([
                    "--threads".into(),
                    threads.to_string(),
                    "--threads-batch".into(),
                    threads.to_string(),
                ]);
            }
        }
    }
    match config.lazy_engram {
        LazyEngram::None => {}
        LazyEngram::StreamFromDisk => {
            args.extend([
                "--load-mode".into(),
                "mmap".into(),
                "--lazy-mode".into(),
                "on".into(),
                "-ot".into(),
                "per_layer_token_embd=CPU".into(),
            ]);
        }
        LazyEngram::KeepInRam => {
            // Pin the Engram lookup table in host RAM (not GPU VRAM) so it never OOMs discrete
            // GPUs or eats into Metal's wired memory cap while avoiding lazy SSD page faults.
            args.extend([
                "--lazy-mode".into(),
                "off".into(),
                "-ot".into(),
                "per_layer_token_embd=CPU".into(),
            ]);
        }
    }
    match &config.speculative {
        Speculative::None => {}
        Speculative::Ngram => {
            args.extend(["--spec-type".into(), "ngram-mod".into()]);
        }
        Speculative::Draft { kind, model_path, n_max, with_ngram } => {
            let spec_type = if *with_ngram {
                format!("{},ngram-mod", kind.llama_spec_type())
            } else {
                kind.llama_spec_type().to_string()
            };
            args.extend([
                "--spec-type".into(),
                spec_type,
                "--spec-draft-n-max".into(),
                n_max.to_string(),
            ]);
            if let Some(draft_path) = model_path {
                args.extend(["--spec-draft-model".into(), draft_path.display().to_string()]);
                if config.kv != KvType::F16 {
                    args.extend([
                        "--spec-draft-type-k".into(),
                        config.kv.llama_k_name().to_string(),
                        "--spec-draft-type-v".into(),
                        config.kv.llama_v_name().to_string(),
                    ]);
                }
            }
        }
    }
    if let Some(budget) = config.reasoning_budget {
        args.extend(["--reasoning-budget".into(), budget.to_string(), "--reasoning-budget-message".into(), BUDGET_MESSAGE.into()]);
    }
    if let Some(s) = config.sampling {
        let flags = [
            ("--temp", s.temperature.to_string()),
            ("--top-p", s.top_p.to_string()),
            ("--top-k", s.top_k.to_string()),
            ("--min-p", s.min_p.to_string()),
            ("--presence-penalty", s.presence_penalty.to_string()),
            ("--repeat-penalty", s.repeat_penalty.to_string()),
        ];
        args.extend(flags.into_iter().flat_map(|(flag, value)| [flag.to_string(), value]));
    }
    args
}

impl LlamaServer {
    pub async fn start(config: ServerConfig) -> anyhow::Result<Self> {
        if let Some(parent) = config.log_file.parent() {
            crate::paths::private_dir(parent)?;
        }
        let api_key = std::fs::read_to_string(&config.api_key_file)
            .with_context(|| {
                format!(
                    "reading llama-server upstream API key file {}",
                    config.api_key_file.display()
                )
            })?
            .trim()
            .to_string();
        anyhow::ensure!(
            !api_key.is_empty(),
            "llama-server upstream API key file {} is empty; refusing to start unauthenticated",
            config.api_key_file.display()
        );
        let log = {
            let mut opts = std::fs::OpenOptions::new();
            opts.create(true).write(true).truncate(true);
            #[cfg(unix)]
            std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
            opts.open(&config.log_file)?
        };
        let mut cmd = tokio::process::Command::new(&config.binary);
        cmd.args(args(&config))
            .stdin(Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log)
            .kill_on_drop(true);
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
            .context("building loopback HTTP client for llama-server")?;
        Ok(Self {
            child,
            pgid,
            stopped: false,
            port: config.port,
            alias: config.alias,
            context: config.context,
            parallel: config.parallel.max(1),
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

    /// Selects the representative slot from `GET /slots`: if any slot is actively processing,
    /// reports busy so conversation saving waits; otherwise picks the idle slot holding the most
    /// prompt tokens.
    fn select_slot_from_json(slots: &serde_json::Value) -> Option<Slot> {
        let arr = slots.as_array()?;
        if arr.is_empty() {
            return None;
        }
        let mut best_idle: Option<Slot> = None;
        for (idx, entry) in arr.iter().enumerate() {
            let id = entry["id"].as_u64().map(|v| v as usize).unwrap_or(idx);
            let tokens = entry["n_prompt_tokens"].as_u64().unwrap_or(0);
            let busy = entry["is_processing"].as_bool().unwrap_or(false);
            if busy {
                return Some(Slot { id, tokens, busy: true });
            }
            if best_idle.is_none_or(|b| tokens > b.tokens) {
                best_idle = Some(Slot { id, tokens, busy: false });
            }
        }
        best_idle
    }

    /// The conversation in its active slot (or the most-populated idle slot when `--parallel > 1`).
    pub async fn slot(&self) -> anyhow::Result<Slot> {
        let request = self.client.get(format!("{}/slots", self.base_url())).timeout(Duration::from_secs(5));
        let slots: serde_json::Value = self.authorized(request).send().await?.error_for_status()?.json().await?;
        Self::select_slot_from_json(&slots).context("llama-server listed no slots")
    }

    async fn slot_action(&self, slot_id: usize, action: &str, filename: &str) -> anyhow::Result<serde_json::Value> {
        let url = format!("{}/slots/{slot_id}?action={action}", self.base_url());
        let request = self.client.post(url).json(&serde_json::json!({ "filename": filename })).timeout(SLOT_TIMEOUT);
        let response = self.authorized(request).send().await?;
        let status = response.status();
        let body: serde_json::Value = response.json().await.unwrap_or_default();
        if !status.is_success() {
            bail!("llama-server couldn't {action} the conversation ({status}): {}", body["error"]["message"].as_str().unwrap_or(""));
        }
        Ok(body)
    }

    /// Writes slot `slot_id`'s conversation to `filename` in the slot folder.
    pub async fn save_slot_id(&self, slot_id: usize, filename: &str) -> anyhow::Result<Saved> {
        let body = self.slot_action(slot_id, "save", filename).await?;
        Ok(Saved { tokens: body["n_saved"].as_u64().unwrap_or(0), bytes: body["n_written"].as_u64().unwrap_or(0) })
    }

    /// Writes slot 0's conversation to `filename` in the slot folder.
    pub async fn save_slot(&self, filename: &str) -> anyhow::Result<Saved> {
        self.save_slot_id(0, filename).await
    }

    /// Loads a conversation saved by [`LlamaServer::save_slot`]; returns its tokens.
    pub async fn restore_slot(&self, filename: &str) -> anyhow::Result<u64> {
        let body = self.slot_action(0, "restore", filename).await?;
        Ok(body["n_restored"].as_u64().unwrap_or(0))
    }

    pub fn base_url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    /// Waits until the model is loaded (`/health` answers 200) or the process exits.
    pub async fn wait_ready(&mut self, timeout: Duration) -> anyhow::Result<()> {
        self.wait_ready_with_progress(timeout, |_| {}).await
    }

    /// Like [`LlamaServer::wait_ready`], calling `on_progress` as loading advances.
    pub async fn wait_ready_with_progress(
        &mut self,
        timeout: Duration,
        mut on_progress: impl FnMut(LoadProgress),
    ) -> anyhow::Result<()> {
        let url = format!("{}/health", self.base_url());
        let start = Instant::now();
        let mut last_frac: f32 = -1.0;
        let mut last_stage = String::new();
        loop {
            if let Some(status) = self.child.try_wait()? {
                kill_process_group_sync(self.pgid);
                self.pgid = None;
                self.stopped = true;
                if let Some(snippet) = format_log_tail_snippet(&self.log_file) {
                    bail!("llama-server exited while loading ({status}):\n{snippet}");
                }
                bail!("llama-server exited while loading ({status})");
            }
            if port_owned_by_child(self.port, self.child.id(), self.pgid).await
                && let Ok(response) = self.authorized(self.client.get(&url).timeout(Duration::from_secs(2))).send().await
                && response.status().is_success()
                && response.json::<serde_json::Value>().await.is_ok_and(|v| v["status"] == "ok")
            {
                return Ok(());
            }
            if let Ok(log) = read_log_tail(&self.log_file, 128 * 1024) {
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
                if let Some(snippet) = format_log_tail_snippet(&self.log_file) {
                    bail!(
                        "llama-server did not load the model within {}s:\n{snippet}",
                        timeout.as_secs()
                    );
                }
                bail!("llama-server did not load the model within {}s", timeout.as_secs());
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }

    /// Its process id, while it runs.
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
}

/// A running local inference server behind the guard: `llama-server` (GGUF), an Apple Silicon
/// MLX server (`mlx_lm.server`, `vllm-mlx`, or a custom MLX sidecar), Splash (`incoai/splash`),
/// MoEShift (`davide-troiani/moeshift`), or Basalt (`jesdga95/basalt`).
pub enum ModelServer {
    Llama(LlamaServer),
    Mlx(MlxServer),
    Splash(SplashServer),
    Moeshift(MoeshiftServer),
    Basalt(BasaltServer),
}

impl ModelServer {
    pub fn base_url(&self) -> String {
        match self {
            Self::Llama(s) => s.base_url(),
            Self::Mlx(s) => s.base_url(),
            Self::Splash(s) => s.base_url(),
            Self::Moeshift(s) => s.base_url(),
            Self::Basalt(s) => s.base_url(),
        }
    }

    pub fn alias(&self) -> &str {
        match self {
            Self::Llama(s) => &s.alias,
            Self::Mlx(s) => &s.alias,
            Self::Splash(s) => &s.alias,
            Self::Moeshift(s) => &s.alias,
            Self::Basalt(s) => &s.alias,
        }
    }

    pub fn pid(&self) -> Option<u32> {
        match self {
            Self::Llama(s) => s.pid(),
            Self::Mlx(s) => s.pid(),
            Self::Splash(s) => s.pid(),
            Self::Moeshift(s) => s.pid(),
            Self::Basalt(s) => s.pid(),
        }
    }

    pub fn is_running(&mut self) -> bool {
        match self {
            Self::Llama(s) => s.is_running(),
            Self::Mlx(s) => s.is_running(),
            Self::Splash(s) => s.is_running(),
            Self::Moeshift(s) => s.is_running(),
            Self::Basalt(s) => s.is_running(),
        }
    }

    pub async fn stop(&mut self) {
        match self {
            Self::Llama(s) => s.stop().await,
            Self::Mlx(s) => s.stop().await,
            Self::Splash(s) => s.stop().await,
            Self::Moeshift(s) => s.stop().await,
            Self::Basalt(s) => s.stop().await,
        }
    }

    /// When set, the guard rewrites `body["model"]` to this identifier before forwarding upstream.
    pub fn upstream_model_override(&self) -> Option<&'static str> {
        match self {
            Self::Llama(_) => None,
            Self::Mlx(s) => s.upstream_model_override(),
            Self::Splash(_) | Self::Moeshift(_) | Self::Basalt(_) => None,
        }
    }

    /// Per-launch upstream bearer key for this model server, if any.
    pub fn api_key(&self) -> Option<&str> {
        match self {
            Self::Llama(s) => s.api_key(),
            Self::Mlx(s) => s.api_key(),
            Self::Splash(s) => s.api_key(),
            Self::Moeshift(s) => s.api_key(),
            Self::Basalt(s) => s.api_key(),
        }
    }

    pub fn as_llama(&self) -> Option<&LlamaServer> {
        match self {
            Self::Llama(s) => Some(s),
            Self::Mlx(_) | Self::Splash(_) | Self::Moeshift(_) | Self::Basalt(_) => None,
        }
    }

    /// Number of concurrent inference slots this server was launched with.
    pub fn parallel_slots(&self) -> usize {
        match self {
            Self::Llama(s) => s.parallel.max(1) as usize,
            Self::Mlx(_) | Self::Splash(_) | Self::Moeshift(_) | Self::Basalt(_) => 1,
        }
    }
}

fn has_exact_port_flag(command: &str, port: u16) -> bool {
    let port_str = port.to_string();
    let eq_flag = format!("--port={port_str}");
    let mut tokens = command.split_whitespace();
    while let Some(tok) = tokens.next() {
        if tok == eq_flag {
            return true;
        }
        if tok == "--port" && tokens.next() == Some(port_str.as_str()) {
            return true;
        }
    }
    false
}

/// Stops model servers a previous run of the app left behind (it was killed, or crashed),
/// listed as `<name>.pid` files in `dir`, and removes the files. A pid is only stopped if it
/// still runs llama-server (with `marker`, the app's key file) or a supervised MLX server, so
/// a reused pid or the user's own unrelated server is left alone.
pub fn stop_leftovers(dir: &Path, marker: &str) {
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.extension().is_none_or(|e| e != "pid") {
            continue;
        }
        let Ok(raw) = std::fs::read_to_string(&path) else {
            let _ = std::fs::remove_file(path);
            continue;
        };
        let mut lines = raw.lines().map(str::trim).filter(|l| !l.is_empty());
        let pid = lines.next().and_then(|t| t.parse::<u32>().ok());
        let expected_port = lines.next().and_then(|t| t.parse::<u16>().ok());
        let matches_server = |pid: u32| {
            std::process::Command::new("/bin/ps")
                .args(["-ww", "-o", "command=", "-p", &pid.to_string()])
                .output()
                .is_ok_and(|out| {
                    let command = String::from_utf8_lossy(&out.stdout);
                    let is_llama = command.contains("llama-server") && command.contains(marker);
                    let is_mlx_bin = command.contains("mlx_lm") || command.contains("vllm-mlx") || command.contains("mlx-server");
                    let mlx_owned = command.contains(marker)
                        || command.contains("mlx-venv")
                        || expected_port.is_some_and(|p| has_exact_port_flag(&command, p));
                    let is_mlx = is_mlx_bin && command.contains("127.0.0.1") && mlx_owned;
                    let is_kiwix = command.contains("kiwix-serve")
                        && command.contains("127.0.0.1")
                        && expected_port.is_some_and(|p| has_exact_port_flag(&command, p));
                    let is_splash = (command.contains("splash") || command.contains("launcher.py"))
                        && command.contains("127.0.0.1")
                        && expected_port.is_some_and(|p| has_exact_port_flag(&command, p));
                    let is_moeshift = command.contains("moeshift")
                        && command.contains("127.0.0.1")
                        && expected_port.is_some_and(|p| has_exact_port_flag(&command, p));
                    let is_basalt = command.contains("basalt")
                        && command.contains("serve")
                        && (command.contains(marker)
                            || expected_port.is_some_and(|p| {
                                command.contains(&format!("basalt-{p}-"))
                                    || has_exact_port_flag(&command, p)
                            }));
                    is_llama || is_mlx || is_kiwix || is_splash || is_moeshift || is_basalt
                })
        };
        if let Some(pid) = pid
            && matches_server(pid)
        {
            tracing::info!("stopping a model server left from an earlier run (pid {pid})");
            signal_group(pid, SIGTERM);
            signal_pid(pid, SIGTERM);
            let deadline = Instant::now() + Duration::from_secs(2);
            while Instant::now() < deadline && matches_server(pid) {
                std::thread::sleep(Duration::from_millis(100));
            }
            if matches_server(pid) {
                tracing::warn!("force-killing unresponsive leftover model server (pid {pid})");
                signal_group(pid, SIGKILL);
                signal_pid(pid, SIGKILL);
            }
        }
        let _ = std::fs::remove_file(path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_is_passed_by_file_not_argument() {
        let config = ServerConfig {
            binary: "llama-server".into(),
            model_path: "/m/a.gguf".into(),
            mmproj_path: None,
            ple_path: None,
            alias: "a".into(),
            context: 32768,
            port: 1234,
            api_key_file: "/k/key".into(),
            log_file: "/l/log".into(),
            prompt_cache: 1536 << 20,
            decision: false,
            sampling: None,
            speculative: Speculative::None,
            lazy_engram: LazyEngram::None,
            reasoning_budget: None,
            kv: KvType::F16,
            kv_in_ram: false,
            moe_offload: MoeOffload::None,
            thermal_mode: crate::hardware::ThermalMode::FullSpeed,
            ubatch_size: None,
            no_context_shift: false,
            override_kv: Vec::new(),
            parallel: 1,
            kv_unified: false,
            slot_dir: None,
        };
        assert!(!args(&config).iter().any(|a| a == "--ubatch-size" || a == "--no-kv-offload" || a == "--no-context-shift" || a == "--override-kv" || a == "--kv-unified" || a == "--fit" || a == "--cpu-moe" || a == "--poll" || a == "--prio"));
        assert!(!args(&config).iter().any(|a| a == "--cache-type-k" || a == "--slot-save-path" || a == "--flash-attn" || a == "--mmproj" || a == "--ple" || a == "--lazy-mode"));
        let multi = args(&ServerConfig { parallel: 4, kv_unified: true, ..config.clone() });
        assert!(multi.windows(2).any(|w| w == ["--parallel", "4"]));
        assert!(multi.iter().any(|a| a == "--kv-unified"));
        // Single-slot ignores kv_unified.
        let single_unified = args(&ServerConfig { parallel: 1, kv_unified: true, ..config.clone() });
        assert!(single_unified.windows(2).any(|w| w == ["--parallel", "1"]));
        assert!(!single_unified.iter().any(|a| a == "--kv-unified"));
        let dory = args(&ServerConfig {
            no_context_shift: true,
            override_kv: vec![
                "dory2.num_loops=int:2".into(),
                "dory2.recurrent_kv_cache_mode=str:last_loop".into(),
            ],
            ..config.clone()
        });
        assert!(dory.iter().any(|a| a == "--no-context-shift"));
        assert!(dory.windows(2).any(|w| w == ["--override-kv", "dory2.num_loops=int:2,dory2.recurrent_kv_cache_mode=str:last_loop"]));
        let with_mmproj = args(&ServerConfig { mmproj_path: Some("/m/mmproj-BF16.gguf".into()), ..config.clone() });
        assert!(with_mmproj.windows(2).any(|w| w == ["--mmproj", "/m/mmproj-BF16.gguf"]));
        let with_ple = args(&ServerConfig { ple_path: Some("/m/engram/qwen4-engram-Q8_0.gguf_file".into()), ..config.clone() });
        assert!(with_ple.windows(2).any(|w| w == ["--ple", "/m/engram/qwen4-engram-Q8_0.gguf_file"]));
        let stream_engram = args(&ServerConfig { lazy_engram: LazyEngram::StreamFromDisk, ..config.clone() });
        for pair in [["--load-mode", "mmap"], ["--lazy-mode", "on"], ["-ot", "per_layer_token_embd=CPU"]] {
            assert!(stream_engram.windows(2).any(|w| w == pair), "{pair:?} in {stream_engram:?}");
        }
        let ram_engram = args(&ServerConfig { lazy_engram: LazyEngram::KeepInRam, ..config.clone() });
        for pair in [["--lazy-mode", "off"], ["-ot", "per_layer_token_embd=CPU"]] {
            assert!(ram_engram.windows(2).any(|w| w == pair), "{pair:?} in {ram_engram:?}");
        }
        let ram_kv = args(&ServerConfig { kv: KvType::Q8, kv_in_ram: true, ..config.clone() });
        assert!(ram_kv.iter().any(|a| a == "--no-kv-offload"), "missing --no-kv-offload in {ram_kv:?}");
        let moe_auto = args(&ServerConfig { moe_offload: MoeOffload::AutoFit, ..config.clone() });
        for pair in [["--fit", "on"], ["--fit-ctx", "32768"]] {
            assert!(moe_auto.windows(2).any(|w| w == pair), "{pair:?} in {moe_auto:?}");
        }
        let moe_cpu = args(&ServerConfig { moe_offload: MoeOffload::AllExpertsInRam, ..config.clone() });
        assert!(moe_cpu.iter().any(|a| a == "--cpu-moe"), "missing --cpu-moe in {moe_cpu:?}");
        let cool = args(&ServerConfig { thermal_mode: crate::hardware::ThermalMode::Cool, ..config.clone() });
        for pair in [["--poll", "0"], ["--prio", "-1"], ["--batch-size", "512"], ["--ubatch-size", "128"]] {
            assert!(cool.windows(2).any(|w| w == pair), "{pair:?} in {cool:?}");
        }
        assert!(cool.iter().any(|a| a == "--threads"), "missing --threads in {cool:?}");
        assert_eq!(LazyEngram::KeepInRam.downgrade(), Some(LazyEngram::StreamFromDisk));
        assert_eq!(LazyEngram::StreamFromDisk.downgrade(), Some(LazyEngram::None));
        assert_eq!(LazyEngram::None.downgrade(), None);
        let q8 = args(&ServerConfig { kv: KvType::Q8, slot_dir: Some("/c/slots".into()), ..config.clone() });
        for pair in [["--flash-attn", "on"], ["--cache-type-k", "q8_0"], ["--cache-type-v", "q8_0"], ["--slot-save-path", "/c/slots"]] {
            assert!(q8.windows(2).any(|w| w == pair), "{pair:?} in {q8:?}");
        }
        let q8k4v = args(&ServerConfig { kv: KvType::Q8K4V, ubatch_size: Some(256), ..config.clone() });
        for pair in [["--flash-attn", "on"], ["--cache-type-k", "q8_0"], ["--cache-type-v", "q4_0"], ["--ubatch-size", "256"]] {
            assert!(q8k4v.windows(2).any(|w| w == pair), "{pair:?} in {q8k4v:?}");
        }
        let decision = args(&ServerConfig { decision: true, ..config.clone() });
        assert!(decision.windows(2).any(|w| w == ["--ubatch-size", "32768"]));
        let args = args(&config);
        assert!(args.windows(2).any(|w| w == ["--api-key-file", "/k/key"]));
        assert!(!args.iter().any(|a| a == "--api-key"));
        assert!(args.windows(2).any(|w| w == ["--host", "127.0.0.1"]));
        assert!(args.windows(2).any(|w| w == ["--cache-ram", "1536"]));
        assert!(!args.iter().any(|a| a == "--temp" || a == "--spec-type" || a == "--reasoning-budget"));
    }

    #[test]
    fn sampling_becomes_server_defaults() {
        let sampling = Sampling { temperature: 0.6, top_p: 0.95, top_k: 20, min_p: 0.0, presence_penalty: 0.0, repeat_penalty: 1.0 };
        let config = ServerConfig {
            binary: "llama-server".into(),
            model_path: "/m/a.gguf".into(),
            mmproj_path: None,
            ple_path: None,
            alias: "a".into(),
            context: 32768,
            port: 1234,
            api_key_file: "/k/key".into(),
            log_file: "/l/log".into(),
            prompt_cache: 0,
            decision: false,
            sampling: Some(sampling),
            speculative: Speculative::Ngram,
            lazy_engram: LazyEngram::None,
            reasoning_budget: Some(16384),
            kv: KvType::Q8,
            kv_in_ram: false,
            moe_offload: MoeOffload::None,
            thermal_mode: crate::hardware::ThermalMode::FullSpeed,
            ubatch_size: None,
            no_context_shift: false,
            override_kv: Vec::new(),
            parallel: 1,
            kv_unified: false,
            slot_dir: None,
        };
        let args = args(&config);
        for pair in [["--spec-type", "ngram-mod"], ["--reasoning-budget", "16384"], ["--temp", "0.6"], ["--top-p", "0.95"], ["--top-k", "20"], ["--min-p", "0"], ["--repeat-penalty", "1"]] {
            assert!(args.windows(2).any(|w| w == pair), "{pair:?} in {args:?}");
        }
    }

    #[test]
    fn speculative_draft_stacks_with_ngram_and_downgrades() {
        let mtp = Speculative::Draft {
            kind: DraftKind::Mtp,
            model_path: Some("/m/mtp-Qwen3.8-27B.gguf".into()),
            n_max: DEFAULT_SPEC_DRAFT_N_MAX,
            with_ngram: true,
        };
        let config = ServerConfig {
            binary: "llama-server".into(),
            model_path: "/m/Qwen3.8-27B-UD-Q4_K_M.gguf".into(),
            mmproj_path: None,
            ple_path: None,
            alias: "qwen3.8-27b".into(),
            context: 65536,
            port: 1234,
            api_key_file: "/k/key".into(),
            log_file: "/l/log".into(),
            prompt_cache: 0,
            decision: false,
            sampling: None,
            speculative: mtp.clone(),
            lazy_engram: LazyEngram::None,
            reasoning_budget: None,
            kv: KvType::Q8,
            kv_in_ram: false,
            moe_offload: MoeOffload::None,
            thermal_mode: crate::hardware::ThermalMode::FullSpeed,
            ubatch_size: None,
            no_context_shift: false,
            override_kv: Vec::new(),
            parallel: 1,
            kv_unified: false,
            slot_dir: None,
        };
        let built = args(&config);
        for pair in [
            ["--spec-type", "draft-mtp,ngram-mod"],
            ["--spec-draft-n-max", "2"],
            ["--spec-draft-model", "/m/mtp-Qwen3.8-27B.gguf"],
            ["--spec-draft-type-k", "q8_0"],
            ["--spec-draft-type-v", "q8_0"],
        ] {
            assert!(built.windows(2).any(|w| w == pair), "{pair:?} in {built:?}");
        }
        assert_eq!(mtp.label().as_deref(), Some("MTP + n-gram"));
        let step1 = mtp.downgrade().unwrap();
        assert_eq!(step1.label().as_deref(), Some("MTP"));
        let step2 = step1.downgrade().unwrap();
        assert_eq!(step2, Speculative::Ngram);
        let step3 = step2.downgrade().unwrap();
        assert_eq!(step3, Speculative::None);
        assert_eq!(step3.downgrade(), None);
    }

    #[test]
    fn detects_companion_and_embedded_mtp_drafts() {
        let dir = std::env::temp_dir().join(format!("superviser-spec-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let main_path = dir.join("Qwen3.8-27B-UD-Q4_K_M.gguf");
        let main_embedded = gguf::tests::header(
            "qwen35",
            &[("block_count", 64), ("nextn_predict_layers", 1), ("context_length", 262_144)],
            &[],
        );
        std::fs::write(&main_path, &main_embedded).unwrap();

        // Embedded MTP detected when no companion file is present.
        let (spec, reserve) = detect_speculative(&main_path, 4 << 30, 2);
        assert_eq!(
            spec,
            Speculative::Draft {
                kind: DraftKind::Mtp,
                model_path: None,
                n_max: 2,
                with_ngram: true,
            }
        );
        assert_eq!(reserve, 0);

        // Companion mtp-*.gguf next to the main model is picked up when spare memory allows.
        let mtp_path = dir.join("mtp-Qwen3.8-27B.gguf");
        let mtp_header = gguf::tests::header("qwen35-assistant", &[("block_count", 1)], &[]);
        std::fs::write(&mtp_path, &mtp_header).unwrap();
        let (spec, reserve) = detect_speculative(&main_path, 4 << 30, 2);
        assert!(matches!(
            spec,
            Speculative::Draft {
                kind: DraftKind::Mtp,
                model_path: Some(ref p),
                n_max: 2,
                with_ngram: true,
            } if p == &mtp_path
        ));
        assert!(reserve >= DRAFT_OVERHEAD_BYTES);

        // If spare memory is too tight for the companion draft, falls back to embedded MTP.
        let (spec_tight, reserve_tight) = detect_speculative(&main_path, 1 << 20, 2);
        assert_eq!(
            spec_tight,
            Speculative::Draft {
                kind: DraftKind::Mtp,
                model_path: None,
                n_max: 2,
                with_ngram: true,
            }
        );
        assert_eq!(reserve_tight, 0);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parses_llama_server_loading_stages_and_dots() {
        let p0 = parse_load_progress("");
        assert!(p0.fraction < 0.1);

        let p1 = parse_load_progress("llama_model_loader: loaded meta data\n");
        assert!(p1.fraction > p0.fraction);

        let log_half = "llama_model_loader: ok\nload_tensors: loading model tensors, this can take a while... (mmap = true)\n..................................................\n";
        let p2 = parse_load_progress(log_half);
        assert!((p2.fraction - 0.45).abs() < 0.05, "got {}", p2.fraction);
        assert!(p2.stage.contains("50%"));

        let log_ctx = format!("{log_half}load_tensors: offloaded 32/32 layers to GPU\nllama_context: constructing llama_context\n");
        let p3 = parse_load_progress(&log_ctx);
        assert!(p3.fraction >= 0.85);

        let log_listen = format!("{log_ctx}warmup: warming up\nmain: server is listening on http://127.0.0.1:8080\n");
        let p4 = parse_load_progress(&log_listen);
        assert!(p4.fraction >= 0.95);
    }

    #[test]
    fn finds_companion_mmproj_in_same_or_parent_quant_dir() {
        let dir = std::env::temp_dir().join(format!("superviser-mmproj-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let quant_dir = dir.join("Q4_K_M");
        std::fs::create_dir_all(&quant_dir).unwrap();
        let main_path = quant_dir.join("Gemma-4-26B-Q4_K_M-00001-of-00002.gguf");
        std::fs::write(&main_path, b"gguf").unwrap();
        assert_eq!(find_companion_mmproj(&main_path), None);

        let f16 = dir.join("mmproj-F16.gguf");
        let bf16 = dir.join("mmproj-BF16.gguf");
        std::fs::write(&f16, b"mmproj-f16").unwrap();
        std::fs::write(&bf16, b"mmproj-bf16").unwrap();
        assert_eq!(find_companion_mmproj(&main_path), Some(bf16));

        // Shared flat `llama.cpp/` cache only attaches companions matching OWNER_REPO_ prefix.
        let flat = dir.join("llama.cpp");
        std::fs::create_dir_all(&flat).unwrap();
        let qwen = flat.join("unsloth_Qwen3.5-9B-GGUF_Qwen3.5-9B-Q8_0.gguf");
        let other_mmproj = flat.join("mmproj-BF16.gguf");
        let other_repo_mmproj = flat.join("unsloth_Gemma-4-GGUF_mmproj-BF16.gguf");
        std::fs::write(&qwen, b"gguf").unwrap();
        std::fs::write(&other_mmproj, b"mmproj").unwrap();
        std::fs::write(&other_repo_mmproj, b"mmproj").unwrap();
        assert_eq!(find_companion_mmproj(&qwen), None);

        let matching_mmproj = flat.join("unsloth_Qwen3.5-9B-GGUF_mmproj-F16.gguf");
        std::fs::write(&matching_mmproj, b"mmproj").unwrap();
        assert_eq!(find_companion_mmproj(&qwen), Some(matching_mmproj));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn finds_companion_engram_table_and_prefers_higher_precision() {
        let dir = std::env::temp_dir().join(format!("superviser-ple-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let quant_dir = dir.join("UD-Q4_K_M");
        let engram_dir = dir.join("engram");
        std::fs::create_dir_all(&quant_dir).unwrap();
        std::fs::create_dir_all(&engram_dir).unwrap();

        let main_path = quant_dir.join("Qwen4-35B-A3B-UD-Q4_K_M-00001-of-00002.gguf");
        std::fs::write(&main_path, b"gguf").unwrap();

        // Build a valid PLE-only GGUF header (`n_tensors = 1`, `per_layer_token_embd.weight`).
        let mut ple_hdr = b"GGUF".to_vec();
        ple_hdr.extend(3u32.to_le_bytes());
        ple_hdr.extend(1u64.to_le_bytes());
        ple_hdr.extend(0u64.to_le_bytes());
        let name = "per_layer_token_embd.weight";
        ple_hdr.extend((name.len() as u64).to_le_bytes());
        ple_hdr.extend(name.as_bytes());

        // Built-in shard 2 in the quant dir must NEVER be picked as a `--ple` override.
        std::fs::write(quant_dir.join("Qwen4-35B-A3B-UD-Q4_K_M-00002-of-00002.gguf"), &ple_hdr).unwrap();
        assert_eq!(find_companion_engram(&main_path), None);

        // Standalone Engram tables under parent `engram/` are discovered, preferring Q8_0 over Q4_K.
        let q4 = engram_dir.join("Qwen4-35B-A3B-engram-IQ4_NL.gguf_file");
        let q8 = engram_dir.join("Qwen4-35B-A3B-engram-Q8_0.gguf_file");
        std::fs::write(&q4, &ple_hdr).unwrap();
        std::fs::write(&q8, &ple_hdr).unwrap();
        let found = find_companion_engram(&main_path).expect("should find companion engram");
        assert_eq!(found.path, q8);
        assert_eq!(found.label.as_deref(), Some("Q8_0"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reads_tail_of_large_logs_and_cleans_stale_pid_files() {
        let dir = std::env::temp_dir().join(format!("superviser-rt-tail-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let log = dir.join("server.log");
        let body = format!("{}TAIL_MARKER\n", "x".repeat(2048));
        std::fs::write(&log, &body).unwrap();
        let tail = read_log_tail(&log, 64).unwrap();
        assert!(tail.len() <= 64);
        assert!(tail.ends_with("TAIL_MARKER\n"));

        // Non-existent / unrelated PID files are removed without touching unrelated processes.
        let run_dir = dir.join("run");
        std::fs::create_dir_all(&run_dir).unwrap();
        std::fs::write(run_dir.join("stale.pid"), "99999999\n19999").unwrap();
        std::fs::write(run_dir.join("cur.pid"), format!("{}\n19999", std::process::id())).unwrap();
        stop_leftovers(&run_dir, "nonexistent-marker");
        assert!(!run_dir.join("stale.pid").exists());
        assert!(!run_dir.join("cur.pid").exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parses_llama_build_numbers_and_picks_newer_runtime() {
        assert_eq!(parse_llama_build("b12870"), Some(12870));
        assert_eq!(parse_llama_build("  B12631\n"), Some(12631));
        assert_eq!(parse_llama_build("version: 12870 (abc1234)\nbuilt with Apple clang"), Some(12870));
        assert_eq!(
            parse_llama_build("version: 1.1.0-dev (build 12870, commit c2d2fc6a1)\nbuilt with AppleClang"),
            Some(12870)
        );
        assert_eq!(parse_llama_build("v1.2.0 (b13368)"), Some(13368));
        assert_eq!(parse_llama_build("b13368"), Some(13368));
        assert_eq!(parse_llama_build("v1.1.0"), None);

        // Newer managed build beats older bundled build.
        let picked = pick_newer_llama(
            Some(("/managed/b12900/llama-server".into(), "b12900".into())),
            Some(("/app/llama.cpp/llama-server".into(), Some("b12870".into()))),
        )
        .unwrap();
        assert_eq!(picked.source, "auto-updated");
        assert_eq!(picked.version.as_deref(), Some("b12900"));

        // Newer or equal bundled build (e.g. after app upgrade) beats older managed build.
        let picked = pick_newer_llama(
            Some(("/managed/b12870/llama-server".into(), "b12870".into())),
            Some(("/app/llama.cpp/llama-server".into(), Some("b12950".into()))),
        )
        .unwrap();
        assert_eq!(picked.source, "bundled");
        assert_eq!(picked.version.as_deref(), Some("b12950"));

        // Valid managed pointer resolves cleanly; traversal tags are rejected.
        let root = std::env::temp_dir().join(format!("superviser-llama-managed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let paths = crate::paths::Paths::at(&root);
        let ver_dir = paths.managed_llama_dir().join("b12870");
        std::fs::create_dir_all(&ver_dir).unwrap();
        std::fs::write(ver_dir.join(llama_binary_name()), b"bin").unwrap();
        std::fs::write(ver_dir.join("VERSION"), "b12870\n").unwrap();
        std::fs::write(paths.managed_llama_dir().join("current"), "b12870\n").unwrap();
        let (path, ver) = managed_llama_server(&paths).unwrap();
        assert_eq!(path, ver_dir.join(llama_binary_name()));
        assert_eq!(ver, "b12870");

        std::fs::write(paths.managed_llama_dir().join("current"), "../escape\n").unwrap();
        assert_eq!(managed_llama_server(&paths), None);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn llama_server_start_rejects_missing_or_empty_api_key_file() {
        let dir = std::env::temp_dir().join(format!("superviser-llama-key-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let base_cfg = |key_file: PathBuf| ServerConfig {
            binary: PathBuf::from("/bin/true"),
            model_path: dir.join("m.gguf"),
            mmproj_path: None,
            ple_path: None,
            alias: "m".into(),
            context: 4096,
            port: 12345,
            api_key_file: key_file,
            log_file: dir.join("llama.log"),
            prompt_cache: 0,
            decision: false,
            sampling: None,
            speculative: Speculative::None,
            lazy_engram: LazyEngram::None,
            reasoning_budget: None,
            kv: KvType::F16,
            kv_in_ram: false,
            moe_offload: MoeOffload::None,
            thermal_mode: crate::hardware::ThermalMode::FullSpeed,
            ubatch_size: None,
            no_context_shift: false,
            override_kv: Vec::new(),
            parallel: 1,
            kv_unified: false,
            slot_dir: None,
        };

        let missing_err = LlamaServer::start(base_cfg(dir.join("missing.key")))
            .await
            .err()
            .expect("missing api key file must fail");
        assert!(missing_err.to_string().contains("API key file"), "{missing_err:#}");

        let empty_key = dir.join("empty.key");
        std::fs::write(&empty_key, "   \n").unwrap();
        let empty_err = LlamaServer::start(base_cfg(empty_key))
            .await
            .err()
            .expect("empty api key file must fail");
        assert!(empty_err.to_string().contains("empty"), "{empty_err:#}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn format_log_tail_snippet_keeps_last_non_empty_lines() {
        let dir = std::env::temp_dir().join(format!(
            "superviser-log-tail-test-{}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&dir);
        let log = dir.join("server.log");
        let body = (1..=20)
            .map(|i| format!("line-{i}\n\n"))
            .collect::<String>();
        std::fs::write(&log, body).unwrap();
        let snippet = format_log_tail_snippet(&log).expect("snippet");
        let lines: Vec<&str> = snippet.lines().collect();
        assert_eq!(lines.len(), 12);
        assert_eq!(lines[0], "line-9");
        assert_eq!(lines[11], "line-20");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unexpected_leader_exit_tears_down_descendant_process_group() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!(
            "superviser-pgid-teardown-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let key_file = dir.join("key");
        std::fs::write(&key_file, "test-secret\n").unwrap();
        let pid_file = dir.join("child.pid");
        let script = dir.join("fake-server.sh");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\n/bin/sleep 30 &\necho $! > '{}'\nexit 1\n",
                pid_file.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let cfg = ServerConfig {
            binary: script,
            model_path: dir.join("m.gguf"),
            mmproj_path: None,
            ple_path: None,
            alias: "m".into(),
            context: 4096,
            port: free_port().unwrap(),
            api_key_file: key_file,
            log_file: dir.join("llama.log"),
            prompt_cache: 0,
            decision: false,
            sampling: None,
            speculative: Speculative::None,
            lazy_engram: LazyEngram::None,
            reasoning_budget: None,
            kv: KvType::F16,
            kv_in_ram: false,
            moe_offload: MoeOffload::None,
            thermal_mode: crate::hardware::ThermalMode::FullSpeed,
            ubatch_size: None,
            no_context_shift: false,
            override_kv: Vec::new(),
            parallel: 1,
            kv_unified: false,
            slot_dir: None,
        };

        let mut server = LlamaServer::start(cfg).await.unwrap();
        let pgid = server.pgid.expect("spawned process group id");

        // Wait until the background descendant has started and the leader has exited.
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            let child_recorded = std::fs::read_to_string(&pid_file)
                .ok()
                .is_some_and(|s| !s.trim().is_empty());
            if child_recorded && !server.is_running() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(!server.is_running());
        assert!(server.stopped);
        assert_eq!(server.pgid, None);

        // Descendant process group must be torn down shortly after `is_running()` observed leader exit.
        let kill_deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < kill_deadline && unix_kill_pgid(pgid, 0) == 0 {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert_ne!(
            unix_kill_pgid(pgid, 0),
            0,
            "surviving descendant in process group {pgid} must be terminated on leader exit"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn recommended_parallel_slots_scales_with_headroom_and_respects_exclusions() {
        use crate::catalog::{CatalogModel, Fit, ModelFormat};
        use crate::hub::QuantGroup;

        let make_model = |format: ModelFormat, arch: &str, kv_fixed_bytes: u64| CatalogModel {
            repo: "test/m".into(),
            revision: "main".into(),
            name: "Test".into(),
            description: String::new(),
            format,
            capability: None,
            active_params: None,
            arch: arch.into(),
            context_length: Some(65536),
            kv_bytes_per_token: Some(65536),
            kv_fixed_bytes,
            sampling: None,
            reasoning_budget: None,
            spec_draft_n_max: None,
            lazy_bytes: 0,
            splash_draft: None,
            gguf_draft: None,
            splash_resident_bytes: 0,
            moeshift_resident_bytes: 0,
            moeshift_experts_bytes: 0,
            basalt_vram_core_bytes: 0,
            basalt_experts_bytes: 0,
            basalt_has_vision: false,
            is_moe: false,
            quant: QuantGroup { label: "Q4_K_M".into(), size: 0, files: Vec::new() },
        };
        let make_fit = |kv: KvType, ram_offload_bytes: u64| Fit {
            context: 65536,
            required: 4 << 30,
            kv_ram_bytes: 0,
            ram_offload_bytes,
            ssd_offload_bytes: 0,
            kv,
            kv_in_ram: false,
        };

        let gguf = make_model(ModelFormat::Gguf, "qwen35", 0);
        let fit = make_fit(KvType::Q8, 0);

        // At or below the 512 MiB headroom floor -> 1 slot, 0 reserve.
        assert_eq!(recommended_parallel_slots(&gguf, &fit, 512 << 20), (1, 0));
        // 512 MiB floor + 384 MiB (1 extra slot) = 896 MiB -> 2 slots.
        assert_eq!(
            recommended_parallel_slots(&gguf, &fit, (512 + 384) << 20),
            (2, 384 << 20)
        );
        // Ample headroom caps at MAX_PARALLEL_SLOTS (4) and reserves 3 * 384 MiB.
        assert_eq!(
            recommended_parallel_slots(&gguf, &fit, 10 << 30),
            (MAX_PARALLEL_SLOTS, 3 * (384 << 20))
        );

        // Sliding-window model with large kv_fixed_bytes (e.g. 2 GiB F16 -> ~1088 MiB Q8 + 128 MiB).
        let swa = make_model(ModelFormat::Gguf, "gemma4", 2 << 30);
        let expected_per_slot = KvType::Q8.bytes(2 << 30) + (128 << 20);
        assert_eq!(
            recommended_parallel_slots(&swa, &fit, (512 << 20) + expected_per_slot),
            (2, expected_per_slot)
        );
        assert_eq!(
            recommended_parallel_slots(&swa, &fit, (512 << 20) + expected_per_slot - 1),
            (1, 0)
        );

        // Non-GGUF, Dory 2.0, and hybrid RAM-offloaded models stay single-slot.
        assert_eq!(
            recommended_parallel_slots(&make_model(ModelFormat::Mlx, "qwen35", 0), &fit, 10 << 30),
            (1, 0)
        );
        assert_eq!(
            recommended_parallel_slots(&make_model(ModelFormat::Gguf, "dory2", 0), &fit, 10 << 30),
            (1, 0)
        );
        assert_eq!(
            recommended_parallel_slots(&gguf, &make_fit(KvType::Q8, 1 << 30), 10 << 30),
            (1, 0)
        );
    }

    #[test]
    fn select_slot_from_json_handles_multi_slot_servers() {
        // When all slots are idle, pick the one with the most prompt tokens.
        let idle = serde_json::json!([
            { "id": 0, "n_prompt_tokens": 120, "is_processing": false },
            { "id": 1, "n_prompt_tokens": 4096, "is_processing": false },
            { "id": 2, "n_prompt_tokens": 512, "is_processing": false },
        ]);
        let picked = LlamaServer::select_slot_from_json(&idle).unwrap();
        assert_eq!(picked.id, 1);
        assert_eq!(picked.tokens, 4096);
        assert!(!picked.busy);

        // If any slot is actively processing, report busy so conversation saving waits.
        let active = serde_json::json!([
            { "id": 0, "n_prompt_tokens": 4096, "is_processing": false },
            { "id": 2, "n_prompt_tokens": 100, "is_processing": true },
        ]);
        let busy = LlamaServer::select_slot_from_json(&active).unwrap();
        assert_eq!(busy.id, 2);
        assert!(busy.busy);

        assert!(LlamaServer::select_slot_from_json(&serde_json::json!([])).is_none());
    }
}
