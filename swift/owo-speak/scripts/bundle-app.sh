#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
WS_ROOT="$(cd "$ROOT_DIR/../.." && pwd)"
CODESIGN_SCRIPT="${OWO_CODESIGN_SCRIPT:-$WS_ROOT/scripts/codesign-owo.sh}"
DEV_ENTITLEMENTS="$ROOT_DIR/Packaging/OwOSpeak-Dev.entitlements"
APP_IDENTIFIER="dev.owo-workshop.owo-speak"
XPC_IDENTIFIER="dev.owo-workshop.owo-core-xpc"

TEAM_ID="${OWO_TEAM_ID:-${OWO_DEVELOPMENT_TEAM:-${APPLE_TEAM_ID:-}}}"
BUNDLE_VERSION=""
BUNDLE_BUILD_VERSION=""
NO_SIGN=0
ALLOW_ADHOC=0
TIMESTAMP_MODE="auto"
PRINT_SIGNING_PLAN=0
POSITIONAL=()

validate_team_id() {
  local LC_ALL=C
  if [[ ! "$1" =~ ^[A-Z0-9]{10}$ ]]; then
    echo "ERROR: invalid Apple Team ID '$1' (expected 10 uppercase alphanumeric characters)" >&2
    exit 2
  fi
}

while [ "$#" -gt 0 ]; do
  case "$1" in
    --version)
      if [ "$#" -lt 2 ] || [ -z "${2:-}" ]; then
        echo "ERROR: --version requires a non-empty version string" >&2
        exit 2
      fi
      BUNDLE_VERSION="$2"
      shift 2
      ;;
    --version=*)
      BUNDLE_VERSION="${1#--version=}"
      if [ -z "$BUNDLE_VERSION" ]; then
        echo "ERROR: --version requires a non-empty version string" >&2
        exit 2
      fi
      shift
      ;;
    --bundle-version)
      if [ "$#" -lt 2 ] || [ -z "${2:-}" ]; then
        echo "ERROR: --bundle-version requires a non-empty version string" >&2
        exit 2
      fi
      BUNDLE_BUILD_VERSION="$2"
      shift 2
      ;;
    --bundle-version=*)
      BUNDLE_BUILD_VERSION="${1#--bundle-version=}"
      if [ -z "$BUNDLE_BUILD_VERSION" ]; then
        echo "ERROR: --bundle-version requires a non-empty version string" >&2
        exit 2
      fi
      shift
      ;;
    --no-sign)
      NO_SIGN=1
      shift
      ;;
    --allow-adhoc)
      ALLOW_ADHOC=1
      shift
      ;;
    --hardened-runtime)
      # Preserved CLI contract: Hardened Runtime (--options runtime) is always enabled.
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
    --team-id)
      if [ "$#" -lt 2 ] || [ -z "${2:-}" ]; then
        echo "ERROR: --team-id requires a non-empty Apple Team ID" >&2
        exit 2
      fi
      validate_team_id "$2"
      TEAM_ID="$2"
      shift 2
      ;;
    --print-signing-plan|--dry-run-sign)
      PRINT_SIGNING_PLAN=1
      shift
      ;;
    --)
      shift
      while [ "$#" -gt 0 ]; do
        POSITIONAL+=("$1")
        shift
      done
      ;;
    -*)
      echo "ERROR: unknown flag '$1'. Usage: $0 [--version <VER>] [--bundle-version <VER>] [--no-sign] [--allow-adhoc] [--hardened-runtime] [--timestamp|--no-timestamp] [--team-id <ID>] [--print-signing-plan] [BINARY_PATH [XPC_BINARY_PATH [OUT_DIR]]]" >&2
      exit 2
      ;;
    *)
      POSITIONAL+=("$1")
      shift
      ;;
  esac
done

if [ -n "$TEAM_ID" ]; then
  validate_team_id "$TEAM_ID"
fi

resolve_build_commit() {
  local override sha
  override="$(printf '%s' "${OWO_BUILD_COMMIT:-}" | sed 's/^[[:space:]]*//;s/[[:space:]]*$//')"
  if [ -n "$override" ]; then
    printf '%s\n' "$override"
    return 0
  fi
  sha="$(git -C "$ROOT_DIR" rev-parse --short HEAD 2>/dev/null || true)"
  if [ -z "$sha" ]; then
    printf '%s\n' "unknown"
    return 0
  fi
  if [ -n "$(git -C "$ROOT_DIR" status --porcelain 2>/dev/null || true)" ]; then
    sha="${sha}-dirty"
  fi
  printf '%s\n' "$sha"
}

build_helper_args() {
  local identifier="$1"
  local entitlements="${2:-}"
  HELPER_ARGS=(bash "$CODESIGN_SCRIPT" --identifier "$identifier")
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
  if [ -n "$entitlements" ]; then
    HELPER_ARGS+=(--entitlements "$entitlements")
  fi
}

preflight_signing() {
  local target_bundle="$1"
  [ -f "$CODESIGN_SCRIPT" ] || { echo "ERROR: root codesign helper not found at $CODESIGN_SCRIPT" >&2; exit 1; }
  [ -f "$DEV_ENTITLEMENTS" ] || { echo "ERROR: missing dev entitlements at $DEV_ENTITLEMENTS" >&2; exit 1; }
  build_helper_args "$APP_IDENTIFIER" "$DEV_ENTITLEMENTS"
  DRY_OUT="$("${HELPER_ARGS[@]}" --dry-run -- "$target_bundle")"
  local dry_cn
  dry_cn="$(printf '%s\n' "$DRY_OUT" | sed -n 's/^dry-run: identity=[^ ]* cn=\(.*\) team_id=[^ ]* identifier=[^ ]*$/\1/p' | head -n 1)"
  if [ "$ALLOW_ADHOC" -eq 0 ] && [ "$dry_cn" = "OwO Dev" ]; then
    echo "ERROR: signing identity 'OwO Dev' is self-signed and rejected unless --allow-adhoc is passed explicitly." >&2
    exit 1
  fi
}

BINARY_PATH="${POSITIONAL[0]:-$ROOT_DIR/.build/release/owo-speak}"
XPC_BINARY_PATH="${POSITIONAL[1]:-$ROOT_DIR/.build/release/owo-core-xpc}"
OUT_DIR="${POSITIONAL[2]:-$ROOT_DIR/.build/release}"
BUNDLE_DIR="$OUT_DIR/OwO Speak.app"
XPC_BUNDLE_DIR="$BUNDLE_DIR/Contents/XPCServices/dev.owo-workshop.owo-core-xpc.xpc"

if [ "$PRINT_SIGNING_PLAN" -eq 1 ]; then
  preflight_signing "$BUNDLE_DIR"
  printf '%s\n' "$DRY_OUT"
  exit 0
fi

# Fail closed before swift build or clobbering an existing signed $BUNDLE_DIR.
if [ "$NO_SIGN" -eq 0 ]; then
  preflight_signing "$BUNDLE_DIR"
fi

if [ "${#POSITIONAL[@]}" -eq 0 ] && { [ ! -x "$BINARY_PATH" ] || [ ! -x "$XPC_BINARY_PATH" ]; }; then
  (cd "$ROOT_DIR" && swift build -c release --product owo-speak && swift build -c release --product owo-core-xpc)
fi

if [ ! -x "$BINARY_PATH" ]; then
  echo "ERROR: executable binary not found at $BINARY_PATH" >&2
  exit 1
fi

if [ ! -x "$XPC_BINARY_PATH" ]; then
  echo "ERROR: XPC executable binary not found at $XPC_BINARY_PATH" >&2
  exit 1
fi

if [ ! -f "$ROOT_DIR/Packaging/AppIcon.icns" ]; then
  echo "ERROR: AppIcon.icns not found at $ROOT_DIR/Packaging/AppIcon.icns" >&2
  exit 1
fi

if [ ! -f "$DEV_ENTITLEMENTS" ]; then
  echo "ERROR: OwOSpeak-Dev.entitlements not found at $DEV_ENTITLEMENTS" >&2
  exit 1
fi

# Resolve commit before creating $BUNDLE_DIR so an unignored output path inside $ROOT_DIR never triggers false -dirty.
BUILD_COMMIT="$(resolve_build_commit)"

rm -rf "$BUNDLE_DIR"
install -d -m 0755 \
  "$BUNDLE_DIR" \
  "$BUNDLE_DIR/Contents" \
  "$BUNDLE_DIR/Contents/MacOS" \
  "$BUNDLE_DIR/Contents/Resources" \
  "$BUNDLE_DIR/Contents/XPCServices" \
  "$XPC_BUNDLE_DIR" \
  "$XPC_BUNDLE_DIR/Contents" \
  "$XPC_BUNDLE_DIR/Contents/MacOS"

install -m 0755 "$BINARY_PATH" "$BUNDLE_DIR/Contents/MacOS/owo-speak"
install -m 0644 "$ROOT_DIR/Packaging/Info.plist" "$BUNDLE_DIR/Contents/Info.plist"
install -m 0644 "$ROOT_DIR/Packaging/AppIcon.icns" "$BUNDLE_DIR/Contents/Resources/AppIcon.icns"
install -m 0644 "$ROOT_DIR/owo-component.json" "$BUNDLE_DIR/Contents/Resources/owo-component.json"

install -m 0755 "$XPC_BINARY_PATH" "$XPC_BUNDLE_DIR/Contents/MacOS/owo-core-xpc"
install -m 0644 "$ROOT_DIR/Packaging/XPC-Info.plist" "$XPC_BUNDLE_DIR/Contents/Info.plist"

if [ -n "$BUNDLE_VERSION" ]; then
  plutil -replace CFBundleShortVersionString -string "$BUNDLE_VERSION" "$BUNDLE_DIR/Contents/Info.plist"
  plutil -replace CFBundleVersion -string "$BUNDLE_VERSION" "$BUNDLE_DIR/Contents/Info.plist"
  plutil -replace CFBundleShortVersionString -string "$BUNDLE_VERSION" "$XPC_BUNDLE_DIR/Contents/Info.plist"
  plutil -replace CFBundleVersion -string "$BUNDLE_VERSION" "$XPC_BUNDLE_DIR/Contents/Info.plist"
  chmod 0644 "$BUNDLE_DIR/Contents/Info.plist" "$XPC_BUNDLE_DIR/Contents/Info.plist"
fi

if [ -n "$BUNDLE_BUILD_VERSION" ]; then
  plutil -replace CFBundleVersion -string "$BUNDLE_BUILD_VERSION" "$BUNDLE_DIR/Contents/Info.plist"
  plutil -replace CFBundleVersion -string "$BUNDLE_BUILD_VERSION" "$XPC_BUNDLE_DIR/Contents/Info.plist"
  chmod 0644 "$BUNDLE_DIR/Contents/Info.plist" "$XPC_BUNDLE_DIR/Contents/Info.plist"
fi

plutil -replace OwoBuildCommit -string "$BUILD_COMMIT" "$BUNDLE_DIR/Contents/Info.plist"
chmod 0644 "$BUNDLE_DIR/Contents/Info.plist"

[ -s "$BUNDLE_DIR/Contents/Resources/AppIcon.icns" ] || { echo "ERROR: missing AppIcon.icns in $BUNDLE_DIR/Contents/Resources" >&2; exit 1; }
plutil -lint "$BUNDLE_DIR/Contents/Info.plist"
plutil -lint "$XPC_BUNDLE_DIR/Contents/Info.plist"

# Enforce strict 0755 dirs/executables, 0644 files, and zero group/other write bits.
chmod -R go-w "$BUNDLE_DIR"
xattr -crs "$BUNDLE_DIR"

if [ "$NO_SIGN" -eq 0 ]; then
  # Sign inner XPC service before outer app bundle so deep strict verification passes.
  build_helper_args "$XPC_IDENTIFIER" ""
  "${HELPER_ARGS[@]}" -- "$XPC_BUNDLE_DIR"

  build_helper_args "$APP_IDENTIFIER" "$DEV_ENTITLEMENTS"
  "${HELPER_ARGS[@]}" -- "$BUNDLE_DIR"
fi

echo "Assembled $BUNDLE_DIR"
