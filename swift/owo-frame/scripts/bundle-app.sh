#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
WS_ROOT="$(cd "$ROOT_DIR/../.." && pwd)"
CODESIGN_SCRIPT="${OWO_CODESIGN_SCRIPT:-$WS_ROOT/scripts/codesign-owo.sh}"
CANONICAL_BUNDLE_ID="dev.owo.frame"
ENTITLEMENTS_FILE="$ROOT_DIR/Packaging/OwoFrame.entitlements"

VERSION_OVERRIDE=""
BUNDLE_VERSION_OVERRIDE=""
TEAM_ID="${OWO_TEAM_ID:-${OWO_DEVELOPMENT_TEAM:-${APPLE_TEAM_ID:-}}}"
NO_SIGN=0
ALLOW_ADHOC=0
TIMESTAMP_MODE="auto"
PRINT_SIGNING_PLAN=0
POSITIONAL=()

validate_team_id() {
  local LC_ALL=C
  [[ "$1" =~ ^[A-Za-z0-9]{10}$ ]]
}

while [ "$#" -gt 0 ]; do
  case "$1" in
    --version)
      if [ "$#" -lt 2 ] || [ -z "$2" ]; then
        echo "ERROR: --version requires a non-empty version string" >&2
        exit 2
      fi
      VERSION_OVERRIDE="$2"
      shift 2
      ;;
    --version=*)
      VERSION_OVERRIDE="${1#--version=}"
      if [ -z "$VERSION_OVERRIDE" ]; then
        echo "ERROR: --version requires a non-empty version string" >&2
        exit 2
      fi
      shift
      ;;
    --bundle-version)
      if [ "$#" -lt 2 ] || [ -z "$2" ]; then
        echo "ERROR: --bundle-version requires a non-empty version string" >&2
        exit 2
      fi
      BUNDLE_VERSION_OVERRIDE="$2"
      shift 2
      ;;
    --bundle-version=*)
      BUNDLE_VERSION_OVERRIDE="${1#--bundle-version=}"
      if [ -z "$BUNDLE_VERSION_OVERRIDE" ]; then
        echo "ERROR: --bundle-version requires a non-empty version string" >&2
        exit 2
      fi
      shift
      ;;
    --team-id)
      if [ "$#" -lt 2 ] || [ -z "$2" ]; then
        echo "ERROR: --team-id requires a 10-character alphanumeric Apple Team ID" >&2
        exit 2
      fi
      TEAM_ID="$2"
      shift 2
      ;;
    --no-sign)
      NO_SIGN=1
      shift
      ;;
    --allow-adhoc)
      ALLOW_ADHOC=1
      shift
      ;;
    --timestamp)
      TIMESTAMP_MODE="on"
      shift
      ;;
    --no-timestamp)
      TIMESTAMP_MODE="off"
      shift
      ;;
    --print-signing-plan|--dry-run-sign)
      PRINT_SIGNING_PLAN=1
      shift
      ;;
    -h|--help)
      echo "Usage: bash scripts/bundle-app.sh [--version <VER>] [--bundle-version <VER>] [--team-id <ID>] [--no-sign] [--allow-adhoc] [--timestamp|--no-timestamp] [--print-signing-plan|--dry-run-sign] [BINARY_PATH] [OUT_DIR]"
      exit 0
      ;;
    --)
      shift
      while [ "$#" -gt 0 ]; do
        POSITIONAL+=("$1")
        shift
      done
      ;;
    -*)
      echo "ERROR: unknown flag '$1'" >&2
      exit 2
      ;;
    *)
      POSITIONAL+=("$1")
      shift
      ;;
  esac
done

if [ -n "$TEAM_ID" ] && ! validate_team_id "$TEAM_ID"; then
  echo "ERROR: OWO_TEAM_ID / --team-id must be a 10-character alphanumeric Apple Team ID, got '$TEAM_ID'" >&2
  exit 2
fi

BINARY_PATH="${POSITIONAL[0]:-$ROOT_DIR/.build/release/owo-frame}"
OUT_DIR="${POSITIONAL[1]:-$ROOT_DIR/.build/release}"
BUNDLE_DIR="$OUT_DIR/OwO Frame.app"

build_helper_args() {
  HELPER_ARGS=(bash "$CODESIGN_SCRIPT" --identifier "$CANONICAL_BUNDLE_ID" --entitlements "$ENTITLEMENTS_FILE")
  if [ -n "$TEAM_ID" ]; then
    HELPER_ARGS+=(--team-id "$TEAM_ID")
  fi
  if [ "$ALLOW_ADHOC" -eq 1 ]; then
    HELPER_ARGS+=(--allow-adhoc)
  fi
  if [ "$TIMESTAMP_MODE" = "on" ]; then
    HELPER_ARGS+=(--timestamp)
  elif [ "$TIMESTAMP_MODE" = "off" ]; then
    HELPER_ARGS+=(--no-timestamp)
  fi
}

preflight_signing() {
  [ -f "$CODESIGN_SCRIPT" ] || { echo "ERROR: root codesign helper not found at $CODESIGN_SCRIPT" >&2; exit 1; }
  build_helper_args
  DRY_OUT="$("${HELPER_ARGS[@]}" --dry-run -- "$BUNDLE_DIR")"
  local dry_cn
  dry_cn="$(printf '%s\n' "$DRY_OUT" | sed -n 's/^dry-run: identity=[^ ]* cn=\(.*\) team_id=[^ ]* identifier=[^ ]*$/\1/p' | head -n 1)"
  if [ "$ALLOW_ADHOC" -eq 0 ] && [ "$dry_cn" = "OwO Dev" ]; then
    echo "ERROR: refusing self-signed identity 'OwO Dev' without --allow-adhoc (breaks macOS TCC/PeerAuth stability)." >&2
    exit 1
  fi
}

if [ ! -s "$ENTITLEMENTS_FILE" ]; then
  echo "ERROR: entitlements file missing at $ENTITLEMENTS_FILE" >&2
  exit 1
fi
plutil -lint "$ENTITLEMENTS_FILE" >/dev/null
plutil -lint "$ROOT_DIR/Packaging/Info.plist" >/dev/null

if [ "$PRINT_SIGNING_PLAN" -eq 1 ]; then
  preflight_signing
  printf '%s\n' "$DRY_OUT"
  exit 0
fi

if [ "$NO_SIGN" -eq 0 ]; then
  preflight_signing
fi

if [ "${#POSITIONAL[@]}" -eq 0 ] && [ ! -x "$BINARY_PATH" ]; then
  (cd "$ROOT_DIR" && swift build -c release --product owo-frame)
fi

if [ ! -x "$BINARY_PATH" ]; then
  echo "ERROR: executable binary not found at $BINARY_PATH" >&2
  exit 1
fi

if [ ! -s "$ROOT_DIR/Packaging/AppIcon.icns" ]; then
  echo "ERROR: app icon not found at $ROOT_DIR/Packaging/AppIcon.icns" >&2
  exit 1
fi

rm -rf "$BUNDLE_DIR"
mkdir -p "$BUNDLE_DIR/Contents/MacOS" "$BUNDLE_DIR/Contents/Resources"

install -m 0755 "$BINARY_PATH" "$BUNDLE_DIR/Contents/MacOS/owo-frame"
install -m 0644 "$ROOT_DIR/Packaging/Info.plist" "$BUNDLE_DIR/Contents/Info.plist"
install -m 0644 "$ROOT_DIR/Packaging/AppIcon.icns" "$BUNDLE_DIR/Contents/Resources/AppIcon.icns"
install -m 0644 "$ROOT_DIR/owo-component.json" "$BUNDLE_DIR/Contents/Resources/owo-component.json"

if [ -n "$VERSION_OVERRIDE" ]; then
  /usr/libexec/PlistBuddy -c "Set :CFBundleShortVersionString $VERSION_OVERRIDE" "$BUNDLE_DIR/Contents/Info.plist"
  /usr/libexec/PlistBuddy -c "Set :CFBundleVersion $VERSION_OVERRIDE" "$BUNDLE_DIR/Contents/Info.plist"
fi

if [ -n "$BUNDLE_VERSION_OVERRIDE" ]; then
  /usr/libexec/PlistBuddy -c "Set :CFBundleVersion $BUNDLE_VERSION_OVERRIDE" "$BUNDLE_DIR/Contents/Info.plist"
fi

# Enforce non-group/world-writable 0755/0644 permissions and clear extended attributes.
find "$BUNDLE_DIR" -type d -exec chmod 0755 {} +
find "$BUNDLE_DIR" -type f ! -path "$BUNDLE_DIR/Contents/MacOS/*" -exec chmod 0644 {} +
chmod 0755 "$BUNDLE_DIR/Contents/MacOS/owo-frame"
chmod -R go-w "$BUNDLE_DIR"
xattr -crs "$BUNDLE_DIR"

if [ ! -s "$BUNDLE_DIR/Contents/Resources/AppIcon.icns" ]; then
  echo "ERROR: bundled icon missing at $BUNDLE_DIR/Contents/Resources/AppIcon.icns" >&2
  exit 1
fi
ICON_FILE_KEY="$(/usr/libexec/PlistBuddy -c "Print :CFBundleIconFile" "$BUNDLE_DIR/Contents/Info.plist")"
if [ "$ICON_FILE_KEY" != "AppIcon" ]; then
  echo "ERROR: expected CFBundleIconFile=AppIcon, got '$ICON_FILE_KEY'" >&2
  exit 1
fi
BUNDLE_ID_KEY="$(/usr/libexec/PlistBuddy -c "Print :CFBundleIdentifier" "$BUNDLE_DIR/Contents/Info.plist")"
if [ "$BUNDLE_ID_KEY" != "$CANONICAL_BUNDLE_ID" ]; then
  echo "ERROR: expected CFBundleIdentifier=$CANONICAL_BUNDLE_ID, got '$BUNDLE_ID_KEY'" >&2
  exit 1
fi
HIGH_RES_KEY="$(/usr/libexec/PlistBuddy -c "Print :NSHighResolutionCapable" "$BUNDLE_DIR/Contents/Info.plist")"
if [ "$HIGH_RES_KEY" != "true" ]; then
  echo "ERROR: expected NSHighResolutionCapable=true, got '$HIGH_RES_KEY'" >&2
  exit 1
fi
LSUI_KEY="$(/usr/libexec/PlistBuddy -c "Print :LSUIElement" "$BUNDLE_DIR/Contents/Info.plist")"
if [ "$LSUI_KEY" != "true" ]; then
  echo "ERROR: expected LSUIElement=true, got '$LSUI_KEY'" >&2
  exit 1
fi

plutil -lint "$BUNDLE_DIR/Contents/Info.plist"
dot_clean -m "$BUNDLE_DIR" >/dev/null 2>&1 || true
xattr -crs "$BUNDLE_DIR"

if [ "$NO_SIGN" -eq 0 ]; then
  build_helper_args
  "${HELPER_ARGS[@]}" -- "$BUNDLE_DIR"
else
  echo "Skipped codesigning (--no-sign)"
fi

echo "Assembled $BUNDLE_DIR"
