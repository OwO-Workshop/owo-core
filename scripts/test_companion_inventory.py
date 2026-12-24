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
        sample = '''
fn command_spec(name: &str) -> CommandSpec { CommandSpec { name: name.to_owned() } }
#[must_use]
pub fn osrs_ability_manifest() -> AbilityManifest {
    // command_spec("osrs.commented_out", "ignored")
    /* command_spec("osrs.block_commented", "ignored") */
    let _ = self.command_spec("ignored");
    let _ = helper::command_spec("ignored");
    AbilityManifest {
        commands: vec![
            command_spec(
                "osrs.launch",
                "Launch OSRS",
            ),
            command_spec("osrs.status", "Status"),
        ],
    }
}
#[cfg(test)]
mod tests {
    fn helper() { command_spec("osrs.test_only"); }
}
'''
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
            declarations("osrs", 'pub fn osrs_ability_manifest() { command_spec("osrs.launch"); command_spec(variable); }')
        with self.assertRaises(ValueError):
            declarations("osrs", 'pub fn osrs_ability_manifest() { command_spec("other.launch"); }')
        with self.assertRaises(ValueError):
            declarations("osrs", 'pub fn osrs_ability_manifest() { command_spec("osrs.launch"); CommandSpec { name: "osrs.extra".into() }; }')
        with self.assertRaises(ValueError):
            declarations("osrs", 'pub fn osrs_ability_manifest() {}')
        with self.assertRaises(ValueError):
            declarations("osrs", 'fn other() { command_spec("osrs.launch"); }')

    def test_drift_in_either_direction_or_revision(self):
        snapshot = {"actions": ["speak.status"], "source": "rev"}
        self.assertFalse(compare(snapshot, "rev", ["speak.status"]))
        self.assertTrue(compare(snapshot, "new", ["speak.status"]))
        self.assertTrue(compare(snapshot, "rev", ["speak.status", "speak.new"]))
        self.assertTrue(compare(snapshot, "rev", []))
        self.assertTrue(compare(snapshot, "rev", ["speak.status"] * 2))

    def test_cli_single_companion_flag_and_empty_args_rejection(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            repo = root / "owo-print-v2"
            (repo / "src").mkdir(parents=True)
            (repo / "src/service.rs").write_text(
                'fn cmd(n: &str) {}\npub fn print_ability_manifest() { cmd("print.get_status"); }\n',
                encoding="utf-8",
            )
            subprocess.run(["git", "-C", str(repo), "init", "-q"], check=True)
            subprocess.run(["git", "-C", str(repo), "add", "src/service.rs"], check=True)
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
            rev = subprocess.check_output(["git", "-C", str(repo), "rev-parse", "HEAD"], text=True).strip()
            inv = root / "inventory.json"
            inv.write_text(
                json.dumps({"services": [{"service": "print", "source": rev, "actions": ["print.get_status"]}]}),
                encoding="utf-8",
            )
            buf = io.StringIO()
            with patch.object(check_companions, "INVENTORY", inv), redirect_stdout(buf):
                check_companions.main(["--print", str(repo)])
            self.assertIn(f"print {rev} 1 declared-only", buf.getvalue())

            err = io.StringIO()
            with redirect_stderr(err), self.assertRaises(SystemExit) as ctx:
                check_companions.main([])
            self.assertNotEqual(ctx.exception.code, 0)
            self.assertIn("pass at least one companion repo flag", err.getvalue())

    def test_cli_osrs_companion_flag_and_drift_rejection(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            repo = root / "owo-osrs"
            (repo / "src").mkdir(parents=True)
            (repo / "src/service.rs").write_text(
                'fn command_spec(n: &str) {}\n'
                'pub fn osrs_ability_manifest() {\n'
                '    command_spec("osrs.launch");\n'
                '    command_spec("osrs.close");\n'
                '    command_spec("osrs.status");\n'
                '    command_spec("osrs.capture");\n'
                '    command_spec("osrs.screenshot");\n'
                '}\n',
                encoding="utf-8",
            )
            subprocess.run(["git", "-C", str(repo), "init", "-q"], check=True)
            subprocess.run(["git", "-C", str(repo), "add", "src/service.rs"], check=True)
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
            rev = subprocess.check_output(["git", "-C", str(repo), "rev-parse", "HEAD"], text=True).strip()
            actions = ["osrs.capture", "osrs.close", "osrs.launch", "osrs.screenshot", "osrs.status"]
            inv = root / "inventory.json"
            inv.write_text(
                json.dumps({"services": [{"service": "osrs", "source": rev, "actions": actions}]}),
                encoding="utf-8",
            )
            buf = io.StringIO()
            with patch.object(check_companions, "INVENTORY", inv), redirect_stdout(buf):
                check_companions.main(["--osrs", str(repo)])
            self.assertIn(f"osrs {rev} 5 declared-only", buf.getvalue())

            inv.write_text(
                json.dumps({"services": [{"service": "osrs", "source": rev, "actions": actions[:-1]}]}),
                encoding="utf-8",
            )
            out, err = io.StringIO(), io.StringIO()
            with (
                patch.object(check_companions, "INVENTORY", inv),
                redirect_stdout(out),
                redirect_stderr(err),
                self.assertRaises(SystemExit) as ctx,
            ):
                check_companions.main(["--osrs", str(repo)])
            self.assertNotEqual(ctx.exception.code, 0)
            self.assertIn("osrs.status: inventory=0, declarations=1", err.getvalue())

    def test_inventory_registers_all_tracked_companions_including_osrs(self):
        inventory = json.loads(check_companions.INVENTORY.read_text(encoding="utf-8"))
        by_service = {entry["service"]: entry for entry in inventory["services"]}
        self.assertIn("osrs", check_companions.SOURCES)
        for service in check_companions.SOURCES:
            self.assertIn(service, by_service)
            self.assertRegex(by_service[service]["source"], r"^[0-9a-f]{40}$")
        osrs = by_service["osrs"]
        self.assertTrue(
            {"osrs.launch", "osrs.close", "osrs.status", "osrs.capture", "osrs.screenshot"}
            <= set(osrs["actions"])
        )
        osrs_gaps = [gap for gap in inventory["gaps"] if gap["product"] == "osrs"]
        self.assertEqual(len(osrs_gaps), 1)
        self.assertEqual(osrs_gaps[0]["status"], "blocked")


if __name__ == "__main__":
    unittest.main()
