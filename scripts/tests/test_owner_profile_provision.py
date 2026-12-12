import importlib.util
import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch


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
        other = enrolled(device="other", node_id="other", fingerprint="blake3:" + "cd" * 8,
                         cloud_files_fingerprint="cd" * 32)
        result = self.preflight([enrolled(), other])
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn(PIN, result.stdout)

    def test_identity_failures_are_reported_before_any_output_artifact(self):
        for case, devices in {
            "unknown": [],
            "same device twice": [enrolled(), enrolled(node_id="other")],
            "same node twice": [enrolled(), enrolled(device="other")],
            "same pin twice": [enrolled(), enrolled(device="other", node_id="other")],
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

    def test_unrelated_rejected_registry_row_blocks_gateway_admission(self):
        result = self.preflight([enrolled()], [{"line": 2, "text": "unrelated-node|broken"}])
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("Owner identity refused", result.stderr)
        self.assertEqual(result.stdout, "")


class PeerPinPolicyTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        spec = importlib.util.spec_from_file_location("provision_owner_profile", SCRIPT)
        assert spec.loader is not None
        cls.provisioner = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(cls.provisioner)

    def test_owner_terminal_prefers_zsh_and_falls_back_only_when_missing(self):
        for missing, name, args, probe_flags in (
            (set(), "zsh", ["-i"], ["-f"]),
            ({"zsh"}, "bash", ["--noprofile", "--norc", "-i"], ["--noprofile", "--norc"]),
        ):
            def resolve(path, *, strict):
                self.assertTrue(strict)
                if path.name in missing:
                    raise FileNotFoundError(path)
                return Path("/usr/bin") / path.name

            with self.subTest(shell=name), patch.object(Path, "resolve", resolve), patch.object(
                self.provisioner, "read_protected",
            ) as protected:
                profile = self.provisioner.owner_terminal_shell()
                self.assertEqual(profile["program"], f"/usr/bin/{name}")
                self.assertEqual(profile["args"], args)
                self.assertEqual(profile["probe_args"][:-1], probe_flags + ["-c"])
                protected.assert_called_once_with(Path("/usr/bin") / name, executable=True)

    def test_valid_unrelated_pin_and_comments_leave_phone_eligible(self):
        report = f"# peers\r\n {PHONE} | {'ab' * 1952}\r\nother|{'CD' * 1952}\r\n"
        self.assertIsNone(self.provisioner.check_peer_pins(report.encode()))

    def test_invalid_or_duplicate_unrelated_pins_block_gateway_startup(self):
        for case, other in {
            "short key": "other|abcd\n",
            "invalid hex": "other|" + "zz" * 1952 + "\n",
            "empty node": "|" + "cd" * 1952 + "\n",
            "duplicate node": f"other|{'cd' * 1952}\nother|{'ef' * 1952}\n",
            "phone key reused": "other|" + "AB" * 1952 + "\n",
        }.items():
            with self.subTest(case=case):
                peers = f"{PHONE}|{'ab' * 1952}\n{other}"
                with self.assertRaisesRegex(self.provisioner.Refused, "Owner identity refused"):
                    self.provisioner.check_peer_pins(peers.encode())
