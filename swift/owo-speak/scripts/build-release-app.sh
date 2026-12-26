#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
WS_ROOT="$(cd "$ROOT_DIR/../.." && pwd)"
CODESIGN_SCRIPT="${OWO_CODESIGN_SCRIPT:-$WS_ROOT/scripts/codesign-owo.sh}"
PROJECT_PATH="$ROOT_DIR/Xcode/OwOSpeak.xcodeproj"
SCHEME="OwO Speak"
CONFIGURATION="Release"

APP_ID="dev.owo-workshop.owo-speak"
XPC_ID="dev.owo-workshop.owo-core-xpc"
SYSX_ID="dev.owo-workshop.owo-speak.camera-extension"

UNSIGNED=0
ALLOW_ADHOC=0
TIMESTAMP_MODE="auto"
OUT_DIR="$ROOT_DIR/.build/xcode-release"
DERIVED_DATA=""
BUNDLE_VERSION="${OWO_RELEASE_VERSION:-}"
BUNDLE_BUILD_VERSION=""
TEAM_ID="${OWO_TEAM_ID:-${OWO_DEVELOPMENT_TEAM:-${APPLE_TEAM_ID:-}}}"
EXPLICIT_SIGN_IDENTITY=""
NOTARIZE_PROFILE="${OWO_NOTARIZE_PROFILE:-}"
LINT_ENTITLEMENTS_PATH=""
RUN_LINT=0
PRINT_SIGNING_PLAN=0

validate_team_id() {
  local LC_ALL=C
  if [[ ! "$1" =~ ^[A-Z0-9]{10}$ ]]; then
    echo "ERROR: invalid Apple Team ID '$1' (expected 10 uppercase alphanumeric characters)" >&2
    exit 2
  fi
}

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

usage() {
  cat <<'EOF'
Usage: scripts/build-release-app.sh [OPTIONS]

Builds OwO Speak.app (with embedded owo-core-xpc.xpc and OwO Speak Camera Extension .systemextension)
via Xcode/OwOSpeak.xcodeproj and signs inside-out via root scripts/codesign-owo.sh.

Options:
  --unsigned                      Build without code signing (CI / local compile verification)
  --allow-adhoc                   Allow ad-hoc ("-") or self-signed ("OwO Dev") local smoke signing
  --out <dir>                     Output directory for OwO Speak.app (default: .build/xcode-release)
  --version <ver>                 Set CFBundleShortVersionString and CFBundleVersion across bundles
  --bundle-version <ver>          Override CFBundleVersion independently across bundles
  --timestamp                     Opt into Apple TSA --timestamp (default: on for Developer ID Application*, off otherwise)
  --no-timestamp                  Disable Apple TSA timestamping (--timestamp=none)
  --team-id <id>                  Override DEVELOPMENT_TEAM (or set OWO_TEAM_ID / OWO_DEVELOPMENT_TEAM / APPLE_TEAM_ID)
  --sign-identity <identity>      Developer ID Application identity for inside-out Hardened Runtime signing
  --notarize-profile <profile>    keychain profile for xcrun notarytool submit --wait + stapler staple
  --lint-entitlements [script]    Run lint-entitlements.sh --artifacts against the built app output dir
  --configuration <Debug|Release> Xcode build configuration (default: Release)
  --print-signing-plan            Print resolved codesign plan for the app bundle and exit
  -h, --help                      Show this help message
EOF
}

while [ "$#" -gt 0 ]; do
  case "$1" in
    --unsigned|--no-sign)
      UNSIGNED=1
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
    --out)
      [ "$#" -ge 2 ] || { echo "ERROR: --out requires a directory" >&2; exit 2; }
      OUT_DIR="$2"
      shift 2
      ;;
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
    --team-id)
      if [ "$#" -lt 2 ] || [ -z "${2:-}" ]; then
        echo "ERROR: --team-id requires a non-empty Apple Team ID" >&2
        exit 2
      fi
      validate_team_id "$2"
      TEAM_ID="$2"
      shift 2
      ;;
    --sign-identity)
      if [ "$#" -lt 2 ] || [ -z "${2:-}" ]; then
        echo "ERROR: --sign-identity requires a non-empty signing identity" >&2
        exit 2
      fi
      EXPLICIT_SIGN_IDENTITY="$2"
      shift 2
      ;;
    --sign-identity=*)
      EXPLICIT_SIGN_IDENTITY="${1#--sign-identity=}"
      if [ -z "$EXPLICIT_SIGN_IDENTITY" ]; then
        echo "ERROR: --sign-identity requires a non-empty signing identity" >&2
        exit 2
      fi
      shift
      ;;
    --notarize-profile)
      [ "$#" -ge 2 ] || { echo "ERROR: --notarize-profile requires a notarytool keychain profile" >&2; exit 2; }
      NOTARIZE_PROFILE="$2"
      shift 2
      ;;
    --lint-entitlements)
      RUN_LINT=1
      if [ "$#" -ge 2 ] && [[ "$2" != --* ]]; then
        LINT_ENTITLEMENTS_PATH="$2"
        shift 2
      else
        shift
      fi
      ;;
    --configuration)
      [ "$#" -ge 2 ] || { echo "ERROR: --configuration requires Debug or Release" >&2; exit 2; }
      CONFIGURATION="$2"
      shift 2
      ;;
    --print-signing-plan|--dry-run-sign)
      PRINT_SIGNING_PLAN=1
      shift
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      echo "ERROR: unknown option '$1'" >&2
      usage >&2
      exit 2
      ;;
  esac
done

if [ -n "$TEAM_ID" ]; then
  validate_team_id "$TEAM_ID"
fi

build_helper_args() {
  local identifier="$1"
  local ent_if_missing="${2:-}"
  HELPER_ARGS=(bash "$CODESIGN_SCRIPT" --identifier "$identifier")
  if [ -n "$EXPLICIT_SIGN_IDENTITY" ]; then
    HELPER_ARGS+=(--identity "$EXPLICIT_SIGN_IDENTITY")
  fi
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
  if [ -n "$ent_if_missing" ]; then
    HELPER_ARGS+=(--entitlements-if-missing "$ent_if_missing")
  fi
}

RESOLVED_IDENTITY=""
RESOLVED_CN=""
RESOLVED_TEAM=""
IS_ADHOC_OR_NON_APPLE=0

preflight_signing() {
  local target_bundle="$1"
  [ -f "$CODESIGN_SCRIPT" ] || { echo "ERROR: root codesign helper not found at $CODESIGN_SCRIPT" >&2; exit 1; }
  build_helper_args "$APP_ID" "$ROOT_DIR/Packaging/OwOSpeak.entitlements"
  DRY_OUT="$("${HELPER_ARGS[@]}" --dry-run -- "$target_bundle")"
  RESOLVED_IDENTITY="$(printf '%s\n' "$DRY_OUT" | sed -n 's/^dry-run: identity=\([^ ]*\) cn=.*$/\1/p' | head -n 1)"
  RESOLVED_CN="$(printf '%s\n' "$DRY_OUT" | sed -n 's/^dry-run: identity=[^ ]* cn=\(.*\) team_id=[^ ]* identifier=[^ ]*$/\1/p' | head -n 1)"
  RESOLVED_TEAM="$(printf '%s\n' "$DRY_OUT" | sed -n 's/^dry-run: .* team_id=\([^ ]*\) identifier=[^ ]*$/\1/p' | head -n 1)"
  if [ "$RESOLVED_TEAM" = "none" ]; then
    RESOLVED_TEAM=""
  fi
  if [ "$ALLOW_ADHOC" -eq 0 ] && [ "$RESOLVED_CN" = "OwO Dev" ]; then
    echo "ERROR: signing identity 'OwO Dev' is self-signed and rejected unless --allow-adhoc is passed explicitly." >&2
    exit 1
  fi
  if [ "$RESOLVED_IDENTITY" = "-" ] || [ "$RESOLVED_CN" = "OwO Dev" ] || [ -z "$RESOLVED_TEAM" ]; then
    IS_ADHOC_OR_NON_APPLE=1
  else
    IS_ADHOC_OR_NON_APPLE=0
  fi
}

DEST_APP="$OUT_DIR/OwO Speak.app"

if [ "$PRINT_SIGNING_PLAN" -eq 1 ]; then
  preflight_signing "$DEST_APP"
  printf '%s\n' "$DRY_OUT"
  exit 0
fi

if [ "$UNSIGNED" -eq 0 ]; then
  # Fail closed before running xcodebuild if signing identity is missing or rejected.
  preflight_signing "$DEST_APP"
fi

if [ -n "$NOTARIZE_PROFILE" ]; then
  if [ "$UNSIGNED" -eq 1 ]; then
    echo "ERROR: cannot notarize an --unsigned build" >&2
    exit 2
  fi
  if [ "$IS_ADHOC_OR_NON_APPLE" -eq 1 ]; then
    echo "ERROR: cannot notarize an ad-hoc/self-signed build ('$RESOLVED_CN')" >&2
    exit 2
  fi
fi

[ -d "$PROJECT_PATH" ] || { echo "ERROR: Xcode project not found at $PROJECT_PATH" >&2; exit 1; }
[ -s "$ROOT_DIR/Packaging/AppIcon.icns" ] || { echo "ERROR: AppIcon.icns not found at $ROOT_DIR/Packaging/AppIcon.icns" >&2; exit 1; }
command -v xcodebuild >/dev/null 2>&1 || { echo "ERROR: xcodebuild not found on PATH" >&2; exit 1; }

DERIVED_DATA="$(mktemp -d "${TMPDIR:-/tmp}/owo-speak-xcode-XXXXXX")"
cleanup() {
  rm -rf "$DERIVED_DATA"
}
trap cleanup EXIT

XCODE_ARGS=(
  -project "$PROJECT_PATH"
  -scheme "$SCHEME"
  -configuration "$CONFIGURATION"
  -derivedDataPath "$DERIVED_DATA"
)

if [ "$UNSIGNED" -eq 0 ] && [ "$IS_ADHOC_OR_NON_APPLE" -eq 0 ] && [ -n "$RESOLVED_TEAM" ]; then
  XCODE_ARGS+=("OWO_DEVELOPMENT_TEAM=$RESOLVED_TEAM" "DEVELOPMENT_TEAM=$RESOLVED_TEAM")
fi

if [ "$UNSIGNED" -eq 1 ] || [ "$IS_ADHOC_OR_NON_APPLE" -eq 1 ]; then
  # For --allow-adhoc smoke builds, compile unsigned in xcodebuild and apply ad-hoc/self-signed codesign inside-out below.
  XCODE_ARGS+=(CODE_SIGNING_ALLOWED=NO CODE_SIGNING_REQUIRED=NO CODE_SIGN_IDENTITY="")
elif [ -n "$EXPLICIT_SIGN_IDENTITY" ]; then
  XCODE_ARGS+=("CODE_SIGN_IDENTITY=$EXPLICIT_SIGN_IDENTITY")
fi

xcodebuild "${XCODE_ARGS[@]}" build

BUILT_APP="$DERIVED_DATA/Build/Products/$CONFIGURATION/OwO Speak.app"
[ -d "$BUILT_APP" ] || { echo "ERROR: built app bundle not found at $BUILT_APP" >&2; exit 1; }

# Resolve commit before creating $OUT_DIR so an unignored output path inside $ROOT_DIR never triggers false -dirty.
BUILD_COMMIT="$(resolve_build_commit)"

mkdir -p "$OUT_DIR"
rm -rf "$DEST_APP"
cp -R "$BUILT_APP" "$DEST_APP"

XPC_BUNDLE="$DEST_APP/Contents/XPCServices/dev.owo-workshop.owo-core-xpc.xpc"
SYSX_BUNDLE="$DEST_APP/Contents/Library/SystemExtensions/dev.owo-workshop.owo-speak.camera-extension.systemextension"

install -d -m 0755 "$DEST_APP/Contents/Resources"
install -m 0644 "$ROOT_DIR/Packaging/AppIcon.icns" "$DEST_APP/Contents/Resources/AppIcon.icns"

# Verify embedded bundle layout.
[ -x "$DEST_APP/Contents/MacOS/owo-speak" ] || { echo "ERROR: missing main executable $DEST_APP/Contents/MacOS/owo-speak" >&2; exit 1; }
[ -s "$DEST_APP/Contents/Resources/AppIcon.icns" ] || { echo "ERROR: missing AppIcon.icns in Resources" >&2; exit 1; }
[ -f "$DEST_APP/Contents/Resources/owo-component.json" ] || { echo "ERROR: missing owo-component.json in Resources" >&2; exit 1; }
[ -x "$XPC_BUNDLE/Contents/MacOS/owo-core-xpc" ] || { echo "ERROR: missing embedded XPC service at $XPC_BUNDLE" >&2; exit 1; }
[ -x "$SYSX_BUNDLE/Contents/MacOS/dev.owo-workshop.owo-speak.camera-extension" ] || { echo "ERROR: missing embedded Camera System Extension at $SYSX_BUNDLE" >&2; exit 1; }

if [ -n "$BUNDLE_VERSION" ]; then
  for plist in \
    "$DEST_APP/Contents/Info.plist" \
    "$XPC_BUNDLE/Contents/Info.plist" \
    "$SYSX_BUNDLE/Contents/Info.plist"; do
    plutil -replace CFBundleShortVersionString -string "$BUNDLE_VERSION" "$plist"
    plutil -replace CFBundleVersion -string "$BUNDLE_VERSION" "$plist"
    chmod 0644 "$plist"
  done
fi

if [ -n "$BUNDLE_BUILD_VERSION" ]; then
  for plist in \
    "$DEST_APP/Contents/Info.plist" \
    "$XPC_BUNDLE/Contents/Info.plist" \
    "$SYSX_BUNDLE/Contents/Info.plist"; do
    plutil -replace CFBundleVersion -string "$BUNDLE_BUILD_VERSION" "$plist"
    chmod 0644 "$plist"
  done
fi

plutil -replace OwoBuildCommit -string "$BUILD_COMMIT" "$DEST_APP/Contents/Info.plist"
chmod 0644 "$DEST_APP/Contents/Info.plist"

plutil -lint "$DEST_APP/Contents/Info.plist"
plutil -lint "$XPC_BUNDLE/Contents/Info.plist"
plutil -lint "$SYSX_BUNDLE/Contents/Info.plist"

# Match Xcode's camera extension template. Compile-only and ad-hoc smoke builds have no Apple signing team.
if [ "$UNSIGNED" -eq 0 ] && [ "$IS_ADHOC_OR_NON_APPLE" -eq 0 ]; then
  extension_id=$(plutil -extract CFBundleIdentifier raw "$SYSX_BUNDLE/Contents/Info.plist")
  service=$(plutil -extract CMIOExtension.CMIOExtensionMachServiceName raw "$SYSX_BUNDLE/Contents/Info.plist")
  team=$(codesign -dvv "$SYSX_BUNDLE" 2>&1 | sed -n 's/^TeamIdentifier=//p' | head -n 1 || true)
  if [ -z "$team" ] || [ "$team" = "not set" ] || [ "$service" != "$team.$extension_id" ]; then
    echo "ERROR: camera extension Mach service must use the signing team and bundle identifier" >&2
    exit 1
  fi
fi

chmod -R go-w "$DEST_APP"
# Strip macOS provenance/Finder xattrs AFTER plutil edits so downstream codesign never sees detritus.
xattr -crs "$DEST_APP"

if [ "$UNSIGNED" -eq 0 ]; then
  # Sign strictly inside-out: .xpc -> .systemextension -> .app via root scripts/codesign-owo.sh.
  build_helper_args "$XPC_ID" ""
  "${HELPER_ARGS[@]}" -- "$XPC_BUNDLE"

  build_helper_args "$SYSX_ID" "$ROOT_DIR/Packaging/OwOSpeakCameraExtension.entitlements"
  "${HELPER_ARGS[@]}" -- "$SYSX_BUNDLE"

  build_helper_args "$APP_ID" "$ROOT_DIR/Packaging/OwOSpeak.entitlements"
  "${HELPER_ARGS[@]}" -- "$DEST_APP"
fi

if [ "$RUN_LINT" -eq 1 ]; then
  if [ -z "$LINT_ENTITLEMENTS_PATH" ]; then
    for candidate in \
      "$ROOT_DIR/../../../homebrew-owo/scripts/lint-entitlements.sh" \
      "$ROOT_DIR/../../../homebrew-owo-v2/scripts/lint-entitlements.sh" \
      "$ROOT_DIR/../homebrew-owo/scripts/lint-entitlements.sh" \
      "$ROOT_DIR/../homebrew-owo-v2/scripts/lint-entitlements.sh"; do
      if [ -f "$candidate" ]; then
        LINT_ENTITLEMENTS_PATH="$candidate"
        break
      fi
    done
  fi
  [ -n "$LINT_ENTITLEMENTS_PATH" ] && [ -f "$LINT_ENTITLEMENTS_PATH" ] || { echo "ERROR: lint-entitlements.sh not found at ${LINT_ENTITLEMENTS_PATH:-<auto>}" >&2; exit 1; }
  bash "$LINT_ENTITLEMENTS_PATH" --artifacts "$OUT_DIR"
fi

if [ -n "$NOTARIZE_PROFILE" ]; then
  NOTARY_ZIP="$DERIVED_DATA/OwO-Speak-notarize.zip"
  ditto -c -k --keepParent "$DEST_APP" "$NOTARY_ZIP"
  xcrun notarytool submit "$NOTARY_ZIP" --keychain-profile "$NOTARIZE_PROFILE" --wait
  xcrun stapler staple "$DEST_APP"
  xcrun stapler validate "$DEST_APP"
fi

echo "Built release bundle: $DEST_APP"
