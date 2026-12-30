//! The curated model list, and which of its models this machine can run.
//!
//! `catalog/curated.json` is generated from `catalog/sources.json` by
//! `cargo run -p superviser-core --example build_catalog`: it pins each repo to a commit and
//! records the Q4 files, their checksums and the KV-cache size, so filtering by memory needs
//! no network.

use serde::{Deserialize, Serialize};

use crate::hardware::Hardware;
use crate::hub::{Hub, QuantGroup};
use crate::mlx::MlxConfig;
use crate::quant;

/// Default contexts we try, largest first. Our built-in harness uses under 1k tokens for its system
/// prompt and tools, leaving nearly the entire window for code and conversation history, while
/// external harnesses connected over the local API (like OpenCode) also need at least 32k.
/// Including an intermediate 48k step avoids dropping straight from 64k to 32k when a model
/// barely misses 64k on memory-constrained Macs.
pub const CONTEXTS: &[u64] = &[65_536, 49_152, 32_768];
/// Extended context tiers up to 1M tokens for machines with ample GPU memory or discrete-GPU
/// systems offloading KV cache to host DDR RAM. Includes intermediate steps (96k, 192k, 384k)
/// so adjusting "Reserve for other apps" steps context down smoothly instead of halving sharply.
pub const EXTENDED_CONTEXTS: &[u64] = &[
    1_048_576, 524_288, 393_216, 262_144, 196_608, 131_072, 98_304, 65_536, 49_152, 32_768,
];
pub const MIN_CONTEXT: u64 = 32_768;

/// Formats a token count cleanly for UI badges and logs (`1_048_576` → `"1M"`, `65_536` → `"64k"`).
pub fn format_context(tokens: u64) -> String {
    if tokens >= 1_048_576 && tokens.is_multiple_of(1_048_576) {
        format!("{}M", tokens / 1_048_576)
    } else {
        format!("{}k", tokens / 1024)
    }
}

/// Formats an arbitrary (non-tier-aligned) estimated token count cleanly for UI hints
/// (`1_048_576` → `"1M"`, `1_572_864` → `"1.5M"`, `102_400` → `"100k"`, `800` → `"800"`).
pub fn format_context_approx(tokens: u64) -> String {
    if tokens >= 1_048_576 {
        let m = tokens as f64 / 1_048_576.0;
        if (m - m.round()).abs() < 0.05 {
            format!("{}M", m.round() as u64)
        } else {
            format!("{m:.1}M")
        }
    } else if tokens >= 1024 {
        format!("{}k", tokens / 1024)
    } else {
        format!("{tokens}")
    }
}

/// Cap on `llama-server --cache-ram` so very large contexts (256k–1M) don't reserve tens of GiB
/// purely for idle saved-conversation snapshots (matches llama-server's own 8 GiB default cap).
const MAX_PROMPT_CACHE: u64 = 8 << 30;

/// Assumed KV bytes per token when a header can't be read: a dense 8B model without much
/// grouped-query sharing, which overestimates most current models.
const FALLBACK_KV_PER_TOKEN: u64 = 192 * 1024;

/// What a conversation saved to RAM takes per token beyond its KV cells (measured: 7.4 KiB).
const SAVED_BYTES_PER_TOKEN: u64 = 8 * 1024;
/// Room for a short conversation saved beside it, such as OpenCode's title requests to the
/// same model (a short one measured 150 MiB).
const SAVED_EXTRA_BYTES: u64 = 256 << 20;

/// Tokens the judge reads at most. A decision model reads its whole input in one batch, and
/// the judge's input is cut to about 6,000 characters, so this leaves room for dense text.
pub const JUDGE_CONTEXT: u64 = 8192;
/// What the judge takes beside its weights at that context: KV cache and compute buffers
/// (measured for d3-mini: 2.1 GiB).
const JUDGE_BUFFERS: u64 = 2304 << 20;

const BUNDLED: &str = include_str!("../../../catalog/curated.json");

/// Most of a Basalt pack's routed experts we let it leave in the file and read from disk on demand
/// when neither VRAM nor host RAM can hold them. Basalt publishes no speeds for this tier, so this
/// is a conservative cap until it is measured.
const BASALT_MAX_DISK_EXPERT_SHARE: f64 = 0.5;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Catalog {
    pub version: u32,
    pub generated: String,
    pub models: Vec<CatalogModel>,
    /// The decision model that judges suspicious calls, when the judge is on.
    #[serde(default)]
    pub judge: Option<CatalogModel>,
}

/// On-disk weight format and inference runtime for a model.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ModelFormat {
    #[default]
    Gguf,
    Mlx,
    Splash,
    Moeshift,
    Basalt,
}

impl ModelFormat {
    pub fn label(self) -> &'static str {
        match self {
            Self::Gguf => "GGUF",
            Self::Mlx => "MLX",
            Self::Splash => "Splash",
            Self::Moeshift => "MoEShift",
            Self::Basalt => "Basalt",
        }
    }

    pub fn is_gguf(self) -> bool {
        matches!(self, Self::Gguf)
    }

    pub fn is_mlx(self) -> bool {
        matches!(self, Self::Mlx)
    }

    pub fn is_splash(self) -> bool {
        matches!(self, Self::Splash)
    }

    pub fn is_moeshift(self) -> bool {
        matches!(self, Self::Moeshift)
    }

    pub fn is_basalt(self) -> bool {
        matches!(self, Self::Basalt)
    }

    /// Canonical display ordering inside a grouped model card (`GGUF` default first, then `MLX`, `Splash`, `MoEShift`, `Basalt`).
    pub fn sort_order(self) -> u8 {
        match self {
            Self::Gguf => 0,
            Self::Mlx => 1,
            Self::Splash => 2,
            Self::Moeshift => 3,
            Self::Basalt => 4,
        }
    }
}

/// Pinned DFlash 2 draft repository paired with a [`ModelFormat::Splash`] catalog entry.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SplashDraft {
    pub repo: String,
    pub revision: String,
    pub files: Vec<crate::hub::RemoteFile>,
    pub size: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CatalogModel {
    pub repo: String,
    /// The commit the files and checksums below come from.
    pub revision: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    /// Weight format / runtime backend (`gguf` for llama.cpp, `mlx` for Apple Silicon MLX).
    #[serde(default)]
    pub format: ModelFormat,
    /// How well it does agentic coding, 1 to 10: our judgment, set in `sources.json`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capability: Option<u8>,
    /// Billions of parameters read per token. Generating is memory-bound, so this sets speed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_params: Option<f32>,
    pub arch: String,
    pub context_length: Option<u64>,
    pub kv_bytes_per_token: Option<u64>,
    /// KV cache that doesn't grow with context (sliding-window layers).
    #[serde(default)]
    pub kv_fixed_bytes: u64,
    /// The model card's recommended sampling, set in `sources.json`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sampling: Option<Sampling>,
    /// Most tokens it may think for before it's told to answer, for models whose card warns
    /// they can get stuck in reasoning loops. Set in `sources.json`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_budget: Option<u32>,
    /// Optional override for `--spec-draft-n-max` when neural speculative decoding (MTP / DSpark)
    /// is active. Defaults to Unsloth's recommended `2`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spec_draft_n_max: Option<u32>,
    /// A speculative-decoding draft GGUF (e.g. an MTP head published as `mtp-*.gguf`) from the same
    /// repo and revision, saved at its repo path beside the weights so
    /// [`crate::runtime::find_companion_draft`] pairs it with them. It is not counted in
    /// `quant.size`: llama-server loads it only when spare memory allows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gguf_draft: Option<crate::hub::RemoteFile>,
    /// Bytes of lookup-only embedding tables (such as Qwen4's `per_layer_token_embd.weight` Engram)
    /// that llama.cpp streams lazily from SSD when memory is tight instead of pinning in GPU memory.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub lazy_bytes: u64,
    /// Pinned DFlash 2 draft weights paired with a [`ModelFormat::Splash`] entry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub splash_draft: Option<SplashDraft>,
    /// Minimum resident working-set bytes in unified memory for [`ModelFormat::Splash`] MoE models
    /// using Splash 1.9.3+ SSD expert streaming (`ExpertStore`, excluding the DFlash 2 draft, KV
    /// cache, and compute buffers). `0` requires all weights to stay resident in memory.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub splash_resident_bytes: u64,
    /// Resident working-set bytes in RAM for [`ModelFormat::Moeshift`] SSD-streaming models
    /// (excluding KV cache and compute overhead). `0` for non-MoEShift models.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub moeshift_resident_bytes: u64,
    /// Extra SSD bytes occupied by repacked `experts/layer_NNN.bin` files for [`ModelFormat::Moeshift`].
    #[serde(default, skip_serializing_if = "is_zero")]
    pub moeshift_experts_bytes: u64,
    /// Minimum VRAM-resident core bytes (dense weights, embeddings, head, drafters) for
    /// [`ModelFormat::Basalt`] packs, parsed from the `BASALTMF` header.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub basalt_vram_core_bytes: u64,
    /// Routed MoE expert bytes (`experts` section) in a [`ModelFormat::Basalt`] pack that may
    /// spill from Blackwell VRAM into pinned host RAM (`0` for dense packs).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub basalt_experts_bytes: u64,
    /// True when a [`ModelFormat::Basalt`] pack bundles a `vision/*` projector section.
    #[serde(default, skip_serializing_if = "is_false")]
    pub basalt_has_vision: bool,
    /// True when this model uses a Mixture-of-Experts architecture (`expert_count > 1`).
    #[serde(default, skip_serializing_if = "is_false")]
    pub is_moe: bool,
    pub quant: QuantGroup,
}

fn is_zero(v: &u64) -> bool {
    *v == 0
}

fn is_false(v: &bool) -> bool {
    !*v
}

/// Sampling a model card recommends, which llama-server uses unless a request says otherwise.
/// What a card doesn't mention is off, as in the reference implementations; llama.cpp's own
/// defaults would add top-k 40 and min-p 0.05.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Sampling {
    pub temperature: f32,
    #[serde(default = "one")]
    pub top_p: f32,
    /// 0 is off.
    #[serde(default)]
    pub top_k: u32,
    #[serde(default)]
    pub min_p: f32,
    #[serde(default)]
    pub presence_penalty: f32,
    #[serde(default = "one")]
    pub repeat_penalty: f32,
}

fn one() -> f32 {
    1.0
}

/// How an inference runtime stores the KV cache.
/// - `Q8`: 8-bit (`q8_0` / `int8` / `fp8`: ~17/32 of F16). Default balance of precision and memory.
/// - `Q8K4V`: asymmetric 8-bit Keys + 4-bit Values (`q8_0` K, `q4_0` V: 13/32 of F16). Keeps
///   attention-score accuracy close to pure 8-bit while cutting KV cache RAM ~25% when a model
///   barely misses its target context on GGUF / Basalt Qwen models.
/// - `Q4`: 4-bit KV cache (~10/32 of F16) for runtimes and models trained with 4-bit KV
///   (Splash `nvfp4` on Qwen4 and `q4_gs32_zpf16` on Muse Glimmer 1.5; Basalt `nvfp4` on Muse Glimmer 1.5).
/// - `F16`: unquantized 16-bit fallback for architectures that reject quantized KV caches.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum KvType {
    #[default]
    Q8,
    Q8K4V,
    Q4,
    F16,
}

impl KvType {
    /// What `f16` bytes of cache take in this type.
    pub fn bytes(self, f16: u64) -> u64 {
        match self {
            Self::Q8 => ((u128::from(f16) * 17) / 32).min(u128::from(u64::MAX)) as u64,
            Self::Q8K4V => ((u128::from(f16) * 13) / 32).min(u128::from(u64::MAX)) as u64,
            Self::Q4 => ((u128::from(f16) * 10) / 32).min(u128::from(u64::MAX)) as u64,
            Self::F16 => f16,
        }
    }

    /// llama-server's name for `--cache-type-k`.
    pub fn llama_k_name(self) -> &'static str {
        match self {
            Self::Q8 | Self::Q8K4V => "q8_0",
            Self::Q4 => "q4_0",
            Self::F16 => "f16",
        }
    }

    /// llama-server's name for `--cache-type-v`.
    pub fn llama_v_name(self) -> &'static str {
        match self {
            Self::Q8 => "q8_0",
            Self::Q8K4V | Self::Q4 => "q4_0",
            Self::F16 => "f16",
        }
    }

    /// Short human-readable label for UI indicators.
    pub fn short_label(self) -> &'static str {
        match self {
            Self::Q8 => "8-bit",
            Self::Q8K4V => "8/4-bit",
            Self::Q4 => "4-bit",
            Self::F16 => "16-bit",
        }
    }

    /// Next safer (higher-precision) KV type when a runtime rejects the current quantization.
    pub fn safer_fallback(self) -> Option<Self> {
        match self {
            Self::Q4 | Self::Q8K4V => Some(Self::Q8),
            Self::Q8 => Some(Self::F16),
            Self::F16 => None,
        }
    }
}

/// User-facing KV cache quantization policy.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KvCachePolicy {
    /// Recommended: use 8-bit (`q8_0`) by default, and step Value cache down to 4-bit
    /// (`K=q8_0 / V=q4_0`) only when needed to reach the target context (or fit at all) on GGUF models.
    #[default]
    Auto,
    /// Never drop below 8-bit (`q8_0`); prefer a shorter context over 4-bit Values.
    AlwaysQ8,
}

/// Where `llama-server` places the KV cache when GPU/VRAM memory is tight.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KvOffloadPolicy {
    /// Recommended: keeps KV cache on GPU whenever the target context fits; on discrete-GPU PCs,
    /// automatically offloads KV cache to host DDR RAM (`--no-kv-offload`) when weights fit VRAM
    /// but the target context needs host RAM. Never auto-offloads on Apple Silicon unified memory.
    #[default]
    Auto,
    /// Always keep KV cache on GPU/VRAM; step down context length instead of offloading to host RAM.
    GpuOnly,
    /// Always offload GGUF KV cache to host RAM (`--no-kv-offload`), freeing GPU/VRAM for weights
    /// or much larger context windows.
    PreferRam,
}

/// Target maximum context window for local models (always capped at each model's native `context_length`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextTarget {
    /// Standard 64k cap.
    Standard64k,
    /// Up to 128k tokens.
    Extended128k,
    /// Up to 256k tokens.
    Extended256k,
    /// Up to 512k tokens.
    Extended512k,
    /// Automatically uses the largest context that fits the memory budget, up to the model's native limit (default).
    #[default]
    MaxNative,
}

impl ContextTarget {
    pub fn max_tokens(self) -> u64 {
        match self {
            Self::Standard64k => 65_536,
            Self::Extended128k => 131_072,
            Self::Extended256k => 262_144,
            Self::Extended512k => 524_288,
            Self::MaxNative => 1_048_576,
        }
    }

    pub fn tiers(self) -> &'static [u64] {
        let max = self.max_tokens();
        let start = EXTENDED_CONTEXTS
            .iter()
            .position(|&c| c <= max)
            .unwrap_or(EXTENDED_CONTEXTS.len() - 1);
        &EXTENDED_CONTEXTS[start..]
    }

    pub fn short_label(self) -> &'static str {
        match self {
            Self::Standard64k => "64k",
            Self::Extended128k => "128k",
            Self::Extended256k => "256k",
            Self::Extended512k => "512k",
            Self::MaxNative => "Auto (Max)",
        }
    }
}

/// Combined sizing knobs used when fitting models to a machine's GPU and host RAM budgets.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FitOptions {
    pub kv_policy: KvCachePolicy,
    pub kv_offload: KvOffloadPolicy,
    pub context_target: ContextTarget,
}

/// What constrains a model's maximum usable context window under a given memory budget & config.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContextLimiter {
    /// Reaches the model's own native context limit (`context_length`).
    ModelCapability,
    /// Limited by available memory for the KV cache before reaching the model's native limit.
    Memory,
    /// Both memory and model capability allow more, but the user's Context window limit caps it.
    UserCap,
    /// Model weights + minimum context (`MIN_CONTEXT`) do not fit in the available budget.
    DoesNotFit,
}

/// Combined memory-capacity and model-capability context window estimate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContextEstimate {
    /// Actual runtime context tier that will be allocated (`None` if the model does not fit).
    pub effective_tokens: Option<u64>,
    /// Continuous maximum tokens that fit in available KV-cache memory (unclamped by model
    /// capability or user cap; `0` if weights + overhead alone exceed the budget).
    pub memory_max_tokens: u64,
    /// The model's native maximum context length (`context_length`), if known.
    pub model_max_tokens: Option<u64>,
    /// Remaining memory available for KV cache after weights and compute overhead (bytes).
    pub kv_budget_bytes: u64,
    /// KV cache bytes per token under the chosen KV quantization.
    pub kv_bytes_per_token: u64,
    /// Which constraint limits the usable context window.
    pub limiter: ContextLimiter,
}

impl ContextEstimate {
    /// Fraction (`0.0..=1.0`) of the model's native context window usable under this memory budget.
    pub fn capability_fill_ratio(&self) -> f32 {
        match (self.effective_tokens, self.model_max_tokens) {
            (Some(eff), Some(max)) if max > 0 => (eff as f32 / max as f32).clamp(0.0, 1.0),
            (Some(_), _) => 1.0,
            (None, _) => 0.0,
        }
    }
}

/// How a model would run here.
#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
pub struct Fit {
    pub context: u64,
    /// GPU / VRAM bytes required: resident weights + compute buffers, plus KV cache when `kv_in_ram` is false.
    pub required: u64,
    /// Host RAM bytes required for the KV cache when `kv_in_ram` is true (`0` when KV stays on GPU).
    #[serde(default)]
    pub kv_ram_bytes: u64,
    /// Host RAM bytes used for offloaded MoE experts (e.g. Basalt hybrid VRAM + RAM offloading).
    #[serde(default)]
    pub ram_offload_bytes: u64,
    /// Routed MoE expert bytes streamed from SSD (e.g. Splash 1.9.3+ `ExpertStore` on 36–64 GB Macs).
    #[serde(default)]
    pub ssd_offload_bytes: u64,
    pub kv: KvType,
    /// True when the KV cache is offloaded to host RAM (`llama-server --no-kv-offload`).
    #[serde(default)]
    pub kv_in_ram: bool,
}

impl Fit {
    /// Total host-RAM-only bytes beyond GPU-resident VRAM (`kv_ram_bytes + ram_offload_bytes`).
    pub fn ram_only_bytes(&self) -> u64 {
        self.kv_ram_bytes.saturating_add(self.ram_offload_bytes)
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Offer {
    #[serde(flatten)]
    pub model: CatalogModel,
    pub fit: Fit,
    /// The model we'd suggest first: the largest one that fits with the full context.
    pub recommended: bool,
    /// Few enough active parameters to answer quickly; see [`CatalogModel::fast`].
    pub fast: bool,
}

/// What a model in the short list is for.
#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    /// The most capable model that fits.
    MostCapable,
    /// The most capable fast one, when the most capable is slow.
    Fast,
    /// The most capable one that leaves most of the memory to other apps.
    Light,
    /// The smallest, for basic tasks.
    Basic,
    /// Top native Apple Silicon MLX pick when both GGUF and MLX offers are shown together.
    Mlx,
}

#[derive(Debug, Clone, Serialize)]
pub struct Pick {
    pub role: Role,
    #[serde(flatten)]
    pub offer: Offer,
}

/// Models using at most this share of total memory count as leaving most of it to other apps.
const LIGHT_SHARE: u64 = 3;
/// ...and never more than this, so a lighter pick stays a 12-20B model on big machines too
/// (gpt-oss 20B needs 13.2 GiB at 64k context).
const LIGHT_MAX: u64 = 16 << 30;
/// Models reading at most this many billion parameters per token count as fast.
const FAST_ACTIVE_PARAMS: f32 = 12.0;

/// One logical model family (e.g. `"Qwen4 35B-A3B"`) grouping all fitting runtime variants
/// (`GGUF`, `MLX`, `Splash`) under a single UI card so the user picks a model + trade-off profile
/// instead of managing runtime settings separately.
#[derive(Debug, Clone)]
pub struct ModelGroup {
    pub name: String,
    pub description: String,
    pub capability: Option<u8>,
    pub active_params: Option<f32>,
    pub fast: bool,
    pub recommended: bool,
    /// Fitting variants in canonical order: `GGUF` (default), `MLX`, `Splash`.
    pub variants: Vec<Offer>,
}

impl ModelGroup {
    /// Default variant for this group (`GGUF` if present, otherwise the first available variant).
    pub fn default_variant(&self) -> &Offer {
        self.variants
            .iter()
            .find(|v| v.model.format == ModelFormat::Gguf)
            .unwrap_or(&self.variants[0])
    }
}

impl Catalog {
    pub fn bundled() -> Self {
        serde_json::from_str(BUNDLED).expect("bundled catalog is valid")
    }

    /// Groups fitting offers by logical model name (`Qwen4 35B-A3B`, etc.), sorting each group's
    /// variants in canonical order (`GGUF`, `MLX`, `Splash`).
    pub fn group_offers(offers: &[Offer]) -> Vec<ModelGroup> {
        let mut groups: Vec<ModelGroup> = Vec::new();
        let mut index_by_key: std::collections::HashMap<String, usize> =
            std::collections::HashMap::new();
        for offer in offers {
            let key = offer.model.name.to_ascii_lowercase();
            if let Some(&idx) = index_by_key.get(&key) {
                let g = &mut groups[idx];
                g.recommended |= offer.recommended;
                if g.capability.is_none() {
                    g.capability = offer.model.capability;
                }
                if g.active_params.is_none() {
                    g.active_params = offer.model.active_params;
                }
                g.fast |= offer.fast;
                if offer.model.format == ModelFormat::Gguf && !offer.model.description.is_empty() {
                    g.description = offer.model.description.clone();
                }
                g.variants.push(offer.clone());
            } else {
                let idx = groups.len();
                index_by_key.insert(key, idx);
                groups.push(ModelGroup {
                    name: offer.model.name.clone(),
                    description: offer.model.description.clone(),
                    capability: offer.model.capability,
                    active_params: offer.model.active_params,
                    fast: offer.fast,
                    recommended: offer.recommended,
                    variants: vec![offer.clone()],
                });
            }
        }
        for group in &mut groups {
            group.variants.sort_by_key(|v| v.model.format.sort_order());
        }
        groups
    }

    /// The curated entry for `repo`, in any quant, for how to run it (sampling, reasoning
    /// budget). Looked up here rather than in a model's manifest, so models installed earlier or
    /// found in other apps get current values.
    pub fn curated(&self, repo: &str) -> Option<&CatalogModel> {
        self.models
            .iter()
            .find(|m| m.repo.eq_ignore_ascii_case(repo) && !m.format.is_splash() && !m.format.is_moeshift())
            .or_else(|| self.models.iter().find(|m| m.repo.eq_ignore_ascii_case(repo)))
    }

    /// Format-specific curated lookup (`(repo, format)`), falling back to [`Self::curated`].
    pub fn curated_for(&self, repo: &str, format: ModelFormat) -> Option<&CatalogModel> {
        self.models
            .iter()
            .find(|m| m.repo.eq_ignore_ascii_case(repo) && m.format == format)
            .or_else(|| self.curated(repo))
    }

    /// The models that fit `hardware` under default [`FitOptions`]: the recommended one, then the
    /// rest largest first. Models that don't fit (or MLX models on non-Apple-Silicon hardware) are
    /// left out.
    pub fn offers(&self, hardware: &Hardware) -> Vec<Offer> {
        self.offers_with_options(hardware, FitOptions::default())
    }

    /// The models that fit `hardware` under `policy` (with the default KV offload and
    /// [`ContextTarget::MaxNative`] context target).
    pub fn offers_with_policy(&self, hardware: &Hardware, policy: KvCachePolicy) -> Vec<Offer> {
        self.offers_with_options(hardware, FitOptions { kv_policy: policy, ..FitOptions::default() })
    }

    /// The models that fit `hardware` under `options`.
    pub fn offers_with_options(&self, hardware: &Hardware, options: FitOptions) -> Vec<Offer> {
        let apple_silicon = hardware.os == "macos" && hardware.arch == "aarch64";
        let mut offers: Vec<Offer> = self
            .models
            .iter()
            .filter(|model| match model.format {
                ModelFormat::Gguf => true,
                ModelFormat::Mlx => apple_silicon,
                ModelFormat::Splash => apple_silicon && hardware.splash_supported,
                ModelFormat::Moeshift => apple_silicon,
                ModelFormat::Basalt => hardware.basalt_supported,
            })
            .filter_map(|model| {
                let fit = model.fit_for_hardware(hardware, options)?;
                let fast = model.fast() && fit.ram_offload_bytes == 0 && fit.ssd_offload_bytes == 0;
                Some(Offer { model: model.clone(), fit, recommended: false, fast })
            })
            .collect();
        offers.sort_by_key(|offer| std::cmp::Reverse(offer.model.quant.size));
        // A model squeezed down to the smallest context leaves no headroom: suggest the
        // largest one that gets the full requested context, preferring all-VRAM GGUF over
        // slower RAM-offloaded or SSD-streamed hybrid models.
        let full = options.context_target.max_tokens();
        let pick = offers
            .iter()
            .position(|o| {
                o.model.format == ModelFormat::Gguf
                    && o.fit.ram_offload_bytes == 0
                    && o.fit.ssd_offload_bytes == 0
                    && (o.fit.context >= full || o.model.context_length.is_some_and(|c| c <= o.fit.context))
            })
            .or_else(|| {
                offers.iter().position(|o| {
                    o.fit.ram_offload_bytes == 0
                        && o.fit.ssd_offload_bytes == 0
                        && (o.fit.context >= full || o.model.context_length.is_some_and(|c| c <= o.fit.context))
                })
            })
            .or_else(|| {
                offers.iter().position(|o| {
                    o.fit.context >= full || o.model.context_length.is_some_and(|c| c <= o.fit.context)
                })
            });
        if let Some(index) = pick.or((!offers.is_empty()).then_some(0)) {
            let mut offer = offers.remove(index);
            offer.recommended = true;
            offers.insert(0, offer);
        }
        offers
    }

    /// Up to five of `offers` for people who'd rather not compare models, in the order of
    /// [`Role`]. Each model appears once, and a role with nothing distinct to offer is left
    /// out, so small machines get fewer choices. When both GGUF and MLX offers are present
    /// (Apple Silicon), the primary roles pick from GGUF and a dedicated [`Role::Mlx`] pick
    /// highlights the best-fitting Apple Silicon MLX option.
    pub fn picks(offers: &[Offer], total_memory: u64) -> Vec<Pick> {
        // Most capable first; on a tie, the faster, then the smaller one.
        let best = |candidates: &mut dyn Iterator<Item = &Offer>| {
            candidates
                .max_by(|a, b| {
                    let rank = |o: &Offer| (o.model.capability.unwrap_or(0), o.fast, std::cmp::Reverse(o.fit.required));
                    rank(a).cmp(&rank(b))
                })
                .cloned()
        };
        let has_gguf = offers.iter().any(|o| o.model.format == ModelFormat::Gguf);
        let has_mlx = offers.iter().any(|o| o.model.format.is_mlx());
        let has_basalt = offers.iter().any(|o| o.model.format.is_basalt());
        let primary_pool: Vec<&Offer> = if has_gguf {
            let mut pool: Vec<&Offer> = offers
                .iter()
                .filter(|o| o.model.format == ModelFormat::Gguf)
                .collect();
            if has_basalt {
                let gguf_names: std::collections::HashSet<String> = pool
                    .iter()
                    .map(|o| o.model.name.to_ascii_lowercase())
                    .collect();
                for o in offers.iter().filter(|o| o.model.format.is_basalt()) {
                    if !gguf_names.contains(&o.model.name.to_ascii_lowercase()) {
                        pool.push(o);
                    }
                }
            }
            pool
        } else {
            offers.iter().collect()
        };

        let mut picks: Vec<Pick> = Vec::new();
        let unpicked = |picks: &[Pick], o: &Offer| picks.iter().all(|p| p.offer.model.repo != o.model.repo);

        let Some(top) = best(&mut primary_pool.iter().copied()) else { return picks };
        // Measure each model's base 64k footprint when classifying Light/Basic roles so a small
        // model that expanded its KV cache to 256k/1M under Auto (Max) still counts as light,
        // while hybrid RAM-offloaded MoEs include their host-RAM footprint (so a 95B model
        // consuming 59 GiB across VRAM+RAM is never classified as Light/Basic).
        let base_footprint = |o: &Offer| {
            let gpu_base = o
                .model
                .fit_with_policy(o.fit.required, KvCachePolicy::Auto)
                .map_or(o.fit.required, |f| f.required)
                .min(o.fit.required);
            gpu_base.saturating_add(o.fit.ram_only_bytes())
        };
        let top_fast = top.fast;
        let top_footprint = base_footprint(&top);
        picks.push(Pick { role: Role::MostCapable, offer: top });
        if !top_fast
            && let Some(offer) = best(&mut primary_pool.iter().copied().filter(|o| o.fast && unpicked(&picks, o)))
        {
            picks.push(Pick { role: Role::Fast, offer });
        }
        let light = |o: &&Offer| {
            let fp = base_footprint(o);
            fp <= (total_memory / LIGHT_SHARE).min(LIGHT_MAX) && fp < top_footprint
        };
        if let Some(offer) = best(&mut primary_pool.iter().copied().filter(light).filter(|o| unpicked(&picks, o))) {
            picks.push(Pick { role: Role::Light, offer });
        }
        let smallest_picked = picks.iter().map(|p| base_footprint(&p.offer)).min().unwrap_or(u64::MAX);
        if let Some(offer) = primary_pool
            .iter()
            .copied()
            .filter(|o| unpicked(&picks, o) && base_footprint(o) < smallest_picked)
            .min_by_key(|o| base_footprint(o))
        {
            picks.push(Pick { role: Role::Basic, offer: offer.clone() });
        }
        // When both GGUF and MLX fit on Apple Silicon, surface a dedicated Apple Silicon MLX pick
        // (preferring a fast MLX model if one fits, else the highest-capability MLX model).
        if has_gguf
            && has_mlx
            && let Some(mlx_offer) = best(&mut offers.iter().filter(|o| o.model.format.is_mlx() && o.fast))
                .or_else(|| best(&mut offers.iter().filter(|o| o.model.format.is_mlx())))
        {
            picks.push(Pick { role: Role::Mlx, offer: mlx_offer });
        }
        picks
    }
}

impl CatalogModel {
    pub fn fast(&self) -> bool {
        self.active_params.is_some_and(|b| b <= FAST_ACTIVE_PARAMS)
    }

    /// True when this model uses a Mixture-of-Experts architecture whose routed experts can be
    /// selectively offloaded to host RAM on discrete-GPU machines.
    pub fn is_moe_model(&self) -> bool {
        if self.is_moe || self.basalt_experts_bytes > 0 || self.moeshift_experts_bytes > 0 {
            return true;
        }
        let arch = self.arch.to_ascii_lowercase();
        if arch.contains("moe")
            || matches!(
                arch.as_str(),
                "qwen4exp"
                    | "qwen3next"
                    | "deepseek2"
                    | "nemochonk"
                    | "gpt-oss"
                    | "inkling2_loop"
                    | "mixtral"
                    | "dbrx"
                    | "arctic"
            )
        {
            return true;
        }
        if let Some(active_b) = self.active_params
            && active_b > 0.0
        {
            let resident = self.quant.size.saturating_sub(self.lazy_bytes);
            // At ~4-bit (~0.55 bytes/param), a dense model's active params account for nearly
            // the entire resident weight file, whereas an MoE's active params are a small slice.
            if resident >= 10 * (1u64 << 30) && (f64::from(active_b) * 0.55e9 * 2.2) < resident as f64 {
                return true;
            }
        }
        false
    }

    /// Estimates `(vram_core_bytes, routed_experts_bytes)` for a GGUF MoE model when offloading
    /// overflow experts to host RAM (`llama-server --fit on` / `--cpu-moe`).
    /// Keeps a conservative 22% (minimum 2 GiB) for embeddings, attention, norms, and shared
    /// experts in VRAM, with the remaining ~78% as offloadable routed experts.
    pub fn gguf_moe_core_and_experts(&self) -> Option<(u64, u64)> {
        if !self.format.is_gguf() || !self.is_moe_model() {
            return None;
        }
        let resident = self.quant.size.saturating_sub(self.lazy_bytes);
        if resident == 0 {
            return None;
        }
        let vram_core = ((resident / 100) * 22).max(2 << 30).min(resident);
        let experts = resident.saturating_sub(vram_core);
        (experts > 0).then_some((vram_core, experts))
    }

    /// Fits a GGUF MoE model on a discrete-GPU machine by keeping attention, shared layers,
    /// KV cache, and as many routed experts as fit in VRAM while offloading overflow experts
    /// to host DDR RAM (`llama-server --fit on` / `--cpu-moe`).
    pub fn fit_gguf_moe_hybrid_with_kv(
        &self,
        hardware: &Hardware,
        kv: KvType,
        tiers: &[u64],
    ) -> Option<Fit> {
        if !self.format.is_gguf() || !hardware.has_discrete_gpu() {
            return None;
        }
        let max_context = self.context_length.unwrap_or(MIN_CONTEXT);
        if max_context < MIN_CONTEXT {
            return None;
        }
        let (vram_core, experts) = self.gguf_moe_core_and_experts()?;
        let kv_per_tok = kv.bytes(self.kv_bytes_per_token.unwrap_or(FALLBACK_KV_PER_TOKEN));
        let kv_fixed = kv.bytes(self.kv_fixed_bytes);
        // Use the same compute overhead as full-GPU `fit_tiers` so there is no non-monotonic VRAM
        // dead zone between full-GPU and hybrid MoE offload.
        let overhead = compute_overhead(vram_core.saturating_add(experts));
        let min_vram_base = vram_core.checked_add(overhead)?.checked_add(kv_fixed)?;
        if min_vram_base > hardware.model_budget {
            return None;
        }
        tiers
            .iter()
            .map(|&c| c.min(max_context))
            .find_map(|context| {
                let kv_bytes = kv_per_tok.checked_mul(context)?;
                let vram_needed_before_experts = min_vram_base.checked_add(kv_bytes)?;
                if vram_needed_before_experts > hardware.model_budget {
                    return None;
                }
                let spare_vram = hardware.model_budget - vram_needed_before_experts;
                let experts_in_vram = spare_vram.min(experts);
                let experts_in_ram = experts.saturating_sub(experts_in_vram);
                if experts_in_ram == 0 || experts_in_ram > hardware.ram_budget {
                    return None;
                }
                let required = vram_needed_before_experts.saturating_add(experts_in_vram);
                Some(Fit {
                    context,
                    required,
                    kv_ram_bytes: 0,
                    ram_offload_bytes: experts_in_ram,
                    ssd_offload_bytes: 0,
                    kv,
                    kv_in_ram: false,
                })
            })
    }

    /// Fits a GGUF MoE model using hybrid VRAM + host RAM expert offloading under `policy` and `target`.
    pub fn fit_gguf_moe_hybrid(
        &self,
        hardware: &Hardware,
        policy: KvCachePolicy,
        target: ContextTarget,
    ) -> Option<Fit> {
        let tiers = target.tiers();
        let q8 = self.fit_gguf_moe_hybrid_with_kv(hardware, KvType::Q8, tiers);
        if policy == KvCachePolicy::AlwaysQ8 || !self.format.is_gguf() {
            return q8;
        }
        let target_full = self.context_length.map_or(tiers[0], |c| tiers[0].min(c));
        if let Some(f) = q8
            && f.context >= target_full
        {
            return Some(f);
        }
        let q8k4v = self.fit_gguf_moe_hybrid_with_kv(hardware, KvType::Q8K4V, tiers);
        match (q8, q8k4v) {
            (Some(a), Some(b)) if b.context > a.context => Some(b),
            (Some(a), _) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        }
    }

    /// Bytes occupied by a Splash model's paired DFlash 2 draft, or `0` for non-Splash models.
    pub fn splash_draft_bytes(&self) -> u64 {
        self.splash_draft.as_ref().map_or(0, |d| d.size)
    }

    /// Total download size on disk (primary weights + paired Splash DFlash 2 draft or companion
    /// GGUF draft if any).
    pub fn total_download_size(&self) -> u64 {
        self.quant
            .size
            .saturating_add(self.splash_draft_bytes())
            .saturating_add(self.gguf_draft.as_ref().map_or(0, |d| d.size))
    }

    /// Total SSD footprint after preparation (download size + repacked MoEShift experts if any).
    pub fn total_disk_size(&self) -> u64 {
        self.total_download_size()
            .saturating_add(self.moeshift_experts_bytes)
    }

    /// Full resident weight bytes when all model weights stay in unified memory / VRAM
    /// (excluding KV cache and compute buffers).
    pub fn full_resident_bytes(&self) -> u64 {
        if self.format.is_moeshift() {
            if self.moeshift_resident_bytes > 0 {
                self.moeshift_resident_bytes
            } else {
                crate::moeshift::DEFAULT_RESIDENT_BYTES
            }
        } else {
            self.quant
                .size
                .saturating_sub(self.lazy_bytes)
                .saturating_add(self.splash_draft_bytes())
        }
    }

    /// Minimum resident weight bytes (core + hot `ExpertStore` cache + DFlash 2 draft) when a
    /// [`ModelFormat::Splash`] MoE streams overflow routed experts from SSD via Splash 1.9.3+.
    pub fn splash_streaming_floor_bytes(&self) -> Option<u64> {
        if !self.format.is_splash() || self.splash_resident_bytes == 0 {
            return None;
        }
        let non_lazy = self.quant.size.saturating_sub(self.lazy_bytes);
        (self.splash_resident_bytes < non_lazy)
            .then(|| self.splash_resident_bytes.saturating_add(self.splash_draft_bytes()))
    }

    /// Minimum resident weight bytes kept in unified memory / VRAM during inference (excluding KV
    /// cache and compute buffers). MoEShift and Splash 1.9.3+ SSD-streamed MoEs stream overflow
    /// routed experts from SSD so only their resident working set must fit in RAM.
    pub fn resident_bytes(&self) -> u64 {
        if let Some(floor) = self.splash_streaming_floor_bytes() {
            floor
        } else {
            self.full_resident_bytes()
        }
    }

    /// How it fits `budget` on GPU with the default (8-bit / auto 8/4-bit) KV cache at up to 64k.
    pub fn fit(&self, budget: u64) -> Option<Fit> {
        self.fit_with_policy(budget, KvCachePolicy::Auto)
    }

    /// Fits this model on GPU under `policy` at up to 64k context.
    pub fn fit_with_policy(&self, budget: u64, policy: KvCachePolicy) -> Option<Fit> {
        self.fit_on_gpu_with_target(budget, policy, ContextTarget::Standard64k)
    }

    /// Fits this model on GPU under `policy` and `target`.
    pub fn fit_on_gpu_with_target(&self, budget: u64, policy: KvCachePolicy, target: ContextTarget) -> Option<Fit> {
        let tiers = target.tiers();
        let q8 = self.fit_with_tiers(budget, KvType::Q8, tiers);
        if policy == KvCachePolicy::AlwaysQ8 {
            return q8;
        }
        let low_bit_kv = if self.format.is_gguf() {
            Some(KvType::Q8K4V)
        } else if self.format.is_splash() && crate::splash::supports_4bit_kv(&self.arch) {
            Some(KvType::Q4)
        } else {
            None
        };
        let Some(low_kv) = low_bit_kv else {
            return q8;
        };
        let target_full = self.context_length.map_or(tiers[0], |c| tiers[0].min(c));
        if let Some(f) = q8
            && f.context >= target_full
        {
            return Some(f);
        }
        // Only step down to asymmetric 8/4-bit (GGUF) or 4-bit (Splash Qwen4 / Muse Glimmer)
        // when it unlocks a larger context tier than pure 8-bit (or lets a tight model fit at all).
        let low_fit = self.fit_with_tiers(budget, low_kv, tiers);
        match (q8, low_fit) {
            (Some(a), Some(b)) if b.context > a.context => Some(b),
            (Some(a), _) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        }
    }

    /// Fits this model on GPU with a specific `kv` type at up to 64k context.
    pub fn fit_with(&self, budget: u64, kv: KvType) -> Option<Fit> {
        self.fit_with_tiers(budget, kv, CONTEXTS)
    }

    fn effective_fixed_kv_bytes(&self, kv: KvType) -> u64 {
        // Splash's `q4_gs32_zpf16` quantizes only Muse Glimmer's 13 full-attention layers to
        // 4-bit while keeping its 39 sliding-window layers in BF16.
        if self.format.is_splash()
            && kv == KvType::Q4
            && crate::splash::q4_kv_keeps_fixed_bf16(&self.arch)
        {
            self.kv_fixed_bytes
        } else {
            kv.bytes(self.kv_fixed_bytes)
        }
    }

    /// Fits this model on GPU with a specific `kv` type across `tiers`.
    /// For [`ModelFormat::Splash`] MoEs with [`Self::splash_resident_bytes`] set, tries fitting
    /// all weights in unified memory first (full speed on 96 GB+ Macs) and falls back to Splash
    /// 1.9.3+ SSD expert streaming (`ExpertStore`) on tighter machines (36–64 GB Macs), filling
    /// spare budget with hot cached experts and recording the remainder in `ssd_offload_bytes`.
    pub fn fit_with_tiers(&self, budget: u64, kv: KvType, tiers: &[u64]) -> Option<Fit> {
        let fixed_kv = self.effective_fixed_kv_bytes(kv);
        let full = self.full_resident_bytes();
        if let Some(full_fit) = fit_tiers(
            full.saturating_add(fixed_kv),
            self.kv_bytes_per_token,
            self.context_length,
            budget,
            kv,
            tiers,
        ) {
            return Some(full_fit);
        }
        let floor = self.splash_streaming_floor_bytes()?;
        let mut streaming = fit_tiers(
            floor.saturating_add(fixed_kv),
            self.kv_bytes_per_token,
            self.context_length,
            budget,
            kv,
            tiers,
        )?;
        let streamable_experts = full.saturating_sub(floor);
        let overhead_delta = compute_overhead(full.saturating_add(fixed_kv))
            .saturating_sub(compute_overhead(floor.saturating_add(fixed_kv)));
        let spare = budget
            .saturating_sub(streaming.required)
            .saturating_sub(overhead_delta);
        let extra_cached = spare.min(streamable_experts);
        streaming.required = streaming.required.saturating_add(extra_cached);
        streaming.ssd_offload_bytes = streamable_experts.saturating_sub(extra_cached);
        Some(streaming)
    }

    /// Fits this GGUF model with weights + compute scratch in `hardware.model_budget` (GPU/VRAM)
    /// and its KV cache in `hardware.ram_budget` (host RAM, `llama-server --no-kv-offload`).
    pub fn fit_kv_in_ram_with(&self, hardware: &Hardware, kv: KvType, target: ContextTarget) -> Option<Fit> {
        if !self.format.is_gguf() {
            return None;
        }
        let resident = self.quant.size.saturating_sub(self.lazy_bytes);
        let overhead = compute_overhead(resident);
        let gpu_required = resident.checked_add(overhead)?;
        if gpu_required > hardware.model_budget {
            return None;
        }
        // On discrete GPUs, weights live in VRAM and don't consume host DDR RAM.
        // On unified/CPU-only machines, weights and KV share `ram_budget`.
        let kv_ram_budget = if hardware.has_discrete_gpu() {
            hardware.ram_budget
        } else {
            hardware.ram_budget.checked_sub(gpu_required)?
        };
        let max_context = self.context_length.unwrap_or(MIN_CONTEXT);
        if max_context < MIN_CONTEXT {
            return None;
        }
        let kv_per_tok = kv.bytes(self.kv_bytes_per_token.unwrap_or(FALLBACK_KV_PER_TOKEN));
        let kv_fixed = kv.bytes(self.kv_fixed_bytes);
        target.tiers().iter().map(|&c| c.min(max_context)).find_map(|context| {
            let kv_ram_bytes = kv_fixed.checked_add(kv_per_tok.checked_mul(context)?)?;
            (kv_ram_bytes <= kv_ram_budget).then_some(Fit {
                context,
                required: gpu_required,
                kv_ram_bytes,
                ram_offload_bytes: 0,
                ssd_offload_bytes: 0,
                kv,
                kv_in_ram: true,
            })
        })
    }

    /// Fits this GGUF model with KV cache in host RAM under `policy` and `target`.
    pub fn fit_kv_in_ram(&self, hardware: &Hardware, policy: KvCachePolicy, target: ContextTarget) -> Option<Fit> {
        let q8 = self.fit_kv_in_ram_with(hardware, KvType::Q8, target);
        if policy == KvCachePolicy::AlwaysQ8 || !self.format.is_gguf() {
            return q8;
        }
        let tiers = target.tiers();
        let target_full = self.context_length.map_or(tiers[0], |c| tiers[0].min(c));
        if let Some(f) = q8
            && f.context >= target_full
        {
            return Some(f);
        }
        let q8k4v = self.fit_kv_in_ram_with(hardware, KvType::Q8K4V, target);
        match (q8, q8k4v) {
            (Some(a), Some(b)) if b.context > a.context => Some(b),
            (Some(a), _) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        }
    }

    /// Fits a [`ModelFormat::Basalt`] pack to NVIDIA Blackwell `hardware` with a fixed `kv` type,
    /// accounting for Basalt's hybrid VRAM + host RAM MoE expert offloading:
    /// - Non-expert weights (`basalt_vram_core_bytes`), compute overhead, and KV cache stay in VRAM.
    /// - Routed MoE experts (`basalt_experts_bytes`) fill any remaining VRAM and spill overflow
    ///   experts into host system RAM (`hardware.ram_budget`).
    /// - As a last resort, experts that fit in neither stay in the pack file and Basalt reads them
    ///   into RAM when a layer needs them (its file tier), up to [`BASALT_MAX_DISK_EXPERT_SHARE`]
    ///   of the experts, recorded in `ssd_offload_bytes`.
    /// - On unified-memory Blackwell Arm64 (DGX/RTX Spark), core + experts + KV share `model_budget`.
    pub fn fit_basalt_with_kv(
        &self,
        hardware: &Hardware,
        kv: KvType,
        tiers: &[u64],
    ) -> Option<Fit> {
        if !hardware.basalt_supported {
            return None;
        }
        let max_context = self.context_length.unwrap_or(MIN_CONTEXT);
        if max_context < MIN_CONTEXT {
            return None;
        }
        let (vram_core, experts) =
            if self.basalt_vram_core_bytes > 0 || self.basalt_experts_bytes > 0 {
                (self.basalt_vram_core_bytes, self.basalt_experts_bytes)
            } else {
                (self.quant.size.saturating_sub(self.lazy_bytes), 0)
            };
        let kv_per_tok = kv.bytes(self.kv_bytes_per_token.unwrap_or(FALLBACK_KV_PER_TOKEN));
        let kv_fixed = kv.bytes(self.kv_fixed_bytes);

        if !hardware.has_discrete_gpu() {
            // Unified-memory Blackwell (e.g. DGX Spark / GB10): all active weights + KV share one pool.
            let total_weights = vram_core.saturating_add(experts);
            return fit_tiers(
                total_weights.saturating_add(kv_fixed),
                self.kv_bytes_per_token,
                self.context_length,
                hardware.model_budget,
                kv,
                tiers,
            );
        }

        let overhead = compute_overhead(vram_core);
        let min_vram_base = vram_core.checked_add(overhead)?.checked_add(kv_fixed)?;
        if min_vram_base > hardware.model_budget {
            return None;
        }

        // The slowest place an expert may live, tried in order: VRAM, then host RAM, then the file.
        #[derive(Clone, Copy, PartialEq, Eq)]
        enum ExpertTier {
            Vram,
            Ram,
            Disk,
        }
        let eval_tier = |context: u64, slowest: ExpertTier| -> Option<Fit> {
            let kv_bytes = kv_per_tok.checked_mul(context)?;
            let vram_needed_before_experts = min_vram_base.checked_add(kv_bytes)?;
            if vram_needed_before_experts > hardware.model_budget {
                return None;
            }
            let spare_vram = hardware.model_budget - vram_needed_before_experts;
            let experts_in_vram = spare_vram.min(experts);
            let experts_off_gpu = experts.saturating_sub(experts_in_vram);
            if slowest == ExpertTier::Vram && experts_off_gpu > 0 {
                return None;
            }
            let experts_on_disk = experts_off_gpu.saturating_sub(hardware.ram_budget);
            if experts_on_disk > 0
                && (slowest != ExpertTier::Disk
                    || experts_on_disk as f64 > experts as f64 * BASALT_MAX_DISK_EXPERT_SHARE)
            {
                return None;
            }
            let required = vram_needed_before_experts.saturating_add(experts_in_vram);
            Some(Fit {
                context,
                required,
                kv_ram_bytes: 0,
                ram_offload_bytes: experts_off_gpu - experts_on_disk,
                ssd_offload_bytes: experts_on_disk,
                kv,
                kv_in_ram: false,
            })
        };

        // Prefer fitting all experts in VRAM before falling back to PCIe host-RAM offloading
        // so a GPU that comfortably holds the whole model at e.g. 256k-512k isn't forced into
        // slow RAM offload just to reach a 1M tier.
        tiers
            .iter()
            .map(|&c| c.min(max_context))
            .find_map(|context| eval_tier(context, ExpertTier::Vram))
            .or_else(|| {
                tiers
                    .iter()
                    .map(|&c| c.min(max_context))
                    .find_map(|context| eval_tier(context, ExpertTier::Ram))
            })
            .or_else(|| {
                tiers
                    .iter()
                    .map(|&c| c.min(max_context))
                    .find_map(|context| eval_tier(context, ExpertTier::Disk))
            })
    }

    fn basalt_low_bit_kv(&self) -> Option<KvType> {
        let lower = self.arch.to_ascii_lowercase();
        if lower.contains("muse-glimmer") || lower.contains("muse_glimmer") || lower.contains("museglimmer") {
            Some(KvType::Q4)
        } else if lower.contains("qwen4") || lower.contains("qwen3") {
            Some(KvType::Q8K4V)
        } else {
            None
        }
    }

    /// Fits this model to `hardware` (considering both GPU/VRAM and host RAM budgets) under `options`.
    pub fn fit_for_hardware(&self, hardware: &Hardware, options: FitOptions) -> Option<Fit> {
        if self.format.is_basalt() {
            let tiers = options.context_target.tiers();
            let q8 = self.fit_basalt_with_kv(hardware, KvType::Q8, tiers);
            let Some(low_kv) = self.basalt_low_bit_kv() else {
                return q8;
            };
            if options.kv_policy == KvCachePolicy::AlwaysQ8 {
                return q8;
            }
            let target_full = self.context_length.map_or(tiers[0], |c| tiers[0].min(c));
            if let Some(f) = q8
                && f.context >= target_full
            {
                return Some(f);
            }
            let low_fit = self.fit_basalt_with_kv(hardware, low_kv, tiers);
            return match (q8, low_fit) {
                // Smaller KV that keeps every expert off the disk beats any context gain.
                (Some(a), Some(b)) if a.ssd_offload_bytes > 0 && b.ssd_offload_bytes == 0 => Some(b),
                (Some(a), Some(b)) if b.context > a.context && b.ssd_offload_bytes <= a.ssd_offload_bytes => Some(b),
                (Some(a), _) => Some(a),
                (None, Some(b)) => Some(b),
                (None, None) => None,
            };
        }
        let gpu_fit = self.fit_on_gpu_with_target(hardware.model_budget, options.kv_policy, options.context_target);
        if !self.format.is_gguf() || !hardware.has_discrete_gpu() {
            return gpu_fit;
        }
        match options.kv_offload {
            KvOffloadPolicy::GpuOnly => gpu_fit,
            KvOffloadPolicy::PreferRam => self
                .fit_kv_in_ram(hardware, options.kv_policy, options.context_target)
                .or(gpu_fit)
                .or_else(|| self.fit_gguf_moe_hybrid(hardware, options.kv_policy, options.context_target)),
            KvOffloadPolicy::Auto => {
                let tiers = options.context_target.tiers();
                let target_full = self.context_length.map_or(tiers[0], |c| tiers[0].min(c));
                if let Some(g) = gpu_fit
                    && g.context >= target_full
                {
                    return Some(g);
                }
                let ram_fit = self.fit_kv_in_ram(hardware, options.kv_policy, options.context_target);
                match (gpu_fit, ram_fit) {
                    (Some(g), Some(r)) if r.context > g.context => Some(r),
                    (Some(g), _) => Some(g),
                    (None, Some(r)) => Some(r),
                    (None, None) => {
                        self.fit_gguf_moe_hybrid(hardware, options.kv_policy, options.context_target)
                    }
                }
            }
        }
    }

    /// Fits this model to `hardware` using a fixed `kv` type (e.g. during `Q8`/`F16` startup fallback).
    pub fn fit_for_hardware_with_kv(&self, hardware: &Hardware, kv: KvType, options: FitOptions) -> Option<Fit> {
        let tiers = options.context_target.tiers();
        if self.format.is_basalt() {
            return self.fit_basalt_with_kv(hardware, kv, tiers);
        }
        let gpu_fit = self.fit_with_tiers(hardware.model_budget, kv, tiers);
        if !self.format.is_gguf() || !hardware.has_discrete_gpu() {
            return gpu_fit;
        }
        match options.kv_offload {
            KvOffloadPolicy::GpuOnly => gpu_fit,
            KvOffloadPolicy::PreferRam => self
                .fit_kv_in_ram_with(hardware, kv, options.context_target)
                .or(gpu_fit)
                .or_else(|| self.fit_gguf_moe_hybrid_with_kv(hardware, kv, tiers)),
            KvOffloadPolicy::Auto => {
                let target_full = self.context_length.map_or(tiers[0], |c| tiers[0].min(c));
                if let Some(g) = gpu_fit
                    && g.context >= target_full
                {
                    return Some(g);
                }
                let ram_fit = self.fit_kv_in_ram_with(hardware, kv, options.context_target);
                match (gpu_fit, ram_fit) {
                    (Some(g), Some(r)) if r.context > g.context => Some(r),
                    (Some(g), _) => Some(g),
                    (None, Some(r)) => Some(r),
                    (None, None) => self.fit_gguf_moe_hybrid_with_kv(hardware, kv, tiers),
                }
            }
        }
    }

    /// Estimates the maximum usable context window under `hardware` and `options`, separating
    /// KV-cache memory capacity from the model's native capability and any user context cap.
    pub fn estimate_context(&self, hardware: &Hardware, options: FitOptions) -> ContextEstimate {
        let fit = self.fit_for_hardware(hardware, options);
        let uncapped_fit = if options.context_target == ContextTarget::MaxNative {
            fit
        } else {
            self.fit_for_hardware(
                hardware,
                FitOptions {
                    context_target: ContextTarget::MaxNative,
                    ..options
                },
            )
        };
        let capacity_fit = uncapped_fit.or(fit);
        let kv = match capacity_fit {
            Some(f) => f.kv,
            None => {
                if options.kv_policy == KvCachePolicy::Auto {
                    if self.format.is_gguf() {
                        KvType::Q8K4V
                    } else if self.format.is_splash() && crate::splash::supports_4bit_kv(&self.arch) {
                        KvType::Q4
                    } else if self.format.is_basalt() {
                        self.basalt_low_bit_kv().unwrap_or(KvType::Q8)
                    } else {
                        KvType::Q8
                    }
                } else {
                    KvType::Q8
                }
            }
        };
        let raw_kv_per_tok = kv.bytes(self.kv_bytes_per_token.unwrap_or(FALLBACK_KV_PER_TOKEN));
        let kv_per_tok = raw_kv_per_tok.max(1);
        let kv_fixed = self.effective_fixed_kv_bytes(kv);
        let resident = if capacity_fit.is_some_and(|f| f.ssd_offload_bytes == 0) {
            self.full_resident_bytes()
        } else {
            self.resident_bytes()
        };

        let use_ram_kv = match capacity_fit {
            Some(f) => f.kv_in_ram,
            None => {
                self.format.is_gguf()
                    && hardware.has_discrete_gpu()
                    && match options.kv_offload {
                        KvOffloadPolicy::PreferRam => true,
                        KvOffloadPolicy::Auto => true,
                        KvOffloadPolicy::GpuOnly => false,
                    }
            }
        };

        let kv_budget_bytes = if self.format.is_basalt() && hardware.has_discrete_gpu() {
            let (vram_core, experts) = if self.basalt_vram_core_bytes > 0 || self.basalt_experts_bytes > 0 {
                (self.basalt_vram_core_bytes, self.basalt_experts_bytes)
            } else {
                (self.quant.size.saturating_sub(self.lazy_bytes), 0)
            };
            let min_experts_in_vram = experts.saturating_sub(hardware.ram_budget);
            let base_req = vram_core
                .saturating_add(min_experts_in_vram)
                .saturating_add(compute_overhead(vram_core))
                .saturating_add(kv_fixed);
            hardware.model_budget.saturating_sub(base_req)
        } else if capacity_fit.is_some_and(|f| f.ram_offload_bytes > 0)
            && let Some((vram_core, experts)) = self.gguf_moe_core_and_experts()
        {
            let min_experts_in_vram = experts.saturating_sub(hardware.ram_budget);
            let base_req = vram_core
                .saturating_add(min_experts_in_vram)
                .saturating_add(compute_overhead(vram_core.saturating_add(experts)))
                .saturating_add(kv_fixed);
            hardware.model_budget.saturating_sub(base_req)
        } else if use_ram_kv {
            let weights_only = self.quant.size.saturating_sub(self.lazy_bytes);
            let gpu_req = weights_only.saturating_add(compute_overhead(weights_only));
            if gpu_req > hardware.model_budget {
                0
            } else {
                let ram_for_kv = if hardware.has_discrete_gpu() {
                    hardware.ram_budget
                } else {
                    hardware.ram_budget.saturating_sub(gpu_req)
                };
                ram_for_kv.saturating_sub(kv_fixed)
            }
        } else {
            let base_with_fixed = resident.saturating_add(kv_fixed);
            let base_req = base_with_fixed.saturating_add(compute_overhead(base_with_fixed));
            hardware.model_budget.saturating_sub(base_req)
        };

        let model_max_tokens = self.context_length;
        let memory_max_tokens = if raw_kv_per_tok == 0 {
            if fit.is_some() {
                model_max_tokens.unwrap_or(EXTENDED_CONTEXTS[0])
            } else {
                0
            }
        } else {
            kv_budget_bytes / kv_per_tok
        };

        let limiter = match fit {
            None => ContextLimiter::DoesNotFit,
            Some(f) => {
                let cap_reached = match model_max_tokens {
                    Some(m) => f.context >= m || (f.context >= EXTENDED_CONTEXTS[0] && memory_max_tokens >= f.context),
                    None => f.context >= MIN_CONTEXT && memory_max_tokens >= f.context,
                };
                if cap_reached {
                    ContextLimiter::ModelCapability
                } else if options.context_target != ContextTarget::MaxNative
                    && uncapped_fit.is_some_and(|u| u.context > f.context)
                {
                    ContextLimiter::UserCap
                } else {
                    ContextLimiter::Memory
                }
            }
        };

        ContextEstimate {
            effective_tokens: fit.map(|f| f.context),
            memory_max_tokens,
            model_max_tokens,
            kv_budget_bytes,
            kv_bytes_per_token: kv_per_tok,
            limiter,
        }
    }

    /// About what a conversation of `tokens` takes saved to disk: its KV cells and the
    /// sliding-window layers' cache.
    pub fn saved_bytes(&self, tokens: u64, kv: KvType) -> u64 {
        let variable = self.kv_bytes_per_token.unwrap_or(FALLBACK_KV_PER_TOKEN).saturating_mul(tokens);
        kv.bytes(variable.saturating_add(self.kv_fixed_bytes))
    }

    /// Memory the judge takes while it runs beside a model.
    pub fn judge_required(&self) -> u64 {
        self.quant.size.saturating_add(JUDGE_BUFFERS)
    }

    /// RAM llama-server may keep saved conversations in: enough for one at full context (up to
    /// [`MAX_PROMPT_CACHE`]), so the agent's survives a short request in between, but never more
    /// than the model leaves free of `ram_budget`. With less, a long conversation is read again after one.
    pub fn prompt_cache(&self, fit: &Fit, ram_budget: u64) -> u64 {
        let used = fit.required.saturating_add(fit.ram_only_bytes());
        self.prompt_cache_in_spare_ram(fit, ram_budget.saturating_sub(used))
    }

    /// Like [`Self::prompt_cache`], accounting accurately for discrete GPUs where `fit.required`
    /// lives in VRAM rather than host RAM.
    pub fn prompt_cache_for_hardware(&self, fit: &Fit, hardware: &Hardware, spare_ram_before_fit: u64) -> u64 {
        let fit_host_ram = hardware.host_ram_for(fit.required, fit.ram_only_bytes());
        self.prompt_cache_in_spare_ram(fit, spare_ram_before_fit.saturating_sub(fit_host_ram))
    }

    fn prompt_cache_in_spare_ram(&self, fit: &Fit, spare_ram: u64) -> u64 {
        let per_token = fit.kv.bytes(self.kv_bytes_per_token.unwrap_or(FALLBACK_KV_PER_TOKEN)).saturating_add(SAVED_BYTES_PER_TOKEN);
        let conversation = per_token
            .saturating_mul(fit.context)
            .saturating_add(fit.kv.bytes(self.kv_fixed_bytes))
            .saturating_add(SAVED_EXTRA_BYTES);
        conversation.min(MAX_PROMPT_CACHE).min(spare_ram)
    }

    /// Resolves a repo into a catalog entry: its default 4-bit GGUF quant, or its MLX safetensors
    /// bundle when the repo is an MLX model, pinned to the current commit with KV-cache sizing.
    pub async fn resolve(hub: &Hub, repo: &str, name: Option<&str>, description: &str) -> anyhow::Result<Self> {
        Self::resolve_with_quant(hub, repo, name, description, None).await
    }

    /// Like [`Self::resolve`], optionally preferring a specific GGUF quant label (e.g. `"MXFP4_MOE"`)
    /// when present in the repository.
    pub async fn resolve_with_quant(
        hub: &Hub,
        repo: &str,
        name: Option<&str>,
        description: &str,
        preferred_quant: Option<&str>,
    ) -> anyhow::Result<Self> {
        let info = hub.model_info(repo).await?;
        let groups = hub.quant_groups(repo, &info.sha).await?;
        let chosen_label = pick_gguf_quant(&groups, preferred_quant);
        if let Some(label) = chosen_label {
            let group = groups.into_iter().find(|g| g.label == label).unwrap();
            let entry = group.entry_file().ok_or_else(|| anyhow::anyhow!("{repo}: no first shard for {label}"))?;
            let header = hub.gguf_header(repo, &info.sha, &entry.path).await;
            let (arch, context_length, kv, has_lazy_ple, is_moe) = match &header {
                Ok(h) => (h.arch.clone(), h.context_length(), h.kv_cache(), h.has_lazy_ple_arch(), h.is_moe()),
                Err(e) => {
                    tracing::warn!("{repo}: {e:#}");
                    (String::new(), None, None, false, false)
                }
            };
            let lazy_bytes = if has_lazy_ple && group.files.len() > 1 {
                if let Some(last) = group.files.last()
                    && last.size >= crate::gguf::LAZY_PLE_MIN_BYTES
                    && hub.is_ple_only_shard(repo, &info.sha, &last.path).await
                {
                    last.size
                } else {
                    0
                }
            } else {
                0
            };
            return Ok(Self {
                repo: repo.to_string(),
                revision: info.sha,
                name: name.map(str::to_string).unwrap_or_else(|| display_name(repo)),
                description: description.to_string(),
                format: ModelFormat::Gguf,
                capability: None,
                active_params: None,
                arch,
                context_length,
                kv_bytes_per_token: kv.map(|kv| kv.per_token),
                kv_fixed_bytes: kv.map_or(0, |kv| kv.fixed),
                sampling: None,
                reasoning_budget: None,
                spec_draft_n_max: None,
                lazy_bytes,
                splash_draft: None,
                gguf_draft: None,
                splash_resident_bytes: 0,
                moeshift_resident_bytes: 0,
                moeshift_experts_bytes: 0,
                basalt_vram_core_bytes: 0,
                basalt_experts_bytes: 0,
                basalt_has_vision: false,
                is_moe,
                quant: group,
            });
        }

        // Check for Basalt `.basalt` model packs (`BASALTMF` container).
        let basalt_packs = hub.basalt_packs(repo, &info.sha).await?;
        if !basalt_packs.is_empty() {
            let group = preferred_quant
                .and_then(|want| {
                    let want_lower = want.to_ascii_lowercase();
                    basalt_packs
                        .iter()
                        .find(|g| {
                            g.label.eq_ignore_ascii_case(want)
                                || g.entry_file().is_some_and(|f| {
                                    f.path.to_ascii_lowercase().contains(&want_lower)
                                })
                        })
                        .cloned()
                })
                .unwrap_or_else(|| basalt_packs[0].clone());
            let entry = group
                .entry_file()
                .ok_or_else(|| anyhow::anyhow!("{repo}: no Part 1 .basalt file for {}", group.label))?;
            let meta_info = hub.basalt_file_info(repo, &info.sha, &entry.path).await;
            let (arch, context_length, kv, sampling, lazy_bytes, vram_core, experts, has_vision) =
                match meta_info {
                    Ok(bi) => (
                        bi.arch,
                        bi.context_length,
                        bi.kv,
                        bi.sampling,
                        bi.lazy_bytes,
                        bi.vram_core_bytes,
                        bi.experts_bytes,
                        bi.has_vision,
                    ),
                    Err(e) => {
                        tracing::warn!("{repo}: {e:#}");
                        (String::new(), None, None, None, 0, group.size, 0, false)
                    }
                };
            if let Some(ctx) = context_length.filter(|c| *c < MIN_CONTEXT) {
                anyhow::bail!(
                    "{repo} has {}k context, which is too short for coding agents",
                    ctx / 1024
                );
            }
            return Ok(Self {
                repo: repo.to_string(),
                revision: info.sha,
                name: name.map(str::to_string).unwrap_or_else(|| display_name(repo)),
                description: description.to_string(),
                format: ModelFormat::Basalt,
                capability: None,
                active_params: None,
                arch,
                context_length,
                kv_bytes_per_token: kv.map(|k| k.per_token),
                kv_fixed_bytes: kv.map_or(0, |k| k.fixed),
                sampling,
                reasoning_budget: None,
                spec_draft_n_max: None,
                lazy_bytes,
                splash_draft: None,
                gguf_draft: None,
                splash_resident_bytes: 0,
                moeshift_resident_bytes: 0,
                moeshift_experts_bytes: 0,
                basalt_vram_core_bytes: vram_core,
                basalt_experts_bytes: experts,
                basalt_has_vision: has_vision,
                is_moe: experts > 0,
                quant: group,
            });
        }

        // Fall back to resolving as an Apple Silicon MLX safetensors repository.
        let mlx_files = hub.mlx_repo_files(repo, &info.sha).await?;
        if mlx_files.is_empty() {
            anyhow::bail!("{repo} has no 4-bit GGUF files, .basalt packs, or MLX safetensors weights");
        }
        let config_json = hub.fetch_json(repo, &info.sha, "config.json").await?;
        let mlx_cfg = MlxConfig::parse(&config_json, repo)?;
        if mlx_cfg.is_non_chat() {
            anyhow::bail!("{repo} ({}) is not a chat model", mlx_cfg.arch);
        }
        if !mlx_cfg.is_quant_allowed() {
            anyhow::bail!("{repo} uses {}, which is below 4-bit", mlx_cfg.quant_label);
        }
        if let Some(ctx) = mlx_cfg.context_length.filter(|c| *c < MIN_CONTEXT) {
            anyhow::bail!("{repo} has {}k context, which is too short for coding agents", ctx / 1024);
        }
        let size = mlx_files.iter().fold(0u64, |acc, f| acc.saturating_add(f.size));
        Ok(Self {
            repo: repo.to_string(),
            revision: info.sha,
            name: name.map(str::to_string).unwrap_or_else(|| display_name(repo)),
            description: description.to_string(),
            format: ModelFormat::Mlx,
            capability: None,
            active_params: None,
            arch: mlx_cfg.arch,
            context_length: mlx_cfg.context_length,
            kv_bytes_per_token: mlx_cfg.kv.map(|kv| kv.per_token),
            kv_fixed_bytes: mlx_cfg.kv.map_or(0, |kv| kv.fixed),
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
            quant: QuantGroup { label: mlx_cfg.quant_label, files: mlx_files, size },
        })
    }

    /// Resolves a pinned DFlash 2 draft repository for a [`ModelFormat::Splash`] catalog entry.
    pub async fn resolve_splash_draft(hub: &Hub, draft_repo: &str) -> anyhow::Result<SplashDraft> {
        let draft_info = hub.model_info(draft_repo).await?;
        let draft_files = hub.mlx_repo_files(draft_repo, &draft_info.sha).await?;
        if draft_files.is_empty() {
            anyhow::bail!("{draft_repo} has no config.json / .safetensors draft files");
        }
        let draft_size = draft_files
            .iter()
            .fold(0u64, |acc, f| acc.saturating_add(f.size));
        Ok(SplashDraft {
            repo: draft_repo.to_string(),
            revision: draft_info.sha,
            files: draft_files,
            size: draft_size,
        })
    }

    /// Resolves a Splash catalog entry by pairing a target repo (GGUF or MLX) with its pinned
    /// DFlash 2 draft repository.
    pub async fn resolve_splash(
        hub: &Hub,
        repo: &str,
        draft_repo: &str,
        name: Option<&str>,
        description: &str,
    ) -> anyhow::Result<Self> {
        Self::resolve_splash_with_quant(hub, repo, draft_repo, name, description, None).await
    }

    /// Like [`Self::resolve_splash`], optionally selecting a preferred GGUF quant label (e.g. `"Q4_K"`).
    pub async fn resolve_splash_with_quant(
        hub: &Hub,
        repo: &str,
        draft_repo: &str,
        name: Option<&str>,
        description: &str,
        preferred_quant: Option<&str>,
    ) -> anyhow::Result<Self> {
        let mut model = Self::resolve_with_quant(hub, repo, name, description, preferred_quant).await?;
        let draft = Self::resolve_splash_draft(hub, draft_repo).await?;
        model.format = ModelFormat::Splash;
        model.splash_draft = Some(draft);
        Ok(model)
    }
}

/// Picks the GGUF quant label to install from a repository's allowed (`>= 4-bit`) groups:
/// 1. Explicit `preferred_quant` match (case-insensitive)
/// 2. Standard 4-bit preference (`quant::preferred`)
/// 3. For repos that only publish higher-precision GGUFs (e.g. BF16-only releases such as
///    `nvidia/NVIDIA-Nemotron-Labs-Dory2.0-4B-GGUF`), prefer common higher-precision formats
///    (`Q5_K_M`, `Q6_K`, `Q8_0`, `BF16`, `F16`) and finally the smallest allowed group.
fn pick_gguf_quant(groups: &[QuantGroup], preferred_quant: Option<&str>) -> Option<String> {
    if let Some(want) = preferred_quant
        && let Some(found) = groups.iter().find(|g| g.label.eq_ignore_ascii_case(want))
    {
        return Some(found.label.clone());
    }
    if let Some(pref) = quant::preferred(groups.iter().map(|g| g.label.as_str())) {
        return Some(pref.to_string());
    }
    const HIGHER_PRECISION_FALLBACK: &[&str] = &[
        "Q5_K_M", "UD-Q5_K_XL", "Q5_K_S", "Q6_K", "UD-Q6_K_XL", "Q8_0", "BF16", "F16", "F32",
    ];
    for want in HIGHER_PRECISION_FALLBACK {
        if let Some(found) = groups.iter().find(|g| g.label.eq_ignore_ascii_case(want)) {
            return Some(found.label.clone());
        }
    }
    groups
        .iter()
        .min_by_key(|g| g.size)
        .map(|g| g.label.clone())
}

/// Compute buffers grow with the model; half a GiB covers the small ones.
fn compute_overhead(weights: u64) -> u64 {
    (512u64 << 20).saturating_add(weights / 32)
}

/// The largest of [`CONTEXTS`] (capped at the model's own) at which the model fits `budget`.
/// `weights` includes any context-independent cache; `kv_per_token` is the 16-bit size.
pub fn fit(weights: u64, kv_per_token: Option<u64>, model_context: Option<u64>, budget: u64, kv_type: KvType) -> Option<Fit> {
    fit_tiers(weights, kv_per_token, model_context, budget, kv_type, CONTEXTS)
}

pub fn fit_tiers(weights: u64, kv_per_token: Option<u64>, model_context: Option<u64>, budget: u64, kv_type: KvType, tiers: &[u64]) -> Option<Fit> {
    let kv = kv_type.bytes(kv_per_token.unwrap_or(FALLBACK_KV_PER_TOKEN));
    let overhead = compute_overhead(weights);
    let max_context = model_context.unwrap_or(MIN_CONTEXT);
    if max_context < MIN_CONTEXT {
        return None;
    }
    tiers.iter().map(|&c| c.min(max_context)).find_map(|context| {
        let required = weights.checked_add(kv.checked_mul(context)?)?.checked_add(overhead)?;
        (required <= budget).then_some(Fit {
            context,
            required,
            kv_ram_bytes: 0,
            ram_offload_bytes: 0,
            ssd_offload_bytes: 0,
            kv: kv_type,
            kv_in_ram: false,
        })
    })
}

/// `unsloth/Qwen3.5-9B-GGUF` → `Qwen3.5 9B`, `mlx-community/Qwen3-8B-MLX-4bit` → `Qwen3 8B MLX 4bit`.
pub fn display_name(repo: &str) -> String {
    let name = repo.rsplit('/').next().unwrap_or(repo);
    let name = name
        .strip_suffix("-GGUF")
        .or_else(|| name.strip_suffix("-gguf"))
        .or_else(|| name.strip_suffix("-MLX"))
        .or_else(|| name.strip_suffix("-mlx"))
        .or_else(|| name.strip_suffix("-Basalt"))
        .or_else(|| name.strip_suffix("-basalt"))
        .unwrap_or(name);
    name.replace('-', " ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hardware;

    const GIB: u64 = 1 << 30;

    #[test]
    fn picks_the_largest_context_that_fits() {
        // 5 GiB of weights, 32 KiB per token: 64k context needs 2 GiB of cache.
        let fit64 = fit(5 * GIB, Some(32 * 1024), Some(262_144), 10 * GIB, KvType::F16).unwrap();
        assert_eq!(fit64.context, 65_536);
        let fit32 = fit(5 * GIB, Some(32 * 1024), Some(262_144), 7 * GIB, KvType::F16).unwrap();
        assert_eq!(fit32.context, 32_768);
        assert_eq!(fit(5 * GIB, Some(32 * 1024), Some(262_144), 6 * GIB, KvType::F16), None);
    }

    #[test]
    fn an_8_bit_cache_gets_more_context_in_the_same_memory() {
        // 64k context at 17 KiB per token is 1.06 GiB of cache instead of 2.
        let fit = fit(5 * GIB, Some(32 * 1024), Some(262_144), 7 * GIB, KvType::Q8).unwrap();
        assert_eq!((fit.context, fit.kv), (65_536, KvType::Q8));
        assert_eq!(KvType::Q8.bytes(32 * 1024), 17 * 1024);
        assert_eq!(KvType::Q8K4V.bytes(32 * 1024), 13 * 1024);
        assert_eq!(KvType::default(), KvType::Q8);
    }

    #[test]
    fn intermediate_48k_step_and_asymmetric_q8k4v_auto_fallback() {
        // 5 GiB weights + ~0.66 GiB overhead = ~5.66 GiB.
        // At 32 KiB/tok F16: 48k F16 needs 1.5 GiB (7.16 GiB total) — fits in 7.5 GiB!
        let fit48 = fit(5 * GIB, Some(32 * 1024), Some(262_144), 7 * GIB + 512 * (1 << 20), KvType::F16).unwrap();
        assert_eq!(fit48.context, 49_152);

        // Build a synthetic GGUF model that fits 48k at Q8 and 64k at Q8K4V.
        let mut model = Catalog::bundled().models.into_iter().find(|m| !m.format.is_mlx()).unwrap();
        model.quant.size = 5 * GIB;
        model.lazy_bytes = 0;
        model.kv_fixed_bytes = 0;
        model.kv_bytes_per_token = Some(64 * 1024);
        model.context_length = Some(131_072);
        // 64k Q8 needs ~5.66 + 2.125 = 7.785 GiB; 64k Q8K4V needs ~5.66 + 1.625 = 7.285 GiB.
        let tight_budget = 7 * GIB + 512 * (1 << 20);
        let auto_fit = model.fit_with_policy(tight_budget, KvCachePolicy::Auto).unwrap();
        assert_eq!((auto_fit.context, auto_fit.kv), (65_536, KvType::Q8K4V));
        let strict_fit = model.fit_with_policy(tight_budget, KvCachePolicy::AlwaysQ8).unwrap();
        assert_eq!((strict_fit.context, strict_fit.kv), (49_152, KvType::Q8));
    }

    #[test]
    fn estimate_context_distinguishes_memory_model_and_user_cap_limits() {
        let mut model = Catalog::bundled()
            .models
            .into_iter()
            .find(|m| !m.format.is_mlx())
            .unwrap();
        model.quant.size = 10 * GIB;
        model.lazy_bytes = 0;
        model.kv_fixed_bytes = 0;
        model.kv_bytes_per_token = Some(64 * 1024); // ~34 KiB/tok at Q8, ~26 KiB/tok at Q8K4V
        model.context_length = Some(1_048_576); // 1M native capability

        let mut hw = hardware::Hardware {
            total_memory: 64 * GIB,
            model_budget: 14 * GIB, // ~3.2 GiB left for KV -> ~100k-125k tokens (< 1M native)
            ram_budget: 14 * GIB,
            vram_total: None,
            splash_supported: false,
            basalt_supported: false,
            unified_memory: true,
            os: "macos",
            arch: "aarch64",
        };
        let auto_max = FitOptions {
            kv_policy: KvCachePolicy::AlwaysQ8,
            kv_offload: KvOffloadPolicy::GpuOnly,
            context_target: ContextTarget::MaxNative,
        };
        let est_mem = model.estimate_context(&hw, auto_max);
        assert_eq!(est_mem.limiter, ContextLimiter::Memory);
        assert_eq!(est_mem.model_max_tokens, Some(1_048_576));
        assert!(est_mem.effective_tokens.unwrap() < 1_048_576);
        assert!(est_mem.memory_max_tokens >= est_mem.effective_tokens.unwrap());

        // Same model with plenty of memory reaches full 1M native capability.
        hw.model_budget = 60 * GIB;
        hw.ram_budget = 60 * GIB;
        let est_full = model.estimate_context(&hw, auto_max);
        assert_eq!(est_full.limiter, ContextLimiter::ModelCapability);
        assert_eq!(est_full.effective_tokens, Some(1_048_576));

        // With plenty of memory but a 64k user cap, reports UserCap.
        let capped = FitOptions {
            context_target: ContextTarget::Standard64k,
            ..auto_max
        };
        let est_cap = model.estimate_context(&hw, capped);
        assert_eq!(est_cap.limiter, ContextLimiter::UserCap);
        assert_eq!(est_cap.effective_tokens, Some(65_536));

        // When weights exceed budget, reports DoesNotFit.
        hw.model_budget = 8 * GIB;
        hw.ram_budget = 8 * GIB;
        let est_none = model.estimate_context(&hw, auto_max);
        assert_eq!(est_none.limiter, ContextLimiter::DoesNotFit);
        assert_eq!(est_none.effective_tokens, None);
        assert_eq!(est_none.memory_max_tokens, 0);
    }

    #[test]
    fn nemochonk_gguf_downloads_its_mtp_draft_without_counting_it_as_weights() {
        let catalog = Catalog::bundled();
        let model = catalog
            .models
            .iter()
            .find(|m| m.arch == "nemochonk" && m.format == ModelFormat::Gguf)
            .expect("NemoChonk GGUF entry");
        let draft = model.gguf_draft.as_ref().expect("NemoChonk GGUF pins its MTP draft");
        assert_eq!(draft.path, "mtp-NemoChonk-Nano-95B-A7B-Preview-Q8_0.gguf");
        assert_eq!(model.spec_draft_n_max, Some(1));
        assert_eq!(model.total_download_size(), model.quant.size + draft.size);
        assert_eq!(model.quant.size, model.quant.files.iter().map(|f| f.size).sum::<u64>());
        // Splash and MoEShift entries of the same repo run their own drafting.
        assert!(
            catalog
                .models
                .iter()
                .filter(|m| m.arch == "nemochonk" && m.format != ModelFormat::Gguf)
                .all(|m| m.gguf_draft.is_none())
        );
    }

    #[test]
    fn short_context_models_are_not_offered() {
        assert_eq!(fit(GIB, Some(1024), Some(8192), 64 * GIB, KvType::Q8), None);
    }

    #[test]
    fn bundled_catalog_only_holds_4_bit_or_better() {
        let catalog = Catalog::bundled();
        assert!(!catalog.models.is_empty());
        assert!(catalog.models.iter().any(|m| m.format == ModelFormat::Gguf));
        assert!(catalog.models.iter().any(|m| m.format == ModelFormat::Mlx));
        for model in &catalog.models {
            if let Some(draft) = &model.gguf_draft {
                assert_eq!(model.format, ModelFormat::Gguf, "{} has a gguf_draft but is not a GGUF entry", model.repo);
                assert!(quant::is_draft_file(&draft.path), "{} gguf_draft {} is not a draft file", model.repo, draft.path);
                assert!(draft.sha256.is_some() && draft.size > 0, "{} gguf_draft is not pinned", model.repo);
            }
            match model.format {
                ModelFormat::Gguf => {
                    assert!(quant::allowed(&model.quant.label), "{} uses {}", model.repo, model.quant.label);
                    assert!(model.quant.entry_file().is_some(), "{} has no entry file", model.repo);
                }
                ModelFormat::Mlx => {
                    assert!(
                        model.quant.label.starts_with("MLX")
                            && !model.quant.label.contains("2bit")
                            && !model.quant.label.contains("3bit"),
                        "{} uses {}",
                        model.repo,
                        model.quant.label
                    );
                    assert!(
                        model.quant.files.iter().any(|f| f.path.ends_with(".safetensors")),
                        "{} has no safetensors weights",
                        model.repo
                    );
                }
                ModelFormat::Splash => {
                    assert!(
                        model.quant.entry_file().is_some()
                            || model.quant.files.iter().any(|f| f.path.ends_with(".safetensors")),
                        "{} has no target weights",
                        model.repo
                    );
                    let draft = model
                        .splash_draft
                        .as_ref()
                        .unwrap_or_else(|| panic!("{} is missing splash_draft", model.repo));
                    assert_eq!(draft.revision.len(), 40, "{} draft is not pinned to a commit", draft.repo);
                    assert!(
                        draft.files.iter().any(|f| f.path.ends_with(".safetensors")),
                        "{} draft has no safetensors weights",
                        draft.repo
                    );
                }
                ModelFormat::Moeshift => {
                    assert!(quant::allowed(&model.quant.label), "{} uses {}", model.repo, model.quant.label);
                    assert!(model.quant.entry_file().is_some(), "{} has no entry file", model.repo);
                    assert!(model.moeshift_resident_bytes > 0, "{} has no moeshift_resident_bytes", model.repo);
                    assert!(model.moeshift_experts_bytes > 0, "{} has no moeshift_experts_bytes", model.repo);
                }
                ModelFormat::Basalt => {
                    assert!(
                        model.quant.entry_file().is_some_and(|f| crate::basalt::is_basalt_entry_file(&f.path)),
                        "{} has no Part 1 .basalt entry file",
                        model.repo
                    );
                    assert!(
                        model.quant.files.iter().all(|f| crate::basalt::is_basalt_quant_allowed(&f.path)),
                        "{} uses a sub-4-bit Basalt quant",
                        model.repo
                    );
                }
            }
            assert_eq!(model.revision.len(), 40, "{} is not pinned to a commit", model.repo);
        }
    }

    #[test]
    fn offers_leave_out_what_does_not_fit() {
        let catalog = Catalog::bundled();
        let small = Hardware { total_memory: 16 * GIB, vram_total: None, model_budget: 10 * GIB, ram_budget: 12 * GIB, unified_memory: true, splash_supported: false, basalt_supported: false, os: "macos", arch: "aarch64" };
        let offers = catalog.offers(&small);
        assert!(offers.iter().all(|o| o.fit.required <= small.model_budget));
        assert!(offers.len() < catalog.models.len());
        assert_eq!(offers.iter().filter(|o| o.recommended).count(), usize::from(!offers.is_empty()));
        assert!(offers.first().is_none_or(|o| o.recommended));
        assert!(offers.iter().all(|o| !o.model.format.is_splash()));

        // Non-Apple-Silicon machines should never be offered MLX or Splash models.
        let intel = Hardware { os: "macos", arch: "x86_64", splash_supported: true, ..small };
        assert!(catalog.offers(&intel).iter().all(|o| o.model.format == ModelFormat::Gguf));
    }

    #[test]
    fn picks_span_capability_speed_and_memory() {
        let catalog = Catalog::bundled();
        let names = |total: u64| {
            let hardware = Hardware { total_memory: total, vram_total: None, model_budget: hardware::model_budget(total, true, None), ram_budget: hardware::ram_budget(total, true), unified_memory: true, splash_supported: true, basalt_supported: false, os: "macos", arch: "aarch64" };
            Catalog::picks(&catalog.offers(&hardware), total).into_iter().map(|p| (p.role, p.offer.model.name, p.offer.model.format)).collect::<Vec<_>>()
        };
        // On 64 GB, Qwen4 35B-A3B is both the most capable and fast (3B active), so no separate Fast slot is needed.
        assert_eq!(
            names(64 * GIB),
            [
                (Role::MostCapable, "Qwen4 35B-A3B".into(), ModelFormat::Gguf),
                (Role::Light, "Gemma 4 12B".into(), ModelFormat::Gguf),
                (Role::Basic, "Qwen3.5 4B".into(), ModelFormat::Gguf),
                (Role::Mlx, "Qwen4 35B-A3B".into(), ModelFormat::Mlx),
            ]
        );
        // On 32 GB, dense Muse Glimmer 1.5 30B is MostCapable, so Inkling 2 Mini fills the Fast slot.
        assert_eq!(
            names(32 * GIB),
            [
                (Role::MostCapable, "Muse Glimmer 1.5 30B".into(), ModelFormat::Gguf),
                (Role::Fast, "Inkling 2 Mini".into(), ModelFormat::Gguf),
                (Role::Light, "Gemma 4 12B".into(), ModelFormat::Gguf),
                (Role::Basic, "Qwen3.5 4B".into(), ModelFormat::Gguf),
                (Role::Mlx, "Qwen3.6 35B-A3B".into(), ModelFormat::Mlx),
            ]
        );
        // Few models fit, and the most capable is already fast; MLX pick still appears when one fits.
        assert_eq!(
            names(16 * GIB),
            [
                (Role::MostCapable, "Gemma 4 12B".into(), ModelFormat::Gguf),
                (Role::Light, "Qwen3.5 4B".into(), ModelFormat::Gguf),
                (Role::Mlx, "Qwen3.5 9B".into(), ModelFormat::Mlx),
            ]
        );
        assert!(names(4 * GIB).is_empty());
    }

    #[test]
    fn every_curated_model_is_rated() {
        for model in &Catalog::bundled().models {
            assert!(model.capability.is_some_and(|c| (1..=10).contains(&c)), "{} has no capability", model.repo);
            assert!(model.active_params.is_some(), "{} has no active_params", model.repo);
            assert!(model.sampling.is_some(), "{} has no recommended sampling", model.repo);
        }
    }

    #[test]
    fn sampling_leaves_unmentioned_samplers_off() {
        let sampling: Sampling = serde_json::from_str(r#"{ "temperature": 0.15 }"#).unwrap();
        assert_eq!(sampling, Sampling { temperature: 0.15, top_p: 1.0, top_k: 0, min_p: 0.0, presence_penalty: 0.0, repeat_penalty: 1.0 });
        let catalog = Catalog::bundled();
        let inkling = catalog.curated("unsloth/inkling-2-mini-gguf").unwrap();
        assert_eq!(inkling.sampling.map(|s| (s.temperature, s.top_k)), Some((1.0, 0)));
        assert!(inkling.reasoning_budget.is_some());
        assert!(catalog.curated("someone/else-GGUF").is_none());
    }

    #[test]
    fn prompt_cache_holds_one_conversation_and_stays_in_free_memory() {
        let catalog = Catalog::bundled();
        let model = catalog.models.iter().find(|m| m.repo == "unsloth/Qwen3.5-4B-GGUF").unwrap();
        let fit = Fit { context: 32_768, required: 5 * GIB, kv_ram_bytes: 0, ram_offload_bytes: 0, ssd_offload_bytes: 0, kv: KvType::F16, kv_in_ram: false };
        // 40 KiB per token at 32k context, plus room for a short one.
        assert_eq!(model.prompt_cache(&fit, 60 * GIB), (1280 + 256) << 20);
        // 8-bit: 17 + 8 KiB per token.
        assert_eq!(model.prompt_cache(&Fit { kv: KvType::Q8, ..fit }, 60 * GIB), (800 + 256) << 20);
        assert_eq!(model.prompt_cache(&fit, 5 * GIB + (500 << 20)), 500 << 20);
        assert_eq!(model.prompt_cache(&fit, 5 * GIB), 0);
        assert_eq!(model.prompt_cache(&fit, 4 * GIB), 0);
    }

    #[test]
    fn bundled_judge_is_pinned_and_small() {
        let judge = Catalog::bundled().judge.expect("a judge model");
        assert_eq!(judge.revision.len(), 40);
        assert!(judge.quant.entry_file().is_some());
        assert!(judge.judge_required() < 6 * GIB, "{}", judge.judge_required());
    }

    #[test]
    fn lazy_engram_bytes_are_excluded_from_resident_fit() {
        // Simulates Qwen4-35B-A3B UD-Q4_K_M: 22 GiB resident + 11 GiB lazy Engram shard (33 GiB on disk),
        // 25,600 B/tok F16 KV → fits on a 36 GB Mac (27 GiB model budget) at 32k/64k when lazy_bytes is set.
        let mut model = CatalogModel {
            repo: "unsloth/Qwen4-35B-A3B-GGUF".into(),
            name: "Qwen4 35B-A3B".into(),
            description: String::new(),
            format: ModelFormat::Gguf,
            revision: "0".repeat(40),
            arch: "qwen4exp".into(),
            context_length: Some(1_048_576),
            kv_bytes_per_token: Some(25_600),
            kv_fixed_bytes: 0,
            quant: QuantGroup { label: "UD-Q4_K_M".into(), size: 33 * GIB, files: Vec::new() },
            lazy_bytes: 0,
            splash_draft: None,
            gguf_draft: None,
            splash_resident_bytes: 0,
            moeshift_resident_bytes: 0,
            moeshift_experts_bytes: 0,
            basalt_vram_core_bytes: 0,
            basalt_experts_bytes: 0,
            basalt_has_vision: false,
            is_moe: true,
            capability: Some(10),
            active_params: Some(3.0),
            sampling: None,
            reasoning_budget: None,
            spec_draft_n_max: None,
        };
        let budget_36gb = hardware::model_budget(36 * GIB, true, None);
        assert!(model.fit(budget_36gb).is_none(), "33 GiB resident cannot fit in 36 GB Mac");
        model.lazy_bytes = 11 * GIB;
        let fit = model.fit(budget_36gb).expect("22 GiB resident + 11 GiB lazy Engram fits in 36 GB Mac");
        assert!(fit.context >= 32_768);
        assert!(fit.required <= budget_36gb);
    }

    #[test]
    fn discrete_vram_with_64gb_ram_runs_qwen4_35b_up_to_1m_with_hybrid_or_kv_in_ram() {
        let catalog = Catalog::bundled();
        let qwen4 = catalog
            .models
            .iter()
            .find(|m| m.repo == "unsloth/Qwen4-35B-A3B-GGUF")
            .expect("Qwen4 35B-A3B in catalog");

        // On 24 GB VRAM + 64 GB RAM, UD-Q4_K_XL (23.37 GiB weights + ~1.17 GiB scratch) exceeds
        // the 23.5 GiB VRAM budget for GPU-only, so Auto falls back to hybrid MoE expert offload.
        let pc_24 = Hardware::discrete_pc(24 * GIB, 64 * GIB);
        let gpu_only_24 = qwen4.fit_for_hardware(&pc_24, FitOptions {
            kv_offload: KvOffloadPolicy::GpuOnly,
            ..FitOptions::default()
        });
        assert!(gpu_only_24.is_none());

        let hybrid_64k = qwen4
            .fit_for_hardware(
                &pc_24,
                FitOptions {
                    context_target: ContextTarget::Standard64k,
                    ..FitOptions::default()
                },
            )
            .expect("Qwen4 UD-Q4_K_XL fits 24 GB VRAM + 64 GB RAM at 64k via hybrid MoE offload");
        assert!(hybrid_64k.ram_offload_bytes > 0);
        assert_eq!(hybrid_64k.context, 65_536);
        assert_eq!(hybrid_64k.kv, KvType::Q8);
        assert!(hybrid_64k.required <= pc_24.model_budget);

        // On 32 GB VRAM + 64 GB RAM (e.g. RTX 5090), weights + scratch fit in VRAM, but 1M Q8 KV
        // (~13.28 GiB) does not fit in the remaining ~7 GiB VRAM, so Auto offloads KV to 64 GB RAM.
        let pc_32 = Hardware::discrete_pc(32 * GIB, 64 * GIB);
        let gpu_only_32 = qwen4
            .fit_for_hardware(&pc_32, FitOptions::default())
            .filter(|f| !f.kv_in_ram);
        let gpu_only_32_strict = qwen4
            .fit_for_hardware(
                &pc_32,
                FitOptions {
                    kv_offload: KvOffloadPolicy::GpuOnly,
                    ..FitOptions::default()
                },
            )
            .expect("Qwen4 UD-Q4_K_XL fits 32 GB VRAM at reduced context without KV offload");
        assert!(gpu_only_32_strict.context < 1_048_576);
        assert!(gpu_only_32.is_none());

        let prefer_ram_64k = qwen4
            .fit_for_hardware(
                &pc_32,
                FitOptions {
                    kv_offload: KvOffloadPolicy::PreferRam,
                    context_target: ContextTarget::Standard64k,
                    ..FitOptions::default()
                },
            )
            .expect("Qwen4 fits 32 GB VRAM + 64 GB RAM at 64k with KV in RAM");
        assert!(prefer_ram_64k.kv_in_ram);
        assert_eq!(prefer_ram_64k.context, 65_536);
        assert_eq!(prefer_ram_64k.kv, KvType::Q8);
        assert!(prefer_ram_64k.required <= pc_32.model_budget);
        assert!(prefer_ram_64k.kv_ram_bytes > 0 && prefer_ram_64k.kv_ram_bytes < GIB);

        let auto_1m = qwen4
            .fit_for_hardware(&pc_32, FitOptions::default())
            .expect("Qwen4 fits 32 GB VRAM + 64 GB RAM at 1M by default with KV in RAM");
        assert!(auto_1m.kv_in_ram);
        assert_eq!(auto_1m.context, 1_048_576);
        assert_eq!(auto_1m.kv, KvType::Q8);
        assert!(auto_1m.required <= pc_32.model_budget);
        // 1M Q8 KV is ~13.28 GiB, leaving >45 GiB of DDR5 for the 10.73 GiB Engram + prompt cache.
        assert!(auto_1m.kv_ram_bytes > 13 * GIB && auto_1m.kv_ram_bytes < 14 * GIB);
        assert!(pc_32.ram_budget.saturating_sub(auto_1m.kv_ram_bytes) > qwen4.lazy_bytes);

        // Smaller models that fit target context in 24 GB VRAM keep KV on GPU (no unnecessary offload).
        let qwen9b = catalog
            .models
            .iter()
            .find(|m| m.repo == "unsloth/Qwen3.5-9B-GGUF")
            .expect("Qwen3.5 9B in catalog");
        let small_fit = qwen9b.fit_for_hardware(&pc_24, FitOptions::default()).unwrap();
        assert!(!small_fit.kv_in_ram);
        assert_eq!(small_fit.kv_ram_bytes, 0);
        assert_eq!(small_fit.context, 262_144);

        // Apple Silicon unified memory never auto-offloads KV to CPU RAM.
        let mac64 = Hardware {
            total_memory: 64 * GIB,
            vram_total: None,
            model_budget: hardware::model_budget(64 * GIB, true, None),
            ram_budget: hardware::ram_budget(64 * GIB, true),
            unified_memory: true,
            splash_supported: false,
            basalt_supported: false,
            os: "macos",
            arch: "aarch64",
        };
        let mac_1m = qwen4
            .fit_for_hardware(&mac64, FitOptions {
                context_target: ContextTarget::MaxNative,
                ..FitOptions::default()
            })
            .unwrap();
        assert!(!mac_1m.kv_in_ram);
        assert_eq!(mac_1m.context, 1_048_576);

        // Even if a persisted setting had `PreferRam`, Apple Silicon unified memory never offloads KV.
        let mac_prefer_ram = qwen4
            .fit_for_hardware(&mac64, FitOptions {
                kv_offload: KvOffloadPolicy::PreferRam,
                context_target: ContextTarget::MaxNative,
                ..FitOptions::default()
            })
            .unwrap();
        assert!(!mac_prefer_ram.kv_in_ram);
        assert_eq!(mac_prefer_ram.context, 1_048_576);

        assert_eq!(format_context(1_048_576), "1M");
        assert_eq!(format_context(524_288), "512k");
        assert_eq!(format_context(65_536), "64k");
    }

    #[test]
    fn names() {
        assert_eq!(display_name("unsloth/Qwen3.5-9B-GGUF"), "Qwen3.5 9B");
        assert_eq!(display_name("mlx-community/Qwen3-8B-MLX-4bit"), "Qwen3 8B MLX 4bit");
    }

    #[test]
    fn groups_model_variants_with_gguf_default_and_gates_splash() {
        let catalog = Catalog::bundled();
        let mac64_m3 = Hardware {
            total_memory: 64 * GIB,
            vram_total: None,
            model_budget: hardware::model_budget(64 * GIB, true, None),
            ram_budget: hardware::ram_budget(64 * GIB, true),
            unified_memory: true,
            splash_supported: true,
            basalt_supported: false,
            os: "macos",
            arch: "aarch64",
        };
        let offers_m3 = catalog.offers(&mac64_m3);
        let groups_m3 = Catalog::group_offers(&offers_m3);
        let qwen4 = groups_m3
            .iter()
            .find(|g| g.name == "Qwen4 35B-A3B")
            .expect("Qwen4 35B-A3B group");
        let formats: Vec<ModelFormat> = qwen4.variants.iter().map(|v| v.model.format).collect();
        assert_eq!(
            formats,
            vec![ModelFormat::Gguf, ModelFormat::Mlx, ModelFormat::Splash, ModelFormat::Moeshift]
        );
        assert_eq!(qwen4.default_variant().model.format, ModelFormat::Gguf);

        // Pre-M3 / pre-macOS 26.4 Macs never see Splash variants, but still see MoEShift.
        let mac64_m2 = Hardware { splash_supported: false, ..mac64_m3 };
        let offers_m2 = catalog.offers(&mac64_m2);
        let groups_m2 = Catalog::group_offers(&offers_m2);
        let qwen4_m2 = groups_m2
            .iter()
            .find(|g| g.name == "Qwen4 35B-A3B")
            .expect("Qwen4 35B-A3B group on M2");
        let formats_m2: Vec<ModelFormat> = qwen4_m2.variants.iter().map(|v| v.model.format).collect();
        assert_eq!(formats_m2, vec![ModelFormat::Gguf, ModelFormat::Mlx, ModelFormat::Moeshift]);

        // 16 GB and 24 GB Apple Silicon Macs can now run Qwen4 35B-A3B via MoEShift SSD streaming.
        for total in [16 * GIB, 24 * GIB] {
            let mac = Hardware {
                total_memory: total,
                vram_total: None,
                model_budget: hardware::model_budget(total, true, None),
                ram_budget: hardware::ram_budget(total, true),
                unified_memory: true,
                splash_supported: false,
                basalt_supported: false,
                os: "macos",
                arch: "aarch64",
            };
            let offers = catalog.offers(&mac);
            let qwen4_moeshift = offers
                .iter()
                .find(|o| o.model.name == "Qwen4 35B-A3B" && o.model.format == ModelFormat::Moeshift)
                .unwrap_or_else(|| panic!("expected Qwen4 35B-A3B MoEShift offer on {} GiB Mac", total / GIB));
            assert!(qwen4_moeshift.fit.context >= 65_536);
            assert!(qwen4_moeshift.fit.required <= mac.model_budget);

            let nemochonk_moeshift = offers
                .iter()
                .find(|o| o.model.name == "NemoChonk Nano 95B-A7B" && o.model.format == ModelFormat::Moeshift)
                .unwrap_or_else(|| panic!("expected NemoChonk Nano 95B-A7B MoEShift offer on {} GiB Mac", total / GIB));
            assert!(nemochonk_moeshift.fit.context >= 65_536);
            assert!(nemochonk_moeshift.fit.required <= mac.model_budget);
        }

        // 96 GB Apple Silicon Macs (M3+ / macOS 26.4+) see GGUF, Splash, and MoEShift grouped under NemoChonk.
        let mac96 = Hardware {
            total_memory: 96 * GIB,
            vram_total: None,
            model_budget: hardware::model_budget(96 * GIB, true, None),
            ram_budget: hardware::ram_budget(96 * GIB, true),
            unified_memory: true,
            splash_supported: true,
            basalt_supported: false,
            os: "macos",
            arch: "aarch64",
        };
        let offers96 = catalog.offers(&mac96);
        let groups96 = Catalog::group_offers(&offers96);
        let nemochonk96 = groups96
            .iter()
            .find(|g| g.name == "NemoChonk Nano 95B-A7B")
            .expect("NemoChonk Nano 95B-A7B group on 96 GiB Mac");
        let formats96: Vec<ModelFormat> = nemochonk96.variants.iter().map(|v| v.model.format).collect();
        assert_eq!(formats96, vec![ModelFormat::Gguf, ModelFormat::Splash, ModelFormat::Moeshift]);
        let nemo_splash_96 = nemochonk96
            .variants
            .iter()
            .find(|v| v.model.format == ModelFormat::Splash)
            .expect("NemoChonk Splash on 96 GB Mac");
        assert_eq!(nemo_splash_96.fit.ssd_offload_bytes, 0, "96 GB Mac keeps full NemoChonk Splash weights in RAM");
        assert!(nemo_splash_96.fast, "all-RAM NemoChonk Splash should be marked fast");

        // 36 GB, 48 GB, and 64 GB M3+ Macs offer NemoChonk Splash via Splash 1.9.3+ SSD expert streaming,
        // while 32 GB Macs leave it out (using MoEShift instead) to avoid thrashing.
        let mac32 = Hardware {
            total_memory: 32 * GIB,
            vram_total: None,
            model_budget: hardware::model_budget(32 * GIB, true, None),
            ram_budget: hardware::ram_budget(32 * GIB, true),
            unified_memory: true,
            splash_supported: true,
            basalt_supported: false,
            os: "macos",
            arch: "aarch64",
        };
        assert!(
            !catalog
                .offers(&mac32)
                .iter()
                .any(|o| o.model.name == "NemoChonk Nano 95B-A7B" && o.model.format == ModelFormat::Splash),
            "32 GB Mac should not offer 4-bit NemoChonk Splash"
        );
        for total_gb in [36u64, 48, 64] {
            let mac = Hardware {
                total_memory: total_gb * GIB,
                vram_total: None,
                model_budget: hardware::model_budget(total_gb * GIB, true, None),
                ram_budget: hardware::ram_budget(total_gb * GIB, true),
                unified_memory: true,
                splash_supported: true,
                basalt_supported: false,
                os: "macos",
                arch: "aarch64",
            };
            let offer = catalog
                .offers(&mac)
                .into_iter()
                .find(|o| o.model.name == "NemoChonk Nano 95B-A7B" && o.model.format == ModelFormat::Splash)
                .unwrap_or_else(|| panic!("expected NemoChonk Splash SSD-streamed offer on {total_gb} GB Mac"));
            assert!(offer.fit.context >= 65_536, "{total_gb} GB ctx {}", offer.fit.context);
            assert!(offer.fit.required <= mac.model_budget);
            assert!(offer.fit.ssd_offload_bytes > 0, "{total_gb} GB should stream overflow experts from SSD");
            assert!(!offer.fast, "SSD-streamed Splash offer should not be marked all-RAM fast");
        }
    }

    #[test]
    fn basalt_hybrid_vram_and_ram_offload_fits_large_moes_on_blackwell() {
        // Mistral 5 Nano 95B: ~9.5 GiB dense core in VRAM + ~46.2 GiB routed experts spilling to RAM.
        let mistral_basalt = CatalogModel {
            repo: "jesdga/Mistral-5-Nano-Basalt".into(),
            revision: "0".repeat(40),
            name: "NemoChonk Nano 95B-A7B".into(),
            description: String::new(),
            format: ModelFormat::Basalt,
            capability: Some(10),
            active_params: Some(6.7),
            arch: "nemochonk".into(),
            context_length: Some(1_048_576),
            kv_bytes_per_token: Some(16_384),
            kv_fixed_bytes: 0,
            sampling: None,
            reasoning_budget: None,
            spec_draft_n_max: None,
            lazy_bytes: 0,
            splash_draft: None,
            gguf_draft: None,
            splash_resident_bytes: 0,
            moeshift_resident_bytes: 0,
            moeshift_experts_bytes: 0,
            basalt_vram_core_bytes: 9_554_886_656,
            basalt_experts_bytes: 49_627_004_928,
            basalt_has_vision: false,
            is_moe: true,
            quant: QuantGroup {
                label: "MXFP4".into(),
                files: Vec::new(),
                size: 59_214_119_810,
            },
        };

        // 16 GB RTX 5070 Ti + 64 GB RAM: fits with experts spilling to host RAM!
        let rtx5070ti = Hardware::blackwell_pc(16 * GIB, 64 * GIB);
        let fit = mistral_basalt
            .fit_for_hardware(
                &rtx5070ti,
                FitOptions {
                    context_target: ContextTarget::Extended128k,
                    ..FitOptions::default()
                },
            )
            .expect("Mistral 5 Nano Basalt fits 16 GB Blackwell + 64 GB RAM");
        assert!(fit.context >= 65_536);
        assert!(fit.required <= rtx5070ti.model_budget);
        assert!(fit.ram_offload_bytes > 40 * GIB);
        assert!(fit.ram_offload_bytes <= rtx5070ti.ram_budget);
        assert_eq!(fit.ssd_offload_bytes, 0, "64 GB RAM holds every overflow expert");

        // 16 GB RTX 5070 Ti + only 32 GB RAM: the overflow experts (~42 GiB) exceed the RAM budget,
        // so RAM fills up and the rest stay in the pack file for Basalt's file tier.
        let low_ram = Hardware::blackwell_pc(16 * GIB, 32 * GIB);
        let disk_fit = mistral_basalt
            .fit_for_hardware(&low_ram, FitOptions::default())
            .expect("Mistral 5 Nano Basalt reads overflow experts from the file on 32 GB RAM");
        assert_eq!(disk_fit.ram_offload_bytes, low_ram.ram_budget);
        assert!(disk_fit.ssd_offload_bytes > 0);
        assert!(disk_fit.ssd_offload_bytes as f64 <= 49_627_004_928.0 * BASALT_MAX_DISK_EXPERT_SHARE);
        assert!(disk_fit.required <= low_ram.model_budget);

        // 16 GB RAM would leave more than half the experts on disk: not offered.
        let tiny_ram = Hardware::blackwell_pc(16 * GIB, 16 * GIB);
        assert!(mistral_basalt.fit_for_hardware(&tiny_ram, FitOptions::default()).is_none());

        // 8 GB Blackwell GPU: 9.55 GiB dense core doesn't even fit VRAM.
        let low_vram = Hardware::blackwell_pc(8 * GIB, 128 * GIB);
        assert!(mistral_basalt.fit_for_hardware(&low_vram, FitOptions::default()).is_none());

        // Bundled catalog offers Basalt variants only on Blackwell GPUs, never on pre-Blackwell GPUs.
        let catalog = Catalog::bundled();
        let bw16 = Hardware::blackwell_pc(16 * GIB, 64 * GIB);
        let bw_offers = catalog.offers(&bw16);
        assert!(
            bw_offers.iter().any(|o| o.model.name == "Qwen4 35B-A3B" && o.model.format == ModelFormat::Basalt),
            "expected Qwen4 35B-A3B Basalt on 16 GB Blackwell + 64 GB RAM"
        );
        assert!(
            bw_offers.iter().any(|o| o.model.name == "NemoChonk Nano 95B-A7B" && o.model.format == ModelFormat::Basalt),
            "expected NemoChonk Nano 95B-A7B Basalt on 16 GB Blackwell + 64 GB RAM"
        );
        let non_bw = Hardware::discrete_pc(24 * GIB, 64 * GIB);
        assert!(catalog.offers(&non_bw).iter().all(|o| !o.model.format.is_basalt()));
    }

    #[test]
    fn gguf_hybrid_vram_and_ram_offload_fits_large_moes_on_discrete_gpus() {
        let catalog = Catalog::bundled();
        let nemochonk = catalog
            .models
            .iter()
            .find(|m| m.name == "NemoChonk Nano 95B-A7B" && m.format == ModelFormat::Gguf)
            .expect("NemoChonk GGUF in catalog");
        assert!(nemochonk.is_moe_model());

        // RTX 4090 (24 GB VRAM) + 64 GB DDR5 RAM: fits NemoChonk 95B-A7B via hybrid VRAM + RAM offload.
        let rtx4090 = Hardware::discrete_pc(24 * GIB, 64 * GIB);
        let fit = nemochonk
            .fit_for_hardware(&rtx4090, FitOptions::default())
            .expect("NemoChonk GGUF fits 24 GB VRAM + 64 GB RAM with hybrid MoE offload");
        assert!(fit.context >= 65_536);
        assert!(fit.required <= rtx4090.model_budget);
        assert!(fit.ram_offload_bytes > 25 * GIB, "expected >25 GiB overflow experts in RAM, got {}", fit.ram_offload_bytes);
        assert!(fit.ram_offload_bytes <= rtx4090.ram_budget);
        assert!(!fit.kv_in_ram);

        // Strict GPU-only policy refuses hybrid RAM expert offloading.
        assert!(nemochonk
            .fit_for_hardware(
                &rtx4090,
                FitOptions {
                    kv_offload: KvOffloadPolicy::GpuOnly,
                    ..FitOptions::default()
                },
            )
            .is_none());

        // Dense 30B model (Muse Glimmer 1.5) is NOT MoE and does not silently spill to RAM on a 12 GB GPU.
        let glimmer = catalog
            .models
            .iter()
            .find(|m| m.name == "Muse Glimmer 1.5 30B" && m.format == ModelFormat::Gguf)
            .expect("Muse Glimmer 1.5 GGUF in catalog");
        assert!(!glimmer.is_moe_model());
        let rtx12 = Hardware::discrete_pc(12 * GIB, 64 * GIB);
        assert!(glimmer.fit_for_hardware(&rtx12, FitOptions::default()).is_none());

        // Hybrid RAM-offloaded GGUF offers are not marked `fast`, and recommended prefers all-VRAM.
        let offers = catalog.offers(&rtx4090);
        let nemo_offer = offers
            .iter()
            .find(|o| o.model.name == "NemoChonk Nano 95B-A7B" && o.model.format == ModelFormat::Gguf)
            .expect("NemoChonk GGUF offer on RTX 4090 + 64 GB RAM");
        assert!(!nemo_offer.fast);
        assert!(nemo_offer.fit.ram_offload_bytes > 0);
        let rec = offers.iter().find(|o| o.recommended).expect("recommended offer");
        assert_eq!(rec.fit.ram_offload_bytes, 0, "recommended should prefer all-VRAM over RAM offload");

        // Monotonicity check: NemoChonk must not hit a non-monotonic VRAM dead zone between
        // hybrid RAM offload and full-GPU fit.
        for vram_gb in [48u64, 50, 51, 52, 53, 54, 56] {
            let hw = Hardware::discrete_pc(vram_gb * GIB, 64 * GIB);
            assert!(
                nemochonk.fit_for_hardware(&hw, FitOptions::default()).is_some(),
                "NemoChonk GGUF should fit monotonically at {vram_gb} GiB VRAM"
            );
        }

        // Basalt models must NOT fit on non-Blackwell hardware.
        let basalt_model = catalog
            .models
            .iter()
            .find(|m| m.format == ModelFormat::Basalt)
            .expect("Basalt model in catalog");
        assert!(basalt_model.fit_for_hardware(&rtx4090, FitOptions::default()).is_none());

        // Hybrid RAM-offloaded models (e.g. 59 GiB VRAM+RAM) must never be picked as Light/Basic.
        let bw16 = Hardware::blackwell_pc(16 * GIB, 64 * GIB);
        let bw_offers = catalog.offers(&bw16);
        let picks = Catalog::picks(&bw_offers, bw16.total_memory);
        for pick in &picks {
            if matches!(pick.role, Role::Light | Role::Basic) {
                assert_eq!(
                    pick.offer.fit.ram_offload_bytes, 0,
                    "{:?} pick {} should not be a large RAM-offloaded MoE",
                    pick.role, pick.offer.model.name
                );
            }
        }
    }

    #[test]
    fn splash_and_basalt_4bit_kv_step_down_unlocks_more_context_while_keeping_q8_when_it_fits() {
        let catalog = Catalog::bundled();

        // Splash Muse Glimmer 1.5 30B (Meta INT4-Q4_K + packed INT4 draft) is in the catalog with 1M context.
        let muse_splash = catalog
            .models
            .iter()
            .find(|m| m.name == "Muse Glimmer 1.5 30B" && m.format == ModelFormat::Splash)
            .expect("Muse Glimmer 1.5 30B Splash in catalog");
        assert_eq!(muse_splash.context_length, Some(1_048_576));
        assert!(muse_splash.splash_draft.is_some());

        // Under Q4 (`q4_gs32_zpf16`), Muse Glimmer keeps sliding-window fixed layers at BF16 while
        // compressing its 13 full-attention layers to 4-bit (~10/32 of F16).
        assert_eq!(
            muse_splash.effective_fixed_kv_bytes(KvType::Q4),
            muse_splash.kv_fixed_bytes
        );

        // On a 36 GB M3+ Mac (~24 GiB model budget), pure 8-bit KV fits 512k while Auto steps
        // Muse Glimmer Splash down to 4-bit KV (`q4_gs32_zpf16`) to unlock the full 1M context.
        let mac36_m3 = Hardware {
            total_memory: 36 * GIB,
            vram_total: None,
            model_budget: hardware::model_budget(36 * GIB, true, None),
            ram_budget: hardware::ram_budget(36 * GIB, true),
            unified_memory: true,
            splash_supported: true,
            basalt_supported: false,
            os: "macos",
            arch: "aarch64",
        };
        let auto_fit = muse_splash
            .fit_for_hardware(&mac36_m3, FitOptions::default())
            .expect("Muse Glimmer Splash fits 36 GB M3+");
        let q8_fit = muse_splash
            .fit_for_hardware(
                &mac36_m3,
                FitOptions {
                    kv_policy: KvCachePolicy::AlwaysQ8,
                    ..FitOptions::default()
                },
            )
            .expect("Muse Glimmer Splash fits 36 GB M3+ at Q8");
        assert_eq!(auto_fit.kv, KvType::Q4);
        assert_eq!(auto_fit.context, 1_048_576);
        assert!(auto_fit.context > q8_fit.context);

        // On a roomy 64 GB M3+ Mac where 1M fits at 8-bit, Auto keeps Q8 instead of dropping to Q4.
        let mac64_m3 = Hardware {
            total_memory: 64 * GIB,
            vram_total: None,
            model_budget: hardware::model_budget(64 * GIB, true, None),
            ram_budget: hardware::ram_budget(64 * GIB, true),
            unified_memory: true,
            splash_supported: true,
            basalt_supported: false,
            os: "macos",
            arch: "aarch64",
        };
        let roomy_fit = muse_splash
            .fit_for_hardware(&mac64_m3, FitOptions::default())
            .expect("Muse Glimmer Splash fits 64 GB M3+");
        assert_eq!(roomy_fit.context, 1_048_576);
        assert_eq!(roomy_fit.kv, KvType::Q8);

        // Basalt Muse Glimmer 1.5 30B (NVFP4) is in the catalog and steps down to 4-bit (`nvfp4`)
        // on a 24 GB Blackwell GPU when needed to unlock larger context.
        let muse_basalt = catalog
            .models
            .iter()
            .find(|m| m.name == "Muse Glimmer 1.5 30B" && m.format == ModelFormat::Basalt)
            .expect("Muse Glimmer 1.5 30B Basalt in catalog");
        assert_eq!(muse_basalt.context_length, Some(1_048_576));
        let bw24 = Hardware::blackwell_pc(24 * GIB, 64 * GIB);
        let bw_auto = muse_basalt
            .fit_for_hardware(&bw24, FitOptions::default())
            .expect("Muse Glimmer Basalt fits 24 GB Blackwell");
        let bw_q8 = muse_basalt
            .fit_for_hardware(
                &bw24,
                FitOptions {
                    kv_policy: KvCachePolicy::AlwaysQ8,
                    ..FitOptions::default()
                },
            )
            .expect("Muse Glimmer Basalt fits 24 GB Blackwell at Q8");
        assert_eq!(bw_auto.kv, KvType::Q4);
        assert!(bw_auto.context > bw_q8.context);
    }

    #[test]
    fn pick_gguf_quant_falls_back_to_bf16_for_bf16_only_repos() {
        let bf16_only = vec![QuantGroup {
            label: "BF16".into(),
            files: vec![crate::hub::RemoteFile {
                path: "NVIDIA-Nemotron-Labs-Dory2.0-4B-BF16.gguf".into(),
                size: 8_600_000_000,
                sha256: None,
            }],
            size: 8_600_000_000,
        }];
        assert_eq!(pick_gguf_quant(&bf16_only, None).as_deref(), Some("BF16"));

        let mixed = vec![
            bf16_only[0].clone(),
            QuantGroup {
                label: "Q4_K_M".into(),
                files: vec![],
                size: 2_500_000_000,
            },
        ];
        assert_eq!(pick_gguf_quant(&mixed, None).as_deref(), Some("Q4_K_M"));
        assert_eq!(pick_gguf_quant(&mixed, Some("BF16")).as_deref(), Some("BF16"));
    }
}
