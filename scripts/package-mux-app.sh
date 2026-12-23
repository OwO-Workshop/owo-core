#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
MANIFEST_PATH="$ROOT_DIR/crates/owo-mux/owo-component.json"

MODE="package"
OUT_DIR=""
BINARY_PATH=""
PTYD_BINARY_PATH=""
VERSION_OVERRIDE=""
BUNDLE_VERSION_OVERRIDE=""
# Keep default unsigned so legacy callers (dev-swap.sh --no-sign, cutting_edge.py) that sign
# bundles themselves do not double-sign or fail on cert-less machines; pass --sign to sign via
# scripts/codesign-owo.sh.
NO_SIGN=1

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
    --ptyd-binary)
      if [ "$#" -lt 2 ]; then
        echo "package-mux-app.sh: --ptyd-binary requires a file path" >&2
        exit 2
      fi
      PTYD_BINARY_PATH="$2"
      shift 2
      ;;
    --version)
      if [ "$#" -lt 2 ] || [ -z "$2" ]; then
        echo "package-mux-app.sh: --version requires a version string" >&2
        exit 2
      fi
      VERSION_OVERRIDE="$2"
      shift 2
      ;;
    --bundle-version)
      if [ "$#" -lt 2 ] || [ -z "$2" ]; then
        echo "package-mux-app.sh: --bundle-version requires a version string" >&2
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
      echo "Usage: scripts/package-mux-app.sh [--check | --out <dir> [--binary <path>] [--ptyd-binary <path>] [--version <ver>] [--bundle-version <ver>] [--sign | --no-sign]]"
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
  NO_SIGN=1
elif [ -z "$OUT_DIR" ]; then
  echo "package-mux-app.sh: pass --check or --out <dir>" >&2
  exit 2
fi

python3 - "$ROOT_DIR" "$MANIFEST_PATH" "$OUT_DIR" "$BINARY_PATH" "$PTYD_BINARY_PATH" "$VERSION_OVERRIDE" "$BUNDLE_VERSION_OVERRIDE" "$MODE" "$NO_SIGN" <<'PY'
import copy
import json
import os
import plistlib
import shutil
import stat
import subprocess
import sys
import tempfile
from pathlib import Path

root_dir = Path(sys.argv[1])
manifest_path = Path(sys.argv[2])
out_dir = Path(sys.argv[3])
binary_arg = sys.argv[4]
ptyd_binary_arg = sys.argv[5]
version_arg = sys.argv[6]
bundle_version_arg = sys.argv[7]
mode = sys.argv[8]
no_sign = sys.argv[9] == "1"

with manifest_path.open("r", encoding="utf-8") as fh:
    manifest = json.load(fh)

if manifest.get("schema_version") != 2 or manifest.get("service_id") != "mux":
    raise SystemExit(f"invalid mux manifest: {manifest_path}")

bundle_name = manifest.get("bundle_name") or manifest.get("launch", {}).get("bundle_name")
if not isinstance(bundle_name, str) or not bundle_name.endswith(".app"):
    raise SystemExit("manifest missing valid .app bundle_name")

version = version_arg or manifest.get("version") or "2.0.0"
if not isinstance(version, str) or not version.strip() or any(ch.isspace() for ch in version):
    raise SystemExit(f"invalid version string: {version!r}")
bundle_version = bundle_version_arg or version
if not isinstance(bundle_version, str) or not bundle_version.strip() or any(ch.isspace() for ch in bundle_version):
    raise SystemExit(f"invalid bundle version string: {bundle_version!r}")
name = manifest.get("name", "OwO Mux")
bundle_id = manifest.get("launch", {}).get("label", "dev.owo.mux")
exec_rel = manifest.get("executable_rel") or manifest.get("launch", {}).get("bin_rel")
if not isinstance(exec_rel, str) or not exec_rel:
    raise SystemExit("manifest missing executable_rel / launch.bin_rel")
exec_name = Path(exec_rel).name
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
    "NSAppleEventsUsageDescription": "OwO Mux sends Apple Events when you automate macOS apps from workspace actions or terminal sessions.",
    "NSDesktopFolderUsageDescription": "OwO Mux accesses files in Desktop when you drag and drop them into a terminal session or open workspace folders.",
    "NSDocumentsFolderUsageDescription": "OwO Mux accesses files in Documents when you drag and drop them into a terminal session or open workspace folders.",
    "NSDownloadsFolderUsageDescription": "OwO Mux accesses files in Downloads when you drag and drop them into a terminal session or open workspace folders.",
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

# Emit bundle-relative Contents/Resources/owo-component.json pointing at Contents/MacOS/owo-mux.
bundle_manifest = copy.deepcopy(manifest)
bundle_manifest["version"] = version
bundle_manifest["executable_rel"] = bundle_exec_rel
launch = bundle_manifest.setdefault("launch", {})
if isinstance(launch, dict):
    launch["bin_rel"] = bundle_exec_rel
doctor = bundle_manifest.get("doctor")
if isinstance(doctor, dict):
    checks = doctor.get("checks")
    if isinstance(checks, list):
        for chk in checks:
            if isinstance(chk, dict) and chk.get("target_rel") == exec_rel:
                chk["target_rel"] = bundle_exec_rel
                hint = chk.get("fix_hint")
                if isinstance(hint, str) and exec_rel in hint:
                    chk["fix_hint"] = hint.replace(exec_rel, bundle_exec_rel)

dest_manifest = resources_dir / "owo-component.json"
dest_manifest.write_text(json.dumps(bundle_manifest, indent=2) + "\n", encoding="utf-8")

# Bundle official OwO Workshop AppIcon.icns into Contents/Resources/AppIcon.icns.
icon_src = root_dir / "crates" / "owo-mux" / "assets" / "AppIcon.icns"
if not icon_src.is_file() or icon_src.is_symlink() or icon_src.stat().st_size == 0:
    raise SystemExit(f"missing or empty app icon: {icon_src}")
dest_icon = resources_dir / "AppIcon.icns"
shutil.copy2(icon_src, dest_icon)

# Package nested signed-helper bundle `Contents/Helpers/OwO Pty.app` (`dev.owo.ptyd`) so macOS
# TCC keys PTY host permissions by stable BundleID + unified DR instead of versioned release paths.
PTY_HELPER_APP_NAME = "OwO Pty.app"
PTY_HELPER_DISPLAY_NAME = "OwO PTY Host"
PTY_HELPER_BUNDLE_ID = "dev.owo.ptyd"
PTY_HELPER_EXEC_NAME = "owo-ptyd"

resolved_ptyd_src = None
if ptyd_binary_arg:
    cand = Path(ptyd_binary_arg)
    if not cand.is_file() or cand.is_symlink():
        raise SystemExit(f"ptyd binary not found or symlink: {cand}")
    resolved_ptyd_src = cand
elif binary_arg:
    sibling_ptyd = Path(binary_arg).parent / PTY_HELPER_EXEC_NAME
    if (
        sibling_ptyd.is_file()
        and not sibling_ptyd.is_symlink()
        and os.access(sibling_ptyd, os.X_OK)
    ):
        resolved_ptyd_src = sibling_ptyd

bundle_ptyd_helper = (resolved_ptyd_src is not None) or (mode == "check")
ptyd_app_dir = None
ptyd_contents_dir = None
ptyd_macos_dir = None
ptyd_plist_path = None
ptyd_dest_bin = None
ptyd_dest_icon = None

if bundle_ptyd_helper:
    ptyd_app_dir = contents_dir / "Helpers" / PTY_HELPER_APP_NAME
    ptyd_contents_dir = ptyd_app_dir / "Contents"
    ptyd_macos_dir = ptyd_contents_dir / "MacOS"
    ptyd_resources_dir = ptyd_contents_dir / "Resources"
    ptyd_macos_dir.mkdir(parents=True, exist_ok=True)
    ptyd_resources_dir.mkdir(parents=True, exist_ok=True)

    ptyd_plist_path = ptyd_contents_dir / "Info.plist"
    ptyd_plist_data = {
        "CFBundleDevelopmentRegion": "en",
        "CFBundleDisplayName": PTY_HELPER_DISPLAY_NAME,
        "CFBundleExecutable": PTY_HELPER_EXEC_NAME,
        "CFBundleIconFile": "AppIcon",
        "CFBundleIdentifier": PTY_HELPER_BUNDLE_ID,
        "CFBundleInfoDictionaryVersion": "6.0",
        "CFBundleName": PTY_HELPER_DISPLAY_NAME,
        "CFBundlePackageType": "APPL",
        "CFBundleShortVersionString": version,
        "CFBundleVersion": bundle_version,
        "LSMinimumSystemVersion": "15.0",
        "LSUIElement": True,
        "NSAppleEventsUsageDescription": "OwO PTY Host sends Apple Events when terminal sessions or user-launched CLI tools automate macOS apps.",
        "NSDesktopFolderUsageDescription": "OwO PTY Host accesses files in Desktop when terminal sessions or CLI tools open files there.",
        "NSDocumentsFolderUsageDescription": "OwO PTY Host accesses files in Documents when terminal sessions or CLI tools open workspace folders there.",
        "NSDownloadsFolderUsageDescription": "OwO PTY Host accesses files in Downloads when terminal sessions or CLI tools access files there.",
    }
    with ptyd_plist_path.open("wb") as fh:
        plistlib.dump(ptyd_plist_data, fh, fmt=plistlib.FMT_XML, sort_keys=True)

    ptyd_dest_bin = ptyd_macos_dir / PTY_HELPER_EXEC_NAME
    if resolved_ptyd_src is not None:
        shutil.copy2(resolved_ptyd_src, ptyd_dest_bin)
    else:
        ptyd_dest_bin.write_text("#!/bin/sh\nexec owo-ptyd \"$@\"\n", encoding="utf-8")

    ptyd_dest_icon = ptyd_resources_dir / "AppIcon.icns"
    shutil.copy2(icon_src, ptyd_dest_icon)

# Bundle spec/fonts/* into Contents/Resources/fonts/ when present.
copied_fonts = []
fonts_src = root_dir / "spec" / "fonts"
if fonts_src.is_dir():
    font_entries = sorted(
        p for p in fonts_src.iterdir()
        if not p.name.startswith(".") and not p.is_symlink() and p.is_file()
    )
    if font_entries:
        fonts_dest = resources_dir / "fonts"
        fonts_dest.mkdir(parents=True, exist_ok=True)
        for src_font in font_entries:
            dst_font = fonts_dest / src_font.name
            shutil.copy2(src_font, dst_font)
            copied_fonts.append(dst_font)

executable_paths = {dest_bin.resolve()}
if ptyd_dest_bin is not None:
    executable_paths.add(ptyd_dest_bin.resolve())

# Enforce chmod -R go-w (0755 dirs/executables, 0644 data files) with zero symlinks.
def normalize_permissions(root: Path, executables: set[Path]) -> None:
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
            if fp.resolve() in executables:
                os.chmod(fp, 0o755)
            else:
                os.chmod(fp, 0o644)

normalize_permissions(app_dir, executable_paths)

# Validate generated bundle structure, Info.plist, owo-component.json, fonts, and modes.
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
for usage_key in (
    "NSAppleEventsUsageDescription",
    "NSDesktopFolderUsageDescription",
    "NSDocumentsFolderUsageDescription",
    "NSDownloadsFolderUsageDescription",
):
    desc = loaded.get(usage_key)
    assert isinstance(desc, str) and desc.strip(), f"missing or empty {usage_key} in Info.plist"
assert loaded["NSHighResolutionCapable"] is True

if bundle_ptyd_helper:
    assert ptyd_plist_path is not None and ptyd_dest_bin is not None and ptyd_dest_icon is not None
    with ptyd_plist_path.open("rb") as fh:
        loaded_ptyd = plistlib.load(fh)
    assert loaded_ptyd["CFBundleName"] == PTY_HELPER_DISPLAY_NAME
    assert loaded_ptyd["CFBundleDisplayName"] == PTY_HELPER_DISPLAY_NAME
    assert loaded_ptyd["CFBundleIdentifier"] == PTY_HELPER_BUNDLE_ID
    assert loaded_ptyd["CFBundleExecutable"] == PTY_HELPER_EXEC_NAME
    assert loaded_ptyd["CFBundleIconFile"] == "AppIcon"
    assert loaded_ptyd["CFBundleVersion"] == bundle_version
    assert loaded_ptyd["CFBundleShortVersionString"] == version
    assert loaded_ptyd["CFBundlePackageType"] == "APPL"
    assert loaded_ptyd["LSMinimumSystemVersion"] == "15.0"
    assert loaded_ptyd["LSUIElement"] is True
    for usage_key in (
        "NSAppleEventsUsageDescription",
        "NSDesktopFolderUsageDescription",
        "NSDocumentsFolderUsageDescription",
        "NSDownloadsFolderUsageDescription",
    ):
        desc = loaded_ptyd.get(usage_key)
        assert isinstance(desc, str) and desc.strip(), (
            f"missing or empty {usage_key} in OwO Pty.app Info.plist"
        )
    assert (
        ptyd_dest_icon.is_file()
        and not ptyd_dest_icon.is_symlink()
        and ptyd_dest_icon.stat().st_size > 0
        and ptyd_dest_icon.read_bytes()[:4] == b"icns"
    )

with dest_manifest.open("r", encoding="utf-8") as fh:
    loaded_manifest = json.load(fh)
assert loaded_manifest["schema_version"] == 2
assert loaded_manifest["service_id"] == "mux"
assert loaded_manifest["version"] == version
assert loaded_manifest["executable_rel"] == bundle_exec_rel
assert loaded_manifest["launch"]["bin_rel"] == bundle_exec_rel
assert (app_dir / loaded_manifest["executable_rel"]).is_file()
assert (
    dest_icon.is_file()
    and not dest_icon.is_symlink()
    and dest_icon.stat().st_size > 0
    and dest_icon.read_bytes()[:4] == b"icns"
)

for font_path in copied_fonts:
    assert font_path.is_file() and not font_path.is_symlink()

expected_exec_set = {dest_bin}
if ptyd_dest_bin is not None:
    expected_exec_set.add(ptyd_dest_bin)

for exec_path in expected_exec_set:
    st = exec_path.lstat()
    if not stat.S_ISREG(st.st_mode) or (st.st_mode & stat.S_IXUSR) == 0:
        raise SystemExit(f"bundle binary is not executable: {exec_path}")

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
            expected_mode = 0o755 if item in expected_exec_set else 0o644
            if perm != expected_mode:
                raise SystemExit(
                    f"bundle file mode mismatch: {item} ({oct(perm)} != {oct(expected_mode)})"
                )

if sys.platform == "darwin" and shutil.which("plutil"):
    subprocess.run(["plutil", "-lint", str(plist_path)], check=True, stdout=subprocess.DEVNULL)
    if ptyd_plist_path is not None:
        subprocess.run(
            ["plutil", "-lint", str(ptyd_plist_path)], check=True, stdout=subprocess.DEVNULL
        )

# Enforce single zero-symlink Mach-O executable layout (no bundled Frameworks/dylibs)
# and verify static libghostty-vt linkage with zero libc++/libstdc++/non-system dylibs.
macos_entries = list(macos_dir.iterdir())
if macos_entries != [dest_bin]:
    raise SystemExit(f"Contents/MacOS must contain only {exec_name}, found: {macos_entries}")
if (contents_dir / "Frameworks").exists():
    raise SystemExit("OwO Mux.app must not bundle Contents/Frameworks dylibs")

if bundle_ptyd_helper:
    assert ptyd_macos_dir is not None and ptyd_contents_dir is not None and ptyd_dest_bin is not None
    ptyd_macos_entries = list(ptyd_macos_dir.iterdir())
    if ptyd_macos_entries != [ptyd_dest_bin]:
        raise SystemExit(
            f"OwO Pty.app Contents/MacOS must contain only {PTY_HELPER_EXEC_NAME}, found: {ptyd_macos_entries}"
        )
    if (ptyd_contents_dir / "Frameworks").exists():
        raise SystemExit("OwO Pty.app must not bundle Contents/Frameworks dylibs")


def verify_macho_system_linkage(target_bin: Path) -> None:
    otool_out = subprocess.check_output(["otool", "-L", str(target_bin)], text=True)
    # Parse only tab-indented library paths (handles universal/fat Mach-O slice headers,
    # rejects non-Mach-O scripts where otool prints "is not an object file" with 0 deps,
    # and avoids false positives against substrings in --out paths).
    deps = [
        line.strip().split(" (", 1)[0]
        for line in otool_out.splitlines()
        if line.startswith("\t")
    ]
    if not deps:
        raise SystemExit(
            f"expected Mach-O executable with system dylib dependencies at {target_bin}:\n{otool_out}"
        )
    for dep in deps:
        for forbidden in ("libc++", "libstdc++", "libghostty-vt.dylib"):
            if forbidden in dep:
                raise SystemExit(
                    f"forbidden dynamic linkage '{forbidden}' in {target_bin}: {dep}\n{otool_out}"
                )
        if not (dep.startswith("/usr/lib/") or dep.startswith("/System/Library/Frameworks/")):
            raise SystemExit(
                f"non-system dynamic library dependency in {target_bin}: {dep}\n{otool_out}"
            )


if sys.platform == "darwin" and shutil.which("otool"):
    if binary_arg:
        verify_macho_system_linkage(dest_bin)
    if resolved_ptyd_src is not None and ptyd_dest_bin is not None:
        verify_macho_system_linkage(ptyd_dest_bin)

signed = False
if sys.platform == "darwin" and binary_arg and not no_sign:
    codesign_helper = root_dir / "scripts" / "codesign-owo.sh"
    # Allow user-launched terminal commands (e.g. osascript) to request standard macOS
    # Automation TCC consent under Hardened Runtime instead of failing silently with -1743.
    entitlements_data = {
        "com.apple.security.automation.apple-events": True,
    }
    ent_fd, ent_tmp = tempfile.mkstemp(prefix="owo-entitlements-", suffix=".plist")
    ent_path = Path(ent_tmp)
    try:
        os.chmod(ent_path, 0o600)
        with os.fdopen(ent_fd, "wb") as fh:
            plistlib.dump(entitlements_data, fh, fmt=plistlib.FMT_XML, sort_keys=True)
        if shutil.which("plutil"):
            subprocess.run(["plutil", "-lint", str(ent_path)], check=True, stdout=subprocess.DEVNULL)
        # Sign strictly inside-out (TN3127): nested OwO Pty.app first, then outer OwO Mux.app.
        if resolved_ptyd_src is not None and ptyd_app_dir is not None:
            subprocess.run(
                [
                    "bash",
                    str(codesign_helper),
                    "--identifier",
                    PTY_HELPER_BUNDLE_ID,
                    "--entitlements",
                    str(ent_path),
                    "--",
                    str(ptyd_app_dir),
                ],
                check=True,
            )
        subprocess.run(
            [
                "bash",
                str(codesign_helper),
                "--identifier",
                bundle_id,
                "--entitlements",
                str(ent_path),
                "--",
                str(app_dir),
            ],
            check=True,
        )
    finally:
        ent_path.unlink(missing_ok=True)
    signed = True

print(
    f"ok: validated {bundle_name} ({bundle_id} v{version} ({bundle_version}), exec={bundle_exec_rel}, "
    f"ptyd_helper={bundle_ptyd_helper}, fonts={len(copied_fonts)}, signed={signed}, mode={mode})"
)
PY
