# Bundled runtimes

The macOS app bundles four local runtimes and models:

- **llama.cpp** (`llama-server` and the libraries it links, github.com/ggml-org/llama.cpp), MIT License, fetched by `scripts/fetch-llama-cpp.sh` from the release pinned (with SHA-256 checksums) in `sidecars.json`, with its `LICENSE` beside them in `Contents/Resources/llama.cpp`. It runs local GGUF models.
- **kiwix-tools** (`kiwix-serve`, github.com/kiwix/kiwix-tools), GPL-3.0-or-later License, fetched by `scripts/fetch-kiwix-tools.sh` from the release pinned (with SHA-256 checksums) in `sidecars.json` into `Contents/Resources/kiwix`. It serves offline ZIM knowledge libraries (Wikipedia, MDN, DevDocs, etc.) over localhost.
- **Apple Silicon MLX runtime** (`mlx` / `mlx-lm`, MIT License; standalone CPython, PSF License; `uv`, MIT / Apache-2.0 License), assembled on Apple Silicon builds by `scripts/fetch-mlx-runtime.sh` into `Contents/Resources/mlx`. It runs local MLX models offline on Apple Silicon unified memory.
- **Silero VAD v4** (`silero_vad_v4.onnx`, github.com/snakers4/silero-vad), MIT License, bundled in `crates/speech/assets/silero_vad_v4.onnx` for local voice activity detection and silence removal.

All four are unmodified upstream distributions. Signed releases re-sign all bundled Mach-O binaries and shared libraries with the app's Developer ID certificate for Apple Hardened Runtime and notarization.
