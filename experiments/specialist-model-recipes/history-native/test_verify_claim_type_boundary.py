import json
from pathlib import Path
from types import SimpleNamespace
import unittest

from verify_claim_type_boundary import CompilerEvidence, command_for, run, FIXTURE, EXAMPLE


class CompilerProbeTest(unittest.TestCase):
    ROOT = Path("/fixture/repo")
    LINE = 24

    def target(self):
        return {"name": EXAMPLE, "kind": ["example"], "src_path": str(self.ROOT / FIXTURE)}

    def artifact(self, fresh=False):
        return {"reason": "compiler-artifact", "target": self.target(), "fresh": fresh}

    def diagnostic(self, code="E0308", line=LINE, path=FIXTURE,
                   label="expected `&IssuedWorkerClaim`, found `&JobClaim`"):
        return {"reason": "compiler-message", "target": self.target(),
                "message": {"level": "error", "code": {"code": code},
                            "spans": [{"file_name": path, "line_start": line, "line_end": line,
                                       "is_primary": True, "label": label}], "children": []}}

    def evidence(self, *records):
        result = CompilerEvidence(self.ROOT, self.LINE)
        for record in records:
            result.feed(json.dumps(record))
        return result

    def test_exact_paired_commands_are_offline_and_feature_on(self):
        positive = command_for(False, "1234")
        negative = command_for(True, "1234")
        self.assertIn("--offline", positive)
        self.assertIn("--locked", positive)
        self.assertEqual(positive[positive.index("--features") + 1], "native-work-advice")
        self.assertEqual(positive[positive.index("--example") + 1], EXAMPLE)
        self.assertEqual([(a, b) for a, b in zip(positive, negative) if a != b],
                         [("harw_issued_claim_probe", "harw_raw_claim_probe")])

    def test_positive_needs_fresh_exact_example_and_success(self):
        end = {"reason": "build-finished", "success": True}
        self.assertEqual(self.evidence(self.artifact(), end).verdict(False, 0), "issued_type_compiled")
        for records in [(self.artifact(True), end), (end,),
                        (self.artifact(), self.artifact(), end),
                        (self.artifact(), self.diagnostic(), end)]:
            self.assertEqual(self.evidence(*records).verdict(False, 0), "not_verified")

    def test_negative_exact_call_expected_and_found_type(self):
        end = {"reason": "build-finished", "success": False}
        e = self.evidence(self.diagnostic(), end)
        self.assertEqual(e.verdict(True, 101), "expected_type_rejection")
        self.assertEqual(e.verdict(True, 0), "not_verified")
        e = self.evidence(self.diagnostic(), {"reason": "compiler-message",
            "message": {"level": "error", "code": None, "spans": [],
                        "message": "aborting due to 1 previous error"}}, end)
        self.assertEqual(e.verdict(True, 101), "expected_type_rejection")

    def test_missing_import_wrong_span_wrong_type_and_multiple_errors_refused(self):
        end = {"reason": "build-finished", "success": False}
        unrelated = self.diagnostic()
        unrelated["target"]["name"] = "another_example"
        for records in [
            (self.diagnostic(code="E0433"), end),
            (self.diagnostic(line=self.LINE + 1), end),
            (self.diagnostic(path="lib.rs"), end),
            (self.diagnostic(label="expected `&OtherType`, found `&JobClaim`"), end),
            (self.diagnostic(label="expected `&JobClaim`, found `&IssuedWorkerClaim`"), end),
            (unrelated, end),
            (self.diagnostic(), self.diagnostic(code="E0433"), end),
            (self.diagnostic(), self.artifact(), end),
            (self.diagnostic(),), (end,),
        ]:
            self.assertEqual(self.evidence(*records).verdict(True, 101), "not_verified")

    def test_invalid_checkout_never_invokes_cargo(self):
        result = run(SimpleNamespace(checkout=".", expect_head="not-a-full-sha"))
        self.assertEqual(result["outcome"], "not_verified")
        self.assertEqual(result["blocker"], "expect_head_must_be_full_lowercase_commit_sha")
        self.assertNotIn("issued", result)
        self.assertNotIn("raw", result)


if __name__ == "__main__":
    unittest.main()
