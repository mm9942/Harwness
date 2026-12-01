import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path


SCRIPT = Path(__file__).resolve().parents[1] / "provision-owner-profile.py"
PHONE = "phone-efce17fa6e840442e9c895ba3a853990"
PIN = "ab" * 32


def enrolled(**overrides):
    return {
        "device": PHONE,
        "node_id": PHONE,
        "tenant": "mobile",
        "tier": "owner",
        "status": "active",
        "label": "Phone",
        "approve_optin": False,
        "fingerprint": f"blake3:{PIN[:16]}",
        "cloud_files_fingerprint": PIN,
        **overrides,
    }


class OwnerIdentityTests(unittest.TestCase):
    def preflight(self, devices, rejected=()):
        # A check-only child can consume a captured CLI record from stdin. The
        # operational prepare/apply commands always query the installed CLI.
        with tempfile.TemporaryDirectory() as workdir:
            result = subprocess.run(
                [sys.executable, str(SCRIPT), "--check-identity"],
                input=json.dumps({
                    "registry": "/root/.harw/profiles/default/session-host/remote/node-devices.conf",
                    "devices": devices,
                    "rejected_lines": list(rejected),
                }),
                text=True,
                capture_output=True,
                cwd=workdir,
                check=False,
            )
            self.assertEqual(list(Path(workdir).iterdir()), [])
        return result

    def test_exact_owner_with_full_pin_passes_check_only(self):
        result = self.preflight([enrolled(), enrolled(device="other", node_id="other")])
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn(PIN, result.stdout)

    def test_identity_failures_are_reported_before_any_output_artifact(self):
        for case, devices in {
            "unknown": [],
            "same device twice": [enrolled(), enrolled(node_id="other")],
            "same node twice": [enrolled(), enrolled(device="other")],
            "wrong tenant": [enrolled(tenant="other")],
            "wrong node": [enrolled(node_id="other")],
            "revoked": [enrolled(status="revoked")],
            "non-owner": [enrolled(tier="operator")],
            "shortened pin": [enrolled(cloud_files_fingerprint=PIN[:16])],
            "malformed pin": [enrolled(cloud_files_fingerprint="z" * 64)],
            "zero pin": [enrolled(cloud_files_fingerprint="0" * 64)],
            "missing pin": [enrolled(cloud_files_fingerprint=None)],
        }.items():
            with self.subTest(case=case):
                result = self.preflight(devices)
                self.assertEqual(result.returncode, 1, result.stderr)
                self.assertIn("Owner identity refused", result.stderr)
                self.assertEqual(result.stdout, "")

    def test_rejected_registry_entries_fail_closed(self):
        result = self.preflight([enrolled()], [{"line": 2, "text": f"{PHONE}|broken"}])
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("Owner identity refused", result.stderr)
        self.assertEqual(result.stdout, "")

    def test_unrelated_rejected_registry_row_leaves_exact_owner_eligible(self):
        result = self.preflight([enrolled()], [{"line": 2, "text": "unrelated-node|broken"}])
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn(PIN, result.stdout)
