"""Run with python3 -B mobile/scripts/test_common_app_sdk.py."""

import json
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

import common_app_sdk as sdk


class ManifestTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        for name in sdk.REQUIRED:
            path = self.root / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(name)
        (self.root / sdk.REVISION).write_text("a" * 40 + "\n")
        jna = patch.object(sdk, "JNA_DIGEST", sdk.digest(self.root / sdk.JNA))
        jna.start()
        self.addCleanup(jna.stop)
        self.pin = sdk.create(self.root)

    def test_roundtrip(self):
        sdk.verify(self.root, self.pin)
        self.assertEqual(self.pin, sdk.digest(self.root / sdk.MANIFEST))
        for line in (self.root / sdk.SUMS).read_text().splitlines():
            checksum, name = line.split("  ")
            self.assertEqual(checksum, sdk.digest(self.root / name))

    def test_foreign_pin(self):
        with self.assertRaises(ValueError):
            sdk.verify(self.root, "0" * 64)

    def test_every_artifact_is_bound(self):
        for name in sdk.REQUIRED | {sdk.SUMS, sdk.MANIFEST}:
            with self.subTest(name=name):
                path = self.root / name
                original = path.read_bytes()
                path.write_bytes(original + b"!")
                with self.assertRaises(ValueError):
                    sdk.verify(self.root, self.pin)
                path.write_bytes(original)

    def test_unsupported_contract_even_if_pinned(self):
        path = self.root / sdk.MANIFEST
        record = json.loads(path.read_bytes())
        record["contractVersion"] = 2
        path.write_text(json.dumps(record, sort_keys=True, indent=2) + "\n")
        with self.assertRaises(ValueError):
            sdk.verify(self.root, sdk.digest(path))

    def test_extra_source(self):
        (self.root / "source/Additional.kt").touch()
        with self.assertRaises(ValueError):
            sdk.verify(self.root, self.pin)

    def test_missing_bindings(self):
        (self.root / next(n for n in sdk.REQUIRED if n.startswith("uniffi/"))).unlink()
        with self.assertRaises(ValueError):
            sdk.verify(self.root, self.pin)

    def test_linked_directory(self):
        (self.root / "jni").rename(self.root / "real")
        (self.root / "jni").symlink_to("real")
        with self.assertRaises(ValueError):
            sdk.verify(self.root, self.pin)


if __name__ == "__main__":
    unittest.main()
