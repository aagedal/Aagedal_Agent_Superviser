# Changelog

All notable changes to **Agent Superviser** are documented in this file.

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
