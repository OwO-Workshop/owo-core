"""Bundle layout, Zone entitlement, DR, and ADR-0002 verification."""

from __future__ import annotations

import json
import os
import plistlib
import re
import stat
import subprocess
import sys
from pathlib import Path
from typing import Optional

from owo_packaging.dr import dr_contains_identifier, extract_dr_ou_unique, missing_unified_dr_token
from owo_packaging.errors import fail
from owo_packaging.registry import Product, zone_for_path

COMMON_FORBIDDEN = {
    "com.apple.security.network.server",
    "com.apple.security.cs.allow-jit",
    "com.apple.security.cs.allow-unsigned-executable-memory",
    "com.apple.security.cs.disable-executable-page-protection",
    "com.apple.security.cs.disable-library-validation",
    "com.apple.security.get-task-allow",
    "com.apple.security.files.all",
    "com.apple.security.temporary-exception.files.absolute-path.read-write",
    "com.apple.security.temporary-exception.sbpl",
    "com.apple.security.temporary-exception.files.absolute-path.read-only",
    "com.apple.security.temporary-exception.mach-lookup.global-name",
}

SYSX_ALLOWLIST = {
    "com.apple.security.app-sandbox",
    "com.apple.security.application-groups",
    "com.apple.security.device.camera",
    "com.apple.application-identifier",
    "com.apple.developer.team-identifier",
    "com.apple.security.cs.hardened-runtime",
}

# Build the ADR-0002 regex without writing forbidden path literals into this file.
ADR_FORBIDDEN = re.compile("(/" + "Users/|/" + "Volumes/|/" + "opt/homebrew)")


def _is_enabled(val: object) -> bool:
    if isinstance(val, bool):
        return val
    if isinstance(val, (list, dict, str)):
        return len(val) > 0
    return bool(val)


def lint_entitlements_dict(entitlements: dict, zone: str, label: str) -> None:
    """Fail closed when entitlements violate the zone policy."""
    if not isinstance(entitlements, dict):
        fail(
            f"invalid entitlements root type on '{label}'",
            "entitlements root must be a plist <dict>.",
            "replace the entitlements file with a top-level <dict>.",
        )

    def has_unexpanded(val: object) -> bool:
        if isinstance(val, str):
            return "$(" in val
        if isinstance(val, list):
            return any(has_unexpanded(item) for item in val)
        if isinstance(val, dict):
            return any(has_unexpanded(v) for v in val.values())
        return False

    unexpanded = sorted(k for k, v in entitlements.items() if has_unexpanded(v))
    if unexpanded:
        fail(
            f"unexpanded Xcode build variable in entitlements on '{label}'",
            f"literal '$(' detected in entitlement key(s): {', '.join(unexpanded)}",
            "resolve build variables via Xcode/provisioning profile or preserve merged entitlements before re-signing.",
        )

    if zone == "B1_SYSX":
        if entitlements.get("com.apple.security.app-sandbox") is not True:
            fail(
                f"missing required App Sandbox entitlement on Zone {zone} artifact '{label}'",
                "B1_SYSX system extensions require com.apple.security.app-sandbox == True.",
                "enable com.apple.security.app-sandbox in the .systemextension entitlements and re-sign.",
            )
        disallowed = sorted(k for k in entitlements if k not in SYSX_ALLOWLIST)
        if disallowed:
            fail(
                f"non-allowlisted macOS entitlement(s) on Zone {zone} artifact '{label}'",
                f"detected keys outside B1_SYSX allowlist: {', '.join(disallowed)}",
                "restrict the .systemextension entitlements strictly to the B1_SYSX allowlist and re-sign.",
            )
        return

    if zone == "B1_MACROS_HOST":
        if entitlements.get("com.apple.security.device.audio-input") is not True:
            fail(
                f"missing required audio-input entitlement on Zone {zone} artifact '{label}'",
                "OwO Macros.app requires com.apple.security.device.audio-input == True under Hardened Runtime.",
                "preserve or apply Packaging/OwOMacros.entitlements when signing OwO Macros.app.",
            )

    if zone == "B1_SPEAK_HOST":
        forbidden = COMMON_FORBIDDEN | {"com.apple.security.network.client"}
    elif zone == "B2":
        forbidden = COMMON_FORBIDDEN | {"com.apple.developer.system-extension.install"}
    else:
        forbidden = COMMON_FORBIDDEN | {
            "com.apple.security.network.client",
            "com.apple.developer.system-extension.install",
        }

    violations = sorted(
        k
        for k, v in entitlements.items()
        if (k in forbidden or k.startswith("com.apple.security.temporary-exception."))
        and _is_enabled(v)
    )
    if violations:
        fail(
            f"forbidden macOS entitlement(s) on Zone {zone} artifact '{label}'",
            f"detected disallowed entitlement keys: {', '.join(violations)}",
            "remove all network, JIT, debug, and unrestricted-FS entitlements and re-sign.",
        )


def lint_entitlements_file(path: Path, zone: str) -> None:
    """Lint one entitlements plist file."""
    try:
        data = plistlib.loads(path.read_bytes())
    except Exception as exc:  # noqa: BLE001
        fail(
            f"malformed entitlements plist on '{path}'",
            f"XML plist parse failed: {exc}",
            "repair the XML syntax of the entitlements plist.",
        )
        raise AssertionError("unreachable")
    lint_entitlements_dict(data, zone, str(path))


def scan_adr0002(root: Path) -> None:
    """Fail closed when a tree contains personal or machine-specific paths."""
    for dirpath, dirnames, filenames in os.walk(root, followlinks=False):
        for name in list(dirnames) + list(filenames):
            path = Path(dirpath) / name
            if path.suffix.lower() in {".ttf", ".png", ".icns", ".jar", ".stl"}:
                continue
            if path.is_symlink() or not path.is_file():
                continue
            try:
                text = path.read_text(encoding="utf-8")
            except (OSError, UnicodeDecodeError):
                continue
            if ADR_FORBIDDEN.search(text):
                fail(
                    f"ADR-0002 violation in '{path}'",
                    "personal or machine-specific path found.",
                    "remove /Users, /Volumes, and Homebrew prefix literals from tracked or generated files.",
                )


def verify_bundle_layout(
    app_dir: Path,
    item: Product,
    version: str,
    bundle_version: str,
) -> None:
    """Validate Info.plist, manifest, permissions, icons, and nested children."""
    plist_path = app_dir / "Contents" / "Info.plist"
    if not plist_path.is_file():
        fail(
            f"missing Info.plist in {app_dir}",
            "the assembled bundle has no Contents/Info.plist.",
            "re-run packaging.",
        )
    with plist_path.open("rb") as fh:
        loaded = plistlib.load(fh)
    if loaded.get("CFBundleIdentifier") != item.identifier:
        fail(
            f"expected CFBundleIdentifier={item.identifier}, got {loaded.get('CFBundleIdentifier')!r}",
            "the assembled Info.plist identifier drifted from the packaging registry.",
            "update the registry and Info.plist together.",
        )
    if loaded.get("CFBundleExecutable") != item.executable:
        fail(
            "Info.plist CFBundleExecutable mismatch",
            f"got {loaded.get('CFBundleExecutable')!r}.",
            f"stamp CFBundleExecutable={item.executable}.",
        )
    if loaded.get("CFBundleShortVersionString") != version:
        fail(
            "CFBundleShortVersionString mismatch",
            f"got {loaded.get('CFBundleShortVersionString')!r}, expected {version!r}.",
            "re-run packaging with the intended --version.",
        )
    if loaded.get("CFBundleVersion") != bundle_version:
        fail(
            "CFBundleVersion mismatch",
            f"got {loaded.get('CFBundleVersion')!r}, expected {bundle_version!r}.",
            "re-run packaging with the intended --bundle-version.",
        )
    for key in item.required_true_keys:
        if loaded.get(key) is not True:
            fail(
                f"expected {key}=true, got {loaded.get(key)!r}",
                f"{item.bundle_name} Info.plist is missing a required boolean key.",
                f"set {key} to true in the product Info.plist.",
            )
    for key in item.usage_keys:
        desc = loaded.get(key)
        if not isinstance(desc, str) or not desc.strip():
            fail(
                f"missing or empty {key} in {item.bundle_name} Info.plist",
                "macOS TCC requires a non-empty usage description.",
                f"add {key} to the product Info.plist.",
            )
    if item.icon_rel:
        icon = app_dir / "Contents" / "Resources" / "AppIcon.icns"
        if not icon.is_file() or icon.is_symlink() or icon.stat().st_size == 0 or icon.read_bytes()[:4] != b"icns":
            fail(
                f"bundled icon missing or invalid at {icon}",
                "AppIcon.icns must be a non-empty icns file.",
                "restore the product AppIcon.icns.",
            )
    macos = app_dir / "Contents" / "MacOS"
    dest_bin = macos / item.executable
    if list(macos.iterdir()) != [dest_bin]:
        fail(
            f"{item.bundle_name} Contents/MacOS must contain only {item.executable}",
            f"found: {list(macos.iterdir())}",
            "remove extra files from Contents/MacOS.",
        )
    if (app_dir / "Contents" / "Frameworks").exists() and item.product_id != "speak":
        fail(
            f"{item.bundle_name} must not bundle Contents/Frameworks dylibs",
            "unexpected Frameworks directory.",
            "remove bundled dylibs.",
        )
    manifest_path = app_dir / "Contents" / "Resources" / "owo-component.json"
    if not manifest_path.is_file():
        fail(
            f"missing bundle owo-component.json in {item.bundle_name}",
            "Contents/Resources/owo-component.json is absent.",
            "re-run packaging.",
        )
    loaded_manifest = json.loads(manifest_path.read_text(encoding="utf-8"))
    if loaded_manifest.get("schema_version") != 2 or loaded_manifest.get("service_id") != item.service_id:
        fail(
            f"invalid bundled manifest in {item.bundle_name}",
            "schema_version/service_id mismatch.",
            "re-run packaging from the canonical product manifest.",
        )
    if sys.platform == "darwin" and shutil_which_plutil():
        subprocess.run(["plutil", "-lint", str(plist_path)], check=True, stdout=subprocess.DEVNULL)

    expected_exec = {dest_bin}
    for child in item.children:
        child_path = app_dir / child.relative_path
        if item.product_id == "mux" and not child_path.exists():
            continue
        if not child_path.exists():
            fail(
                f"missing nested child {child.relative_path} in {item.bundle_name}",
                "inside-out packaging requires the nested helper/XPC/SystemExtension.",
                "re-run packaging with the nested binary present.",
            )
        child_bin = child_path / "Contents" / "MacOS" / child.executable
        expected_exec.add(child_bin)

    for dirpath, dirnames, filenames in os.walk(app_dir, followlinks=False):
        dp = Path(dirpath)
        for entry in [dp, *(dp / d for d in dirnames), *(dp / f for f in filenames)]:
            lst = entry.lstat()
            if stat.S_ISLNK(lst.st_mode):
                fail(
                    f"symlink found in bundle: {entry}",
                    "bundle trees must contain zero symlinks.",
                    "replace the symlink with a real file or directory.",
                )
            perm = stat.S_IMODE(lst.st_mode)
            if (perm & 0o022) != 0:
                fail(
                    f"group/world writable entry in bundle: {entry} ({oct(perm)})",
                    "bundle entries must not be group- or world-writable.",
                    "chmod 0755 directories/executables and 0644 data files.",
                )
            if stat.S_ISDIR(lst.st_mode) and perm != 0o755:
                fail(
                    f"bundle directory mode must be 0755: {entry} ({oct(perm)})",
                    "directory mode drifted.",
                    "chmod 0755 the bundle directories.",
                )
            if stat.S_ISREG(lst.st_mode):
                expected_mode = 0o755 if entry in expected_exec else 0o644
                if perm != expected_mode:
                    fail(
                        f"bundle file mode mismatch: {entry} ({oct(perm)} != {oct(expected_mode)})",
                        "file mode drifted from 0755/0644.",
                        "re-run packaging to normalize permissions.",
                    )


def shutil_which_plutil() -> bool:
    from shutil import which

    return which("plutil") is not None


def verify_dr_text(dr_out: str, identifier: str, team_id: str) -> None:
    """Fail closed on spoofed or incomplete Designated Requirements."""
    if not dr_contains_identifier(dr_out, identifier):
        fail(
            f"Designated Requirement missing canonical identifier '{identifier}'",
            dr_out,
            "re-sign with the canonical --identifier.",
        )
    missing = missing_unified_dr_token(dr_out, team_id)
    if missing:
        fail(
            f"Designated Requirement missing unified Dev <-> Prod token '{missing}'",
            dr_out,
            "re-sign with a valid Apple Team ID and unified DR OIDs.",
        )
    ou = extract_dr_ou_unique(dr_out)
    if ou != team_id:
        fail(
            "Designated Requirement subject.OU mismatch",
            f"parsed subject.OU={ou or 'none'} expected {team_id}.",
            "remove comment/quote spoofing and re-sign with the owning Team ID.",
        )


def lint_signed_artifact(path: Path, identifier: str = "") -> None:
    """Inspect a signed artifact's entitlements against its zone."""
    zone = zone_for_path(path, identifier)
    proc = subprocess.run(
        ["codesign", "-d", "--entitlements", "-", "--xml", "--", str(path)],
        capture_output=True,
    )
    raw = proc.stdout or b""
    if not raw.strip():
        entitlements = {}
    else:
        entitlements = plistlib.loads(raw)
    if zone in ("B1_SYSX", "B1_MACROS_HOST") or entitlements:
        lint_entitlements_dict(entitlements, zone, str(path))
