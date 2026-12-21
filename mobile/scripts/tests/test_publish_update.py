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
    def test_partial_copy_keeps_both_feeds_and_allows_clean_beta_retry(self):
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
            (apks / filename).write_bytes(b"old " + filename.encode())
            (feed / manifest).write_text(json.dumps({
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
echo "package: name='dev.harw.mobile' versionCode='3' versionName='test.3'"
""")
        executable(tools / "apksigner", """
[[ "$1" == verify && -f "${!#}" ]]
if [[ "${!#}" != "$HARW_UPD_ROOT/apk/harw-1.apk" ]]; then
    cmp -s -- "$HOME/candidate.apk" "${!#}" || exit 74
fi
if [[ "$2" == --print-certs ]]; then
    printf 'Signer #1 certificate SHA-256 digest: %064d\\n' 0
fi
""")
        commands = root / "bin"
        commands.mkdir()
        for tool in "ls sort tail grep sed mkdir flock mktemp chmod mv rm dirname python3 head cat cmp".split():
            (commands / tool).symlink_to(Path("/usr/bin") / tool)
        copy = commands / "cp"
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

        def publish():
            return subprocess.run(
                ["/bin/bash", "--noprofile", "--norc", script, candidate, "test notes"],
                cwd=root, capture_output=True, timeout=10,
                env={
                    "HOME": str(root), "TMPDIR": str(root), "PATH": str(commands),
                    "ANDROID_HOME": str(sdk), "HARW_FCM_KEY": str(root / "absent"),
                    "HARW_UPD_ROOT": str(feed), "HARW_UPD_BASE": BASE, "HARW_UPD_CHANNEL": "beta",
                },
            )

        def contents():
            return {
                path.relative_to(feed).as_posix(): path.read_bytes()
                for path in feed.rglob("*") if path.is_file() and path.name != ".publish.lock"
            }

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


if __name__ == "__main__":
    unittest.main()
