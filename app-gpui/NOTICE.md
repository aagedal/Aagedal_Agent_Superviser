# Bundled runtimes

The macOS app bundles five local runtimes and models:

- **llama.cpp** (`llama-server` and the libraries it links, github.com/ggml-org/llama.cpp), MIT License, fetched by `scripts/fetch-llama-cpp.sh` from the release pinned (with SHA-256 checksums) in `sidecars.json`, with its `LICENSE` beside them in `Contents/Resources/llama.cpp`. It runs local GGUF models.
- **kiwix-tools** (`kiwix-serve`, github.com/kiwix/kiwix-tools), GPL-3.0-or-later License, fetched by `scripts/fetch-kiwix-tools.sh` from the release pinned (with SHA-256 checksums) in `sidecars.json` into `Contents/Resources/kiwix`. It serves offline ZIM knowledge libraries (Wikipedia, MDN, DevDocs, etc.) over localhost.
- **MoEShift** (`moeshift`, github.com/davide-troiani/moeshift), MIT License, fetched and built on Apple Silicon by `scripts/fetch-moeshift.sh` from the release pinned (with SHA-256 checksum) in `sidecars.json` into `Contents/Resources/moeshift`. It streams routed MoE experts read-only from SSD so large 4-bit MoE models (like Qwen4 35B-A3B and NemoChonk Nano 95B-A7B) run on 16 GB+ Apple Silicon Macs.
- **whisper.cpp** (`whisper-server`, github.com/ggml-org/whisper.cpp), MIT License, fetched and built with Core ML ANE support on Apple Silicon by `scripts/fetch-whisper-cpp.sh` from the release pinned (with SHA-256 checksums) in `sidecars.json` into `Contents/Resources/whisper.cpp`. It offloads the Whisper audio encoder to the Apple Neural Engine (`MLComputeUnitsCPUAndNeuralEngine`) with CPU decoding so speech transcription runs with 0% GPU contention alongside local LLMs.
- **Silero VAD v4** (`silero_vad_v4.onnx`, github.com/snakers4/silero-vad), MIT License, bundled in `crates/speech/assets/silero_vad_v4.onnx` for local voice activity detection and silence removal.

Optional / on-demand runtimes (not bundled in default releases):

- **Apple Silicon MLX runtime** (`mlx` / `mlx-lm`, MIT License; standalone CPython, PSF License; `uv`, MIT / Apache-2.0 License) is installed automatically on demand on first MLX model use (or optionally bundled offline with `scripts/bundle-gpui-macos.sh --with-mlx`, assembled by `scripts/fetch-mlx-runtime.sh` into `Contents/Resources/mlx`). It runs local MLX models on Apple Silicon unified memory.

Signed releases re-sign all bundled Mach-O binaries and shared libraries with the app's Developer ID certificate for Apple Hardened Runtime and notarization.

## Third-party code notices

Agent Superviser is licensed under GPL-3.0-or-later (`Contents/Resources/licenses/LICENSE`) and includes Rust ports of:

- **safeagents** (Apache-2.0, `Contents/Resources/licenses/NOTICE-guard.md` and `Contents/Resources/licenses/LICENSE-safeagents`)
- **atif-scan** (MIT, `Contents/Resources/licenses/NOTICE-scan.md` and `Contents/Resources/licenses/LICENSE-atif-scan`)
