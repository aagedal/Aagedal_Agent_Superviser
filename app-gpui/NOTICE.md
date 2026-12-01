# Bundled runtimes

The macOS app bundles two local inference runtimes:

- **llama.cpp** (`llama-server` and the libraries it links, github.com/ggml-org/llama.cpp), MIT License, fetched by `scripts/fetch-llama-cpp.sh` from the release pinned (with SHA-256 checksums) in `sidecars.json`, with its `LICENSE` beside them in `Contents/Resources/llama.cpp`. It runs local GGUF models.
- **Apple Silicon MLX runtime** (`mlx` / `mlx-lm`, MIT License; standalone CPython, PSF License; `uv`, MIT / Apache-2.0 License), assembled on Apple Silicon builds by `scripts/fetch-mlx-runtime.sh` into `Contents/Resources/mlx`. It runs local MLX models offline on Apple Silicon unified memory.

Both are unmodified upstream distributions. Signed releases re-sign all bundled Mach-O binaries and shared libraries with the app's Developer ID certificate for Apple Hardened Runtime and notarization.
