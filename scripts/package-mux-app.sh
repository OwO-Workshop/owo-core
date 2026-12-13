#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
MANIFEST_PATH="$ROOT_DIR/crates/owo-mux/owo-component.json"

MODE="package"
OUT_DIR=""
BINARY_PATH=""

while [ "$#" -gt 0 ]; do
  case "$1" in
    --check)
      MODE="check"
      shift
      ;;
    --out)
      if [ "$#" -lt 2 ]; then
        echo "package-mux-app.sh: --out requires a directory path" >&2
        exit 2
      fi
      OUT_DIR="$2"
      shift 2
      ;;
    --binary)
      if [ "$#" -lt 2 ]; then
        echo "package-mux-app.sh: --binary requires a file path" >&2
        exit 2
      fi
      BINARY_PATH="$2"
      shift 2
      ;;
    -h|--help)
      echo "Usage: scripts/package-mux-app.sh [--check | --out <dir> [--binary <path>]]"
      exit 0
      ;;
    *)
      echo "package-mux-app.sh: unknown option '$1'" >&2
      exit 2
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
  TMP_DIR="$(mktemp -d "${TMPDIR:-/tmp}/owo-mux-app-check.XXXXXX")"
  OUT_DIR="$TMP_DIR"
elif [ -z "$OUT_DIR" ]; then
  echo "package-mux-app.sh: pass --check or --out <dir>" >&2
  exit 2
fi

python3 - "$MANIFEST_PATH" "$OUT_DIR" "$BINARY_PATH" "$MODE" <<'PY'
import json
import os
import plistlib
import shutil
import stat
import subprocess
import sys
from pathlib import Path

manifest_path = Path(sys.argv[1])
out_dir = Path(sys.argv[2])
binary_arg = sys.argv[3]
mode = sys.argv[4]

with manifest_path.open("r", encoding="utf-8") as fh:
    manifest = json.load(fh)

if manifest.get("schema_version") != 2 or manifest.get("service_id") != "mux":
    raise SystemExit(f"invalid mux manifest: {manifest_path}")

bundle_name = manifest.get("bundle_name") or manifest.get("launch", {}).get("bundle_name")
if not isinstance(bundle_name, str) or not bundle_name.endswith(".app"):
    raise SystemExit("manifest missing valid .app bundle_name")

version = manifest.get("version")
name = manifest.get("name", "OwO Mux")
bundle_id = manifest.get("launch", {}).get("label", "dev.owo.mux")
exec_rel = manifest.get("executable_rel") or manifest.get("launch", {}).get("bin_rel")
if not isinstance(exec_rel, str) or not exec_rel:
    raise SystemExit("manifest missing executable_rel / launch.bin_rel")
exec_name = Path(exec_rel).name

app_dir = out_dir / bundle_name
contents_dir = app_dir / "Contents"
macos_dir = contents_dir / "MacOS"
macos_dir.mkdir(parents=True, exist_ok=True)

plist_path = contents_dir / "Info.plist"
plist_data = {
    "CFBundleDevelopmentRegion": "en",
    "CFBundleDisplayName": name,
    "CFBundleExecutable": exec_name,
    "CFBundleIdentifier": bundle_id,
    "CFBundleInfoDictionaryVersion": "6.0",
    "CFBundleName": name,
    "CFBundlePackageType": "APPL",
    "CFBundleShortVersionString": version,
    "CFBundleVersion": version,
    "LSMinimumSystemVersion": "14.0",
    "NSHighResolutionCapable": True,
}
with plist_path.open("wb") as fh:
    plistlib.dump(plist_data, fh, fmt=plistlib.FMT_XML, sort_keys=True)

dest_bin = macos_dir / exec_name
if binary_arg:
    src_bin = Path(binary_arg)
    if not src_bin.is_file():
        raise SystemExit(f"binary not found: {src_bin}")
    shutil.copy2(src_bin, dest_bin)
else:
    dest_bin.write_text("#!/bin/sh\nexec owo-mux \"$@\"\n", encoding="utf-8")
dest_bin.chmod(0o755)

# Validate generated bundle structure and Info.plist against owo-component.json.
with plist_path.open("rb") as fh:
    loaded = plistlib.load(fh)

assert loaded["CFBundleName"] == name
assert loaded["CFBundleDisplayName"] == name
assert loaded["CFBundleIdentifier"] == bundle_id
assert loaded["CFBundleExecutable"] == exec_name
assert loaded["CFBundleVersion"] == version
assert loaded["CFBundleShortVersionString"] == version
assert loaded["CFBundlePackageType"] == "APPL"
assert loaded["NSHighResolutionCapable"] is True

st = dest_bin.stat()
if not stat.S_ISREG(st.st_mode) or (st.st_mode & stat.S_IXUSR) == 0:
    raise SystemExit(f"bundle binary is not executable: {dest_bin}")

if sys.platform == "darwin" and shutil.which("plutil"):
    subprocess.run(["plutil", "-lint", str(plist_path)], check=True, stdout=subprocess.DEVNULL)

print(
    f"ok: validated {bundle_name} ({bundle_id} v{version}, exec={exec_name}, mode={mode})"
)
PY
