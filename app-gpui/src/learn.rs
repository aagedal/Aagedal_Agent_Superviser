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
    related: &["agent-tools", "context-window", "mcp", "subagents", "runtime", "safety-guard"],
};

pub const AGENT_TOOLS_CONCEPT: ConceptGuide = ConceptGuide {
    id: "agent-tools",
    short_name: "Agent Tools",
    category: ConceptCategory::Core,
    title: "How does an AI agent use tools?",
    badge: "Tool calling",
    summary: "A language model itself only reads and predicts text — it cannot touch your files, run commands, or browse the web on its own. Instead, it outputs a structured tool request, and the harness runs it on the model's behalf.",
    details: &[
        "The tool loop: (1) the harness advertises allowed tools and their schemas, (2) the model emits a tool call with arguments (like a file path or search query), and (3) Agent Superviser checks the call against your project rules and sandbox, executes it, and feeds the text result back so the model can continue.",
        "Zero-idle-cost opt-ins: optional tools such as web search are completely hidden from the prompt until enabled, keeping your context window clean when you don't need them.",
        "Inspectable in Chat: click any dashed-underlined tool label (Search, Read, Edit, Run, Fetch, Sub-agent, Thought) in a conversation to see exactly how that tool works and what boundaries apply.",
    ],
    tip: Some("Tip: Turn tool groups (shell commands, file edits, web search/fetch, offline knowledge, sub-agents) on or off per project in Settings → Projects → Capabilities."),
    related: &["harness", "web-search", "offline-knowledge", "mcp", "lsp", "subagents", "safety-guard"],
};

pub const WEB_SEARCH_CONCEPT: ConceptGuide = ConceptGuide {
    id: "web-search",
    short_name: "Web Search & Fetch",
    category: ConceptCategory::Core,
    title: "How does the agent search & fetch the web?",
    badge: "Internet tool",
    summary: "The model itself has no live internet connection. When Web Search or Web Fetch is enabled, the harness queries a search engine or fetches a URL on the model's behalf and feeds clean text snippets back into the conversation.",
    details: &[
        "Web Search (`web_search`): sends the model's query to a search backend — DuckDuckGo by default (free, no API key needed), or SearXNG, Firecrawl, Kagi, Brave, Tavily, or Exa — and returns matching page titles, URLs, and short snippets.",
        "Web Fetch (`web_fetch`): downloads a specific URL (or scrapes via Firecrawl `/v2/scrape` if configured), strips HTML clutter into readable text, and caps response length so huge pages don't fill the context window.",
        "Privacy & safety boundaries: both tools stay hidden (0 schema tokens) unless the project enables both Internet access and the \"Fetch and search web pages\" tool group. Requests block private/local network addresses (SSRF protection) and pass through Superviser's guard.",
    ],
    tip: Some("Tip: Toggle Web Search with the Search pill in the composer or `/web-search`, and switch providers anytime with `/web-search <duckduckgo|searxng|firecrawl|kagi|brave|tavily|exa>`."),
    related: &["agent-tools", "offline-knowledge", "safety-guard", "harness", "context-window"],
};

pub const THOUGHT_CONCEPT: ConceptGuide = ConceptGuide {
    id: "thought",
    short_name: "Thought",
    category: ConceptCategory::Core,
    title: "What is \"Thought\"?",
    badge: "Reasoning tokens",
    summary: "An intermediate scratchpad of tokens the model generates before replying or calling a tool — breaking a problem into steps, checking edge cases, and planning what to inspect next.",
    details: &[
        "Scratchpad, not mind-reading: reasoning models emit these tokens using the same next-token prediction process as the final reply. \"Thought\" is a convenient UI label for those working steps, not proof of human-like thinking.",
        "Uncertain on subjective experience: we don't know for certain whether AI models have any form of subjective experience, so this label neither claims they do nor rules out the possibility — the printed \"thoughts\" simply aren't evidence either way.",
        "Not always complete, and uses context: a reasoning trace can occasionally omit or rationalize how the model reached an answer, and every reasoning token counts toward your context window and turn time.",
    ],
    tip: Some("Tip: Adjust thinking effort (Off / Low / Medium / High) from the model chip in the composer — lower effort is faster for quick edits, higher effort helps on tricky debugging."),
    related: &["reasoning-guards", "token", "context-window", "inference"],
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
    related: &["prefill-decode", "runtime", "token", "kv-cache", "quantization", "speculative"],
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
    short_name: "Dense vs. MoE",
    category: ConceptCategory::Models,
    title: "Dense vs. Mixture of Experts (MoE)",
    badge: "Architecture",
    summary: "Every language model uses either a dense architecture (all weights run on every token) or a Mixture-of-Experts (MoE) architecture (a learned router activates only a small slice of specialist weights per token).",
    details: &[
        "Dense models (e.g. Muse Glimmer 1.5 30B, Qwen3.8 27B): every parameter participates in every token. Decode speed (tok/s) is bound by reading the full model from memory on each step, so a 30B dense model runs slower than a 3B-active MoE — though speculative decoding (DFlash 2, MTP, Eagle-3) can significantly boost throughput.",
        "MoE models (e.g. Qwen4 35B-A3B, NemoChonk Nano 95B-A7B): a label like `35B-A3B` or `95B-A7B` means 35–95B total weights stored, with only 3–7B active per token (typically 1–2 always-on shared experts plus a few routed specialists) — giving large-model knowledge at small-model decode speed.",
        "Memory vs. speed trade-off: dense models pack more capability per gigabyte of RAM or VRAM, while MoE models normally keep every expert loaded in memory — unless overflow experts are streamed via hybrid VRAM + RAM offloading (`llama.cpp` or Basalt on discrete GPUs) or SSD streaming (MoEShift on Apple Silicon).",
        "When to pick which: pick a dense model for maximum capability per GB of memory (e.g. 27B–30B on a 24–32 GB machine) or deep single-pass reasoning; pick an MoE for snappy tok/s in long coding-agent loops when you have the RAM/VRAM (or expert offloading) for the full pool.",
    ],
    tip: Some("Tip: Look at the active parameter count (the `A3B` / `A7B` suffix) to predict tok/s, and the total size to predict RAM or VRAM needed."),
    related: &["prefill-decode", "inference", "quantization", "moeshift", "basalt", "speculative", "hybrid-attention", "sparse-attention", "runtime"],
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
    related: &["runtime", "quantization", "gguf", "splash", "sparse-attention", "kv-cache"],
};

pub const SPLASH_CONCEPT: ConceptGuide = ConceptGuide {
    id: "splash",
    short_name: "Splash",
    category: ConceptCategory::Models,
    title: "What is Splash?",
    badge: "M3+ Speed",
    summary: "Splash (by Inco AI) is a specialized open-source inference engine built for Apple M3+ Macs that pairs precompiled Metal kernels with DFlash 2 block-diffusion speculative decoding.",
    details: &[
        "Built for peak Apple Silicon throughput: Splash uses model-specific Metal kernels, Neural Engine prefill, M5+ INT8 activations, automatic 4-bit KV (`nvfp4` on Qwen4, `q4_gs32_zpf16` on Muse Glimmer 1.5), live Energy Mode (`--gpu-share` / `POST /v1/gpu-share`), `--strict-thinking auto` tool-turn guards, and always-on DFlash 2 speculative decoding.",
        "On-demand download: Splash is not bundled with Agent Superviser. Choosing a Splash variant downloads the verified macOS binary automatically on first use, while `llama.cpp` remains the default.",
        "Trade-offs vs. GGUF: requires an Apple M3 or newer Mac running macOS 26.4+, only supports selected model families (Qwen4, Muse Glimmer 1.5, Qwen3.8, Qwen3.6, Inkling 2), needs extra disk/RAM for its DFlash 2 draft, and has fewer precision/add-on knobs than `llama.cpp`.",
    ],
    tip: Some("Tip: Expand a model card in Settings → Models → Add models to compare GGUF, MLX, Splash, and MoEShift variants side by side."),
    related: &["runtime", "gguf", "mlx", "moeshift", "dflash", "speculative"],
};

pub const MOESHIFT_CONCEPT: ConceptGuide = ConceptGuide {
    id: "moeshift",
    short_name: "MoEShift",
    category: ConceptCategory::Models,
    title: "What is MoEShift?",
    badge: "Low RAM",
    summary: "MoEShift is an open-source SSD-streaming Mixture-of-Experts inference engine for Apple Silicon that loads only the active experts on demand, running large 4-bit MoE models like Qwen4 35B-A3B (~5.5 GB RAM) and NemoChonk Nano 95B-A7B (~8.5 GB RAM) on 16 GB+ Macs.",
    details: &[
        "Run larger models on smaller Macs: instead of keeping every routed expert in unified memory (36 GB+ for Qwen4 35B-A3B, 64 GB+ for NemoChonk Nano 95B-A7B), MoEShift repacks routed experts once on disk and streams them read-only with Lookahead Expert Scheduling + a small protected Metal cache.",
        "Works on any Apple Silicon Mac (M1–M5): keeps RAM free for Xcode, Docker, and browsers and avoids macOS swap pressure during long sessions.",
        "Trade-offs vs. RAM-resident GGUF: requires extra SSD space for the one-time expert extraction (~56 GB total for Qwen4 35B-A3B, ~101 GB total for NemoChonk Nano 95B-A7B) and runs at SSD-streamed decode speeds rather than full unified-memory bandwidth.",
    ],
    tip: Some("Tip: First launch automatically prepares the SSD expert files once in pure Rust (no Python required), and reuses your existing GGUF shards if already downloaded."),
    related: &["runtime", "moe", "gguf", "engram", "kv-cache"],
};

pub const BASALT_CONCEPT: ConceptGuide = ConceptGuide {
    id: "basalt",
    short_name: "Basalt",
    category: ConceptCategory::Models,
    title: "What is Basalt?",
    badge: "Blackwell GPU",
    summary: "Basalt is an open-source local inference engine built specifically for NVIDIA Blackwell GPUs (RTX 50-series sm_120 and DGX/RTX Spark sm_121) using native NVFP4/MXFP4 kernels and hybrid VRAM + host RAM MoE offloading.",
    details: &[
        "Native Blackwell throughput: Basalt runs custom CUDA 13 kernels for NVFP4, MXFP4, and FP8/INT8/NVFP4 KV caches with built-in speculative drafters (MTP, DSpark, DFlash 2) and dynamic vision encoding across Qwen4, Muse Glimmer 1.5, Mistral 5 Nano, Qwen3.8, Inkling 2, and Gemma 4.",
        "Hybrid VRAM + RAM MoE offloading: hot projections and KV cache stay in VRAM while overflow Mixture-of-Experts weights stream from pinned host RAM, so 35B–95B MoE models run on 16–32 GB RTX 50-series GPUs.",
        "Self-contained `.basalt` packs & on-demand install: each `.basalt` pack bundles weights, tokenizer, chat template, vision projector, and drafter. Choosing a Basalt variant downloads the verified GitHub release and provisions its Python environment via `uv sync` automatically.",
    ],
    tip: Some("Tip: Requires Linux or Windows with an NVIDIA Blackwell GPU (sm_120/sm_121), R580+ driver, and CUDA 13."),
    related: &["runtime", "moe", "gguf", "quantization", "kv-cache", "speculative"],
};

pub const RUNTIME_CONCEPT: ConceptGuide = ConceptGuide {
    id: "runtime",
    short_name: "Inference Engine",
    category: ConceptCategory::Models,
    title: "What is an inference engine (runtime)?",
    badge: "Runtime",
    summary: "An inference engine (also called a runtime) is the local software (`llama.cpp` for GGUF, `mlx-lm` for MLX, `splash` for Splash, `moeshift` for MoEShift, `basalt` for NVIDIA Blackwell) that loads model weights into memory, runs GPU math for inference, and serves completions over localhost.",
    details: &[
        "Automatic selection: `llama-server` (from llama.cpp) is the default for GGUF models, `mlx_lm.server` runs MLX models, `splash` runs M3+ Splash models, `moeshift` streams MoE experts from SSD on Apple Silicon, and `basalt` runs `.basalt` packs on NVIDIA Blackwell GPUs. Picking a model variant chooses the right runtime automatically.",
        "Private behind the guard: engines bind strictly to `127.0.0.1` on a private port with an internal key. Harnesses talk to the safety guard, never directly to the raw model server.",
        "Weekly auto-updates: `llama.cpp`, `mlx-lm`, and any installed Splash, MoEShift, or Basalt runtime update in the background once a week into app storage without interrupting loaded models.",
    ],
    tip: Some("Tip: Check Settings → Models → On this Mac to see active runtime versions or trigger an immediate update check."),
    related: &["inference", "gguf", "mlx", "splash", "moeshift", "basalt", "harness", "kv-cache", "speculative"],
};

pub const PREFILL_DECODE_CONCEPT: ConceptGuide = ConceptGuide {
    id: "prefill-decode",
    short_name: "Prefill vs. Decode",
    category: ConceptCategory::Speed,
    title: "Prompt prefill vs. token decode",
    badge: "Speed",
    summary: "Every reply has two distinct speed phases: prompt prefill (reading your input in parallel before the first token appears) and token decode (writing the answer sequentially, one step at a time).",
    details: &[
        "Prompt prefill (`pp`, reading speed): processes all new input tokens — system prompt, read files, and tool outputs — in parallel via big GPU matrix multiplies. Because it's compute-bound, prefill runs at hundreds to thousands of tok/s and sets your time-to-first-token (TTFT).",
        "Token decode (`tg`, writing speed): generates output tokens sequentially, reading the active weights from memory on every single step. Because it's memory-bandwidth-bound, decode is much slower (typically tens to low hundreds of tok/s) — dense models read 100% of weights per token, while MoE models only read active experts.",
        "Impact of hybrid VRAM + RAM / SSD offloading: spilling overflow MoE experts from GPU VRAM into system RAM (`llama.cpp` / Basalt) or SSD (MoEShift) lets oversized models run on smaller GPUs, but host RAM has ~10× less bandwidth than GPU VRAM, noticeably reducing both decode tok/s and prefill speed.",
        "How to speed up each phase: keep conversations continuous for high KV-cache hit rates (skips repeat prefill on earlier turns), and use speculative decoding (DFlash 2, MTP, DSpark, Eagle-3, n-gram) to verify multiple drafted tokens per memory read (~1.5–2.5× faster decode with identical quality).",
    ],
    tip: Some("Tip: Agent Superviser remembers each model's observed decode tok/s and average tokens per task right in the Chat model picker so you can compare real-world speed at a glance."),
    related: &["inference", "moe", "kv-cache", "speculative", "dflash", "basalt", "moeshift"],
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
    related: &["prefill-decode", "inference", "token", "context-window", "hybrid-attention", "sparse-attention", "runtime", "quantization"],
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
        "Semantic navigation & refactoring: warm language servers power `definition`, `references`, `hover`, `workspace_symbol`, `diagnostics`, plus workspace-wide `rename` and `code_action` refactoring with atomic multi-file edits, approval gating, and `/undo` checkpoints.",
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
    related: &["git-worktrees", "harness", "context-window", "kv-cache", "safety-guard"],
};

pub const GIT_SOURCE_CONTROL_CONCEPT: ConceptGuide = ConceptGuide {
    id: "git-source-control",
    short_name: "Git & Branches",
    category: ConceptCategory::Core,
    title: "Why initialize Git source control?",
    badge: "Version control",
    summary: "Git tracks every change in your project folder as reversible snapshots (commits) and branches — giving you instant diffs, safe experimentation, undoable checkpoints, and one-click GitHub pull requests.",
    details: &[
        "Safe checkpoints & instant diffs: once a project uses Git, Agent Superviser shows live `+added / -removed` counts, a full side-by-side Diff Review Drawer (`⌘⇧D`), and per-file discard or selective commits.",
        "One-click Commit, Push & PR: click Ship (or Commit) in the Git bar and your loaded model can automatically write the commit message and PR summary, branch off `main` if needed, push, and open a GitHub PR.",
        "100% local until you push: initializing Git only creates a hidden `.git` folder inside your project — nothing is uploaded anywhere until you explicitly Publish or Push.",
    ],
    tip: Some("Tip: Click Initialize Git in the top bar of any non-Git folder to create a `main` branch and a starter `.gitignore` in one click."),
    related: &["git-worktrees", "subagents", "safety-guard"],
};

pub const GIT_WORKTREES_CONCEPT: ConceptGuide = ConceptGuide {
    id: "git-worktrees",
    short_name: "Git Worktrees",
    category: ConceptCategory::Core,
    title: "What is a per-thread Git worktree?",
    badge: "Isolated branch",
    summary: "A Git worktree creates a separate linked folder checked out to its own branch while sharing the same Git history — so a chat thread can edit, build, and test freely without touching your main project folder.",
    details: &[
        "Keep your main checkout clean: while a worktree thread works on `as/fix-login-...` in `~/.agent-superviser/worktrees/...`, your main folder stays untouched on `main` (and read-only to that thread's sandbox).",
        "Run parallel chats safely: work on two features or bug fixes in the same repo at the same time without chats overwriting each other's files or Git index.",
        "Ship directly from the thread: Diff Review, Commit, Push, and one-click PR in a worktree thread all target that thread's branch, and deleting the thread can cleanly remove the linked worktree.",
    ],
    tip: Some("Tip: Toggle \"New worktree\" in the composer footer before sending the first message of a new chat (available on Git projects using macOS sandbox)."),
    related: &["git-source-control", "subagents", "isolation-modes", "safety-guard"],
};

pub const COMPACTION_CONCEPT: ConceptGuide = ConceptGuide {
    id: "compaction",
    short_name: "Compaction",
    category: ConceptCategory::Core,
    title: "Context pruning & compaction",
    badge: "Long chats",
    summary: "Two-stage context management keeps long coding sessions well inside the model's context window without losing critical file definitions or architectural decisions.",
    details: &[
        "Stage 1 — epoch-scoped, fact-preserving pruning: stale bulky tool outputs and older `reasoning_content` turns are pruned in discrete epochs (keeping the KV-cache prefix stable instead of thrashing every turn) while deterministically keeping key symbol definitions (`Key defs`) and error signals.",
        "Stage 2 — cache-reusing & background compaction: when history approaches the configured `[compaction]` buffer headroom, Entropy reuses the warm KV-cache prefix when possible, pins your original request verbatim, and summarizes older turns with progressive shrink-retry and preserved `tasks` checklists.",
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
        "Reasoning effort & replay: choose Default, Off, Low, Medium, or High thinking effort per model. Entropy automatically replays active-turn `reasoning_content` for models that expect it (pruning older turns cleanly across epochs) while recovering mid-thought truncations.",
        "Dual-channel repetition & doom-loop guards: both Entropy and Superviser's proxy watch streaming `content` and `reasoning` channels to catch runaway token loops early, while `DoomLoopGuard` catches repeated call cycles, per-file edit failure streaks, and repeated normalized shell errors.",
        "Schema-aware tool repair: if a local model emits slightly malformed JSON arguments or text-embedded `<tool_call>` blocks, schema-aware repair heals them before execution and guard scanning.",
    ],
    tip: Some("Tip: Lower reasoning effort to Low or Medium on quick edits to save time and context window; raise to High for tricky debugging."),
    related: &["thought", "inference", "token", "context-window", "safety-guard"],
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
    related: &["isolation-modes", "decision-judge", "allowed-hosts", "harness", "workspace-trust", "persistent-shell", "runtime"],
};

pub const ISOLATION_MODES_CONCEPT: ConceptGuide = ConceptGuide {
    id: "isolation-modes",
    short_name: "Sandbox vs. Linux VM",
    category: ConceptCategory::Safety,
    title: "macOS sandbox vs. Linux VM — which should I choose?",
    badge: "Isolation",
    summary: "Both protect your Mac, but they sit at different points on the convenience-vs-isolation spectrum: macOS sandbox is instant and native; Linux VM gives the agent a completely separate Linux machine that only sees your project folder.",
    details: &[
        "Why choose Linux VM: runs commands in a lightweight Debian VM via Apple's `container` (Virtualization framework). Only your project folder (`/workspace`) is mounted — your Mac's home directory, other projects, and host apps aren't even visible inside the VM. Great for untrusted third-party repos, running `npm`/`pip` install scripts safely, or matching Linux server environments (case-sensitive paths, Linux tooling).",
        "Projects that fit a Linux VM: web backends & APIs, Python/Node/Go/Rust server & CLI projects, data scripts, and unfamiliar open-source repos you're auditing or experimenting with.",
        "Projects that fit macOS sandbox: Xcode / Swift / iOS / macOS / Metal apps (requires macOS frameworks), projects relying on your Mac's pre-installed toolchains, local stdio MCP servers, persistent shell (`/shell`), or fast day-to-day work on trusted repos. Seatbelt still blocks writes outside the project and hides credentials (`~/.ssh`, Keychains, browsers, cloud keys).",
    ],
    tip: Some("Tip: Start on macOS sandbox for native Mac/Xcode projects or instant startup; pick Linux VM for untrusted repos or Linux-targeted web/backend work (requires macOS 26+ and Apple's `container` installer)."),
    related: &["safety-guard", "allowed-hosts", "persistent-shell", "mcp"],
};

pub const DECISION_JUDGE_CONCEPT: ConceptGuide = ConceptGuide {
    id: "decision-judge",
    short_name: "Decision Judge",
    category: ConceptCategory::Safety,
    title: "When and how does the decision judge (d3-mini) work?",
    badge: "Second-opinion AI",
    summary: "The decision judge is a small, dedicated local safety model (`d3-mini`) that only steps in to review ambiguous (`WARN`) tool calls that the fast rule-based scanner flags as suspicious.",
    details: &[
        "Three-tier pipeline: (1) Every tool call is checked instantly by a deterministic local scanner (`ALLOW`, `WARN`, or `BLOCK`). (2) Clear `ALLOW` calls run immediately without touching the judge, and severe `BLOCK` calls are rejected outright. (3) Only middle-ground `WARN` calls are sent to `d3-mini`.",
        "How it decides: `d3-mini` reads your original request alongside the flagged tool call and judges whether the action actually serves what you asked for — catching subtle prompt injections or unexpected side effects.",
        "Lifecycle & timeout: when enabled, `d3-mini` starts automatically alongside your chat model (using extra RAM) and stays idle when no chat model is loaded. If it takes longer than 30 seconds, the optional fail-closed toggle decides whether to block the call.",
    ],
    tip: Some("Tip: Turn the judge on globally in Settings → Safety, or override it per project under Settings → Projects → Safety."),
    related: &["safety-guard", "allowed-hosts", "agent-tools", "runtime"],
};

pub const ALLOWED_HOSTS_CONCEPT: ConceptGuide = ConceptGuide {
    id: "allowed-hosts",
    short_name: "Network & Hosts",
    category: ConceptCategory::Safety,
    title: "How do Internet access & allowed websites work?",
    badge: "Network guard",
    summary: "When Internet access is turned on for a project, Web Search, URLs you paste in chat, search results, and standard package registries work automatically — you do not need to list sites manually.",
    details: &[
        "Why the guard checks hosts: to stop hidden prompt injections from silently exfiltrating your code to an unknown server, the guard checks every domain a tool call tries to contact.",
        "What's allowed automatically: any URL mentioned by you in chat, any URL returned by `web_search` or tool output, and common developer/package domains (GitHub, crates.io, npmjs, PyPI, docs sites, etc.).",
        "When to add Extra allowed domains: only if you want the agent to reach a specific private/internal site (like a company API or staging docs) via `curl` or `web_fetch` without you pasting its URL first.",
    ],
    tip: Some("Tip: Leave \"Extra allowed domains\" blank unless you see the guard blocking a specific internal site you want allowed."),
    related: &["web-search", "safety-guard", "decision-judge", "agent-tools"],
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
        "Safe defaults still work: harmless display preferences (such as `show_thinking`, `expand_tools`, restrictive `[toolset]` narrowing, or disabling background compaction) apply immediately while executable or security-sensitive fields (`[mcp.*]`, `[lsp.*]`, `[[hooks]]`, `[[tools]]`, `[toolset]`/`[model_tools]` widening, `worktree_setup_command`, `post_edit_check`, `persistent_shell`, `minimal_context`, `[compaction]` buffer/background overrides, `.entropy/SYSTEM.md`) stay gated.",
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
    &AGENT_TOOLS_CONCEPT,
    &WEB_SEARCH_CONCEPT,
    &MCP_CONCEPT,
    &LSP_CONCEPT,
    &SUBAGENTS_CONCEPT,
    &GIT_SOURCE_CONTROL_CONCEPT,
    &GIT_WORKTREES_CONCEPT,
    &COMPACTION_CONCEPT,
    &MEMORY_SKILLS_CONCEPT,
    &OFFLINE_KNOWLEDGE_CONCEPT,
    &THOUGHT_CONCEPT,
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
    &SPLASH_CONCEPT,
    &MOESHIFT_CONCEPT,
    &BASALT_CONCEPT,
    &RUNTIME_CONCEPT,
    &PREFILL_DECODE_CONCEPT,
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
    &ISOLATION_MODES_CONCEPT,
    &DECISION_JUDGE_CONCEPT,
    &ALLOWED_HOSTS_CONCEPT,
    &WORKSPACE_TRUST_CONCEPT,
    &PERSISTENT_SHELL_CONCEPT,
];

// --- Per-tool inline explainers shown on clickable tool verbs in Chat & Project Settings ---

pub const TOOL_WEB_SEARCH_GUIDE: ConceptGuide = ConceptGuide {
    id: "tool-web-search",
    short_name: "Web Search",
    category: ConceptCategory::Core,
    title: "Web search",
    badge: "Internet tool",
    summary: "Searches the live web on the model's behalf and returns matching page titles, URLs, and short snippets so the agent can look up current docs or facts.",
    details: &[
        "How it can search: the model itself is offline and has no browser. When it emits a `web_search` call, the harness sends the query to a search backend and feeds the text results back into context.",
        "Search backends: uses DuckDuckGo by default (no API key needed), or SearXNG, Firecrawl, Kagi, Brave, Tavily, or Exa via `/web-search <provider>` or `[web_search]` config.",
        "Guarded & opt-in: only exposed when Project Internet access and the \"Fetch and search web pages\" tool group are enabled (0 schema tokens when off), with SSRF protection and safety-guard checks.",
    ],
    tip: Some("Tip: Expand the row to inspect the returned search snippets, or switch providers with `/web-search <provider>`."),
    related: &["web-search", "agent-tools", "safety-guard"],
};

pub const TOOL_WEB_FETCH_GUIDE: ConceptGuide = ConceptGuide {
    id: "tool-web-fetch",
    short_name: "Web Fetch",
    category: ConceptCategory::Core,
    title: "Fetch web page",
    badge: "Internet tool",
    summary: "Downloads a specific web page or endpoint on the model's behalf, strips HTML clutter into readable text, and feeds it back into the conversation.",
    details: &[
        "How it works: the model cannot open URLs directly. The harness fetches the requested address (or uses Firecrawl `/v2/scrape` if configured), cleans the HTML into compact text, and bounds the response size.",
        "Safety checks: blocks private, loopback, and link-local IP addresses (SSRF protection), checks destination hosts against the safety guard, and only activates when Project Internet access and web tools are enabled.",
    ],
    tip: Some("Tip: For offline docs without internet access, add Wikipedia, MDN, or DevDocs in Settings → Knowledge."),
    related: &["web-search", "agent-tools", "safety-guard"],
};

pub const TOOL_GREP_GUIDE: ConceptGuide = ConceptGuide {
    id: "tool-grep",
    short_name: "Text Search (grep)",
    category: ConceptCategory::Core,
    title: "Search file contents (grep)",
    badge: "Local · Read-only",
    summary: "Searches text and regular-expression patterns across files inside your project folders without changing anything or sending code over the internet.",
    details: &[
        "How it works: the harness scans matching project files locally (respecting `.gitignore` and skipping binary/build clutter) and returns matching file paths, line numbers, and lines.",
        "Why agents search first: finding exact lines lets the agent jump straight to relevant code instead of reading entire files into its context window.",
    ],
    tip: Some("Tip: Strictly read-only and restricted to your project's allowed folders."),
    related: &["agent-tools", "context-window"],
};

pub const TOOL_GLOB_GUIDE: ConceptGuide = ConceptGuide {
    id: "tool-glob",
    short_name: "Find Files (glob)",
    category: ConceptCategory::Core,
    title: "Find files (glob)",
    badge: "Local · Read-only",
    summary: "Finds files and folders inside your project matching a filename pattern (like `**/*.rs` or `src/*.ts`) so the agent can map out your workspace.",
    details: &[
        "How it works: the harness walks your allowed project folders locally, skips ignored/generated directories, and returns matching relative paths to the model.",
        "Strictly read-only: only lists file paths inside allowed folders — never modifies files or uses the internet.",
    ],
    tip: None,
    related: &["agent-tools"],
};

pub const TOOL_SEARCH_GENERIC_GUIDE: ConceptGuide = ConceptGuide {
    id: "tool-search",
    short_name: "Search",
    category: ConceptCategory::Core,
    title: "Search",
    badge: "Read-only",
    summary: "Searches for matching files, code text, offline knowledge articles, or live web results depending on the tool called, then returns matching snippets to the model.",
    details: &[
        "How it works: the model itself can only output text. It emits a structured search query, and the harness runs the search against your project files, local offline libraries, or an enabled web search backend.",
        "Every search call is bounded to your project's enabled capabilities and checked by Agent Superviser's guard.",
    ],
    tip: Some("Tip: Expand the row to see the exact query and returned matches."),
    related: &["agent-tools", "web-search", "offline-knowledge"],
};

pub const TOOL_KNOWLEDGE_SEARCH_GUIDE: ConceptGuide = ConceptGuide {
    id: "tool-knowledge-search",
    short_name: "Offline Knowledge Search",
    category: ConceptCategory::Core,
    title: "Offline knowledge search",
    badge: "Offline · Zero VRAM",
    summary: "Searches your local offline Kiwix ZIM reference libraries (Wikipedia, MDN, DevDocs, ArchWiki) and Agent Guide Packs — 100% offline with zero extra GPU memory.",
    details: &[
        "How it works: queries the bundled localhost `kiwix-serve` server and local guide packs on your Mac, returning matching titles, book IDs, and short snippets.",
        "Verifiable citations: follow-up reads are tracked deterministically and displayed as inline `[1]` source cards under the reply.",
    ],
    tip: Some("Tip: Add or manage offline reference libraries in Settings → Knowledge."),
    related: &["offline-knowledge", "agent-tools"],
};

pub const TOOL_KNOWLEDGE_READ_GUIDE: ConceptGuide = ConceptGuide {
    id: "tool-knowledge-read",
    short_name: "Offline Knowledge Read",
    category: ConceptCategory::Core,
    title: "Offline knowledge read",
    badge: "Offline · Zero VRAM",
    summary: "Reads a guide or article from your local offline Kiwix libraries or Agent Guide Packs so the model can cite authoritative docs without guessing.",
    details: &[
        "100% offline & read-only: fetches the article strictly from localhost `kiwix-serve` or local guide packs — works even in Plan mode and offline (`LocalOnly`) projects.",
        "Every consulted article is recorded so you can inspect excerpts or open it in your browser from the Sources card.",
    ],
    tip: None,
    related: &["offline-knowledge", "agent-tools"],
};

pub const TOOL_READ_GUIDE: ConceptGuide = ConceptGuide {
    id: "tool-read",
    short_name: "Read File",
    category: ConceptCategory::Core,
    title: "Read file",
    badge: "Local · Read-only",
    summary: "Reads lines from a file inside your project's allowed folders and feeds them (with line numbers) into the model's context window.",
    details: &[
        "How it works: the model requests a path and optional line range—or `outline: true` on a file or directory for a compact symbol and module-doc summary. The harness checks that paths stay inside your project folders, reads bounded slices, and deduplicates unchanged re-reads.",
        "Strictly read-only: never modifies files and blocks sensitive locations outside the project (such as `~/.ssh`, Keychains, or credentials).",
    ],
    tip: Some("Tip: Click Open or your code editor button on the right side of a file row to jump straight to that file."),
    related: &["agent-tools", "context-window", "safety-guard"],
};

pub const TOOL_EDIT_GUIDE: ConceptGuide = ConceptGuide {
    id: "tool-edit",
    short_name: "Edit File",
    category: ConceptCategory::Core,
    title: "Edit file",
    badge: "Modifies files",
    summary: "Applies targeted search-and-replace edits to an existing file inside a writable project folder without rewriting the entire file.",
    details: &[
        "How it works: the model provides the exact old snippet and replacement text (or multiple hunks). The harness verifies the path is inside a writable project folder, applies the diff, and can run post-edit verification automatically.",
        "Reversible & guarded: Agent Superviser records checkpoints so you can `/undo` or Rewind changes, and can ask for your approval with a colored diff preview before applying.",
    ],
    tip: Some("Tip: Configure edit approvals in Settings → Projects → Capabilities, or switch to Plan mode for read-only chats."),
    related: &["agent-tools", "safety-guard", "lsp"],
};

pub const TOOL_WRITE_GUIDE: ConceptGuide = ConceptGuide {
    id: "tool-write",
    short_name: "Write File",
    category: ConceptCategory::Core,
    title: "Write file",
    badge: "Modifies files",
    summary: "Creates a new file, replaces an existing file's contents, or appends to it inside a writable project folder.",
    details: &[
        "How it works: the model supplies a relative path and file contents (or `append: true` to add to the end). The harness enforces writable folder boundaries before touching disk.",
        "Reversible & guarded: protected by project folder boundaries, pre-approval diff previews when enabled, and automatic Git-tree checkpoints for `/undo` and Rewind.",
    ],
    tip: Some("Tip: Expand the row to inspect the exact diff of what was written."),
    related: &["agent-tools", "safety-guard"],
};

pub const TOOL_DELETE_GUIDE: ConceptGuide = ConceptGuide {
    id: "tool-delete",
    short_name: "Delete File",
    category: ConceptCategory::Core,
    title: "Delete file",
    badge: "Modifies files",
    summary: "Deletes a file inside your project's writable folders.",
    details: &[
        "Boundary enforced: the harness and safety guard block deleting anything outside the project's writable folders.",
        "In built-in chats, checkpoints let you restore deleted files via `/undo` or Rewind.",
    ],
    tip: None,
    related: &["agent-tools", "safety-guard"],
};

pub const TOOL_MOVE_GUIDE: ConceptGuide = ConceptGuide {
    id: "tool-move",
    short_name: "Move File",
    category: ConceptCategory::Core,
    title: "Move or rename file",
    badge: "Modifies files",
    summary: "Moves or renames a file within your project's writable folders.",
    details: &[
        "Boundary enforced: both source and destination paths are checked so files cannot be moved outside the allowed project folders.",
    ],
    tip: None,
    related: &["agent-tools", "safety-guard"],
};

pub const TOOL_EXECUTE_GUIDE: ConceptGuide = ConceptGuide {
    id: "tool-execute",
    short_name: "Run Shell Command",
    category: ConceptCategory::Safety,
    title: "Run shell command",
    badge: "Sandboxed",
    summary: "Runs a terminal command inside your project's OS sandbox (to build code, run tests, check Git status, or use CLI tools) and returns its stdout/stderr to the model.",
    details: &[
        "Two layers of safety: Superviser's guard inspects the command first for dangerous patterns, blocked programs, or secret leaks (and asks for approval according to your project rules). Then the OS runs it inside a macOS Seatbelt sandbox or isolated Linux VM.",
        "Smart lifecycle & compaction: commands start fresh at the project root unless you opt into persistent shell (`/shell on`), noisy build/test logs are compacted, partial output is preserved on timeouts, and silent foreground commands auto-background after 45s inside the macOS sandbox instead of hanging.",
    ],
    tip: Some("Tip: Expand any Run row and click individual commands, subcommands, flags, or pipes (`|`, `&&`) for a plain-English breakdown."),
    related: &["safety-guard", "persistent-shell", "agent-tools"],
};

pub const TOOL_LSP_GUIDE: ConceptGuide = ConceptGuide {
    id: "tool-lsp",
    short_name: "Code Intelligence (LSP)",
    category: ConceptCategory::Core,
    title: "Code intelligence (LSP)",
    badge: "Local · LSP",
    summary: "Queries a local Language Server (`rust-analyzer`, `typescript-language-server`, `pyright`, `gopls`) for compiler errors, symbol definitions, references, and semantic `rename` / `code_action` refactoring.",
    details: &[
        "How it works: talks to the same background language server your IDE uses, returning exact symbol locations and diagnostics in milliseconds—and applying workspace-wide renames or quick-fixes atomically when edits are enabled.",
        "Runs strictly locally inside your workspace and never sends code online; mutating LSP edits are disabled in Plan mode and honor your project's approval policy.",
    ],
    tip: Some("Tip: Run `/check lsp` in Chat to switch post-edit verification to fast LSP diagnostics."),
    related: &["lsp", "agent-tools", "context-window"],
};

pub const TOOL_TASKS_GUIDE: ConceptGuide = ConceptGuide {
    id: "tool-tasks",
    short_name: "Tasks Checklist",
    category: ConceptCategory::Core,
    title: "Task checklist (tasks)",
    badge: "Planning",
    summary: "Creates and updates the structured step-by-step checklist shown above the composer so both you and the agent can track multi-step progress.",
    details: &[
        "How it works: the model updates item states (pending, in progress, blocked, done) without touching project files or running commands.",
        "Persists across long sessions: saved with the chat and preserved automatically across context compactions.",
    ],
    tip: Some("Tip: Click the Tasks strip above the composer or type `/tasks` to toggle it."),
    related: &["agent-tools", "compaction"],
};

pub const TOOL_MCP_GUIDE: ConceptGuide = ConceptGuide {
    id: "tool-mcp",
    short_name: "MCP Tool",
    category: ConceptCategory::Core,
    title: "MCP tool",
    badge: "External plug-in",
    summary: "Calls a tool, resource, or prompt exposed by an external Model Context Protocol (MCP) server you configured.",
    details: &[
        "How it works: the harness forwards the model's structured arguments to the connected local (stdio) or remote (HTTP) MCP server and feeds the server's response back into context.",
        "Respects project isolation: remote HTTP servers are blocked on offline (`LocalOnly`) projects, host stdio servers are blocked on Linux VM projects, and individual servers can be disabled per project.",
    ],
    tip: Some("Tip: Type `/mcp` in Chat to inspect connected servers, or toggle them in Settings → Projects → Capabilities."),
    related: &["mcp", "workspace-trust", "safety-guard"],
};

pub const TOOL_SWITCH_MODE_GUIDE: ConceptGuide = ConceptGuide {
    id: "tool-switch-mode",
    short_name: "Switch Mode",
    category: ConceptCategory::Core,
    title: "Switch mode",
    badge: "Harness state",
    summary: "Switches the agent's operating mode (for example between read-only planning and active editing).",
    details: &[
        "Controls which categories of tools the harness makes available on subsequent steps.",
    ],
    tip: None,
    related: &["harness", "agent-tools"],
};

pub const TOOL_PR_WATCH_GUIDE: ConceptGuide = ConceptGuide {
    id: "tool-pr-watch",
    short_name: "PR Watch",
    category: ConceptCategory::Core,
    title: "Pull request watch & CI automation",
    badge: "Host-side GitHub tool",
    summary: "Inspects GitHub pull requests, fetches failed CI logs, watches CI and review states in the background, and runs gated push-fix or merge actions on the host.",
    details: &[
        "Security boundary: all `gh` and `git push` operations execute on the host outside the agent's sandbox, so SSH keys and GitHub tokens are never exposed inside the sandbox.",
        "Read & watch tools (`pr_status`, `pr_ci_logs`, `watch_pull_request`, `unwatch_pull_request`) let the agent monitor CI checks, review requests, and merge conflicts without polling loops.",
        "Write actions (`pr_push_fix`, `pr_merge`) require your approval unless you explicitly opt in on that PR watch (auto-push / auto-merge).",
    ],
    tip: Some("Tip: Use the Watch pill in the Git toolbar or `/watch-pr` to choose whether automatic CI fixes run in the current thread or a new thread."),
    related: &["git-source-control", "agent-tools", "safety-guard"],
};

pub const TOOL_AUDIO_GUIDE: ConceptGuide = ConceptGuide {
    id: "tool-audio-speech",
    short_name: "Audio & Meetings",
    category: ConceptCategory::Core,
    title: "Local speech transcription & meeting transcripts",
    badge: "100% local · Zero FFmpeg",
    summary: "Lets the agent transcribe audio files in the workspace (`transcribe_audio`) and read live or saved meeting transcripts (`read_meeting_transcript`) using local Whisper or Parakeet V3 models with Silero VAD.",
    details: &[
        "Privacy & security: recording the microphone or system audio is strictly user-initiated from Desk mode; the agent can only read saved or live transcripts and transcribe files inside the project's allowed folders.",
        "Auto-detects models already downloaded by Handy in place without copying, and filters speech models by your selected language in Settings → Speech.",
        "In Git repositories, transcripts written to `meetings/` are automatically added to `.git/info/exclude` locally so recordings never leak into commits.",
    ],
    tip: Some("Tip: Switch to Desk mode (`/desk`) to record meetings, jot scratchpad notes, and summarize transcripts with `/meeting-notes`."),
    related: &["agent-tools", "safety-guard", "memory-skills"],
};

pub const TOOL_DOCUMENTS_GUIDE: ConceptGuide = ConceptGuide {
    id: "tool-documents-slides",
    short_name: "Documents & Slides",
    category: ConceptCategory::Core,
    title: "Page-cited document reading & native presentations",
    badge: "Pure Rust · Page citations",
    summary: "Lets the agent inspect, search, and read PDF, Word (.docx), PowerPoint (.pptx), Excel/ODS, and CSV files inside the project with exact page/slide/sheet citations, create native GPUI slide decks (`create_presentation`) with 16:9 vector PDF export, and export Markdown to `.docx`.",
    details: &[
        "Page-accurate provenance: every page, slide, or worksheet read via `read_document` is recorded deterministically with its exact page/slide number and quoted excerpt so you can double-check every claim directly from chat.",
        "Native Presentation Mode: decks created in `presentations/*.deck.json` support 8 curated visual & typographic styles, direct drag-and-drop image placement, interactive canvas layout editing (drag/resize images and text blocks), Metal GPUI charts/KPIs/tables, and instant 1:1 16:9 vector PDF export—without Python, Chromium, or LibreOffice.",
        "Strictly sandboxed: document reads and exports are confined to this project's allowed folders.",
    ],
    tip: Some("Tip: Open the Desk drawer's Docs or Slides tabs to summarize PDFs with page numbers or launch presentations full-screen."),
    related: &["agent-tools", "safety-guard", "offline-knowledge"],
};

pub const TOOL_GENERIC_GUIDE: ConceptGuide = ConceptGuide {
    id: "tool-generic",
    short_name: "Agent Tool",
    category: ConceptCategory::Core,
    title: "Agent tool call",
    badge: "Harness tool",
    summary: "A structured action requested by the model and executed by the harness (or a project-defined custom tool), with its text output fed back into the conversation.",
    details: &[
        "How it works: language models only output text. When the model needs to inspect or change something, it emits a structured tool call with arguments; the harness executes it behind Superviser's guard and sandbox and returns the output.",
        "Expand the row to inspect the tool's output and status.",
    ],
    tip: None,
    related: &["agent-tools", "harness", "safety-guard"],
};

/// Resolves the most specific plain-English [`ConceptGuide`] for a tool call based on its
/// raw tool name/title (e.g. `web_search`, `grep`, `knowledge_search`, `write`, `lsp`, `tasks`,
/// `mcp__*`) and normalized kind (`read`, `edit`, `delete`, `move`, `search`, `execute`, `fetch`,
/// `think`, `switch_mode`).
pub fn resolve_tool_guide(
    kind: &str,
    raw_name: Option<&str>,
    raw_title: Option<&str>,
) -> &'static ConceptGuide {
    let inspect = |s: &str| -> Option<&'static ConceptGuide> {
        let lower = s.trim().to_ascii_lowercase();
        if lower.is_empty() {
            return None;
        }
        // Check Superviser's own offline knowledge MCP/built-in tools first so they aren't
        // misclassified as generic MCP or generic search/read tools.
        if lower == "knowledge_search"
            || lower.ends_with("__knowledge_search")
            || lower.ends_with(":knowledge_search")
        {
            return Some(&TOOL_KNOWLEDGE_SEARCH_GUIDE);
        }
        if lower == "knowledge_read"
            || lower.ends_with("__knowledge_read")
            || lower.ends_with(":knowledge_read")
        {
            return Some(&TOOL_KNOWLEDGE_READ_GUIDE);
        }
        if matches!(
            lower.as_str(),
            "pr_status"
                | "pr_ci_logs"
                | "watch_pull_request"
                | "unwatch_pull_request"
                | "pr_push_fix"
                | "pr_merge"
        ) || lower.ends_with("__pr_status")
            || lower.ends_with("__pr_ci_logs")
            || lower.ends_with("__watch_pull_request")
            || lower.ends_with("__unwatch_pull_request")
            || lower.ends_with("__pr_push_fix")
            || lower.ends_with("__pr_merge")
            || lower.ends_with(":pr_status")
            || lower.ends_with(":pr_ci_logs")
            || lower.ends_with(":watch_pull_request")
            || lower.ends_with(":unwatch_pull_request")
            || lower.ends_with(":pr_push_fix")
            || lower.ends_with(":pr_merge")
        {
            return Some(&TOOL_PR_WATCH_GUIDE);
        }
        match lower.as_str() {
            "transcribe_audio" | "read_meeting_transcript" => Some(&TOOL_AUDIO_GUIDE),
            "inspect_document"
            | "read_document"
            | "read_document_image"
            | "search_document"
            | "inspect_image"
            | "create_presentation"
            | "export_docx" => Some(&TOOL_DOCUMENTS_GUIDE),
            "web_search" | "websearch" | "search_web" => Some(&TOOL_WEB_SEARCH_GUIDE),
            "web_fetch" | "webfetch" | "fetch_url" | "read_url_content" => {
                Some(&TOOL_WEB_FETCH_GUIDE)
            }
            "grep" | "grep_search" | "ripgrep" | "rg" => Some(&TOOL_GREP_GUIDE),
            "glob" | "find_by_name" | "find_files" | "list_dir" => Some(&TOOL_GLOB_GUIDE),
            "lsp" | "diagnostics" | "workspace_symbol" => Some(&TOOL_LSP_GUIDE),
            "read" | "read_file" | "view_file" => Some(&TOOL_READ_GUIDE),
            "write" | "write_file" | "create_file" => Some(&TOOL_WRITE_GUIDE),
            "edit" | "edit_file" | "multiedit" | "patch" | "apply_patch" | "notebookedit" => {
                Some(&TOOL_EDIT_GUIDE)
            }
            "delete" | "delete_file" | "remove_file" => Some(&TOOL_DELETE_GUIDE),
            "move" | "move_file" | "rename_file" => Some(&TOOL_MOVE_GUIDE),
            "bash" | "shell" | "local_shell" | "run_command" | "terminal" | "exec_command" => {
                Some(&TOOL_EXECUTE_GUIDE)
            }
            "tasks" | "todo" | "todo_write" | "todowrite" => Some(&TOOL_TASKS_GUIDE),
            "subagent" | "task" | "agent" | "invoke_subagent" => Some(&SUBAGENTS_CONCEPT),
            "mcp_call" | "mcp_discover" | "mcp_resource" | "mcp_prompt" => Some(&TOOL_MCP_GUIDE),
            "think" => Some(&THOUGHT_CONCEPT),
            "switch_mode" => Some(&TOOL_SWITCH_MODE_GUIDE),
            _ if lower.starts_with("mcp__") || lower.starts_with("mcp_") => Some(&TOOL_MCP_GUIDE),
            _ => None,
        }
    };

    if let Some(name) = raw_name
        && let Some(guide) = inspect(name)
    {
        return guide;
    }
    if let Some(title) = raw_title
        && let Some(guide) = inspect(title)
    {
        return guide;
    }

    match kind.trim().to_ascii_lowercase().as_str() {
        "read" => &TOOL_READ_GUIDE,
        "edit" => &TOOL_EDIT_GUIDE,
        "delete" => &TOOL_DELETE_GUIDE,
        "move" => &TOOL_MOVE_GUIDE,
        "search" => &TOOL_SEARCH_GENERIC_GUIDE,
        "execute" => &TOOL_EXECUTE_GUIDE,
        "fetch" => &TOOL_WEB_FETCH_GUIDE,
        "think" => &THOUGHT_CONCEPT,
        "switch_mode" => &TOOL_SWITCH_MODE_GUIDE,
        _ => &TOOL_GENERIC_GUIDE,
    }
}

/// Maps a Project Settings [`TOOL_GROUPS`] key (`"commands"`, `"edits"`, `"web"`, `"knowledge"`,
/// `"pr"`, `"subagents"`) to its corresponding plain-English explainer.
pub fn tool_group_guide(key: &str) -> Option<&'static ConceptGuide> {
    match key {
        "commands" => Some(&TOOL_EXECUTE_GUIDE),
        "edits" => Some(&TOOL_EDIT_GUIDE),
        "web" => Some(&WEB_SEARCH_CONCEPT),
        "knowledge" => Some(&OFFLINE_KNOWLEDGE_CONCEPT),
        "audio" => Some(&TOOL_AUDIO_GUIDE),
        "documents" => Some(&TOOL_DOCUMENTS_GUIDE),
        "pr" => Some(&TOOL_PR_WATCH_GUIDE),
        "subagents" => Some(&SUBAGENTS_CONCEPT),
        _ => None,
    }
}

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
    hover_text_color: Hsla,
    hover_underline_color: Hsla,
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
        let hover_text_color = self.hover_text_color;
        let hover_underline_color = self.hover_underline_color;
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
            .when(self.selected, move |d| {
                d.bg(hover_bg)
                    .text_color(hover_text_color)
                    .border_color(hover_underline_color)
            })
            .hover(move |d| {
                d.bg(hover_bg)
                    .text_color(hover_text_color)
                    .border_color(hover_underline_color)
            })
            .child(self.label)
    }
}

/// Renders an inline clickable term with an accent dashed underline that opens an explainer [`Popover`].
pub fn concept_popover(
    id: impl Into<SharedString>,
    term: impl Into<SharedString>,
    concept: &'static ConceptGuide,
    text_size: Pixels,
    font_weight: FontWeight,
    p: Palette,
) -> impl IntoElement {
    inline_explainer_popover(
        id,
        term,
        concept,
        None,
        text_size,
        font_weight,
        p.accent,
        p.accent.opacity(0.75),
        p,
    )
}

/// Renders an inline clickable term with custom resting colors (for quiet labels like `Thought`,
/// `Search`, `Read`, `Edit`, `Run` inside the chat transcript) that highlights on hover and opens
/// an explainer [`Popover`], optionally showing a live context note (e.g. active search provider
/// or sandbox mode).
#[allow(clippy::too_many_arguments)]
pub fn inline_explainer_popover(
    id: impl Into<SharedString>,
    term: impl Into<SharedString>,
    concept: &'static ConceptGuide,
    context_note: Option<SharedString>,
    text_size: Pixels,
    font_weight: FontWeight,
    text_color: Hsla,
    underline_color: Hsla,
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
        text_color,
        underline_color,
        hover_text_color: p.accent,
        hover_underline_color: p.accent.opacity(0.85),
        hover_bg: p.chip,
        selected: false,
    };

    // Stop click propagation above Popover so enclosing clickable cards or rows (such as Setup
    // mode cards or collapsible chat work items) don't toggle when clicking an inline explainer.
    div()
        .id(SharedString::from(format!("{id_str}-wrap")))
        .flex_shrink_0()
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
                .content(move |_, window, _| {
                    let note = context_note.clone();
                    let max_h = px((window.viewport_size().height.as_f32() - 120.0).clamp(180.0, 440.0));
                    div()
                        .id(SharedString::from(format!("{id_str}-scroll")))
                        .w(px(340.0))
                        .max_h(max_h)
                        .overflow_y_scroll()
                        .pr_1()
                        .child(
                            v_flex()
                                .w_full()
                                .gap_2()
                                .child(render_concept_body(concept, p))
                                .when_some(note, |col, note| {
                                    col.child(
                                        div()
                                            .px_2()
                                            .py_1()
                                            .rounded(px(5.0))
                                            .bg(p.chip)
                                            .border_1()
                                            .border_color(p.line)
                                            .text_xs()
                                            .text_color(p.muted)
                                            .child(note),
                                    )
                                }),
                        )
                }),
        )
}

/// Renders the structured body of a [`ConceptGuide`] (shared by popovers and inline disclosures).
pub fn render_concept_body(concept: &'static ConceptGuide, p: Palette) -> impl IntoElement {
    v_flex()
        .w_full()
        .min_w_0()
        .gap_2()
        .child(
            h_flex()
                .w_full()
                .justify_between()
                .items_start()
                .gap_2()
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_sm()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.text)
                        .child(concept.title),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .child(Tag::secondary().small().child(concept.badge)),
                ),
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
            "Runs directly on Apple Silicon unified Metal memory with zero CPU↔GPU copies via the managed mlx-lm runtime (installed automatically on first use).",
        ),
        ModelFormat::Gguf => (
            "GGUF",
            p.chip,
            p.line,
            p.muted,
            "GGUF · llama.cpp",
            "Portable quantized format supporting saved disk conversations, vision projectors, and lossless speculative decoding (MTP, DSpark, n-gram).",
        ),
        ModelFormat::Splash => (
            "Splash",
            p.warn.opacity(0.16),
            p.warn.opacity(0.45),
            p.warn,
            "Splash · M3+ Apple Silicon",
            "Model-specific Metal kernels + DFlash 2 speculative decoding for maximum speed on M3+ Macs (macOS 26.4+). Downloaded on demand on first use.",
        ),
        ModelFormat::Moeshift => (
            "MoEShift",
            p.good.opacity(0.16),
            p.good.opacity(0.45),
            p.good,
            "MoEShift · SSD expert streaming",
            "Streams routed MoE experts from SSD on demand on any Apple Silicon Mac so 4-bit Qwen4 35B-A3B runs in ~5.5 GB RAM (needs ~56 GB SSD).",
        ),
        ModelFormat::Basalt => (
            "Basalt",
            p.good.opacity(0.16),
            p.good.opacity(0.45),
            p.good,
            "Basalt · NVIDIA Blackwell GPU",
            "Native NVFP4/MXFP4 Blackwell CUDA kernels with hybrid VRAM + host RAM MoE offloading, built-in drafters, and dynamic vision.",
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

    #[test]
    fn resolves_specific_and_fallback_tool_guides() {
        assert_eq!(
            resolve_tool_guide("search", Some("web_search"), Some("web_search")).id,
            TOOL_WEB_SEARCH_GUIDE.id
        );
        assert_eq!(
            resolve_tool_guide("search", Some("search_web"), None).id,
            TOOL_WEB_SEARCH_GUIDE.id
        );
        assert_eq!(
            resolve_tool_guide("search", Some("grep"), Some("grep")).id,
            TOOL_GREP_GUIDE.id
        );
        assert_eq!(
            resolve_tool_guide("search", Some("glob"), None).id,
            TOOL_GLOB_GUIDE.id
        );
        assert_eq!(
            resolve_tool_guide("search", Some("lsp"), None).id,
            TOOL_LSP_GUIDE.id
        );
        assert_eq!(
            resolve_tool_guide(
                "search",
                Some("mcp__superviser-knowledge__knowledge_search"),
                None
            )
            .id,
            TOOL_KNOWLEDGE_SEARCH_GUIDE.id
        );
        assert_eq!(
            resolve_tool_guide(
                "read",
                Some("superviser_knowledge:knowledge_read"),
                None
            )
            .id,
            TOOL_KNOWLEDGE_READ_GUIDE.id
        );
        assert_eq!(
            resolve_tool_guide("search", Some("mcp_discover"), None).id,
            TOOL_MCP_GUIDE.id
        );
        assert_eq!(
            resolve_tool_guide("other", Some("mcp__github__list_issues"), None).id,
            TOOL_MCP_GUIDE.id
        );
        assert_eq!(
            resolve_tool_guide("search", None, None).id,
            TOOL_SEARCH_GENERIC_GUIDE.id
        );
        assert_eq!(
            resolve_tool_guide("edit", Some("write"), None).id,
            TOOL_WRITE_GUIDE.id
        );
        assert_eq!(
            resolve_tool_guide("edit", Some("edit"), None).id,
            TOOL_EDIT_GUIDE.id
        );
        assert_eq!(
            resolve_tool_guide("execute", Some("bash"), None).id,
            TOOL_EXECUTE_GUIDE.id
        );
        assert_eq!(
            resolve_tool_guide("fetch", Some("web_fetch"), None).id,
            TOOL_WEB_FETCH_GUIDE.id
        );
        assert_eq!(
            resolve_tool_guide("other", Some("tasks"), None).id,
            TOOL_TASKS_GUIDE.id
        );
        assert_eq!(
            resolve_tool_guide("other", Some("watch_pull_request"), None).id,
            TOOL_PR_WATCH_GUIDE.id
        );
        assert_eq!(
            resolve_tool_guide("other", Some("mcp__superviser-pr__pr_ci_logs"), None).id,
            TOOL_PR_WATCH_GUIDE.id
        );
        assert_eq!(
            resolve_tool_guide("other", Some("subagent"), None).id,
            SUBAGENTS_CONCEPT.id
        );
        assert_eq!(
            resolve_tool_guide("think", None, None).id,
            THOUGHT_CONCEPT.id
        );
        assert_eq!(
            resolve_tool_guide("delete", None, None).id,
            TOOL_DELETE_GUIDE.id
        );
        assert_eq!(
            resolve_tool_guide("move", None, None).id,
            TOOL_MOVE_GUIDE.id
        );
        assert_eq!(
            resolve_tool_guide("switch_mode", None, None).id,
            TOOL_SWITCH_MODE_GUIDE.id
        );
        assert_eq!(
            resolve_tool_guide("other", Some("custom_linter"), None).id,
            TOOL_GENERIC_GUIDE.id
        );
    }

    #[test]
    fn every_project_tool_group_has_an_explainer() {
        for group in superviser_core::project::TOOL_GROUPS {
            assert!(
                tool_group_guide(group.key).is_some(),
                "missing tool_group_guide for TOOL_GROUPS key `{}`",
                group.key
            );
        }
    }
}
