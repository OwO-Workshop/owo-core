"""Exercise drift detection without checking out another repository."""
import unittest

from check_companions import compare, declarations


class CompanionAudit(unittest.TestCase):
    def test_native_and_harness_declarations(self):
        self.assertEqual(declarations("macros", 'CommandSpec(\n name: "macros.set_paused",'), ["macros.set_paused"])
        self.assertEqual(declarations("harness", 'ServiceToolDef { name: "owo_harness_info".to_string(),'), ["harness.info"])

    def test_changed_constructor_format_requires_review(self):
        with self.assertRaises(ValueError):
            declarations("speak", 'CommandSpec(name: "speak.status"), CommandSpec(name: variable)')

    def test_drift_in_either_direction_or_revision(self):
        snapshot = {"actions": ["speak.status"], "source": "rev"}
        self.assertFalse(compare(snapshot, "rev", ["speak.status"]))
        self.assertTrue(compare(snapshot, "new", ["speak.status"]))
        self.assertTrue(compare(snapshot, "rev", ["speak.status", "speak.new"]))
        self.assertTrue(compare(snapshot, "rev", []))
        self.assertTrue(compare(snapshot, "rev", ["speak.status"] * 2))


if __name__ == "__main__":
    unittest.main()
