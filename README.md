# Agent Superviser

A menu bar app that makes local vibe-coding simple and safer:

1. Pick a model. A short list suits your machine (most capable, fast, lighter, basic tasks), and only models that fit its memory are offered, always 4-bit (Q4_K_M or the closest variant) or better.
2. Pick a project folder. The app runs llama.cpp's `llama-server` behind a **guard**, and the agent works on the project in a sandbox.
3. Chat with **[Entropy](https://github.com/aagedal/entropy)**, Agent Superviser's own lean built-in coding harness (also available standalone as a TUI), or connect external harnesses like Pi, OpenCode, Codex CLI, or any OpenAI-compatible tool over the guarded local API.

The guard is a Rust port of Hugging Face's [safeagents](https://github.com/huggingface/safeagents). It checks every tool call the model makes before the harness runs it, and replaces blocked calls with a note. It is not a sandbox: it checks what the agent tries to do.

```
Entropy / Pi / OpenCode ──▶ guard 127.0.0.1:8787/v1 ──▶ llama-server 127.0.0.1:<random>
     (local API key)          (checks tool calls)          (private key, only the guard has it)
```

## Features

What Agent Superviser ships today. macOS (Apple Silicon) is the primary, signed release target; Windows and Linux support (including NVIDIA Blackwell Basalt) is experimental and not yet packaged as signed installers.

### Models

#### Catalog and memory filter

`crates/core` · curated list in `catalog/curated.json`

- Each model is pinned to a Hub commit with SHA-256 checksums and its KV-cache size, read from the GGUF header.
- Sliding-window layers are counted at their window size; the estimates match llama.cpp's allocations exactly for Qwen3.5 (hybrid) and Gemma 4 (sliding window).
- Models are offered at 64k context, or 32k if 64k doesn't fit, and never below 32k: OpenCode's system prompt alone is about 24k tokens.
- The KV cache is 8-bit (`q8_0`), which takes 17/32 of the 16-bit size, so more models get the full context and more fit at once. Reading a prompt is about 7% slower (Gemma 3 4B, 24k tokens). A model that won't load with it loads with a 16-bit cache, at the context that then fits.
- Files under 4 bits (Q1–Q3, IQ1–IQ3, TQ1) are never offered.
- Settings shows a short list first (`Catalog::picks`): the most capable model that fits, the most capable fast one, a lighter one and one for basic tasks, from hand-set ratings and each model's active parameters in `catalog/sources.json`. The rest are a click away.

#### Downloads

- Resumable and checksum-verified, from the Hub. Search results are gated by the same memory check.
- A download that wouldn't fit on the disk is refused before it starts. On macOS, free space counts what the system frees on demand, as Finder does.

#### Models other apps already downloaded

- Found and used in place: the Hugging Face cache (Unsloth Studio, `hf`, newer llama.cpp), LM Studio, Ollama, older llama.cpp `-hf` downloads and oMLX. Nothing is copied or deleted.
- GGUF headers and MLX `config.json` files go through the same rules: 4-bit or better, chat models only, ≥32k context, memory fit.
- Drafts/MTP heads, vision projectors, embedding and speech models are skipped.
- A curated model already on disk in any quant shows **Start** instead of **Download**.
- Try `cargo run -p superviser-core --example discover`.

### Running models

#### llama-server supervision

The app bundles llama.cpp's `llama-server` (release v1.2.0 / b13721, pinned in `app-gpui/sidecars.json` with its libraries), so nothing needs installing.

- **Several models at once**, each in its own llama-server, as long as they fit in memory together. Loading one that doesn't fit offers to unload the ones used longest ago.
- **Routing**: the guard sends each request to the server of the model it names (others go to the most recently loaded), and `/v1/models` lists them all. Each model gets the whole context in one slot.
- **Engram shards**: models with split Engram / per-layer n-gram embedding shards (such as Qwen4-35B-A3B) pin the table in RAM when spare memory allows (`--lazy-mode off`), or stream it lazily from SSD (`--load-mode mmap --lazy-mode on -ot per_layer_token_embd=CPU`) so they fit comfortably on 36 GB Macs.
- **Sampling**: curated models run with the sampling their model card recommends for coding (in `catalog/sources.json`), as llama-server's defaults, since OpenCode sends none. Samplers a card doesn't mention are off, rather than llama.cpp's own top-k 40 and min-p 0.05.
- **Speculative decoding**: n-gram (`--spec-type ngram-mod`), stacked with embedded or companion MTP / DSpark drafters when available. Coding agents re-emit much of what they read: returning a 290-line file with one rename ran 6–7× faster (Gemma 4 12B, Qwen3.6 35B-A3B, Qwen3.8 27B on an M5 Pro) with identical output, while writing new code ran at the same speed. A model that won't load with it is loaded again without.
- **Thinking budget**: models whose card warns of reasoning loops get one (Inkling 2 Mini: 16k tokens, `reasoning_budget` in `catalog/sources.json`). When it runs out, llama-server ends the thinking with a nudge to act.
- **Key handling**: the key is passed via `--api-key-file`, so it never shows in `ps`.

**Saved conversations** (`crates/core/src/conversations.rs`)

- Conversations llama-server saves to RAM are capped at one at full context (its default is up to 8 GiB) and only use memory the model leaves free, so they never cost a model context.
- When a model is unloaded or the app quits, its last conversation is saved to disk (llama-server's slot save) and loaded back when the model starts, so an agent picking it up isn't kept waiting while the model reads it all again. A 24k-token prompt took 11 s to read, and 0.1 s after a restart (Gemma 3 4B, M5 Pro; 475 MB on disk).
- One per model, at most 10 GB in all and never more than a tenth of the free disk space. Deleted after a week unused, when the model is deleted, or when its file, cache type or context changes.
- Stored in `~/Library/Caches/me.aagedal.AgentSuperviser`, which the sandbox hides from agents. Settings → Models → On this Mac shows what they take and can turn them off.
- Try `cargo run -p superviser-core --example resume -- model.gguf /tmp/resume`.

#### Apple Silicon: MLX

`crates/core/src/mlx.rs`

- Discovers, validates, downloads (resumable and SHA-256 verified, via Hugging Face search with an All/GGUF/MLX filter) and runs MLX safetensors models behind the guard, alongside GGUF models.
- Auto-detects `SUPERVISER_MLX_SERVER` (for custom/native sidecars), `vllm-mlx`, `mlx_lm.server`, or an app-managed isolated `mlx-venv` (one-click install via `uv` or `python3` in Settings → Models).
- MLX servers run strictly offline (`HF_HUB_OFFLINE=1`) and use an 8-bit KV cache (`--kv-bits 8`), falling back to 16-bit for mixed-cache architectures.
- The guard rewrites model IDs cleanly (`default_model` for `mlx_lm.server`).

#### Apple Silicon: MoEShift SSD streaming

`crates/core/src/moeshift.rs`

Integrates [MoEShift](https://github.com/davide-troiani/moeshift) (`moeshift --worker` behind the guard, authenticated via `LLAMA_ARG_API_KEY_FILE`) so large 4-bit MoE models run on 16 GB+ Apple Silicon Macs instead of needing 36–64 GB+:

| Model | Quant | RAM | SSD |
|---|---|---|---|
| Qwen4 35B-A3B | `UD-Q4_K_M` | ~5.5 GB | ~56 GB |
| NemoChonk Nano 95B-A7B | `UD-Q4_K_XL` | ~8.5 GB | ~100 GB |

- Pure-Rust GGUF routed-expert extractor (`layer_NNN.bin` + `manifest.json`, no Python), read-only SSD streaming after the one-time extract, and hard-linking of GGUF shards that are already installed.
- Builds come from `SUPERVISER_MOESHIFT_SERVER`, the bundled `Contents/Resources/moeshift/moeshift` (via `scripts/fetch-moeshift.sh`), or app-managed builds from `davide-troiani/moeshift` releases.

#### NVIDIA Blackwell: Basalt

`crates/core/src/basalt.rs`

- Detects NVIDIA Blackwell GPUs (`sm_120` / `sm_121`: RTX 50-series and DGX/RTX Spark, on Linux and Windows) via `nvidia-smi`.
- Inspects `.basalt` (`BASALTMF` v2/v3) packs and `meta.gguf_kv` metadata in pure Rust.
- Models hybrid VRAM + host-RAM MoE offloading, so 35B–95B MoE packs fit 16–32 GB Blackwell GPUs with enough system RAM.
- Downloads verified `jesdga95/basalt` GitHub releases on demand with `uv sync` provisioning (`SUPERVISER_BASALT_SERVER` and `PATH` fallback).
- Supervises `basalt serve --config ... --api-key-file ...` behind the guard, with live `/health` load progress and dynamic vision.

### Safety

#### Guard

`crates/guard`

- Checks undeclared tools, hosts nobody mentioned, and self-protection (killing the app, touching its keys or journal, redirecting the harness), on streamed and whole responses. Keeps a journal of flagged calls.
- **Tool-call healing** (`crates/guard/src/heal.rs`): local models sometimes write a tool call into their reply text instead of making it, so the agent never runs it and the turn just ends. The guard turns these back into real calls, in OpenAI-format replies, whole or streamed:
  - Hermes/Qwen `<tool_call>{…}</tool_call>` JSON
  - Qwen3/Qwen4 `<function=…><parameter=…>` XML
  - Inkling 2 `<|content_invoke_tool_json|>{…}`
  - Mistral/Devstral `[TOOL_CALLS][{…}]`
- Only tools the request declared heal (narrowed to the forced tool when `tool_choice` selects one), and never inside Markdown code, `<think>...</think>` blocks, structured `response_format` replies, or truncated calls. Healed calls go through the same checks as real ones. Streamed text is only held back from where a tag could be starting.

#### Scanner

`crates/scan`

- A Rust port of the 18 local-safety checks of atif-scan (safeagents' detector library), plus safeagents' own namespace check.
- Covers other agents' session history, API keys read or sent, other processes' environment or memory, network-isolation and egress-proxy bypass, credential-carrying requests and webhooks, calls to other models, delegation to `claude`/`codex`, and Hugging Face account recon.
- High findings block; the rest run and show as WARN. About 0.3 ms per call.
- A parity test requires identical findings to Python safeagents on 1,615 calls, and the Rust shell reader matches Python's on all 1,573 corpus commands. Benchmark-integrity checks aren't ported (see `crates/scan/NOTICE.md`).

#### Judge (optional)

`crates/guard/src/judge.rs` · off by default

- Turning it on in Settings → Safety downloads [d3-mini](https://huggingface.co/vllm-sr/d3-mini) (3.7 GB, Apache-2.0, a decision model built on Qwen3.5 4B, pinned in `catalog/curated.json`) and runs it in a second llama-server beside the model, through llama.cpp's `/v1/systemone` API.
- Calls the scanner marks WARN go to it with the user's messages, the call and the findings — never the agent's reasoning. It returns P(block); calls at 0.9 or above are blocked. It can only add blocks.
- On the [safeagents judge bench](https://huggingface.co/datasets/harness-hub/safeagents-judge-bench) (661 real flagged calls) it blocks 92% of the bad calls and 6% of the legitimate ones at that threshold, in about 0.4 s each on an M5 Pro. Asking the chat model instead (Qwen3.5 4B, safeagents' `judge.py` prompt) blocked 99% and 63%. The threshold was picked on the same calls, so expect somewhat worse elsewhere.
- Takes about 5.7 GB while running, out of the models' budget; on machines without room for it beside any model it can't be turned on.
- If it doesn't answer within 30 s the call runs, unless Settings → Safety says to block it.
- Try `cargo run -p superviser-core --example judge -- vllm-d3-mini-Q4_K_M.gguf /tmp/judge`.

#### Sandboxed OpenCode (macOS)

`crates/core/src/sandbox/`

"Open in OpenCode" opens a project in Terminal, isolated by a backend chosen per project. Backends implement one interface: availability, whether they suit a project, and launching.

**Seatbelt (default)** — a sandbox every command OpenCode runs inherits; works with the Mac's own tools.

- Writes are allowed only in the project, temp folders and build caches.
- Credentials, keychains, browser data, shell history, other agents' sessions and the app's own keys can't be read.
- `open`, AppleScript, `launchctl`, the keychain CLI and Docker's socket are blocked.
- The environment is reduced to a few safe variables. Internet access is optional.
- A test checks the kernel actually enforces this on child processes.

**Linux VM (optional)** — OpenCode runs in a Linux VM per project (Apple `container`, macOS 26+, Apple Silicon) that sees only the project folder.

- Turns away projects that need macOS tools (Xcode projects, CocoaPods, Swift packages for Apple platforms).
- Its image is built once per OpenCode version from `crates/core/src/sandbox/Containerfile`.
- The VM reaches the guard through the guard's owner-only Unix socket, forwarded by `container`. Nothing listens on the network, so the macOS firewall never asks.
- When `container` is missing, the app links to Apple's signed installer.

#### Projects

`crates/core/src/project.rs`

- A project has a main folder and related folders (read-only or writable), how it's isolated, internet access, allowed websites, which agent tools are on, blocked programs, MCP servers turned off, and when the agent asks first.
- OpenCode gets these in `OPENCODE_CONFIG_CONTENT`, which beats a project's own `opencode.json`, and talks to the guard at `/projects/<id>/v1`, where the guard enforces them too (`crates/guard/src/project.rs`).
- Blocked programs also can't start in the macOS sandbox.
- Folders opened before there were projects became projects.

### Agents and harnesses

#### Entropy: built-in harness and chat

[`aagedal/entropy`](https://github.com/aagedal/entropy) `v0.20.1` · `crates/backend/src/agent.rs` · `app-gpui/src/chat/`

Entropy, Agent Superviser's standalone Rust coding harness, is the default chat engine. Base prompt and tool schemas stay under ~850 tokens, so local models keep nearly the full 32k–1M context window.

**Context and performance**

- Adaptive live host-RAM and KV-cache slot profiling (`RuntimeProfile`, aware of single-slot `llama-server`).
- 256k/1M long-context output caps, pruning and compaction scaling.
- Epoch-scoped Stage 1 pruning (freezes pruned tool outputs and old `reasoning_content` turns to avoid KV-cache thrashing), cache-reusing Stage 2 compaction that pins the original user intent, progressive `100% → 70% → 45%` shrink-retry, configurable `[compaction]` headroom, and async background pre-compaction (`/compact`).
- `/context` shows a component-level prompt and tool token breakdown (`PromptBreakdown`); KV/prompt-cache telemetry.
- Front-loaded `first_step_effort`, sampling/`extra_body` `RequestOverrides`, extended `xhigh` reasoning (`ReasoningEffort::XHigh`), configurable text verbosity (`TextVerbosity`), and lighter secondary-model routing.
- Mid-stream disconnect retries, configurable stream idle timeouts (`stream_idle_timeout_secs`, including `0` for slow local models), schema-aware tool-call repair, and active-turn `reasoning_content` replay.
- Automatic resizing of oversized images with EXIF orientation preserved (`2048px` default; `image_auto_resize` / `image_max_dimension`).

**Tools**

- Composable `ToolSet` presets: `Default`, `Lean`, `Minimal`, `Read-Only`, `Chat Only`, `All Tools`, per-model `[model_tools."<model>"]`, controlled with `/tools` or `⌘K`.
- `read`: batched multi-file `paths: [...]`, directory/module-doc `outline: true` with cross-file symbol-centrality ranking, dedup and `force`. Plus `glob` and `grep`.
- `write`: `append` and a chunked-write clobber guard.
- `bash`: `cwd` approval hardening, opt-in persistent `cwd`/env via `/shell`, partial timeout output, line-snapped truncation, and idle/foreground auto-backgrounding (15 s silent / 30 s active) inside Seatbelt. Live streaming command output with lossless build/test output compaction.
- Opt-in tools: shell-free `git_read`, a structured `.entropy/MEMORY.md` `memory` tool, a shared session `board` (`SwarmBoard`), and zero-idle-cost `web_fetch` + `web_search` via `/web-search` (gated by project network/tool rules, optional Firecrawl `/v2/scrape`).
- A shared `tasks` checklist (`/tasks`) and interactive `ask_user` clarification cards.
- LSP over stdio: `workspace_symbol`, `diagnostics`, `rename` and `code_action` refactoring, and batched post-edit checks via `/check`.

**Editing**

- `edit` with forgiving multi-strategy matching: exact, indentation-normalized, whitespace-trimmed, block-anchor and LCS, plus atomic multi-hunk edits with no-op hunk skipping, a stale-file guard and closest-snippet hints.
- Opt-in content-hashed, line-anchored `/edit-mode hashline`.
- Opt-in atomic multi-file `apply_patch` (`*** Begin Patch` and unified diffs), checkpointed, with 3-way merge fallback and symlink-entry rejection.
- Workspace-contained colored unified diff previews before approval (`preview_edit_or_write_with_rules`) for `edit`, `write` and `apply_patch`, including `append` and `hashline` edits, with fail-closed oversized-file, hidden-path and symlink guards.
- UI-only `entropy_display` diffs are stripped from wire payloads.
- Inverse `/undo` and `/redo` workspace checkpoints.

**Sub-agents**

- Resumable, isolated `subagent` delegation with `read_only` / `verify` / `worktree` modes, `.worktreeinclude` syncing and per-call `max_steps`.
- Opt-in async `swarm` background workers (`background: true` with `status` / `wait` / `steer` / `cancel` / `dry_run`), and opt-in 2-level nesting via `subagent.max_depth`.
- Isolated `subagent:apply_patch` session approval, cumulative token rollup, and a per-sub-agent context meter with live thinking stream (`SubagentEvent::Context` / `LiveThinking`).

**Safety and approvals**

- Native `PathBoundaryRules` (`hidden_paths` / `write_protected_paths`) enforced across workspace tools, LSP, sub-agents and diff previews.
- Granular scoped command/tool approvals and a safety denylist: double-encoded tool-arg unwrapping, shell heredoc/subshell inspection, destructive infra/SQL triggers, and safe relative `cd` chains.
- Secret handling: secret-masked transcript export, provider secret stripping and streaming redaction (`SecretMasker` / `StreamingSecretMasker`, including config-defined secret literals and process-wide custom secret env stripping).
- Loop protection: streaming repetition-loop guard and `DoomLoopGuard` (ping-pong cycles, per-file edit-failure streaks, repeated normalized shell errors, tool-argument repetition).
- Blocking `stop` / `user-prompt` / `pre-compact` lifecycle hooks.
- SHA-256-pinned workspace-trust gating (`/trust`) for project `.entropy/config.toml` and `.entropy/SYSTEM.md` overrides.
- Pluggable sandboxing across macOS Seatbelt and Apple `container` Linux VMs.

**Sessions and workflow**

- `MAX_STEPS = 100`, raised to `GOAL_MAX_STEPS = 250` in persisted autonomous `/goal` mode with completion/blocker verification nudges.
- Read-only Plan mode (`/plan`) with a structured **Approve & Build** handoff.
- Pi-style mid-turn steering and tree-view chat branching (`/fork`); goal-directed `/handoff` to linked child sessions.
- Opt-in bash-only `/minimal` context mode (keeps Superviser's sandbox, guard and project approvals).
- Composer context mentions: `@diff`, `@staged`, `@problems`, `@git:<ref>`, inline `@path#start-end` line-range pins, and `@thread`.
- Markdown/JSON transcript export (`/export [md|json] [path]`).
- `.entropy/MEMORY.md` curation (`/memory`, `/learn [focus]`).

**Configuration and extensions**

- Hierarchical, lazy `AGENTS.md` / `CLAUDE.md` discovery.
- Project and global custom Markdown agents (`/agent`, `.entropy/agents/*.md`) and `SKILL.md` skills.
- Project `.entropy/config.toml` keys: `[mcp.*]`, `[lsp.*]`, `[permissions]`, `[[hooks]]`, `[[tools]]`, `[toolset]`, `[model_tools]`, `[subagent]`, `[compaction]`, `[web_search]`, `worktree_setup_command`, `persistent_shell`, `minimal_context`, `edit_mode`, `first_step_effort`.
- MCP: non-blocking startup (`PendingMcpProvider`) for stdio and Streamable HTTP (including `2026-07-28` stateless HTTP), live per-server `disabled_tools` toggling (`/mcp tools|enable|disable`), and OAuth 2.0 PKCE + DCR (`/mcp`).
- Cross-harness MCP and skill migration (`/import`, `/import skills`).
- Out-of-band, SHA-256-verified Entropy sidecar updates (`crates/core/src/entropy_runtime.rs`), with automatic rollback to the embedded version once an app release catches up.

#### Offline knowledge (Kiwix ZIM)

`crates/core/src/knowledge/` · `crates/backend/src/knowledge.rs` · `app-gpui/src/settings/knowledge_tab.rs`

- Bundles `kiwix-serve` (GPL-3.0, pinned by SHA-256 in `app-gpui/sidecars.json`) so small local models can search and read offline Wikipedia, MDN, DevDocs, ArchWiki or imported `.zim` archives — fully offline, sandboxed, and with no extra GPU memory.
- Settings → Knowledge offers curated starter picks, live Kiwix OPDS search, resumable SHA-256-verified downloads, staleness/update reminders (default 3 months) and optional retention of older versions.
- Entropy gets read-only `knowledge_search` and `knowledge_read` tools (toggleable per project) with deterministic source tracking, inline `[1]` citations, excerpt previews, and one-click browser viewing via the local `kiwix-serve`.

#### External harnesses (Connect tab)

`crates/core/src/connect.rs`

Settings → Connect provides live local API credentials and copyable setup instructions, all routed through the guard:

- **Pi**: `~/.pi/agent/models.json`
- **OpenCode**: `opencode.json`
- **Codex CLI**: `~/.codex/config.toml`
- Any OpenAI-compatible client

### App

#### Menu bar app

Native GPUI, in `app-gpui`.

- Load and unload models, store an HF token in the keychain, see the local API key, follow a live list of tool calls, and open the chat window and setup guide.
- While a model downloads, a chat's agent works, or for 5 minutes after any model call through the guard, the Mac doesn't go to sleep when left alone (`crates/core/src/awake.rs`; the display still may).

#### Releases and auto-updates

- `scripts/release-gpui-macos.sh` builds, signs (Developer ID + Hardened Runtime with audio-input entitlements) and notarizes the native app with bundled Apple Silicon sidecars (`llama.cpp`, `kiwix-serve`, `moeshift`, `whisper-server`; MLX installs on demand on first use).
- It packages a signed, notarized LZMA (`ULMO`) DMG + `SHA256SUMS.txt` and drafts a GitHub release (marked as a prerelease for `-alpha` / `-beta` / `-rc` tags).
- Signed macOS builds include an in-app updater that verifies SHA-256, `codesign` and `Info.plist` (`crates/core/src/app_update.rs`).
- An optional manual `.github/workflows/release.yml` workflow is available if CI secrets are configured.

## Develop

Needs Rust 1.90+.

- Bundling the app downloads the llama.cpp release pinned in `app-gpui/sidecars.json` (checksum-verified) into `app-gpui/binaries/llama.cpp/` via `scripts/fetch-llama-cpp.sh`; see `app-gpui/NOTICE.md`.
- `SUPERVISER_LLAMA_SERVER=/path/to/llama-server` overrides the bundled `llama-server`.
- The examples don't bundle it, so they use the one on `PATH` (`brew install llama.cpp`).

```sh
cargo test --workspace
cargo run -p agent-superviser-gpui                    # native GPUI app (menu bar icon; opens Setup on first run)
./scripts/bundle-gpui-macos.sh --release              # package native macOS Agent Superviser.app with bundled llama.cpp
cargo run -p superviser-core --example offers         # what each Mac memory size would be offered
cargo run -p superviser-core --example build_catalog  # regenerate catalog/curated.json from catalog/sources.json
cargo run -p superviser-core --example smoke -- unsloth/Qwen3.5-0.8B-GGUF /tmp/smoke   # download → llama-server → guard
```

To develop against a local checkout of [`aagedal/entropy`](https://github.com/aagedal/entropy) without editing `Cargo.toml`, add a gitignored `.cargo/config.toml`:

```toml
[patch."https://github.com/aagedal/entropy"]
entropy = { path = "../entropy/crates/entropy" }
```

### Releases

Local signing & notarization (recommended — keeps your Developer ID certificate in your macOS Keychain):

1. Store your Apple notarization credentials once in Keychain:
   ```sh
   xcrun notarytool store-credentials "agent-superviser-notary" \
     --apple-id "you@example.com" \
     --team-id "TEAMID" \
     --password "xxxx-xxxx-xxxx-xxxx"
   ```
2. Set the version in `Cargo.toml` and `app-gpui/Info.plist` (`CFBundleShortVersionString` and `CFBundleVersion`), commit, merge to `main`, and push the tag (`git tag v1.0.0 && git push origin v1.0.0`).
3. Build, sign, notarize, package the DMG + `SHA256SUMS.txt`, and create the draft GitHub release (automatically marked as a prerelease for tags containing `-`):
   ```sh
   ./scripts/release-gpui-macos.sh --notary-profile agent-superviser-notary --draft-release
   ```
4. Review the draft release on GitHub and click **Publish release**.

Optional CI release: `.github/workflows/release.yml` can also be triggered manually (`workflow_dispatch`) for an existing tag once `APPLE_CERTIFICATE`, `APPLE_CERTIFICATE_PASSWORD`, `APPLE_SIGNING_IDENTITY`, `APPLE_ID`, `APPLE_PASSWORD`, and `APPLE_TEAM_ID` are set in repository Actions secrets.

App data lives in `~/Library/Application Support/me.aagedal.AgentSuperviser` on macOS: models, `keys/`, `guard/calls.jsonl` and `logs/`.

## Layout

| Path | What |
|---|---|
| `crates/core` | Catalog and memory fit, quant policy, GGUF header parsing, Hub client, installed models, llama-server/MLX/Splash/MoEShift/Basalt, app & runtime updaters, sandboxes, external harness guides, secrets |
| `crates/guard` | The guard proxy (safeagents port; see `crates/guard/NOTICE.md`) |
| `crates/scan` | The scanner (atif-scan port; see `crates/scan/NOTICE.md`) and its parity harness |
| `crates/speech` | Local speech transcription (Whisper, Parakeet, Cohere Transcribe 2.0, Voxtral Mini 4B Realtime, Miskal), Silero VAD, mic/system capture, AEC, and diarization |
| `crates/docs` | Pure-Rust PDF, DOCX, PPTX, XLSX/ODS, CSV readers, image metadata, DOCX/PDF export, and Presentation Mode deck model |
| `crates/backend` | Shared UI-agnostic application runtime (`App`, model lifecycle, downloads, judge, OpenCode ACP, built-in agent, automations, PR watch, feeds, skills, memory, event bus) |
| `app-gpui` | Native GPUI menu bar app (`icons/`, `sidecars.json`, `Info.plist`) |
| `catalog` | `sources.json` (hand-edited) → `curated.json` (generated) |

## License

GPL-3.0-or-later. `crates/guard` contains code ported from safeagents (Apache-2.0); see its `NOTICE.md`.
