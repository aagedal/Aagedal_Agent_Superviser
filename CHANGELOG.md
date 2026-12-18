# Changelog

All notable changes to **Agent Superviser** are documented in this file.

## [0.7.0] - 2026-12-18

### T3 Code-Inspired Thread, Sidebar & Chat UX Upgrades
- **Thread Chapter Indicator (`TimelineMinimap`)**: Adds a vertical turn rail in the chat timeline gutter with fisheye hover magnification, floating turn preview cards (user prompt + final assistant reply), pixel-exact block coordinate tracking (`block_content_tops`), live in-view band highlighting, click-to-jump (also upgrading `⌘⌥F` transcript find), Previous/Next turn buttons, and `⌘⇧[` / `⌘⇧]` shortcuts (#91).
- **Sidebar Inbox Overhaul**: Adds persisted **Settle** ("done for now", `settled-chats.json`) with a collapsible `SETTLED` shelf, Undo toast, `s` shortcut, and automatic reactivation; a collapsible `WORKING` shelf for background-running threads; a 500ms **Sidebar Shift Guard** protecting rows and inline actions from accidental clicks during background reorders; warm **Unsent Draft** highlights; rich thread hover cards; `⌘1`–`⌘9` direct thread jump shortcuts aligned to visual row order; and drag-and-drop file attachment directly onto any sidebar row (#91).
- **Whole-Turn Folding & Tool Visibility Modes**: Adds whole-turn folding for completed multi-step and steered turns (preserving live turns, approvals, errors, guard notes, `/clear` dividers, and Find hits), tool visibility modes (`Show all` / `Hide successful` / `Hide all` / `Zen`) in the Command Palette with a header chip, and auto-folding for tall user prompts (#91).
- **Composer Ergonomics, Quote Chips, `/btw` Side Chat & `/clear` Divider**: Adds **Prompt Stash** (`⌘S`) with an interactive stash drawer, **Large-Paste-to-Attachment Guard** (`≥ 32 KiB`), `⌥↑` queue pop, `⌘↵` Background Start / Send & Next, **Edit from here** checkpoint branching, visual `Ctrl+Tab` Recent Thread Switcher, clickable **Quote / Cite** chips on assistant replies, a tool-free right-hand **`/btw` / `/side` Side Chat drawer** with one-click **Add to chat**, and an in-thread **`/clear` session divider** (#91).

### Settings, Skills, Memory & Context Estimation
- **Global & Project Memory Settings**: Adds top-level **Settings → Memory** (`<data_dir>/MEMORY.md`, auto-injected into built-in agent turns) and **Projects → [Project] → Memory** (`<project>/.entropy/MEMORY.md` plus a per-project **Include global memory** toggle) with quick-add bullets, inline edit/delete, raw Markdown editing, clear-all confirmation, and a live char/token budget pill (#90).
- **Split Knowledge Tab & Curated Skill Packs**: Splits Settings → Knowledge into **Wiki & Docs**, **Live Data** (RSS News & Open-Meteo Weather), and **Skills** (custom `SKILL.md` editor with AI drafting, local/GitHub/cross-harness import, and one-click curated skill packs starting with `t3dotgg/tstack`), and fixes remove-project confirmation banner wrapping on narrow windows (#90).
- **Reserve Context Estimation & Inkling 2 Mini MLX Fix**: Adds `ContextEstimate` / `ContextLimiter` separating KV-cache memory capacity from model native context and user caps in the **Reserve for other apps** popover and Engine Settings card, and fixes `inkling2_loop` MLX `config.json` parsing for `1M` context and looped/sliding-window KV sizing (#90).

### Code Review & Security Hardening
- **Memory & Skills safety**: Hardened `memory.rs` against symlinked `.entropy`/`MEMORY.md` paths and silent wipes on invalid UTF-8; replaced predictable `/tmp` staging and CLI flag-string construction in `skills.rs` with private `0o700` staging directories, atomic skill swaps, and typed `SkillImportOptions`; allowed `.entropy/skills/` in GitHub skill repos; and prevented silent slug-collision overwrites and orphaned renames in Settings → Skills.
- **MLX & Context Estimation correctness**: Guarded `MlxConfig::parse` against Hugging Face `1e30` `model_max_length` sentinels and `sliding_window: 0` shadowing, and fixed `CatalogModel::estimate_context` limiter classification under `Auto` KV/offload policies and clamped reserve values.
- **Chat UX reliability**: Fixed large-paste/quote-only sends and follow-up queuing, async fork draft preservation in **Edit from here**, full session/checkpoint/context/handoff detachment on `/clear`, `/btw` cross-thread reply cancellation and strictly alternating history normalization, expanded fold visibility under `Zen`/`HideAll`, `Escape` dismissal for Side Chat and Settings sub-tabs, and `⌘1`–`⌘9` visual sidebar order parity.

## [0.6.0] - 2026-12-17

### Built-in Entropy (`v0.14.0`) Harness Upgrade
- **Upgraded Entropy harness (`v0.11.1` → `v0.14.0`)**: Updates the embedded `entropy` crate and `EMBEDDED_VERSION` to `0.14.0`, bringing extended `xhigh` reasoning, direct config-literal & LSP env secret redaction (`collect_config_direct_secrets` wired across main turns and sub-agents plus redacted `Debug` on `SecretMasker`/`ModelEndpoint`), opt-in content-hashed line-anchored editing (`/edit-mode [replace | hashline | status]`), goal-directed `/handoff [next goal]` linked-child session transitions (also in the Context popover and `⌘K` Command Palette), project/global custom Markdown specialist agents (`/agent`, `.entropy/agents/*.md`, `.claude/agents/*.md`), hardened `@diff`/`@staged`/`@problems`/`@git:<ref>` context mentions, configurable `stream_idle_timeout_secs` (including `0` for slow local models), configurable `max_bash_timeout_secs`, append-only `[ctx: ...]` resource meter, `.worktreeinclude` syncing, cross-file symbol centrality outlines, `user-prompt`/`pre-compact` hooks, worktree background-process cleanup & resumed-patch validation, GNU `xargs`/`yarn`/heredoc/crash-replay approval hardening, and Anthropic/Responses/Azure wire reliability fixes.
- **Per-subagent context window meter, live thinking & hardened edit previews**: Wires `SubagentEvent::Context` and `SubagentEvent::LiveThinking` into `SubagentRecord` and the GPUI sub-agent strip, work rows, and split/full inspector (color-coded context progress bar with turn/budget/pruning telemetry, live `✦ Thinking` stream, and prefill status indicator); routes pre-approval `edit`/`write` diff previews through `entropy::preview_edit_or_write` for hashline support, `resolve_real_path` symlink containment, and fail-closed oversized-file protection.
- **Autonomous `/goal` mode & visual `/context` prompt breakdown**: Wires Entropy's persisted `chat.goal` (`GOAL_MAX_STEPS = 250` with completion/blocker verification nudges), `/goal [status | clear | <objective>]` slash command, active-goal strip above the composer, and `PromptBreakdown`-backed `/context` prompt & tool-schema token accounting in the Context popover.
- **Minimal context (`/minimal`) mode & non-blocking MCP startup**: Adds opt-in bash-only minimal context mode (`/minimal [on | off | status]` with an in-composer indicator strip, gated off in Plan/Desk modes and when commands are disabled while keeping Superviser's sandbox, guard, and project approvals authoritative) and wires `PendingMcpProvider` so cold MCP server handshakes never block turn startup.

### Speech Models, Live News/Weather & Runtime Upgrades
- **Cohere Transcribe 2.0 & Miskal English ASR**: Adds Cohere Transcribe 2.0 (2B & Nano) and Miskal English (`lct-engine` pure-Rust CPU ASR) to local speech transcription alongside managed `TranscribeCpp` load-path resolution fixes (#88).
- **Live RSS news & weather tools**: Adds SSRF-hardened `news_headlines` (with curated neutral default feeds) and Open-Meteo `get_weather` tools plus Settings → Knowledge controls (#88).
- **Bundled `llama.cpp` `v1.2.0` (`b13368`)**: Upgrades the bundled Apple Silicon `llama.cpp` sidecar to `v1.2.0`, pins Intel macOS to `b13101`, and hardens version parsing, release lookup, and non-chat GGUF filtering (#88).

### Desktop UX Overhaul & Design Fine-Tuning (Codex / T3 Code / Claude Code Inspired)
- **Plan Mode approval bar & upgraded approval ergonomics**: Adds a structured `Approve & Build` / `Revise` CTA bar directly above the composer once a read-only Plan turn finishes; promotes `Allow for session` to a 1-click button in the sticky approval dock with inline shortcut badges (`⌘↵`, `⌘⇧↵`, `⌘⇧⌫`) and a compact diff preview; gives the composer footer's `Approvals` pill a semantic icon and tint (`ShieldAlert` / `ShieldCheck` / `Zap`) (#87).
- **Sidebar Command Center**: Adds `All · Active · Attention` quick-filter pills with live count badges, persistent **thread pinning** (`p` shortcut + hover pin action + `PINNED` section), a drag-resizable sidebar (`240–420px`, double-click reset), and **`Ctrl+Tab` / `Ctrl+Shift+Tab`** MRU thread quick-switching (#87).
- **Actionable Diff Review Drawer**: Adds header `Review` (code-review prompt) and `Copy patch` buttons, per-file `Ask` and per-hunk `Comment` actions (injecting `@path` / hunk context into the composer), per-file `Revert` with inline 2-step confirmation, and `Show all lines` expansion past the 400-line preview cap (#87).
- **Messages, Composer, Find & Command Palette polish**: Adds `Edit` on user messages, `Regenerate` on the latest assistant reply, a floating centered `↓ Jump to bottom` / `Follow output` pill overlay (zero layout shift), `↑`/`↓` prompt history in the composer, unified `@` autocomplete (`@diff`/`@staged`/`@problems`/`@git:HEAD` + `@thread` + `@file`), visual match highlighting + `Match N/M` badges in Transcript Find (`⌘⌥F`), and grouped sections + prefix scopes (`>`, `#`, `@`, `!`) in the `⌘K` Command Palette (#87).
- **Design system consistency**: Adds platform-aware `design::font::MONO`, consolidates shadow/radius/`p.info` tokens across `main_window.rs`, `types.rs`, `info_panel.rs`, `context_popovers.rs`, and `workspace.rs`, and removes the double hairline border on the floating Workspace Inspector (#87).

### Security, Performance & Reliability Hardening
- **Multi-pass review & responsiveness hardening**: Hardened guard proxy allowlists, per-project keys, sandbox denies, and image copy containment; fixed backend concurrency races, leaks, ACP mirroring, and subprocess latency; and optimized chat rendering, scroll restoration, approvals, onboarding, settings, automations, learn, and tray UX responsiveness (#82–#85).

## [0.5.0] - 2026-12-14

### Built-in Entropy (`v0.11.1`) Harness Upgrade & Sidecar Updater
- **Upgraded Entropy harness (`v0.8.1` → `v0.11.1`)**: Brings provider secret stripping & streaming redaction (`SecretMasker` / `StreamingSecretMasker` wired with config-defined secret env vars for main turns and sub-agents), 256k–1M long-context output-cap/pruning/compaction scaling, single-slot `llama-server` KV-cache slot awareness (`record_local_total_slots` / `from_signals_with_slots`), LSP `rename` and `code_action` refactoring, directory & module-doc `read(outline: true)`, hierarchical & lazy `AGENTS.md`/`CLAUDE.md` discovery, 45s idle `bash` auto-backgrounding, epoch-scoped Stage 1 pruning and cache-reusing Stage 2 compaction with pinned user intent, `MAX_STEPS = 100`, front-loaded `first_step_effort` and sampling/`extra_body` `RequestOverrides`, cross-harness `/import skills`, and security hardening across double-encoded tool arguments, shell heredocs, `bash(cwd)` approvals, worktree symlink-entry rejection, and isolated `subagent:apply_patch` session approvals.
- **Out-of-band Entropy sidecar updater**: Adds SHA-256-verified out-of-band `aagedal/entropy` sidecar downloads (`crates/core/src/entropy_runtime.rs`) with automatic rollback to the embedded harness once an app release catches up, idle-only engine restarts during background updates, and project tool-group/isolation enforcement for sidecar sessions.

### Desk Mode, Local Speech (`superviser-speech`), Documents & Presentations (`superviser-docs`)
- **Desk Mode & local speech transcription**: Adds local Whisper and Parakeet V3 transcription with Silero VAD, stereo WAV recording, NLMS acoustic echo cancellation, live mic & system-audio meeting capture, opt-in zero-permission call-start detection, composer dictation controls, and transcript editing.
- **Documents, images & native GPUI Presentation Mode**: Adds pure-Rust PDF, DOCX, PPTX, XLSX (with chunked large-sheet support), and CSV reading with exact page/slide citations, image inspection & Copy-to-project, DOCX export, and interactive 16:9 Presentation Mode featuring curated visual styles, direct canvas drag/resize/snap and inline text editing, image drag-and-drop, slide overview grid, fullscreen HUD, external presenter console with live speaker notes, and 16:9 vector PDF export.

### Scheduled Automations, PR Watch & Inter-Thread Orchestration
- **Scheduled Automations**: Adds persistent one-shot, interval, daily, weekly, and 5-field cron automations with a background scheduler, dedicated Automations view, optional per-run Git worktrees, and host-gated MCP/agent automation tools.
- **PR Watch & inter-thread coordination**: Adds GitHub PR monitoring, CI log inspection, gated `pr_push_fix`/`pr_merge` tools, opt-in OS notifications, and cross-thread reading, messaging, and creation tools.

### GPUI UX Overhaul, Git Workflows & Runtime Management
- **Quiet-inspired GPUI refresh & keyboard-first navigation**: Adds the Command Palette, segmented mode selector with context menu, T3-style collapsible diff accordion, native in-chat charts & dashboards, 1-click Ship PR and per-thread Git worktrees, native About window with runtime diagnostics, and Server Mode Status tab with live speedometer and auto-launch.
- **Runtime & engine updates**: Updates bundled `llama.cpp`, adds Splash and MLX runtime management, and expands the weekly background runtime auto-updater across `llama.cpp`, `mlx-lm`, Splash, and Entropy sidecars.

### Security, Performance & Reliability Hardening
- **Multi-pass workspace hardening**: Hardened guard SSE rewriting, host policy, self-protection, scanner parity, macOS Seatbelt & Linux VM `git_guard` seccomp/TOCTOU/PID-1 & APFS `.git` defenses, ACP containment and MCP capability/approval gates (including `superviser-automations`, `superviser-threads`, and `superviser-pr`), worktree patch validation (`entropy::is_worktree_patch_file`), scheduler drop guards, PDF JPEG `/DCTDecode` safety, and GPUI UI-thread I/O offloading.

## [0.2.0-alpha2] - 2026-12-07

### Built-in Entropy (`v0.8.1`) Harness Upgrade
- **Upgraded Entropy harness (`v0.6.0` → `v0.8.1`)**: Brings live host-RAM-aware `RuntimeProfile` (automatically scaling local sub-agent step/token budgets, fuzzy edit thresholds, and `read` deduplication windows, surfaced in the Context popover), streaming dual-channel repetition-loop guarding, mid-thought truncation recovery, schema-aware tool-call coercion & repair, `DoomLoopGuard` 2-/3-step ping-pong cycle detection, mid-stream disconnect & transient HTTP-200 error retries with clean UI delta resets, and configurable `[compaction]` headroom & async background pre-compaction.
- **Shared task checklist (`tasks` tool & `/tasks`)**: Wires Entropy's persisted `tasks` tool into a collapsible **Tasks** checklist strip above the composer (surviving compaction and session reloads) plus `/tasks` slash toggling.
- **Opt-in zero-idle-cost `web_search` (`/web-search`) & Firecrawl `/v2/scrape`**: Exposes Entropy's SSRF-protected `web_search` tool (DuckDuckGo zero-key default, SearXNG, Firecrawl, Kagi, Brave, Tavily, Exa) behind project Internet + `web` tool-group rules with zero schema tokens when off, a one-click **Search** pill in the composer, `/web-search [on | off | status | <provider>]` switching, and Firecrawl `/v2/scrape` integration for `web_fetch`.
- **Blocking `stop` hook, `write(append)` & tool/sub-agent upgrades**: Supports `event = "stop"` verification hooks, `write` `append: true` (with accurate pre-approval unified diff previews and chunked-write clobber guard), `read(force)`, `grep` flags/pagination, `bash(cwd)`, indentation-safe `edit`, LSP `workspace_symbol` & `diagnostics`, resumable sub-agents, per-call `max_steps`, checkpointed `subagent(apply_patch)`, opt-in persistent shell (`/shell`), MCP `2026-07-28` stateless HTTP, and cross-harness MCP `/import` (#42, #43).

### Chat UX Refresh (T3 Code & Unsloth Desktop Inspired)
- **Centered empty-thread hero & immediate composer**: Empty threads and new chats open directly with a vertically & horizontally centered hero heading (`What should we build in <Project>?`), centered composer ready to type immediately, a quiet contextual footer (isolation, live Git branch/dirty count, network, and approvals), and quick starter prompt chips.
- **Streamlined modern composer & readable transcript column**: Replaces the heavy side-rail/double-border input with a clean, softly-rounded single-border composer card featuring an inline action bar (attach image, compact Build/Plan pill, quick Web Search pill, Auto-check & Project Memory toggles, clickable Model & Thinking chip, and circular Send `↑` / Stop controls) aligned to a comfortable centered reading column.
- **Code block actions & subscription usage limits**: Adds copy/save actions on fenced code blocks and live usage-limit visibility for external cloud subscription harnesses (#42, #43).

### Models, Knowledge & Agent Guide Packs
- **Qwen4-35B-A3B (GGUF & MLX) & Engram (`--ple`) add-on support**: Adds curated Qwen4-35B-A3B support with companion vision/Engram management in Settings, schema-aware JSON tool-argument repair in the guard, and streaming repetition-loop guarding (#38, #40).
- **Agent Guide Packs**: Adds bundled/GitHub-updatable Agent Guide Packs with automatic ACP MCP wiring alongside offline Kiwix ZIM libraries (#44).

### Security, Performance & Reliability Hardening
- **Multi-pass workspace hardening & GPUI responsiveness**: Offloaded blocking UI I/O, coalesced `ProxyStats` and streaming repaints, fixed chat queue / stop-cancel / session-switch / keybinding races, hardened macOS Seatbelt & Linux VM sandboxes, guard host-policy & self-protection rules, ACP containment, Git config/worktree safety, and Hub/MLX download resilience (#41, #45–#50).

## [0.2.0-alpha1] - 2026-12-03

### Built-in Entropy (`v0.6.0`) Harness & Chat
- **Upgraded Entropy harness (`v0.2.0` → `v0.6.0`)**: Brings lossless build/test output compaction (`cargo`, `pytest`, `go test`, `jest`/`vitest`), fact-preserving Stage 1/2 pruning & compaction (`Key defs`), tighter local `read` and sub-agent budgets (`8` steps / `120s` local default), stdio LSP diagnostics (`/check lsp`), and KV/prompt-cache telemetry (#23, #27, #37).
- **Opt-in zero-idle-cost `web_fetch`**: Exposes Entropy's SSRF-protected `web_fetch` tool only when a project enables both Internet access and the `web` tool group (`0` schema tokens when offline or disabled), with matching guard enforcement (#37).
- **SHA-256 workspace-trust gating (`/trust`)**: Wires `WorkspaceTrustStore` (`~/.config/entropy/trusted-workspaces.json`, fail-closed by default) with an inline **Workspace Trust** banner when an untrusted or modified `.entropy/config.toml` has sensitive settings, `/trust [status | allow | revoke]`, trust-gated `.entropy/SYSTEM.md` overrides, and trust-gated project skill precedence while keeping Superviser's own sandbox, guard, and project settings authoritative (#37).
- **MCP support & OAuth 2.0 PKCE + DCR (`/mcp`)**: Connects configured Entropy MCP servers (stdio & Streamable HTTP) behind project `mcp_off`, network (`LocalOnly` blocks HTTP), and isolation (`LinuxVm` blocks host stdio) rules; adds `/mcp [status | reconnect | auth <server>]` for interactive OAuth 2.0 PKCE + Dynamic Client Registration login and exposes Entropy MCP servers in Settings → Projects (#37).
- **Project memory & `/learn [focus]`**: Adds `.entropy/MEMORY.md` management (`/memory` panel) and `/learn [focus]` (plus a **Learn from chat** panel button) to distill durable project lessons from active chats with deduplication and 3,000-char cap enforcement (#27, #37).
- **Inverse `/undo` & `/redo` checkpoints**: Extends Git-tree `CheckpointStore` with ref-pinned redo/undo stacks so `/undo`, `/redo`, and Rewind actions can step backward and forward cleanly without losing files (#37).
- **Pre-approval colored unified diff previews**: Renders workspace-contained unified diffs (`+`/`-`/`@@`) directly inside approval cards for `edit`, multi-hunk `edit`, and `write` calls before approving, plus atomic scoped session approvals (`subagent:<mode>`, `mcp_call:<target>`) (#23, #37).
- **Worktree sub-agent 3-way merge fallback**: Adds hardened `git apply --3way` fallback and a **Try 3-way** button in the sub-agent inspector when clean patch application fails on overlapping worktree changes (#27, #37).
- **Chat UX upgrades**: Adds image lightbox preview, explicit new-chat UX, project settings modal overlay, composer polish, and modular `chat/` architecture (#22, #23, #26, #27).

### Offline World Knowledge (Kiwix ZIM)
- **Bundled `kiwix-serve` & ZIM library management**: Bundles checksum-verified `kiwix-serve` with curated starter picks, live Kiwix OPDS search, resumable SHA-256-verified downloads, local `.zim` import, staleness reminders, and optional version retention in Settings → Knowledge (#32, #34).
- **Read-only knowledge tools & inline citations**: Exposes per-project `knowledge_search` and `knowledge_read` tools to Entropy with deterministic `[1]` citation tracking, contextual excerpt source cards in chat, and one-click local browser viewing (#33, #34).

### External & Subscription Harnesses
- **Unified Chat sidebar & cloud subscription harnesses**: Adds Antigravity ACP, Claude, Codex, and OpenCode Go subscription harnesses behind Superviser's tool guard, plus project-scoped sandboxed external harnesses (#22, #26, #28).
- **Compact Connect dashboard & live Server stats**: Adds live Server connection statistics, token/throughput metrics, overlay error notices, and compact auto-setup guides with on-demand loading (#24, #29).

### Chat / Server Modes & Runtime Management
- **Chat & Server UI split**: Splits the app into dedicated **Chat** and **Server** modes with a unified window toolbar and settings overlay (#21).
- **Runtime supervision & updates**: Adds a model crash watchdog, configurable idle auto-unload (with conversation slot saving), bundled MLX runtime setup, and automatic `llama.cpp` / MLX update checks (#22, #27).

### Learning Tools & Model Catalog
- **Learn tab & inline concept guides**: Adds Settings → Learn with interactive concept popovers covering local harnesses, quantization, inference engines, Mixture-of-Experts (MoE), long-context scaling, speculative decoding, and NVFP4 model support (#24, #27, #36).

### Security, Reliability & Architecture Hardening
- **Full-workspace security & stability passes**: Hardened the guard proxy, Seatbelt & Linux VM sandboxes, host Git operations (neutralizing repo `.git/config` filters/hooks/attributes), upstream auth, ACP supervision, and concurrency/render hot paths, while modularizing `chat/` and `settings/` and expanding automated test coverage to 320 workspace tests (#25, #30, #31, #35).

## [0.1.0-alpha.2] - 2026-11-29

- **Apple Silicon MLX support**: Discovers, validates, downloads (resumable & SHA-256 verified), and serves MLX safetensors models behind the guard alongside GGUF models (#20).
- **Entropy harness extraction (`v0.2.0`)**: Extracted the built-in harness into standalone [`aagedal/entropy`](https://github.com/aagedal/entropy), removed the legacy Tauri shell, and deepened GPUI chat integration (#18, #19, #20).
- **Chat rewind checkpoints & power-user tools**: Added lightweight Git-tree workspace checkpoints for per-turn Rewind and "This Chat" diffs, compact collapsible work sections with CLI sub-groups, and sub-agent inspector navigation (#20).

## [0.1.0-alpha.1] - 2026-11-28

- **First native GPUI macOS alpha release**: Curated memory-checked GGUF model catalog & resumable Hub downloader, `llama-server` supervision with 8-bit KV cache / n-gram speculative decoding / slot conversation caching, Rust `safeagents` guard proxy + `atif-scan` scanner + optional `d3-mini` decision judge, macOS Seatbelt & Apple `container` Linux VM sandboxing, built-in Entropy coding harness, and signed/notarized macOS DMG release pipeline (#17).
