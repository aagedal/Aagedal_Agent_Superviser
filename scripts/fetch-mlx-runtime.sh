#!/usr/bin/env bash
set -euo pipefail

# Builds a self-contained, relocatable Apple Silicon MLX runtime into `app-gpui/binaries/mlx/`
# containing:
#   - `python/`  standalone relocatable CPython 3.12 + `mlx-lm` (installed via `uv`)
#   - `uv`       standalone arm64 `uv` binary (used for fast offline-free weekly updates)
#   - `VERSION`      installed `mlx-lm` version string (e.g. `0.32.3.dev0`)
#   - `MLX_VERSION`  installed core `mlx` version string (e.g. `0.33.0`)
#
# Reuses existing files if `app-gpui/binaries/.mlx.stamp` matches unless `--refresh` is passed.
# Skips cleanly on non-Apple-Silicon targets (MLX requires Apple Silicon).
#
# Usage:
#   ./scripts/fetch-mlx-runtime.sh
#   ./scripts/fetch-mlx-runtime.sh --target aarch64-apple-darwin
#   ./scripts/fetch-mlx-runtime.sh --refresh

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
TARGET=""
REFRESH=0
PYTHON_VERSION="${PYTHON_VERSION:-3.12.9}"
UV_PINNED_VERSION="0.13.11"
UV_PINNED_SHA256="616883f2325f29ae6788147da00ad262cadd54eae17c8c79c61f848697deefbd"
UV_VERSION="${UV_VERSION:-$UV_PINNED_VERSION}"
if [ -z "${UV_SHA256:-}" ] && [ "$UV_VERSION" = "$UV_PINNED_VERSION" ]; then
  UV_SHA256="$UV_PINNED_SHA256"
fi
UV_ARCHIVE_NAME="uv-aarch64-apple-darwin.tar.gz"
UV_URL_ARM64="https://github.com/astral-sh/uv/releases/download/${UV_VERSION}/${UV_ARCHIVE_NAME}"
# Pin upstream mlx-lm commit with Qwen4 (`qwen4_exp`) support until PyPI publishes mlx-lm >= 0.32.3.
MLX_LM_SPEC="${MLX_LM_SPEC:-mlx-lm @ git+https://github.com/ml-explore/mlx-lm.git@3c5fda5c25b7a0822fbd5db7d4b9223a6f9a18ca}"
# Require core mlx >= 0.33.0 (improved Metal qmv/qmm/FP4 kernels, M1/M2 SDPA fixes, sliding-window attention).
MLX_SPEC="${MLX_SPEC:-mlx>=0.33.0}"

while [ "$#" -gt 0 ]; do
  case "$1" in
    --target)
      TARGET="${2:?missing value for --target}"
      shift 2
      ;;
    --refresh)
      REFRESH=1
      shift
      ;;
    *)
      echo "Unknown option: $1" >&2
      exit 1
      ;;
  esac
done

if [ -z "$TARGET" ]; then
  case "$(uname -s):$(uname -m)" in
    Darwin:arm64) TARGET="aarch64-apple-darwin" ;;
    Darwin:x86_64) TARGET="x86_64-apple-darwin" ;;
    *)
      echo "Unsupported host platform for macOS MLX bundle: $(uname -s)/$(uname -m)" >&2
      exit 1
      ;;
  esac
fi

if [ "$TARGET" != "aarch64-apple-darwin" ]; then
  echo "Skipping MLX runtime bundle for $TARGET (MLX requires Apple Silicon)."
  exit 0
fi

if [ "$(uname -s):$(uname -m)" != "Darwin:arm64" ]; then
  echo "Cannot build Apple Silicon MLX runtime on $(uname -s)/$(uname -m); run on an Apple Silicon Mac." >&2
  exit 1
fi

BINARIES_DIR="$ROOT/app-gpui/binaries"
DEST="$BINARIES_DIR/mlx"
STAMP="$BINARIES_DIR/.mlx.stamp"
LOCKFILE="$ROOT/app-gpui/mlx-requirements.lock"
if [ -f "$LOCKFILE" ]; then
  LOCK_SHA256="$(shasum -a 256 "$LOCKFILE" | awk '{print tolower($1)}')"
else
  LOCK_SHA256="none"
fi
mkdir -p "$BINARIES_DIR"

if [ "$REFRESH" -eq 0 ] \
  && [ -x "$DEST/python/bin/python3" ] \
  && [ -x "$DEST/uv" ] \
  && [ -f "$DEST/VERSION" ] \
  && [ -f "$DEST/MLX_VERSION" ] \
  && [ -f "$STAMP" ] \
  && grep -qxF "target=$TARGET" "$STAMP" \
  && grep -qxF "python=$PYTHON_VERSION" "$STAMP" \
  && grep -qxF "uv=$UV_VERSION" "$STAMP" \
  && grep -qxF "spec=$MLX_LM_SPEC" "$STAMP" \
  && grep -qxF "mlx_spec=$MLX_SPEC" "$STAMP" \
  && grep -qxF "lock_sha256=$LOCK_SHA256" "$STAMP"; then
  CACHED_VER="$(tr -d '\r\n' < "$DEST/VERSION")"
  CACHED_MLX_VER="$(tr -d '\r\n' < "$DEST/MLX_VERSION")"
  echo "Using cached MLX runtime in $DEST (mlx-lm $CACHED_VER, mlx $CACHED_MLX_VER)"
  exit 0
fi

if [ -n "${UV_SHA256:-}" ]; then
  EXPECTED_UV_SHA="$(printf '%s' "$UV_SHA256" | tr '[:upper:]' '[:lower:]' | tr -d '\r\n')"
else
  echo "Refusing to download uv ${UV_VERSION} without an explicit UV_SHA256 pin." >&2
  exit 1
fi
if [ "${#EXPECTED_UV_SHA}" -ne 64 ] || ! printf '%s' "$EXPECTED_UV_SHA" | grep -Eq '^[0-9a-f]{64}$'; then
  echo "Invalid or missing SHA-256 checksum for uv ${UV_VERSION}: '$EXPECTED_UV_SHA'" >&2
  exit 1
fi

TMP_DIR="$(mktemp -d "$BINARIES_DIR/.mlx-stage.XXXXXX")"
trap 'rm -rf "$TMP_DIR"' EXIT

STAGE="$TMP_DIR/mlx"
mkdir -p "$STAGE"

# Fetch pinned standalone arm64 uv and verify its SHA-256 digest before extraction.
echo "Downloading pinned standalone uv ${UV_VERSION} ($UV_URL_ARM64)..."
UV_ARCHIVE="$TMP_DIR/$UV_ARCHIVE_NAME"
curl --proto '=https' --tlsv1.2 --fail --location --silent --show-error --output "$UV_ARCHIVE" "$UV_URL_ARM64"
ACTUAL_UV_SHA="$(shasum -a 256 "$UV_ARCHIVE" | awk '{print tolower($1)}')"
if [ "$ACTUAL_UV_SHA" != "$EXPECTED_UV_SHA" ]; then
  echo "SHA-256 mismatch for uv ${UV_VERSION}: expected $EXPECTED_UV_SHA, got $ACTUAL_UV_SHA" >&2
  exit 1
fi
mkdir -p "$TMP_DIR/uv-extract"
tar -xzf "$UV_ARCHIVE" -C "$TMP_DIR/uv-extract"
UV_EXTRACTED="$(find "$TMP_DIR/uv-extract" -maxdepth 2 -type f -name uv -print -quit)"
if [ -z "$UV_EXTRACTED" ] || [ ! -f "$UV_EXTRACTED" ]; then
  echo "Downloaded uv archive did not contain a 'uv' binary." >&2
  exit 1
fi
cp "$UV_EXTRACTED" "$STAGE/uv"
chmod 755 "$STAGE/uv"

# Install a standalone relocatable CPython build into a temporary root, then move it to $STAGE/python.
echo "Installing standalone relocatable Python $PYTHON_VERSION via uv..."
PY_INSTALL_ROOT="$TMP_DIR/py-install"
mkdir -p "$PY_INSTALL_ROOT"
UV_PYTHON_INSTALL_DIR="$PY_INSTALL_ROOT" "$STAGE/uv" python install "$PYTHON_VERSION" --managed-python --no-bin

PY_DIR="$(find "$PY_INSTALL_ROOT" -mindepth 1 -maxdepth 1 -type d -name 'cpython-*' -print -quit)"
if [ -z "$PY_DIR" ] || [ ! -x "$PY_DIR/bin/python3" ]; then
  echo "Standalone Python installation failed in $PY_INSTALL_ROOT" >&2
  exit 1
fi
mv "$PY_DIR" "$STAGE/python"

# Ensure bin/python3 and bin/python are relative symlinks inside python/bin (never absolute build paths).
PY_VER_BIN="$(basename "$(readlink "$STAGE/python/bin/python3" 2>/dev/null || echo "python${PYTHON_VERSION%.*}")")"
if [ -f "$STAGE/python/bin/$PY_VER_BIN" ]; then
  ln -sf "$PY_VER_BIN" "$STAGE/python/bin/python3"
  ln -sf "python3" "$STAGE/python/bin/python"
fi

# Install mlx-lm directly into the standalone Python tree (no pyvenv.cfg, zero build-machine paths).
# If a hash-locked requirements file exists at app-gpui/mlx-requirements.lock, enforce --require-hashes.
# Unset MACOSX_DEPLOYMENT_TARGET so uv selects the host's macOS arm64 wheels (e.g. mlx>=0.33.0 on macosx_15_0+),
# and provide the pretend version for setuptools-scm when building the SHA-256-pinned mlx-lm commit tarball.
echo "Installing ${MLX_LM_SPEC} and ${MLX_SPEC} into standalone Python..."
if [ -f "$ROOT/app-gpui/mlx-requirements.lock" ]; then
  env -u MACOSX_DEPLOYMENT_TARGET \
    SETUPTOOLS_SCM_PRETEND_VERSION_FOR_MLX_LM="${SETUPTOOLS_SCM_PRETEND_VERSION_FOR_MLX_LM:-0.32.3.dev0}" \
    "$STAGE/uv" pip install --break-system-packages --python "$STAGE/python/bin/python3" --no-compile --require-hashes -r "$ROOT/app-gpui/mlx-requirements.lock"
else
  env -u MACOSX_DEPLOYMENT_TARGET \
    "$STAGE/uv" pip install --break-system-packages --python "$STAGE/python/bin/python3" --upgrade --no-compile "$MLX_LM_SPEC" "$MLX_SPEC"
fi

# Verify relocatable import and record installed mlx-lm and core mlx versions.
MLX_VERSION="$(PYTHONNOUSERSITE=1 "$STAGE/python/bin/python3" -c 'import importlib.metadata as m; print(m.version("mlx-lm"))')"
if [ -z "$MLX_VERSION" ]; then
  echo "Could not determine installed mlx-lm version." >&2
  exit 1
fi
printf '%s\n' "$MLX_VERSION" > "$STAGE/VERSION"
MLX_CORE_VERSION="$(PYTHONNOUSERSITE=1 "$STAGE/python/bin/python3" -c 'import importlib.metadata as m; print(m.version("mlx"))')"
if [ -z "$MLX_CORE_VERSION" ]; then
  echo "Could not determine installed core mlx version." >&2
  exit 1
fi
printf '%s\n' "$MLX_CORE_VERSION" > "$STAGE/MLX_VERSION"

# Prune build-only files, caches, GUI toolkits, and static archives to keep the bundle lean
# and cleanly signable/notarizable on macOS.
echo "Trimming bundled Python tree for signing & size..."
PYTHON_MAJOR_MINOR="${PYTHON_VERSION%.*}"
rm -rf \
  "$STAGE/python/include" \
  "$STAGE/python/share" \
  "$STAGE/python/lib/tcl"* \
  "$STAGE/python/lib/tk"* \
  "$STAGE/python/lib/itcl"* \
  "$STAGE/python/lib/tdbc"* \
  "$STAGE/python/lib/thread"* \
  "$STAGE/python/lib/python${PYTHON_MAJOR_MINOR}/test" \
  "$STAGE/python/lib/python${PYTHON_MAJOR_MINOR}/idlelib" \
  "$STAGE/python/lib/python${PYTHON_MAJOR_MINOR}/tkinter" \
  "$STAGE/python/lib/python${PYTHON_MAJOR_MINOR}/turtledemo" \
  "$STAGE/python/lib/python${PYTHON_MAJOR_MINOR}/ensurepip"
find "$STAGE/python" -type d -name "__pycache__" -exec rm -rf {} + 2>/dev/null || true
find "$STAGE/python" -type f \( -name "*.pyc" -o -name "*.pyo" -o -name "*.a" \) -delete 2>/dev/null || true
# Remove generated console-script shims in python/bin/ whose shebangs hardcode the temp staging path;
# Agent Superviser invokes `python/bin/python3 -m mlx_lm.server` directly.
find "$STAGE/python/bin" -mindepth 1 -maxdepth 1 ! -name "python*" -delete 2>/dev/null || true

# Smoke-test after trimming (with isolated site-packages) to ensure mlx_lm.server imports cleanly.
PYTHONNOUSERSITE=1 "$STAGE/python/bin/python3" -c 'import mlx.core, mlx_lm.server; print("OK mlx", mlx.core.__version__)'

rm -f "$STAMP"
rm -rf "$DEST"
mv "$STAGE" "$DEST"
cat > "$STAMP" <<EOF
target=$TARGET
python=$PYTHON_VERSION
uv=$UV_VERSION
spec=$MLX_LM_SPEC
mlx_spec=$MLX_SPEC
lock_sha256=$LOCK_SHA256
mlx_lm=$MLX_VERSION
mlx=$MLX_CORE_VERSION
EOF

echo "Bundled MLX runtime (mlx-lm $MLX_VERSION, mlx ${MLX_CORE_VERSION:-unknown}, Python $PYTHON_VERSION) into $DEST"
