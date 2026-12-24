#!/usr/bin/env bash
# Assemble, sign (via workspace scripts/codesign-owo.sh), and verify OwO OSRS.app.
#
# Enforces:
#   - Minimal LSUIElement .app bundle layout with zero symlinks and 0755/0644 permissions.
#   - Info.plist validation (CFBundleIdentifier=dev.owo.osrsd, LSUIElement=true, plutil -lint).
#   - owo-component.json validation (bundle_name, executable_rel, associated_bundle_identifiers,
#     on_demand=true, run_at_load=false).
#   - Optional --plugin-jar staging into Contents/Resources/owo-osrs-bridge.jar (0644, non-symlink).
#   - Signing and post-sign verification delegated to workspace scripts/codesign-owo.sh.
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
WS_ROOT="$(cd "$ROOT_DIR/../.." && pwd)"
MANIFEST_PATH="$ROOT_DIR/owo-component.json"
PLIST_TEMPLATE="$ROOT_DIR/packaging/Info.plist"
CANONICAL_BUNDLE_ID="dev.owo.osrsd"

MODE="package"
OUT_DIR=""
BINARY_PATH=""
PLUGIN_JAR_PATH=""
VERSION_OVERRIDE=""
BUNDLE_VERSION_OVERRIDE=""
SIGN_MODE="auto"
ALLOW_ADHOC=0
DRY_RUN_SIGN=0
TIMESTAMP_MODE="auto"
EXPLICIT_IDENTITY=""
EXPLICIT_TEAM_ID=""
CODESIGN_SCRIPT="${OWO_CODESIGN_SCRIPT:-}"

usage() {
  cat <<'EOF'
Usage: apps/owo-osrs/scripts/package-app.sh [OPTIONS]

Modes:
  --check                      Stage OwO OSRS.app in a temp dir and validate layout, plist, and manifest
  --out <dir>                  Assemble OwO OSRS.app into <dir>

Options:
  --binary <path>              Executable owo-osrsd Mach-O binary (default in --out: <workspace>/target/release/owo-osrsd)
  --plugin-jar <path>          Optional owo-osrs-bridge.jar to bundle into Contents/Resources/
  --version <ver>              Override CFBundleShortVersionString & manifest version
  --bundle-version <ver>       Override CFBundleVersion (defaults to --version)
  --sign                       Sign the bundle (default for --out; opt-in for --check)
  --no-sign                    Skip signing (default for --check)
  --allow-adhoc                Allow ad-hoc "-" signing when no Apple cert is available (CI/local smoke tests only)
  --identity <id>              Explicit signing identity (CN or 40-char SHA-1)
  --team-id <team>             Explicit 10-char Apple Team ID (subject.OU)
  --timestamp                  Force Apple secure timestamp server (auto-enabled for Developer ID Application*)
  --no-timestamp               Disable Apple secure timestamp server (--timestamp=none)
  --dry-run-sign               Resolve identity/Team ID/DR and print codesign command without signing
  --codesign-script <path>     Explicit path to OwO codesign-owo.sh helper
  -h, --help                   Show this help message
EOF
}

die() {
  echo "package-app.sh: error: $1" >&2
  exit "${2:-1}"
}

while [ "$#" -gt 0 ]; do
  case "$1" in
    --check)
      MODE="check"
      shift
      ;;
    --out)
      [ "$#" -ge 2 ] && [ -n "$2" ] || die "--out requires a directory path" 2
      OUT_DIR="$2"
      shift 2
      ;;
    --binary)
      [ "$#" -ge 2 ] && [ -n "$2" ] || die "--binary requires a file path" 2
      BINARY_PATH="$2"
      shift 2
      ;;
    --plugin-jar)
      [ "$#" -ge 2 ] && [ -n "$2" ] || die "--plugin-jar requires a file path" 2
      PLUGIN_JAR_PATH="$2"
      shift 2
      ;;
    --version)
      [ "$#" -ge 2 ] && [ -n "$2" ] || die "--version requires a version string" 2
      VERSION_OVERRIDE="$2"
      shift 2
      ;;
    --bundle-version)
      [ "$#" -ge 2 ] && [ -n "$2" ] || die "--bundle-version requires a version string" 2
      BUNDLE_VERSION_OVERRIDE="$2"
      shift 2
      ;;
    --sign)
      SIGN_MODE="sign"
      shift
      ;;
    --no-sign)
      SIGN_MODE="no-sign"
      shift
      ;;
    --allow-adhoc)
      ALLOW_ADHOC=1
      shift
      ;;
    --identity)
      [ "$#" -ge 2 ] && [ -n "$2" ] || die "--identity requires a value" 2
      EXPLICIT_IDENTITY="$2"
      shift 2
      ;;
    --team-id)
      [ "$#" -ge 2 ] && [ -n "$2" ] || die "--team-id requires a 10-char Team ID" 2
      EXPLICIT_TEAM_ID="$2"
      shift 2
      ;;
    --timestamp)
      TIMESTAMP_MODE="on"
      shift
      ;;
    --no-timestamp)
      TIMESTAMP_MODE="off"
      shift
      ;;
    --dry-run-sign)
      DRY_RUN_SIGN=1
      if [ "$SIGN_MODE" = "auto" ]; then
        SIGN_MODE="sign"
      fi
      shift
      ;;
    --codesign-script)
      [ "$#" -ge 2 ] && [ -n "$2" ] || die "--codesign-script requires a file path" 2
      CODESIGN_SCRIPT="$2"
      shift 2
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      die "unknown option '$1'" 2
      ;;
  esac
done

TMP_DIR=""
cleanup() {
  if [ -n "$TMP_DIR" ] && [ -d "$TMP_DIR" ]; then
    rm -rf "$TMP_DIR"
  fi
}
trap cleanup EXIT

if [ "$MODE" = "check" ]; then
  TMP_DIR="$(mktemp -d "${TMPDIR:-/tmp}/owo-osrs-app-check.XXXXXX")"
  OUT_DIR="$TMP_DIR"
  if [ "$SIGN_MODE" = "auto" ]; then
    SIGN_MODE="no-sign"
  fi
else
  [ -n "$OUT_DIR" ] || die "pass --check or --out <dir>" 2
  if [ "$SIGN_MODE" = "auto" ]; then
    SIGN_MODE="sign"
  fi
  if [ -z "$BINARY_PATH" ]; then
    BINARY_PATH="${CARGO_TARGET_DIR:-$WS_ROOT/target}/release/owo-osrsd"
  fi
fi

if [ -z "$PLUGIN_JAR_PATH" ]; then
  DEFAULT_PLUGIN_JAR="$ROOT_DIR/runelite-plugin/build/libs/owo-osrs-bridge.jar"
  if [ -f "$DEFAULT_PLUGIN_JAR" ] && [ ! -L "$DEFAULT_PLUGIN_JAR" ]; then
    PLUGIN_JAR_PATH="$DEFAULT_PLUGIN_JAR"
  fi
fi

if [ -n "$EXPLICIT_TEAM_ID" ]; then
  EXPLICIT_TEAM_ID="$(printf '%s' "$EXPLICIT_TEAM_ID" | tr '[:lower:]' '[:upper:]')"
  if [[ ! "$EXPLICIT_TEAM_ID" =~ ^[A-Z0-9]{10}$ ]]; then
    die "invalid Team ID '$EXPLICIT_TEAM_ID' (expected 10 alphanumeric characters)" 2
  fi
fi
if [ -n "$CODESIGN_SCRIPT" ] && [ ! -f "$CODESIGN_SCRIPT" ]; then
  die "codesign helper not found: $CODESIGN_SCRIPT" 1
fi

command -v python3 >/dev/null 2>&1 || die "python3 is required" 1

# Step 1: Assemble and structurally validate OwO OSRS.app.
APP_DIR="$(
  python3 - "$ROOT_DIR" "$MANIFEST_PATH" "$PLIST_TEMPLATE" "$OUT_DIR" "$BINARY_PATH" \
    "$PLUGIN_JAR_PATH" "$VERSION_OVERRIDE" "$BUNDLE_VERSION_OVERRIDE" "$MODE" "$SIGN_MODE" <<'PY'
import copy
import json
import os
import plistlib
import shutil
import stat
import subprocess
import sys
from pathlib import Path

root_dir = Path(sys.argv[1])
manifest_path = Path(sys.argv[2])
plist_template = Path(sys.argv[3])
out_dir = Path(sys.argv[4])
binary_arg = sys.argv[5]
plugin_jar_arg = sys.argv[6]
version_arg = sys.argv[7]
bundle_version_arg = sys.argv[8]
mode = sys.argv[9]
sign_mode = sys.argv[10]

if not manifest_path.is_file():
    raise SystemExit(f"missing manifest: {manifest_path}")
if not plist_template.is_file():
    raise SystemExit(f"missing Info.plist template: {plist_template}")

with manifest_path.open("r", encoding="utf-8") as fh:
    manifest = json.load(fh)

if manifest.get("schema_version") != 2 or manifest.get("service_id") != "osrs":
    raise SystemExit(f"invalid osrs manifest: {manifest_path}")

bundle_name = manifest.get("bundle_name") or manifest.get("launch", {}).get("bundle_name")
if bundle_name != "OwO OSRS.app":
    raise SystemExit(f"expected bundle_name 'OwO OSRS.app', got {bundle_name!r}")

exec_rel = manifest.get("executable_rel") or manifest.get("launch", {}).get("executable_rel")
if exec_rel != "Contents/MacOS/owo-osrsd":
    raise SystemExit(f"expected executable_rel 'Contents/MacOS/owo-osrsd', got {exec_rel!r}")

launch = manifest.get("launch", {})
assoc = launch.get("associated_bundle_identifiers")
if assoc != ["dev.owo.osrsd"]:
    raise SystemExit(
        f"launch.associated_bundle_identifiers must be ['dev.owo.osrsd'], got {assoc!r}"
    )
if launch.get("on_demand") is not True:
    raise SystemExit(f"launch.on_demand must be true, got {launch.get('on_demand')!r}")
if launch.get("run_at_load") is not False:
    raise SystemExit(f"launch.run_at_load must be false, got {launch.get('run_at_load')!r}")

version = version_arg or manifest.get("version") or "2.0.0"
if not isinstance(version, str) or not version.strip() or any(ch.isspace() for ch in version):
    raise SystemExit(f"invalid version string: {version!r}")
bundle_version = bundle_version_arg or version
if (
    not isinstance(bundle_version, str)
    or not bundle_version.strip()
    or any(ch.isspace() for ch in bundle_version)
):
    raise SystemExit(f"invalid bundle version string: {bundle_version!r}")

exec_name = Path(exec_rel).name
bundle_id = launch.get("label", "dev.owo.osrsd")
if bundle_id != "dev.owo.osrsd":
    raise SystemExit(f"expected launch.label 'dev.owo.osrsd', got {bundle_id!r}")

app_dir = out_dir / bundle_name
contents_dir = app_dir / "Contents"
macos_dir = contents_dir / "MacOS"
resources_dir = contents_dir / "Resources"

if binary_arg:
    src_bin = Path(binary_arg)
    if not src_bin.is_file():
        raise SystemExit(f"binary not found: {src_bin}")
    if app_dir.exists():
        resolved_app = app_dir.resolve()
        resolved_bin = src_bin.resolve()
        if resolved_bin == resolved_app or resolved_app in resolved_bin.parents:
            raise SystemExit(f"--binary cannot reside inside output bundle: {src_bin}")
elif mode != "check":
    raise SystemExit("missing executable binary path")

src_plugin_jar = None
if plugin_jar_arg:
    src_plugin_jar = Path(plugin_jar_arg)
    if src_plugin_jar.is_symlink() or not src_plugin_jar.is_file():
        raise SystemExit(f"--plugin-jar must be a regular non-symlink file: {src_plugin_jar}")
    if src_plugin_jar.suffix.lower() != ".jar":
        raise SystemExit(f"--plugin-jar must have .jar extension: {src_plugin_jar}")
    if app_dir.exists():
        resolved_app = app_dir.resolve()
        resolved_jar = src_plugin_jar.resolve()
        if resolved_jar == resolved_app or resolved_app in resolved_jar.parents:
            raise SystemExit(f"--plugin-jar cannot reside inside output bundle: {src_plugin_jar}")

with plist_template.open("rb") as fh:
    plist_data = plistlib.load(fh)

plist_data["CFBundleShortVersionString"] = version
plist_data["CFBundleVersion"] = bundle_version

if plist_data.get("CFBundleIdentifier") != "dev.owo.osrsd":
    raise SystemExit("Info.plist CFBundleIdentifier mismatch")
if plist_data.get("CFBundleExecutable") != "owo-osrsd":
    raise SystemExit("Info.plist CFBundleExecutable mismatch")
if plist_data.get("CFBundleName") != "OwO OSRS":
    raise SystemExit("Info.plist CFBundleName mismatch")
if plist_data.get("CFBundlePackageType") != "APPL":
    raise SystemExit("Info.plist CFBundlePackageType mismatch")
if plist_data.get("LSUIElement") is not True:
    raise SystemExit("Info.plist must set LSUIElement = true")

if app_dir.exists():
    shutil.rmtree(app_dir)
macos_dir.mkdir(parents=True, exist_ok=True)
resources_dir.mkdir(parents=True, exist_ok=True)

plist_path = contents_dir / "Info.plist"
with plist_path.open("wb") as fh:
    plistlib.dump(plist_data, fh, fmt=plistlib.FMT_XML, sort_keys=True)

dest_bin = macos_dir / exec_name
if binary_arg:
    # Copy file bytes only (avoid chflags/xattr errors on SIP-protected binaries).
    shutil.copyfile(src_bin, dest_bin)
elif sys.platform == "darwin" and sign_mode == "sign" and Path("/usr/bin/true").is_file():
    shutil.copyfile("/usr/bin/true", dest_bin)
else:
    dest_bin.write_text("#!/bin/sh\nexec owo-osrsd \"$@\"\n", encoding="utf-8")

bundle_manifest = copy.deepcopy(manifest)
bundle_manifest["version"] = version
dest_manifest = resources_dir / "owo-component.json"
dest_manifest.write_text(json.dumps(bundle_manifest, indent=2) + "\n", encoding="utf-8")

if src_plugin_jar is not None:
    import struct
    import zipfile

    dest_jar = resources_dir / "owo-osrs-bridge.jar"
    shutil.copyfile(src_plugin_jar, dest_jar)
    jar_size = dest_jar.stat().st_size
    if jar_size == 0 or jar_size >= 51200:
        raise SystemExit(
            f"bundled owo-osrs-bridge.jar size {jar_size} bytes outside expected 1..51199 byte range"
        )
    try:
        zf = zipfile.ZipFile(dest_jar, "r")
    except zipfile.BadZipFile as exc:
        raise SystemExit(f"bundled owo-osrs-bridge.jar is not a valid ZIP/JAR: {exc}") from exc
    with zf:
        names = zf.namelist()
        if "dev/owo/osrs/OwoOsrsBridgePlugin.class" not in names:
            raise SystemExit("bundled owo-osrs-bridge.jar missing OwoOsrsBridgePlugin.class")
        class_count = 0
        for entry in names:
            if entry.startswith(("net/runelite/", "com/google/gson/", "org/slf4j/")):
                raise SystemExit(
                    f"bundled owo-osrs-bridge.jar must not shade RuneLite/Gson/SLF4J class: {entry}"
                )
            if entry.endswith(".class"):
                class_count += 1
                data = zf.read(entry)
                if len(data) < 8 or data[:4] != b"\xca\xfe\xba\xbe":
                    raise SystemExit(f"invalid class file magic in {entry}")
                _minor, major = struct.unpack(">HH", data[4:8])
                if major != 55:
                    raise SystemExit(
                        f"{entry} compiled with classfile major version {major}, expected 55 (Java 11)"
                    )
        if class_count == 0:
            raise SystemExit("bundled owo-osrs-bridge.jar contains no compiled classes")

if sys.platform == "darwin" and shutil.which("plutil"):
    subprocess.run(["plutil", "-lint", str(plist_path)], check=True, stdout=subprocess.DEVNULL)

if list(macos_dir.iterdir()) != [dest_bin]:
    raise SystemExit(f"Contents/MacOS must contain only {exec_name}")
if (contents_dir / "Frameworks").exists():
    raise SystemExit("OwO OSRS.app must not bundle Contents/Frameworks")

for dirpath, dirnames, filenames in os.walk(app_dir, followlinks=False):
    dp = Path(dirpath)
    for item in [dp, *(dp / d for d in dirnames), *(dp / f for f in filenames)]:
        lst = item.lstat()
        if stat.S_ISLNK(lst.st_mode):
            raise SystemExit(f"symlink found in bundle: {item}")
        expected = 0o755 if (stat.S_ISDIR(lst.st_mode) or item == dest_bin) else 0o644
        os.chmod(item, expected)
        actual = stat.S_IMODE(item.lstat().st_mode)
        if actual != expected or (actual & 0o022) != 0:
            raise SystemExit(f"mode mismatch on {item}: {oct(actual)} != {oct(expected)}")

print(str(app_dir))
PY
)"

SIGNED="false"
if [ "$SIGN_MODE" = "sign" ] && [ "$(uname -s)" = "Darwin" ]; then
  HELPER_SCRIPT="${CODESIGN_SCRIPT:-$WS_ROOT/scripts/codesign-owo.sh}"
  [ -f "$HELPER_SCRIPT" ] || die "codesign helper not found: $HELPER_SCRIPT" 1

  HELPER_CMD=(bash "$HELPER_SCRIPT" --identifier "$CANONICAL_BUNDLE_ID")
  if [ -n "$EXPLICIT_IDENTITY" ]; then
    HELPER_CMD+=(--identity "$EXPLICIT_IDENTITY")
  fi
  if [ -n "$EXPLICIT_TEAM_ID" ]; then
    HELPER_CMD+=(--team-id "$EXPLICIT_TEAM_ID")
  fi
  if [ "$ALLOW_ADHOC" -eq 1 ]; then
    HELPER_CMD+=(--allow-adhoc)
  fi
  if [ "$TIMESTAMP_MODE" = "on" ]; then
    HELPER_CMD+=(--timestamp)
  elif [ "$TIMESTAMP_MODE" = "off" ]; then
    HELPER_CMD+=(--no-timestamp)
  fi
  if [ "$DRY_RUN_SIGN" -eq 1 ]; then
    HELPER_CMD+=(--dry-run)
  fi
  HELPER_CMD+=(-- "$APP_DIR")
  "${HELPER_CMD[@]}"

  if [ "$DRY_RUN_SIGN" -eq 0 ]; then
    SIGNED="true"
  fi
fi

PLUGIN_BUNDLED="no"
if [ -n "$PLUGIN_JAR_PATH" ]; then
  PLUGIN_BUNDLED="yes"
fi
echo "ok: packaged $APP_DIR (id=$CANONICAL_BUNDLE_ID, signed=$SIGNED, plugin_jar=$PLUGIN_BUNDLED, mode=$MODE)"
