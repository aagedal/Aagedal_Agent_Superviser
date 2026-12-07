//! Reusable beginner-friendly concept explainers ("learning tools") used across
//! the Chat context popout, Settings Connect page, and Setup wizard.

use gpui_kit::component::popover::Popover;
use gpui_kit::component::tag::Tag;
use gpui_kit::component::theme::ActiveTheme;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{Selectable, Sizable, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    Anchor, Div, ElementId, FontWeight, Hsla, InteractiveElement, IntoElement, MouseButton,
    ParentElement, Pixels, SharedString, Stateful, StatefulInteractiveElement, Styled, div, px,
};
use superviser_core::catalog::ModelFormat;

use crate::theme::Palette;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConceptCategory {
    Core,
    Models,
    Speed,
    Safety,
}

impl ConceptCategory {
    pub const ALL: &'static [Self] = &[Self::Core, Self::Models, Self::Speed, Self::Safety];

    pub fn label(self) -> &'static str {
        match self {
            Self::Core => "Core AI",
            Self::Models => "Models & Runtimes",
            Self::Speed => "Speed & Memory",
            Self::Safety => "Safety",
        }
    }
}

#[derive(Clone, Copy)]
pub struct ConceptGuide {
    pub id: &'static str,
    pub short_name: &'static str,
    pub category: ConceptCategory,
    pub title: &'static str,
    pub badge: &'static str,
    pub summary: &'static str,
    pub details: &'static [&'static str],
    pub tip: Option<&'static str>,
    /// IDs of closely related concepts shown as clickable cross-links in Settings → Learn.
    pub related: &'static [&'static str],
}

pub const HARNESS_CONCEPT: ConceptGuide = ConceptGuide {
    id: "harness",
    short_name: "Harness",
    category: ConceptCategory::Core,
    title: "What is a harness?",
    badge: "Concept",
    summary: "An agent harness is the app or CLI that wraps an AI model so it can read files, edit code, and run commands for you.",
    details: &[
        "Model vs. harness: the model (e.g. Qwen, Claude, or Gemini) only predicts text. The harness sends your prompt, exposes tools like file editing and shell commands, runs them, and loops the results back.",
        "Subscription harnesses in Chat (Models → Subscriptions): add Antigravity, Claude, Codex, or OpenCode Go to bring your existing cloud/API subscriptions *into* Agent Superviser Chat while Superviser checks every tool call.",
        "Third-party harnesses on your local server (Server Mode → Connect): point Pi, OpenCode, Codex CLI, or Claude Code *at* Agent Superviser's localhost API so they run your downloaded local Mac models behind the safety guard.",
    ],
    tip: Some("Tip: Use Models → Subscriptions for cloud subscriptions in Chat, and Server → Connect to serve local Mac models to external CLIs."),
    related: &["context-window", "mcp", "subagents", "runtime", "safety-guard"],
};

pub const INFERENCE_CONCEPT: ConceptGuide = ConceptGuide {
    id: "inference",
    short_name: "Inference",
    category: ConceptCategory::Core,
    title: "What is inference?",
    badge: "Core process",
    summary: "Inference is running an already-trained AI model on your prompt to predict and generate a reply — as opposed to training, which builds the model's weights in the first place.",
    details: &[
        "Two phases — prefill and decode: first the model processes your whole prompt in parallel (prefill, compute-bound and fast). Then it predicts one token at a time, feeding each output token back in (decode, memory-bandwidth-bound).",
        "Local vs. cloud inference: running inference locally on your Mac keeps code and prompts private with zero per-token API fees; cloud subscriptions run inference on remote datacenter GPUs.",
        "What governs speed: model size and quantization set how many bytes the GPU reads per token, while the KV cache and speculative decoding cut redundant work across turns.",
    ],
    tip: Some("Tip: When you see prompt tok/s vs. generation tok/s, prompt speed is prefill and generation speed is decode."),
    related: &["runtime", "token", "kv-cache", "quantization", "speculative"],
};

pub const TOKEN_CONCEPT: ConceptGuide = ConceptGuide {
    id: "token",
    short_name: "Token",
    category: ConceptCategory::Core,
    title: "What is a token?",
    badge: "Core unit",
    summary: "A token is the small chunk of text a language model reads and generates at each step — roughly ¾ of an English word, or a few characters of code.",
    details: &[
        "Tokenization: before the model runs, a tokenizer splits your prompt into integer token IDs. Common words are 1 token; punctuation, indentation, and rare identifiers split into multiple tokens.",
        "Images count too: vision models convert each image into a grid of visual tokens (typically ~70–600 tokens depending on resolution and model).",
        "Speed is measured in tok/s: prompt processing (prefill) reads hundreds to thousands of tokens per second; generation (decode) writes tokens one pass at a time — unless accelerated by speculative decoding.",
    ],
    tip: Some("Tip: Compact prompts and focused file reads save both context space and prefill time."),
    related: &["inference", "context-window", "embedding", "kv-cache", "speculative"],
};

pub const CONTEXT_WINDOW_CONCEPT: ConceptGuide = ConceptGuide {
    id: "context-window",
    short_name: "Context Window",
    category: ConceptCategory::Core,
    title: "What is the context window?",
    badge: "Working memory",
    summary: "The context window is the maximum number of tokens a model can hold in working memory at once during a conversation.",
    details: &[
        "Shared budget: system instructions, tool schemas, pasted images, files read by the agent, thinking steps, and assistant replies all share this single window.",
        "Memory trade-off: a larger context window (e.g. 64k or 128k tokens) lets the agent hold more files at once, but requires more RAM for the KV cache.",
        "Compaction: when a long chat approaches the limit, Agent Superviser can summarize older turns so you can keep working cleanly.",
    ],
    tip: Some("Tip: Click the circular percentage ring in the Chat toolbar to inspect your live token breakdown and KV-cache hit rate."),
    related: &["token", "compaction", "kv-cache", "harness", "quantization"],
};

pub const EMBEDDING_CONCEPT: ConceptGuide = ConceptGuide {
    id: "embedding",
    short_name: "Embedding",
    category: ConceptCategory::Core,
    title: "What is an embedding?",
    badge: "Representation",
    summary: "An embedding turns a token (or a whole passage of text) into a list of numbers — a vector — where similar meanings sit close together in math space.",
    details: &[
        "Inside every chat model: the very first layer maps each input token ID to its embedding vector so transformer layers can attend to meaning, syntax, and relationships.",
        "Search & retrieval (RAG): dedicated embedding models turn entire sentences or code chunks into vectors so tools can find conceptually related text even when exact keywords don't match.",
        "Why embedding models aren't chat models: models like BERT, Nomic-Embed, or BGE only output vectors rather than chat replies, so Agent Superviser filters them out of the chat model list.",
    ],
    tip: None,
    related: &["token", "context-window", "quantization"],
};

pub const QUANTIZATION_CONCEPT: ConceptGuide = ConceptGuide {
    id: "quantization",
    short_name: "Quantization",
    category: ConceptCategory::Models,
    title: "What is quantization?",
    badge: "Compression",
    summary: "Quantization compresses a model's numeric weights from 16-bit precision down to 4–8 bits so large, capable models fit into your Mac's memory and run much faster.",
    details: &[
        "Size vs. fidelity: an 8-bit quant (Q8_0 / MLX-8bit) is nearly indistinguishable from full 16-bit at half the RAM; modern 4-bit quants (Q4_K_M, UD-Q4_K_XL, MLX-4bit) shrink memory ~4× with very little quality drop.",
        "Microscaling FP4 (MXFP4 & NVFP4): newer floating-point 4-bit formats attach fine-grained block/global scales to each tiny group of weights — preserving accuracy on large MoE models while staying 4-bit.",
        "Why 4-bit is the floor here: below 4 bits (2-bit / 3-bit), coding accuracy and tool-calling reliability degrade noticeably, so Agent Superviser enforces a 4-bit minimum.",
        "KV-cache quantization too: quantizing the KV cache to 8-bit (`q8_0` / `--kv-bits 8`) halves the memory needed for long contexts.",
    ],
    tip: Some("Tip: A larger model at 4-bit (e.g. 27B–32B Q4) usually beats a much smaller model at 8-bit or FP16 for coding tasks."),
    related: &["gguf", "mlx", "moe", "kv-cache", "context-window"],
};

pub const MOE_CONCEPT: ConceptGuide = ConceptGuide {
    id: "moe",
    short_name: "MoE",
    category: ConceptCategory::Models,
    title: "What is Mixture of Experts (MoE)?",
    badge: "Architecture",
    summary: "A Mixture-of-Experts model splits its feed-forward layers into many specialist sub-networks (experts) and activates only a small subset for each token.",
    details: &[
        "Total vs. active parameters: a model labeled like `80B-A3B` holds 80 billion weights in memory, but only reads ~3 billion active weights per token — giving the knowledge of a huge model at the decode speed of a small one.",
        "RAM still follows total size: because any token can route to different experts, all expert weights stay loaded in unified memory (making 4-bit quants like Q4_K_M, MXFP4, and NVFP4 especially valuable).",
        "Routed + shared experts: modern coding MoEs (Qwen3.5/Qwen4, DeepSeek, GLM) pair a learned router with 1–2 always-on shared experts so common syntax stays fast and consistent.",
    ],
    tip: Some("Tip: MoE models shine on Macs with generous unified memory (32–128 GB+) — big capacity, fast tok/s."),
    related: &["inference", "quantization", "hybrid-attention", "sparse-attention", "runtime"],
};

pub const GGUF_CONCEPT: ConceptGuide = ConceptGuide {
    id: "gguf",
    short_name: "GGUF",
    category: ConceptCategory::Models,
    title: "What is GGUF?",
    badge: "Model format",
    summary: "GGUF (GPT-Generated Unified Format) is a self-contained binary file format created by llama.cpp that bundles quantized weights, tokenizer, and metadata into one file (or numbered shards).",
    details: &[
        "Portable everywhere: runs on Apple Silicon Metal, Intel Macs, NVIDIA/AMD GPUs, and CPUs via `llama-server`.",
        "Built-in extras: GGUF headers store exact architecture metadata (layer count, context length, KV layout, embedded MTP heads) so Agent Superviser can accurately size memory before loading.",
        "Companion files: vision models pair a main `.gguf` with an `mmproj-*.gguf` projector, neural speculative decoding pairs with `mtp-*.gguf` / `dspark-*.gguf`, and Engram models (like Qwen4) can pair with higher-precision `--ple` lookup tables (`engram/*-engram-Q8_0.gguf_file`) via Settings → Models → Add-ons.",
    ],
    tip: Some("Tip: GGUF models support llama.cpp's saved conversation slots (disk KV cache) and full speculative decoding (MTP, DSpark, n-gram)."),
    related: &["runtime", "quantization", "engram", "vision-mmproj", "mlx", "speculative"],
};

pub const MLX_CONCEPT: ConceptGuide = ConceptGuide {
    id: "mlx",
    short_name: "MLX",
    category: ConceptCategory::Models,
    title: "What is MLX?",
    badge: "Apple Silicon",
    summary: "MLX is Apple's open-source machine learning framework designed specifically for Apple Silicon unified memory, running models stored as Hugging Face `safetensors` folders.",
    details: &[
        "Zero-copy unified memory: CPU and GPU share the same memory pool on M-series Macs, so MLX runs natively on Metal — including fused Metal kernels for sparse attention (QSA/DSA) — without copying tensors back and forth.",
        "Folder layout: an MLX model is a directory containing `config.json`, tokenizer files, and one or more `.safetensors` weight shards (often 4-bit, 8-bit, MXFP4, or NVFP4).",
        "Bundled & auto-updated: Agent Superviser bundles a standalone Apple Silicon MLX runtime (`mlx-lm`) and keeps it up to date weekly alongside `llama.cpp`.",
    ],
    tip: Some("Tip: On Apple Silicon Macs, MLX models can be very fast and often support brand-new architectures on release day."),
    related: &["runtime", "quantization", "gguf", "sparse-attention", "kv-cache"],
};

pub const RUNTIME_CONCEPT: ConceptGuide = ConceptGuide {
    id: "runtime",
    short_name: "Inference Engine",
    category: ConceptCategory::Models,
    title: "What is an inference engine (runtime)?",
    badge: "Runtime",
    summary: "An inference engine (also called a runtime) is the local software (`llama.cpp` for GGUF, `mlx-lm` for MLX) that loads model weights into memory, runs GPU math for inference, and serves completions over localhost.",
    details: &[
        "Two bundled engines: `llama-server` (from llama.cpp) powers GGUF models; `mlx_lm.server` powers Apple Silicon MLX models. Agent Superviser picks the right one automatically.",
        "Private behind the guard: engines bind strictly to `127.0.0.1` on a private port with an internal key. Harnesses talk to the safety guard, never directly to the raw model server.",
        "Weekly auto-updates: both `llama.cpp` and `mlx-lm` update in the background once a week into app storage without interrupting loaded models.",
    ],
    tip: Some("Tip: Check Settings → Models → On this Mac to see active runtime versions or trigger an immediate update check."),
    related: &["inference", "gguf", "mlx", "harness", "kv-cache", "speculative"],
};

pub const KV_CACHE_CONCEPT: ConceptGuide = ConceptGuide {
    id: "kv-cache",
    short_name: "KV Cache",
    category: ConceptCategory::Speed,
    title: "What is the KV cache?",
    badge: "Performance",
    summary: "The KV (Key–Value) cache stores the model's intermediate calculations for earlier tokens in RAM so it doesn't have to re-read your whole chat from scratch on every turn.",
    details: &[
        "Hit rate: the share of prompt tokens served straight from cache instead of recomputed. Higher hit rates mean much faster replies and less GPU/CPU work.",
        "Newly processed tokens: only the new text since the last turn (your new message or tool output) needs to be computed and appended to the cache.",
        "Why hit rate drops: starting a new chat, compacting history, switching models, or editing an earlier message changes the prompt prefix, so the model recomputes from that point on.",
    ],
    tip: Some("Tip: Keeping one conversation going without switching models mid-chat keeps KV-cache hit rates high (often 80–98%)."),
    related: &["inference", "token", "context-window", "hybrid-attention", "sparse-attention", "runtime", "quantization"],
};

pub const HYBRID_ATTENTION_CONCEPT: ConceptGuide = ConceptGuide {
    id: "hybrid-attention",
    short_name: "Hybrid Attention",
    category: ConceptCategory::Speed,
    title: "What is hybrid & linear attention?",
    badge: "Long context",
    summary: "Hybrid architectures mix mostly constant-memory linear/recurrent layers (like Gated DeltaNet or Mamba) with occasional full attention layers so long contexts stay fast and lean in RAM.",
    details: &[
        "Why standard attention gets heavy: every full-attention layer stores a growing KV cache for every token in the conversation, eating gigabytes at 128k–256k context.",
        "3:1 linear-to-full mix: architectures like Qwen3.5 and Qwen4 replace 3 out of every 4 layers with fixed-size recurrent state, cutting KV-cache memory ~4× while keeping strong exact recall on the full-attention layers.",
        "Automatic sizing: Agent Superviser inspects `layer_types` and `full_attention_interval` before loading so hybrid models get much larger safe context windows automatically.",
    ],
    tip: Some("Tip: Hybrid models let a Mac hold 128k–256k tokens in far less memory than classic all-attention transformers."),
    related: &["kv-cache", "sparse-attention", "context-window", "moe", "inference"],
};

pub const SPARSE_ATTENTION_CONCEPT: ConceptGuide = ConceptGuide {
    id: "sparse-attention",
    short_name: "Sparse Attention",
    category: ConceptCategory::Speed,
    title: "What is sparse attention (QSA / DSA)?",
    badge: "Long context",
    summary: "Sparse attention uses a lightweight learned indexer to pick only the most relevant blocks of past context for each token instead of computing attention over every single earlier token.",
    details: &[
        "Top-k block lookup: on long prompts, Qwen Sparse Attention (QSA in Qwen4) and DeepSeek Sparse Attention (DSA in DeepSeek-V3.2 / GLM-5.2) score compressed key blocks with a fast indexer and attend only to the highest-scoring blocks.",
        "Fused Metal kernels: `mlx-lm` executes sparse prefill and decode in custom fused Metal kernels, slashing long-context latency without throwing away distant file details.",
        "Complements hybrid layers: pairing linear-attention layers with periodic sparse-attention layers keeps both memory usage and long-context compute time low.",
    ],
    tip: None,
    related: &["hybrid-attention", "kv-cache", "mlx", "moe", "inference"],
};

pub const SPECULATIVE_DECODING_CONCEPT: ConceptGuide = ConceptGuide {
    id: "speculative",
    short_name: "Speculative Decoding",
    category: ConceptCategory::Speed,
    title: "How does speculative decoding stay lossless?",
    badge: "Lossless",
    summary: "Instead of generating one token at a time, a fast drafter proposes several upcoming tokens and the main model checks all of them together in a single GPU pass.",
    details: &[
        "Mathematically identical output: every guessed token is verified against the main model's exact probabilities. Correct guesses are accepted in bulk; the first mismatch is discarded and replaced with the model's own token.",
        "Why it speeds up Macs: local LLM generation is bottlenecked by reading model weights from unified memory. Verifying 2–8 guessed tokens in one pass costs almost the same time as generating 1 token.",
        "Automatic fallback: if a model doesn't support a draft mode, Agent Superviser steps down automatically (Draft + n-gram → Draft → n-gram → standard) while loading.",
    ],
    tip: Some("Tip: Stacking a neural drafter (like MTP or DSpark) with n-gram lookup speeds up both brand-new code and repetitive edits."),
    related: &["inference", "ngram", "mtp", "dspark", "token", "runtime"],
};

pub const NGRAM_CONCEPT: ConceptGuide = ConceptGuide {
    id: "ngram",
    short_name: "n-gram",
    category: ConceptCategory::Speed,
    title: "n-gram lookup",
    badge: "Zero extra RAM",
    summary: "Guesses upcoming tokens by matching short phrases (n-grams) that already appeared earlier in your chat, open files, or tool outputs.",
    details: &[
        "Best for code edits & refactoring: when rewriting functions, updating imports, or repeating identifiers from files in context, n-gram matching can accelerate those stretches 3–7×.",
        "Zero memory overhead: works purely from text already in the context window, so it runs on any GGUF model without extra draft weights.",
    ],
    tip: None,
    related: &["speculative", "mtp", "context-window", "gguf"],
};

pub const MTP_CONCEPT: ConceptGuide = ConceptGuide {
    id: "mtp",
    short_name: "MTP",
    category: ConceptCategory::Speed,
    title: "MTP (Multi-Token Prediction)",
    badge: "Neural draft",
    summary: "Uses lightweight extra prediction heads trained alongside the main model to draft multiple tokens ahead — speeding up brand-new code and prose, not just repeated text.",
    details: &[
        "Built-in or companion file: some models embed MTP layers directly inside the main GGUF; others ship a small companion mtp-*.gguf draft file alongside the model.",
        "1.4×–2.2× faster decode: because MTP shares the model's own internal representations, its guesses are accepted frequently across coding, explanations, and reasoning.",
    ],
    tip: None,
    related: &["speculative", "ngram", "dspark", "gguf"],
};

pub const DSPARK_CONCEPT: ConceptGuide = ConceptGuide {
    id: "dspark",
    short_name: "DSpark",
    category: ConceptCategory::Speed,
    title: "DSpark drafter",
    badge: "Neural draft",
    summary: "A companion semi-autoregressive block drafter GGUF that predicts small multi-token blocks in parallel for the main model to verify.",
    details: &[
        "Auto-detected beside the model: loaded automatically when a companion dspark-*.gguf sits next to the main GGUF and fits in spare memory.",
        "Low draft latency: tuned for fast local GPU / Apple Silicon decoding on both new generation and code edits.",
    ],
    tip: None,
    related: &["speculative", "mtp", "ngram", "gguf"],
};

pub const DFLASH_CONCEPT: ConceptGuide = ConceptGuide {
    id: "dflash",
    short_name: "DFlash",
    category: ConceptCategory::Speed,
    title: "DFlash drafter",
    badge: "Neural draft",
    summary: "A companion block-diffusion drafter GGUF that denoises several candidate tokens simultaneously before the main model verifies them in one pass.",
    details: &[
        "Auto-detected beside the model: loaded automatically when a companion dflash-*.gguf sits next to the main GGUF and fits in spare memory.",
    ],
    tip: None,
    related: &["speculative", "mtp", "dspark", "gguf"],
};

pub const EAGLE3_CONCEPT: ConceptGuide = ConceptGuide {
    id: "eagle3",
    short_name: "Eagle-3",
    category: ConceptCategory::Speed,
    title: "Eagle-3 drafter",
    badge: "Neural draft",
    summary: "A lightweight feature-level speculative drafter that reuses the main model's hidden states to propose accurate multi-token continuations.",
    details: &[
        "Auto-detected beside the model: loaded automatically when a companion eagle3-*.gguf sits next to the main GGUF and fits in spare memory.",
    ],
    tip: None,
    related: &["speculative", "mtp", "dspark", "gguf"],
};

pub const MCP_CONCEPT: ConceptGuide = ConceptGuide {
    id: "mcp",
    short_name: "MCP",
    category: ConceptCategory::Core,
    title: "What is MCP (Model Context Protocol)?",
    badge: "Tool protocol",
    summary: "MCP is an open standard that lets an agent harness connect to external tools, databases, docs, and APIs through plug-in MCP servers.",
    details: &[
        "Two transports — stdio & Streamable HTTP: local MCP servers run as subprocesses over stdio, while remote servers expose HTTP endpoints (including MCP `2026-07-28` stateless HTTP and OAuth 2.0 PKCE + Dynamic Client Registration login via `/mcp auth <server>`).",
        "Cross-harness migration (`/import`): already configured MCP servers in Claude Code, Codex CLI, Pi, or OpenCode? Run `/import` in Chat to preview and migrate them cleanly into Entropy's config.",
        "Respects project isolation: Agent Superviser blocks remote HTTP MCP servers on offline (`LocalOnly`) projects, blocks host stdio MCP processes on Linux VM projects, and lets you toggle individual servers per project.",
    ],
    tip: Some("Tip: Run `/mcp` in Chat to inspect connected servers and active protocol revisions, or `/import` to bring over servers from other harnesses."),
    related: &["harness", "workspace-trust", "safety-guard", "lsp"],
};

pub const LSP_CONCEPT: ConceptGuide = ConceptGuide {
    id: "lsp",
    short_name: "LSP",
    category: ConceptCategory::Core,
    title: "What is LSP (Language Server Protocol)?",
    badge: "Code intelligence",
    summary: "LSP lets the coding agent ask the same background language servers your IDE uses (`rust-analyzer`, `typescript-language-server`, `pyright`, `gopls`) for instant type errors and symbol definitions.",
    details: &[
        "Fast post-edit diagnostics (`/check lsp`): right after the agent edits a file, LSP returns exact compiler/type diagnostics in milliseconds without waiting for a full project build.",
        "Smarter navigation: warm language servers power `workspace_symbol`, `diagnostics`, symbol definitions, and references so smaller local models read only the exact lines they need instead of scanning huge files.",
        "Zero-config auto-detection: Entropy auto-detects installed language servers by file extension, or uses trusted `[lsp.*]` overrides in `.entropy/config.toml`.",
    ],
    tip: Some("Tip: Type `/check lsp` in Chat to switch post-edit verification to fast LSP diagnostics."),
    related: &["harness", "context-window", "mcp", "workspace-trust"],
};

pub const SUBAGENTS_CONCEPT: ConceptGuide = ConceptGuide {
    id: "subagents",
    short_name: "Sub-agents",
    category: ConceptCategory::Core,
    title: "Sub-agents & Git worktrees",
    badge: "Delegation",
    summary: "Sub-agents are focused helper runs spawned by the main agent to search code, run tests, or draft edits in an isolated Git worktree without crowding the main conversation's context window.",
    details: &[
        "Three modes: `read_only` explores files safely, `verify` runs tests/linters on a stateless shell runner, and `worktree` edits code in a temporary linked Git worktree and saves a reviewable unified patch.",
        "Adaptive budgets & resumption: Entropy probes live host RAM (`RuntimeProfile`) to scale sub-agent step/token budgets automatically, supports resuming completed sub-agents or applying checkpointed worktree patches (`git apply --3way` fallback), and routes to a lighter secondary loaded model when available.",
        "Inspectable with token rollups: the Sub-agents bar above Chat tracks live steps, cumulative tokens, diff previews, and follow-up Q&A for every sub-agent.",
    ],
    tip: Some("Tip: Worktree sub-agent changes never touch your working tree until you review the diff and click Apply."),
    related: &["harness", "context-window", "kv-cache", "safety-guard"],
};

pub const COMPACTION_CONCEPT: ConceptGuide = ConceptGuide {
    id: "compaction",
    short_name: "Compaction",
    category: ConceptCategory::Core,
    title: "Context pruning & compaction",
    badge: "Long chats",
    summary: "Two-stage context management keeps long coding sessions well inside the model's context window without losing critical file definitions or architectural decisions.",
    details: &[
        "Stage 1 — fact-preserving pruning: stale bulky tool outputs are shrunk into compact stubs while deterministically keeping key symbol definitions (`Key defs`) so the agent still knows what it read.",
        "Stage 2 — rolling & background compaction: when history approaches the configured `[compaction]` buffer headroom, Entropy summarizes older turns into a non-destructive checkpoint (preserving active `tasks` checklists across compactions and pre-computing summaries asynchronously in the background).",
        "Manual control (`/compact`): compact an idle chat on demand anytime, or click any compaction divider in Chat to inspect the saved summary.",
    ],
    tip: Some("Tip: You can tune `[compaction]` `buffer` (e.g. `\"20%\"` or `\"32k\"`) and `background = true` in `~/.config/entropy/config.toml`."),
    related: &["context-window", "kv-cache", "token", "memory-skills"],
};

pub const MEMORY_SKILLS_CONCEPT: ConceptGuide = ConceptGuide {
    id: "memory-skills",
    short_name: "Memory & Skills",
    category: ConceptCategory::Core,
    title: "Project memory & reusable skills",
    badge: "Persistence",
    summary: "Project memory (`.entropy/MEMORY.md`) stores concise durable facts for a repo, while Skills (`SKILL.md`) package reusable multi-step instructions you can invoke with `/skill-name`.",
    details: &[
        "Compact project memory (`/memory` & `/learn`): short bullets in `.entropy/MEMORY.md` (capped at 3,000 chars) are automatically included in every chat for that project. Run `/learn [focus]` after solving a tricky issue to distill and deduplicate lessons automatically.",
        "Reusable playbooks (`SKILL.md`): skills live in `.entropy/skills/` or global skill folders and are loaded only when invoked (or matched by description), keeping idle context overhead near zero.",
        "Trust-aware precedence: untrusted repositories cannot override your global skills with same-named project skills until you explicitly `/trust allow` the workspace.",
    ],
    tip: Some("Tip: Keep `.entropy/MEMORY.md` short and durable (build commands, architecture conventions) and put detailed workflows in Skills."),
    related: &["harness", "context-window", "compaction", "workspace-trust"],
};

pub const OFFLINE_KNOWLEDGE_CONCEPT: ConceptGuide = ConceptGuide {
    id: "offline-knowledge",
    short_name: "Offline Knowledge",
    category: ConceptCategory::Core,
    title: "Offline knowledge (Kiwix ZIM)",
    badge: "Zero VRAM",
    summary: "Bundled `kiwix-serve` lets local models search and read offline Wikipedia, MDN, DevDocs, ArchWiki, or custom `.zim` archives with verifiable citations — completely offline and using zero extra GPU memory.",
    details: &[
        "Read-only & cited: Entropy exposes `knowledge_search` and `knowledge_read` tools (even in Plan mode), tracks every consulted article deterministically, and renders inline `[1]` source cards with excerpts and one-click local browser viewing.",
        "Helps smaller local models punch above their weight: instead of guessing obscure APIs or facts from quantized weights, a 9B–35B model can look up authoritative documentation locally in milliseconds.",
        "Managed in Settings → Knowledge: browse curated starter packs, search the live Kiwix OPDS catalog with SHA-256 verification, or import your own `.zim` files.",
    ],
    tip: Some("Tip: Toggle Offline Knowledge on or off per project in Settings → Projects → Tools."),
    related: &["harness", "context-window", "engram", "safety-guard"],
};

pub const REASONING_GUARDS_CONCEPT: ConceptGuide = ConceptGuide {
    id: "reasoning-guards",
    short_name: "Reasoning & Loops",
    category: ConceptCategory::Core,
    title: "Reasoning models & repetition guards",
    badge: "Reliability",
    summary: "Thinking models spend extra tokens reasoning step-by-step before acting; Entropy and Superviser's guard balance thinking budgets, preserve active-turn reasoning, and abort degenerate repetition loops early.",
    details: &[
        "Reasoning effort & replay: choose Default, Off, Low, Medium, or High thinking effort per model. Entropy automatically replays active-turn `reasoning_content` for models that expect it (and retries cleanly if a server rejects it) while recovering mid-thought truncations.",
        "Dual-channel repetition guard: both Entropy and Superviser's proxy watch streaming `content` and `reasoning` channels incrementally to catch runaway token/sentence loops early without false positives on repetitive code boilerplate.",
        "Schema-aware tool repair: if a local model emits slightly malformed JSON arguments or text-embedded `<tool_call>` blocks, schema-aware repair heals them before execution and guard scanning.",
    ],
    tip: Some("Tip: Lower reasoning effort to Low or Medium on quick edits to save time and context window; raise to High for tricky debugging."),
    related: &["inference", "token", "context-window", "safety-guard"],
};

pub const ENGRAM_CONCEPT: ConceptGuide = ConceptGuide {
    id: "engram",
    short_name: "Engram / PLE",
    category: ConceptCategory::Models,
    title: "What is Engram / PLE (`--ple`)?",
    badge: "Conditional memory",
    summary: "Engram (Per-Layer Embedding / PLE) gives models like Qwen4 a huge hash-indexed lookup table of static knowledge and n-gram patterns that costs almost zero compute per token.",
    details: &[
        "Memory lookup vs. neural compute: instead of spending transformer layers reconstructing common facts, syntax, or entity names, Engram fetches pre-computed embeddings in O(1) time and gates them into the residual stream.",
        "Precision matters for lookup tables: quantizing a model's main weights to 4-bit works well, but lookup tables benefit from 8-bit precision — so Settings → Models → Add-ons lets you pair a standalone `Q8_0` Engram shard (`--ple`) alongside a 4-bit GGUF.",
        "Lazy SSD streaming: `llama-server` can memory-map large Engram shards lazily (`--lazy-mode on --load-mode mmap`) so they don't bloat unified RAM.",
    ],
    tip: Some("Tip: On supported models like Qwen4, check Settings → Models → Add-ons to download the higher-precision Engram table."),
    related: &["gguf", "quantization", "moe", "offline-knowledge"],
};

pub const VISION_MMPROJ_CONCEPT: ConceptGuide = ConceptGuide {
    id: "vision-mmproj",
    short_name: "Vision (mmproj)",
    category: ConceptCategory::Models,
    title: "Vision projectors (`mmproj`) & multimodal models",
    badge: "Multimodal",
    summary: "A vision projector (`mmproj-*.gguf`) is a lightweight companion encoder that converts screenshots, diagrams, and photos into visual tokens the main language model can read.",
    details: &[
        "Optional add-on for GGUF: keeping the vision encoder in a separate `mmproj` file lets text-only users skip the extra download and RAM, while enabling image attachments in Chat as soon as the add-on is installed in Settings → Models → Add-ons.",
        "Text-only guard: if you attach an image while talking to a text-only model (or a GGUF without its `mmproj` installed), Superviser warns you cleanly instead of sending broken image payloads.",
        "Visual token cost: each attached image consumes visual tokens from the same context window as text — Superviser estimates image token cost before you send.",
    ],
    tip: Some("Tip: Paste screenshots straight into Chat (⌘V) to debug UI layouts or error dialogs with a vision-enabled model."),
    related: &["gguf", "token", "context-window", "mlx"],
};

pub const SAFETY_GUARD_CONCEPT: ConceptGuide = ConceptGuide {
    id: "safety-guard",
    short_name: "Guard & Sandbox",
    category: ConceptCategory::Safety,
    title: "Safety guard & sandbox",
    badge: "Protection",
    summary: "Every tool call passes through a deterministic local scanner (and optional judge model) while shell commands run inside a macOS Seatbelt or Linux container sandbox.",
    details: &[
        "Two layers of defense: the guard catches prompt injections, secret exfiltration, and dangerous shell commands before they execute; the OS sandbox blocks file writes outside your project folder and restricts internet access.",
        "Works for every harness: protects both the built-in Chat agent and external harnesses connected in Server Mode.",
    ],
    tip: Some("Tip: Review every scanned tool call and tweak per-project permissions under Settings → Projects and Safety."),
    related: &["harness", "workspace-trust", "persistent-shell", "runtime"],
};

pub const WORKSPACE_TRUST_CONCEPT: ConceptGuide = ConceptGuide {
    id: "workspace-trust",
    short_name: "Workspace Trust",
    category: ConceptCategory::Safety,
    title: "Workspace trust & SHA-256 pinning (`/trust`)",
    badge: "Fail-closed",
    summary: "Repo-local `.entropy/config.toml` files can declare hooks, custom tools, MCP servers, and system prompt overrides — so Agent Superviser blocks those sensitive settings until you explicitly approve the file's SHA-256 hash.",
    details: &[
        "Tamper-evident pinning: trusting a project stores its exact `.entropy/config.toml` SHA-256 digest in `~/.config/entropy/trusted-workspaces.json` (`0o600`). If a `git pull` or commit changes the file, sensitive fields automatically re-gate until you re-trust.",
        "Safe defaults still work: harmless preferences (like `[compaction]` buffer settings) apply immediately while executable or security-sensitive fields (`[mcp.*]`, `[lsp.*]`, `[[hooks]]`, `[[tools]]`, `post_edit_check`, `persistent_shell`, `.entropy/SYSTEM.md`) stay gated.",
        "Superviser stays authoritative: even after `/trust allow`, Agent Superviser's own project sandbox, network policy, blocked programs, and guard proxy always stay enforced.",
    ],
    tip: Some("Tip: Use `/trust status`, `/trust allow`, or `/trust revoke` in Chat — or click Trust & Save on the inline warning banner."),
    related: &["safety-guard", "mcp", "memory-skills", "persistent-shell"],
};

pub const PERSISTENT_SHELL_CONCEPT: ConceptGuide = ConceptGuide {
    id: "persistent-shell",
    short_name: "Persistent Shell",
    category: ConceptCategory::Safety,
    title: "Persistent vs. stateless shell (`/shell`)",
    badge: "Shell state",
    summary: "By default each `bash` tool call starts fresh at the project root (stateless). Opt-in persistent shell (`/shell on`) preserves `cd` directory changes and exported env vars across turns inside your sandbox.",
    details: &[
        "When to turn ON: helpful when working inside nested subdirectories, activating virtual environments, or carrying exported build variables across sequential commands.",
        "Hardened state handoff: state is exchanged through private `0o700`/`0o600` temp files inside the Seatbelt sandbox while scrubbing dangerous loader/agent variables (`LD_*`, `DYLD_*`, `PATH`, `SSH_AUTH_SOCK`, `DOCKER_HOST`).",
        "Checks stay isolated: `post_edit_check`, hooks, custom tools, and `verify` sub-agents always run on the stateless inner runner from the project root so background checks never race on your interactive `cwd`.",
    ],
    tip: Some("Tip: Type `/shell on`, `/shell off`, `/shell reset`, or `/shell status` in Chat (supported on macOS Seatbelt projects)."),
    related: &["safety-guard", "workspace-trust", "harness", "subagents"],
};

/// Ordered catalog of all learning concepts shown in Settings → Learn.
pub const ALL_CONCEPTS: &[&ConceptGuide] = &[
    &HARNESS_CONCEPT,
    &MCP_CONCEPT,
    &LSP_CONCEPT,
    &SUBAGENTS_CONCEPT,
    &COMPACTION_CONCEPT,
    &MEMORY_SKILLS_CONCEPT,
    &OFFLINE_KNOWLEDGE_CONCEPT,
    &REASONING_GUARDS_CONCEPT,
    &INFERENCE_CONCEPT,
    &TOKEN_CONCEPT,
    &CONTEXT_WINDOW_CONCEPT,
    &EMBEDDING_CONCEPT,
    &QUANTIZATION_CONCEPT,
    &MOE_CONCEPT,
    &ENGRAM_CONCEPT,
    &VISION_MMPROJ_CONCEPT,
    &GGUF_CONCEPT,
    &MLX_CONCEPT,
    &RUNTIME_CONCEPT,
    &KV_CACHE_CONCEPT,
    &HYBRID_ATTENTION_CONCEPT,
    &SPARSE_ATTENTION_CONCEPT,
    &SPECULATIVE_DECODING_CONCEPT,
    &NGRAM_CONCEPT,
    &MTP_CONCEPT,
    &DSPARK_CONCEPT,
    &DFLASH_CONCEPT,
    &EAGLE3_CONCEPT,
    &SAFETY_GUARD_CONCEPT,
    &WORKSPACE_TRUST_CONCEPT,
    &PERSISTENT_SHELL_CONCEPT,
];

/// Finds a concept guide by its stable `id` (e.g. `"kv-cache"`, `"mtp"`, `"gguf"`).
pub fn find_concept(id: &str) -> Option<&'static ConceptGuide> {
    ALL_CONCEPTS.iter().copied().find(|c| c.id == id)
}

/// Returns the method-specific [`ConceptGuide`] entries matching a `Speculative::label()`
/// string such as `"MTP + n-gram"`, `"DSpark + n-gram"`, or `"n-gram"`.
pub fn active_speculative_concepts(spec_label: &str) -> Vec<&'static ConceptGuide> {
    let lower = spec_label.to_ascii_lowercase();
    let mut guides = Vec::new();
    if lower.contains("dspark") {
        guides.push(&DSPARK_CONCEPT);
    }
    if lower.contains("mtp") {
        guides.push(&MTP_CONCEPT);
    }
    if lower.contains("dflash") {
        guides.push(&DFLASH_CONCEPT);
    }
    if lower.contains("eagle") {
        guides.push(&EAGLE3_CONCEPT);
    }
    if lower.contains("n-gram") || lower.contains("ngram") {
        guides.push(&NGRAM_CONCEPT);
    }
    guides
}

/// Clickable dashed-underlined inline term trigger for [`Popover`], matching the
/// visual language of the clickable shell-command explainer.
pub struct ConceptTermTrigger {
    id: ElementId,
    label: SharedString,
    text_size: Pixels,
    font_weight: FontWeight,
    text_color: Hsla,
    underline_color: Hsla,
    hover_bg: Hsla,
    selected: bool,
}

impl Selectable for ConceptTermTrigger {
    fn selected(mut self, selected: bool) -> Self {
        self.selected = selected;
        self
    }

    fn is_selected(&self) -> bool {
        self.selected
    }
}

impl IntoElement for ConceptTermTrigger {
    type Element = Stateful<Div>;

    fn into_element(self) -> Self::Element {
        let hover_bg = self.hover_bg;
        div()
            .id(self.id)
            .px(px(2.0))
            .rounded(px(3.0))
            .cursor_pointer()
            .border_b_1()
            .border_dashed()
            .border_color(self.underline_color)
            .text_size(self.text_size)
            .font_weight(self.font_weight)
            .text_color(self.text_color)
            .when(self.selected, move |d| d.bg(hover_bg))
            .hover(move |d| d.bg(hover_bg))
            .child(self.label)
    }
}

/// Renders an inline clickable term with a dashed underline that opens an explainer [`Popover`].
pub fn concept_popover(
    id: impl Into<SharedString>,
    term: impl Into<SharedString>,
    concept: &'static ConceptGuide,
    text_size: Pixels,
    font_weight: FontWeight,
    p: Palette,
) -> impl IntoElement {
    let id_str: SharedString = id.into();
    let pop_id: ElementId = id_str.clone().into();
    let trig_id: ElementId = SharedString::from(format!("{id_str}-trig")).into();
    let trigger = ConceptTermTrigger {
        id: trig_id,
        label: term.into(),
        text_size,
        font_weight,
        text_color: p.accent,
        underline_color: p.accent.opacity(0.75),
        hover_bg: p.chip,
        selected: false,
    };

    // Stop click propagation above Popover so enclosing clickable cards (such as Setup mode cards)
    // don't activate when the user clicks an inline learning-tool term.
    div()
        .id(SharedString::from(format!("{id_str}-wrap")))
        .on_mouse_down(MouseButton::Left, |_, _, cx| {
            cx.stop_propagation();
        })
        .on_click(|_, _, cx| {
            cx.stop_propagation();
        })
        .child(
            Popover::new(pop_id)
                .anchor(Anchor::BottomLeft)
                .arrow(true)
                .trigger(trigger)
                .content(move |_, _, _| {
                    v_flex()
                        .w(px(340.0))
                        .gap_2()
                        .child(render_concept_body(concept, p))
                }),
        )
}

/// Renders the structured body of a [`ConceptGuide`] (shared by popovers and inline disclosures).
pub fn render_concept_body(concept: &'static ConceptGuide, p: Palette) -> impl IntoElement {
    v_flex()
        .gap_2()
        .child(
            h_flex()
                .justify_between()
                .items_center()
                .gap_2()
                .child(
                    div()
                        .text_sm()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.text)
                        .child(concept.title),
                )
                .child(Tag::secondary().small().child(concept.badge)),
        )
        .child(div().text_xs().text_color(p.text).child(concept.summary))
        .when(!concept.details.is_empty(), |col| {
            col.child(
                v_flex()
                    .gap_1p5()
                    .pl_2()
                    .border_l_2()
                    .border_color(p.line)
                    .children(concept.details.iter().map(|line| {
                        div().text_xs().text_color(p.muted).child(*line)
                    })),
            )
        })
        .when_some(concept.tip, |col, tip| {
            col.child(
                div()
                    .px_2()
                    .py_1()
                    .rounded(px(5.0))
                    .bg(p.accent.opacity(0.10))
                    .text_xs()
                    .text_color(p.text)
                    .child(tip),
            )
        })
}

/// Renders a hoverable `GGUF` or `MLX` format badge with a plain-English tooltip explaining
/// how that model format runs locally.
pub fn format_badge(
    id: impl Into<ElementId>,
    format: ModelFormat,
    p: Palette,
) -> impl IntoElement {
    let (label, bg, border, fg, tip_title, tip_body): (
        &'static str,
        Hsla,
        Hsla,
        Hsla,
        &'static str,
        &'static str,
    ) = match format {
        ModelFormat::Mlx => (
            "MLX",
            p.accent.opacity(0.16),
            p.accent.opacity(0.45),
            p.accent,
            "MLX · Apple Silicon native",
            "Runs directly on Apple Silicon unified Metal memory with zero CPU↔GPU copies via the bundled mlx-lm runtime.",
        ),
        ModelFormat::Gguf => (
            "GGUF",
            p.chip,
            p.line,
            p.muted,
            "GGUF · llama.cpp",
            "Portable quantized format supporting saved disk conversations, vision projectors, and lossless speculative decoding (MTP, DSpark, n-gram).",
        ),
    };
    div()
        .id(id)
        .px_1p5()
        .py(px(1.0))
        .rounded(px(4.0))
        .bg(bg)
        .border_1()
        .border_color(border)
        .text_size(px(10.5))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(fg)
        .hover(move |d| d.border_color(fg.opacity(0.75)))
        .tooltip(move |w, cx| {
            Tooltip::element(move |_, cx| {
                let text_fg = cx.theme().popover_foreground;
                v_flex()
                    .w(px(280.0))
                    .gap_1()
                    .py_1()
                    .child(
                        div()
                            .text_xs()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(text_fg)
                            .child(tip_title),
                    )
                    .child(
                        div()
                            .text_xs()
                            .line_height(px(16.0))
                            .text_color(text_fg.opacity(0.9))
                            .child(tip_body),
                    )
            })
            .build(w, cx)
        })
        .child(label)
}

/// Renders an inline expandable learning card (ideal inside existing popovers such as the
/// Context Window popout where nested popovers could clip or dismiss unexpectedly).
pub fn render_concept_card(concept: &'static ConceptGuide, p: Palette) -> impl IntoElement {
    v_flex()
        .p_2p5()
        .rounded(px(7.0))
        .bg(p.bg)
        .border_1()
        .border_color(p.line)
        .child(render_concept_body(concept, p))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_speculative_labels_to_matching_concept_guides() {
        let both = active_speculative_concepts("MTP + n-gram");
        assert_eq!(both.len(), 2);
        assert_eq!(both[0].title, MTP_CONCEPT.title);
        assert_eq!(both[1].title, NGRAM_CONCEPT.title);

        let ngram_only = active_speculative_concepts("n-gram");
        assert_eq!(ngram_only.len(), 1);
        assert_eq!(ngram_only[0].title, NGRAM_CONCEPT.title);

        let dspark = active_speculative_concepts("DSpark + n-gram");
        assert_eq!(dspark.len(), 2);
        assert_eq!(dspark[0].title, DSPARK_CONCEPT.title);
        assert_eq!(dspark[1].title, NGRAM_CONCEPT.title);

        let eagle = active_speculative_concepts("Eagle-3");
        assert_eq!(eagle.len(), 1);
        assert_eq!(eagle[0].title, EAGLE3_CONCEPT.title);
    }

    #[test]
    fn all_concept_ids_are_unique_and_related_links_resolve() {
        let mut seen = std::collections::HashSet::new();
        for concept in ALL_CONCEPTS {
            assert!(seen.insert(concept.id), "duplicate concept id: {}", concept.id);
            for rel in concept.related {
                assert!(
                    find_concept(rel).is_some(),
                    "concept `{}` references unknown related id `{rel}`",
                    concept.id
                );
                assert_ne!(
                    *rel, concept.id,
                    "concept `{}` should not reference itself",
                    concept.id
                );
            }
        }
    }
}
