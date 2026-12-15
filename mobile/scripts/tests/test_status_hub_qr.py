"""Synthetic fixtures only. No camera, gateway or private configuration."""
import hashlib
import json
from pathlib import Path
import runpy
import sys
import tempfile
import unittest
from unittest.mock import patch


SCRIPTS = Path(__file__).resolve().parents[1]
with patch.object(sys, "path", [str(SCRIPTS), *sys.path]):
    TOOL = runpy.run_path(str(SCRIPTS / "status-hub-qr"))


def example():
    return {
        "version": 1,
        "owner_node_id": "O" * 128,
        "owner_key_sha256": "11" * 32,
        "owner_onion": "jrgeytcmjrgeytcmjrgeytcmjrgeytcmjrgeytcmjrgeytcmjrgiupqd.onion:65535",
        "owner_status_hub": {
            "node_id": "H" * 128,
            "public_key_hex": bytes(i % 256 for i in range(1952)).hex(),
            "onion": "njvgu2tknjvgu2tknjvgu2tknjvgu2tknjvgu2tknjvgu2tknjvdmsyd.onion:65535",
        },
    }


class StatusHubQrTest(unittest.TestCase):
    def test_android_maximum_vector(self):
        text = TOOL["hub_text"](json.dumps(example()).encode())
        self.assertEqual(len(text), 3588)
        self.assertEqual(
            hashlib.sha256(text.encode("ascii")).hexdigest(),
            "958adf18237a98549e78fdddb866f2e2715012ecd2cf40367848b10996d6ebfa",
        )

    def test_rejects_duplicate_fields_other_purposes_invalid_and_reused_pins(self):
        doc = example()
        hub = doc["owner_status_hub"]
        for invalid in (
            dict(doc, version=True), dict(doc, endpoint="127.0.0.1:1234"),
            dict(doc, owner_status_hub=dict(hub, extra=True)),
            dict(doc, owner_node_id=hub["node_id"]),
            dict(doc, owner_key_sha256=hashlib.sha256(bytes.fromhex(hub["public_key_hex"])).hexdigest()),
            dict(doc, owner_onion=hub["onion"].split(":")[0] + ":443"),
            dict(doc, owner_onion="a" * 56 + ".onion:443"),
            dict(doc, owner_status_hub=dict(hub, public_key_hex="00" * 1952)),
        ):
            with self.assertRaises(ValueError):
                TOOL["hub_text"](json.dumps(invalid).encode())
        with self.assertRaises(ValueError):
            TOOL["hub_text"](b'{"version":1,' + json.dumps(doc).encode()[1:])

    def test_private_input_and_exclusive_output(self):
        try:
            import segno  # noqa: F401
        except ImportError:
            self.skipTest("Rendering requires python3-segno")
        with tempfile.TemporaryDirectory() as work:
            source = Path(work) / "hub.json"
            target = Path(work) / "code.svg"
            source.write_text(json.dumps(example()))
            source.chmod(0o644)
            with self.assertRaises(ValueError):
                TOOL["render"](source, target)
            self.assertFalse(target.exists())
            source.chmod(0o600)
            TOOL["render"](source, target)
            self.assertEqual(target.stat().st_mode & 0o077, 0)
            self.assertIn(b"<svg", target.read_bytes())
            with self.assertRaises(FileExistsError):
                TOOL["render"](source, target)
