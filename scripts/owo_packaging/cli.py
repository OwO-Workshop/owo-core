"""CLI for assemble, sign, verify, lint, and heal."""

from __future__ import annotations

import argparse
import os
import re
import sys
from pathlib import Path
from typing import List, Optional, Sequence

from owo_packaging.assemble import PackageRequest, assemble_product
from owo_packaging.codesign import CodesignAdapter, SignOptions, sign_target
from owo_packaging.errors import PackagingError, fail
from owo_packaging.heal import heal_installed
from owo_packaging.registry import PRODUCTS, WORKSPACE_ROOT, product
from owo_packaging.verify import (
    lint_entitlements_file,
    lint_signed_artifact,
    scan_adr0002,
    verify_bundle_layout,
    verify_dr_text,
)


def _add_sign_flags(parser: argparse.ArgumentParser) -> None:
    parser.add_argument("-i", "--identifier", default="")
    parser.add_argument("-s", "--identity", default="")
    parser.add_argument("-t", "--team-id", default="")
    parser.add_argument("--entitlements", default="")
    parser.add_argument("--entitlements-if-missing", default="")
    parser.add_argument("--timestamp", action="store_true")
    parser.add_argument("--no-timestamp", action="store_true")
    parser.add_argument("--allow-adhoc", action="store_true")
    parser.add_argument("--dry-run", action="store_true")
    parser.add_argument("--heal-installed", action="store_true")
    parser.add_argument("--owo-home", default="")
    parser.add_argument("--apps-dir", default="")


def _optional_path(value: Optional[str], flag: str) -> Optional[Path]:
    if value is None:
        return None
    if not value.strip():
        fail(
            f"{flag} requires a file path",
            f"{flag} was passed with an empty value.",
            f"pass a real file path after {flag}, or omit the flag.",
            2,
        )
    return Path(value)


def _timestamp_mode(args: argparse.Namespace) -> str:
    if getattr(args, "timestamp", False) and getattr(args, "no_timestamp", False):
        fail(
            "--timestamp and --no-timestamp are mutually exclusive",
            "both timestamp flags were passed.",
            "pass only one of --timestamp or --no-timestamp.",
            2,
        )
    if getattr(args, "timestamp", False):
        return "on"
    if getattr(args, "no_timestamp", False):
        return "off"
    return "auto"


def _sign_options(args: argparse.Namespace) -> SignOptions:
    if args.entitlements and args.entitlements_if_missing:
        fail(
            "--entitlements and --entitlements-if-missing are mutually exclusive",
            "both explicit replacement and conditional fallback entitlements were passed.",
            "pass either --entitlements or --entitlements-if-missing, not both.",
            2,
        )
    return SignOptions(
        identifier=args.identifier,
        identity=args.identity,
        team_id=args.team_id,
        entitlements=args.entitlements,
        entitlements_if_missing=args.entitlements_if_missing,
        timestamp_mode=_timestamp_mode(args),
        allow_adhoc=args.allow_adhoc,
        dry_run=args.dry_run,
    )


def _parse_legacy_swift(product_id: str, argv: Sequence[str]) -> PackageRequest:
    req = PackageRequest(product_id=product_id)
    positional: List[str] = []
    i = 0
    args = list(argv)
    while i < len(args):
        tok = args[i]
        if tok in ("--version", "--bundle-version", "--team-id") or tok.startswith(
            ("--version=", "--bundle-version=", "--team-id=")
        ):
            if "=" in tok:
                key, value = tok.split("=", 1)
            else:
                if i + 1 >= len(args):
                    fail(f"{tok} requires a value", "missing flag value.", f"pass {tok} <value>.", 2)
                key, value = tok, args[i + 1]
                i += 1
            if key == "--version":
                if not value:
                    fail(
                        "--version requires a non-empty version string",
                        "the --version flag was passed with an empty value.",
                        "pass --version with a value such as 2.0.0, or omit the flag.",
                        2,
                    )
                req.version = value
            elif key == "--bundle-version":
                if not value:
                    fail(
                        "--bundle-version requires a non-empty version string",
                        "the --bundle-version flag was passed with an empty value.",
                        "pass --bundle-version with a value such as 2.0.0, or omit the flag.",
                        2,
                    )
                req.bundle_version = value
            else:
                req.team_id = value
                if not re.fullmatch(r"[A-Za-z0-9]{10}", req.team_id):
                    fail(
                        f"invalid Team ID '{req.team_id}'",
                        "OWO_TEAM_ID / --team-id must be a 10-character alphanumeric Apple Team ID.",
                        "pass a 10-character Apple Team ID (subject.OU).",
                        2,
                    )
        elif tok == "--no-sign":
            req.sign = False
        elif tok == "--allow-adhoc":
            req.allow_adhoc = True
        elif tok in ("--print-signing-plan", "--dry-run-sign"):
            req.print_signing_plan = True
            req.dry_run_sign = True
        elif tok == "--timestamp":
            req.timestamp_mode = "on"
        elif tok == "--no-timestamp":
            req.timestamp_mode = "off"
        elif tok == "--hardened-runtime":
            pass
        elif tok in ("-h", "--help"):
            print(_legacy_swift_usage(product_id))
            raise SystemExit(0)
        elif tok == "--":
            positional.extend(args[i + 1 :])
            break
        elif tok.startswith("-"):
            fail(f"unknown flag '{tok}'", "unrecognized bundle-app flag.", "run the packager --help.", 2)
        else:
            positional.append(tok)
        i += 1
    item = product(product_id)
    product_root = {
        "macros": WORKSPACE_ROOT / "swift/owo-macros",
        "frame": WORKSPACE_ROOT / "swift/owo-frame",
        "speak": WORKSPACE_ROOT / "swift/owo-speak",
    }[product_id]
    default_bin = {
        "macros": product_root / ".build/release/owo-macrosd",
        "frame": product_root / ".build/release/owo-frame",
        "speak": product_root / ".build/release/owo-speak",
    }[product_id]
    default_out = product_root / ".build/release"
    if product_id == "speak":
        if positional:
            req.binary = Path(positional[0])
        if len(positional) >= 2:
            req.xpc_binary = Path(positional[1])
        if len(positional) >= 3:
            req.out_dir = Path(positional[2])
        else:
            req.out_dir = default_out
        if req.binary is None:
            req.binary = default_bin
        if req.xpc_binary is None:
            req.xpc_binary = product_root / ".build/release/owo-core-xpc"
    else:
        if positional:
            req.binary = Path(positional[0])
        if len(positional) >= 2:
            req.out_dir = Path(positional[1])
        else:
            req.out_dir = default_out
        if req.binary is None:
            req.binary = default_bin
    req.mode = "package"
    req.auto_build = not positional
    if req.sign is None:
        req.sign = item.default_sign
    env_team = (
        req.team_id
        or os.environ.get("OWO_TEAM_ID", "")
        or os.environ.get("OWO_DEVELOPMENT_TEAM", "")
        or os.environ.get("APPLE_TEAM_ID", "")
    ).strip()
    if env_team and not re.fullmatch(r"[A-Za-z0-9]{10}", env_team):
        fail(
            f"invalid Team ID '{env_team}'",
            "OWO_TEAM_ID / --team-id must be a 10-character alphanumeric Apple Team ID.",
            "pass a 10-character Apple Team ID (subject.OU).",
            2,
        )
    return req


def _legacy_swift_usage(product_id: str) -> str:
    if product_id == "speak":
        return (
            "Usage: bash scripts/bundle-app.sh [--version <VER>] [--bundle-version <VER>] "
            "[--no-sign] [--allow-adhoc] [--hardened-runtime] [--timestamp|--no-timestamp] "
            "[--team-id <ID>] [--print-signing-plan] [BINARY_PATH [XPC_BINARY_PATH [OUT_DIR]]]"
        )
    if product_id == "macros":
        return (
            "Usage: bash scripts/bundle-app.sh [--version <VER>] [--bundle-version <VER>] "
            "[--team-id <ID>] [--no-sign] [--allow-adhoc] [--dry-run-sign|--print-signing-plan] "
            "[--timestamp|--no-timestamp] [BINARY_PATH] [OUT_DIR]"
        )
    return (
        "Usage: bash scripts/bundle-app.sh [--version <VER>] [--bundle-version <VER>] "
        "[--team-id <ID>] [--no-sign] [--allow-adhoc] [--timestamp|--no-timestamp] "
        "[--print-signing-plan|--dry-run-sign] [BINARY_PATH] [OUT_DIR]"
    )


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(prog="package-owo.py")
    sub = parser.add_subparsers(dest="command", required=True)

    pkg = sub.add_parser("package")
    pkg.add_argument("--product", required=True, choices=sorted(PRODUCTS))
    pkg.add_argument("--check", action="store_true")
    pkg.add_argument("--out")
    pkg.add_argument("--binary")
    pkg.add_argument("--ptyd-binary")
    pkg.add_argument("--xpc-binary")
    pkg.add_argument("--plugin-jar")
    pkg.add_argument("--version")
    pkg.add_argument("--bundle-version")
    pkg.add_argument("--sign", action="store_true")
    pkg.add_argument("--no-sign", action="store_true")
    pkg.add_argument("--allow-adhoc", action="store_true")
    pkg.add_argument("--identity")
    pkg.add_argument("--team-id")
    pkg.add_argument("--timestamp", action="store_true")
    pkg.add_argument("--no-timestamp", action="store_true")
    pkg.add_argument("--dry-run-sign", action="store_true")
    pkg.add_argument("--print-signing-plan", action="store_true")
    pkg.add_argument("--codesign-script")
    pkg.add_argument("--legacy-swift", action="store_true")
    pkg.add_argument("legacy_args", nargs=argparse.REMAINDER)

    sign = sub.add_parser("sign")
    _add_sign_flags(sign)
    sign.add_argument("target", nargs="?")

    verify = sub.add_parser("verify")
    verify.add_argument("--product", choices=sorted(PRODUCTS))
    verify.add_argument("--app")
    verify.add_argument("--dr")
    verify.add_argument("--identifier")
    verify.add_argument("--team-id")

    lint = sub.add_parser("lint")
    lint.add_argument("--entitlements")
    lint.add_argument("--zone", default="B1")
    lint.add_argument("--app")
    lint.add_argument("--adr0002")

    heal = sub.add_parser("heal")
    _add_sign_flags(heal)
    return parser


def main(argv: Optional[Sequence[str]] = None) -> int:
    argv = list(sys.argv[1:] if argv is None else argv)
    parser = build_parser()
    try:
        if argv[:1] == ["package"] and "--legacy-swift" in argv:
            product_id = argv[argv.index("--product") + 1]
            rest = argv[1:]
            cleaned = []
            skip_next = False
            for idx, tok in enumerate(rest):
                if skip_next:
                    skip_next = False
                    continue
                if tok == "--product":
                    skip_next = True
                    continue
                if tok in ("--legacy-swift",):
                    continue
                cleaned.append(tok)
            req = _parse_legacy_swift(product_id, cleaned)
            assemble_product(req)
            return 0

        args = parser.parse_args(argv)
        adapter = CodesignAdapter()
        if args.command == "package":
            if args.sign and args.no_sign:
                fail("--sign and --no-sign are mutually exclusive", "both flags were passed.", "pass only one.", 2)
            if args.codesign_script and not Path(args.codesign_script).is_file():
                fail(
                    f"codesign helper not found: {args.codesign_script}",
                    "explicit --codesign-script path does not exist or is not a regular file.",
                    "pass a real codesign helper path or omit --codesign-script.",
                )
            sign: Optional[bool]
            if args.sign:
                sign = True
            elif args.no_sign:
                sign = False
            else:
                sign = None
            binary = Path(args.binary) if args.binary else None
            if binary is None and not args.check and args.product in ("print", "osrs"):
                exe = "owo-printd" if args.product == "print" else "owo-osrsd"
                binary = Path(os.environ.get("CARGO_TARGET_DIR") or (WORKSPACE_ROOT / "target")) / "release" / exe
            if args.version is not None and not args.version:
                fail(
                    "--version requires a non-empty version string",
                    "the --version flag was passed with an empty value.",
                    "pass --version with a value such as 2.0.0, or omit the flag.",
                    2,
                )
            if args.bundle_version is not None and not args.bundle_version:
                fail(
                    "--bundle-version requires a non-empty version string",
                    "the --bundle-version flag was passed with an empty value.",
                    "pass --bundle-version with a value such as 2.0.0, or omit the flag.",
                    2,
                )
            req = PackageRequest(
                product_id=args.product,
                mode="check" if args.check else "package",
                out_dir=Path(args.out) if args.out else None,
                binary=binary,
                ptyd_binary=_optional_path(args.ptyd_binary, "--ptyd-binary"),
                xpc_binary=Path(args.xpc_binary) if args.xpc_binary else None,
                plugin_jar=Path(args.plugin_jar) if args.plugin_jar else None,
                version=args.version or "",
                bundle_version=args.bundle_version or "",
                sign=sign,
                allow_adhoc=args.allow_adhoc,
                identity=args.identity or "",
                team_id=args.team_id or "",
                timestamp_mode=_timestamp_mode(args),
                dry_run_sign=args.dry_run_sign,
                print_signing_plan=args.print_signing_plan,
            )
            assemble_product(req, adapter=adapter)
            return 0
        if args.command == "sign":
            options = _sign_options(args)
            if args.heal_installed:
                if args.target:
                    fail(
                        "unexpected target path with --heal-installed",
                        "--heal-installed discovers OwO core targets automatically.",
                        "omit target paths when passing --heal-installed.",
                        2,
                    )
                if args.identifier:
                    fail(
                        "--identifier cannot be combined with --heal-installed",
                        "each installed target uses its own canonical identifier.",
                        "omit --identifier when using --heal-installed.",
                        2,
                    )
                if args.entitlements or args.entitlements_if_missing:
                    fail(
                        "--entitlements and --entitlements-if-missing cannot be combined with --heal-installed",
                        "--heal-installed preserves each installed target's existing entitlements.",
                        "omit --entitlements / --entitlements-if-missing when using --heal-installed.",
                        2,
                    )
                heal_installed(adapter, options, args.owo_home, args.apps_dir)
                return 0
            if args.owo_home or args.apps_dir:
                fail(
                    "--owo-home and --apps-dir require --heal-installed",
                    "install discovery directories only apply to --heal-installed mode.",
                    "add --heal-installed or omit --owo-home / --apps-dir.",
                    2,
                )
            if not args.target:
                fail(
                    "missing target path",
                    "no binary or .app bundle path was provided.",
                    "run 'bash scripts/codesign-owo.sh [OPTIONS] <target-path>'.",
                    2,
                )
            target = Path(args.target.rstrip("/") or args.target)
            if not options.dry_run and not target.exists():
                fail(
                    f"signing target not found: {target}",
                    "path does not exist on disk.",
                    "build or stage the binary/.app bundle before invoking scripts/codesign-owo.sh.",
                )
            sign_target(adapter, target, options)
            return 0
        if args.command == "heal":
            options = _sign_options(args)
            heal_installed(adapter, options, args.owo_home, args.apps_dir)
            return 0
        if args.command == "verify":
            if args.dr:
                verify_dr_text(args.dr, args.identifier or "", args.team_id or "")
                print("ok: designated requirement")
                return 0
            if not args.product or not args.app:
                fail("verify requires --product and --app", "missing arguments.", "pass --product and --app.", 2)
            item = product(args.product)
            app = Path(args.app)
            import plistlib

            plist = plistlib.loads((app / "Contents" / "Info.plist").read_bytes())
            verify_bundle_layout(
                app,
                item,
                str(plist.get("CFBundleShortVersionString") or ""),
                str(plist.get("CFBundleVersion") or ""),
            )
            print(f"ok: verified {app}")
            return 0
        if args.command == "lint":
            if args.entitlements:
                lint_entitlements_file(Path(args.entitlements), args.zone)
            if args.app:
                lint_signed_artifact(Path(args.app))
            if args.adr0002:
                scan_adr0002(Path(args.adr0002))
            print("ok: lint")
            return 0
        fail("unknown command", f"got {args.command!r}.", "use package|sign|verify|lint|heal.", 2)
        return 2
    except PackagingError as exc:
        exc.emit()
        return exc.exit_code
