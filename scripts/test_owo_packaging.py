#!/usr/bin/env python3
"""Unit tests for the unified OwO packaging, signing, and Zone-B1 module."""

from __future__ import annotations

import json
import os
import plistlib
import shutil
import stat
import sys
import tempfile
import unittest
import zipfile
from pathlib import Path

ROOT_DIR = Path(__file__).resolve().parent.parent
SCRIPTS_DIR = ROOT_DIR / "scripts"
sys.path.insert(0, str(SCRIPTS_DIR))

from owo_packaging.assemble import PackageRequest, assemble_product
from owo_packaging.codesign import CodesignAdapter, nested_sign_order
from owo_packaging.dr import dr_contains_identifier, extract_dr_ou_unique, unified_dr_expression
from owo_packaging.errors import PackagingError
from owo_packaging.registry import PRODUCTS, canonical_identifier_for_basename
from owo_packaging.verify import lint_entitlements_dict, verify_dr_text


TEAM_ID = "T3AM1D9876"


class RecordingAdapter(CodesignAdapter):
    """Mock adapter that records sign order without touching Keychain."""

    def __init__(self) -> None:
        self.signed = []

    def which(self, name: str):
        if name in ("codesign", "security", "openssl", "xattr", "otool", "plutil"):
            return f"/fake/{name}"
        return None

    def run(self, args, *, input_text=None, check=False):
        class Result:
            def __init__(self, returncode=0, stdout="", stderr=""):
                self.returncode = returncode
                self.stdout = stdout
                self.stderr = stderr

        cmd = list(args)
        if cmd[:1] == ["codesign"] and "--sign" in cmd:
            self.signed.append(cmd[-1])
            return Result()
        if cmd[:1] == ["codesign"] and "--verify" in cmd:
            return Result()
        if cmd[:1] == ["codesign"] and "-dvv" in cmd:
            target = Path(cmd[-1])
            ident = canonical_identifier_for_basename(target.name)
            return Result(stderr=f"Identifier={ident}\nCodeDirectory v=20500 size=100 flags=0x10000(runtime)\nTeamIdentifier={TEAM_ID}\n")
        if cmd[:1] == ["codesign"] and "-r-" in cmd:
            target = Path(cmd[-1])
            ident = canonical_identifier_for_basename(target.name)
            return Result(stdout=unified_dr_expression(ident, TEAM_ID))
        if cmd[:1] == ["xattr"]:
            return Result()
        if cmd[:1] == ["security"]:
            return Result(stdout='  1) AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA "Developer ID Application: OwO Test Org (T3AM1D9876)"\n     1 valid identities found\n')
        return Result()


def write_exec(path: Path) -> None:
    path.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
    os.chmod(path, 0o755)


class PackagingModuleTests(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = Path(tempfile.mkdtemp(prefix="owo-packaging-test-"))
        self.addCleanup(lambda: shutil.rmtree(self.tmp, ignore_errors=True))

    def test_registry_matches_product_manifests(self) -> None:
        for item in PRODUCTS.values():
            manifest = json.loads((ROOT_DIR / item.manifest_rel).read_text(encoding="utf-8"))
            self.assertEqual(manifest["schema_version"], 2)
            self.assertEqual(manifest["service_id"], item.service_id)
            bundle_name = manifest.get("bundle_name") or (manifest.get("launch") or {}).get("bundle_name")
            if bundle_name:
                self.assertEqual(bundle_name, item.bundle_name)
            label = (manifest.get("launch") or {}).get("label")
            if label and item.product_id != "buddy":
                self.assertEqual(label, item.identifier)

    def test_canonical_identifiers_cover_seven_apps(self) -> None:
        expected = {
            "OwO Mux.app": "dev.owo.mux",
            "OwO Buddy.app": "dev.owo.buddy",
            "OwO Print.app": "dev.owo.printd",
            "OwO OSRS.app": "dev.owo.osrsd",
            "OwO Macros.app": "dev.owo.macrosd",
            "OwO Frame.app": "dev.owo.frame",
            "OwO Speak.app": "dev.owo-workshop.owo-speak",
            "OwO Pty.app": "dev.owo.ptyd",
        }
        for basename, ident in expected.items():
            self.assertEqual(canonical_identifier_for_basename(basename), ident)

    def test_check_packages_all_seven_apps(self) -> None:
        for product_id in PRODUCTS:
            with self.subTest(product=product_id):
                assemble_product(PackageRequest(product_id=product_id, mode="check", sign=False))

    def test_mux_signs_nested_pty_before_outer_app(self) -> None:
        out = self.tmp / "out"
        out.mkdir()
        mux_bin = self.tmp / "owo-mux"
        pty_bin = self.tmp / "owo-ptyd"
        shutil.copyfile("/usr/bin/true", mux_bin)
        shutil.copyfile("/usr/bin/true", pty_bin)
        os.chmod(mux_bin, 0o755)
        os.chmod(pty_bin, 0o755)
        adapter = RecordingAdapter()
        # Layout-only assemble first, then assert inside-out order helper.
        assemble_product(
            PackageRequest(
                product_id="mux",
                mode="package",
                out_dir=out,
                binary=mux_bin,
                ptyd_binary=pty_bin,
                sign=False,
            )
        )
        app = out / "OwO Mux.app"
        order = nested_sign_order(app)
        self.assertEqual(order[0].name, "OwO Pty.app")
        self.assertEqual(order[-1].name, "OwO Mux.app")
        self.assertTrue((app / "Contents/Helpers/OwO Pty.app").is_dir())
        plist = plistlib.loads((app / "Contents/Info.plist").read_bytes())
        self.assertTrue(plist["NSAppleEventsUsageDescription"].strip())

    def test_group_writable_bundle_file_fails_closed(self) -> None:
        out = self.tmp / "out-print-mode"
        out.mkdir()
        binary = self.tmp / "owo-printd-mode"
        write_exec(binary)
        assemble_product(
            PackageRequest(
                product_id="print",
                mode="package",
                out_dir=out,
                binary=binary,
                sign=False,
            )
        )
        target = out / "OwO Print.app" / "Contents/Resources/owo-component.json"
        os.chmod(target, 0o664)
        from owo_packaging.registry import product
        from owo_packaging.verify import verify_bundle_layout

        with self.assertRaises(PackagingError):
            verify_bundle_layout(out / "OwO Print.app", product("print"), "2.0.0", "2.0.0")

    def test_speak_packages_nested_xpc(self) -> None:
        out = self.tmp / "out-speak"
        out.mkdir()
        binary = self.tmp / "owo-speak"
        xpc = self.tmp / "owo-core-xpc"
        write_exec(binary)
        write_exec(xpc)
        assemble_product(
            PackageRequest(
                product_id="speak",
                mode="package",
                out_dir=out,
                binary=binary,
                xpc_binary=xpc,
                sign=False,
            )
        )
        app = out / "OwO Speak.app"
        self.assertTrue((app / "Contents/XPCServices/dev.owo-workshop.owo-core-xpc.xpc").is_dir())
        order = nested_sign_order(app)
        self.assertEqual(order[-1], app)
        self.assertTrue(any(path.suffix == ".xpc" for path in order[:-1]))

    def test_speak_signs_nested_sysex_before_outer_app(self) -> None:
        app = self.tmp / "OwO Speak.app"
        xpc = app / "Contents/XPCServices/dev.owo-workshop.owo-core-xpc.xpc"
        sysx = (
            app
            / "Contents/Library/SystemExtensions"
            / "dev.owo-workshop.owo-speak.camera-extension.systemextension"
        )
        xpc.mkdir(parents=True)
        sysx.mkdir(parents=True)
        order = nested_sign_order(app)
        self.assertEqual(order[-1], app)
        self.assertIn(xpc, order[:-1])
        self.assertIn(sysx, order[:-1])
        self.assertLess(order.index(xpc), order.index(app))
        self.assertLess(order.index(sysx), order.index(app))

    def test_zone_b1_sysx_requires_sandbox_and_allowlist(self) -> None:
        with self.assertRaises(PackagingError) as missing:
            lint_entitlements_dict({}, "B1_SYSX", "camera-extension")
        self.assertIn("app-sandbox", missing.exception.cause + missing.exception.error)
        with self.assertRaises(PackagingError) as extra:
            lint_entitlements_dict(
                {
                    "com.apple.security.app-sandbox": True,
                    "com.apple.security.network.client": True,
                },
                "B1_SYSX",
                "camera-extension",
            )
        self.assertIn("network.client", extra.exception.cause + extra.exception.error)
        lint_entitlements_dict(
            {
                "com.apple.security.app-sandbox": True,
                "com.apple.security.device.camera": True,
            },
            "B1_SYSX",
            "camera-extension",
        )

    def test_inside_out_order_bug_is_detectable(self) -> None:
        app = self.tmp / "OwO Mux.app"
        helper = app / "Contents/Helpers/OwO Pty.app"
        helper.mkdir(parents=True)
        order = nested_sign_order(app)
        self.assertNotEqual(order[0], app)
        self.assertEqual(order[-1], app)

    def test_dr_comment_spoof_fails_closed(self) -> None:
        good = unified_dr_expression("dev.owo.mux", TEAM_ID)
        verify_dr_text(good, "dev.owo.mux", TEAM_ID)
        spoof = (
            f'identifier "dev.owo.mux" and anchor apple generic and '
            f'/* certificate leaf[subject.OU] = "{TEAM_ID}" */ '
            f'certificate leaf[subject.OU] = "OTHERTEAM1" and '
            f"(certificate 1[field.1.2.840.113635.100.6.2.6] and "
            f"certificate leaf[field.1.2.840.113635.100.6.1.13] or "
            f"certificate 1[field.1.2.840.113635.100.6.2.1] and "
            f"certificate leaf[field.1.2.840.113635.100.6.1.2])"
        )
        self.assertEqual(extract_dr_ou_unique(spoof), "OTHERTEAM1")
        with self.assertRaises(PackagingError):
            verify_dr_text(spoof, "dev.owo.mux", TEAM_ID)
        quoted = good.replace(f'"{TEAM_ID}"', f'"XXXX /* {TEAM_ID} */"')
        self.assertEqual(extract_dr_ou_unique(quoted), "")

    def test_unquoted_dotless_dr_identifier_is_accepted(self) -> None:
        dr = (
            f"designated => identifier owod and anchor apple generic and "
            f"certificate leaf[subject.OU] = {TEAM_ID} and "
            f"(certificate 1[field.1.2.840.113635.100.6.2.6] and "
            f"certificate leaf[field.1.2.840.113635.100.6.1.13] or "
            f"certificate 1[field.1.2.840.113635.100.6.2.1] and "
            f"certificate leaf[field.1.2.840.113635.100.6.1.2])"
        )
        self.assertTrue(dr_contains_identifier(dr, "owod"))
        self.assertFalse(dr_contains_identifier(dr, "owo"))
        verify_dr_text(dr, "owod", TEAM_ID)

    def test_zone_b1_network_client_fails_closed(self) -> None:
        with self.assertRaises(PackagingError) as ctx:
            lint_entitlements_dict(
                {"com.apple.security.network.client": True},
                "B1",
                "owod",
            )
        self.assertIn("network.client", ctx.exception.cause)
        lint_entitlements_dict(
            {"com.apple.security.network.client": True},
            "B2",
            "owo-printd",
        )

    def test_macros_requires_audio_input(self) -> None:
        with self.assertRaises(PackagingError):
            lint_entitlements_dict({}, "B1_MACROS_HOST", "OwO Macros.app")
        lint_entitlements_dict(
            {
                "com.apple.security.device.audio-input": True,
                "com.apple.security.automation.apple-events": True,
            },
            "B1_MACROS_HOST",
            "OwO Macros.app",
        )

    def test_symlink_in_bundle_fails_closed(self) -> None:
        out = self.tmp / "out-print"
        out.mkdir()
        binary = self.tmp / "owo-printd"
        write_exec(binary)
        assemble_product(
            PackageRequest(
                product_id="print",
                mode="package",
                out_dir=out,
                binary=binary,
                sign=False,
            )
        )
        app = out / "OwO Print.app"
        target = app / "Contents/Resources/owo-component.json"
        link = app / "Contents/Resources/link.json"
        link.symlink_to(target.name)
        from owo_packaging.registry import product
        from owo_packaging.verify import verify_bundle_layout

        with self.assertRaises(PackagingError):
            verify_bundle_layout(app, product("print"), "2.0.0", "2.0.0")

    def test_shaded_jar_fails_closed(self) -> None:
        jar = self.tmp / "owo-osrs-bridge.jar"
        with zipfile.ZipFile(jar, "w") as zf:
            zf.writestr("dev/owo/osrs/OwoOsrsBridgePlugin.class", b"\xca\xfe\xba\xbe\x00\x00\x007")
            zf.writestr("net/runelite/client/RuneLite.class", b"\xca\xfe\xba\xbe\x00\x00\x007")
        out = self.tmp / "out-osrs"
        out.mkdir()
        binary = self.tmp / "owo-osrsd"
        write_exec(binary)
        with self.assertRaises(PackagingError):
            assemble_product(
                PackageRequest(
                    product_id="osrs",
                    mode="package",
                    out_dir=out,
                    binary=binary,
                    plugin_jar=jar,
                    sign=False,
                )
            )

    def test_manifest_identifier_drift_fails_closed(self) -> None:
        from owo_packaging.assemble import _assert_registry_matches_manifest
        from owo_packaging.registry import product

        item = product("print")
        manifest = json.loads((ROOT_DIR / item.manifest_rel).read_text(encoding="utf-8"))
        manifest["launch"]["label"] = "dev.owo.wrong"
        with self.assertRaises(PackagingError):
            _assert_registry_matches_manifest(item, manifest)

    def test_frame_plist_requires_screen_capture_usage(self) -> None:
        plist = plistlib.loads((ROOT_DIR / "swift/owo-frame/Packaging/Info.plist").read_bytes())
        self.assertTrue(str(plist.get("NSScreenCaptureUsageDescription") or "").strip())

    def test_runtime_before_sign_is_rejected_by_command_builder(self) -> None:
        from owo_packaging.codesign import ResolvedIdentity, SignOptions, build_codesign_command

        cmd, _expect, _req = build_codesign_command(
            RecordingAdapter(),
            self.tmp / "owod",
            "dev.owo.owod",
            ResolvedIdentity("ABC", "Developer ID Application: OwO Test Org (T3AM1D9876)", TEAM_ID, False, True),
            SignOptions(),
        )
        self.assertLess(cmd.index("--sign"), cmd.index("--options"))

    def test_canonical_identifiers_cover_standalone_daemons(self) -> None:
        expected = {
            "owod": "dev.owo.owod",
            "owo": "dev.owo.cli",
            "owo-ptyd": "dev.owo.ptyd",
            "owo-authd": "dev.owo.authd",
            "owo-hw-broker": "dev.owo.hw-broker",
            "owo-stats": "dev.owo.stats",
            "owo-buddyd": "dev.owo.buddyd",
        }
        for basename, ident in expected.items():
            self.assertEqual(canonical_identifier_for_basename(basename), ident)

    def test_dr_missing_apple_development_oids_fails_closed(self) -> None:
        incomplete = (
            f'identifier "dev.owo.mux" and anchor apple generic and '
            f'certificate leaf[subject.OU] = "{TEAM_ID}" and '
            f"(certificate 1[field.1.2.840.113635.100.6.2.6] and "
            f"certificate leaf[field.1.2.840.113635.100.6.1.13])"
        )
        with self.assertRaises(PackagingError) as ctx:
            verify_dr_text(incomplete, "dev.owo.mux", TEAM_ID)
        self.assertIn("6.2.1", ctx.exception.cause + ctx.exception.error)

    def test_cli_unknown_product_emits_three_part_error(self) -> None:
        import subprocess

        proc = subprocess.run(
            [
                sys.executable,
                "-B",
                str(SCRIPTS_DIR / "package-owo.py"),
                "package",
                "--product",
                "mux",
                "--check",
                "--ptyd-binary",
                "",
            ],
            capture_output=True,
            text=True,
        )
        self.assertNotEqual(proc.returncode, 0)
        self.assertIn("Error:", proc.stderr)
        self.assertIn("Cause:", proc.stderr)
        self.assertIn("Fix:", proc.stderr)

    def test_dry_run_sign_does_not_wipe_existing_bundle(self) -> None:
        out = self.tmp / "out-dry"
        app = out / "OwO Macros.app"
        app.mkdir(parents=True)
        sentinel = app / "keep-sentinel.txt"
        sentinel.write_text("preserved", encoding="utf-8")
        adapter = RecordingAdapter()
        assemble_product(
            PackageRequest(
                product_id="macros",
                mode="package",
                out_dir=out,
                dry_run_sign=True,
                print_signing_plan=True,
                allow_adhoc=True,
                identity="-",
            ),
            adapter=adapter,
        )
        self.assertTrue(sentinel.is_file())
        self.assertEqual(sentinel.read_text(encoding="utf-8"), "preserved")

    def test_mux_mock_sign_is_inside_out_with_apple_events(self) -> None:
        from owo_packaging.codesign import sign_app_inside_out, SignOptions

        out = self.tmp / "out-mux-sign"
        out.mkdir()
        mux_bin = self.tmp / "owo-mux-sign"
        pty_bin = self.tmp / "owo-ptyd-sign"
        shutil.copyfile("/usr/bin/true", mux_bin)
        shutil.copyfile("/usr/bin/true", pty_bin)
        os.chmod(mux_bin, 0o755)
        os.chmod(pty_bin, 0o755)
        assemble_product(
            PackageRequest(
                product_id="mux",
                mode="package",
                out_dir=out,
                binary=mux_bin,
                ptyd_binary=pty_bin,
                sign=False,
            )
        )
        app = out / "OwO Mux.app"
        adapter = RecordingAdapter()
        entitlements = self.tmp / "mux-entitlements.plist"
        entitlements.write_bytes(
            plistlib.dumps({"com.apple.security.automation.apple-events": True})
        )
        sign_app_inside_out(
            adapter,
            app,
            SignOptions(identifier="dev.owo.mux", entitlements=str(entitlements), allow_adhoc=True, identity="-"),
            {
                str(app / "Contents/Helpers/OwO Pty.app"): {
                    "identifier": "dev.owo.ptyd",
                    "entitlements": str(entitlements),
                }
            },
        )
        signed_names = [Path(path).name for path in adapter.signed]
        self.assertEqual(signed_names[0], "OwO Pty.app")
        self.assertEqual(signed_names[-1], "OwO Mux.app")

    def test_legacy_swift_rejects_empty_version_flags(self) -> None:
        import subprocess

        cli = str(SCRIPTS_DIR / "package-owo.py")
        cases = (
            ["--bundle-version", ""],
            ["--bundle-version="],
            ["--version", ""],
            ["--version="],
        )
        for product in ("speak", "macros", "frame"):
            for flags in cases:
                with self.subTest(product=product, flags=flags):
                    proc = subprocess.run(
                        [
                            sys.executable,
                            "-B",
                            cli,
                            "package",
                            "--product",
                            product,
                            "--legacy-swift",
                            *flags,
                        ],
                        capture_output=True,
                        text=True,
                    )
                    self.assertEqual(proc.returncode, 2, proc.stderr)
                    self.assertIn("Error:", proc.stderr)
                    self.assertIn("Cause:", proc.stderr)
                    self.assertIn("Fix:", proc.stderr)

    def test_compatibility_shims_keep_original_help(self) -> None:
        import subprocess

        cases = (
            (ROOT_DIR / "scripts" / "codesign-owo.sh", "Usage: scripts/codesign-owo.sh"),
            (ROOT_DIR / "scripts" / "package-mux-app.sh", "Usage: scripts/package-mux-app.sh"),
            (ROOT_DIR / "scripts" / "package-buddy-app.sh", "Usage: scripts/package-buddy-app.sh"),
            (ROOT_DIR / "apps" / "owo-print" / "scripts" / "package-app.sh", "Usage: apps/owo-print/scripts/package-app.sh"),
            (ROOT_DIR / "apps" / "owo-osrs" / "scripts" / "package-app.sh", "Usage: apps/owo-osrs/scripts/package-app.sh"),
        )
        for script, needle in cases:
            with self.subTest(script=str(script)):
                proc = subprocess.run(
                    ["bash", str(script), "--help"],
                    capture_output=True,
                    text=True,
                )
                self.assertEqual(proc.returncode, 0, proc.stderr)
                self.assertIn(needle, proc.stdout)

    def test_legacy_swift_help_exits_zero(self) -> None:
        import subprocess

        for product, needle in (
            ("speak", "XPC_BINARY_PATH"),
            ("macros", "BINARY_PATH"),
            ("frame", "BINARY_PATH"),
        ):
            with self.subTest(product=product):
                proc = subprocess.run(
                    [
                        sys.executable,
                        "-B",
                        str(SCRIPTS_DIR / "package-owo.py"),
                        "package",
                        "--product",
                        product,
                        "--legacy-swift",
                        "--help",
                    ],
                    capture_output=True,
                    text=True,
                )
                self.assertEqual(proc.returncode, 0, proc.stderr)
                self.assertIn("Usage: bash scripts/bundle-app.sh", proc.stdout)
                self.assertIn(needle, proc.stdout)

    def test_legacy_swift_defaults_are_product_root_not_cwd(self) -> None:
        from owo_packaging.cli import _parse_legacy_swift
        from owo_packaging.registry import WORKSPACE_ROOT

        expected = {
            "macros": (
                WORKSPACE_ROOT / "swift/owo-macros/.build/release/owo-macrosd",
                None,
                WORKSPACE_ROOT / "swift/owo-macros/.build/release",
            ),
            "frame": (
                WORKSPACE_ROOT / "swift/owo-frame/.build/release/owo-frame",
                None,
                WORKSPACE_ROOT / "swift/owo-frame/.build/release",
            ),
            "speak": (
                WORKSPACE_ROOT / "swift/owo-speak/.build/release/owo-speak",
                WORKSPACE_ROOT / "swift/owo-speak/.build/release/owo-core-xpc",
                WORKSPACE_ROOT / "swift/owo-speak/.build/release",
            ),
        }
        old_cwd = Path.cwd()
        try:
            for product_id, (binary, xpc_binary, out_dir) in expected.items():
                os.chdir(WORKSPACE_ROOT / f"swift/owo-{product_id}")
                req = _parse_legacy_swift(product_id, ["--no-sign"])
                self.assertEqual(req.binary, binary)
                self.assertEqual(req.xpc_binary, xpc_binary)
                self.assertEqual(req.out_dir, out_dir)
                self.assertTrue(req.auto_build)
                req_explicit = _parse_legacy_swift(product_id, ["--no-sign", str(binary)])
                self.assertFalse(req_explicit.auto_build)
        finally:
            os.chdir(old_cwd)

    def test_print_signing_plan_skips_swift_auto_build(self) -> None:
        from owo_packaging.assemble import _maybe_build_swift_defaults
        from owo_packaging.registry import WORKSPACE_ROOT

        req = PackageRequest(
            product_id="frame",
            mode="package",
            auto_build=True,
            print_signing_plan=True,
            binary=WORKSPACE_ROOT / "swift/owo-frame/.build/release/missing-owo-frame",
        )
        _maybe_build_swift_defaults(req, WORKSPACE_ROOT)

    def test_heal_without_apple_identity_fails_closed(self) -> None:
        from owo_packaging.codesign import SignOptions
        from owo_packaging.heal import heal_installed

        adapter = RecordingAdapter()
        with self.assertRaises(PackagingError) as ctx:
            heal_installed(
                adapter,
                SignOptions(allow_adhoc=True, identity="-"),
                owo_home=str(self.tmp / "owo-home"),
                apps_dir=str(self.tmp / "apps"),
            )
        self.assertIn("Apple", ctx.exception.error + ctx.exception.cause)


if __name__ == "__main__":
    unittest.main()
