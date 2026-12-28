#!/usr/bin/env bash
set -euo pipefail

# Builds, signs (Developer ID + Hardened Runtime), notarizes, staples, and packages
# the native GPUI macOS app (`Agent Superviser.app`) + bundled `llama.cpp` into a
# distributable `.dmg` and `SHA256SUMS.txt` in `dist/`.
#
# Usage:
#   ./scripts/release-gpui-macos.sh --notary-profile <keychain-profile>
#   ./scripts/release-gpui-macos.sh --apple-id you@example.com --team-id TEAMID --password-file /path/to/app-pw
#   ./scripts/release-gpui-macos.sh --notary-profile <profile> --draft-release
#
# Environment variables (overridden by flags):
#   APPLE_SIGNING_IDENTITY  Developer ID Application identity (auto-detected if unique in Keychain)
#   NOTARY_PROFILE          Keychain profile created with `xcrun notarytool store-credentials`
#   APPLE_ID                Apple Account email (if not using NOTARY_PROFILE)
#   APPLE_TEAM_ID           10-char Apple Developer Team ID (if not using NOTARY_PROFILE)
#   APPLE_PASSWORD          App-specific password (if not using NOTARY_PROFILE / --password-file)

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
TARGET="aarch64-apple-darwin"
IDENTITY="${APPLE_SIGNING_IDENTITY:-}"
NOTARY_PROFILE="${NOTARY_PROFILE:-}"
APPLE_ID="${APPLE_ID:-}"
APPLE_TEAM_ID="${APPLE_TEAM_ID:-}"
APPLE_PASSWORD="${APPLE_PASSWORD:-}"
PASSWORD_FILE=""
NO_BUILD=0
NO_NOTARIZE=0
DRAFT_RELEASE=0
WITH_MLX=0

while [ "$#" -gt 0 ]; do
  case "$1" in
    --target)
      TARGET="${2:?missing value for --target}"
      shift 2
      ;;
    --identity)
      IDENTITY="${2:?missing value for --identity}"
      shift 2
      ;;
    --notary-profile)
      NOTARY_PROFILE="${2:?missing value for --notary-profile}"
      shift 2
      ;;
    --apple-id)
      APPLE_ID="${2:?missing value for --apple-id}"
      shift 2
      ;;
    --team-id)
      APPLE_TEAM_ID="${2:?missing value for --team-id}"
      shift 2
      ;;
    --password-file)
      PASSWORD_FILE="${2:?missing value for --password-file}"
      shift 2
      ;;
    --no-build)
      NO_BUILD=1
      shift
      ;;
    --no-notarize)
      NO_NOTARIZE=1
      shift
      ;;
    --draft-release)
      DRAFT_RELEASE=1
      shift
      ;;
    --with-mlx)
      WITH_MLX=1
      shift
      ;;
    *)
      echo "Unknown option: $1" >&2
      exit 1
      ;;
  esac
done

if [ -n "$PASSWORD_FILE" ]; then
  APPLE_PASSWORD="$(tr -d '\r\n' < "$PASSWORD_FILE")"
fi

VERSION="$(python3 - "$ROOT" <<'PY'
import os, plistlib, sys, tomllib

root = sys.argv[1]
cargo = tomllib.load(open(os.path.join(root, "Cargo.toml"), "rb"))["workspace"]["package"]["version"]
info = plistlib.load(open(os.path.join(root, "app-gpui", "Info.plist"), "rb"))
plist = info["CFBundleShortVersionString"]
bundle_ver = info["CFBundleVersion"]
if cargo != plist or cargo != bundle_ver:
    sys.exit(
        f"Version mismatch: Cargo.toml={cargo}, "
        f"CFBundleShortVersionString={plist}, CFBundleVersion={bundle_ver}"
    )
print(cargo)
PY
)"

if [ -z "$IDENTITY" ]; then
  MATCHES="$(security find-identity -v -p codesigning | sed -n 's/.*"\(Developer ID Application: [^"]*\)".*/\1/p')"
  COUNT="$(printf '%s\n' "$MATCHES" | sed '/^$/d' | wc -l | tr -d ' ')"
  if [ "$COUNT" -eq 1 ]; then
    IDENTITY="$(printf '%s\n' "$MATCHES" | sed '/^$/d')"
    echo "Using signing identity: $IDENTITY"
  elif [ "$COUNT" -eq 0 ]; then
    echo "No 'Developer ID Application' signing identity found in Keychain." >&2
    exit 1
  else
    echo "Multiple 'Developer ID Application' identities found; pass --identity:" >&2
    printf '%s\n' "$MATCHES" >&2
    exit 1
  fi
fi

NOTARY_KEYCHAIN=""
TEMP_NOTARY_DIR=""
TMP_DIR=""
cleanup() {
  if [ -n "$TEMP_NOTARY_DIR" ] && [ -d "$TEMP_NOTARY_DIR" ]; then
    rm -rf "$TEMP_NOTARY_DIR"
  fi
  if [ -n "$TMP_DIR" ] && [ -d "$TMP_DIR" ]; then
    rm -rf "$TMP_DIR"
  fi
}
trap cleanup EXIT

if [ "$NO_NOTARIZE" -eq 0 ]; then
  if [ -z "$NOTARY_PROFILE" ]; then
    if [ -z "$APPLE_ID" ] || [ -z "$APPLE_TEAM_ID" ] || [ -z "$APPLE_PASSWORD" ]; then
      echo "Notarization credentials missing. Pass --notary-profile <name>, or --apple-id / --team-id / --password-file (or set NOTARY_PROFILE / APPLE_ID / APPLE_TEAM_ID / APPLE_PASSWORD)." >&2
      exit 1
    fi
    # Store credentials in a short-lived private keychain so `--password` is never exposed in
    # `ps` argv for the duration of the 1-hour `notarytool submit --wait` invocation.
    TEMP_NOTARY_DIR="$(mktemp -d "${TMPDIR:-/tmp}/superviser-notary.XXXXXX")"
    chmod 700 "$TEMP_NOTARY_DIR"
    TEMP_NOTARY_KEYCHAIN="$TEMP_NOTARY_DIR/notary.keychain-db"
    TEMP_NOTARY_PW="$(openssl rand -base64 24)"
    TEMP_NOTARY_PROFILE="superviser-notary-$$"
    if security create-keychain -p "$TEMP_NOTARY_PW" "$TEMP_NOTARY_KEYCHAIN" >/dev/null 2>&1 \
      && security set-keychain-settings -lut 21600 "$TEMP_NOTARY_KEYCHAIN" >/dev/null 2>&1 \
      && security unlock-keychain -p "$TEMP_NOTARY_PW" "$TEMP_NOTARY_KEYCHAIN" >/dev/null 2>&1 \
      && xcrun notarytool store-credentials "$TEMP_NOTARY_PROFILE" \
        --apple-id "$APPLE_ID" \
        --team-id "$APPLE_TEAM_ID" \
        --password "$APPLE_PASSWORD" \
        --keychain "$TEMP_NOTARY_KEYCHAIN" >/dev/null 2>&1; then
      NOTARY_PROFILE="$TEMP_NOTARY_PROFILE"
      NOTARY_KEYCHAIN="$TEMP_NOTARY_KEYCHAIN"
      unset APPLE_PASSWORD
    else
      unset APPLE_PASSWORD
      echo "Failed to create temporary notarization keychain; refusing to pass Apple password via command-line arguments." >&2
      echo "Store credentials in your login Keychain with 'xcrun notarytool store-credentials' and pass --notary-profile <name>." >&2
      exit 1
    fi
  fi
fi

notary_auth_args() {
  if [ -n "$NOTARY_PROFILE" ]; then
    if [ -n "$NOTARY_KEYCHAIN" ]; then
      printf '%s\0' --keychain-profile "$NOTARY_PROFILE" --keychain "$NOTARY_KEYCHAIN"
    else
      printf '%s\0' --keychain-profile "$NOTARY_PROFILE"
    fi
  else
    echo "Internal error: NOTARY_PROFILE is unset" >&2
    exit 1
  fi
}

notarize() {
  local path="$1"
  local auth=()
  while IFS= read -r -d '' arg; do
    auth+=("$arg")
  done < <(notary_auth_args)

  echo "Submitting $path for Apple notarization..."
  local out status id rc=0
  out="$(xcrun notarytool submit "$path" "${auth[@]}" --wait --timeout 1h --output-format json)" || rc=$?
  echo "$out"
  status="$(python3 -c 'import json, sys
try:
    print(json.loads(sys.argv[1]).get("status", ""))
except Exception:
    print("")' "$out")"
  id="$(python3 -c 'import json, sys
try:
    print(json.loads(sys.argv[1]).get("id", ""))
except Exception:
    print("")' "$out")"
  if [ "$rc" -ne 0 ] || [ "$status" != "Accepted" ]; then
    echo "Notarization of $path failed (exit=$rc, status=${status:-unknown})" >&2
    if [ -n "$id" ]; then
      xcrun notarytool log "$id" "${auth[@]}" >&2 || true
    fi
    exit 1
  fi
}

BUNDLE_ARGS=(--release --target "$TARGET")
if [ "$NO_BUILD" -eq 1 ]; then
  BUNDLE_ARGS+=(--no-build)
fi
if [ "$WITH_MLX" -eq 1 ]; then
  BUNDLE_ARGS+=(--with-mlx)
fi

"$ROOT/scripts/bundle-gpui-macos.sh" "${BUNDLE_ARGS[@]}"

APP="$ROOT/target/$TARGET/release/Agent Superviser.app"
LLAMA_DIR="$APP/Contents/Resources/llama.cpp"
KIWIX_DIR="$APP/Contents/Resources/kiwix"
MLX_DIR="$APP/Contents/Resources/mlx"
MOESHIFT_DIR="$APP/Contents/Resources/moeshift"
WHISPER_DIR="$APP/Contents/Resources/whisper.cpp"

# Apple's timestamp authority (http://timestamp.apple.com/ts01) intermittently
# rate-limits or drops connections when signing hundreds of bundled binaries
# back-to-back (e.g. the MLX Python runtime), failing with:
#   "A timestamp was expected but was not found."
# Retry transient timestamp/network failures with exponential backoff.
codesign_retry() {
  local max_attempts="${CODESIGN_MAX_ATTEMPTS:-6}"
  local delay=2
  local attempt=1
  local out rc

  while true; do
    rc=0
    out="$(codesign "$@" 2>&1)" || rc=$?
    if [ -n "$out" ]; then
      printf '%s\n' "$out" >&2
    fi
    if [ "$rc" -eq 0 ]; then
      return 0
    fi
    if [ "$attempt" -lt "$max_attempts" ] && printf '%s\n' "$out" | grep -qiE 'A timestamp was expected|timestamp service|timestamp authority|timed? ?out|temporarily unavailable|could not be reached|cannot reach'; then
      echo "codesign timestamp error (attempt ${attempt}/${max_attempts}); retrying in ${delay}s..." >&2
      sleep "$delay"
      delay=$((delay * 2))
      attempt=$((attempt + 1))
    else
      return "$rc"
    fi
  done
}

shopt -s nullglob
echo "Signing llama.cpp libraries and binary..."
for file in "$LLAMA_DIR"/*.dylib; do
  codesign_retry --force --options runtime --timestamp --sign "$IDENTITY" "$file"
done
codesign_retry --force --options runtime --timestamp --sign "$IDENTITY" "$LLAMA_DIR/llama-server"

if [ -d "$KIWIX_DIR" ]; then
  echo "Signing kiwix-serve binary..."
  for file in "$KIWIX_DIR"/*.dylib; do
    codesign_retry --force --options runtime --timestamp --sign "$IDENTITY" "$file"
  done
  codesign_retry --force --options runtime --timestamp --sign "$IDENTITY" "$KIWIX_DIR/kiwix-serve"
fi

if [ -d "$MOESHIFT_DIR" ] && [ -f "$MOESHIFT_DIR/moeshift" ]; then
  echo "Signing moeshift binary..."
  codesign_retry --force --options runtime --timestamp --sign "$IDENTITY" "$MOESHIFT_DIR/moeshift"
fi

if [ -d "$WHISPER_DIR" ] && [ -f "$WHISPER_DIR/whisper-server" ]; then
  echo "Signing whisper-server binary..."
  codesign_retry --force --options runtime --timestamp --sign "$IDENTITY" "$WHISPER_DIR/whisper-server"
fi

if [ -d "$MLX_DIR" ]; then
  echo "Signing bundled MLX runtime libraries and executables..."
  # Sign shared libraries and Python C extensions inside-out first.
  while IFS= read -r -d '' file; do
    codesign_retry --force --options runtime --timestamp --sign "$IDENTITY" "$file"
  done < <(find "$MLX_DIR" -type f \( -name '*.dylib' -o -name '*.so' \) -print0)

  # Sign all remaining Mach-O files (standalone python, bundled uv, framework/bundle binaries
  # regardless of executable bit) by checking Mach-O magic headers directly.
  while IFS= read -r -d '' file; do
    codesign_retry --force --options runtime --timestamp --sign "$IDENTITY" "$file"
  done < <(python3 - "$MLX_DIR" <<'PY'
import os, sys

root = sys.argv[1]
MACHO_MAGICS = {
    b"\xfe\xed\xfa\xce",
    b"\xce\xfa\xed\xfe",
    b"\xfe\xed\xfa\xcf",
    b"\xcf\xfa\xed\xfe",
    b"\xca\xfe\xba\xbe",
    b"\xbe\xba\xfe\xca",
    b"\xca\xfe\xba\xbf",
    b"\xbf\xba\xfe\xca",
}

for dirpath, _, filenames in os.walk(root):
    for name in filenames:
        if name.endswith((".dylib", ".so", ".a", ".o")):
            continue
        path = os.path.join(dirpath, name)
        if os.path.islink(path) or not os.path.isfile(path):
            continue
        try:
            with open(path, "rb") as f:
                magic = f.read(4)
        except OSError:
            continue
        if magic in MACHO_MAGICS:
            sys.stdout.buffer.write(path.encode("utf-8") + b"\0")
PY
  )
fi

echo "Signing Agent Superviser.app..."
codesign_retry --force --options runtime --timestamp --entitlements "$ROOT/app-gpui/Entitlements.plist" --sign "$IDENTITY" "$APP"
codesign --verify --deep --strict --verbose=2 "$APP"

TMP_DIR="$(mktemp -d)"

if [ "$NO_NOTARIZE" -eq 0 ]; then
  APP_ZIP="$TMP_DIR/Agent-Superviser.zip"
  ditto -c -k --keepParent "$APP" "$APP_ZIP"
  notarize "$APP_ZIP"
  rm -f "$APP_ZIP"
  xcrun stapler staple "$APP"
  xcrun stapler validate "$APP"
  spctl --assess --type execute --verbose=2 "$APP"
fi

ARCH="${TARGET%%-*}"
DIST_DIR="$ROOT/dist"
mkdir -p "$DIST_DIR"
STAGE="$TMP_DIR/dmg-stage"
mkdir -p "$STAGE"
ditto "$APP" "$STAGE/Agent Superviser.app"
ln -s /Applications "$STAGE/Applications"

DMG_NAME="Agent-Superviser_${VERSION}_${ARCH}.dmg"
DMG_PATH="$DIST_DIR/$DMG_NAME"
echo "Creating $DMG_PATH..."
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

echo "Signing DMG..."
codesign_retry --force --timestamp --sign "$IDENTITY" "$DMG_PATH"

if [ "$NO_NOTARIZE" -eq 0 ]; then
  notarize "$DMG_PATH"
  xcrun stapler staple "$DMG_PATH"
  xcrun stapler validate "$DMG_PATH"
  spctl --assess --type open --context context:primary-signature --verbose=2 "$DMG_PATH"
fi

(
  cd "$DIST_DIR"
  NEW_SUM="$(shasum -a 256 "$DMG_NAME")"
  TMP_SUMS="$(mktemp "$DIST_DIR/.SHA256SUMS.XXXXXX")"
  trap 'rm -f "$TMP_SUMS"' EXIT
  if [ -f SHA256SUMS.txt ]; then
    awk -v prefix="Agent-Superviser_${VERSION}_" -v f="$DMG_NAME" 'index($2, prefix) == 1 && $2 != f' SHA256SUMS.txt > "$TMP_SUMS"
  fi
  printf '%s\n' "$NEW_SUM" >> "$TMP_SUMS"
  chmod 644 "$TMP_SUMS"
  mv "$TMP_SUMS" SHA256SUMS.txt
)
echo "Release artifacts ready:"
ls -lh "$DMG_PATH" "$DIST_DIR/SHA256SUMS.txt"
cat "$DIST_DIR/SHA256SUMS.txt"

if [ "$DRAFT_RELEASE" -eq 1 ]; then
  TAG="v$VERSION"
  if gh release view "$TAG" >/dev/null 2>&1; then
    gh release upload "$TAG" "$DMG_PATH" "$DIST_DIR/SHA256SUMS.txt" --clobber
  else
    GH_ARGS=(
      "$TAG"
      "$DMG_PATH"
      "$DIST_DIR/SHA256SUMS.txt"
      --draft
      --verify-tag
      --title "Agent Superviser $VERSION"
      --generate-notes
    )
    if [[ "$TAG" == *-* ]]; then
      GH_ARGS+=(--prerelease)
    fi
    gh release create "${GH_ARGS[@]}"
  fi
fi
