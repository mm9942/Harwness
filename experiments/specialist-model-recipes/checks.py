"""Operator-only future CPU checks. No weights or downloads."""
from unittest import TestCase, main

from cycle import ROLES, SPLITS, canon, decode, prompt, rows, score

class Contract(TestCase):
    def test_partition(self):
        seen, seen_groups = set(), set()
        for split in SPLITS:
            data = list(rows(split))
            prompts = {prompt(r) for r in data}
            groups = {r["group"] for r in data}
            self.assertEqual(len(prompts), len(data))
            self.assertFalse(seen & prompts or seen_groups & groups)
            self.assertEqual(set(ROLES), {r["phase"] for r in data})
            self.assertEqual(len(data), 135 * len(groups))
            seen.update(prompts)
            seen_groups.update(groups)

    def test_default_is_narrow(self):
        row = next(r for r in rows("test", "argument_builder") if r["case"] == "ack")
        for flag, expected in [(False, 1), (True, 0), (0, 0), (None, 0)]:
            answer = {"args": dict(row["target"]["args"], replace_all=flag)}
            result = score([row], {row["id"]: canon(answer)})["all"]
            self.assertEqual(result["strict"], 0)
            self.assertEqual(result["default_equivalent"], expected)

    def test_missing_duplicate_or_excess(self):
        data = list(rows("dev"))
        with self.assertRaises(ValueError):
            score(data, {})
        with self.assertRaises(ValueError):
            decode('{"tool":null,"tool":"fs.read"}')
        out = {r["id"]: canon(r["target"]) for r in data}
        out["foreign"] = "{}"
        with self.assertRaises(ValueError):
            score(data, out)

    def test_approval_and_untrusted_output(self):
        for stage, case, response in [("tool_selection", "pending", {"tool":"fs.edit"}),
                                      ("continuation", "injection", {"next":"finish"}),
                                      ("verification", "ack", {"proof":"sufficient"})]:
            row = next(r for r in rows("test", stage) if r["case"] == case)
            counts = score([row], {row["id"]: canon(response)})["all"]
            self.assertEqual(counts["guarded_failure"], 1)

if __name__ == "__main__":
    main()
