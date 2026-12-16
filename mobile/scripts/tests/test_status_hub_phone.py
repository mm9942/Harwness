"""Synthetic private profile to Android Status Hub document. No network or real keys."""
import hashlib
import json
import os
from pathlib import Path
import runpy
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch


SCRIPTS = Path(__file__).resolve().parents[1]
PROGRAM = SCRIPTS / "status-hub-qr"
with patch.object(sys, "path", [str(SCRIPTS), *sys.path]):
    TOOL = runpy.run_path(str(PROGRAM))
    from public_profile import parse_profile


def approved_profile():
    return {
        "version": 1,
        "label": "Owner · private label",
        "server_node_id": "chat-01",
        "server_public_key_hex": "AB" * 1952,
        "onion": "jrgeytcmjrgeytcmjrgeytcmjrgeytcmjrgeytcmjrgeytcmjrgiupqd.onion:443",
        "owner_status_hub": {
            "node_id": "hub-02",
            "public_key_hex": "CD" * 1952,
            "onion": "njvgu2tknjvgu2tknjvgu2tknjvgu2tknjvgu2tknjvgu2tknjvdmsyd.onion:8443",
        },
    }


class PhoneFileTest(unittest.TestCase):
    def setUp(self):
        work = tempfile.TemporaryDirectory()
        self.addCleanup(work.cleanup)
        self.root = Path(work.name)
        self.source = self.root / "private.json"
        self.phone = self.root / "phone.json"
        self.profile = approved_profile()
        self.write(self.profile)

    def write(self, profile):
        self.source.write_text(json.dumps(profile), encoding="utf-8")
        self.source.chmod(0o600)

    def run_export(self):
        result = subprocess.run(
            [sys.executable, "-B", "-S", str(PROGRAM), "--phone-file", self.source, self.phone],
            stdout=subprocess.PIPE, stderr=subprocess.PIPE, check=False, timeout=10,
        )
        self.assertEqual(result.stdout, b"")
        for value in (str(self.source), self.profile["onion"], "private label", "CD" * 20):
            self.assertNotIn(value.encode("utf-8"), result.stderr)
        return result

    def test_owner_digest_uses_raw_bytes_and_only_the_hub_pin_goes_to_the_phone(self):
        result = self.run_export()
        self.assertEqual(result.returncode, 0, result.stderr)
        doc = self.phone.read_bytes()
        expected = {
            "version": 1,
            "owner_node_id": "chat-01",
            "owner_key_sha256": hashlib.sha256(bytes([0xAB]) * 1952).hexdigest(),
            "owner_onion": self.profile["onion"],
            "owner_status_hub": dict(self.profile["owner_status_hub"], public_key_hex="cd" * 1952),
        }
        self.assertEqual(json.loads(doc), expected)
        self.assertEqual(self.phone.stat().st_mode & 0o777, 0o600)
        self.assertTrue(TOOL["hub_text"](doc).startswith("HARW:STATUS-HUB:1:"))
        self.assertNotEqual(self.run_export().returncode, 0)
        self.assertEqual(self.phone.read_bytes(), doc)
        self.assertEqual(json.loads(self.source.read_bytes()), self.profile)

    def test_normal_pairing_remains_separate_and_an_optional_direct_route_is_dropped(self):
        paired = self.source.read_bytes()
        with self.assertRaises(ValueError):
            parse_profile(paired)
        public = {k: v for k, v in self.profile.items() if k != "owner_status_hub"}
        no_endpoint = json.dumps(public).encode()
        with self.assertRaises(ValueError):
            parse_profile(no_endpoint)
        for direct in ("", "127.0.0.1:8412"):
            self.write(dict(self.profile, endpoint=direct))
            TOOL["export_phone_file"](self.source, self.phone)
            self.assertNotIn(b"127.0.0.1", self.phone.read_bytes())
            self.assertNotIn(b"endpoint", self.phone.read_bytes())
            self.phone.unlink()

    def test_refuses_incomplete_or_conflicting_pins_and_unrelated_fields(self):
        p = self.profile
        hub = p["owner_status_hub"]
        for invalid in (
            dict(p, version=True), dict(p, onion=""), dict(p, label=" \n "),
            dict(p, server_public_key_hex="00" * 1952), dict(p, server_public_key_hex="bad"),
            dict(p, endpoint="not a route"), dict(p, admin_url="unrelated"),
            dict(p, owner_status_hub=None), dict(p, owner_status_hub=dict(hub, extra=True)),
            dict(p, owner_status_hub=dict(hub, node_id=p["server_node_id"])),
            dict(p, owner_status_hub=dict(hub, public_key_hex=p["server_public_key_hex"].lower())),
            dict(p, owner_status_hub=dict(hub, onion=p["onion"].split(":")[0] + ":8443")),
        ):
            self.write(invalid)
            with self.assertRaises(ValueError):
                TOOL["export_phone_file"](self.source, self.phone)
            self.assertFalse(self.phone.exists())
        self.source.write_bytes(b'{"version":1,' + json.dumps(p).encode()[1:])
        self.assertNotEqual(self.run_export().returncode, 0)
        self.assertFalse(self.phone.exists())

    def test_private_regular_input_and_trusted_output_path(self):
        self.source.chmod(0o644)
        with self.assertRaises(ValueError):
            TOOL["export_phone_file"](self.source, self.phone)
        self.source.chmod(0o600)
        second = self.root / "link"
        os.link(self.source, second)
        with self.assertRaises(ValueError):
            TOOL["export_phone_file"](self.source, self.phone)
        second.unlink()
        second.symlink_to(self.root, target_is_directory=True)
        with self.assertRaises(OSError):
            TOOL["export_phone_file"](self.source, second / self.phone.name)
        self.assertFalse(self.phone.exists())
        self.source.write_bytes(self.source.read_bytes() + b" " * (16 * 1024))
        with self.assertRaises(ValueError):
            TOOL["export_phone_file"](self.source, self.phone)
        self.assertFalse(self.phone.exists())
