"""Exercise structured companion dumps, debt ratchet, artifact, and handoff lint."""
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
import owo_workspace_spec as spec
from owo_workspace_spec import (
    check_debt_disjoint,
    command_names_from_ability,
    compare_actions,
    lint_handoff,
    service_control_actions,
)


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
    def test_structured_ability_json_extracts_command_names(self):
        payload = {
            "service_id": "frame",
            "abilities": {
                "commands": [
                    {"name": "frame.status"},
                    {"name": "frame.snap"},
                ]
            },
        }
        self.assertEqual(
            command_names_from_ability(payload),
            ["frame.status", "frame.snap"],
        )

    def test_helper_constructed_command_is_visible_in_structured_dump(self):
        payload = {"commands": [{"name": "frame.click"}, {"name": "frame.scroll"}]}
        self.assertEqual(command_names_from_ability(payload), ["frame.click", "frame.scroll"])

    def test_frame_dump_keeps_service_actions_and_allows_lifecycle(self):
        names = [
            "frame.status",
            "frame.snap",
            "lifecycle.quit",
            "update.prepare",
        ]
        self.assertEqual(
            service_control_actions("frame", names),
            ["frame.status", "frame.snap"],
        )
        with self.assertRaises(spec.SpecError):
            service_control_actions("frame", ["frame.status", "speak.status"])

    def test_duplicate_or_empty_dumps_fail_closed(self):
        with self.assertRaises(spec.SpecError):
            command_names_from_ability({"commands": []})
        with self.assertRaises(spec.SpecError):
            command_names_from_ability({"commands": [{"name": "frame.snap"}, {"name": "frame.snap"}]})

    def test_drift_in_either_direction_or_revision(self):
        self.assertFalse(compare_actions(["speak.status"], ["speak.status"]))
        self.assertTrue(compare_actions(["speak.status"], ["speak.status", "speak.new"]))
        self.assertTrue(compare_actions(["speak.status"], []))
        self.assertTrue(compare_actions(["speak.status"], ["speak.status", "speak.status"]))

    def test_cli_monorepo_validation_and_drift_rejection(self):
        dumps = {
            "speak": ["speak.status"],
            "macros": ["macros.status"],
            "print": ["print.get_status"],
            "osrs": ["osrs.launch", "osrs.status"],
            "calc": [
                "calc.eval",
                "calc.status",
                "calc.tab_edit",
                "calc.tab_get",
                "calc.workbook_open",
            ],
            "frame": ["frame.status", "frame.snap"],
        }
        services = [
            {"service": service, "source": spec.WORKSPACE_PRODUCTS[service]["root"], "actions": actions}
            for service, actions in dumps.items()
        ]
        with tempfile.TemporaryDirectory() as tmp:
            inv = Path(tmp) / "inventory.json"
            inv.write_text(json.dumps({"services": services}), encoding="utf-8")
            buf = io.StringIO()
            with patch.object(check_companions, "INVENTORY", inv), \
                    patch.object(check_companions, "dump_workspace_abilities", side_effect=lambda service, _root: dumps[service]), \
                    redirect_stdout(buf):
                check_companions.main(["--monorepo"])
            out_text = buf.getvalue()
            self.assertIn("speak swift/owo-speak 1 declared-only", out_text)
            self.assertIn("frame swift/owo-frame 2 declared-only", out_text)
            self.assertIn("print apps/owo-print 1 declared-only", out_text)
            self.assertIn("calc apps/owo-calc 5 declared-only", out_text)

            drifted = [dict(s) for s in services]
            drifted[-1] = {
                "service": "frame",
                "source": "swift/owo-frame",
                "actions": ["frame.status"],
            }
            inv.write_text(json.dumps({"services": drifted}), encoding="utf-8")
            out, err = io.StringIO(), io.StringIO()
            with patch.object(check_companions, "INVENTORY", inv), \
                    patch.object(check_companions, "dump_workspace_abilities", side_effect=lambda service, _root: dumps[service]), \
                    redirect_stdout(out), redirect_stderr(err):
                with self.assertRaises(SystemExit) as ctx:
                    check_companions.main(["--monorepo"])
            self.assertNotEqual(ctx.exception.code, 0)
            self.assertIn("frame.snap: inventory=0, declarations=1", err.getvalue())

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

            err = io.StringIO()
            with redirect_stderr(err), self.assertRaises(SystemExit) as ctx:
                check_companions.main([])
            self.assertNotEqual(ctx.exception.code, 0)
            self.assertIn("pass --monorepo", err.getvalue())

    def test_debt_overlap_with_cases_fails_closed(self):
        with self.assertRaises(spec.SpecError):
            check_debt_disjoint(["buddy.ask"], ["buddy.ask"])
        check_debt_disjoint(["buddy.status"], ["buddy.ask"])

    def test_handoff_lint_catches_broken_relative_link_and_unknown_service(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "apps/owo-print").mkdir(parents=True)
            (root / "apps/owo-print/owo-component.json").write_text(
                json.dumps({"service_id": "print"}), encoding="utf-8"
            )
            (root / "apps/owo-print/AGENTS.md").write_text(
                "Follow workspace rules in `../AGENTS.md`.\nservice_id: \"hardware\"\n",
                encoding="utf-8",
            )
            errors = lint_handoff(root)
            joined = "\n".join(errors)
            self.assertIn("apps/owo-print/AGENTS.md:1", joined)
            self.assertIn("undeclared service_id hardware", joined)

    def test_discover_includes_apps_and_swift_manifests(self):
        found = {path.relative_to(spec.REPO_ROOT).as_posix() for path in spec.discover_component_manifests()}
        self.assertIn("swift/owo-frame/owo-component.json", found)
        self.assertIn("apps/owo-print/owo-component.json", found)
        self.assertIn("apps/owo-calc/owo-component.json", found)
        self.assertGreaterEqual(len(found), 13)

    def test_spec_artifact_digest_drift_fails_closed(self):
        spec.check_spec_artifact()
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "spec/schemas/v2").mkdir(parents=True)
            (root / "crates/owo-ctl/src").mkdir(parents=True)
            (root / "spec/artifact").mkdir(parents=True)
            schema = root / "spec/schemas/v2/owo-component.schema.json"
            schema.write_text('{"title":"one"}\n', encoding="utf-8")
            (root / "crates/owo-ctl/src/lib.rs").write_text(
                'pub const PROTOCOL_VERSION_STR: &str = "2.0.0";\n',
                encoding="utf-8",
            )
            spec.write_spec_artifact(root)
            spec.check_spec_artifact(root)
            schema.write_text('{"title":"mutated"}\n', encoding="utf-8")
            with self.assertRaises(spec.SpecError):
                spec.check_spec_artifact(root)

    def test_swift_dump_rebuilds_before_using_existing_binary(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            package = root / "swift/owo-frame"
            binary = package / ".build/debug/owo-frame"
            binary.parent.mkdir(parents=True)
            binary.write_text("stale", encoding="utf-8")
            binary.chmod(0o755)
            calls = []

            def fake_run(cmd, cwd, env=None):
                calls.append(cmd)

                class Proc:
                    returncode = 0
                    stdout = ""
                    stderr = ""

                if cmd[:2] == ["swift", "build"]:
                    binary.write_text("fresh", encoding="utf-8")
                    binary.chmod(0o755)
                return Proc()

            with patch.object(spec, "_run", side_effect=fake_run):
                path = spec._swift_binary(spec.WORKSPACE_PRODUCTS["frame"], root)
            self.assertEqual(path, binary)
            self.assertEqual(binary.read_text(encoding="utf-8"), "fresh")
            self.assertTrue(any(cmd[:2] == ["swift", "build"] for cmd in calls))

    def test_debt_growth_fails_closed(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            debt = root / "spec/control-parity/debt-ed089b7.txt"
            debt.parent.mkdir(parents=True)
            debt.write_text("buddy.status\n", encoding="utf-8")
            subprocess.run(["git", "-C", str(root), "init", "-q"], check=True)
            subprocess.run(["git", "-C", str(root), "add", "spec/control-parity/debt-ed089b7.txt"], check=True)
            subprocess.run(
                [
                    "git", "-C", str(root),
                    "-c", "user.name=Test",
                    "-c", "user.email=test@example.invalid",
                    "-c", "commit.gpgsign=false",
                    "commit", "-qm", "seed",
                ],
                check=True,
            )
            subprocess.run(
                ["git", "-C", str(root), "update-ref", "refs/remotes/origin/main", "HEAD"],
                check=True,
            )
            debt.write_text("buddy.status\nprint.get_status\n", encoding="utf-8")
            with self.assertRaises(spec.SpecError):
                spec.check_debt_monotonic(root)


if __name__ == "__main__":
    unittest.main()
