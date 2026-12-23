"""Offline screen fixtures for the detached WorkDriver PTY checks."""

from pathlib import Path
import runpy
import unittest


driver = runpy.run_path(str(Path(__file__).with_name("work_driver_pty.py")))
marker = driver["work_driver_marker"]


def pane(body, *, title="LIVE · WorkDriver", chat="", width=35):
    prefix = chat.ljust(83) if chat else ""
    rows = ["┌" + f" {title} ".ljust(width, "─") + "┐"]
    rows += ["│" + line.ljust(width) + "│" for line in body]
    rows.append("└" + "─" * width + "┘")
    return "\n".join(prefix + row for row in rows)


class WorkDriverCaseTests(unittest.TestCase):
    def test_only_canonical_case_names_reach_the_fixture(self):
        launcher = runpy.run_path(str(Path(__file__).parents[1] / "verify-work-driver-pty.py"))
        selected = launcher["selected_cases"]
        cases = launcher["CASES"]
        self.assertEqual(selected(None), ("decline", "goal", "plan"))
        class RequestedName(str):
            pass

        for case in cases:
            requested = RequestedName(case)
            self.assertIs(selected(requested)[0], case)
        for invalid in ("", "PLAN", "unknown", "goal plan"):
            with self.assertRaises(ValueError):
                selected(invalid)


class WorkDriverDisplayTests(unittest.TestCase):
    def test_running_phase_must_be_inside_the_named_live_pane(self):
        for screen in [pane(["phase: running"], chat="chat"), pane(["phase: running"], width=68)]:
            self.assertTrue(marker(screen, "running"))
        self.assertFalse(marker(pane(["phase: ready"], chat="phase: running"), "running"))
        self.assertFalse(marker(pane(["phase: running"], title="LIVE", chat="LIVE · WorkDriver"), "running"))

    def test_blocked_plan_needs_the_exact_wrapped_receipt_and_publication_fence(self):
        receipt = "ab" * 32
        path = f"coding-candidates/{receipt}.json"
        wrapped = [path[i:i + 35] for i in range(0, len(path), 35)]
        lines = ["phase: blocked", "Candidate staged:", *wrapped]
        screen = pane([*lines, "Publication", "blocked"], chat="chat")
        self.assertTrue(marker(screen, "blocked", receipt))
        self.assertFalse(marker(screen, "blocked", "cd" * 32))
        self.assertFalse(marker(pane(lines, chat="Publication blocked"), "blocked", receipt))
        self.assertFalse(marker(pane(["phase: blocked", "Publication blocked"], chat=path),
                                "blocked", receipt))

    def test_goal_completion_moves_to_the_live_footer(self):
        done = "WorkDriver · completed · round 1"
        self.assertTrue(marker(pane(["no events", done], title="LIVE"), "completed"))
        self.assertFalse(marker(pane([done, ""], title="LIVE"), "completed"))
        self.assertFalse(marker(pane(["phase: running"], chat=done), "completed"))


if __name__ == "__main__":
    unittest.main()
