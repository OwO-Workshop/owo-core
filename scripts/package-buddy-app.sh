#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
MANIFEST_PATH="$ROOT_DIR/crates/owo-buddyd/owo-component.json"

MODE="package"
OUT_DIR=""
BINARY_PATH=""
VERSION_OVERRIDE=""
BUNDLE_VERSION_OVERRIDE=""
NO_SIGN=0

while [ "$#" -gt 0 ]; do
  case "$1" in
    --check)
      MODE="check"
      shift
      ;;
    --out)
      if [ "$#" -lt 2 ]; then
        echo "package-buddy-app.sh: --out requires a directory path" >&2
        exit 2
      fi
      OUT_DIR="$2"
      shift 2
      ;;
    --binary)
      if [ "$#" -lt 2 ]; then
        echo "package-buddy-app.sh: --binary requires a file path" >&2
        exit 2
      fi
      BINARY_PATH="$2"
      shift 2
      ;;
    --version)
      if [ "$#" -lt 2 ] || [ -z "$2" ]; then
        echo "package-buddy-app.sh: --version requires a version string" >&2
        exit 2
      fi
      VERSION_OVERRIDE="$2"
      shift 2
      ;;
    --bundle-version)
      if [ "$#" -lt 2 ] || [ -z "$2" ]; then
        echo "package-buddy-app.sh: --bundle-version requires a version string" >&2
        exit 2
      fi
      BUNDLE_VERSION_OVERRIDE="$2"
      shift 2
      ;;
    --sign)
      NO_SIGN=0
      shift
      ;;
    --no-sign)
      NO_SIGN=1
      shift
      ;;
    -h|--help)
      echo "Usage: scripts/package-buddy-app.sh [--check | --out <dir> [--binary <path>] [--version <ver>] [--bundle-version <ver>] [--sign | --no-sign]]"
      exit 0
      ;;
    *)
      echo "package-buddy-app.sh: unknown option '$1'" >&2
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
  TMP_DIR="$(mktemp -d "${TMPDIR:-/tmp}/owo-buddy-app-check.XXXXXX")"
  OUT_DIR="$TMP_DIR"
  NO_SIGN=1
elif [ -z "$OUT_DIR" ]; then
  echo "package-buddy-app.sh: pass --check or --out <dir>" >&2
  exit 2
fi

python3 - "$ROOT_DIR" "$MANIFEST_PATH" "$OUT_DIR" "$BINARY_PATH" "$VERSION_OVERRIDE" "$BUNDLE_VERSION_OVERRIDE" "$MODE" "$NO_SIGN" <<'PY'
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
out_dir = Path(sys.argv[3])
binary_arg = sys.argv[4]
version_arg = sys.argv[5]
bundle_version_arg = sys.argv[6]
mode = sys.argv[7]
no_sign = sys.argv[8] == "1"

with manifest_path.open("r", encoding="utf-8") as fh:
    manifest = json.load(fh)

if manifest.get("schema_version") != 2 or manifest.get("service_id") != "buddy":
    raise SystemExit(f"invalid buddy manifest: {manifest_path}")

bundle_name = "OwO Buddy.app"
version = version_arg or manifest.get("version") or "2.0.0"
if not isinstance(version, str) or not version.strip() or any(ch.isspace() for ch in version):
    raise SystemExit(f"invalid version string: {version!r}")
bundle_version = bundle_version_arg or version
if not isinstance(bundle_version, str) or not bundle_version.strip() or any(ch.isspace() for ch in bundle_version):
    raise SystemExit(f"invalid bundle version string: {bundle_version!r}")

name = manifest.get("name", "OwO Buddy")
bundle_id = "dev.owo.buddy"
exec_name = "owo-buddy-app"
bundle_exec_rel = f"Contents/MacOS/{exec_name}"

app_dir = out_dir / bundle_name
contents_dir = app_dir / "Contents"
macos_dir = contents_dir / "MacOS"
resources_dir = contents_dir / "Resources"
if app_dir.exists():
    shutil.rmtree(app_dir)
macos_dir.mkdir(parents=True, exist_ok=True)
resources_dir.mkdir(parents=True, exist_ok=True)

plist_path = contents_dir / "Info.plist"
plist_data = {
    "CFBundleDevelopmentRegion": "en",
    "CFBundleDisplayName": name,
    "CFBundleExecutable": exec_name,
    "CFBundleIconFile": "AppIcon",
    "CFBundleIdentifier": bundle_id,
    "CFBundleInfoDictionaryVersion": "6.0",
    "CFBundleName": name,
    "CFBundlePackageType": "APPL",
    "CFBundleShortVersionString": version,
    "CFBundleVersion": bundle_version,
    "LSMinimumSystemVersion": "15.0",
    "LSUIElement": True,
    "NSHighResolutionCapable": True,
}
with plist_path.open("wb") as fh:
    plistlib.dump(plist_data, fh, fmt=plistlib.FMT_XML, sort_keys=True)

dest_bin = macos_dir / exec_name
using_real_binary = False
if binary_arg:
    src_bin = Path(binary_arg)
    if not src_bin.is_file():
        raise SystemExit(f"binary not found: {src_bin}")
    shutil.copy2(src_bin, dest_bin)
    using_real_binary = True
else:
    dest_bin.write_text("#!/bin/sh\nexec owo-buddy-app \"$@\"\n", encoding="utf-8")

# Emit bundle-relative Contents/Resources/owo-component.json pointing at Contents/MacOS/owo-buddy-app.
bundle_manifest = copy.deepcopy(manifest)
bundle_manifest["version"] = version
bundle_manifest["bundle_name"] = bundle_name
bundle_manifest["executable_rel"] = bundle_exec_rel
launch = bundle_manifest.setdefault("launch", {})
if isinstance(launch, dict):
    launch["bundle_name"] = bundle_name
    launch["bin_rel"] = bundle_exec_rel

dest_manifest = resources_dir / "owo-component.json"
dest_manifest.write_text(json.dumps(bundle_manifest, indent=2) + "\n", encoding="utf-8")

# Bundle self-contained official OwO Workshop AppIcon.icns from crates/owo-buddyd/assets/.
icon_src = root_dir / "crates" / "owo-buddyd" / "assets" / "AppIcon.icns"
if not icon_src.is_file() or icon_src.is_symlink() or icon_src.stat().st_size == 0:
    raise SystemExit(f"missing or empty app icon: {icon_src}")
dest_icon = resources_dir / "AppIcon.icns"
shutil.copy2(icon_src, dest_icon)

# Enforce strict 0755 dirs/executables, 0644 data files, and zero symlinks.
def normalize_permissions(root: Path, executable: Path) -> None:
    exec_resolved = executable.resolve()
    for dirpath, dirnames, filenames in os.walk(root, followlinks=False):
        dp = Path(dirpath)
        if dp.is_symlink():
            raise SystemExit(f"symlink disallowed in bundle: {dp}")
        os.chmod(dp, 0o755)
        for dname in dirnames:
            sub = dp / dname
            if sub.is_symlink():
                raise SystemExit(f"symlink disallowed in bundle: {sub}")
            os.chmod(sub, 0o755)
        for fname in filenames:
            fp = dp / fname
            if fp.is_symlink():
                raise SystemExit(f"symlink disallowed in bundle: {fp}")
            if fp.resolve() == exec_resolved:
                os.chmod(fp, 0o755)
            else:
                os.chmod(fp, 0o644)

normalize_permissions(app_dir, dest_bin)

# Validate generated bundle structure, Info.plist, owo-component.json, icon, and modes.
with plist_path.open("rb") as fh:
    loaded = plistlib.load(fh)

assert loaded["CFBundleName"] == name
assert loaded["CFBundleDisplayName"] == name
assert loaded["CFBundleIdentifier"] == bundle_id
assert loaded["CFBundleExecutable"] == exec_name
assert loaded["CFBundleIconFile"] == "AppIcon"
assert loaded["CFBundleVersion"] == bundle_version
assert loaded["CFBundleShortVersionString"] == version
assert loaded["CFBundlePackageType"] == "APPL"
assert loaded["LSMinimumSystemVersion"] == "15.0"
assert loaded["LSUIElement"] is True
assert loaded["NSHighResolutionCapable"] is True

with dest_manifest.open("r", encoding="utf-8") as fh:
    loaded_manifest = json.load(fh)
assert loaded_manifest["schema_version"] == 2
assert loaded_manifest["service_id"] == "buddy"
assert loaded_manifest["version"] == version
assert loaded_manifest["bundle_name"] == bundle_name
assert loaded_manifest["executable_rel"] == bundle_exec_rel
assert loaded_manifest["launch"]["bin_rel"] == bundle_exec_rel
assert (app_dir / loaded_manifest["executable_rel"]).is_file()
assert (
    dest_icon.is_file()
    and not dest_icon.is_symlink()
    and dest_icon.stat().st_size > 0
    and dest_icon.read_bytes()[:4] == b"icns"
)

st = dest_bin.lstat()
if not stat.S_ISREG(st.st_mode) or (st.st_mode & stat.S_IXUSR) == 0:
    raise SystemExit(f"bundle binary is not executable: {dest_bin}")

for dirpath, dirnames, filenames in os.walk(app_dir, followlinks=False):
    dp = Path(dirpath)
    for item in [dp, *(dp / d for d in dirnames), *(dp / f for f in filenames)]:
        lst = item.lstat()
        if stat.S_ISLNK(lst.st_mode):
            raise SystemExit(f"symlink found in bundle: {item}")
        perm = stat.S_IMODE(lst.st_mode)
        if (perm & 0o022) != 0:
            raise SystemExit(f"group/world writable entry in bundle: {item} ({oct(perm)})")
        if stat.S_ISDIR(lst.st_mode) and perm != 0o755:
            raise SystemExit(f"bundle directory mode must be 0755: {item} ({oct(perm)})")
        if stat.S_ISREG(lst.st_mode):
            expected_mode = 0o755 if item == dest_bin else 0o644
            if perm != expected_mode:
                raise SystemExit(
                    f"bundle file mode mismatch: {item} ({oct(perm)} != {oct(expected_mode)})"
                )

if sys.platform == "darwin" and shutil.which("plutil"):
    subprocess.run(["plutil", "-lint", str(plist_path)], check=True, stdout=subprocess.DEVNULL)

signed = False
if sys.platform == "darwin" and using_real_binary and not no_sign:
    codesign_helper = root_dir / "scripts" / "codesign-owo.sh"
    subprocess.run(
        ["bash", str(codesign_helper), "--identifier", bundle_id, "--", str(app_dir)],
        check=True,
    )
    signed = True

print(
    f"ok: validated {bundle_name} ({bundle_id} v{version} ({bundle_version}), exec={bundle_exec_rel}, "
    f"signed={signed}, mode={mode})"
)
PY
