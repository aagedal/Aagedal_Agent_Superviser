#!/usr/bin/env bash
set -euo pipefail

# Downloads and SHA-256 verifies the pinned kiwix-tools release from `app-gpui/sidecars.json`
# into `app-gpui/binaries/kiwix/` (extracting `kiwix-serve` plus any sibling `*.dylib` files).
# Reuses existing files if `app-gpui/binaries/.kiwix.sha256` already matches the pinned digest.
#
# Usage:
#   ./scripts/fetch-kiwix-tools.sh
#   ./scripts/fetch-kiwix-tools.sh --target aarch64-apple-darwin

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
    Darwin:x86_64) TARGET="x86_64-apple-darwin" ;;
    *)
      echo "Unsupported host platform for macOS kiwix-tools fetch: $(uname -s)/$(uname -m)" >&2
      exit 1
      ;;
  esac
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

pin = pins.get("kiwix-serve")
if not isinstance(pin, dict):
    sys.exit("app-gpui/sidecars.json is missing 'kiwix-serve'")

build = pin.get(target)
if not isinstance(build, dict):
    sys.exit(f"app-gpui/sidecars.json has no kiwix-serve entry for {target}")

url = build["url"]
expected_sha = build["sha256"]
member = build["member"]
version = pin.get("version", "")
folder = pin.get("folder", "kiwix")

binaries_dir = os.path.join(root, "app-gpui", "binaries")
dest = os.path.join(binaries_dir, folder)
marker = os.path.join(binaries_dir, f".{folder}.sha256")
version_file = os.path.join(dest, "VERSION")
os.makedirs(binaries_dir, exist_ok=True)

if (
    os.path.isfile(os.path.join(dest, "kiwix-serve"))
    and os.path.isfile(marker)
    and open(marker, "r", encoding="utf-8").read().strip() == expected_sha
):
    if version and (
        not os.path.isfile(version_file)
        or open(version_file, "r", encoding="utf-8").read().strip() != version
    ):
        with open(version_file, "w", encoding="utf-8") as f:
            f.write(version + "\n")
    print(f"Using cached {dest} ({version or expected_sha[:12]})")
    sys.exit(0)

with tempfile.TemporaryDirectory(prefix="superviser-kiwix-") as tmp:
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
        sys.exit(
            f"SHA-256 mismatch for {url}: expected {expected_sha}, got {actual_sha}"
        )

    unpacked = os.path.join(tmp, "unpacked")
    os.makedirs(unpacked, exist_ok=True)
    if url.endswith(".zip"):
        subprocess.run(["unzip", "-q", archive, "-d", unpacked], check=True)
    else:
        subprocess.run(["tar", "-xzf", archive, "-C", unpacked], check=True)

    program = os.path.join(unpacked, member)
    if not os.path.isfile(program):
        sys.exit(f"Expected binary not found in archive: {member}")

    source_dir = os.path.dirname(program)
    staged = tempfile.mkdtemp(prefix=f".{folder}.stage-", dir=binaries_dir)
    try:
        out_bin = os.path.join(staged, "kiwix-serve")
        shutil.copy2(program, out_bin)
        os.chmod(out_bin, os.stat(out_bin).st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)

        for entry in os.listdir(source_dir):
            if entry.endswith(".dylib") or entry.upper().startswith("LICENSE") or entry.upper().startswith("COPYING"):
                src = os.path.join(source_dir, entry)
                if os.path.isfile(src):
                    shutil.copy2(src, os.path.join(staged, entry))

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
            f.write(expected_sha + "\n")
    finally:
        if staged and os.path.exists(staged):
            shutil.rmtree(staged, ignore_errors=True)

    print(f"Installed kiwix-serve {version} into {dest}")
PY
