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

/// Contexts we try, largest first. Our built-in harness uses under 1k tokens for its system
/// prompt and tools, leaving nearly the entire window for code and conversation history, while
/// external harnesses connected over the local API (like OpenCode) also need at least 32k.
/// Including an intermediate 48k step avoids dropping straight from 64k to 32k when a model
/// barely misses 64k on memory-constrained Macs.
pub const CONTEXTS: &[u64] = &[65_536, 49_152, 32_768];
pub const MIN_CONTEXT: u64 = 32_768;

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
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ModelFormat {
    #[default]
    Gguf,
    Mlx,
}

impl ModelFormat {
    pub fn label(self) -> &'static str {
        match self {
            Self::Gguf => "GGUF",
            Self::Mlx => "MLX",
        }
    }

    pub fn is_mlx(self) -> bool {
        matches!(self, Self::Mlx)
    }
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
    /// Bytes of lookup-only embedding tables (such as Qwen4's `per_layer_token_embd.weight` Engram)
    /// that llama.cpp streams lazily from SSD when memory is tight instead of pinning in GPU memory.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub lazy_bytes: u64,
    pub quant: QuantGroup,
}

fn is_zero(v: &u64) -> bool {
    *v == 0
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

/// How llama-server stores the KV cache.
/// - `Q8`: 8-bit (`q8_0` for K and V: 32 values in 34 bytes = 17/32 of F16). Default balance of
///   precision and memory.
/// - `Q8K4V`: asymmetric 8-bit Keys + 4-bit Values (`q8_0` K, `q4_0` V: (34 + 18) / 128 = 13/32 of
///   F16). Keeps attention-score accuracy close to pure 8-bit while cutting KV cache RAM ~25% when
///   a model barely misses 64k on a memory-constrained Mac.
/// - `F16`: unquantized 16-bit fallback for architectures that reject quantized KV caches.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum KvType {
    #[default]
    Q8,
    Q8K4V,
    F16,
}

impl KvType {
    /// What `f16` bytes of cache take in this type.
    pub fn bytes(self, f16: u64) -> u64 {
        match self {
            Self::Q8 => ((u128::from(f16) * 17) / 32).min(u128::from(u64::MAX)) as u64,
            Self::Q8K4V => ((u128::from(f16) * 13) / 32).min(u128::from(u64::MAX)) as u64,
            Self::F16 => f16,
        }
    }

    /// llama-server's name for `--cache-type-k`.
    pub fn llama_k_name(self) -> &'static str {
        match self {
            Self::Q8 | Self::Q8K4V => "q8_0",
            Self::F16 => "f16",
        }
    }

    /// llama-server's name for `--cache-type-v`.
    pub fn llama_v_name(self) -> &'static str {
        match self {
            Self::Q8 => "q8_0",
            Self::Q8K4V => "q4_0",
            Self::F16 => "f16",
        }
    }

    /// Short human-readable label for UI indicators.
    pub fn short_label(self) -> &'static str {
        match self {
            Self::Q8 => "8-bit",
            Self::Q8K4V => "8/4-bit",
            Self::F16 => "16-bit",
        }
    }

    /// Next safer (higher-precision) KV type when a runtime rejects the current quantization.
    pub fn safer_fallback(self) -> Option<Self> {
        match self {
            Self::Q8K4V => Some(Self::Q8),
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
    /// (`K=q8_0 / V=q4_0`) only when needed to reach 64k context (or fit at all) on GGUF models.
    #[default]
    Auto,
    /// Never drop below 8-bit (`q8_0`); prefer a shorter context (48k/32k) over 4-bit Values.
    AlwaysQ8,
}

/// How a model would run here.
#[derive(Debug, Clone, Copy, Serialize, PartialEq)]
pub struct Fit {
    pub context: u64,
    /// Weights, KV cache at `context` and runtime buffers.
    pub required: u64,
    pub kv: KvType,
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

impl Catalog {
    pub fn bundled() -> Self {
        serde_json::from_str(BUNDLED).expect("bundled catalog is valid")
    }

    /// The curated entry for `repo`, in any quant, for how to run it (sampling, reasoning
    /// budget). Looked up here rather than in a model's manifest, so models installed earlier or
    /// found in other apps get current values.
    pub fn curated(&self, repo: &str) -> Option<&CatalogModel> {
        self.models.iter().find(|m| m.repo.eq_ignore_ascii_case(repo))
    }

    /// The models that fit `hardware` under [`KvCachePolicy::Auto`]: the recommended one, then the
    /// rest largest first. Models that don't fit (or MLX models on non-Apple-Silicon hardware) are
    /// left out.
    pub fn offers(&self, hardware: &Hardware) -> Vec<Offer> {
        self.offers_with_policy(hardware, KvCachePolicy::Auto)
    }

    /// The models that fit `hardware` under `policy`.
    pub fn offers_with_policy(&self, hardware: &Hardware, policy: KvCachePolicy) -> Vec<Offer> {
        let apple_silicon = hardware.os == "macos" && hardware.arch == "aarch64";
        let mut offers: Vec<Offer> = self
            .models
            .iter()
            .filter(|model| !model.format.is_mlx() || apple_silicon)
            .filter_map(|model| {
                let fit = model.fit_with_policy(hardware.model_budget, policy)?;
                Some(Offer { model: model.clone(), fit, recommended: false, fast: model.fast() })
            })
            .collect();
        offers.sort_by_key(|offer| std::cmp::Reverse(offer.model.quant.size));
        // A model squeezed down to the smallest context leaves no headroom: suggest the
        // largest one that gets the full context, if any does.
        let full = CONTEXTS[0];
        let pick = offers.iter().position(|o| o.fit.context >= full || o.model.context_length.is_some_and(|c| c <= o.fit.context));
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
        let has_gguf = offers.iter().any(|o| !o.model.format.is_mlx());
        let has_mlx = offers.iter().any(|o| o.model.format.is_mlx());
        let primary_pool: Vec<&Offer> = if has_gguf && has_mlx {
            offers.iter().filter(|o| !o.model.format.is_mlx()).collect()
        } else {
            offers.iter().collect()
        };

        let mut picks: Vec<Pick> = Vec::new();
        let unpicked = |picks: &[Pick], o: &Offer| picks.iter().all(|p| p.offer.model.repo != o.model.repo);

        let Some(top) = best(&mut primary_pool.iter().copied()) else { return picks };
        let top_fast = top.fast;
        let top_required = top.fit.required;
        picks.push(Pick { role: Role::MostCapable, offer: top });
        if !top_fast
            && let Some(offer) = best(&mut primary_pool.iter().copied().filter(|o| o.fast && unpicked(&picks, o)))
        {
            picks.push(Pick { role: Role::Fast, offer });
        }
        let light = |o: &&Offer| o.fit.required <= (total_memory / LIGHT_SHARE).min(LIGHT_MAX) && o.fit.required < top_required;
        if let Some(offer) = best(&mut primary_pool.iter().copied().filter(light).filter(|o| unpicked(&picks, o))) {
            picks.push(Pick { role: Role::Light, offer });
        }
        let smallest_picked = picks.iter().map(|p| p.offer.fit.required).min().unwrap_or(u64::MAX);
        if let Some(offer) = primary_pool
            .iter()
            .copied()
            .filter(|o| unpicked(&picks, o) && o.fit.required < smallest_picked)
            .min_by_key(|o| o.fit.required)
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

    /// How it fits `budget` with the default (8-bit) KV cache.
    pub fn fit(&self, budget: u64) -> Option<Fit> {
        self.fit_with_policy(budget, KvCachePolicy::Auto)
    }

    /// Fits this model under `policy`:
    /// - `AlwaysQ8`: strictly 8-bit KV cache (`q8_0`) across `64k → 48k → 32k`.
    /// - `Auto`: prefers 8-bit at `64k`; if that barely misses `64k` on a GGUF model, tries
    ///   asymmetric `K=q8_0 / V=q4_0` at `64k`, then `8-bit` at `48k → 32k`, and finally
    ///   `K=q8_0 / V=q4_0` at `48k → 32k`. MLX stays on 8-bit since `mlx-lm` uses symmetric KV bits.
    pub fn fit_with_policy(&self, budget: u64, policy: KvCachePolicy) -> Option<Fit> {
        let q8 = self.fit_with(budget, KvType::Q8);
        if policy == KvCachePolicy::AlwaysQ8 || self.format.is_mlx() {
            return q8;
        }
        let target_full = self.context_length.map_or(CONTEXTS[0], |c| CONTEXTS[0].min(c));
        if let Some(f) = q8
            && f.context >= target_full
        {
            return Some(f);
        }
        // Only step Values down to 4-bit when it unlocks a larger context tier than pure 8-bit
        // (or allows a tight model to fit at all).
        let q8k4v = self.fit_with(budget, KvType::Q8K4V);
        match (q8, q8k4v) {
            (Some(a), Some(b)) if b.context > a.context => Some(b),
            (Some(a), _) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        }
    }

    pub fn fit_with(&self, budget: u64, kv: KvType) -> Option<Fit> {
        let resident = self.quant.size.saturating_sub(self.lazy_bytes);
        fit(resident.saturating_add(kv.bytes(self.kv_fixed_bytes)), self.kv_bytes_per_token, self.context_length, budget, kv)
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

    /// RAM llama-server may keep saved conversations in: enough for one at full context, so
    /// the agent's survives a short request in between, but never more than the model leaves
    /// free of `ram_budget`. With less, a long conversation is read again after one.
    pub fn prompt_cache(&self, fit: &Fit, ram_budget: u64) -> u64 {
        let per_token = fit.kv.bytes(self.kv_bytes_per_token.unwrap_or(FALLBACK_KV_PER_TOKEN)).saturating_add(SAVED_BYTES_PER_TOKEN);
        let conversation = per_token
            .saturating_mul(fit.context)
            .saturating_add(fit.kv.bytes(self.kv_fixed_bytes))
            .saturating_add(SAVED_EXTRA_BYTES);
        conversation.min(ram_budget.saturating_sub(fit.required))
    }

    /// Resolves a repo into a catalog entry: its default 4-bit GGUF quant, or its MLX safetensors
    /// bundle when the repo is an MLX model, pinned to the current commit with KV-cache sizing.
    pub async fn resolve(hub: &Hub, repo: &str, name: Option<&str>, description: &str) -> anyhow::Result<Self> {
        let info = hub.model_info(repo).await?;
        let groups = hub.quant_groups(repo, &info.sha).await?;
        if let Some(label) = quant::preferred(groups.iter().map(|g| g.label.as_str())).map(str::to_string) {
            let group = groups.into_iter().find(|g| g.label == label).unwrap();
            let entry = group.entry_file().ok_or_else(|| anyhow::anyhow!("{repo}: no first shard for {label}"))?;
            let header = hub.gguf_header(repo, &info.sha, &entry.path).await;
            let (arch, context_length, kv, has_lazy_ple) = match &header {
                Ok(h) => (h.arch.clone(), h.context_length(), h.kv_cache(), h.has_lazy_ple_arch()),
                Err(e) => {
                    tracing::warn!("{repo}: {e:#}");
                    (String::new(), None, None, false)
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
                quant: group,
            });
        }

        // Fall back to resolving as an Apple Silicon MLX safetensors repository.
        let mlx_files = hub.mlx_repo_files(repo, &info.sha).await?;
        if mlx_files.is_empty() {
            anyhow::bail!("{repo} has no 4-bit GGUF files or MLX safetensors weights");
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
            quant: QuantGroup { label: mlx_cfg.quant_label, files: mlx_files, size },
        })
    }
}

/// The largest of [`CONTEXTS`] (capped at the model's own) at which the model fits `budget`.
/// `weights` includes any context-independent cache; `kv_per_token` is the 16-bit size.
pub fn fit(weights: u64, kv_per_token: Option<u64>, model_context: Option<u64>, budget: u64, kv_type: KvType) -> Option<Fit> {
    let kv = kv_type.bytes(kv_per_token.unwrap_or(FALLBACK_KV_PER_TOKEN));
    // Compute buffers grow with the model; half a GiB covers the small ones.
    let overhead = (512u64 << 20).saturating_add(weights / 32);
    let max_context = model_context.unwrap_or(MIN_CONTEXT);
    if max_context < MIN_CONTEXT {
        return None;
    }
    CONTEXTS.iter().map(|&c| c.min(max_context)).find_map(|context| {
        let required = weights.checked_add(kv.checked_mul(context)?)?.checked_add(overhead)?;
        (required <= budget).then_some(Fit { context, required, kv: kv_type })
    })
}

/// `unsloth/Qwen3.5-9B-GGUF` → `Qwen3.5 9B`, `mlx-community/Qwen3-8B-MLX-4bit` → `Qwen3 8B 4bit`.
pub fn display_name(repo: &str) -> String {
    let name = repo.rsplit('/').next().unwrap_or(repo);
    let name = name
        .strip_suffix("-GGUF")
        .or_else(|| name.strip_suffix("-gguf"))
        .or_else(|| name.strip_suffix("-MLX"))
        .or_else(|| name.strip_suffix("-mlx"))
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
            }
            assert_eq!(model.revision.len(), 40, "{} is not pinned to a commit", model.repo);
        }
    }

    #[test]
    fn offers_leave_out_what_does_not_fit() {
        let catalog = Catalog::bundled();
        let small = Hardware { total_memory: 16 * GIB, model_budget: 10 * GIB, ram_budget: 12 * GIB, unified_memory: true, os: "macos", arch: "aarch64" };
        let offers = catalog.offers(&small);
        assert!(offers.iter().all(|o| o.fit.required <= small.model_budget));
        assert!(offers.len() < catalog.models.len());
        assert_eq!(offers.iter().filter(|o| o.recommended).count(), usize::from(!offers.is_empty()));
        assert!(offers.first().is_none_or(|o| o.recommended));

        // Non-Apple-Silicon machines should never be offered MLX models.
        let intel = Hardware { os: "macos", arch: "x86_64", ..small };
        assert!(catalog.offers(&intel).iter().all(|o| !o.model.format.is_mlx()));
    }

    #[test]
    fn picks_span_capability_speed_and_memory() {
        let catalog = Catalog::bundled();
        let names = |total: u64| {
            let hardware = Hardware { total_memory: total, model_budget: hardware::model_budget(total, true, None), ram_budget: hardware::ram_budget(total, true), unified_memory: true, os: "macos", arch: "aarch64" };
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
        // On 32 GB, dense Qwen3.8 27B is MostCapable, so Inkling 2 Mini fills the Fast slot.
        assert_eq!(
            names(32 * GIB),
            [
                (Role::MostCapable, "Qwen3.8 27B".into(), ModelFormat::Gguf),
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
        let fit = Fit { context: 32_768, required: 5 * GIB, kv: KvType::F16 };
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
    fn names() {
        assert_eq!(display_name("unsloth/Qwen3.5-9B-GGUF"), "Qwen3.5 9B");
    }
}
