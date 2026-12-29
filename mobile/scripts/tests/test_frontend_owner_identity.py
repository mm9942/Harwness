"""Synthetic owner identity fixtures. No signing, Git, network or Android tools."""
import importlib.util
import io
import os
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch
import zipfile

spec = importlib.util.spec_from_file_location(
    "provenance", Path(__file__).resolve().parents[1] / "apk-provenance.py"
)
identity = importlib.util.module_from_spec(spec)
spec.loader.exec_module(identity)


class OwnerIdentity(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.mobile = Path(tmp.name)
        self.source = {"commit": "a" * 40, "dirty": False}
        self.enterContext(patch.dict(os.environ, {
            "HARW_REQUIRE_OWNER": "1", "HARW_OWNER_REVISION": self.source["commit"],
            "HARW_OWNER_CERT_SHA256": "c" * 64,
            "HARW_LOCAL_UIA": "1", "HARW_PAIRED_APP_OWNER": "0",
        }))
        self.enterContext(patch.object(identity, "source", return_value=self.source))
        self.lock = self.mobile / "rust/Cargo.lock"
        self.lock.parent.mkdir()
        self.lock.write_bytes(b"fixture")
        self.lib = self.mobile / "libharw_mobile_ffi.so"
        self.lib.write_bytes(b"synthetic")
        self.main = self.mobile / "harw_mobile_ffi.kt"
        self.main.write_text('package uniffi.harw_mobile_ffi\nreturn "harw_mobile_ffi"\n')
        self.paired = self.mobile / "harw_app_paired_ffi.kt"
        self.native = {
            "source": self.source, "abi": "arm64-v8a", "defaultCargoFeatures": True,
            "cargoFeatures": identity.expected_features(),
            "cargoLockSha256": identity.digest(self.lock),
            "librarySha256": identity.digest(self.lib),
            "bindingsSha256": identity.digest(self.main),
        }

    def check(self, native):
        identity.check_owner(self.mobile, native, self.source, self.lib, self.main, self.paired)

    def test_exact_and_missing_inputs(self):
        self.check(self.native)
        for key in self.native:
            with self.subTest(key=key), self.assertRaises(ValueError):
                self.check({k: v for k, v in self.native.items() if k != key})
        with self.assertRaises(ValueError):
            self.check(None)

    def test_native_source_cannot_diverge_or_be_unknown(self):
        for record in [dict(self.source, commit="b" * 40),
                       dict(self.source, dirty=True), dict(self.source, dirty=0), None]:
            with self.assertRaises(ValueError):
                self.check(dict(self.native, source=record))
            with self.assertRaises(ValueError):
                identity.require_revision(self.source, record)

    def test_wrong_feature_abi_lock_and_generated_owner(self):
        for changes in [{"abi": "x86_64"}, {"cargoFeatures": []},
                        {"cargoLockSha256": "0" * 64}, {"librarySha256": "1" * 64}]:
            with self.assertRaises(ValueError):
                self.check(dict(self.native, **changes))
        self.main.write_text('package uniffi.harw_mobile_ffi\nreturn "other"\n')
        with self.assertRaises(ValueError):
            self.check(dict(self.native, bindingsSha256=identity.digest(self.main)))

    def test_paired_must_match_independent_selection(self):
        self.paired.write_text('package uniffi.harw_app_paired_ffi\nreturn "harw_mobile_ffi"\n')
        with self.assertRaises(ValueError):
            self.check(self.native)
        with patch.dict(os.environ, {"HARW_PAIRED_APP_OWNER": "1"}):
            paired = dict(self.native, cargoFeatures=identity.expected_features(),
                          pairedBindingsSha256=identity.digest(self.paired))
            self.check(paired)
            self.paired.write_bytes(b"changed")
            with self.assertRaises(ValueError):
                self.check(paired)

    def test_single_owner_signer_and_elf(self):
        identity.check_signer(["C" * 64])
        for signers in [[], ["d" * 64], ["c" * 64, "c" * 64]]:
            with self.assertRaises(ValueError):
                identity.check_signer(signers)
        with zipfile.ZipFile(io.BytesIO(), "w") as archive:
            archive.writestr("lib/arm64-v8a/libharw_mobile_ffi.so", b"synthetic")
            self.assertEqual(identity.packaged_digest(archive, True), self.native["librarySha256"])
            archive.writestr("lib/arm64-v8a/libharw_app_paired_ffi.so", b"foreign")
            with self.assertRaises(ValueError):
                identity.packaged_digest(archive, True)
