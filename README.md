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

macOS (Apple Silicon) is the primary, signed release target. Windows and Linux support (including NVIDIA Blackwell) is experimental and not yet packaged.

### Models

- **Curated catalog that fits your machine.** Models are pinned to Hub commits with SHA-256 checksums and only offered if they fit in memory at 64k context (32k minimum), always 4-bit or better. Settings shows four picks first: most capable, fast, lighter, and basic tasks. Catalog: `catalog/sources.json` → `catalog/curated.json`.
- **Downloads** are resumable, checksum-verified, and refused up front if they won't fit in memory or on disk.
- **Reuses models you already have** from the Hugging Face cache, LM Studio, Ollama, llama.cpp and oMLX — in place, nothing copied or deleted.

### Running models

- **Bundled llama.cpp**, so nothing needs installing. Several models can run at once if they fit; the guard routes each request to the model it names.
- **Tuned for coding agents:** an 8-bit KV cache so more context fits, the sampling each model card recommends, and n-gram speculative decoding — returning a file with a small edit runs 6–7× faster with identical output.
- **Fast resume:** a model's last conversation is saved to disk when it unloads and restored on start, so a 24k-token prompt takes 0.1 s instead of 11 s.
- **MLX** (Apple Silicon): MLX safetensors models run behind the guard alongside GGUF, with a one-click managed install.
- **MoEShift SSD streaming** (Apple Silicon): large MoE models stream experts from SSD, e.g. Qwen4 35B-A3B in ~5.5 GB of RAM and NemoChonk Nano 95B-A7B in ~8.5 GB, so they run on 16 GB Macs. Uses [MoEShift](https://github.com/davide-troiani/moeshift).
- **Basalt** (NVIDIA Blackwell, experimental): 35B–95B MoE packs split across VRAM and system RAM on 16–32 GB RTX 50-series / DGX Spark GPUs.

### Safety

- **Guard** (`crates/guard`): blocks undeclared tools, unexpected hosts and attempts to tamper with the app, and journals flagged calls. It also **heals** tool calls that local models write as plain text (Hermes/Qwen, Qwen XML, Inkling, Mistral formats) into real calls, which then go through the same checks.
- **Scanner** (`crates/scan`): a Rust port of safeagents' 19 local-safety checks — credential access, sandbox and proxy bypass, other agents' sessions, delegation to other models, and more. Verified identical to the Python original on 1,615 calls; ~0.3 ms per call.
- **Judge** (optional, off by default): a small decision model ([d3-mini](https://huggingface.co/vllm-sr/d3-mini)) reviews calls the scanner warns about. On the [safeagents judge bench](https://huggingface.co/datasets/harness-hub/safeagents-judge-bench) it blocks 92% of bad calls and 6% of legitimate ones. Needs ~5.7 GB.
- **Sandbox** (macOS, `crates/core/src/sandbox/`): agents run under Seatbelt, writing only to the project and caches, with credentials, keychains, browser data and the app's own keys unreadable. Optionally, a per-project Linux VM (Apple `container`, macOS 26+) that sees only the project folder.
- **Projects** (`crates/core/src/project.rs`): per-project folders, isolation, internet and website allowlists, enabled tools, blocked programs and approval rules — enforced by both the sandbox and the guard.

### Agents and harnesses

- **[Entropy](https://github.com/aagedal/entropy)**, the built-in coding harness and default chat engine. Its prompt and tool schemas stay under ~850 tokens, leaving local models almost their whole context window. Highlights:
  - forgiving edits, multi-file patches and diff previews before approval
  - sub-agents, background workers and worktrees
  - Plan mode, `/goal` autonomous runs, branching, and `/undo`
  - MCP (stdio and HTTP, with OAuth), LSP, skills and custom agents
  - path rules, scoped approvals, secret masking and loop guards

  See the [Entropy repo](https://github.com/aagedal/entropy) for the full feature list.
- **Offline knowledge:** bundled `kiwix-serve` lets models search and cite offline Wikipedia, MDN, DevDocs and other `.zim` archives. Manage them in Settings → Knowledge.
- **External harnesses:** Settings → Connect gives setup instructions for Pi, OpenCode, Codex CLI and any OpenAI-compatible client, all routed through the guard.

### App

- **Menu bar app** (native GPUI): load and unload models, follow tool calls live, and open chat and setup. It keeps the Mac awake while models download or agents work.
- **Signed releases and auto-updates:** notarized DMGs with bundled sidecars, and a verified in-app updater.

## Develop

Needs Rust 1.100+ (CI pins 1.100.1 via `RUST_TOOLCHAIN` in `.github/workflows/ci.yml`; locked dependencies alone already require 1.98).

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
