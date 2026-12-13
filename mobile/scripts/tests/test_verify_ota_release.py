import hashlib
import json
import os
from pathlib import Path
import runpy
import struct
import tempfile
import unittest
from unittest.mock import patch
import zipfile


HERE = Path(__file__).resolve()
VERIFY = runpy.run_path(str(HERE.parents[1] / "verify-ota-release.py"))["verify_release"]
MODULE = VERIFY.__globals__
COMMIT = "a" * 40
SIGNER = "b" * 64
VERSION = "0.4.20-beta.14"
NEXT_CODE = 75


def elf(suffix, machine=183):
    header = bytearray(64)
    header[:7] = b"\x7fELF\x02\x01\x01"
    struct.pack_into("<HHI", header, 16, 3, machine, 1)
    return bytes(header) + suffix


def sha(blob):
    return hashlib.sha256(blob).hexdigest()


class VerifyOtaReleaseTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        base = Path(temporary.name)
        self.repo = base / "checkout"
        self.generated = self.repo / "mobile/android/app/build/generated"
        self.library = self.generated / MODULE["NATIVE_ENTRY"].replace("lib/", "jniLibs/", 1)
        self.library.parent.mkdir(parents=True)
        self.generated_library = elf(b"debug symbols")
        self.library.write_bytes(self.generated_library)
        self.ota = base / "ota"
        (self.ota / "apk").mkdir(parents=True)
        self.apk = base / "app-release.apk"
        self.binding = self.generated / MODULE["BINDING"]
        self.binding.parent.mkdir(parents=True)
        self.binding.write_bytes(b"generated Kotlin evidence")
        self.lock_hash = sha(b"locked dependency bytes")
        self.native = {
            "source": {"commit": COMMIT, "dirty": False},
            "abi": "arm64-v8a",
            "cargoFeatures": sorted(MODULE["EXPECTED_FEATURES"]),
            "defaultCargoFeatures": True,
            "cargoLockSha256": self.lock_hash,
            "librarySha256": sha(self.generated_library),
            "bindingsSha256": sha(self.binding.read_bytes()),
        }
        self.instrumentation = []
        self.predecessors = {
            "stable": self.write_predecessor("stable", "harw", 61, "0.4.19"),
            "beta": self.write_predecessor("beta", "harw-beta", 74, "0.4.20-beta.13"),
        }
        self.signers = {}
        self.write_candidate(self.generated_library)
        self.patches = patch.dict(MODULE, {
            "command": self.command,
            "check_checkout": lambda repo, commit: (VERSION, NEXT_CODE, "28.2.13676358", self.lock_hash),
            "inspect_apk": self.inspect_apk,
        })
        self.patches.start()
        self.addCleanup(self.patches.stop)

    def write_predecessor(self, channel, prefix, code, version):
        artifact = self.ota / "apk" / f"{prefix}-{code}.apk"
        content = f"synthetic {channel} predecessor".encode()
        artifact.write_bytes(content)
        filename = "latest.json" if channel == "stable" else "latest-beta.json"
        (self.ota / filename).write_text(json.dumps({
            "channel": channel,
            "versionCode": code,
            "versionName": version,
            "apkUrl": f"https://upd.harw.dev/apk/{artifact.name}",
            "sha256": sha(content),
            "size": len(content),
        }))
        return artifact, version, str(code)

    def write_candidate(self, binary, extra_entry=None):
        with zipfile.ZipFile(self.apk, "w") as archive:
            archive.writestr(MODULE["NATIVE_ENTRY"], binary)
            archive.writestr(MODULE["JNA_ENTRY"], elf(b"jna sample"))
            if extra_entry:
                archive.writestr(*extra_entry)
        self.provenance = {
            "source": {"commit": COMMIT, "dirty": False},
            "versionName": VERSION,
            "versionCode": NEXT_CODE,
            "channel": "beta",
            "variant": "release",
            "apkSha256": sha(self.apk.read_bytes()),
            "signerCertificateSha256": [SIGNER],
            "packagedArm64LibrarySha256": sha(binary),
            "bindingsSha256": sha(self.binding.read_bytes()),
            "nativeBuild": self.native,
        }
        self.write_records()

    def write_records(self):
        (self.generated / "harw-native-provenance.json").write_text(json.dumps(self.native))
        self.apk.with_suffix(".provenance.json").write_text(json.dumps(self.provenance))

    def inspect_apk(self, apk):
        if apk == self.apk:
            version, code = VERSION, str(NEXT_CODE)
        else:
            version, code = next((version, code) for path, version, code in self.predecessors.values() if path == apk)
        return ("dev.harw.mobile", version, code, self.signers.get(apk, SIGNER))

    def command(self, *args):
        self.instrumentation.append(args)
        return b""

    def verify(self):
        return VERIFY(self.repo, self.apk, self.ota, COMMIT)

    def test_accepts_identical_bridge_and_runs_existing_apk_packaging_gate(self):
        report = self.verify()
        self.assertEqual(report["nativePackaging"], "identical")
        self.assertEqual(report["previousStableVersionCode"], 61)
        self.assertEqual(report["previousBetaVersionCode"], 74)
        self.assertEqual(report["apkSha256"], sha(self.apk.read_bytes()))
        self.assertIn(("bash", self.repo / "mobile/scripts/verify-apk", "--require-local-uia", self.apk), self.instrumentation)

    def test_only_exact_reproduced_strip_is_accepted(self):
        packaged = elf(b"stripped")
        self.write_candidate(packaged)
        with patch.dict(MODULE, {"stripped_digest": lambda library, ndk: sha(packaged)}):
            self.assertEqual(self.verify()["nativePackaging"], "ndk-strip-unneeded")
        with patch.dict(MODULE, {"stripped_digest": lambda library, ndk: sha(elf(b"different strip"))}):
            with self.assertRaisesRegex(ValueError, "exact NDK strip-unneeded"):
                self.verify()

    def test_strip_uses_exact_pinned_ndk_and_mode(self):
        ndk = self.repo.parent / "ndk"
        binary = ndk / "toolchains/llvm/prebuilt/linux-x86_64/bin/llvm-strip"
        binary.parent.mkdir(parents=True)
        binary.touch(mode=0o700)
        properties = ndk / "source.properties"
        properties.write_text("Pkg.Revision = 28.2.13676358\n")
        stripped = elf(b"result from pinned tool")

        def strip(*args):
            tool, flag, option, output, source = args
            self.assertEqual((tool, flag, option, source), (binary, "--strip-unneeded", "-o", self.library))
            self.assertNotEqual(output, self.library)
            output.write_bytes(stripped)
            return b""

        with patch.dict(os.environ, {"ANDROID_NDK_HOME": str(ndk)}), patch.dict(MODULE, {"command": strip}):
            self.assertEqual(MODULE["stripped_digest"](self.library, "28.2.13676358"), sha(stripped))
            properties.write_text("Pkg.Revision = 28.2.13676357\n")
            with self.assertRaisesRegex(ValueError, "source-pinned NDK"):
                MODULE["stripped_digest"](self.library, "28.2.13676358")

    def test_rejects_stale_bindings_lock_and_dirty_build(self):
        for key, value, message in (
            ("cargoLockSha256", "0" * 64, "committed Cargo.lock"),
            ("bindingsSha256", "0" * 64, "UniFFI"),
            ("source", {"commit": COMMIT, "dirty": 0}, "exact clean source"),
        ):
            with self.subTest(key=key):
                original = self.native[key]
                self.native[key] = value
                self.write_records()
                with self.assertRaisesRegex(ValueError, message):
                    self.verify()
                self.native[key] = original

    def test_rejects_modified_predecessor_or_signer_and_foreign_abi(self):
        beta, _, _ = self.predecessors["beta"]
        self.signers[beta] = "c" * 64
        with self.assertRaisesRegex(ValueError, "signing chain"):
            self.verify()
        self.signers.clear()
        stable, _, _ = self.predecessors["stable"]
        old = stable.read_bytes()
        stable.write_bytes(old + b"bad")
        with self.assertRaisesRegex(ValueError, "predecessor APK hash"):
            self.verify()
        stable.write_bytes(old)
        self.write_candidate(elf(b"bad CPU", machine=62))
        with self.assertRaisesRegex(ValueError, "ARM64 ELF"):
            self.verify()
        self.write_candidate(self.generated_library, ("lib/x86_64/libmore.so", elf(b"foreign")))
        with self.assertRaisesRegex(ValueError, "unexpected native APK architecture"):
            self.verify()

    def test_rejects_retained_beta_older_than_the_public_floor(self):
        floor = MODULE["PUBLIC_BETA_FLOOR"]
        self.predecessors["beta"] = self.write_predecessor("beta", "harw-beta", floor - 1, "0.4.20-beta.12")
        with self.assertRaisesRegex(ValueError, "older than the public Beta floor"):
            self.verify()

    def test_rejects_debug_variant_and_equal_published_version(self):
        with patch.dict(MODULE, {"command": lambda *args: b"application-debuggable\n"}):
            with self.assertRaisesRegex(ValueError, "debuggable APK"):
                self.verify()
        self.predecessors["beta"] = self.write_predecessor("beta", "harw-beta", NEXT_CODE, VERSION)
        with self.assertRaisesRegex(ValueError, "must exceed both channels"):
            self.verify()

    def test_clean_source_check_is_pinned_and_refuses_dirty_tree(self):
        check = MODULE["check_checkout"]
        checkouts = runpy.run_path(str(HERE.parents[1] / "verify-ota-release.py"))
        clean_check = checkouts["check_checkout"]
        source = f'versionCode = {NEXT_CODE}\nversionName = "{VERSION}"\nndkVersion = "28.2.13676358"\n'.encode()
        lockfile = self.repo / MODULE["LOCKFILE"]
        lockfile.parent.mkdir(parents=True)
        lockfile.write_bytes(b"locked dependency bytes")

        def git(*args):
            if args[3] == "rev-parse":
                return COMMIT.encode()
            if args[3] == "status":
                return b""
            return source if args[-1].endswith(".kts") else lockfile.read_bytes()

        with patch.dict(clean_check.__globals__, {"command": git}):
            self.assertEqual(clean_check(self.repo, COMMIT), check(self.repo, COMMIT))
        with patch.dict(clean_check.__globals__, {
            "command": lambda *args: b" M tracked" if args[3] == "status" else git(*args),
        }):
            with self.assertRaisesRegex(ValueError, "source checkout is dirty"):
                clean_check(self.repo, COMMIT)


if __name__ == "__main__":
    unittest.main()
