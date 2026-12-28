#!/usr/bin/env bash
set -euo pipefail

# Downloads, SHA-256 verifies, and compiles the pinned MoEShift Apple Silicon Metal binary from
# `app-gpui/sidecars.json` into `app-gpui/binaries/moeshift/` alongside `LICENSE` and `VERSION`.
# Reuses existing files if `app-gpui/binaries/.moeshift.sha256` already matches the pinned digest.
#
# Usage:
#   ./scripts/fetch-moeshift.sh
#   ./scripts/fetch-moeshift.sh --target aarch64-apple-darwin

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
      echo "MoEShift bundling is only supported on Apple Silicon (aarch64-apple-darwin)." >&2
      exit 0
      ;;
  esac
fi

if [ "$TARGET" != "aarch64-apple-darwin" ]; then
  echo "Skipping MoEShift fetch for non-Apple-Silicon target: $TARGET"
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

pin = pins.get("moeshift")
if not isinstance(pin, dict):
    sys.exit("app-gpui/sidecars.json is missing 'moeshift'")

build = pin.get(target)
if not isinstance(build, dict):
    sys.exit(f"app-gpui/sidecars.json has no moeshift entry for {target}")

url = build["url"]
expected_sha = build["sha256"]
version = build.get("version") or pin.get("version", "")
folder = pin.get("folder", "moeshift")

binaries_dir = os.path.join(root, "app-gpui", "binaries")
dest = os.path.join(binaries_dir, folder)
marker = os.path.join(binaries_dir, f".{folder}.sha256")
version_file = os.path.join(dest, "VERSION")
os.makedirs(binaries_dir, exist_ok=True)

# Bump stamp suffix when build/strip flags change so cached binaries rebuild cleanly.
cache_stamp = f"{expected_sha}:stripped-v1"

if (
    os.path.isfile(os.path.join(dest, "moeshift"))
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
    sys.exit("cmake is required to build bundled MoEShift (install via `brew install cmake`, or pass --no-moeshift)")

with tempfile.TemporaryDirectory(prefix="superviser-moeshift-") as tmp:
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
        sys.exit("CMakeLists.txt not found in MoEShift archive")

    build_dir = os.path.join(tmp, "build")
    jobs = str(min(max(os.cpu_count() or 4, 1), 16))
    print(f"Building MoEShift {version} for Apple Silicon Metal (portable arm64)...")
    subprocess.run(
        [
            "cmake", "-S", src_root, "-B", build_dir,
            "-DCMAKE_BUILD_TYPE=Release",
            "-DCMAKE_OSX_ARCHITECTURES=arm64",
            "-DCMAKE_OSX_DEPLOYMENT_TARGET=13.0",
            "-DBUILD_SHARED_LIBS=OFF",
            "-DGGML_METAL=ON",
            "-DGGML_METAL_EMBED_LIBRARY=ON",
            "-DGGML_NATIVE=OFF",
            "-DLLAMA_OPENSSL=OFF",
            "-DLLAMA_BUILD_UI=OFF",
            "-DLLAMA_BUILD_APP=OFF",
            "-DLLAMA_BUILD_EXAMPLES=OFF",
            "-DLLAMA_BUILD_TESTS=OFF",
        ],
        check=True,
    )
    subprocess.run(
        ["cmake", "--build", build_dir, "--target", "moeshift", "--parallel", jobs],
        check=True,
    )

    built_bin = None
    for rel in ("bin/moeshift", "tools/server/moeshift"):
        candidate = os.path.join(build_dir, rel)
        if os.path.isfile(candidate):
            built_bin = candidate
            break
    if not built_bin:
        sys.exit("Built moeshift binary not found")

    staged = tempfile.mkdtemp(prefix=f".{folder}.stage-", dir=binaries_dir)
    try:
        dst_bin = os.path.join(staged, "moeshift")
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

print(f"Bundled MoEShift ({version}) into {dest}")
PY
