"""Exercise Beta publication in a disposable feed with synthetic APKs."""

import hashlib
import json
from pathlib import Path
import subprocess
import tempfile
import unittest


PUBLISHER = Path(__file__).resolve().parents[1] / "publish-update"
BASE = "https://updates.invalid"


def executable(path, commands):
    path.write_text("#!/bin/bash\nset -eu\n" + commands + "\n")
    path.chmod(0o700)


class PublishUpdateTest(unittest.TestCase):
    def setUp(self):
        work = tempfile.TemporaryDirectory()
        self.addCleanup(work.cleanup)
        root = Path(work.name)
        feed = root / "feed"
        apks = feed / "apk"
        apks.mkdir(parents=True)
        for manifest, filename, version in (
            ("latest.json", "harw-1.apk", 1),
            ("latest-beta.json", "harw-beta-2.apk", 2),
        ):
            previous = b"old " + filename.encode()
            (apks / filename).write_bytes(previous)
            (feed / manifest).write_text(json.dumps({
                "channel": "stable" if version == 1 else "beta",
                "sha256": hashlib.sha256(previous).hexdigest(),
                "size": len(previous), "versionName": f"test.{version}",
                "versionCode": version, "apkUrl": f"{BASE}/apk/{filename}",
            }))
        candidate = root / "candidate.apk"
        payload = b"partial\x00complete synthetic apk"
        candidate.write_bytes(payload)

        # Run the unchanged script with no sibling push sender or inherited environment.
        script = root / "scripts" / "publish-update"
        script.parent.mkdir()
        script.write_bytes(PUBLISHER.read_bytes())
        sdk = root / "sdk"
        tools = sdk / "build-tools" / "37.0.0"
        tools.mkdir(parents=True)
        executable(tools / "aapt2", """
[[ "$1" == dump && "$2" == badging && -s "$3" ]]
case "$3" in
    */harw-1.apk) code=1 ;;
    */harw-beta-2.apk) code=2 ;;
    *) code=3 ;;
esac
if [[ "$code" == 3 && -e "$HOME/badging" ]]; then
    cat "$HOME/badging"
else
    echo "package: name='dev.harw.mobile' versionCode='$code' versionName='test.$code'"
fi
""")
        executable(tools / "apksigner", r"""
[[ "$1" == verify && -f "${!#}" ]]
cert=0
case "${!#}" in
    */harw-1.apk) ;;
    */harw-beta-2.apk) [[ ! -e "$HOME/different-beta" ]] || cert=2 ;;
    *) cmp -s -- "$HOME/candidate.apk" "${!#}" || exit 74 ;;
esac
if [[ "$2" == --print-certs ]]; then
    echo 'Number of signers: 1'
    printf 'Signer #1 certificate SHA-256 digest: %064d\n' "$cert"
    if [[ -e "$HOME/extra-signer" ]]; then
        printf 'Signer #2 certificate SHA-256 digest: %064d\n' "$cert"
    fi
fi
""")
        commands = root / "bin"
        commands.mkdir()
        for tool in "ls sort tail grep sed mkdir flock mktemp chmod mv rm dirname python3 head cat cmp".split():
            (commands / tool).symlink_to(Path("/usr/bin") / tool)
        copy = commands / "cp"
        copy.symlink_to("/usr/bin/cp")
        self.feed, self.apks, self.root, self.payload, self.copy = feed, apks, root, payload, copy

        def publish(**env):
            return subprocess.run(
                ["/bin/bash", "--noprofile", "--norc", script, candidate, "test notes"],
                cwd=root, capture_output=True, timeout=10,
                env={
                    "HOME": str(root), "TMPDIR": str(root), "PATH": str(commands),
                    "ANDROID_HOME": str(sdk), "HARW_FCM_KEY": str(root / "absent"),
                    "HARW_UPD_ROOT": str(feed), "HARW_UPD_BASE": BASE, "HARW_UPD_CHANNEL": "beta", **env,
                },
            )

        def contents():
            return {
                path.relative_to(feed).as_posix(): path.read_bytes()
                for path in feed.rglob("*") if path.is_file() and path.name != ".publish.lock"
            }

        self.publish, self.contents = publish, contents

    def test_partial_copy_keeps_both_feeds_and_allows_clean_beta_retry(self):
        copy, feed, payload, root = self.copy, self.feed, self.payload, self.root
        contents, publish = self.contents, self.publish
        copy.unlink()
        executable(copy, """
source_file=${@: -2:1}
target=${!#}
[[ "$source_file" == "$HOME/candidate.apk" && "${target%/*}" == "$HARW_UPD_ROOT/apk" ]]
# Only completed files may match the update service's public .apk route.
[[ -f "$target" && ! -s "$target" && "$target" != *.apk ]]
head -c 7 -- "$source_file" > "$target"
[[ ! -e "$HARW_UPD_ROOT/apk/harw-beta-3.apk" ]]
cat -- "$target" > "$HOME/written-prefix"
exit 73
""")

        before = contents()
        failed = publish()
        self.assertEqual(failed.returncode, 73, failed.stderr)
        self.assertEqual((root / "written-prefix").read_bytes(), payload[:7])
        self.assertEqual(contents(), before)

        # A successful copy exit alone cannot establish that the published
        # bytes are the ones that passed APK validation.
        executable(copy, """
head -c 7 -- "$HOME/candidate.apk" > "${!#}"
""")
        invalid = publish()
        self.assertEqual(invalid.returncode, 74, invalid.stderr)
        self.assertEqual(contents(), before)

        copy.unlink()
        copy.symlink_to("/usr/bin/cp")
        retry = publish()
        self.assertEqual(retry.returncode, 0, retry.stderr)
        manifest = (feed / "latest-beta.json").read_bytes()
        self.assertEqual(contents(), before | {
            "latest-beta.json": manifest, "apk/harw-beta-3.apk": payload,
        })
        result = json.loads(manifest)
        self.assertEqual(result, json.loads(retry.stdout))
        self.assertEqual(result["channel"], "beta")
        self.assertEqual(result["versionCode"], 3)
        self.assertEqual(result["versionName"], "test.3")
        self.assertEqual(result["apkUrl"], f"{BASE}/apk/harw-beta-3.apk")
        self.assertEqual(result["size"], len(payload))
        self.assertEqual(result["sha256"], hashlib.sha256(payload).hexdigest())

    def rejected(self, **env):
        before = self.contents()
        result = self.publish(**env)
        self.assertNotEqual(result.returncode, 0, result.stdout)
        self.assertEqual(self.contents(), before)

    def test_beta_needs_verified_stable_and_beta_predecessors(self):
        for manifest in ("latest.json", "latest-beta.json"):
            path = self.feed / manifest
            valid = path.read_bytes()
            for key, invalid in (
                ("channel", "other"), ("versionCode", True), ("versionName", "stale"),
                ("apkUrl", "https://elsewhere.invalid/apk/harw-1.apk"),
                ("size", 1), ("sha256", "0" * 64),
            ):
                with self.subTest(manifest=manifest, field=key):
                    path.write_text(json.dumps(json.loads(valid) | {key: invalid}))
                    self.rejected()
            path.write_bytes(valid)
        (self.feed / "latest.json").unlink()
        self.rejected()

    def test_malformed_or_ambiguous_package_metadata(self):
        row = "package: name='dev.harw.mobile' versionCode='3' versionName='test.3'"
        for lines in (
            row.split(" versionName")[0], row.replace("test.3", ""),
            row.replace("test.3", " "), row + "\n" + row, row + " versionCode='4'",
            row.replace("'3'", "'2100000001'"), row.replace("mobile", "other"),
        ):
            with self.subTest(badging=lines):
                (self.root / "badging").write_text(lines + "\n")
                self.rejected()

    def test_signing_identity_includes_retained_beta_and_rejects_second_signer(self):
        for flag in ("extra-signer", "different-beta"):
            with self.subTest(flag=flag):
                (self.root / flag).touch()
                self.rejected()
                (self.root / flag).unlink()

    def test_orphan_retry_requires_identical_apk_and_never_clobbers(self):
        artifact = self.apks / "harw-beta-3.apk"
        artifact.write_bytes(b"other")
        self.rejected()
        artifact.write_bytes(self.payload)
        ino = artifact.stat().st_ino
        outcome = self.publish()
        self.assertEqual(outcome.returncode, 0, outcome.stderr)
        self.assertEqual(artifact.stat().st_ino, ino)
        self.rejected()  # version already current

    def test_publisher_does_not_follow_links_or_predictable_temp_names(self):
        target = self.root / "private"
        target.write_bytes(self.payload)
        for path in (self.apks / "harw-beta-3.apk", self.feed / ".publish.lock"):
            path.unlink(missing_ok=True)
            path.symlink_to(target)
            self.rejected()
            self.assertEqual(target.read_bytes(), self.payload)
            path.unlink()
        (self.feed / "latest-beta.json.tmp").symlink_to(target)
        outcome = self.publish()
        self.assertEqual(outcome.returncode, 0, outcome.stderr)
        self.assertEqual(target.read_bytes(), self.payload)

    def test_provenance_matches_bytes_and_marker_is_derived_from_build(self):
        source = self.root / "candidate.provenance.json"
        commit = "e" * 40
        proof = {
            "versionCode": 3, "versionName": "test.3", "source": {"commit": commit},
            "channel": "beta", "verification": {"apk": "passed"},
            "signerCertificateSha256": ["0" * 64], "apkSha256": "a" * 64,
        }
        source.write_text(json.dumps(proof))
        self.rejected(HARW_UPD_PROVENANCE=str(source))
        proof["apkSha256"] = hashlib.sha256(self.payload).hexdigest()
        source.write_text(json.dumps(proof))
        result = self.publish(HARW_UPD_PROVENANCE=str(source))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual((self.feed / "last-commit-beta").read_text(), commit + "\n")
        self.assertEqual((self.feed / "beta-3-provenance.json").read_bytes(), source.read_bytes())

    def test_initial_stable_can_establish_the_first_signer(self):
        for manifest in ("latest.json", "latest-beta.json"):
            (self.feed / manifest).unlink()
        outcome = self.publish(HARW_UPD_CHANNEL="stable")
        self.assertEqual(outcome.returncode, 0, outcome.stderr)
        self.assertEqual(json.loads(outcome.stdout)["channel"], "stable")
        self.assertEqual((self.apks / "harw-3.apk").read_bytes(), self.payload)


if __name__ == "__main__":
    unittest.main()
