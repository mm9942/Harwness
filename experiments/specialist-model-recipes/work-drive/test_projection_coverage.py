import tempfile
import unittest
from pathlib import Path
from projection_coverage import audit

ROOT = Path(__file__).parent


class ProjectionCoverageTest(unittest.TestCase):
    def test_exact_pinned_cases_and_unreachable_joint_components(self):
        r = audit(ROOT / 'cases.rs', ROOT / 'driver.rs')
        self.assertEqual(r['case_count'], 24)
        self.assertEqual(r['gold_claims'], {'Refuted': 13, 'Supported': 5, 'Unknown': 6})
        self.assertEqual(r['required_abstentions'], 3)
        self.assertEqual(r['proxy_claim_ceiling'], 11)
        self.assertEqual(r['strict_joint_ceiling'], 8)
        self.assertEqual(r['structural_action_ceiling'], 20)
        self.assertEqual(r['action_conflicting_groups'], [['reed', 'lime']])
        self.assertFalse(r['driver_executed'])

    def test_same_projected_input_different_deadline_is_not_model_error(self):
        r = audit(ROOT / 'cases.rs', ROOT / 'driver.rs')
        self.assertEqual(r['action_conflicting_groups'], [['reed', 'lime']])
        self.assertEqual(r['excluded_observation_fields'], ['observations'])

    def test_unpinned_projection_fails_closed(self):
        with tempfile.TemporaryDirectory() as temp:
            path = Path(temp) / 'driver.rs'
            path.write_bytes((ROOT / 'driver.rs').read_bytes() + b'\n')
            with self.assertRaisesRegex(ValueError, 'driver pin'):
                audit(ROOT / 'cases.rs', path)

if __name__ == '__main__':
    unittest.main()
