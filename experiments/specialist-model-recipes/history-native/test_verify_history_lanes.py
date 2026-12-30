import unittest
from verify_history_lanes import HarnessEvidence, command_for

class ReceiptTest(unittest.TestCase):
    def evidence(self, lines):
        evidence = HarnessEvidence("fixture")
        for line in lines:
            evidence.feed(line)
        return evidence

    def test_exact_feature_and_lib_target(self):
        self.assertEqual(command_for("job-owner", False), [
            "cargo", "test", "--locked", "-p", "harw-cli", "--lib",
            "--features", "native-local-job-history", "actual_process_history_links_and_encodes_once",
        ])
        self.assertIn("--offline", command_for("job-owner", True))
        goal = command_for("goal-source-cpu", False)
        plan = command_for("plan-source-cpu", False)
        self.assertIn("local-goal-history-source", goal)
        self.assertNotIn("local-plan-history-source", goal)
        self.assertIn("local-plan-history-source", plan)
        self.assertNotIn("local-goal-history-source", plan)

    def test_named_one_pass(self):
        ev = self.evidence(["running 1 test", "test native::tests::fixture ... ok",
            "test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 200 filtered out; finished"])
        self.assertEqual(ev.verdict(0), "passed")

    def test_zero_wrong_ignored_multiple_not_pass(self):
        for lines in [
            ["running 0 tests", "test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured;"],
            ["running 1 test", "test native::other_fixture ... ok", "test result: ok. 1 passed; 0 failed; 0 ignored;"],
            ["running 1 test", "test native::fixture ... ignored", "test result: ok. 0 passed; 0 failed; 1 ignored;"],
            ["running 2 tests", "test native::fixture ... ok", "test result: ok. 2 passed; 0 failed; 0 ignored;"],
        ]:
            self.assertEqual(self.evidence(lines).verdict(0), "not_verified")

    def test_failure_families(self):
        self.assertEqual(self.evidence(["error: could not compile harw-cli"]).verdict(101),
                         "compile_or_dependency_blocked")
        self.assertEqual(self.evidence(["running 1 test", "test x::fixture ... FAILED",
            "test result: FAILED. 0 passed; 1 failed; 0 ignored;"]).verdict(101), "test_failed")

if __name__ == "__main__":
    unittest.main()
