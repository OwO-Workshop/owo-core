"""Assemble OwO .app bundles from the declarative product registry."""

from __future__ import annotations

import copy
import json
import os
import plistlib
import shutil
import stat
import struct
import subprocess
import sys
import tempfile
import zipfile
from dataclasses import dataclass
from pathlib import Path
from typing import Iterable, Optional, Set

from owo_packaging.codesign import (
    CodesignAdapter,
    SignOptions,
    preflight_sign,
    sign_app_inside_out,
    sign_target,
)
from owo_packaging.errors import fail
from owo_packaging.registry import WORKSPACE_ROOT, Product, product
from owo_packaging.verify import lint_entitlements_dict, verify_bundle_layout

USAGE_MUX = {
    "NSAppleEventsUsageDescription": (
        "OwO Mux sends Apple Events when you automate macOS apps from workspace actions or terminal sessions."
    ),
    "NSDesktopFolderUsageDescription": (
        "OwO Mux accesses files in Desktop when you drag and drop them into a terminal session or open workspace folders."
    ),
    "NSDocumentsFolderUsageDescription": (
        "OwO Mux accesses files in Documents when you drag and drop them into a terminal session or open workspace folders."
    ),
    "NSDownloadsFolderUsageDescription": (
        "OwO Mux accesses files in Downloads when you drag and drop them into a terminal session or open workspace folders."
    ),
}

USAGE_PTY = {
    "NSAppleEventsUsageDescription": (
        "OwO PTY Host sends Apple Events when terminal sessions or user-launched CLI tools automate macOS apps."
    ),
    "NSDesktopFolderUsageDescription": (
        "OwO PTY Host accesses files in Desktop when terminal sessions or CLI tools open files there."
    ),
    "NSDocumentsFolderUsageDescription": (
        "OwO PTY Host accesses files in Documents when terminal sessions or CLI tools open workspace folders there."
    ),
    "NSDownloadsFolderUsageDescription": (
        "OwO PTY Host accesses files in Downloads when terminal sessions or CLI tools access files there."
    ),
}


@dataclass
class PackageRequest:
    """One assemble/package invocation."""

    product_id: str
    mode: str = "package"
    out_dir: Optional[Path] = None
    binary: Optional[Path] = None
    ptyd_binary: Optional[Path] = None
    xpc_binary: Optional[Path] = None
    plugin_jar: Optional[Path] = None
    version: str = ""
    bundle_version: str = ""
    sign: Optional[bool] = None
    allow_adhoc: bool = False
    identity: str = ""
    team_id: str = ""
    timestamp_mode: str = "auto"
    dry_run_sign: bool = False
    print_signing_plan: bool = False
    auto_build: bool = False


def _valid_version(value: str, label: str) -> str:
    if not isinstance(value, str) or not value.strip() or any(ch.isspace() for ch in value):
        fail(
            f"invalid {label} string: {value!r}",
            f"{label} must be a non-empty string without whitespace.",
            f"pass --{label.replace('_', '-')} with a value such as 2.0.0.",
            2,
        )
    return value


def _load_manifest(path: Path, service_id: str) -> dict:
    if not path.is_file():
        fail(
            f"missing manifest: {path}",
            "the product owo-component.json is absent.",
            "restore the product manifest before packaging.",
        )
    with path.open("r", encoding="utf-8") as fh:
        manifest = json.load(fh)
    if manifest.get("schema_version") != 2 or manifest.get("service_id") != service_id:
        fail(
            f"invalid {service_id} manifest: {path}",
            "schema_version must be 2 and service_id must match the packaging registry.",
            "repair the product owo-component.json so it matches the packaging registry.",
        )
    return manifest


def _assert_registry_matches_manifest(item: Product, manifest: dict) -> None:
    bundle_name = manifest.get("bundle_name") or (manifest.get("launch") or {}).get("bundle_name")
    if bundle_name and bundle_name != item.bundle_name:
        fail(
            f"manifest/product drift for {item.product_id}",
            f"manifest bundle_name {bundle_name!r} does not match registry {item.bundle_name!r}.",
            "update the packaging registry and owo-component.json together.",
        )
    label = (manifest.get("launch") or {}).get("label")
    if label and label != item.identifier and item.product_id != "buddy":
        fail(
            f"manifest/product drift for {item.product_id}",
            f"manifest launch.label {label!r} does not match registry identifier {item.identifier!r}.",
            "update the packaging registry and owo-component.json together.",
        )
    if "associated_bundle_identifiers" in item.extra_manifest_checks:
        assoc = (manifest.get("launch") or {}).get("associated_bundle_identifiers")
        if assoc != [item.identifier]:
            fail(
                f"launch.associated_bundle_identifiers must be {[item.identifier]!r}",
                f"got {assoc!r}.",
                "restore the canonical associated_bundle_identifiers list.",
            )
    if "on_demand" in item.extra_manifest_checks:
        if (manifest.get("launch") or {}).get("on_demand") is not True:
            fail(
                "launch.on_demand must be true",
                f"got {(manifest.get('launch') or {}).get('on_demand')!r}.",
                "restore on_demand=true in the OSRS manifest.",
            )
    if "run_at_load" in item.extra_manifest_checks:
        if (manifest.get("launch") or {}).get("run_at_load") is not False:
            fail(
                "launch.run_at_load must be false",
                f"got {(manifest.get('launch') or {}).get('run_at_load')!r}.",
                "restore run_at_load=false in the OSRS manifest.",
            )


def _copy_icon(src: Path, dest: Path) -> None:
    if not src.is_file() or src.is_symlink() or src.stat().st_size == 0:
        fail(
            f"missing or empty app icon: {src}",
            "the product AppIcon.icns is absent, empty, or a symlink.",
            "restore the product AppIcon.icns before packaging.",
        )
    shutil.copy2(src, dest)


def _write_stub_or_copy(dest: Path, src: Optional[Path], exec_name: str, sign: bool) -> bool:
    if src is not None:
        if src.is_symlink() or not src.is_file():
            fail(
                f"binary not found: {src}",
                "the --binary path is missing, not a file, or a symlink.",
                "pass a real executable path.",
            )
        shutil.copyfile(src, dest)
        return True
    if sys.platform == "darwin" and sign and Path("/usr/bin/true").is_file():
        shutil.copyfile("/usr/bin/true", dest)
        return True
    dest.write_text(f'#!/bin/sh\nexec {exec_name} "$@"\n', encoding="utf-8")
    return False


def _rewrite_manifest(manifest: dict, item: Product, version: str) -> dict:
    bundle_manifest = copy.deepcopy(manifest)
    bundle_manifest["version"] = version
    bundle_exec_rel = f"Contents/MacOS/{item.executable}"
    if item.rewrite_bundle_executable_rel or item.product_id in ("buddy", "mux"):
        orig_exec = manifest.get("executable_rel") or (manifest.get("launch") or {}).get("bin_rel")
        bundle_manifest["bundle_name"] = item.bundle_name
        bundle_manifest["executable_rel"] = bundle_exec_rel
        launch = bundle_manifest.setdefault("launch", {})
        if isinstance(launch, dict):
            launch["bundle_name"] = item.bundle_name
            launch["bin_rel"] = bundle_exec_rel
        doctor = bundle_manifest.get("doctor")
        if isinstance(doctor, dict) and isinstance(orig_exec, str):
            checks = doctor.get("checks")
            if isinstance(checks, list):
                for chk in checks:
                    if isinstance(chk, dict) and chk.get("target_rel") == orig_exec:
                        chk["target_rel"] = bundle_exec_rel
                        hint = chk.get("fix_hint")
                        if isinstance(hint, str) and orig_exec in hint:
                            chk["fix_hint"] = hint.replace(orig_exec, bundle_exec_rel)
    return bundle_manifest


def _generated_plist(item: Product, version: str, bundle_version: str) -> dict:
    data = {
        "CFBundleDevelopmentRegion": "en",
        "CFBundleDisplayName": item.display_name,
        "CFBundleExecutable": item.executable,
        "CFBundleIdentifier": item.identifier,
        "CFBundleInfoDictionaryVersion": "6.0",
        "CFBundleName": item.display_name,
        "CFBundlePackageType": "APPL",
        "CFBundleShortVersionString": version,
        "CFBundleVersion": bundle_version,
        "LSMinimumSystemVersion": "15.0",
    }
    if item.icon_rel:
        data["CFBundleIconFile"] = "AppIcon"
    if item.lsuielement:
        data["LSUIElement"] = True
    if item.high_resolution:
        data["NSHighResolutionCapable"] = True
    if item.product_id == "mux":
        data.update(USAGE_MUX)
    return data


def _normalize_permissions(root: Path, executables: Set[Path]) -> None:
    exec_resolved = {path.resolve() for path in executables}
    for dirpath, dirnames, filenames in os.walk(root, followlinks=False):
        dp = Path(dirpath)
        if dp.is_symlink():
            fail(
                f"symlink disallowed in bundle: {dp}",
                "bundle trees must contain zero symlinks.",
                "replace the symlink with a real file or directory.",
            )
        os.chmod(dp, 0o755)
        for dname in dirnames:
            sub = dp / dname
            if sub.is_symlink():
                fail(
                    f"symlink disallowed in bundle: {sub}",
                    "bundle trees must contain zero symlinks.",
                    "replace the symlink with a real directory.",
                )
            os.chmod(sub, 0o755)
        for fname in filenames:
            fp = dp / fname
            if fp.is_symlink():
                fail(
                    f"symlink disallowed in bundle: {fp}",
                    "bundle trees must contain zero symlinks.",
                    "replace the symlink with a real file.",
                )
            os.chmod(fp, 0o755 if fp.resolve() in exec_resolved else 0o644)


def _verify_macho_system_linkage(target_bin: Path) -> None:
    if sys.platform != "darwin" or not shutil.which("otool"):
        return
    otool_out = subprocess.check_output(["otool", "-L", str(target_bin)], text=True)
    deps = [
        line.strip().split(" (", 1)[0]
        for line in otool_out.splitlines()
        if line.startswith("\t")
    ]
    if not deps:
        fail(
            f"expected Mach-O executable with system dylib dependencies at {target_bin}",
            otool_out,
            "package a real Mach-O binary or omit --binary in --check stub mode.",
        )
    for dep in deps:
        for forbidden in ("libc++", "libstdc++", "libghostty-vt.dylib"):
            if forbidden in dep:
                fail(
                    f"forbidden dynamic linkage '{forbidden}' in {target_bin}: {dep}",
                    otool_out,
                    "link only /usr/lib and /System/Library/Frameworks.",
                )
        if not (dep.startswith("/usr/lib/") or dep.startswith("/System/Library/Frameworks/")):
            fail(
                f"non-system dynamic library dependency in {target_bin}: {dep}",
                otool_out,
                "link only /usr/lib and /System/Library/Frameworks.",
            )


def _validate_plugin_jar(jar_path: Path) -> None:
    jar_size = jar_path.stat().st_size
    if jar_size == 0 or jar_size >= 51200:
        fail(
            f"bundled owo-osrs-bridge.jar size {jar_size} bytes outside expected 1..51199 byte range",
            "the bridge JAR is empty or unexpectedly large.",
            "rebuild the unshaded Java 11 owo-osrs-bridge.jar.",
        )
    try:
        zf = zipfile.ZipFile(jar_path, "r")
    except zipfile.BadZipFile as exc:
        fail(
            "bundled owo-osrs-bridge.jar is not a valid ZIP/JAR",
            str(exc),
            "rebuild the RuneLite bridge JAR.",
        )
        raise AssertionError("unreachable")
    with zf:
        names = zf.namelist()
        if "dev/owo/osrs/OwoOsrsBridgePlugin.class" not in names:
            fail(
                "bundled owo-osrs-bridge.jar missing OwoOsrsBridgePlugin.class",
                "the required plugin class is absent.",
                "rebuild the RuneLite bridge JAR.",
            )
        class_count = 0
        for entry in names:
            if entry.startswith(("net/runelite/", "com/google/gson/", "org/slf4j/")):
                fail(
                    f"bundled owo-osrs-bridge.jar must not shade RuneLite/Gson/SLF4J class: {entry}",
                    "shaded third-party classes were found in the bridge JAR.",
                    "rebuild an unshaded Java 11 owo-osrs-bridge.jar.",
                )
            if entry.endswith(".class"):
                class_count += 1
                data = zf.read(entry)
                if len(data) < 8 or data[:4] != b"\xca\xfe\xba\xbe":
                    fail(
                        f"invalid class file magic in {entry}",
                        "the JAR entry is not a Java class file.",
                        "rebuild the RuneLite bridge JAR.",
                    )
                _minor, major = struct.unpack(">HH", data[4:8])
                if major != 55:
                    fail(
                        f"{entry} compiled with classfile major version {major}, expected 55 (Java 11)",
                        "the bridge JAR is not Java 11 bytecode.",
                        "compile the plugin with --release 11.",
                    )
        if class_count == 0:
            fail(
                "bundled owo-osrs-bridge.jar contains no compiled classes",
                "the JAR has no .class entries.",
                "rebuild the RuneLite bridge JAR.",
            )


def _resolve_build_commit(root: Path) -> str:
    override = os.environ.get("OWO_BUILD_COMMIT", "").strip()
    if override:
        return override
    sha_proc = subprocess.run(
        ["git", "-C", str(root), "rev-parse", "--short", "HEAD"],
        capture_output=True,
        text=True,
    )
    sha = (sha_proc.stdout or "").strip()
    if not sha:
        return "unknown"
    dirty = subprocess.run(
        ["git", "-C", str(root), "status", "--porcelain"],
        capture_output=True,
        text=True,
    )
    if (dirty.stdout or "").strip():
        return f"{sha}-dirty"
    return sha


def _assemble_pty_helper(
    app_dir: Path,
    icon_src: Path,
    version: str,
    bundle_version: str,
    ptyd_src: Optional[Path],
    sign: bool,
) -> Path:
    helper = app_dir / "Contents" / "Helpers" / "OwO Pty.app"
    macos = helper / "Contents" / "MacOS"
    resources = helper / "Contents" / "Resources"
    macos.mkdir(parents=True, exist_ok=True)
    resources.mkdir(parents=True, exist_ok=True)
    plist = {
        "CFBundleDevelopmentRegion": "en",
        "CFBundleDisplayName": "OwO PTY Host",
        "CFBundleExecutable": "owo-ptyd",
        "CFBundleIconFile": "AppIcon",
        "CFBundleIdentifier": "dev.owo.ptyd",
        "CFBundleInfoDictionaryVersion": "6.0",
        "CFBundleName": "OwO PTY Host",
        "CFBundlePackageType": "APPL",
        "CFBundleShortVersionString": version,
        "CFBundleVersion": bundle_version,
        "LSMinimumSystemVersion": "15.0",
        "LSUIElement": True,
    }
    plist.update(USAGE_PTY)
    with (helper / "Contents" / "Info.plist").open("wb") as fh:
        plistlib.dump(plist, fh, fmt=plistlib.FMT_XML, sort_keys=True)
    dest_bin = macos / "owo-ptyd"
    _write_stub_or_copy(dest_bin, ptyd_src, "owo-ptyd", sign)
    _copy_icon(icon_src, resources / "AppIcon.icns")
    return dest_bin


def _entitlements_for_product(item: Product, root: Path) -> str:
    if item.apple_events_entitlement:
        return ""
    if item.entitlements_rel:
        return str(root / item.entitlements_rel)
    return ""


def _print_signing_plan(
    request: PackageRequest,
    item: Product,
    adapter: CodesignAdapter,
    root: Path,
    out_dir: Path,
) -> Path:
    """Print the codesign dry-run plan without assembling or wiping a bundle."""
    app_dir = out_dir / item.bundle_name
    entitlements_path = _entitlements_for_product(item, root)
    tmp_ent = None
    try:
        if item.apple_events_entitlement:
            fd, tmp_name = tempfile.mkstemp(prefix="owo-entitlements-", suffix=".plist")
            tmp_ent = Path(tmp_name)
            with os.fdopen(fd, "wb") as fh:
                plistlib.dump(
                    {"com.apple.security.automation.apple-events": True},
                    fh,
                    fmt=plistlib.FMT_XML,
                    sort_keys=True,
                )
            entitlements_path = str(tmp_ent)
        options = SignOptions(
            identifier=item.identifier,
            identity=request.identity,
            team_id=request.team_id,
            entitlements=entitlements_path,
            timestamp_mode=request.timestamp_mode,
            allow_adhoc=request.allow_adhoc,
            dry_run=True,
        )
        sign_target(adapter, app_dir, options)
        return app_dir
    finally:
        if tmp_ent is not None:
            tmp_ent.unlink(missing_ok=True)


def _strip_bundle_xattrs(app_dir: Path) -> None:
    if sys.platform != "darwin" or not shutil.which("xattr"):
        return
    proc = subprocess.run(
        ["xattr", "-crs", str(app_dir)],
        capture_output=True,
        text=True,
    )
    if proc.returncode != 0:
        fail(
            f"failed to strip extended attributes on '{app_dir}'",
            "xattr -crs exited non-zero.",
            f"verify write permissions on '{app_dir}' and retry.",
        )


def _maybe_build_swift_defaults(request: PackageRequest, root: Path) -> None:
    """Rebuild Frame/Speak release binaries when the legacy packager used product defaults."""
    if not request.auto_build or request.mode != "package":
        return
    if request.dry_run_sign or request.print_signing_plan:
        return
    if request.product_id not in ("frame", "speak"):
        return
    product_root = root / "swift" / f"owo-{request.product_id}"
    needed = []
    if request.binary is None or not os.access(request.binary, os.X_OK):
        needed.append("owo-frame" if request.product_id == "frame" else "owo-speak")
    if request.product_id == "speak" and (
        request.xpc_binary is None or not os.access(request.xpc_binary, os.X_OK)
    ):
        needed.append("owo-core-xpc")
    for name in needed:
        proc = subprocess.run(
            ["swift", "build", "-c", "release", "--product", name],
            cwd=str(product_root),
        )
        if proc.returncode != 0:
            fail(
                f"swift build failed for {name}",
                f"swift build -c release --product {name} exited {proc.returncode}.",
                f"build {name} in {product_root} and re-run packaging.",
            )


def assemble_product(
    request: PackageRequest,
    adapter: Optional[CodesignAdapter] = None,
    root: Path = WORKSPACE_ROOT,
) -> Path:
    """Assemble one product .app, optionally signing it inside-out."""
    item = product(request.product_id)
    adapter = adapter or CodesignAdapter()
    tmp_dir = None
    try:
        if request.mode == "check":
            tmp_dir = Path(tempfile.mkdtemp(prefix=f"owo-{item.product_id}-app-check."))
            out_dir = tmp_dir
            sign = False if request.sign is None else request.sign
            if request.sign is None:
                sign = False
        else:
            if request.out_dir is None:
                fail(
                    "pass --check or --out <dir>",
                    "package mode requires an output directory.",
                    "re-run with --check or --out <dir>.",
                    2,
                )
            out_dir = request.out_dir
            if request.sign is None:
                sign = item.default_sign
            else:
                sign = request.sign
        if request.dry_run_sign or request.print_signing_plan:
            sign = True

        if request.dry_run_sign or request.print_signing_plan:
            return _print_signing_plan(request, item, adapter, root, out_dir)

        manifest = _load_manifest(root / item.manifest_rel, item.service_id)
        _assert_registry_matches_manifest(item, manifest)
        version = _valid_version(request.version or manifest.get("version") or "2.0.0", "version")
        bundle_version = _valid_version(request.bundle_version or version, "bundle-version")

        app_dir = out_dir / item.bundle_name
        if sign and sys.platform == "darwin":
            preflight_options = SignOptions(
                identifier=item.identifier,
                identity=request.identity,
                team_id=request.team_id,
                entitlements=_entitlements_for_product(item, root),
                timestamp_mode=request.timestamp_mode,
                allow_adhoc=request.allow_adhoc,
                dry_run=True,
            )
            preflight_sign(adapter, app_dir, preflight_options)
        _maybe_build_swift_defaults(request, root)
        if app_dir.exists():
            shutil.rmtree(app_dir)
        macos_dir = app_dir / "Contents" / "MacOS"
        resources_dir = app_dir / "Contents" / "Resources"
        macos_dir.mkdir(parents=True, exist_ok=True)
        resources_dir.mkdir(parents=True, exist_ok=True)

        if item.generated_plist:
            plist_data = _generated_plist(item, version, bundle_version)
        else:
            template = root / (item.plist_template_rel or "")
            if not template.is_file():
                fail(
                    f"missing Info.plist template: {template}",
                    "the product packaging Info.plist is absent.",
                    "restore the product Packaging/Info.plist.",
                )
            with template.open("rb") as fh:
                plist_data = plistlib.load(fh)
            plist_data["CFBundleShortVersionString"] = version
            plist_data["CFBundleVersion"] = bundle_version
        if item.stamp_build_commit:
            plist_data["OwoBuildCommit"] = _resolve_build_commit(root / "swift" / "owo-speak")
        plist_path = app_dir / "Contents" / "Info.plist"
        with plist_path.open("wb") as fh:
            plistlib.dump(plist_data, fh, fmt=plistlib.FMT_XML, sort_keys=True)

        dest_bin = macos_dir / item.executable
        using_real = _write_stub_or_copy(dest_bin, request.binary, item.executable, sign)
        executables = {dest_bin}

        if item.icon_rel:
            _copy_icon(root / item.icon_rel, resources_dir / "AppIcon.icns")

        bundle_manifest = _rewrite_manifest(manifest, item, version)
        (resources_dir / "owo-component.json").write_text(
            json.dumps(bundle_manifest, indent=2) + "\n", encoding="utf-8"
        )

        if item.copy_fonts:
            fonts_src = root / "spec" / "fonts"
            if fonts_src.is_dir():
                font_entries = sorted(
                    p
                    for p in fonts_src.iterdir()
                    if not p.name.startswith(".") and not p.is_symlink() and p.is_file()
                )
                if font_entries:
                    fonts_dest = resources_dir / "fonts"
                    fonts_dest.mkdir(parents=True, exist_ok=True)
                    for src_font in font_entries:
                        shutil.copy2(src_font, fonts_dest / src_font.name)

        ptyd_helper = False
        ptyd_dest = None
        resolved_ptyd = None
        if item.product_id == "mux":
            if request.ptyd_binary is not None:
                resolved_ptyd = request.ptyd_binary
            elif request.binary is not None:
                sibling = request.binary.parent / "owo-ptyd"
                if sibling.is_file() and not sibling.is_symlink() and os.access(sibling, os.X_OK):
                    resolved_ptyd = sibling
            ptyd_helper = (resolved_ptyd is not None) or (request.mode == "check")
            if ptyd_helper:
                ptyd_dest = _assemble_pty_helper(
                    app_dir,
                    root / item.icon_rel,
                    version,
                    bundle_version,
                    resolved_ptyd,
                    sign,
                )
                executables.add(ptyd_dest)

        if item.product_id == "speak":
            xpc_dir = app_dir / "Contents" / "XPCServices" / "dev.owo-workshop.owo-core-xpc.xpc"
            xpc_macos = xpc_dir / "Contents" / "MacOS"
            xpc_macos.mkdir(parents=True, exist_ok=True)
            xpc_template = root / "swift/owo-speak/Packaging/XPC-Info.plist"
            with xpc_template.open("rb") as fh:
                xpc_plist = plistlib.load(fh)
            xpc_plist["CFBundleShortVersionString"] = version
            xpc_plist["CFBundleVersion"] = bundle_version
            with (xpc_dir / "Contents" / "Info.plist").open("wb") as fh:
                plistlib.dump(xpc_plist, fh, fmt=plistlib.FMT_XML, sort_keys=True)
            xpc_bin = xpc_macos / "owo-core-xpc"
            _write_stub_or_copy(xpc_bin, request.xpc_binary, "owo-core-xpc", sign)
            executables.add(xpc_bin)

        if item.plugin_jar and request.plugin_jar is not None:
            src_jar = request.plugin_jar
            if src_jar.is_symlink() or not src_jar.is_file():
                fail(
                    f"--plugin-jar must be a regular non-symlink file: {src_jar}",
                    "the plugin JAR path is missing or a symlink.",
                    "pass a real owo-osrs-bridge.jar.",
                )
            dest_jar = resources_dir / "owo-osrs-bridge.jar"
            shutil.copyfile(src_jar, dest_jar)
            _validate_plugin_jar(dest_jar)

        _normalize_permissions(app_dir, executables)
        _strip_bundle_xattrs(app_dir)
        verify_bundle_layout(app_dir, item, version, bundle_version)

        if item.macho_system_linkage and request.binary is not None:
            _verify_macho_system_linkage(dest_bin)
            if resolved_ptyd is not None and ptyd_dest is not None:
                _verify_macho_system_linkage(ptyd_dest)

        signed = False
        real_binary = using_real
        if sign and sys.platform == "darwin" and real_binary:
            if request.mode == "check" and request.sign is not True and not request.dry_run_sign:
                signed = False
            else:
                child_options = {}
                entitlements_path = ""
                tmp_ent = None
                try:
                    if item.apple_events_entitlement:
                        fd, tmp_name = tempfile.mkstemp(prefix="owo-entitlements-", suffix=".plist")
                        tmp_ent = Path(tmp_name)
                        with os.fdopen(fd, "wb") as fh:
                            plistlib.dump(
                                {"com.apple.security.automation.apple-events": True},
                                fh,
                                fmt=plistlib.FMT_XML,
                                sort_keys=True,
                            )
                        entitlements_path = str(tmp_ent)
                        lint_entitlements_dict(
                            {"com.apple.security.automation.apple-events": True},
                            item.zone,
                            item.bundle_name,
                        )
                        if ptyd_helper:
                            child_options[str(app_dir / "Contents/Helpers/OwO Pty.app")] = {
                                "identifier": "dev.owo.ptyd",
                                "entitlements": entitlements_path,
                            }
                    elif item.entitlements_rel:
                        entitlements_path = str(root / item.entitlements_rel)
                        lint_entitlements_dict(
                            plistlib.loads(Path(entitlements_path).read_bytes()),
                            item.zone,
                            item.bundle_name,
                        )
                    if item.product_id == "speak":
                        child_options[
                            str(app_dir / "Contents/XPCServices/dev.owo-workshop.owo-core-xpc.xpc")
                        ] = {"identifier": "dev.owo-workshop.owo-core-xpc", "entitlements": ""}
                    options = SignOptions(
                        identifier=item.identifier,
                        identity=request.identity,
                        team_id=request.team_id,
                        entitlements=entitlements_path,
                        timestamp_mode=request.timestamp_mode,
                        allow_adhoc=request.allow_adhoc,
                        dry_run=request.dry_run_sign or request.print_signing_plan,
                    )
                    sign_app_inside_out(adapter, app_dir, options, child_options)
                    signed = True
                finally:
                    if tmp_ent is not None:
                        tmp_ent.unlink(missing_ok=True)

        extra = f", ptyd_helper={ptyd_helper}" if item.product_id == "mux" else ""
        if request.mode == "package" and not signed:
            print("Skipped codesigning (--no-sign)")
        print(
            f"ok: validated {item.bundle_name} (id={item.identifier} v{version} ({bundle_version}), "
            f"exec=Contents/MacOS/{item.executable}{extra}, signed={signed}, mode={request.mode})"
        )
        return app_dir
    finally:
        if tmp_dir is not None:
            shutil.rmtree(tmp_dir, ignore_errors=True)
