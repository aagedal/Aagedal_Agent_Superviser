# Changelog

All notable changes to **Agent Superviser** are documented in this file.

## [Unreleased]

### Memory, Notifications & Updates (T3 Code Nightly–inspired)
- **Low-memory alert that names what is using RAM**: When macOS reports memory pressure, Chat shows "Your Mac is low on memory. Superviser is using X GB." with the four largest items (model servers, the judge, ACP harnesses, other sidecars and the app itself) measured by physical footprint, with **Unload** for models and **Stop** for harnesses. Dismissing hides it until pressure returns to normal and rises again; the tray lists **Unload** items while pressure lasts. The pressure level is now read with `sysctlbyname` instead of spawning `sysctl`, which may fail under pressure. `SUPERVISER_FAKE_MEMORY_PRESSURE=2|4` forces a level for testing.
- **Turn notifications**: Settings → General → Notifications → **Turn notifications**: **Off** (default), **When needed** (approvals, questions and failures) or **Also finished**. Off by default because approval notifications show the command, including on the lock screen. Threads on screen in the focused window stay quiet, and each thread gets at most one notification per kind until you view it. In the macOS app, notifications go through the system notification center (macOS asks for permission the first time), and **clicking one opens its thread**, for turn and pull request notifications alike; Settings shows a shortcut to System Settings when notifications are turned off for the app. `cargo run` builds keep the previous AppleScript notifications, which can't be clicked.
- **Background update download**: With automatic updates on, an available update is downloaded and verified in the background (only when there is enough free disk space), then About and the tray offer **Restart to update**. The app never restarts by itself.
- **Download speed and longer estimates**: Model, speech and knowledge downloads show the current speed (e.g. `42.3 MB/s`, with Mbit/s on hover), measured over the last few seconds so it follows slowdowns and stalls, and the time left can now read `~1h 12m` or `~2d 3h` instead of only minutes.
- **Pause and resume downloads**: Model, judge and knowledge downloads get **Pause** next to Cancel. Paused downloads keep their partial files (the weekly cleanup of abandoned partial files leaves them alone), stay listed after a restart, and **Resume** continues from where they stopped; Cancel on a paused download deletes its partial files.
- **Faster model downloads**: Model files over 256 MB download over 4 connections at once (64 MB ranges), which fills fast connections a single stream from the Hugging Face CDN often can't. A small `.part.segments` file records the finished ranges, so pause, crashes and failed ranges resume per range. Servers that don't serve ranges fall back to one stream, and the SHA-256 check is unchanged. Settings → General → Downloads → **Parallel connections** (1, 2, 4 or 8).

### Chat & Composer
- **Reorder queued follow-ups** with Move up / Move down or by dragging; images, secrets, skills and the model travel with each message. "↑ Edit" no longer drops a queued message's masked secrets.
- **Stale progress updates fold away**: When a finished turn's only intermediate messages are short updates (background or sub-agent "still running" notes and status lines, up to 280 characters each), they fold behind `Worked · N updates` once the turn's final reply is in. Long messages and error notes stay visible.
- **Tokens per turn**: Finished replies show a quiet footer such as `12.4k in · 3.1k cached · 812 out · 38.2 tok/s · 4.2s` (built-in harness), with details on hover; hidden in Zen and toggleable from the command palette. Stats are saved with the chat (and copied into forks), so footers survive restarts, and the Hide/Show choice is remembered.
- **Step reasoning effort with one key**: `⌃⇧,` lowers and `⌃⇧.` raises the current model's effort, with a toast.
- **Expand a skill inline with `:`**: Typing `:` at a word start opens a skill picker; accepting puts the skill's instructions into the draft as editable text. It never triggers inside code, URLs, times, quotes or shell-prompt lines.
- **Path instead of a refused attachment**: Images over 20 MB, unsupported file types and folders go into the draft as an `@path` (or absolute path inside the project's folders) with a short explanation, or are refused with the reason when the agent couldn't read them.
- **Prompt links**: `superviser://new?prompt=…&project=…&model=…` and `superviser://thread/<id>?prompt=…` open a prefilled draft for review. Links never send, and never change permissions, sandbox, isolation, branch, worktree, tools, MCP servers or harness; hidden characters are stripped with a warning. Create links with **Copy prompt link** in the command palette or on a sent message. Registered as a URL scheme in the macOS app bundle.

### Sidebar & Storage
- **Thread group icons and colours**: Right-click a group heading (or click its icon) for **Icon and colour…**: 16 icons, 9 colours tuned for contrast in light and dark mode, and an optional row tint.
- **Delete old tool-call output** (Settings → General → Storage, off by default): shortens tool output, long tool inputs and reasoning in sub-agent chats after 2 days without activity, other chats after 30 days, and pre-compaction output 2 days after a compaction (commands keep their last 2,000 characters). User messages, answers, plans, failed steps, checkpoints and forked-from chats are kept; running and open chats are skipped; files are replaced atomically only if unchanged. **Clean up now** runs a pass on demand and shows how much was freed.

### Desk Mode Document Previews
- **Rendered previews of Office documents**: **Preview** in Desk → Docs and inline in the Files viewer for Word (`docx`/`dotx`), ODT, RTF, PowerPoint (`pptx`/`potx`/`ppsx`, one card per slide with speaker notes), spreadsheets (`xlsx`/`xls`/`ods`, CSV/TSV, one tab per sheet) and EPUB. Converted in pure Rust to sanitized HTML (no scripts, links or remote content; strict CSP; size-capped images) off the UI thread and cached; Linux shows a plain-text fallback. Templates and slideshows (`dotx`, `potx`, `ppsx`) now also appear in Desk Docs.
- **Spreadsheets can't exhaust memory**: ODS and XLS files whose sheets would expand to more than 2 million cells are refused with a "save it as XLSX or CSV" message before they're parsed (both formats are read whole when opened, so a few-KB file with cells far apart could take GBs). The agent's document reader now streams XLSX/XLSB cells like the preview does and prints at most 512 columns per row.

## [1.2.1] - 2026-12-30

### Entropy `v0.22.0`
- **Upgraded Entropy harness (`v0.21.0` → `v0.22.0`)**: Sub-agents now inherit the parent session's hooks, so `post-tool` redaction hooks (`rewrite = true`) also cover sub-agent tool results. Entropy's new spending caps stay off, since Superviser runs local models (#138).

### Security & Reliability
- **Egress proxy allowlist bypass fixed**: Plain-HTTP requests forwarded the client's own `Host` header, so a request for an allowed URL could reach a blocked site through a shared CDN. The proxy now always sends the host it checked, caps header reads, rejects bare carriage returns in headers, and checks the IPv4 address inside NAT64, 6to4 and IPv4-compatible IPv6 addresses (#138).
- **Sandbox profile**: A path containing a newline or NUL now stops the Seatbelt profile from being built, instead of silently becoming a rule for a different path (#138).
- **Hardening**: The egress Unix socket gets the same ownership and permission checks as the guard socket; the `.git/info/exclude` temp file uses a random name; kiwix-tools extraction uses the system `tar` (#138).
- **Lighter process control**: Stopping engines, cancelled model loads and leftover servers now signal processes directly instead of starting `/bin/kill`, and live meeting transcripts are rewritten at most every 5 seconds instead of on every chunk (#138).

## [1.2.0] - 2026-12-30

### Voice Live & MiniCPM-o Full-Duplex
- **Hands-free Voice Live assistant**: Continuous local VAD listening with live partial transcripts, synthesized earcons, Smart Listen addressee gating (`YES` / `UNSURE` / `NO`) with a "Was this for me?" confirmation card (spoken confirm/dismiss or `⌘Y`), mic-reactive privacy indicators in the composer, chat header, Presentation Mode, and menu bar, and an `update_presentation` tool with live deck reload (#131).
- **Native MiniCPM-o 5.5 full-duplex (TTS off)**: `llama-omni-server` discovery and installer, local MiniCPM-o GGUF discovery (including the Hugging Face cache), a pure-Rust HTTP+SSE duplex client with barge-in, and a `Local STT` / `Omni Duplex` switcher (#131, #134).
- **Faster, steadier voice turns**: Model load and warm-up happen before listening starts, with staged loading messages; end-of-speech to send drops from ~2.3s to ~1.4s; and the mic is muted while Read Aloud or voice-memo playback runs (#132).

### Containerized Harnesses, Egress Proxy & Host Builds
- **Containerized external harnesses (Claude, Codex, OpenCode Go)**: Pinned official CLIs and ACP adapters run inside read-only Apple `container` Linux VMs with dropped capabilities, isolated auth volumes, and native in-VM OAuth sign-in. New projects default to Linux VM isolation when available, with a quick Isolation selector in the New Project overlay (#130).
- **Zero-MITM egress proxy**: TLS pass-through `CONNECT` proxy with per-provider allowlists, default telemetry-domain blocking, SSRF protection, and blocked-attempt logging to the Safety feed (#130).
- **Hardened Seatbelt**: `$HOME` reads switch from a denylist to an allowlist, host process enumeration is blocked, and macOS-hosted subscription harnesses are sandboxed with a cleared environment (#130).
- **Privacy defaults & drift alerts**: Pinned ACP adapter versions, telemetry/auto-updater opt-out flags on by default, and SHA-256 harness binary drift alerts in Settings → Safety (#130).
- **`mac_compiler` host build tool**: A user-approved host build tool for built-in and containerized harnesses that always asks for confirmation and logs every call (#130).

### MCP, Concurrency, Files & UI
- **Centralized MCP settings**: A new Settings → MCP tab (off by default), per-project quick toggles in the Chat `+` menu, cold-start handshake waiting, and clearer guidance when a server is unavailable (#131).
- **Multi-thread slot routing & live thinking**: The guard routes concurrent threads to free `llama-server` slots while keeping per-thread KV affinity. Live thinking cards, status bar, and sidebar show the current phase, token count, and slot sharing, and Server Status shows `Prefilling` (#131).
- **Weather cards & preview auto-refresh**: Native weather cards for `get_weather` results, and an optional `Auto` website preview refresh when a turn finishes (#131).
- **Right-click file menu**: View in Files, Open in Default App / editor, Show in Finder (or Explorer / File Manager), and Copy Path in the Files tree, viewer header, and diff list (#133).
- **macOS app icon**: Resized to Apple HIG proportions so it matches native apps in the Dock and `⌘Tab` (#130).

### Entropy `v0.21.0` & Bug Fixes
- **Upgraded Entropy harness (`v0.20.1` → `v0.21.0`)**, with its new Guardian and persistent modes left off (#134).
- **Bug fixes**: Hidden files no longer leak into the commit-message prompt; CONNECT requests no longer drop pipelined bytes; the Linux VM login script quoting is fixed; Daily/Weekly automations fire once across DST fall-back; Kiwix lists all books and the disk planner keeps the download margin; HTML entities decode once; "mini" no longer matches Gemini/MiniMax for reasoning defaults; compact formatters no longer show `1000k` / `60.0s`; Omni Duplex no longer garbles non-ASCII text split across network chunks; and speech judged "not for me" no longer plays the uncertain chime (#134).

## [1.1.1] - 2026-12-28

### Smaller macOS Releases & In-App Updates
- **Release binary & sidecar size reduction**: Enables symbol stripping, thin LTO, and `codegen-units = 1` in `[profile.release]`, and strips debug symbols (`strip -S -x`) from bundled `moeshift` and `whisper-server` binaries (#128).
- **LZMA (`ULMO`) DMG packaging**: Switches macOS release DMG creation (`diskutil image create from` and `hdiutil create`) from `UDZO` (zlib) to `ULMO` (LZMA) for substantially smaller downloads and faster in-app updates (#128).
- **On-demand MLX runtime**: Stops bundling the MLX Python runtime inside release DMGs by default (available via `--with-mlx` for offline bundles); MLX now installs automatically on first MLX model use or from Settings → Models, while keeping `llama.cpp`, `kiwix-serve`, `moeshift`, and `whisper-server` bundled out of the box (#128).

## [1.1.0] - 2026-12-28

### Built-in Entropy (`v0.20.1`), Local Runtimes & Model Catalog
- **Upgraded Entropy harness (`v0.16.0` → `v0.20.1`)**: Updates the embedded `entropy` crate and `EMBEDDED_VERSION` to `0.20.1`, adding composable `ToolSet` presets (`/tools`, per-model `[model_tools]`), opt-in `apply_patch`, `git_read`, `memory`, `board`, and async `swarm` workers, per-server MCP tool enable/disable, automatic oversized image resizing (`2048px` default, also applied to external ACP harnesses), one-click Export and queued Compact in Context popovers, and `v0.20.0`/`v0.20.1` approval, sandbox, symlink, `apply_patch`, repetition-spiral, and multi-thread isolation hardening (#112, #120).
- **Auto-scaled `llama-server` parallel slots with unified KV**: Automatically scales GGUF `llama-server` to `--parallel 1..=4 --kv-unified` when GPU/unified memory headroom allows, with automatic single-slot fallback, discrete-GPU host-RAM accounting, and live slot count reporting into Entropy's `RuntimeProfile` (#126).
- **Splash 1.9.3, MoEShift `v0.1.0-alpha.13`, `llama.cpp` `b13721` & Dory 2.0**: Adds Splash 1.9.2/1.9.3 support (4-bit KV, SSD streaming floor, live GPU share, resilient startup retries, cache cleanup, dated log parsing), upgrades MoEShift to upstream `davide-troiani/moeshift` `v0.1.0-alpha.13` and bundled `llama.cpp` to `b13721`, adds **Dory 2.0** (`--override-kv` loop count and `last_loop` KV controls with slot cache invalidation) and **Muse Glimmer 1.5**, and fixes `glm-loop` MLA KV sizing and `Old_Support` quant deduplication (#112, #117, #125, #126).

### Workspace Apps, Workflow, Chat & Terminal Upgrades
- **Sandboxed Workspace Apps & durable run recovery**: Adds interactive `.superviser/apps/<slug>/` workspace apps with optimistic state revisions and JSON Schema validation, durable crash-recovery run tracking with `ReplayPolicy` classification across all Superviser tool providers, and dynamic `/v1/superviser/policy` guard discovery (#113, #116).
- **Thread Snooze, `#` PR autocomplete & sidebar ergonomics**: Adds T3 Code-style thread snooze with presets, sidebar shelf, and auto-wake; `#` contextual PR autocomplete prioritizing open PRs; simplified sidebar rows with context menu, hover ellipsis, direct Snooze/Archive hover icons, and `⌘1`–`⌘9` thread jumps; thread relocation, rewind prompt restore, and per-project GitHub account override; composer `/secret` chips with paste-time key detection and turn-scoped masking; and composer busy-queueing & focus fixes (#115, #116, #123, #124, #125, #126).
- **Files, Terminal, MCP & Usage**: Adds quick-view inline-edit file modal with line-range quoting and copy-to-clipboard; `⌘F` terminal search, inline clickable preview/file links, and OSC 7501 Program Status Protocol tab badges; on-demand lazy MCP startup with schema caching and idle reaping; persistent daily usage history with local impact summary; archived worktree auto-cleanup; T3 Code userdata importer; and Pi Roam Connect guide (#113, #115, #116, #121).

### Performance, Cross-Platform CI & Pre-Release Bug Fixes
- **UI & backend performance**: Precomputes Diff Review syntax/intraline layouts, offloads filesystem/JSON/file-viewer lexing off the UI thread, unifies `ActiveModal`, virtualizes heavy views, eliminates per-frame clones, uses O(1) subagent lookups, and hardens ACP/SSE/reader/diarizer hot paths (#118, #119, #122).
- **Security, reliability & cross-platform fixes**: Isolates Rex terminal multiplexer in Seatbelt and guard self-protection; hardens `git_guard`, inline interpreter rules, macOS updater, HTTP clients, AudioPlayer locking, resampler anti-aliasing, PDF/ZIP/deck bounds, and Linux/Windows CI builds (#116, #121, #124).
- **Final pre-release bug fixes**: Fixed level-2 `<project_slug>/<worktree>` walking in archived-worktree orphan cleanup and storage summary so active/dirty worktrees inside aged project containers are never deleted; fixed Compact sidebar inline Delete confirmation and Rename input clipping in `uniform_list`; restored Sidebar Shift Guard on hover Snooze/Archive buttons, cleared stale virtualized hover and dropdown menu states across shelf/modal transitions, and fixed `SnoozePicker` OS shortcut passthrough and `Ctrl+⌘` badge flashing; preserved locally edited/continued chats on T3 Code re-import; capped speaker diarization clustering core segments at 2,048 and removed an unchecked Linux PipeWire `.unwrap()`; added MoEShift pinned-source fallback and prebuilt binary archive filtering; validated Workspace App `initial_state` before writing manifest/HTML; and pinned `RUST_TOOLCHAIN` + `--locked` release builds.

## [1.0.3] - 2026-12-23

### macOS In-App Updater Fix
- **Fix `Info.plist` version parsing during macOS in-app updates**: Enables `allow_dtd: true` when parsing the XML output of `/usr/bin/plutil -convert xml1` in `parse_info_plist_versions` so Apple's `<!DOCTYPE plist ...>` header is no longer rejected by `roxmltree`, fixing `update bundle Info.plist missing CFBundleShortVersionString` during update verification (#111).

## [1.0.2] - 2026-12-22

### Chat, Settings & Project UX Polish
- **Inline thread delete confirmation**: Moves thread delete confirmation in the virtualized sidebar list directly onto the deleting row (for both comfortable and compact densities, preserving uniform row height and scroll position) instead of showing a detached banner at the top of the list (#110).
- **Keyboard-only `⌘N` project picker & project creation**: Makes `⌘N` open (or toggle) the project-picker overlay (`⌘⇧N` for quick new chat in the current project) with full keyboard navigation (`↑`/`↓`, `Tab`/`Shift+Tab`, `Ctrl+N`/`Ctrl+P`, `⌘1–9`, `⌘⇧O`), search-to-create pre-fill, and keyboard-only New Project controls (`Tab` or `⌘1`/`⌘2` for Develop/Office, `↵` to create, `⌘O` for existing folder) (#110).
- **Per-project & global Run commands**: Adds manual **Run commands** configuration in Project Settings → **Capabilities** and **Global run commands** in **Projects → All Projects**, surfaced together with auto-detected scripts in the Chat header `▶ Run` menu (#110).
- **Centered Model & Project settings panes**: Horizontally centers detail panes in Settings → **Models** and Settings → **Projects** to match the rest of Settings on wide displays (#110).
- **Wrapped multiline note & prompt placeholders**: Wraps empty-state placeholder text inside the Desk Meeting notes editors and global/project custom instruction editors instead of clipping horizontally (#110).
- **Default mode by project kind**: Defaults **Develop** projects to **Build** mode (even before Git is initialized) and **Office** projects to **Desk** mode, and preserves the selected project kind when adding an existing folder from the New Project modal (#110).

## [1.0.1] - 2026-12-22

### macOS Updater, App Icon & Release Script Fixes
- **Fix macOS in-app updater trust verification**: Prefixes the literal Apple Developer ID designated requirement passed to `codesign --verify -R` with `=` (`=anchor apple generic ...`) so `codesign` compiles it as requirement source text instead of failing with `No such file or directory / invalid requirement specification` (#109).
- **Fix garbled small macOS app icon**: Builds `AppIcon.icns` from `app-gpui/icons/icon.png` using Apple's `sips` + `iconutil -c icns` (1x and `@2x` sizes from `16x16` through `512x512`) instead of hand-packing PNG bytes into `icp5`, eliminating the corrupted 32x32 Finder icon (#109).
- **Resilient notarization signing & modern DMG packaging**: Adds exponential-backoff retries (`codesign_retry`) around `--timestamp` signing calls in `scripts/release-gpui-macos.sh` to ride out transient Apple Timestamp Authority drops, and prefers `diskutil image create from` on macOS 27+ (falling back to `hdiutil create` on macOS 15) to avoid `hdiutil` deprecation warnings (#109).

## [1.0.0] - 2026-12-22

### Workspace Dock, Code & Diff Review, Live Preview, Terminal & Split View
- **Unified right-hand Workspace Dock & Files/Code Viewer**: Consolidates Workspace, Files, Diff, Preview, and Desk tools into a unified right-hand dock with an in-app Files & Code Viewer featuring tree-sitter/syntax highlighting and quick line referencing (#105, #106).
- **Upgraded Diff Review**: Adds syntax-highlighted unified and side-by-side split diffs, intraline token highlights, incremental context expansion, turn-level checkpoint diffs, and batched line-level inline review comments (#105, #106).
- **Embedded Live HTML/Web Preview (`wry`)**: Renders workspace HTML, SVG, Markdown, and localhost dev-server pages natively inside the Preview tab via an isolated `aspreview` custom protocol with CSP, ephemeral incognito WebView storage, popup blocking, and `hidden_paths` containment (#105, #106).
- **Integrated Bottom Terminal Drawer & Project Scripts**: Adds a multi-tab bottom terminal drawer (`⌘J`) with auto-discovered and custom project scripts, worktree setup hooks, ANSI color rendering, localhost URL auto-detection, bounded output streaming, and full process-tree cleanup on quit (#105, #106).
- **Side-by-Side Split Thread View (`⌘\`)**: Adds a secondary thread pane right inside the main chat window with responsive dock width budgeting and quick swap/close controls (#105, #106).

### Clarification Cards, Sidebar Virtualization & Telemetry
- **Interactive `ask_user` Clarification Cards**: Adds structured single-select, multi-select, and custom-input clarification cards for built-in agent turns with per-session FIFO queuing for parallel tool calls and cross-window resolution sync (#105, #106).
- **Sidebar & Chat Ergonomics**: Virtualizes the sidebar thread list with isolated scroll state, restores always-visible search and contextual thread rows, moves Settings and Learn into the sidebar footer with an adaptive 5-mode switcher, adds configurable monospace typography, and adds live GPU usage telemetry (#105, #106).

### Built-in Entropy (`v0.16.0`), Voxtral Mini 4B Realtime & Dependency Refresh
- **Upgraded Entropy harness (`v0.15.1` → `v0.16.0`)**: Updates the embedded `entropy` crate and `EMBEDDED_VERSION` to `0.16.0`, wiring endpoint direct-secret redaction across turns, `/review`, and `distill_project_memory_with_masker` (#107).
- **Voxtral Mini 4B Realtime speech transcription**: Adds Mistral's Apache-2.0 4B streaming audio-LLM (`Q4_K_M`, `Q5_K_M`, `Q8_0`) across 13 languages via `transcribe.cpp` with synthesized chunk-span timestamps for VAD seeking and diarization (#107).
- **Bundled sidecar & workspace dependency updates**: Updates bundled `llama.cpp` (`b13468` → `b13604`), `kiwix-serve` (`3.8.2` → `4.0.0`), `gpui-kit` (`1.1`), `wry` (`0.58`), `tray-icon` (`0.28`), `muda` (`0.22`), `lopdf`, `quick-xml`, `zenavif`, `cpal`, `sysinfo`, `fancy-regex`, and `miskal` (#107).

### 1.0 Release Packaging, Security & Reliability Hardening
- **Signed macOS release & packaging compliance**: Adds `app-gpui/Entitlements.plist` granting `com.apple.security.device.audio-input` so Hardened Runtime signed/notarized builds retain microphone access for Chat dictation and Desk meeting capture; adds hash-pinned `app-gpui/mlx-requirements.lock` for reproducible, SHA-256-verified bundled MLX runtimes; enforces `MACOSX_DEPLOYMENT_TARGET=13.0` in bundle/CI builds; scans all Mach-O files in bundled MLX runtimes for codesigning; scopes `SHA256SUMS.txt` strictly to the current release version; and bundles GPL-3.0, Apache-2.0 (`safeagents`), and MIT (`atif-scan`) notices in `Contents/Resources/licenses/`.
- **App & runtime auto-updater hardening**: Verifies `codesign`, Team ID, and sealed `Info.plist` version parity (preventing downgrade/rollback attacks and update loops) on both in-place and DMG fallback macOS update paths; prunes stale staged bundles and cached DMGs; raises swap-helper shutdown timeout and bounds `stop_meeting()` on quit; and enforces HTTPS-only redirect allowlists and normalized URL checks across all runtime updaters (`llama.cpp`, `entropy`, `splash`, `basalt`, `moeshift`, `mlx`).
- **Workspace privacy (`hidden_paths`) & sandbox parity**: Passes merged `.entropy/config.toml` + project `hidden_paths`/`write_protected_paths` into macOS Seatbelt and Linux VM sandboxes; enforces `hidden_paths` across `files.rs`, workspace file indexing, checkpoint/working-tree diffs, and subdirectory `@diff`/`@staged`/`@git:<ref>`/`/review` (peeling annotated tags to commits); and eliminates mutex poison panics in `CheckpointStore`.
- **UI, Speech & Document polish**: Fixes Desk Mode "Meeting notes & terms" and slide bullets multi-line `Textarea` sizing (`rows(6).auto_grow(6, 16)`); fixes async `open_window` duplicate/orphan races in main, setup, and external presentation stage windows; hardens `wry` preview against `window.open` exfiltration, JS navigation scope leaks, stale worktree previews, and modal/presentation z-order overlap; fixes AVIF `imir` mirror axis inversion, PDF image/SMask decompression caps, ZIP image budget cache parity, `transcribe.cpp` control-token prompt fallback, non-VAD audio chunking, non-ASR GGUF filtering, and `I32`/`F64` audio stream support.

## [0.9.0] - 2026-12-20

### Built-in Entropy (`v0.15.1`) Harness Upgrade
- **Upgraded Entropy harness (`v0.14.1` → `v0.15.1`)**: Updates the embedded `entropy` crate and `EMBEDDED_VERSION` to `0.15.1`, bringing native `PathBoundaryRules` (`hidden_paths`/`write_protected_paths`) enforcement across workspace tools, LSP (`cached_diagnostics_summary_with_rules`), sub-agents, `preview_edit_or_write_with_rules` diff previews, `@diff`/`@staged`/`@problems`/`@git:<ref>` mentions (including rejecting raw blob/tree OIDs), `/review`, and worktree patch application; `compact_chat_with_config` manual compaction honoring `[compaction]` settings; opt-in 2-level sub-agent nesting (`subagent.max_depth`); configurable idle/foreground bash auto-backgrounding timeouts; and upstream sandbox, approval, wire-repair, and TUI/MCP hardening (#101).

### Local Inference Runtimes, Speech ANE Offload & App Auto-Updater
- **NVIDIA Blackwell Basalt runtime, hybrid MoE offload & thermal pacing**: Adds `crates/core/src/basalt.rs` for `.basalt` (`BASALTMF` v2/v3) packs on NVIDIA Blackwell GPUs, hybrid VRAM + host RAM MoE offloading, configurable thermal pacing (`Auto`/`Quiet`/`Cool`), MoEShift local GGUF shard reuse & unified-memory KV handling, Hugging Face CLI token reading & interactive login, core `mlx` release tracking, and Dense vs. MoE / Prefill vs. Decode Learn guides (#96, #97, #99).
- **Apple Neural Engine (Core ML) Speech acceleration & redesigned Speech settings**: Adds native macOS Core ML ANE Parakeet TDT v3 and `whisper.cpp` Core ML ANE encoder offload (`scripts/convert-hf-whisper-coreml.py`), NB-Whisper & KB-Whisper ANE models, optimized speaker diarization, and redesigned Settings → Speech controls (#97, #98, #99, #100, #102).
- **App auto-updater, tray refresh & Logs/About tabs**: Adds SHA-256- and `codesign`-verified macOS app auto-updates (`crates/core/src/app_update.rs`), simplified menu bar tray, and dedicated Settings → Logs and Settings → About tabs (#102, #103).

### Chat, Settings, Performance & UX Polish
- **Chat, Desk & Settings upgrades**: Adds pop-out chat windows, Dock status indicators, voice dictation draft chips, automation pre-check gates, per-model default run overrides (`ModelRunConfig`), shareable theme presets, long-thread turn windowing, fold/edit caches, incremental session refresh, `perf_bench`, and `SUPERVISER_PERF_LOG` frame telemetry (#100, #101).
- **Thread drag-and-drop, unified Archive & local-model charts**: Fixes sidebar thread drag-and-drop onto both empty and active chat inputs; unifies redundant Settle and Archive flows into a single **Archive** shelf (auto-migrating legacy `settled-chats.json`, auto-unpinning on archive, auto-expanding during search, and auto-restoring on send or pin); and adds strict ```` ```json ```` chart/dashboard visual fallback + clearer prompt guidance so smaller local models render native charts reliably.
- **Workspace hardening & bug fixes**: Hardened core sandbox rename/globstar/symlink rules, guard URL/path/wrapper/SSE policies, backend git patch/push/review filters & ACP permissions, and docs ZIP/PDF limits (#102, #103); fixed `ModelRunConfig` reasoning resets & live guard sync, per-model `context_target` fit propagation across context popovers/`room_for`/Connect/OpenCode ACP, live active-window theme preset repaints, long-thread windowed minimap active-turn tracking & post-layout jump alignment, and cross-thread voice draft chip isolation.

## [0.8.0] - 2026-12-18

### Apple Silicon MoEShift SSD-Streaming Runtime
- **MoEShift SSD-streamed 4-bit MoE models**: Integrates [MoEShift](https://github.com/aagedal/moeshift) (`moeshift --worker` behind the guard) with a pure-Rust GGUF routed-expert extractor (`layer_NNN.bin` + `manifest.json`), read-only SSD streaming, shard hard-linking, and bundled Apple Silicon packaging (`scripts/fetch-moeshift.sh`, pinned in `app-gpui/sidecars.json`), bringing **Qwen4 35B-A3B** (`UD-Q4_K_M`, ~5.5 GB RAM) and **NemoChonk Nano 95B-A7B** (`MXFP4_MOE`, ~8.5 GB RAM) to 16 GB+ Apple Silicon Macs (#93).

### Workspace Path Boundaries, Stop Gate, `/review` & `/doctor`
- **Per-project path protection & verification gates**: Adds per-project `hidden_paths` and `write_protected_paths` rules enforced across Seatbelt, Linux VM (`git_guard`), the guard proxy, Entropy workspace file tools, and host-side Docs/Speech tools; adds a configurable **Done check** Stop gate (`done_check_command`) with auto-detection, **Auto + Judge** pairing, and built-in `/review` and `/doctor` slash workflows (#94).

### Built-in Entropy (`v0.14.1`) Harness Upgrade
- **Upgraded Entropy harness (`v0.14.0` → `v0.14.1`)**: Updates the embedded `entropy` crate and `EMBEDDED_VERSION` to `0.14.1`, bringing approval bypass hardening (`xargs -S`, verify-wrapper normalization, Windows `cmd.exe` + POSIX shell segment unioning, unset `${...}` splicing checks), local `max_tokens`/`max_output_tokens` override ordering, `preview_edit_or_write` parity & Windows path-containment fixes, bounded 64 KiB sub-agent `LiveThinking`/`LiveText` streaming & synthesis telemetry, and updater/theme-editor reliability fixes.

### Pre-Release Security, Speech, Chat & Packaging Hardening
- **Security & sandbox hardening**: Enforced `trusted_host_client` approval gates for untrusted ACP MCP PR push/merge/auto-merge calls under `Approvals::Never`; enforced `hidden_paths`, `write_protected_paths`, and symlink rejection across `DocsToolProvider`, `SpeechToolProvider`, and Linux VM sandboxes (including protected repo/harness configs); replaced recursive `glob_match_ci` with an iterative $O(|p|\cdot|t|)$ matcher in `guard` and `core`; required verified SHA-256 checksums, `login_path()` for CMake, and `.env_clear()` for MoEShift builds; added PDF/spreadsheet file-size caps, ZIP central-directory decompression limits, and `.xlsx` cumulative media budgets in `superviser-docs`; and hardened RSS feed SSRF checks for IPv6 literals and non-global prefixes.
- **Speech, backend & runtime reliability**: Fixed Miskal ASR timestamp emission so VAD chunking, seeking, and diarization work cleanly; fixed live-mode silence-gap timestamp inversion; added Cohere Transcribe 2.0 partial recovery on `OutputTruncated`/`OutputRepetition` and automatic fallback on unsupported language hints; included HF Hub cache in `SpeechModelSpec::resolve_location`; fixed built-in cross-project `thread_read` and mutation explicit user approvals; added safe in-place skill editing and companion-script-preserving renames (`save_edited_skill`); fixed process-group teardown on unexpected server exit across all 4 runtimes; ordered updater rollback backup deletion after `current` activation; fixed `gguf.rs` `attention.sliding_window == 0` sizing; and ensured atomic persist-before-commit in project and feed settings.
- **Chat, Settings, Performance & Packaging**: Fixed Prompt Stash drawer keyboard nav & `Esc` dismissal, `⌘↵` memory-room confirmation and single-thread/draft dispatch, `HideSuccessful` vs `HideAll` tool visibility differentiation, `⌘⇧E`/`⌘⌥T` turn-fold toggling, lossless `>= 32 KiB` paste/quote/skill rollback, `/clear` full state detachment, `⌘1`–`⌘9`/`Ctrl+Tab` modal guards, Command Palette visual scroll offset & attention-thread capping, toast/Side Chat/minimap layout & focus polish, and Project Editor raw-memory footer save + normalized input re-sync; eliminated O(N²) Transcript Find rescans, cached `MinimapItem`s, reduced scroll/render cloning, and offloaded synchronous UI-thread disk/subprocess I/O; added `-DCMAKE_OSX_DEPLOYMENT_TARGET=13.0` to `scripts/fetch-moeshift.sh`, enforced `CFBundleVersion` parity in CI/release checks, and replaced remaining hardcoded `"Menlo"` fonts with `design::font::MONO`.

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
