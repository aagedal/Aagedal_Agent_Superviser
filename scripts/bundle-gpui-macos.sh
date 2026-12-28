#!/usr/bin/env bash
set -euo pipefail

# Packages `agent-superviser-gpui` into a native macOS `.app` bundle
# (`target/[<target>/]{debug,release}/Agent Superviser.app`) with `AppIcon.icns`,
# `Info.plist`, bundled `Contents/Resources/llama.cpp/` (`llama-server` + dylibs),
# bundled `Contents/Resources/kiwix/` (`kiwix-serve` for offline ZIM knowledge libraries),
# and (on Apple Silicon) bundled `Contents/Resources/moeshift/` and `Contents/Resources/whisper.cpp/`.
# The Apple Silicon MLX runtime (`mlx-lm` + standalone Python) installs automatically on demand
# on first use to keep release/update DMGs small; pass `--with-mlx` to bundle it offline.
#
# Usage:
#   ./scripts/bundle-gpui-macos.sh                                             # build + bundle debug app
#   ./scripts/bundle-gpui-macos.sh --release                                   # build + bundle release app
#   ./scripts/bundle-gpui-macos.sh --release --target aarch64-apple-darwin
#   ./scripts/bundle-gpui-macos.sh --release --with-mlx                        # also bundle MLX runtime offline
#   ./scripts/bundle-gpui-macos.sh --no-build --no-llama --no-kiwix            # re-bundle existing binary offline
#   ./scripts/bundle-gpui-macos.sh --release --dmg dist/App.dmg                # also create a macOS DMG

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
PROFILE="debug"
TARGET=""
DO_BUILD=1
BUNDLE_LLAMA=1
BUNDLE_KIWIX=1
BUNDLE_MLX=0
BUNDLE_MOESHIFT=1
BUNDLE_WHISPER=1
DMG_PATH=""

while [ "$#" -gt 0 ]; do
  case "$1" in
    --release)
      PROFILE="release"
      shift
      ;;
    --no-build)
      DO_BUILD=0
      shift
      ;;
    --no-llama)
      BUNDLE_LLAMA=0
      shift
      ;;
    --no-kiwix)
      BUNDLE_KIWIX=0
      shift
      ;;
    --with-mlx)
      BUNDLE_MLX=1
      shift
      ;;
    --no-mlx)
      BUNDLE_MLX=0
      shift
      ;;
    --no-moeshift)
      BUNDLE_MOESHIFT=0
      shift
      ;;
    --no-whisper)
      BUNDLE_WHISPER=0
      shift
      ;;
    --target)
      TARGET="${2:?missing value for --target}"
      shift 2
      ;;
    --dmg)
      DMG_PATH="${2:?missing value for --dmg}"
      shift 2
      ;;
    *)
      echo "Unknown option: $1" >&2
      exit 1
      ;;
  esac
done

if [ "$DO_BUILD" -eq 1 ]; then
  BUILD_ARGS=(-p agent-superviser-gpui)
  if [ "$PROFILE" = "release" ]; then
    BUILD_ARGS+=(--release --locked)
  fi
  if [ -n "$TARGET" ]; then
    BUILD_ARGS+=(--target "$TARGET")
  fi
  (cd "$ROOT" && MACOSX_DEPLOYMENT_TARGET="${MACOSX_DEPLOYMENT_TARGET:-13.0}" cargo build "${BUILD_ARGS[@]}")
fi

if [ -n "$TARGET" ]; then
  OUT_DIR="$ROOT/target/$TARGET/$PROFILE"
else
  OUT_DIR="$ROOT/target/$PROFILE"
fi

BIN="$OUT_DIR/agent-superviser-gpui"
APP="$OUT_DIR/Agent Superviser.app"
CONTENTS="$APP/Contents"
MACOS="$CONTENTS/MacOS"
RESOURCES="$CONTENTS/Resources"
ICNS="$RESOURCES/AppIcon.icns"

if [ ! -f "$BIN" ]; then
  echo "Binary not found: $BIN" >&2
  exit 1
fi

rm -rf "$APP"
mkdir -p "$MACOS" "$RESOURCES"
cp "$ROOT/app-gpui/Info.plist" "$CONTENTS/Info.plist"
cp "$BIN" "$MACOS/agent-superviser-gpui"
chmod +x "$MACOS/agent-superviser-gpui"

# Generate AppIcon.icns from app-gpui/icons/icon.png via Apple's iconutil so all
# 1x and Retina sizes (including 16x16/32x32 ARGB representations) are properly encoded.
(
  ICONSET_TMP="$(mktemp -d)"
  trap 'rm -rf "$ICONSET_TMP"' EXIT
  ICONSET_DIR="$ICONSET_TMP/AppIcon.iconset"
  mkdir -p "$ICONSET_DIR"
  SRC_ICON="$ROOT/app-gpui/icons/icon.png"
  sips -z 16 16 "$SRC_ICON" --out "$ICONSET_DIR/icon_16x16.png" >/dev/null
  sips -z 32 32 "$SRC_ICON" --out "$ICONSET_DIR/icon_16x16@2x.png" >/dev/null
  sips -z 32 32 "$SRC_ICON" --out "$ICONSET_DIR/icon_32x32.png" >/dev/null
  sips -z 64 64 "$SRC_ICON" --out "$ICONSET_DIR/icon_32x32@2x.png" >/dev/null
  sips -z 128 128 "$SRC_ICON" --out "$ICONSET_DIR/icon_128x128.png" >/dev/null
  sips -z 256 256 "$SRC_ICON" --out "$ICONSET_DIR/icon_128x128@2x.png" >/dev/null
  sips -z 256 256 "$SRC_ICON" --out "$ICONSET_DIR/icon_256x256.png" >/dev/null
  sips -z 512 512 "$SRC_ICON" --out "$ICONSET_DIR/icon_256x256@2x.png" >/dev/null
  cp "$SRC_ICON" "$ICONSET_DIR/icon_512x512.png"
  iconutil -c icns "$ICONSET_DIR" -o "$ICNS"
)

if [ "$BUNDLE_LLAMA" -eq 1 ]; then
  if [ -n "$TARGET" ]; then
    "$ROOT/scripts/fetch-llama-cpp.sh" --target "$TARGET"
  else
    "$ROOT/scripts/fetch-llama-cpp.sh"
  fi
  cp -R "$ROOT/app-gpui/binaries/llama.cpp" "$RESOURCES/llama.cpp"
  chmod 755 "$RESOURCES/llama.cpp"
  chmod +x "$RESOURCES/llama.cpp/llama-server"
fi

if [ "$BUNDLE_KIWIX" -eq 1 ]; then
  if [ -n "$TARGET" ]; then
    "$ROOT/scripts/fetch-kiwix-tools.sh" --target "$TARGET"
  else
    "$ROOT/scripts/fetch-kiwix-tools.sh"
  fi
  cp -R "$ROOT/app-gpui/binaries/kiwix" "$RESOURCES/kiwix"
  chmod 755 "$RESOURCES/kiwix"
  chmod +x "$RESOURCES/kiwix/kiwix-serve"
fi

RESOLVED_TARGET="$TARGET"
if [ -z "$RESOLVED_TARGET" ]; then
  case "$(uname -s):$(uname -m)" in
    Darwin:arm64) RESOLVED_TARGET="aarch64-apple-darwin" ;;
    Darwin:x86_64) RESOLVED_TARGET="x86_64-apple-darwin" ;;
  esac
fi

if [ "$BUNDLE_MLX" -eq 1 ] && [ "$RESOLVED_TARGET" = "aarch64-apple-darwin" ]; then
  "$ROOT/scripts/fetch-mlx-runtime.sh" --target "$RESOLVED_TARGET"
  if [ -d "$ROOT/app-gpui/binaries/mlx" ]; then
    ditto "$ROOT/app-gpui/binaries/mlx" "$RESOURCES/mlx"
  fi
fi

if [ "$BUNDLE_MOESHIFT" -eq 1 ] && [ "$RESOLVED_TARGET" = "aarch64-apple-darwin" ]; then
  "$ROOT/scripts/fetch-moeshift.sh" --target "$RESOLVED_TARGET"
  if [ -d "$ROOT/app-gpui/binaries/moeshift" ]; then
    cp -R "$ROOT/app-gpui/binaries/moeshift" "$RESOURCES/moeshift"
    chmod 755 "$RESOURCES/moeshift"
    chmod +x "$RESOURCES/moeshift/moeshift"
  fi
fi

if [ "$BUNDLE_WHISPER" -eq 1 ] && [ "$RESOLVED_TARGET" = "aarch64-apple-darwin" ]; then
  "$ROOT/scripts/fetch-whisper-cpp.sh" --target "$RESOLVED_TARGET"
  if [ -d "$ROOT/app-gpui/binaries/whisper.cpp" ]; then
    cp -R "$ROOT/app-gpui/binaries/whisper.cpp" "$RESOURCES/whisper.cpp"
    chmod 755 "$RESOURCES/whisper.cpp"
    chmod +x "$RESOURCES/whisper.cpp/whisper-server"
  fi
fi

# Bundle project and third-party license/notice files required for binary distribution.
LICENSES_DIR="$RESOURCES/licenses"
mkdir -p "$LICENSES_DIR"
cp "$ROOT/LICENSE" "$LICENSES_DIR/LICENSE"
cp "$ROOT/app-gpui/NOTICE.md" "$LICENSES_DIR/NOTICE.md"
cp "$ROOT/crates/guard/NOTICE.md" "$LICENSES_DIR/NOTICE-guard.md"
cp "$ROOT/crates/guard/LICENSE-safeagents" "$LICENSES_DIR/LICENSE-safeagents"
cp "$ROOT/crates/scan/NOTICE.md" "$LICENSES_DIR/NOTICE-scan.md"
cp "$ROOT/crates/scan/LICENSE-atif-scan" "$LICENSES_DIR/LICENSE-atif-scan"

touch "$APP"

if [ -n "$DMG_PATH" ]; then
  STAGE="$(mktemp -d)"
  trap 'rm -rf "$STAGE"' EXIT
  ditto "$APP" "$STAGE/Agent Superviser.app"
  ln -s /Applications "$STAGE/Applications"
  mkdir -p "$(dirname "$DMG_PATH")"
  # macOS 27+ deprecates `hdiutil create` in favor of `diskutil image create from`;
  # fall back to `hdiutil create` on older macOS (e.g. macOS 15 CI runners).
  # Use ULMO (LZMA, supported on macOS 10.15+) for substantially smaller DMGs than UDZO (zlib).
  if [[ "$(diskutil image create from --help 2>&1 || true)" == *"--volumeName"* ]]; then
    rm -f "$DMG_PATH"
    diskutil image create from \
      --format ULMO \
      --volumeName "Agent Superviser" \
      "$STAGE" \
      "$DMG_PATH"
  else
    hdiutil create \
      -volname "Agent Superviser" \
      -srcfolder "$STAGE" \
      -ov \
      -format ULMO \
      "$DMG_PATH"
  fi
fi

echo "$APP"
