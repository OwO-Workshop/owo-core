#!/usr/bin/env python3
"""Unit and smoke tests for scripts/codesign-owo.sh, app packagers, and dev-watch.sh.

Runs hermetically without requiring any real signing certificate in Keychain by using
hermetic fake `security` and `codesign` shims on PATH, plus real `csreq` syntax validation
and real macOS `--allow-adhoc --identity -` signing smoke checks when available.
"""

from __future__ import annotations

import json
import os
import plistlib
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

ROOT_DIR = Path(__file__).resolve().parent.parent
CODESIGN_SCRIPT = ROOT_DIR / "scripts" / "codesign-owo.sh"
PKG_MUX_SCRIPT = ROOT_DIR / "scripts" / "package-mux-app.sh"
PKG_BUDDY_SCRIPT = ROOT_DIR / "scripts" / "package-buddy-app.sh"
DEV_WATCH_SCRIPT = ROOT_DIR / "scripts" / "dev-watch.sh"

TEAM_ID = "T3AM1D9876"
DEV_ID_HASH = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"
DEV_ID_NAME = f"Developer ID Application: OwO Test Org ({TEAM_ID})"
APPLE_DEV_HASH = "BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB"
APPLE_DEV_NAME = f"Apple Development: OwO Test Dev ({TEAM_ID})"
OWO_DEV_HASH = "CCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCC"
OWO_DEV_NAME = "OwO Dev"

ALL_CANONICAL_TARGETS = [
    ("OwO Mux.app", "dev.owo.mux"),
    ("owo-mux", "dev.owo.mux"),
    ("OwO Buddy.app", "dev.owo.buddy"),
    ("owo-buddy-app", "dev.owo.buddy"),
    ("owod", "dev.owo.owod"),
    ("owo", "dev.owo.cli"),
    ("owo-ptyd", "dev.owo.ptyd"),
    ("owo-authd", "dev.owo.authd"),
    ("owo-hw-broker", "dev.owo.hw-broker"),
    ("owo-stats", "dev.owo.stats"),
    ("owo-buddyd", "dev.owo.buddyd"),
    ("owo-updater", "dev.owo.updater"),
    ("owo-ssh-bridge", "dev.owo.ssh-bridge"),
    ("owo-auth-probe", "dev.owo.auth-probe"),
    ("OwO Macros.app", "dev.owo.macrosd"),
    ("owo-macrosd", "dev.owo.macrosd"),
    ("OwO Speak.app", "dev.owo-workshop.owo-speak"),
    ("owo-speak", "dev.owo-workshop.owo-speak"),
    ("OwO Frame.app", "dev.owo.frame"),
    ("owo-frame", "dev.owo.frame"),
]


def write_executable(path: Path, body: str) -> None:
    path.write_text(body, encoding="utf-8")
    os.chmod(path, 0o755)


def make_fake_toolchain(
    bin_dir: Path,
    log_path: Path,
    identities: list[tuple[str, str]],
    *,
    dvv_flags: str = "flags=0x10000(runtime)",
    dvv_identifier_override: str | None = None,
    dr_override: str | None = None,
) -> None:
    """Install fake `security` and `codesign` shims that log invocations to `log_path`."""
    lines = []
    for idx, (sha1, label) in enumerate(identities, start=1):
        lines.append(f'  {idx}) {sha1} "{label}"')
    lines.append(f"     {len(identities)} valid identities found")
    ident_output = "\n".join(lines)

    write_executable(
        bin_dir / "security",
        f"""#!/usr/bin/env python3
import sys
args = sys.argv[1:]
if args[:3] == ["find-identity", "-v", "-p"] and len(args) >= 4 and args[3] == "codesigning":
    print({ident_output!r})
    sys.exit(0)
if args[:1] == ["find-certificate"]:
    sys.exit(1)
sys.stderr.write(f"unexpected security args: {{args}}\\n")
sys.exit(1)
""",
    )

    state_path = bin_dir / "codesign_state.json"
    write_executable(
        bin_dir / "codesign",
        f"""#!/usr/bin/env python3
import json, pathlib, sys

log_path = pathlib.Path({str(log_path)!r})
state_path = pathlib.Path({str(state_path)!r})
args = sys.argv[1:]

with log_path.open("a", encoding="utf-8") as fh:
    fh.write(json.dumps(args) + "\\n")

if "--verify" in args:
    sys.exit(0)

if "-dvv" in args:
    state = json.loads(state_path.read_text(encoding="utf-8")) if state_path.is_file() else {{}}
    ident = {dvv_identifier_override!r} or state.get("identifier", "unknown")
    flags = {dvv_flags!r}
    sys.stderr.write(f"Executable={{args[-1]}}\\nIdentifier={{ident}}\\nCodeDirectory v=20500 size=100 {{flags}}\\n")
    sys.exit(0)

if "-d" in args and "-r-" in args:
    state = json.loads(state_path.read_text(encoding="utf-8")) if state_path.is_file() else {{}}
    dr = {dr_override!r}
    if dr is None:
        raw_req = state.get("requirements", "")
        dr = raw_req[1:] if raw_req.startswith("=") else raw_req
    sys.stdout.write(dr + "\\n")
    sys.exit(0)

# Sign invocation: record identifier and requirements for subsequent -dvv / -r- checks.
state = {{}}
for i, tok in enumerate(args):
    if tok in ("--identifier", "-i") and i + 1 < len(args):
        state["identifier"] = args[i + 1]
    elif tok in ("--requirements", "-r") and i + 1 < len(args):
        state["requirements"] = args[i + 1]
state_path.write_text(json.dumps(state), encoding="utf-8")
sys.exit(0)
""",
    )


def clean_env(extra_path: Path | None = None, **overrides: str) -> dict[str, str]:
    env = {
        "PATH": f"{extra_path}:{os.environ.get('PATH', '/usr/bin:/bin')}"
        if extra_path
        else os.environ.get("PATH", "/usr/bin:/bin"),
        "HOME": os.environ.get("HOME", "/tmp"),
    }
    for key, value in overrides.items():
        env[key] = value
    return env


class CodesignOwoTests(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = Path(tempfile.mkdtemp(prefix="owo-codesign-test-", dir="/tmp"))
        self.addCleanup(lambda: shutil.rmtree(self.tmp, ignore_errors=True))
        self.bin_dir = self.tmp / "fake-bin"
        self.bin_dir.mkdir()
        self.log_path = self.tmp / "codesign.jsonl"

    def make_target(self, name: str) -> Path:
        target = self.tmp / name
        if name.endswith(".app"):
            (target / "Contents" / "MacOS").mkdir(parents=True)
            exe = target / "Contents" / "MacOS" / "appbin"
            write_executable(exe, "#!/bin/sh\nexit 0\n")
        else:
            write_executable(target, "#!/bin/sh\nexit 0\n")
        return target

    def read_codesign_calls(self) -> list[list[str]]:
        if not self.log_path.is_file():
            return []
        return [
            json.loads(line)
            for line in self.log_path.read_text(encoding="utf-8").splitlines()
            if line.strip()
        ]

    def test_identity_resolution_precedence_and_fail_closed(self) -> None:
        target = self.make_target("owo-mux")

        # 1. Auto-detect prefers Developer ID Application over Apple Development.
        make_fake_toolchain(
            self.bin_dir,
            self.log_path,
            [
                (APPLE_DEV_HASH, APPLE_DEV_NAME),
                (DEV_ID_HASH, DEV_ID_NAME),
                (OWO_DEV_HASH, OWO_DEV_NAME),
            ],
        )
        res = subprocess.run(
            ["bash", str(CODESIGN_SCRIPT), str(target)],
            env=clean_env(self.bin_dir),
            capture_output=True,
            text=True,
        )
        self.assertEqual(res.returncode, 0, msg=res.stderr)
        sign_call = self.read_codesign_calls()[0]
        self.assertEqual(sign_call[sign_call.index("--sign") + 1], DEV_ID_HASH)

        # 2. OWO_DEV_CERT overrides auto-detection.
        self.log_path.unlink()
        res = subprocess.run(
            ["bash", str(CODESIGN_SCRIPT), str(target)],
            env=clean_env(self.bin_dir, OWO_DEV_CERT="Apple Development"),
            capture_output=True,
            text=True,
        )
        self.assertEqual(res.returncode, 0, msg=res.stderr)
        sign_call = self.read_codesign_calls()[0]
        self.assertEqual(sign_call[sign_call.index("--sign") + 1], APPLE_DEV_HASH)

        # 3. OWO_CODESIGN_IDENTITY overrides OWO_DEV_CERT.
        self.log_path.unlink()
        res = subprocess.run(
            ["bash", str(CODESIGN_SCRIPT), str(target)],
            env=clean_env(
                self.bin_dir,
                OWO_CODESIGN_IDENTITY="Developer ID Application",
                OWO_DEV_CERT="Apple Development",
            ),
            capture_output=True,
            text=True,
        )
        self.assertEqual(res.returncode, 0, msg=res.stderr)
        sign_call = self.read_codesign_calls()[0]
        self.assertEqual(sign_call[sign_call.index("--sign") + 1], DEV_ID_HASH)

        # 4. Falls back to Apple Development when Developer ID Application is absent.
        self.log_path.unlink()
        make_fake_toolchain(
            self.bin_dir,
            self.log_path,
            [(APPLE_DEV_HASH, APPLE_DEV_NAME)],
        )
        res = subprocess.run(
            ["bash", str(CODESIGN_SCRIPT), str(target)],
            env=clean_env(self.bin_dir),
            capture_output=True,
            text=True,
        )
        self.assertEqual(res.returncode, 0, msg=res.stderr)
        sign_call = self.read_codesign_calls()[0]
        self.assertEqual(sign_call[sign_call.index("--sign") + 1], APPLE_DEV_HASH)

        # 5. Never silently falls back to OwO Dev or ad-hoc "-" when Apple certs are absent.
        self.log_path.unlink()
        make_fake_toolchain(
            self.bin_dir,
            self.log_path,
            [(OWO_DEV_HASH, OWO_DEV_NAME)],
        )
        res = subprocess.run(
            ["bash", str(CODESIGN_SCRIPT), str(target)],
            env=clean_env(self.bin_dir),
            capture_output=True,
            text=True,
        )
        self.assertNotEqual(res.returncode, 0, "must fail closed without Apple cert or --allow-adhoc")
        self.assertEqual(self.read_codesign_calls(), [])

        # 6. Explicit OWO_CODESIGN_IDENTITY="-" is rejected unless --allow-adhoc is passed.
        res = subprocess.run(
            ["bash", str(CODESIGN_SCRIPT), str(target)],
            env=clean_env(self.bin_dir, OWO_CODESIGN_IDENTITY="-"),
            capture_output=True,
            text=True,
        )
        self.assertNotEqual(res.returncode, 0, "ad-hoc '-' must require --allow-adhoc")

        # 7. --allow-adhoc permits ad-hoc "-" with plain identifier DR (never anchor apple generic).
        res = subprocess.run(
            ["bash", str(CODESIGN_SCRIPT), "--allow-adhoc", str(target)],
            env=clean_env(self.bin_dir),
            capture_output=True,
            text=True,
        )
        self.assertEqual(res.returncode, 0, msg=res.stderr)
        sign_call = self.read_codesign_calls()[0]
        self.assertEqual(sign_call[sign_call.index("--sign") + 1], "-")
        self.assertEqual(
            sign_call[sign_call.index("--requirements") + 1],
            '=designated => identifier "dev.owo.mux"',
            "ad-hoc signature must never receive anchor apple generic or subject.OU",
        )

        # 8. Explicit non-Apple cert + --team-id never stamps Apple unified DR.
        self.log_path.unlink()
        res = subprocess.run(
            ["bash", str(CODESIGN_SCRIPT), "--identity", OWO_DEV_NAME, "--team-id", TEAM_ID, str(target)],
            env=clean_env(self.bin_dir),
            capture_output=True,
            text=True,
        )
        self.assertEqual(res.returncode, 0, msg=res.stderr)
        sign_call = self.read_codesign_calls()[0]
        self.assertEqual(
            sign_call[sign_call.index("--requirements") + 1],
            '=designated => identifier "dev.owo.mux"',
            "non-Apple cert must not receive Apple unified DR",
        )

    def test_sign_precedes_options_runtime_entitlements_and_timestamp(self) -> None:
        target = self.make_target("owod")
        make_fake_toolchain(self.bin_dir, self.log_path, [(DEV_ID_HASH, DEV_ID_NAME)])

        # Default preserves entitlements and uses --timestamp=none.
        res = subprocess.run(
            ["bash", str(CODESIGN_SCRIPT), str(target)],
            env=clean_env(self.bin_dir),
            capture_output=True,
            text=True,
        )
        self.assertEqual(res.returncode, 0, msg=res.stderr)
        sign_call = self.read_codesign_calls()[0]
        sign_idx = sign_call.index("--sign")
        opts_idx = sign_call.index("--options")
        self.assertLess(sign_idx, opts_idx, "--sign MUST precede --options runtime (macOS 15.7)")
        self.assertEqual(sign_call[opts_idx + 1], "runtime")
        self.assertIn("--timestamp=none", sign_call)
        self.assertIn("--preserve-metadata=entitlements", sign_call)
        self.assertNotIn("--entitlements", sign_call)

        # Explicit --entitlements + --timestamp switches flags cleanly.
        ent_plist = self.tmp / "entitlements.plist"
        ent_plist.write_text(
            '<?xml version="1.0" encoding="UTF-8"?><plist version="1.0"><dict/></plist>\n',
            encoding="utf-8",
        )
        self.log_path.unlink()
        res = subprocess.run(
            [
                "bash",
                str(CODESIGN_SCRIPT),
                "--timestamp",
                "--entitlements",
                str(ent_plist),
                str(target),
            ],
            env=clean_env(self.bin_dir),
            capture_output=True,
            text=True,
        )
        self.assertEqual(res.returncode, 0, msg=res.stderr)
        sign_call = self.read_codesign_calls()[0]
        self.assertIn("--timestamp", sign_call)
        self.assertNotIn("--timestamp=none", sign_call)
        self.assertIn("--entitlements", sign_call)
        self.assertEqual(sign_call[sign_call.index("--entitlements") + 1], str(ent_plist))
        self.assertNotIn("--preserve-metadata=entitlements", sign_call)

    def test_all_14_canonical_identifiers_and_unified_dr_csreq(self) -> None:
        make_fake_toolchain(self.bin_dir, self.log_path, [(DEV_ID_HASH, DEV_ID_NAME)])
        has_csreq = shutil.which("csreq") is not None

        # Verify all 18 canonical basename -> identifier mappings & unified DR via --dry-run.
        for basename, expected_id in ALL_CANONICAL_TARGETS:
            with self.subTest(dry_run_target=basename, expected_id=expected_id):
                target = self.make_target(basename)
                res = subprocess.run(
                    ["bash", str(CODESIGN_SCRIPT), "--dry-run", str(target)],
                    env=clean_env(self.bin_dir),
                    capture_output=True,
                    text=True,
                )
                self.assertEqual(res.returncode, 0, msg=res.stderr)
                self.assertIn(f"identifier={expected_id}", res.stdout)
                self.assertIn(f'dr==designated => identifier "{expected_id}"', res.stdout)
                self.assertIn("field.1.2.840.113635.100.6.2.6", res.stdout)
                self.assertIn("field.1.2.840.113635.100.6.2.1", res.stdout)

        # Full sign + strict verify + real csreq validation on a representative binary and .app.
        for basename, expected_id in [("owod", "dev.owo.owod"), ("OwO Mux.app", "dev.owo.mux")]:
            with self.subTest(full_sign_target=basename):
                self.log_path.unlink(missing_ok=True)
                target = self.tmp / basename
                res = subprocess.run(
                    ["bash", str(CODESIGN_SCRIPT), str(target)],
                    env=clean_env(self.bin_dir),
                    capture_output=True,
                    text=True,
                )
                self.assertEqual(res.returncode, 0, msg=res.stderr)
                calls = self.read_codesign_calls()
                sign_call = calls[0]
                self.assertEqual(sign_call[sign_call.index("--identifier") + 1], expected_id)
                req = sign_call[sign_call.index("--requirements") + 1]
                self.assertTrue(req.startswith("=designated => "), msg=req)
                expr = req[len("=designated => ") :]
                self.assertIn(f'identifier "{expected_id}"', expr)
                self.assertIn("anchor apple generic", expr)
                self.assertIn(f'certificate leaf[subject.OU] = "{TEAM_ID}"', expr)
                self.assertIn("field.1.2.840.113635.100.6.2.6", expr)
                self.assertIn("field.1.2.840.113635.100.6.1.13", expr)
                self.assertIn("field.1.2.840.113635.100.6.2.1", expr)
                self.assertIn("field.1.2.840.113635.100.6.1.2", expr)
                if has_csreq:
                    csreq_res = subprocess.run(
                        ["csreq", f"-r={expr}", "-t"],
                        capture_output=True,
                        text=True,
                    )
                    self.assertEqual(
                        csreq_res.returncode,
                        0,
                        msg=f"csreq rejected DR:\n{expr}\nstderr: {csreq_res.stderr}",
                    )
                self.assertTrue(
                    any("--verify" in c and "--deep" in c and "--strict" in c for c in calls),
                    msg=f"missing strict verify in {calls}",
                )
                self.assertTrue(any("-dvv" in c for c in calls))
                self.assertTrue(any("-d" in c and "-r-" in c for c in calls))

    def test_cli_edge_cases_whitespace_dotless_id_and_team_id_fallback(self) -> None:
        target = self.make_target("owo")
        make_fake_toolchain(self.bin_dir, self.log_path, [(DEV_ID_HASH, DEV_ID_NAME)])

        # Unknown temp filename fails closed without explicit --identifier.
        pid_tmp = self.make_target(".owo-mux.tmp.99999")
        res = subprocess.run(
            ["bash", str(CODESIGN_SCRIPT), str(pid_tmp)],
            env=clean_env(self.bin_dir),
            capture_output=True,
            text=True,
        )
        self.assertNotEqual(res.returncode, 0, "unknown temp filename must fail closed")

        # Whitespace-only OWO_CODESIGN_IDENTITY fails closed instead of auto-detecting.
        res = subprocess.run(
            ["bash", str(CODESIGN_SCRIPT), str(target)],
            env=clean_env(self.bin_dir, OWO_CODESIGN_IDENTITY="   "),
            capture_output=True,
            text=True,
        )
        self.assertNotEqual(res.returncode, 0, "whitespace-only identity must fail closed")

        # Duplicate target around `--` fails closed.
        res = subprocess.run(
            ["bash", str(CODESIGN_SCRIPT), str(target), "--", str(target)],
            env=clean_env(self.bin_dir),
            capture_output=True,
            text=True,
        )
        self.assertNotEqual(res.returncode, 0, "duplicate target around -- must fail closed")

        # Dotless identifier accepted even when codesign -d -r- decompiles unquoted `identifier owod`.
        make_fake_toolchain(
            self.bin_dir,
            self.log_path,
            [(DEV_ID_HASH, DEV_ID_NAME)],
            dr_override=(
                f"designated => identifier owod and anchor apple generic and "
                f"certificate leaf[subject.OU] = {TEAM_ID} and "
                f"(certificate 1[field.1.2.840.113635.100.6.2.6] and "
                f"certificate leaf[field.1.2.840.113635.100.6.1.13] or "
                f"certificate 1[field.1.2.840.113635.100.6.2.1] and "
                f"certificate leaf[field.1.2.840.113635.100.6.1.2])"
            ),
        )
        res = subprocess.run(
            ["bash", str(CODESIGN_SCRIPT), "--identifier", "owod", str(target)],
            env=clean_env(self.bin_dir),
            capture_output=True,
            text=True,
        )
        self.assertEqual(res.returncode, 0, msg=res.stderr)

        # Apple cert without (TEAMID) in CN fails without --team-id and succeeds with --team-id.
        make_fake_toolchain(
            self.bin_dir,
            self.log_path,
            [(DEV_ID_HASH, "Developer ID Application: No Paren Org")],
        )
        res = subprocess.run(
            ["bash", str(CODESIGN_SCRIPT), str(target)],
            env=clean_env(self.bin_dir),
            capture_output=True,
            text=True,
        )
        self.assertNotEqual(res.returncode, 0, "missing Team ID on Apple cert must fail closed")
        res = subprocess.run(
            ["bash", str(CODESIGN_SCRIPT), "--team-id", TEAM_ID, str(target)],
            env=clean_env(self.bin_dir),
            capture_output=True,
            text=True,
        )
        self.assertEqual(res.returncode, 0, msg=res.stderr)

    def test_ambiguous_identities_require_team_id(self) -> None:
        target = self.make_target("owo")
        make_fake_toolchain(
            self.bin_dir,
            self.log_path,
            [
                (DEV_ID_HASH, f"Developer ID Application: Org One ({TEAM_ID})"),
                ("DDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDD", "Developer ID Application: Org Two (OTHERTEAM1)"),
            ],
        )
        res = subprocess.run(
            ["bash", str(CODESIGN_SCRIPT), str(target)],
            env=clean_env(self.bin_dir),
            capture_output=True,
            text=True,
        )
        self.assertNotEqual(res.returncode, 0, "multiple matching identities must fail closed")

        res = subprocess.run(
            ["bash", str(CODESIGN_SCRIPT), "--team-id", TEAM_ID, str(target)],
            env=clean_env(self.bin_dir),
            capture_output=True,
            text=True,
        )
        self.assertEqual(res.returncode, 0, msg=res.stderr)
        sign_call = self.read_codesign_calls()[0]
        self.assertEqual(sign_call[sign_call.index("--sign") + 1], DEV_ID_HASH)

    def test_post_sign_verification_catches_missing_runtime_flag(self) -> None:
        target = self.make_target("owo")
        make_fake_toolchain(
            self.bin_dir,
            self.log_path,
            [(DEV_ID_HASH, DEV_ID_NAME)],
            dvv_flags="flags=0x0(none)",
        )
        res = subprocess.run(
            ["bash", str(CODESIGN_SCRIPT), str(target)],
            env=clean_env(self.bin_dir),
            capture_output=True,
            text=True,
        )
        self.assertNotEqual(res.returncode, 0, "must fail if post-sign -dvv lacks runtime flag")

    @unittest.skipUnless(sys.platform == "darwin" and shutil.which("codesign"), "macOS codesign smoke test")
    def test_real_macos_adhoc_smoke_sign_and_verify(self) -> None:
        real_target = self.tmp / "owo"
        shutil.copyfile("/usr/bin/true", real_target)
        os.chmod(real_target, 0o755)
        res = subprocess.run(
            ["bash", str(CODESIGN_SCRIPT), "--allow-adhoc", "--identity", "-", str(real_target)],
            env=clean_env(None),
            capture_output=True,
            text=True,
        )
        self.assertEqual(res.returncode, 0, msg=f"stdout={res.stdout}\nstderr={res.stderr}")
        dvv = subprocess.run(["codesign", "-dvv", str(real_target)], capture_output=True, text=True)
        self.assertEqual(dvv.returncode, 0, msg=dvv.stderr)
        self.assertIn("Identifier=dev.owo.cli", dvv.stderr)
        self.assertIn("runtime", dvv.stderr)
        dr = subprocess.run(["codesign", "-d", "-r-", str(real_target)], capture_output=True, text=True)
        self.assertEqual(dr.returncode, 0, msg=dr.stderr)
        self.assertIn('identifier "dev.owo.cli"', dr.stdout)
        self.assertNotIn("anchor apple generic", dr.stdout)
        self.assertNotIn("subject.OU", dr.stdout)

    def test_package_scripts_bundle_version_and_codesign_wiring(self) -> None:
        make_fake_toolchain(self.bin_dir, self.log_path, [(DEV_ID_HASH, DEV_ID_NAME)])
        # Fake otool for package-mux-app.sh Mach-O check on non-Mach-O test stub.
        write_executable(
            self.bin_dir / "otool",
            "#!/bin/sh\nprintf '%s:\\n\\t/usr/lib/libSystem.B.dylib (compatibility version 1.0.0)\\n' \"$2\"\n",
        )

        # package-mux-app.sh stays unsigned by default so legacy dev-swap.sh --no-sign callers do not break.
        mux_default_out = self.tmp / "out-mux-default"
        mux_default_out.mkdir()
        mux_bin = self.tmp / "bin-mux-default"
        write_executable(mux_bin, "#!/bin/sh\nexit 0\n")
        res = subprocess.run(
            ["bash", str(PKG_MUX_SCRIPT), "--out", str(mux_default_out), "--binary", str(mux_bin)],
            env=clean_env(self.bin_dir),
            capture_output=True,
            text=True,
        )
        self.assertEqual(res.returncode, 0, msg=f"stdout={res.stdout}\nstderr={res.stderr}")
        self.assertEqual(self.read_codesign_calls(), [], "package-mux-app.sh without --sign must not sign")

        for script, app_name, expected_id, sign_args in [
            (PKG_MUX_SCRIPT, "OwO Mux.app", "dev.owo.mux", ["--sign"]),
            (PKG_BUDDY_SCRIPT, "OwO Buddy.app", "dev.owo.buddy", []),
        ]:
            with self.subTest(script=script.name):
                out_dir = self.tmp / f"out-{expected_id}"
                out_dir.mkdir()
                res = subprocess.run(
                    [
                        "bash",
                        str(script),
                        "--out",
                        str(out_dir),
                        "--version",
                        "2.3.4",
                        "--bundle-version",
                        "20261216.1",
                        "--no-sign",
                    ],
                    env=clean_env(self.bin_dir),
                    capture_output=True,
                    text=True,
                )
                self.assertEqual(res.returncode, 0, msg=f"stdout={res.stdout}\nstderr={res.stderr}")
                plist = plistlib.loads((out_dir / app_name / "Contents/Info.plist").read_bytes())
                self.assertEqual(plist["CFBundleShortVersionString"], "2.3.4")
                self.assertEqual(plist["CFBundleVersion"], "20261216.1")
                self.assertEqual(plist["CFBundleIdentifier"], expected_id)

                # With real binary and signing enabled, invokes codesign-owo.sh.
                self.log_path.unlink(missing_ok=True)
                fake_bin = self.tmp / f"bin-{expected_id}"
                write_executable(fake_bin, "#!/bin/sh\nexit 0\n")
                res = subprocess.run(
                    [
                        "bash",
                        str(script),
                        "--out",
                        str(out_dir),
                        "--binary",
                        str(fake_bin),
                        "--version",
                        "2.3.4",
                        "--bundle-version",
                        "99",
                        *sign_args,
                    ],
                    env=clean_env(self.bin_dir),
                    capture_output=True,
                    text=True,
                )
                self.assertEqual(res.returncode, 0, msg=f"stdout={res.stdout}\nstderr={res.stderr}")
                calls = self.read_codesign_calls()
                self.assertTrue(calls, f"{script.name} did not invoke codesign via codesign-owo.sh")
                sign_call = calls[0]
                self.assertLess(sign_call.index("--sign"), sign_call.index("--options"))
                self.assertEqual(sign_call[sign_call.index("--identifier") + 1], expected_id)
                self.assertEqual(sign_call[-1], str(out_dir / app_name))

    def test_dev_watch_respects_owo_home_and_drops_owo_dev_default(self) -> None:
        custom_home = self.tmp / "custom-owo-home"
        res = subprocess.run(
            ["bash", str(DEV_WATCH_SCRIPT), "--dry-run"],
            env=clean_env(None, OWO_HOME=str(custom_home)),
            capture_output=True,
            text=True,
        )
        self.assertEqual(res.returncode, 0, msg=res.stderr)
        self.assertIn(f"{custom_home}/global/releases/current/owo-mux", res.stdout)
        script_text = DEV_WATCH_SCRIPT.read_text(encoding="utf-8")
        self.assertNotIn("OwO Dev", script_text)
        self.assertNotIn(".owo-mux.tmp.$$", script_text)
        self.assertIn("codesign-owo.sh", script_text)


if __name__ == "__main__":
    unittest.main()
