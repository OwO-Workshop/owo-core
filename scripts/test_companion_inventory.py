"""Exercise drift detection without checking out another repository."""
import io
import json
import subprocess
import sys
import tempfile
import unittest
from contextlib import redirect_stderr, redirect_stdout
from pathlib import Path
from unittest.mock import patch

SCRIPTS_DIR = str(Path(__file__).resolve().parent)
if SCRIPTS_DIR not in sys.path:
    sys.path.insert(0, SCRIPTS_DIR)

import check_companions
from check_companions import compare, declarations


def _seed_repo(repo, rel_path, content):
    target = repo / rel_path
    target.parent.mkdir(parents=True, exist_ok=True)
    target.write_text(content, encoding="utf-8")
    subprocess.run(["git", "-C", str(repo), "init", "-q"], check=True)
    subprocess.run(["git", "-C", str(repo), "add", rel_path], check=True)
    subprocess.run(
        [
            "git", "-C", str(repo),
            "-c", "user.name=Test",
            "-c", "user.email=test@example.invalid",
            "-c", "commit.gpgsign=false",
            "commit", "-qm", "seed",
        ],
        check=True,
    )
    return subprocess.check_output(["git", "-C", str(repo), "rev-parse", "HEAD"], text=True).strip()


class CompanionAudit(unittest.TestCase):
    def test_native_and_harness_declarations(self):
        self.assertEqual(declarations("macros", 'CommandSpec(\n name: "macros.set_paused",'), ["macros.set_paused"])
        self.assertEqual(declarations("harness", 'ServiceToolDef { name: "owo_harness_info".to_string(),'), ["harness.info"])

    def test_print_rust_declarations(self):
        sample = '''
fn cmd(name: &str) -> CommandSpec { CommandSpec { name: name.to_owned() } }
pub fn print_ability_manifest() -> AbilityManifest {
    // cmd("print.commented_out", "ignored")
    /* cmd("print.block_commented", "ignored") */
    let _ = self.cmd("ignored");
    let commands = vec![
        cmd(
            "print.list_printers",
            "List printers",
        ),
        cmd("print.slice", "Slice model"),
    ];
    let _ = self.call_simple_cmd(args);
}
#[cfg(test)]
mod tests {
    fn helper() { cmd("print.test_only"); }
}
'''
        self.assertEqual(declarations("print", sample), ["print.list_printers", "print.slice"])

    def test_osrs_rust_declarations(self):
        sample = (
            'fn command_spec(name: &str) -> CommandSpec { CommandSpec { name: name.to_owned() } }\n'
            'pub fn osrs_ability_manifest() -> AbilityManifest {\n'
            '    let _ = helper::command_spec("ignored");\n'
            '    vec![command_spec("osrs.launch", "Launch"), command_spec("osrs.status", "Status")]\n'
            '}\n'
        )
        self.assertEqual(declarations("osrs", sample), ["osrs.launch", "osrs.status"])

    def test_changed_constructor_format_requires_review(self):
        with self.assertRaises(ValueError):
            declarations("speak", 'CommandSpec(name: "speak.status"), CommandSpec(name: variable)')
        with self.assertRaises(ValueError):
            declarations("print", 'pub fn print_ability_manifest() { cmd("print.slice"); cmd(variable); }')
        with self.assertRaises(ValueError):
            declarations("print", 'pub fn print_ability_manifest() { cmd("other.slice"); }')
        with self.assertRaises(ValueError):
            declarations("print", 'pub fn print_ability_manifest() { cmd("print.slice"); CommandSpec { name: "print.extra".into() }; }')
        with self.assertRaises(ValueError):
            declarations("print", 'pub fn print_ability_manifest() {}')
        with self.assertRaises(ValueError):
            declarations("print", 'fn other() { cmd("print.slice"); }')
        with self.assertRaises(ValueError):
            declarations("osrs", 'pub fn osrs_ability_manifest() { cmd("osrs.launch"); }')
        with self.assertRaises(ValueError):
            declarations("osrs", 'pub fn osrs_ability_manifest() { command_spec("other.launch"); }')

    def test_drift_in_either_direction_or_revision(self):
        snapshot = {"actions": ["speak.status"], "source": "rev"}
        self.assertFalse(compare(snapshot, "rev", ["speak.status"]))
        self.assertTrue(compare(snapshot, "new", ["speak.status"]))
        self.assertTrue(compare(snapshot, "rev", ["speak.status", "speak.new"]))
        self.assertTrue(compare(snapshot, "rev", []))
        self.assertTrue(compare(snapshot, "rev", ["speak.status"] * 2))

    def test_cli_monorepo_validation_and_drift_rejection(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            fixtures = {
                "speak": (
                    "swift/owo-speak",
                    'CommandSpec(name: "speak.status")',
                    ["speak.status"],
                ),
                "macros": (
                    "swift/owo-macros",
                    'CommandSpec(name: "macros.status")',
                    ["macros.status"],
                ),
                "print": (
                    "apps/owo-print",
                    'fn cmd(n: &str) {}\npub fn print_ability_manifest() { cmd("print.get_status"); }\n',
                    ["print.get_status"],
                ),
                "osrs": (
                    "apps/owo-osrs",
                    'fn command_spec(n: &str) {}\n'
                    'pub fn osrs_ability_manifest() {\n'
                    '    command_spec("osrs.launch");\n'
                    '    command_spec("osrs.status");\n'
                    '}\n',
                    ["osrs.launch", "osrs.status"],
                ),
            }
            services = []
            for service, (subdir, content, actions) in fixtures.items():
                src = root / subdir / check_companions.SOURCES[service]
                src.parent.mkdir(parents=True, exist_ok=True)
                src.write_text(content, encoding="utf-8")
                services.append({"service": service, "source": subdir, "actions": actions})

            inv = root / "inventory.json"
            inv.write_text(json.dumps({"services": services}), encoding="utf-8")

            buf = io.StringIO()
            with patch.object(check_companions, "REPO_ROOT", root), \
                    patch.object(check_companions, "INVENTORY", inv), \
                    redirect_stdout(buf):
                check_companions.main(["--monorepo"])
            out_text = buf.getvalue()
            self.assertIn("speak swift/owo-speak 1 declared-only", out_text)
            self.assertIn("macros swift/owo-macros 1 declared-only", out_text)
            self.assertIn("print apps/owo-print 1 declared-only", out_text)
            self.assertIn("osrs apps/owo-osrs 2 declared-only", out_text)

            # Action drift in any in-repo product must fail closed.
            drifted = [dict(s) for s in services]
            drifted[-1] = {"service": "osrs", "source": "apps/owo-osrs", "actions": ["osrs.launch"]}
            inv.write_text(json.dumps({"services": drifted}), encoding="utf-8")
            out, err = io.StringIO(), io.StringIO()
            with patch.object(check_companions, "REPO_ROOT", root), \
                    patch.object(check_companions, "INVENTORY", inv), \
                    redirect_stdout(out), redirect_stderr(err):
                with self.assertRaises(SystemExit) as ctx:
                    check_companions.main(["--monorepo"])
            self.assertNotEqual(ctx.exception.code, 0)
            self.assertIn("osrs.status: inventory=0, declarations=1", err.getvalue())

            # Source path mismatch (e.g. stale external SHA instead of monorepo path) must fail closed.
            bad_source = [dict(s) for s in services]
            bad_source[2] = {"service": "print", "source": "a" * 40, "actions": ["print.get_status"]}
            inv.write_text(json.dumps({"services": bad_source}), encoding="utf-8")
            out, err = io.StringIO(), io.StringIO()
            with patch.object(check_companions, "REPO_ROOT", root), \
                    patch.object(check_companions, "INVENTORY", inv), \
                    redirect_stdout(out), redirect_stderr(err):
                with self.assertRaises(SystemExit) as ctx:
                    check_companions.main(["--monorepo"])
            self.assertNotEqual(ctx.exception.code, 0)
            self.assertIn("source changed from", err.getvalue())

            # Symlinked monorepo source file must fail closed.
            inv.write_text(json.dumps({"services": services}), encoding="utf-8")
            outside = root / "outside.rs"
            outside.write_text(fixtures["print"][1], encoding="utf-8")
            print_src = root / "apps/owo-print" / check_companions.SOURCES["print"]
            print_src.unlink()
            print_src.symlink_to(outside)
            with patch.object(check_companions, "REPO_ROOT", root), \
                    patch.object(check_companions, "INVENTORY", inv), \
                    redirect_stdout(io.StringIO()), \
                    self.assertRaises(ValueError):
                check_companions.main(["--monorepo"])

            # Symlinked intermediate directory inside REPO_ROOT must also fail closed.
            print_src.unlink()
            print_src.write_text(fixtures["print"][1], encoding="utf-8")
            src_dir = root / "apps/owo-print/src"
            alt_dir = root / "apps/owo-print/alt_src"
            src_dir.rename(alt_dir)
            src_dir.symlink_to(alt_dir)
            with patch.object(check_companions, "REPO_ROOT", root), \
                    patch.object(check_companions, "INVENTORY", inv), \
                    redirect_stdout(io.StringIO()), \
                    self.assertRaises(ValueError):
                check_companions.main(["--monorepo"])
            src_dir.unlink()
            alt_dir.rename(src_dir)

            # Duplicate service entry in inventory.json must fail closed.
            dup_services = [*services, dict(services[0])]
            inv.write_text(json.dumps({"services": dup_services}), encoding="utf-8")
            with patch.object(check_companions, "REPO_ROOT", root), \
                    patch.object(check_companions, "INVENTORY", inv), \
                    redirect_stdout(io.StringIO()), \
                    self.assertRaises(ValueError):
                check_companions.main(["--monorepo"])

    def test_cli_external_harness_flag_drift_and_empty_args_rejection(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            repo = root / "owo-harness"
            rev = _seed_repo(
                repo,
                "tools/mcp/src/tools.rs",
                'ServiceToolDef { name: "owo_harness_info".to_string() }\n'
                'ServiceToolDef { name: "owo_harness_sync".to_string() }\n',
            )
            inv = root / "inventory.json"
            inv.write_text(
                json.dumps({
                    "services": [{
                        "service": "harness",
                        "source": rev,
                        "actions": ["harness.info", "harness.sync"],
                    }]
                }),
                encoding="utf-8",
            )
            buf = io.StringIO()
            with patch.object(check_companions, "INVENTORY", inv), redirect_stdout(buf):
                check_companions.main(["--harness", str(repo)])
            self.assertIn(f"harness {rev} 2 declared-only", buf.getvalue())

            # Action drift on external harness repo must fail closed.
            inv.write_text(
                json.dumps({
                    "services": [{
                        "service": "harness",
                        "source": rev,
                        "actions": ["harness.info"],
                    }]
                }),
                encoding="utf-8",
            )
            out, err = io.StringIO(), io.StringIO()
            with patch.object(check_companions, "INVENTORY", inv), redirect_stdout(out), redirect_stderr(err):
                with self.assertRaises(SystemExit) as ctx:
                    check_companions.main(["--harness", str(repo)])
            self.assertNotEqual(ctx.exception.code, 0)
            self.assertIn("harness.sync: inventory=0, declarations=1", err.getvalue())

            # Commit SHA drift on external harness repo must fail closed.
            inv.write_text(
                json.dumps({
                    "services": [{
                        "service": "harness",
                        "source": "0" * 40,
                        "actions": ["harness.info", "harness.sync"],
                    }]
                }),
                encoding="utf-8",
            )
            out, err = io.StringIO(), io.StringIO()
            with patch.object(check_companions, "INVENTORY", inv), redirect_stdout(out), redirect_stderr(err):
                with self.assertRaises(SystemExit) as ctx:
                    check_companions.main(["--harness", str(repo)])
            self.assertNotEqual(ctx.exception.code, 0)
            self.assertIn(f"source changed from {'0' * 40} to {rev}", err.getvalue())

            err = io.StringIO()
            with redirect_stderr(err), self.assertRaises(SystemExit) as ctx:
                check_companions.main([])
            self.assertNotEqual(ctx.exception.code, 0)
            self.assertIn("pass --monorepo", err.getvalue())

    def test_tracked_companions_have_monorepo_paths_and_external_harness_pin(self):
        inventory = json.loads(check_companions.INVENTORY.read_text(encoding="utf-8"))
        by_service = {entry["service"]: entry for entry in inventory["services"]}
        for service, expected_path in check_companions.MONOREPO_ROOTS.items():
            self.assertIn(service, by_service)
            self.assertEqual(by_service[service]["source"], expected_path)
        for service in check_companions.EXTERNAL_SERVICES:
            self.assertIn(service, by_service)
            self.assertRegex(by_service[service]["source"], r"^[0-9a-f]{40}$")

        # Validate the live checked-out monorepo offline end to end.
        buf = io.StringIO()
        with redirect_stdout(buf):
            check_companions.main(["--monorepo"])
        for service, expected_path in check_companions.MONOREPO_ROOTS.items():
            self.assertIn(f"{service} {expected_path} ", buf.getvalue())


if __name__ == "__main__":
    unittest.main()
