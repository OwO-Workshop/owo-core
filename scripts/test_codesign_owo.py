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
    ("OwO Pty.app", "dev.owo.ptyd"),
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
    ("OwO Print.app", "dev.owo.printd"),
    ("owo-printd", "dev.owo.printd"),
    ("OwO OSRS.app", "dev.owo.osrsd"),
    ("owo-osrsd", "dev.owo.osrsd"),
    ("dev.owo-workshop.owo-core-xpc.xpc", "dev.owo-workshop.owo-core-xpc"),
    ("owo-core-xpc", "dev.owo-workshop.owo-core-xpc"),
    (
        "dev.owo-workshop.owo-speak.camera-extension.systemextension",
        "dev.owo-workshop.owo-speak.camera-extension",
    ),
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
    dvv_team_override: str | None = None,
    dr_override: str | None = None,
    dr_stderr_override: str | None = None,
    cert_ous: dict[str, str] | None = None,
    openssl_format: str = "libressl",
    verify_fail_on_v: bool = False,
    preexisting_state: dict[str, dict[str, object]] | None = None,
) -> None:
    """Install fake `security`, `openssl`, and `codesign` shims that log invocations to `log_path`."""
    lines = []
    for idx, (sha1, label) in enumerate(identities, start=1):
        lines.append(f'  {idx}) {sha1} "{label}"')
    lines.append(f"     {len(identities)} valid identities found")
    ident_output = "\n".join(lines)
    cert_ous_map = {k.upper(): v for k, v in (cert_ous or {}).items()}
    ident_cn_by_sha = {sha1.upper(): label for sha1, label in identities}

    write_executable(
        bin_dir / "security",
        f"""#!/usr/bin/env python3
import base64, sys
args = sys.argv[1:]
ident_cn_by_sha = {ident_cn_by_sha!r}
cert_ous = {cert_ous_map!r}
if args[:3] == ["find-identity", "-v", "-p"] and len(args) >= 4 and args[3] == "codesigning":
    print({ident_output!r})
    sys.exit(0)
if args[:1] == ["find-certificate"]:
    cn_filter = None
    if "-c" in args:
        idx = args.index("-c")
        if idx + 1 < len(args):
            cn_filter = args[idx + 1]
    out_blocks = []
    for sha, cn in ident_cn_by_sha.items():
        if cn_filter and cn_filter not in cn:
            continue
        if sha not in cert_ous:
            continue
        payload = base64.b64encode(f"CN={{cn}}|OU={{cert_ous[sha]}}".encode("utf-8")).decode("ascii")
        out_blocks.append(
            f"SHA-1 hash: {{sha}}\\n-----BEGIN CERTIFICATE-----\\n{{payload}}\\n-----END CERTIFICATE-----\\n"
        )
    if out_blocks:
        sys.stdout.write("".join(out_blocks))
        sys.exit(0)
    sys.exit(1)
sys.stderr.write(f"unexpected security args: {{args}}\\n")
sys.exit(1)
""",
    )

    if cert_ous_map:
        write_executable(
            bin_dir / "openssl",
            f"""#!/usr/bin/env python3
import base64, sys
args = sys.argv[1:]
fmt = {openssl_format!r}
if args[:3] == ["x509", "-noout", "-subject"]:
    pem = sys.stdin.read()
    body = "".join(
        line.strip()
        for line in pem.splitlines()
        if line.strip() and not line.startswith("-----")
    )
    decoded = base64.b64decode(body).decode("utf-8")
    parts = dict(item.split("=", 1) for item in decoded.split("|") if "=" in item)
    cn = parts.get("CN", "")
    ou = parts.get("OU", "")
    if fmt == "openssl3":
        print(f"subject=UID = USER123456, CN = {{cn}}, OU = {{ou}}, O = OwO Test Org, C = US")
    elif fmt == "leading_ou":
        print(f"subject=OU = {{ou}}, CN = {{cn}}, O = OwO Test Org, C = US")
    else:
        print(f"subject= /UID=USER123456/CN={{cn}}/OU={{ou}}/O=OwO Test Org/C=US")
    sys.exit(0)
sys.stderr.write(f"unexpected openssl args: {{args}}\\n")
sys.exit(1)
""",
        )

    state_path = bin_dir / "codesign_state.json"
    init_state: dict[str, dict[str, object]] = {}
    for target_key, entry in (preexisting_state or {}).items():
        init_state[str(Path(target_key).resolve())] = dict(entry)
    state_path.write_text(json.dumps(init_state), encoding="utf-8")

    write_executable(
        bin_dir / "codesign",
        f"""#!/usr/bin/env python3
import json, pathlib, re, sys

log_path = pathlib.Path({str(log_path)!r})
state_path = pathlib.Path({str(state_path)!r})
cert_ous = {cert_ous_map!r}
ident_cn_by_sha = {ident_cn_by_sha!r}
args = sys.argv[1:]

with log_path.open("a", encoding="utf-8") as fh:
    fh.write(json.dumps(args) + "\\n")

target_key = str(pathlib.Path(args[-1]).resolve()) if args else ""

def load_all():
    if not state_path.is_file():
        return {{}}
    return json.loads(state_path.read_text(encoding="utf-8"))

def get_entry():
    data = load_all()
    return data.get(target_key, data.get("_last", {{}}))

if "--verify" in args:
    entry = get_entry()
    has_v = any(tok == "-v" or tok == "--verbose" or (tok.startswith("-v") and tok[1:] == "v" * (len(tok) - 1)) for tok in args)
    if has_v and ({verify_fail_on_v!r} or entry.get("verify_v_fail")):
        sys.stderr.write(f"{{args[-1]}}: valid on disk\\n{{args[-1]}}: does not satisfy its designated Requirement\\n")
        sys.exit(3)
    if entry.get("verify_fail"):
        sys.stderr.write(f"{{args[-1]}}: invalid signature\\n")
        sys.exit(1)
    sys.exit(0)

if "-dvv" in args:
    entry = get_entry()
    ident = {dvv_identifier_override!r} or entry.get("identifier", "unknown")
    flags = entry.get("flags", {dvv_flags!r})
    team = {dvv_team_override!r}
    if team is None:
        team = entry.get("team_id")
    team_line = f"TeamIdentifier={{team}}\\n" if team else "TeamIdentifier=not set\\n"
    sys.stderr.write(f"Executable={{args[-1]}}\\nIdentifier={{ident}}\\nCodeDirectory v=20500 size=100 {{flags}}\\n{{team_line}}")
    sys.exit(0)

if "-d" in args and "--entitlements" in args:
    entry = get_entry()
    ent = entry.get("entitlements")
    if ent:
        import plistlib
        sys.stdout.write(plistlib.dumps(ent, fmt=plistlib.FMT_XML).decode("utf-8"))
    sys.exit(0)

if "-d" in args and "-r-" in args:
    entry = get_entry()
    dr = {dr_override!r}
    if dr is None:
        raw_req = entry.get("requirements", "")
        dr = raw_req[1:] if raw_req.startswith("=") else raw_req
    dr_stderr = {dr_stderr_override!r}
    if dr_stderr is None:
        dr_stderr = entry.get("dr_stderr", f"Executable={{args[-1]}}\\n")
    if dr_stderr:
        sys.stderr.write(dr_stderr)
    sys.stdout.write(dr + "\\n")
    sys.exit(0)

# Sign invocation: record identifier, team_id, requirements, and entitlements for subsequent checks.
prev_entry = get_entry()
entry = {{}}
sign_id = ""
for i, tok in enumerate(args):
    if tok in ("--identifier", "-i") and i + 1 < len(args):
        entry["identifier"] = args[i + 1]
    elif tok in ("--requirements", "-r") and i + 1 < len(args):
        entry["requirements"] = args[i + 1]
    elif tok in ("--sign", "-s") and i + 1 < len(args):
        sign_id = args[i + 1]
    elif tok == "--entitlements" and i + 1 < len(args):
        import plistlib
        ent_p = pathlib.Path(args[i + 1])
        if ent_p.is_file():
            entry["entitlements"] = plistlib.loads(ent_p.read_bytes())
    elif tok == "--preserve-metadata=entitlements" and "entitlements" in prev_entry:
        entry["entitlements"] = prev_entry["entitlements"]

if sign_id != "-":
    sha_upper = sign_id.upper()
    if sha_upper in cert_ous:
        entry["team_id"] = cert_ous[sha_upper]
    else:
        cn = ident_cn_by_sha.get(sha_upper, sign_id)
        m = re.search(r"\\(([A-Z0-9]{{10}})\\)\\s*$", cn)
        if m:
            entry["team_id"] = m.group(1)
        elif "subject.OU" in entry.get("requirements", ""):
            m_ou = re.search(r'subject\\.OU\\]\\s*=\\s*"?([A-Z0-9]{{10}})"?', entry["requirements"])
            if m_ou:
                entry["team_id"] = m_ou.group(1)

data = load_all()
data[target_key] = entry
data["_last"] = entry
state_path.write_text(json.dumps(data), encoding="utf-8")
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
        if name.endswith((".app", ".xpc", ".systemextension")):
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
            cert_ous={APPLE_DEV_HASH: TEAM_ID, DEV_ID_HASH: TEAM_ID},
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
            cert_ous={APPLE_DEV_HASH: TEAM_ID},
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

        # 8. Explicit "OwO Dev" fails closed without --allow-adhoc; with --allow-adhoc + --team-id it never stamps Apple unified DR.
        self.log_path.unlink()
        res_owodev_reject = subprocess.run(
            ["bash", str(CODESIGN_SCRIPT), "--identity", OWO_DEV_NAME, "--team-id", TEAM_ID, str(target)],
            env=clean_env(self.bin_dir),
            capture_output=True,
            text=True,
        )
        self.assertNotEqual(res_owodev_reject.returncode, 0, "OwO Dev must fail closed without --allow-adhoc")
        self.assertIn("--allow-adhoc", res_owodev_reject.stderr)
        res = subprocess.run(
            ["bash", str(CODESIGN_SCRIPT), "--allow-adhoc", "--identity", OWO_DEV_NAME, "--team-id", TEAM_ID, str(target)],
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
        make_fake_toolchain(
            self.bin_dir,
            self.log_path,
            [(DEV_ID_HASH, DEV_ID_NAME), (APPLE_DEV_HASH, APPLE_DEV_NAME)],
            cert_ous={DEV_ID_HASH: TEAM_ID, APPLE_DEV_HASH: TEAM_ID},
        )

        # Developer ID Application auto-enables --timestamp and preserves entitlements by default.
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
        self.assertIn("--timestamp", sign_call)
        self.assertNotIn("--timestamp=none", sign_call)
        self.assertIn("--preserve-metadata=entitlements", sign_call)
        self.assertNotIn("--entitlements", sign_call)

        # --no-timestamp overrides Developer ID auto-timestamp.
        self.log_path.unlink()
        res = subprocess.run(
            ["bash", str(CODESIGN_SCRIPT), "--no-timestamp", str(target)],
            env=clean_env(self.bin_dir),
            capture_output=True,
            text=True,
        )
        self.assertEqual(res.returncode, 0, msg=res.stderr)
        sign_call = self.read_codesign_calls()[0]
        self.assertIn("--timestamp=none", sign_call)
        self.assertNotIn("--timestamp", sign_call)

        # Apple Development defaults to --timestamp=none, and --timestamp opts in.
        self.log_path.unlink()
        res = subprocess.run(
            ["bash", str(CODESIGN_SCRIPT), "--identity", "Apple Development", str(target)],
            env=clean_env(self.bin_dir),
            capture_output=True,
            text=True,
        )
        self.assertEqual(res.returncode, 0, msg=res.stderr)
        sign_call = self.read_codesign_calls()[0]
        self.assertIn("--timestamp=none", sign_call)

        # Explicit --entitlements + --timestamp switches flags cleanly on Apple Development.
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
                "--identity",
                "Apple Development",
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

    def test_team_id_env_fallbacks_and_entitlements_if_missing(self) -> None:
        target = self.make_target("dev.owo-workshop.owo-speak.camera-extension.systemextension")
        make_fake_toolchain(
            self.bin_dir,
            self.log_path,
            [(DEV_ID_HASH, "Developer ID Application: No Paren Org")],
        )

        # OWO_DEVELOPMENT_TEAM and APPLE_TEAM_ID fallbacks resolve Team ID in precedence order.
        for env_overrides, expected_team in [
            ({"APPLE_TEAM_ID": "APPLETEAM1"}, "APPLETEAM1"),
            ({"APPLE_TEAM_ID": "APPLETEAM1", "OWO_DEVELOPMENT_TEAM": "DEVTEAM002"}, "DEVTEAM002"),
            (
                {
                    "APPLE_TEAM_ID": "APPLETEAM1",
                    "OWO_DEVELOPMENT_TEAM": "DEVTEAM002",
                    "OWO_TEAM_ID": TEAM_ID,
                },
                TEAM_ID,
            ),
        ]:
            with self.subTest(env_overrides=env_overrides):
                res = subprocess.run(
                    ["bash", str(CODESIGN_SCRIPT), "--dry-run", str(target)],
                    env=clean_env(self.bin_dir, **env_overrides),
                    capture_output=True,
                    text=True,
                )
                self.assertEqual(res.returncode, 0, msg=res.stderr)
                self.assertIn(f"team_id={expected_team}", res.stdout)

        # --entitlements-if-missing applies fallback plist when target lacks entitlements,
        # and switches to --preserve-metadata=entitlements when target already has entitlements.
        fallback_ent = self.tmp / "fallback.entitlements"
        with fallback_ent.open("wb") as fh:
            plistlib.dump({"com.apple.developer.system-extension.install": True}, fh)

        make_fake_toolchain(
            self.bin_dir,
            self.log_path,
            [(DEV_ID_HASH, DEV_ID_NAME)],
            cert_ous={DEV_ID_HASH: TEAM_ID},
        )
        res_apply = subprocess.run(
            [
                "bash",
                str(CODESIGN_SCRIPT),
                "--entitlements-if-missing",
                str(fallback_ent),
                str(target),
            ],
            env=clean_env(self.bin_dir),
            capture_output=True,
            text=True,
        )
        self.assertEqual(res_apply.returncode, 0, msg=res_apply.stderr)
        sign_calls = [c for c in self.read_codesign_calls() if "--sign" in c]
        self.assertEqual(len(sign_calls), 1)
        self.assertIn("--entitlements", sign_calls[0])
        self.assertEqual(sign_calls[0][sign_calls[0].index("--entitlements") + 1], str(fallback_ent))

        # Re-signing the same target (which now has entitlements recorded) must preserve them.
        self.log_path.unlink()
        res_preserve = subprocess.run(
            [
                "bash",
                str(CODESIGN_SCRIPT),
                "--entitlements-if-missing",
                str(fallback_ent),
                str(target),
            ],
            env=clean_env(self.bin_dir),
            capture_output=True,
            text=True,
        )
        self.assertEqual(res_preserve.returncode, 0, msg=res_preserve.stderr)
        sign_calls = [c for c in self.read_codesign_calls() if "--sign" in c]
        self.assertEqual(len(sign_calls), 1)
        self.assertIn("--preserve-metadata=entitlements", sign_calls[0])
        self.assertNotIn("--entitlements", sign_calls[0])

        # Mutual exclusion with --entitlements and missing file must fail closed.
        for bad_args in (
            ["--entitlements", str(fallback_ent), "--entitlements-if-missing", str(fallback_ent), str(target)],
            ["--entitlements-if-missing", str(self.tmp / "does-not-exist.plist"), str(target)],
            ["--heal-installed", "--entitlements-if-missing", str(fallback_ent)],
        ):
            bad_res = subprocess.run(
                ["bash", str(CODESIGN_SCRIPT), *bad_args],
                env=clean_env(self.bin_dir),
                capture_output=True,
                text=True,
            )
            self.assertNotEqual(bad_res.returncode, 0, f"expected failure for {bad_args}")

    def test_workspace_app_packagers_delegate_to_codesign_owo(self) -> None:
        make_fake_toolchain(
            self.bin_dir,
            self.log_path,
            [(DEV_ID_HASH, DEV_ID_NAME)],
            cert_ous={DEV_ID_HASH: TEAM_ID},
        )
        for script_rel, app_name, expected_id in [
            ("apps/owo-print/scripts/package-app.sh", "OwO Print.app", "dev.owo.printd"),
            ("apps/owo-osrs/scripts/package-app.sh", "OwO OSRS.app", "dev.owo.osrsd"),
        ]:
            script_path = ROOT_DIR / script_rel
            with self.subTest(script=script_rel):
                self.log_path.unlink(missing_ok=True)
                out_dir = self.tmp / f"out-{expected_id}"
                out_dir.mkdir()
                fake_bin = self.tmp / f"bin-{expected_id}"
                write_executable(fake_bin, "#!/bin/sh\nexit 0\n")
                res = subprocess.run(
                    [
                        "bash",
                        str(script_path),
                        "--out",
                        str(out_dir),
                        "--binary",
                        str(fake_bin),
                        "--version",
                        "2.0.0",
                        "--bundle-version",
                        "20261224.1",
                        "--sign",
                    ],
                    env=clean_env(self.bin_dir),
                    capture_output=True,
                    text=True,
                )
                self.assertEqual(res.returncode, 0, msg=f"stdout={res.stdout}\nstderr={res.stderr}")
                sign_calls = [c for c in self.read_codesign_calls() if "--sign" in c]
                self.assertEqual(len(sign_calls), 1, msg=f"expected 1 sign call, got {sign_calls}")
                self.assertEqual(sign_calls[0][sign_calls[0].index("--identifier") + 1], expected_id)
                self.assertIn("--timestamp", sign_calls[0])
                self.assertEqual(sign_calls[0][-1], str(out_dir / app_name))

    def test_all_14_canonical_identifiers_and_unified_dr_csreq(self) -> None:
        make_fake_toolchain(self.bin_dir, self.log_path, [(DEV_ID_HASH, DEV_ID_NAME)])
        has_csreq = shutil.which("csreq") is not None

        # Verify all canonical basename -> identifier mappings & unified DR via --dry-run.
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

    def test_subject_ou_extracted_before_cn_parenthetical(self) -> None:
        """Issue #444: X.509 subject.OU MUST take precedence over Apple Development CN user ID."""
        target = self.make_target("owo-mux")
        user_id_in_cn = "USER654321"
        real_team_ou = TEAM_ID
        apple_dev_cn = f"Apple Development: Test Developer ({user_id_in_cn})"

        for fmt in ("libressl", "openssl3", "leading_ou"):
            with self.subTest(openssl_format=fmt):
                self.log_path.unlink(missing_ok=True)
                make_fake_toolchain(
                    self.bin_dir,
                    self.log_path,
                    [(APPLE_DEV_HASH, apple_dev_cn)],
                    cert_ous={APPLE_DEV_HASH: real_team_ou},
                    openssl_format=fmt,
                )
                res = subprocess.run(
                    ["bash", str(CODESIGN_SCRIPT), str(target)],
                    env=clean_env(self.bin_dir),
                    capture_output=True,
                    text=True,
                )
                self.assertEqual(res.returncode, 0, msg=res.stderr)
                sign_call = self.read_codesign_calls()[0]
                req = sign_call[sign_call.index("--requirements") + 1]
                self.assertIn(f'certificate leaf[subject.OU] = "{real_team_ou}"', req)
                self.assertNotIn(user_id_in_cn, req)

                # --team-id <real_team_ou> must also match via X.509 subject.OU even though CN has user_id.
                self.log_path.unlink(missing_ok=True)
                res_filtered = subprocess.run(
                    ["bash", str(CODESIGN_SCRIPT), "--team-id", real_team_ou, "--dry-run", str(target)],
                    env=clean_env(self.bin_dir),
                    capture_output=True,
                    text=True,
                )
                self.assertEqual(res_filtered.returncode, 0, msg=res_filtered.stderr)
                self.assertIn(f"team_id={real_team_ou}", res_filtered.stdout)

        # Apple Development cert with unavailable X.509 cert MUST fail closed rather than
        # falling back to the personal User ID inside the CN parenthetical.
        self.log_path.unlink(missing_ok=True)
        make_fake_toolchain(
            self.bin_dir,
            self.log_path,
            [(APPLE_DEV_HASH, apple_dev_cn)],
        )
        res_no_cert = subprocess.run(
            ["bash", str(CODESIGN_SCRIPT), "--dry-run", str(target)],
            env=clean_env(self.bin_dir),
            capture_output=True,
            text=True,
        )
        self.assertNotEqual(res_no_cert.returncode, 0, "Apple Development cert must not fall back to CN User ID")

    def test_post_sign_verification_requires_verbose_v_and_dr_ou_matches_team_id(self) -> None:
        """Issue #444: post-sign verify must pass -v and fail closed when DR OU != TeamIdentifier."""
        target = self.make_target("owod")
        real_team_ou = TEAM_ID
        wrong_ou = "USER654321"

        # 1. Verify invocation MUST include -v and fail when -v fails (even if non-verbose passes).
        make_fake_toolchain(
            self.bin_dir,
            self.log_path,
            [(APPLE_DEV_HASH, f"Apple Development: Test ({wrong_ou})")],
            cert_ous={APPLE_DEV_HASH: real_team_ou},
            verify_fail_on_v=True,
        )
        res = subprocess.run(
            ["bash", str(CODESIGN_SCRIPT), str(target)],
            env=clean_env(self.bin_dir),
            capture_output=True,
            text=True,
        )
        self.assertNotEqual(res.returncode, 0, "must fail closed when codesign --verify -v fails")
        verify_calls = [c for c in self.read_codesign_calls() if "--verify" in c]
        self.assertTrue(
            any("--deep" in c and "--strict" in c and "-v" in c for c in verify_calls),
            msg=f"expected --verify --deep --strict -v in {verify_calls}",
        )

        # 2. Fail closed when DR subject.OU disagrees with TeamIdentifier from codesign -dvv.
        self.log_path.unlink(missing_ok=True)
        make_fake_toolchain(
            self.bin_dir,
            self.log_path,
            [(DEV_ID_HASH, f"Developer ID Application: Test Org ({real_team_ou})")],
            cert_ous={DEV_ID_HASH: real_team_ou},
            dvv_team_override=real_team_ou,
            dr_override=(
                f'designated => identifier "dev.owo.owod" and anchor apple generic and '
                f'certificate leaf[subject.OU] = "{wrong_ou}" and '
                f'(certificate 1[field.1.2.840.113635.100.6.2.6] and '
                f'certificate leaf[field.1.2.840.113635.100.6.1.13] or '
                f'certificate 1[field.1.2.840.113635.100.6.2.1] and '
                f'certificate leaf[field.1.2.840.113635.100.6.1.2])'
            ),
        )
        res_mismatch = subprocess.run(
            ["bash", str(CODESIGN_SCRIPT), str(target)],
            env=clean_env(self.bin_dir),
            capture_output=True,
            text=True,
        )
        self.assertNotEqual(res_mismatch.returncode, 0, "must fail closed when DR OU != TeamIdentifier")

        # 3. Fail closed when DR contains an extra malformed subject.OU clause.
        self.log_path.unlink(missing_ok=True)
        make_fake_toolchain(
            self.bin_dir,
            self.log_path,
            [(DEV_ID_HASH, f"Developer ID Application: Test Org ({real_team_ou})")],
            cert_ous={DEV_ID_HASH: real_team_ou},
            dvv_team_override=real_team_ou,
            dr_override=(
                f'designated => identifier "dev.owo.owod" and anchor apple generic and '
                f'certificate leaf[subject.OU] = "{real_team_ou}" or certificate leaf[subject.OU] = "" and '
                f'(certificate 1[field.1.2.840.113635.100.6.2.6] and '
                f'certificate leaf[field.1.2.840.113635.100.6.1.13] or '
                f'certificate 1[field.1.2.840.113635.100.6.2.1] and '
                f'certificate leaf[field.1.2.840.113635.100.6.1.2])'
            ),
        )
        res_malformed = subprocess.run(
            ["bash", str(CODESIGN_SCRIPT), str(target)],
            env=clean_env(self.bin_dir),
            capture_output=True,
            text=True,
        )
        self.assertNotEqual(res_malformed.returncode, 0, "must fail closed on malformed extra subject.OU clause")

    def test_heal_installed_repairs_legacy_broken_installs_safely(self) -> None:
        """Issue #444: --heal-installed safely repairs legacy DR-mismatched targets and skips healthy ones."""
        real_team_ou = TEAM_ID
        wrong_ou = "USER654321"

        owo_home = self.tmp / "owo-home"
        rel_dir = owo_home / "global" / "releases" / "20261222T000000Z"
        (rel_dir / "bin").mkdir(parents=True)
        (rel_dir / "libexec").mkdir(parents=True)
        (owo_home / "global" / "releases" / "current").symlink_to(rel_dir.name)
        apps_dir = self.tmp / "Applications"
        apps_dir.mkdir()

        healthy_owo = rel_dir / "bin" / "owo"
        broken_owod = rel_dir / "bin" / "owod"
        no_runtime_stats = rel_dir / "libexec" / "owo-stats"
        broken_mux = apps_dir / "OwO Mux.app"
        write_executable(healthy_owo, "#!/bin/sh\nexit 0\n")
        write_executable(broken_owod, "#!/bin/sh\nexit 0\n")
        write_executable(no_runtime_stats, "#!/bin/sh\nexit 0\n")
        (broken_mux / "Contents" / "MacOS").mkdir(parents=True)
        write_executable(broken_mux / "Contents" / "MacOS" / "owo-mux", "#!/bin/sh\nexit 0\n")

        valid_dr = (
            f'=designated => identifier "dev.owo.cli" and anchor apple generic and '
            f'certificate leaf[subject.OU] = "{real_team_ou}" and '
            f'(certificate 1[field.1.2.840.113635.100.6.2.6] and '
            f'certificate leaf[field.1.2.840.113635.100.6.1.13] or '
            f'certificate 1[field.1.2.840.113635.100.6.2.1] and '
            f'certificate leaf[field.1.2.840.113635.100.6.1.2])'
        )
        broken_dr_owod = valid_dr.replace("dev.owo.cli", "dev.owo.owod").replace(real_team_ou, wrong_ou)
        broken_dr_mux = valid_dr.replace("dev.owo.cli", "dev.owo.mux").replace(real_team_ou, wrong_ou)
        stats_dr = valid_dr.replace("dev.owo.cli", "dev.owo.stats")

        preexisting = {
            str(healthy_owo): {
                "identifier": "dev.owo.cli",
                "team_id": real_team_ou,
                "requirements": valid_dr,
                "verify_v_fail": False,
            },
            str(broken_owod): {
                "identifier": "dev.owo.owod",
                "team_id": real_team_ou,
                "requirements": broken_dr_owod,
                "verify_v_fail": True,
            },
            str(no_runtime_stats): {
                "identifier": "dev.owo.stats",
                "team_id": real_team_ou,
                "requirements": stats_dr,
                "flags": "flags=0x0(none)",
                "verify_v_fail": False,
            },
            str(broken_mux): {
                "identifier": "dev.owo.mux",
                "team_id": real_team_ou,
                "requirements": broken_dr_mux,
                "verify_v_fail": True,
            },
        }
        make_fake_toolchain(
            self.bin_dir,
            self.log_path,
            [(APPLE_DEV_HASH, f"Apple Development: Test ({wrong_ou})")],
            cert_ous={APPLE_DEV_HASH: real_team_ou},
            preexisting_state=preexisting,
        )

        # --owo-home without --heal-installed must fail closed.
        res_flag = subprocess.run(
            ["bash", str(CODESIGN_SCRIPT), "--owo-home", str(owo_home), str(healthy_owo)],
            env=clean_env(self.bin_dir),
            capture_output=True,
            text=True,
        )
        self.assertNotEqual(res_flag.returncode, 0, "--owo-home without --heal-installed must fail closed")

        # Dry-run reports targets to heal without signing anything.
        self.log_path.unlink(missing_ok=True)
        res_dry = subprocess.run(
            [
                "bash",
                str(CODESIGN_SCRIPT),
                "--heal-installed",
                "--owo-home",
                str(owo_home),
                "--apps-dir",
                str(apps_dir),
                "--dry-run",
            ],
            env=clean_env(self.bin_dir),
            capture_output=True,
            text=True,
        )
        self.assertEqual(res_dry.returncode, 0, msg=res_dry.stderr)
        self.assertFalse(any("--sign" in c for c in self.read_codesign_calls()))

        # Real heal re-signs broken_owod, broken_mux, and no_runtime_stats, leaving healthy_owo untouched.
        self.log_path.unlink(missing_ok=True)
        res_heal = subprocess.run(
            [
                "bash",
                str(CODESIGN_SCRIPT),
                "--heal-installed",
                "--owo-home",
                str(owo_home),
                "--apps-dir",
                str(apps_dir),
            ],
            env=clean_env(self.bin_dir),
            capture_output=True,
            text=True,
        )
        self.assertEqual(res_heal.returncode, 0, msg=f"stdout={res_heal.stdout}\nstderr={res_heal.stderr}")
        signed_paths = [str(Path(c[-1]).resolve()) for c in self.read_codesign_calls() if "--sign" in c]
        self.assertNotIn(str(healthy_owo.resolve()), signed_paths)
        self.assertIn(str(broken_owod.resolve()), signed_paths)
        self.assertIn(str(no_runtime_stats.resolve()), signed_paths)
        self.assertIn(str(broken_mux.resolve()), signed_paths)
        self.assertIn("healed=3", res_heal.stdout)
        self.assertIn("already_ok=1", res_heal.stdout)

        # Cross-team installed binary MUST fail closed during --heal-installed.
        foreign_bin = rel_dir / "libexec" / "owo-ptyd"
        write_executable(foreign_bin, "#!/bin/sh\nexit 0\n")
        preexisting[str(foreign_bin)] = {
            "identifier": "dev.owo.ptyd",
            "team_id": "FOREIGN999",
            "requirements": broken_dr_owod.replace("dev.owo.owod", "dev.owo.ptyd"),
            "verify_v_fail": True,
        }
        make_fake_toolchain(
            self.bin_dir,
            self.log_path,
            [(APPLE_DEV_HASH, f"Apple Development: Test ({wrong_ou})")],
            cert_ous={APPLE_DEV_HASH: real_team_ou},
            preexisting_state=preexisting,
        )
        res_foreign = subprocess.run(
            [
                "bash",
                str(CODESIGN_SCRIPT),
                "--heal-installed",
                "--owo-home",
                str(owo_home),
                "--apps-dir",
                str(apps_dir),
            ],
            env=clean_env(self.bin_dir),
            capture_output=True,
            text=True,
        )
        self.assertNotEqual(res_foreign.returncode, 0, "must refuse cross-team re-sign during heal")
        foreign_bin.unlink()

        # Tampered binary (on-disk cryptographic seal invalid) MUST fail closed during --heal-installed.
        tampered_bin = rel_dir / "libexec" / "owo-authd"
        write_executable(tampered_bin, "#!/bin/sh\nexit 0\n")
        preexisting[str(tampered_bin)] = {
            "identifier": "dev.owo.authd",
            "team_id": real_team_ou,
            "requirements": broken_dr_owod.replace("dev.owo.owod", "dev.owo.authd"),
            "verify_fail": True,
            "verify_v_fail": True,
        }
        make_fake_toolchain(
            self.bin_dir,
            self.log_path,
            [(APPLE_DEV_HASH, f"Apple Development: Test ({wrong_ou})")],
            cert_ous={APPLE_DEV_HASH: real_team_ou},
            preexisting_state=preexisting,
        )
        res_tampered = subprocess.run(
            [
                "bash",
                str(CODESIGN_SCRIPT),
                "--heal-installed",
                "--owo-home",
                str(owo_home),
                "--apps-dir",
                str(apps_dir),
            ],
            env=clean_env(self.bin_dir),
            capture_output=True,
            text=True,
        )
        self.assertNotEqual(res_tampered.returncode, 0, "must refuse tampered artifact during heal")
        tampered_bin.unlink()

        # Dangling symlink candidate MUST fail closed during --heal-installed.
        dangling_bin = rel_dir / "libexec" / "owo-buddyd"
        dangling_bin.symlink_to("/tmp/nonexistent-owo-buddyd-target")
        res_symlink = subprocess.run(
            [
                "bash",
                str(CODESIGN_SCRIPT),
                "--heal-installed",
                "--owo-home",
                str(owo_home),
                "--apps-dir",
                str(apps_dir),
            ],
            env=clean_env(self.bin_dir),
            capture_output=True,
            text=True,
        )
        self.assertNotEqual(res_symlink.returncode, 0, "must refuse dangling symlink candidate during heal")
        dangling_bin.unlink()

        # SystemExtension bundle MUST fail closed during --heal-installed.
        sysx_dir = broken_mux / "Contents" / "Library" / "SystemExtensions"
        sysx_dir.mkdir(parents=True)
        res_sysx = subprocess.run(
            [
                "bash",
                str(CODESIGN_SCRIPT),
                "--heal-installed",
                "--owo-home",
                str(owo_home),
                "--apps-dir",
                str(apps_dir),
            ],
            env=clean_env(self.bin_dir),
            capture_output=True,
            text=True,
        )
        self.assertNotEqual(res_sysx.returncode, 0, "must refuse SystemExtension bundle during heal")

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

    def test_package_mux_bundles_and_signs_nested_ptyd_helper_inside_out(self) -> None:
        make_fake_toolchain(self.bin_dir, self.log_path, [(DEV_ID_HASH, DEV_ID_NAME)])
        write_executable(
            self.bin_dir / "otool",
            "#!/bin/sh\nprintf '%s:\\n\\t/usr/lib/libSystem.B.dylib (compatibility version 1.0.0)\\n' \"$2\"\n",
        )

        # 1. Explicit --ptyd-binary signs nested OwO Pty.app FIRST, then OwO Mux.app SECOND,
        #    with com.apple.security.automation.apple-events entitlements and usage descriptions.
        out_dir = self.tmp / "out-mux-with-ptyd"
        out_dir.mkdir()
        stage_dir = self.tmp / "stage-bins"
        stage_dir.mkdir()
        mux_bin = stage_dir / "owo-mux"
        ptyd_bin = stage_dir / "owo-ptyd"
        write_executable(mux_bin, "#!/bin/sh\nexit 0\n")
        write_executable(ptyd_bin, "#!/bin/sh\nexit 0\n")

        res = subprocess.run(
            [
                "bash",
                str(PKG_MUX_SCRIPT),
                "--out",
                str(out_dir),
                "--binary",
                str(mux_bin),
                "--ptyd-binary",
                str(ptyd_bin),
                "--version",
                "2.4.0",
                "--bundle-version",
                "20261223.452",
                "--sign",
            ],
            env=clean_env(self.bin_dir),
            capture_output=True,
            text=True,
        )
        self.assertEqual(res.returncode, 0, msg=f"stdout={res.stdout}\nstderr={res.stderr}")
        self.assertIn("ptyd_helper=True", res.stdout)

        mux_app = out_dir / "OwO Mux.app"
        ptyd_app = mux_app / "Contents/Helpers/OwO Pty.app"
        mux_plist = plistlib.loads((mux_app / "Contents/Info.plist").read_bytes())
        ptyd_plist = plistlib.loads((ptyd_app / "Contents/Info.plist").read_bytes())
        for key in (
            "NSAppleEventsUsageDescription",
            "NSDesktopFolderUsageDescription",
            "NSDocumentsFolderUsageDescription",
            "NSDownloadsFolderUsageDescription",
        ):
            self.assertTrue(
                isinstance(mux_plist.get(key), str) and mux_plist[key].strip(),
                f"missing or empty {key} in OwO Mux.app Info.plist",
            )
            self.assertTrue(
                isinstance(ptyd_plist.get(key), str) and ptyd_plist[key].strip(),
                f"missing or empty {key} in OwO Pty.app Info.plist",
            )
        self.assertEqual(ptyd_plist["CFBundleIdentifier"], "dev.owo.ptyd")
        self.assertEqual(ptyd_plist["CFBundleExecutable"], "owo-ptyd")
        self.assertTrue(ptyd_plist["LSUIElement"])

        # Verify inside-out signing order AND actual generated entitlements plist content.
        sign_calls = [c for c in self.read_codesign_calls() if "--sign" in c]
        self.assertEqual(len(sign_calls), 2, f"expected 2 inside-out sign calls, got {sign_calls}")
        self.assertEqual(sign_calls[0][sign_calls[0].index("--identifier") + 1], "dev.owo.ptyd")
        self.assertEqual(sign_calls[0][-1], str(ptyd_app))
        self.assertIn("--entitlements", sign_calls[0])
        self.assertEqual(sign_calls[1][sign_calls[1].index("--identifier") + 1], "dev.owo.mux")
        self.assertEqual(sign_calls[1][-1], str(mux_app))
        self.assertIn("--entitlements", sign_calls[1])
        recorded_state = json.loads((self.bin_dir / "codesign_state.json").read_text(encoding="utf-8"))
        for target_app in (ptyd_app, mux_app):
            ent = recorded_state[str(target_app.resolve())].get("entitlements")
            self.assertEqual(ent, {"com.apple.security.automation.apple-events": True})

        # 2. Negative checks: empty, nonexistent, symlinked --ptyd-binary, and forbidden dylib linkage.
        neg_out = self.tmp / "out-neg"
        neg_out.mkdir()
        for bad_args in (
            ["--out", str(neg_out), "--binary", str(mux_bin), "--ptyd-binary", ""],
            ["--out", str(neg_out), "--binary", str(mux_bin), "--ptyd-binary", str(self.tmp / "missing-ptyd")],
        ):
            bad_res = subprocess.run(
                ["bash", str(PKG_MUX_SCRIPT), *bad_args, "--no-sign"],
                env=clean_env(self.bin_dir),
                capture_output=True,
                text=True,
            )
            self.assertNotEqual(bad_res.returncode, 0, f"expected failure for {bad_args}")
        sym_ptyd = self.tmp / "sym-ptyd"
        sym_ptyd.symlink_to(ptyd_bin)
        sym_res = subprocess.run(
            ["bash", str(PKG_MUX_SCRIPT), "--out", str(neg_out), "--binary", str(mux_bin), "--ptyd-binary", str(sym_ptyd), "--no-sign"],
            env=clean_env(self.bin_dir),
            capture_output=True,
            text=True,
        )
        self.assertNotEqual(sym_res.returncode, 0, "symlinked --ptyd-binary must fail closed")

        bad_otool_dir = self.tmp / "bad-otool-bin"
        bad_otool_dir.mkdir()
        write_executable(
            bad_otool_dir / "otool",
            "#!/bin/sh\ncase \"$2\" in *owo-ptyd) printf '%s:\\n\\t/usr/lib/libc++.1.dylib (compatibility version 1.0.0)\\n' \"$2\" ;; *) printf '%s:\\n\\t/usr/lib/libSystem.B.dylib (compatibility version 1.0.0)\\n' \"$2\" ;; esac\n",
        )
        dylib_res = subprocess.run(
            ["bash", str(PKG_MUX_SCRIPT), "--out", str(neg_out), "--binary", str(mux_bin), "--ptyd-binary", str(ptyd_bin), "--no-sign"],
            env=clean_env(bad_otool_dir),
            capture_output=True,
            text=True,
        )
        self.assertNotEqual(dylib_res.returncode, 0, "forbidden libc++ in owo-ptyd must fail closed")
        self.assertIn("libc++", dylib_res.stderr)

        # 2. Sibling auto-discovery (dev-swap.sh / cutting_edge.py path without --ptyd-binary).
        self.log_path.unlink(missing_ok=True)
        out_auto = self.tmp / "out-mux-auto"
        out_auto.mkdir()
        res_auto = subprocess.run(
            [
                "bash",
                str(PKG_MUX_SCRIPT),
                "--out",
                str(out_auto),
                "--binary",
                str(mux_bin),
                "--sign",
            ],
            env=clean_env(self.bin_dir),
            capture_output=True,
            text=True,
        )
        self.assertEqual(res_auto.returncode, 0, msg=f"stdout={res_auto.stdout}\nstderr={res_auto.stderr}")
        self.assertTrue((out_auto / "OwO Mux.app/Contents/Helpers/OwO Pty.app/Contents/MacOS/owo-ptyd").is_file())
        auto_signs = [c for c in self.read_codesign_calls() if "--sign" in c]
        self.assertEqual(len(auto_signs), 2)
        self.assertEqual(auto_signs[0][auto_signs[0].index("--identifier") + 1], "dev.owo.ptyd")
        self.assertEqual(auto_signs[1][auto_signs[1].index("--identifier") + 1], "dev.owo.mux")

        # 3. Live macOS codesign inside-out verification with real Mach-O executables and
        #    com.apple.security.automation.apple-events entitlement.
        if shutil.which("codesign") and Path("/usr/bin/true").is_file():
            live_out = self.tmp / "out-mux-live-sign"
            live_out.mkdir()
            live_mux_bin = self.tmp / "live-mux"
            live_ptyd_bin = self.tmp / "live-ptyd"
            shutil.copyfile("/usr/bin/true", live_mux_bin)
            shutil.copyfile("/usr/bin/true", live_ptyd_bin)
            live_mux_bin.chmod(0o755)
            live_ptyd_bin.chmod(0o755)
            res_pkg = subprocess.run(
                [
                    "bash",
                    str(PKG_MUX_SCRIPT),
                    "--out",
                    str(live_out),
                    "--binary",
                    str(live_mux_bin),
                    "--ptyd-binary",
                    str(live_ptyd_bin),
                    "--no-sign",
                ],
                env=clean_env(None),
                capture_output=True,
                text=True,
            )
            self.assertEqual(res_pkg.returncode, 0, msg=f"stdout={res_pkg.stdout}\nstderr={res_pkg.stderr}")
            live_mux_app = live_out / "OwO Mux.app"
            live_ptyd_app = live_mux_app / "Contents/Helpers/OwO Pty.app"
            ent_file = self.tmp / "live-ent.plist"
            with ent_file.open("wb") as fh:
                plistlib.dump({"com.apple.security.automation.apple-events": True}, fh)
            for ident, target in [("dev.owo.ptyd", live_ptyd_app), ("dev.owo.mux", live_mux_app)]:
                sign_res = subprocess.run(
                    [
                        "bash",
                        str(CODESIGN_SCRIPT),
                        "--allow-adhoc",
                        "--identity",
                        "-",
                        "--identifier",
                        ident,
                        "--entitlements",
                        str(ent_file),
                        "--",
                        str(target),
                    ],
                    env=clean_env(None),
                    capture_output=True,
                    text=True,
                )
                self.assertEqual(sign_res.returncode, 0, msg=f"stdout={sign_res.stdout}\nstderr={sign_res.stderr}")
            deep_verify = subprocess.run(
                ["codesign", "--verify", "--deep", "--strict", "-v", "--", str(live_mux_app)],
                capture_output=True,
                text=True,
            )
            self.assertEqual(deep_verify.returncode, 0, msg=deep_verify.stderr)
            for target_check in (live_ptyd_app, live_mux_app):
                ent_check = subprocess.run(
                    ["codesign", "-d", "--entitlements", ":-", "--", str(target_check)],
                    capture_output=True,
                    text=True,
                )
                self.assertEqual(ent_check.returncode, 0, msg=ent_check.stderr)
                self.assertIn("com.apple.security.automation.apple-events", ent_check.stdout)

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

    def test_presign_xattr_cr_runs_before_codesign_and_fails_closed(self) -> None:
        target = self.make_target("OwO Print.app")
        make_fake_toolchain(self.bin_dir, self.log_path, [(DEV_ID_HASH, DEV_ID_NAME)])
        write_executable(
            self.bin_dir / "xattr",
            f"""#!/usr/bin/env python3
import json, pathlib, sys
with pathlib.Path({str(self.log_path)!r}).open("a", encoding="utf-8") as fh:
    fh.write(json.dumps(["xattr", *sys.argv[1:]]) + "\\n")
sys.exit(0)
""",
        )

        # --dry-run must NOT invoke xattr or mutate the target.
        res_dry = subprocess.run(
            ["bash", str(CODESIGN_SCRIPT), "--dry-run", str(target)],
            env=clean_env(self.bin_dir),
            capture_output=True,
            text=True,
        )
        self.assertEqual(res_dry.returncode, 0, msg=res_dry.stderr)
        self.assertIn("identifier=dev.owo.printd", res_dry.stdout)
        self.assertEqual(self.read_codesign_calls(), [], "--dry-run must not invoke xattr or codesign")

        # Real sign runs `xattr -crs -- <target>` strictly before `codesign --force --sign`.
        res_sign = subprocess.run(
            ["bash", str(CODESIGN_SCRIPT), str(target)],
            env=clean_env(self.bin_dir),
            capture_output=True,
            text=True,
        )
        self.assertEqual(res_sign.returncode, 0, msg=f"stdout={res_sign.stdout}\nstderr={res_sign.stderr}")
        calls = self.read_codesign_calls()
        self.assertGreaterEqual(len(calls), 2, msg=f"expected xattr + codesign calls, got {calls}")
        self.assertEqual(calls[0][:3], ["xattr", "-crs", "--"])
        self.assertEqual(calls[0][3], str(target))
        self.assertIn("--sign", calls[1])

        # Failing xattr fails closed before invoking codesign.
        self.log_path.unlink(missing_ok=True)
        write_executable(
            self.bin_dir / "xattr",
            f"""#!/usr/bin/env python3
import json, pathlib, sys
with pathlib.Path({str(self.log_path)!r}).open("a", encoding="utf-8") as fh:
    fh.write(json.dumps(["xattr", *sys.argv[1:]]) + "\\n")
sys.stderr.write("xattr: permission denied\\n")
sys.exit(1)
""",
        )
        res_fail = subprocess.run(
            ["bash", str(CODESIGN_SCRIPT), str(target)],
            env=clean_env(self.bin_dir),
            capture_output=True,
            text=True,
        )
        self.assertNotEqual(res_fail.returncode, 0, "xattr -cr failure must fail closed")
        self.assertEqual(
            [c for c in self.read_codesign_calls() if "--sign" in c],
            [],
            "codesign must not run if xattr -cr failed",
        )

        # Real macOS quarantine xattr stripping smoke check.
        if sys.platform == "darwin" and shutil.which("xattr") and shutil.which("codesign"):
            real_target = self.tmp / "owo-printd"
            shutil.copyfile("/usr/bin/true", real_target)
            os.chmod(real_target, 0o755)
            subprocess.run(
                ["xattr", "-w", "com.apple.quarantine", "0081;00000000;test;", str(real_target)],
                check=True,
            )
            res_real = subprocess.run(
                ["bash", str(CODESIGN_SCRIPT), "--allow-adhoc", "--identity", "-", str(real_target)],
                env=clean_env(None),
                capture_output=True,
                text=True,
            )
            self.assertEqual(res_real.returncode, 0, msg=f"stdout={res_real.stdout}\nstderr={res_real.stderr}")
            attrs = subprocess.run(["xattr", str(real_target)], capture_output=True, text=True, check=True)
            self.assertNotIn("com.apple.quarantine", attrs.stdout)

            # Real macOS symlink safety check (-s): strips symlink xattrs without touching external target.
            (self.bin_dir / "xattr").unlink()
            external_file = self.tmp / "external-sentinel.txt"
            external_file.write_text("keep", encoding="utf-8")
            subprocess.run(["xattr", "-w", "com.example.sentinel", "keep-me", str(external_file)], check=True)
            sym_bundle = self.make_target("OwO Frame.app")
            sym_link = sym_bundle / "Contents" / "Resources" / "ext-link"
            sym_link.parent.mkdir(parents=True, exist_ok=True)
            sym_link.symlink_to(external_file)
            subprocess.run(
                ["xattr", "-s", "-w", "com.apple.quarantine", "0081;00000000;test;", str(sym_link)],
                check=True,
            )
            res_sym = subprocess.run(
                ["bash", str(CODESIGN_SCRIPT), str(sym_bundle)],
                env=clean_env(self.bin_dir),
                capture_output=True,
                text=True,
            )
            self.assertEqual(res_sym.returncode, 0, msg=f"stdout={res_sym.stdout}\nstderr={res_sym.stderr}")
            ext_attrs = subprocess.run(["xattr", str(external_file)], capture_output=True, text=True, check=True)
            self.assertIn("com.example.sentinel", ext_attrs.stdout)
            link_attrs = subprocess.run(["xattr", "-s", str(sym_link)], capture_output=True, text=True, check=True)
            self.assertNotIn("com.apple.quarantine", link_attrs.stdout)

    def test_dr_verification_reads_stdout_only_ignoring_stderr(self) -> None:
        target = self.make_target("owod")
        valid_unified_dr = (
            f'designated => identifier "dev.owo.owod" and anchor apple generic and '
            f'certificate leaf[subject.OU] = "{TEAM_ID}" and '
            f'(certificate 1[field.1.2.840.113635.100.6.2.6] and '
            f'certificate leaf[field.1.2.840.113635.100.6.1.13] or '
            f'certificate 1[field.1.2.840.113635.100.6.2.1] and '
            f'certificate leaf[field.1.2.840.113635.100.6.1.2])'
        )

        # 1. Spoofed valid DR on stderr MUST NOT make an invalid stdout DR pass.
        make_fake_toolchain(
            self.bin_dir,
            self.log_path,
            [(DEV_ID_HASH, DEV_ID_NAME)],
            cert_ous={DEV_ID_HASH: TEAM_ID},
            dr_override='designated => identifier "dev.owo.owod"',
            dr_stderr_override=f"Executable={target}\n{valid_unified_dr}\n",
        )
        res_spoof = subprocess.run(
            ["bash", str(CODESIGN_SCRIPT), str(target)],
            env=clean_env(self.bin_dir),
            capture_output=True,
            text=True,
        )
        self.assertNotEqual(res_spoof.returncode, 0, "stderr DR output must never satisfy DR verification")

        # 2. Polluting subject.OU on stderr (e.g., from Executable=<path>) MUST NOT corrupt a valid stdout DR.
        self.log_path.unlink(missing_ok=True)
        make_fake_toolchain(
            self.bin_dir,
            self.log_path,
            [(DEV_ID_HASH, DEV_ID_NAME)],
            cert_ous={DEV_ID_HASH: TEAM_ID},
            dr_override=valid_unified_dr,
            dr_stderr_override='Executable=/tmp/dir[subject.OU]="EVILTEAM99"/owod\n',
        )
        res_clean = subprocess.run(
            ["bash", str(CODESIGN_SCRIPT), str(target)],
            env=clean_env(self.bin_dir),
            capture_output=True,
            text=True,
        )
        self.assertEqual(res_clean.returncode, 0, msg=f"stdout={res_clean.stdout}\nstderr={res_clean.stderr}")

        # 3. --heal-installed must also ignore stderr pollution when checking existing DRs.
        owo_home = self.tmp / "heal-stderr-home"
        rel_dir = owo_home / "global" / "releases" / "20261224T000000Z"
        (rel_dir / "bin").mkdir(parents=True)
        (owo_home / "global" / "releases" / "current").symlink_to(rel_dir.name)
        apps_dir = self.tmp / "heal-stderr-apps"
        apps_dir.mkdir()
        healthy_owod = rel_dir / "bin" / "owod"
        write_executable(healthy_owod, "#!/bin/sh\nexit 0\n")
        self.log_path.unlink(missing_ok=True)
        make_fake_toolchain(
            self.bin_dir,
            self.log_path,
            [(DEV_ID_HASH, DEV_ID_NAME)],
            cert_ous={DEV_ID_HASH: TEAM_ID},
            preexisting_state={
                str(healthy_owod): {
                    "identifier": "dev.owo.owod",
                    "team_id": TEAM_ID,
                    "requirements": "=" + valid_unified_dr,
                    "dr_stderr": 'Executable=/tmp/dir[subject.OU]="EVILTEAM99"/owod\n',
                    "verify_v_fail": False,
                },
            },
        )
        res_heal = subprocess.run(
            [
                "bash",
                str(CODESIGN_SCRIPT),
                "--heal-installed",
                "--owo-home",
                str(owo_home),
                "--apps-dir",
                str(apps_dir),
            ],
            env=clean_env(self.bin_dir),
            capture_output=True,
            text=True,
        )
        self.assertEqual(res_heal.returncode, 0, msg=f"stdout={res_heal.stdout}\nstderr={res_heal.stderr}")
        self.assertIn("healed=0 already_ok=1", res_heal.stdout)

    def test_heal_installed_covers_all_7_apps_and_refuses_speak_sysx_before_xpc(self) -> None:
        real_team_ou = TEAM_ID
        wrong_ou = "USER654321"
        owo_home = self.tmp / "heal-7apps-home"
        (owo_home / "global" / "releases").mkdir(parents=True)
        apps_dir = self.tmp / "heal-7apps-dir"
        apps_dir.mkdir()

        def make_app(rel_path: str, exe_name: str) -> Path:
            bundle = apps_dir / rel_path
            (bundle / "Contents" / "MacOS").mkdir(parents=True, exist_ok=True)
            write_executable(bundle / "Contents" / "MacOS" / exe_name, "#!/bin/sh\nexit 0\n")
            return bundle

        app_specs = [
            ("OwO Mux.app/Contents/Helpers/OwO Pty.app", "owo-ptyd", "dev.owo.ptyd"),
            ("OwO Mux.app", "owo-mux", "dev.owo.mux"),
            ("OwO Buddy.app", "owo-buddy-app", "dev.owo.buddy"),
            ("OwO Macros.app", "owo-macrosd", "dev.owo.macrosd"),
            ("OwO Speak.app/Contents/XPCServices/dev.owo-workshop.owo-core-xpc.xpc", "owo-core-xpc", "dev.owo-workshop.owo-core-xpc"),
            ("OwO Speak.app", "owo-speak", "dev.owo-workshop.owo-speak"),
            ("OwO Frame.app", "owo-frame", "dev.owo.frame"),
            ("OwO Print.app", "owo-printd", "dev.owo.printd"),
            ("OwO OSRS.app", "owo-osrsd", "dev.owo.osrsd"),
        ]

        preexisting: dict[str, dict[str, object]] = {}
        created: dict[str, Path] = {}
        for rel, exe, ident in app_specs:
            p = make_app(rel, exe)
            created[ident] = p
            preexisting[str(p)] = {
                "identifier": ident,
                "team_id": real_team_ou,
                "requirements": (
                    f'=designated => identifier "{ident}" and anchor apple generic and '
                    f'certificate leaf[subject.OU] = "{wrong_ou}" and '
                    f'(certificate 1[field.1.2.840.113635.100.6.2.6] and '
                    f'certificate leaf[field.1.2.840.113635.100.6.1.13] or '
                    f'certificate 1[field.1.2.840.113635.100.6.2.1] and '
                    f'certificate leaf[field.1.2.840.113635.100.6.1.2])'
                ),
                "verify_v_fail": True,
            }

        make_fake_toolchain(
            self.bin_dir,
            self.log_path,
            [(APPLE_DEV_HASH, f"Apple Development: Test ({wrong_ou})")],
            cert_ous={APPLE_DEV_HASH: real_team_ou},
            preexisting_state=preexisting,
        )

        # 1. All 7 apps (+ nested Pty & Speak XPC) heal cleanly strictly inside-out.
        res_all = subprocess.run(
            [
                "bash",
                str(CODESIGN_SCRIPT),
                "--heal-installed",
                "--owo-home",
                str(owo_home),
                "--apps-dir",
                str(apps_dir),
            ],
            env=clean_env(self.bin_dir),
            capture_output=True,
            text=True,
        )
        self.assertEqual(res_all.returncode, 0, msg=f"stdout={res_all.stdout}\nstderr={res_all.stderr}")
        self.assertIn("healed=9 already_ok=0", res_all.stdout)
        signed_order = [str(Path(c[-1]).resolve()) for c in self.read_codesign_calls() if "--sign" in c]
        self.assertLess(
            signed_order.index(str(created["dev.owo.ptyd"].resolve())),
            signed_order.index(str(created["dev.owo.mux"].resolve())),
        )
        self.assertLess(
            signed_order.index(str(created["dev.owo-workshop.owo-core-xpc"].resolve())),
            signed_order.index(str(created["dev.owo-workshop.owo-speak"].resolve())),
        )

        # 2. OwO Speak.app containing SystemExtensions MUST fail closed BEFORE signing nested XPC.
        self.log_path.unlink(missing_ok=True)
        (created["dev.owo-workshop.owo-speak"] / "Contents" / "Library" / "SystemExtensions").mkdir(parents=True)
        make_fake_toolchain(
            self.bin_dir,
            self.log_path,
            [(APPLE_DEV_HASH, f"Apple Development: Test ({wrong_ou})")],
            cert_ous={APPLE_DEV_HASH: real_team_ou},
            preexisting_state=preexisting,
        )
        res_sysx = subprocess.run(
            [
                "bash",
                str(CODESIGN_SCRIPT),
                "--heal-installed",
                "--owo-home",
                str(owo_home),
                "--apps-dir",
                str(apps_dir),
            ],
            env=clean_env(self.bin_dir),
            capture_output=True,
            text=True,
        )
        self.assertNotEqual(res_sysx.returncode, 0, "SystemExtension bundle must fail closed")
        self.assertIn("SystemExtensions", res_sysx.stderr)
        self.assertEqual(
            [c for c in self.read_codesign_calls() if "--sign" in c],
            [],
            "must refuse before mutating any bundle when OwO Speak.app contains SystemExtensions",
        )

    def test_dry_run_accepts_unstaged_target_and_cdhash_dr_fails_closed(self) -> None:
        unstaged = self.tmp / "does-not-exist-yet" / "OwO Frame.app"
        make_fake_toolchain(
            self.bin_dir,
            self.log_path,
            [(DEV_ID_HASH, DEV_ID_NAME)],
            cert_ous={DEV_ID_HASH: TEAM_ID},
        )
        res_dry = subprocess.run(
            ["bash", str(CODESIGN_SCRIPT), "--dry-run", str(unstaged)],
            env=clean_env(self.bin_dir),
            capture_output=True,
            text=True,
        )
        self.assertEqual(res_dry.returncode, 0, msg=res_dry.stderr)
        self.assertIn("identifier=dev.owo.frame", res_dry.stdout)

        target = self.make_target("OwO Macros.app")
        make_fake_toolchain(
            self.bin_dir,
            self.log_path,
            [(DEV_ID_HASH, DEV_ID_NAME)],
            cert_ous={DEV_ID_HASH: TEAM_ID},
            dr_override=(
                f'designated => cdhash H"deadbeef" and identifier "dev.owo.macrosd" and anchor apple generic and '
                f'certificate leaf[subject.OU] = "{TEAM_ID}" and '
                f'(certificate 1[field.1.2.840.113635.100.6.2.6] and '
                f'certificate leaf[field.1.2.840.113635.100.6.1.13] or '
                f'certificate 1[field.1.2.840.113635.100.6.2.1] and '
                f'certificate leaf[field.1.2.840.113635.100.6.1.2])'
            ),
        )
        res_cdhash = subprocess.run(
            ["bash", str(CODESIGN_SCRIPT), str(target)],
            env=clean_env(self.bin_dir),
            capture_output=True,
            text=True,
        )
        self.assertNotEqual(res_cdhash.returncode, 0, "cdhash in unified DR must fail closed")
        self.assertIn("cdhash", res_cdhash.stderr)

    def test_heal_installed_rejects_symlinked_outer_app_and_heals_cdhash_dr(self) -> None:
        real_team_ou = TEAM_ID
        owo_home = self.tmp / "heal-edge-home"
        rel_dir = owo_home / "global" / "releases" / "20261225T000000Z"
        (rel_dir / "bin").mkdir(parents=True)
        (owo_home / "global" / "releases" / "current").symlink_to(rel_dir.name)
        apps_dir = self.tmp / "heal-edge-apps"
        apps_dir.mkdir()

        # 1. Symlinked outer OwO Speak.app MUST abort in preflight BEFORE signing nested XPC.
        real_speak = self.tmp / "real-speak-target"
        xpc = real_speak / "Contents" / "XPCServices" / "dev.owo-workshop.owo-core-xpc.xpc"
        (xpc / "Contents" / "MacOS").mkdir(parents=True)
        write_executable(xpc / "Contents" / "MacOS" / "owo-core-xpc", "#!/bin/sh\nexit 0\n")
        (apps_dir / "OwO Speak.app").symlink_to(real_speak)

        make_fake_toolchain(
            self.bin_dir,
            self.log_path,
            [(DEV_ID_HASH, DEV_ID_NAME)],
            cert_ous={DEV_ID_HASH: real_team_ou},
            preexisting_state={
                str(xpc): {
                    "identifier": "dev.owo-workshop.owo-core-xpc",
                    "team_id": real_team_ou,
                    "requirements": '=designated => identifier "dev.owo-workshop.owo-core-xpc"',
                    "verify_v_fail": True,
                },
            },
        )
        res_sym = subprocess.run(
            [
                "bash",
                str(CODESIGN_SCRIPT),
                "--heal-installed",
                "--owo-home",
                str(owo_home),
                "--apps-dir",
                str(apps_dir),
            ],
            env=clean_env(self.bin_dir),
            capture_output=True,
            text=True,
        )
        self.assertNotEqual(res_sym.returncode, 0, "symlinked outer OwO Speak.app must fail closed")
        self.assertEqual(
            [c for c in self.read_codesign_calls() if "--sign" in c],
            [],
            "must not mutate nested XPC when outer OwO Speak.app is a symlink",
        )
        (apps_dir / "OwO Speak.app").unlink()

        # 2. Installed binary with cdhash-pinned DR is NOT treated as already_ok and gets healed.
        cdhash_bin = rel_dir / "bin" / "owod"
        write_executable(cdhash_bin, "#!/bin/sh\nexit 0\n")
        self.log_path.unlink(missing_ok=True)
        make_fake_toolchain(
            self.bin_dir,
            self.log_path,
            [(DEV_ID_HASH, DEV_ID_NAME)],
            cert_ous={DEV_ID_HASH: real_team_ou},
            preexisting_state={
                str(cdhash_bin): {
                    "identifier": "dev.owo.owod",
                    "team_id": real_team_ou,
                    "requirements": (
                        f'=designated => cdhash H"deadbeef" and identifier "dev.owo.owod" and anchor apple generic and '
                        f'certificate leaf[subject.OU] = "{real_team_ou}" and '
                        f'(certificate 1[field.1.2.840.113635.100.6.2.6] and '
                        f'certificate leaf[field.1.2.840.113635.100.6.1.13] or '
                        f'certificate 1[field.1.2.840.113635.100.6.2.1] and '
                        f'certificate leaf[field.1.2.840.113635.100.6.1.2])'
                    ),
                    "verify_v_fail": False,
                },
            },
        )
        res_cdhash = subprocess.run(
            [
                "bash",
                str(CODESIGN_SCRIPT),
                "--heal-installed",
                "--owo-home",
                str(owo_home),
                "--apps-dir",
                str(apps_dir),
            ],
            env=clean_env(self.bin_dir),
            capture_output=True,
            text=True,
        )
        self.assertEqual(res_cdhash.returncode, 0, msg=f"stdout={res_cdhash.stdout}\nstderr={res_cdhash.stderr}")
        self.assertIn("healed=1 already_ok=0", res_cdhash.stdout)

    @unittest.skipUnless(shutil.which("openssl"), "openssl required for RFC2253 subject.OU test")
    def test_extract_team_id_ignores_decoy_ou_in_comma_or_slash_org_name(self) -> None:
        target = self.make_target("owo-mux")
        apple_cn = "Apple Development: Test User (USERID9999)"
        for label, subj in [
            ("comma_in_org", f"/CN={apple_cn}/O=Acme,OU=ORGFAKE123/OU={TEAM_ID}"),
            ("slash_in_org", f"/CN={apple_cn}/O=Acme\\/OU=ORGFAKE123/OU={TEAM_ID}"),
        ]:
            with self.subTest(case=label):
                key_file = self.tmp / f"{label}.key"
                cert_file = self.tmp / f"{label}.crt"
                subprocess.run(
                    ["openssl", "ecparam", "-name", "prime256v1", "-genkey", "-noout", "-out", str(key_file)],
                    check=True,
                    capture_output=True,
                )
                subprocess.run(
                    ["openssl", "req", "-new", "-x509", "-key", str(key_file), "-out", str(cert_file), "-days", "1", "-subj", subj],
                    check=True,
                    capture_output=True,
                )
                cert_pem = cert_file.read_text(encoding="utf-8")
                case_bin = self.tmp / f"bin-{label}"
                case_bin.mkdir()
                write_executable(
                    case_bin / "security",
                    f"""#!/usr/bin/env python3
import sys
args = sys.argv[1:]
if args[:3] == ["find-identity", "-v", "-p"]:
    print('  1) {APPLE_DEV_HASH} "{apple_cn}"')
    sys.exit(0)
if args[:1] == ["find-certificate"]:
    print("SHA-1 hash: {APPLE_DEV_HASH}")
    print({cert_pem!r})
    sys.exit(0)
sys.exit(1)
""",
                )
                res = subprocess.run(
                    ["bash", str(CODESIGN_SCRIPT), "--dry-run", str(target)],
                    env=clean_env(case_bin),
                    capture_output=True,
                    text=True,
                )
                self.assertEqual(res.returncode, 0, msg=f"stdout={res.stdout}\nstderr={res.stderr}")
                self.assertIn(f"team_id={TEAM_ID}", res.stdout)
                self.assertNotIn("ORGFAKE123", res.stdout)


if __name__ == "__main__":
    unittest.main()
