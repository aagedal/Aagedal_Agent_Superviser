#!/usr/bin/env bash
set -euo pipefail

# Downloads, SHA-256 verifies, and compiles the pinned whisper.cpp Apple Silicon Core ML (ANE)
# `whisper-server` binary from `app-gpui/sidecars.json` into `app-gpui/binaries/whisper.cpp/`
# alongside `LICENSE` and `VERSION`.
# Reuses existing files if `app-gpui/binaries/.whisper.cpp.sha256` already matches the pinned digest.
#
# Usage:
#   ./scripts/fetch-whisper-cpp.sh
#   ./scripts/fetch-whisper-cpp.sh --target aarch64-apple-darwin

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
TARGET=""

while [ "$#" -gt 0 ]; do
  case "$1" in
    --target)
      TARGET="${2:?missing value for --target}"
      shift 2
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
    *)
      echo "whisper.cpp Core ML ANE bundling is only supported on Apple Silicon (aarch64-apple-darwin)." >&2
      exit 0
      ;;
  esac
fi

if [ "$TARGET" != "aarch64-apple-darwin" ]; then
  echo "Skipping whisper.cpp Core ML fetch for non-Apple-Silicon target: $TARGET"
  exit 0
fi

python3 - "$ROOT" "$TARGET" <<'PY'
import hashlib
import json
import os
import shutil
import stat
import subprocess
import sys
import tempfile

root, target = sys.argv[1], sys.argv[2]
sidecars_path = os.path.join(root, "app-gpui", "sidecars.json")
with open(sidecars_path, "r", encoding="utf-8") as f:
    pins = json.load(f)

pin = pins.get("whisper-server")
if not isinstance(pin, dict):
    sys.exit("app-gpui/sidecars.json is missing 'whisper-server'")

build = pin.get(target)
if not isinstance(build, dict):
    sys.exit(f"app-gpui/sidecars.json has no whisper-server entry for {target}")

url = build["url"]
expected_sha = build["sha256"]
version = build.get("version") or pin.get("version", "")
folder = pin.get("folder", "whisper.cpp")

binaries_dir = os.path.join(root, "app-gpui", "binaries")
dest = os.path.join(binaries_dir, folder)
marker = os.path.join(binaries_dir, f".{folder}.sha256")
version_file = os.path.join(dest, "VERSION")
os.makedirs(binaries_dir, exist_ok=True)

# Bump stamp suffix when build/strip flags or Core ML compute-unit patch change so cached binaries rebuild.
cache_stamp = f"{expected_sha}:coreml-ane-v3"

if (
    os.path.isfile(os.path.join(dest, "whisper-server"))
    and os.path.isfile(marker)
    and open(marker, "r", encoding="utf-8").read().strip() == cache_stamp
):
    if version and (
        not os.path.isfile(version_file)
        or open(version_file, "r", encoding="utf-8").read().strip() != version
    ):
        with open(version_file, "w", encoding="utf-8") as f:
            f.write(version + "\n")
    print(f"Using cached {dest} ({version or expected_sha[:12]})")
    sys.exit(0)

if not shutil.which("cmake"):
    sys.exit("cmake is required to build bundled whisper-server (install via `brew install cmake`, or pass --no-whisper)")

with tempfile.TemporaryDirectory(prefix="superviser-whisper-cpp-") as tmp:
    archive = os.path.join(tmp, url.rsplit("/", 1)[-1])
    print(f"Downloading {url}...")
    subprocess.run(
        ["curl", "--proto", "=https", "--tlsv1.2", "--fail", "--location", "--silent", "--show-error", "--output", archive, url],
        check=True,
    )

    h = hashlib.sha256()
    with open(archive, "rb") as f:
        for chunk in iter(lambda: f.read(1024 * 1024), b""):
            h.update(chunk)
    actual_sha = h.hexdigest()
    if actual_sha != expected_sha:
        sys.exit(f"SHA-256 mismatch for {url}: expected {expected_sha}, got {actual_sha}")

    unpacked = os.path.join(tmp, "src")
    os.makedirs(unpacked, exist_ok=True)
    subprocess.run(["tar", "-xzf", archive, "-C", unpacked], check=True)

    src_root = None
    for entry in os.listdir(unpacked):
        candidate = os.path.join(unpacked, entry)
        if os.path.isdir(candidate) and os.path.isfile(os.path.join(candidate, "CMakeLists.txt")):
            src_root = candidate
            break
    if not src_root:
        sys.exit("CMakeLists.txt not found in whisper.cpp archive")

    # Allow selecting Core ML compute units via `WHISPER_COREML_COMPUTE_UNITS` so Agent Superviser
    # can pin Whisper's Core ML encoder strictly to `MLComputeUnitsCPUAndNeuralEngine` (0% GPU
    # contention alongside local LLMs) while preserving `MLComputeUnitsAll` as default.
    encoder_mm = os.path.join(src_root, "src", "coreml", "whisper-encoder.mm")
    if os.path.isfile(encoder_mm):
        with open(encoder_mm, "r", encoding="utf-8") as f:
            src_mm = f.read()
        needle = "config.computeUnits = MLComputeUnitsAll;"
        replacement = """const char * units_env = getenv("WHISPER_COREML_COMPUTE_UNITS");
    if (units_env != NULL && strcmp(units_env, "cpu_and_ane") == 0) {
        config.computeUnits = MLComputeUnitsCPUAndNeuralEngine;
    } else if (units_env != NULL && strcmp(units_env, "cpu_only") == 0) {
        config.computeUnits = MLComputeUnitsCPUOnly;
    } else if (units_env != NULL && strcmp(units_env, "cpu_and_gpu") == 0) {
        config.computeUnits = MLComputeUnitsCPUAndGPU;
    } else {
        config.computeUnits = MLComputeUnitsAll;
    }"""
        if needle in src_mm:
            if "#include <string.h>" not in src_mm:
                src_mm = src_mm.replace("#include <stdlib.h>", "#include <stdlib.h>\n#include <string.h>", 1)
            src_mm = src_mm.replace(needle, replacement, 1)
            with open(encoder_mm, "w", encoding="utf-8") as f:
                f.write(src_mm)
        else:
            sys.exit(f"Expected computeUnits line not found in {encoder_mm}")
    else:
        sys.exit(f"Expected Core ML encoder source not found: {encoder_mm}")

    build_dir = os.path.join(tmp, "build")
    jobs = str(min(max(os.cpu_count() or 4, 1), 16))
    print(f"Building whisper.cpp {version} whisper-server for Apple Silicon (Core ML ANE, portable arm64)...")
    subprocess.run(
        [
            "cmake", "-S", src_root, "-B", build_dir,
            "-DCMAKE_BUILD_TYPE=Release",
            "-DCMAKE_OSX_ARCHITECTURES=arm64",
            "-DCMAKE_OSX_DEPLOYMENT_TARGET=13.0",
            "-DBUILD_SHARED_LIBS=OFF",
            "-DWHISPER_COREML=ON",
            "-DWHISPER_COREML_ALLOW_FALLBACK=ON",
            "-DGGML_METAL=OFF",
            "-DGGML_NATIVE=OFF",
            "-DWHISPER_BUILD_EXAMPLES=ON",
            "-DWHISPER_BUILD_SERVER=ON",
            "-DWHISPER_BUILD_TESTS=OFF",
            "-DWHISPER_SDL2=OFF",
            "-DWHISPER_CURL=OFF",
        ],
        check=True,
    )
    subprocess.run(
        ["cmake", "--build", build_dir, "--target", "whisper-server", "--parallel", jobs],
        check=True,
    )

    built_bin = None
    for rel in ("bin/whisper-server", "examples/server/whisper-server"):
        candidate = os.path.join(build_dir, rel)
        if os.path.isfile(candidate):
            built_bin = candidate
            break
    if not built_bin:
        sys.exit("Built whisper-server binary not found")

    staged = tempfile.mkdtemp(prefix=f".{folder}.stage-", dir=binaries_dir)
    try:
        dst_bin = os.path.join(staged, "whisper-server")
        shutil.copy2(built_bin, dst_bin)
        os.chmod(dst_bin, os.stat(dst_bin).st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)
        if shutil.which("strip"):
            subprocess.run(["strip", "-S", "-x", dst_bin], check=True)
            if shutil.which("codesign"):
                subprocess.run(["codesign", "--force", "--sign", "-", dst_bin], check=True)

        license_src = os.path.join(src_root, "LICENSE")
        if os.path.isfile(license_src):
            shutil.copy2(license_src, os.path.join(staged, "LICENSE"))

        if version:
            with open(os.path.join(staged, "VERSION"), "w", encoding="utf-8") as f:
                f.write(version + "\n")

        os.chmod(staged, 0o755)
        if os.path.exists(marker):
            os.remove(marker)
        if os.path.exists(dest):
            shutil.rmtree(dest)
        os.replace(staged, dest)
        staged = None
        with open(marker, "w", encoding="utf-8") as f:
            f.write(cache_stamp + "\n")
    finally:
        if staged and os.path.exists(staged):
            shutil.rmtree(staged, ignore_errors=True)

print(f"Bundled whisper-server ({version}, Core ML ANE) into {dest}")
PY
