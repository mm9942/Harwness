"""Publish synthetic CLI archives into disposable update directories."""
import gzip
import hashlib
from importlib.machinery import SourceFileLoader
import importlib.util
import io
import json
import os
from pathlib import Path
import stat
import subprocess
import sys
import tarfile
import tempfile
import unittest
from unittest import mock

ROOT = Path(__file__).resolve().parents[2]
SCRIPT = ROOT / "scripts/publish-cli-update"
BASE = "https://updates.invalid"
X86, ARM = "x86_64-unknown-linux-gnu", "aarch64-unknown-linux-gnu"

loader = SourceFileLoader("publish_cli_update", str(SCRIPT))
publisher = importlib.util.module_from_spec(importlib.util.spec_from_loader(loader.name, loader))
loader.exec_module(publisher)

FILES = publisher.bundle.BINARIES | publisher.bundle.DOCUMENTS | {publisher.bundle.LAYOUT}


def archive_name(version, target):
    return f"harw-v{version}-{target}.tar.gz"


class PublishCliUpdateTest(unittest.TestCase):
    def setUp(self):
        work = tempfile.TemporaryDirectory()
        self.addCleanup(work.cleanup)
        self.work = Path(work.name)
        self.feed = self.work / "feed"
        self.cli = self.feed / "cli"
        self.dist = self.work / "dist"
        self.dist.mkdir()

    def archive(self, version, target, drop=(), layout=b"1 linux-product\n", harw=None,
                root=None, extra=None, tar_format=tarfile.USTAR_FORMAT):
        """Write one release archive; `extra` is one additional member."""
        root = root or f"harw-v{version}-{target}"
        path = self.dist / archive_name(version, target)
        with tarfile.open(path, "w:gz", format=tar_format) as tar:
            for file in sorted(FILES - set(drop)):
                info = tarfile.TarInfo(f"{root}/{file}")
                info.mode = 0o755
                body = b"abc"
                if file == "release-layout":
                    body = layout
                elif file == "harw":
                    body = harw or b"\x7fELF " + version.encode() + b"harw"
                info.size = len(body)
                tar.addfile(info, io.BytesIO(body))
            if extra:
                extra.name = f"{root}/{extra.name}"
                tar.addfile(extra)
        return path

    def sums(self, without=()):
        (self.dist / "SHA256SUMS").write_text("".join(
            f"{hashlib.sha256(path.read_bytes()).hexdigest()}  {path.name}\n"
            for path in sorted(self.dist.glob("*.tar.gz")) if path.name not in without))

    def release(self, version, targets=(X86, ARM)):
        for path in self.dist.iterdir():
            path.unlink()
        for target in targets:
            self.archive(version, target)
        self.sums()

    def run_script(self, version, *options, **env):
        return subprocess.run(
            [sys.executable, "-I", str(SCRIPT), *options, f"v{version}", str(self.dist)],
            cwd=self.work, text=True, capture_output=True, timeout=60,
            env={"PATH": os.environ["PATH"], "HOME": str(self.work),
                 "HARW_UPD_ROOT": str(self.feed), "HARW_UPD_BASE": BASE, **env})

    def published(self, version, *options, targets=(X86, ARM)):
        self.release(version, targets)
        result = self.run_script(version, *options)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stderr, "")
        return json.loads(result.stdout)

    def assert_refused(self, result, reason=""):
        self.assertNotEqual(result.returncode, 0, result.stdout)
        self.assertIn("nothing published", result.stderr)
        self.assertRegex(result.stderr, reason)
        self.assertNotIn("Traceback", result.stderr)

    def contents(self):
        return {
            path.relative_to(self.feed).as_posix():
                os.readlink(path) if path.is_symlink() else path.read_bytes()
            for path in self.feed.rglob("*")
            if path.name != ".publish.lock" and (path.is_symlink() or path.is_file())
        }

    def manifest(self, channel="beta"):
        return json.loads((self.feed / publisher.MANIFESTS[channel]).read_bytes())

    def archives(self):
        return {path.name for path in self.cli.iterdir()}

    def test_first_beta_publication_matches_the_contract(self):
        manifest = self.published("0.12.0-beta.1", "--notes", "Neu: größer")
        self.assertEqual(manifest, self.manifest())
        published_at = manifest.pop("publishedAt")
        self.assertIs(type(published_at), int)
        self.assertGreater(published_at, 0)
        artifacts = []
        for target in (ARM, X86):
            name = archive_name("0.12.0-beta.1", target)
            body = (self.dist / name).read_bytes()
            self.assertEqual((self.cli / name).read_bytes(), body)
            self.assertEqual(stat.S_IMODE((self.cli / name).stat().st_mode), 0o644)
            artifacts.append({"target": target, "url": f"{BASE}/cli/{name}",
                              "sha256": hashlib.sha256(body).hexdigest(), "size": len(body)})
        self.assertEqual(manifest, {
            "schema": 1, "channel": "beta", "version": "0.12.0-beta.1", "tag": "v0.12.0-beta.1",
            "notes": "Neu: größer", "artifacts": artifacts})
        mode = (self.feed / "cli-latest-beta.json").stat().st_mode
        self.assertEqual(stat.S_IMODE(mode), 0o644)
        self.assertEqual(set(self.contents()), {
            "cli-latest-beta.json", "cli-previous-beta.json",
            *(f"cli/{archive_name('0.12.0-beta.1', target)}" for target in (X86, ARM))})

    def test_notes_file_and_script_mode(self):
        notes = self.work / "notes.txt"
        notes.write_text("two\nlines\n")
        self.assertEqual(
            self.published("0.12.0", "--channel", "stable", "--notes-file", str(notes))["notes"],
            "two\nlines\n")
        self.assertTrue(os.access(SCRIPT, os.X_OK))

    def test_invalid_requests_leave_no_directory(self):
        self.release("0.12.0-beta.1")
        for version, options, env in (
            ("0.12.0-beta.1", ("--channel", "stable"), {}),
            ("0.12", (), {}), ("0.12.0+build", (), {}), ("0.12.0-a-b", (), {}),
            ("0.12.0-beta.01", (), {}), ("00.12.0", (), {}), ("0.12.0-" + "a" * 60, (), {}),
            ("0.12.0-beta.1", (), {"HARW_UPD_BASE": "http://updates.invalid"}),
            ("0.12.0-beta.1", (), {"HARW_UPD_BASE": BASE + "/"}),
            ("0.12.0-beta.1", (), {"HARW_UPD_BASE": "https://user:x@updates.invalid"}),
            ("0.12.0-beta.1", (), {"HARW_UPD_BASE": BASE + "/?a=b"}),
        ):
            with self.subTest(version=version, options=options, env=env):
                self.assert_refused(self.run_script(version, *options, **env))
                self.assertFalse(self.feed.exists())

    def test_version_order(self):
        ordered = ["0.9.0", "0.12.0-1", "0.12.0-2", "0.12.0-alpha", "0.12.0-alpha.1",
                   "0.12.0-beta.9", "0.12.0-beta.10", "0.12.0-rc.1", "0.12.0", "0.12.1", "1.0.0"]
        for version in ordered:
            publisher.check_version(version, "beta")
        self.assertEqual(sorted(reversed(ordered), key=publisher.order), ordered)
        self.assertEqual(len({publisher.order(version) for version in ordered}), len(ordered))

    def test_only_a_newer_version_is_accepted(self):
        for version in ("0.12.0-beta.9", "0.12.0-beta.10", "0.12.0-rc.1", "0.12.0"):
            self.published(version)
            before = self.contents()
            for old in (version, "0.12.0-beta.2", "0.11.9"):
                self.release(old)
                self.assert_refused(self.run_script(old), "not newer")
                self.assertEqual(self.contents(), before)

    def test_one_broken_target_publishes_nothing(self):
        version = "0.12.0"
        name = archive_name(version, ARM)
        path = self.dist / name

        def link():
            info = tarfile.TarInfo("link")
            info.type, info.linkname = tarfile.SYMTYPE, "harw"
            return info

        def rebuilt(**options):
            def change():
                self.archive(version, ARM, **options)
                self.sums()
            return change

        def pax():
            info = tarfile.TarInfo("extra")
            info.pax_headers = {"comment": "hidden"}
            rebuilt(extra=info, tar_format=tarfile.PAX_FORMAT)()

        def global_pax():
            with tarfile.open(path) as tar:
                members = [(member, tar.extractfile(member).read()) for member in tar]
            with tarfile.open(path, "w:gz", format=tarfile.PAX_FORMAT,
                              pax_headers={"comment": "hidden"}) as tar:
                for member, body in members:
                    tar.addfile(member, io.BytesIO(body))
            self.sums()

        def truncated():
            path.write_bytes(path.read_bytes()[:-20])
            self.sums()

        def damaged_header():
            # tarfile stops here without an error; the client reads on.
            info = tarfile.TarInfo(f"harw-v{version}-{ARM}/later")
            header = bytearray(info.tobuf(tarfile.USTAR_FORMAT))
            header[148:156] = b"0000000\0"
            rebuilt()()
            with tarfile.open(path) as tar:
                tar.getmembers()
                end = tar.offset
                tar.fileobj.seek(0)
                data = tar.fileobj.read(end)
            path.write_bytes(gzip.compress(data + header + bytes(1024)))
            self.sums()

        def foreign_target():
            (self.dist / archive_name(version, "aarch64-linux-android")).write_bytes(b"android")
            self.sums()

        cases = {
            "Checksum mismatch": lambda: path.write_bytes(path.read_bytes() + b"x"),
            "but missing": path.unlink,
            "harw-terminal-launcher": rebuilt(drop={"harw-terminal-launcher"}),
            "Linux product": rebuilt(layout=b"1 linux-custom\n"),
            "not a regular file": rebuilt(extra=link()),
            "extension header before": pax,
            "extension header before .*x{120}": rebuilt(
                extra=tarfile.TarInfo("x" * 120), tar_format=tarfile.GNU_FORMAT),
            "extension header": global_pax,
            "": truncated,
            "data after the last member": damaged_header,
            "Unsafe archive member": rebuilt(root="harw-v0.11.0-" + ARM),
            "was not built as 0.12.0": rebuilt(harw=b"\x7fELF 0.11.0"),
            "Not listed": lambda: self.sums(without={name}),
            "Unsupported target": foreign_target,
        }
        self.published("0.11.0")
        before = self.contents()
        for reason, change in cases.items():
            with self.subTest(reason=reason):
                self.release(version)
                change()
                self.assert_refused(self.run_script(version), reason)
                self.assertEqual(self.contents(), before)
        self.published(version)

    def test_checksum_list_must_be_well_formed(self):
        self.release("0.12.0")
        good = (self.dist / "SHA256SUMS").read_text()
        for text in (good + good.splitlines()[0] + "\n", good + "garbage\n",
                     good.replace("  ", " *"), good.upper(), ""):
            with self.subTest(text=text):
                (self.dist / "SHA256SUMS").write_text(text)
                self.assert_refused(self.run_script("0.12.0"))
                self.assertEqual(self.contents(), {})
        (self.dist / "SHA256SUMS").unlink()
        self.assert_refused(self.run_script("0.12.0"))

    def test_links_are_refused_and_their_targets_untouched(self):
        self.published("0.11.0")
        self.release("0.12.0")
        outside = self.work / "outside"

        for name in ("cli-latest-beta.json", "cli-previous-beta.json", "cli-latest.json",
                     ".publish.lock"):
            with self.subTest(name=name):
                path = self.feed / name
                saved = path.read_bytes() if path.exists() else None
                path.unlink(missing_ok=True)
                outside.write_bytes(saved or b"{}")
                path.symlink_to(outside)
                before = self.contents()
                self.assert_refused(self.run_script("0.12.0"))
                self.assertEqual(self.contents(), before)
                self.assertEqual(outside.read_bytes(), saved or b"{}")
                path.unlink()
                if saved is not None:
                    path.write_bytes(saved)

        source = self.dist / archive_name("0.12.0", ARM)
        moved = self.work / "moved.tar.gz"
        source.rename(moved)
        source.symlink_to(moved)
        before = self.contents()
        self.assert_refused(self.run_script("0.12.0"))
        self.assertEqual(self.contents(), before)

        self.release("0.12.0")
        real = self.work / "real-cli"
        self.cli.rename(real)
        self.cli.symlink_to(real)
        names = sorted(path.name for path in real.iterdir())
        self.assert_refused(self.run_script("0.12.0"), "is a link")
        self.assertEqual(sorted(path.name for path in real.iterdir()), names)
        linked = self.work / "linked-feed"
        linked.symlink_to(self.feed)
        self.assert_refused(self.run_script("0.12.0", HARW_UPD_ROOT=str(linked)), "is a link")

    def test_malformed_state_of_either_channel_is_refused(self):
        self.published("0.11.0")
        self.release("0.12.0")
        good = self.manifest()
        artifact = good["artifacts"][0]
        cases = [
            ("cli-latest-beta.json", dict(good, schema=True)),
            ("cli-latest-beta.json", dict(good, schema=2)),
            ("cli-latest-beta.json", dict(good, channel="stable")),
            ("cli-latest-beta.json", dict(good, tag="v0.1.0")),
            ("cli-latest-beta.json", dict(good, version="new")),
            ("cli-latest-beta.json", dict(good, artifacts=[])),
            ("cli-latest-beta.json", dict(good, artifacts=[artifact, artifact])),
            ("cli-latest-beta.json", dict(good, artifacts=[dict(artifact, target="../x")])),
            ("cli-latest-beta.json", []),
            ("cli-latest.json", {}),
            ("cli-previous.json", {"schema": 1, "channel": "stable", "releases": [
                {"version": "0.1.0", "files": ["../latest.json"]}]}),
        ]
        for name, data in cases:
            with self.subTest(name=name, data=data):
                path = self.feed / name
                saved = path.read_bytes() if path.exists() else None
                path.write_text(json.dumps(data))
                before = self.contents()
                self.assert_refused(self.run_script("0.12.0"))
                self.assertEqual(self.contents(), before)
                path.unlink()
                if saved is not None:
                    path.write_bytes(saved)

    def test_other_archives_in_dist_are_ignored(self):
        self.release("0.12.0")
        self.archive("0.11.0", X86)
        self.archive("0.12.0-beta.1", X86)
        (self.dist / "harwness-0.12.0-source.tar.gz").write_bytes(b"source")
        (self.dist / f"harw-linux-agent-channels-v0.12.0-{X86}.tar.gz").write_bytes(b"other")
        self.sums()
        result = self.run_script("0.12.0")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.archives(), {archive_name("0.12.0", X86), archive_name("0.12.0", ARM)})
        self.assertEqual([a["target"] for a in self.manifest()["artifacts"]], [ARM, X86])

    def test_keeps_three_versions_and_everything_else(self):
        self.published("0.1.0", targets=[X86])
        promoted = self.run_script("0.1.0", "--channel", "stable")
        self.assertEqual(promoted.returncode, 0, promoted.stderr)
        app = {"latest.json": b"stable app", "latest-beta.json": b"beta app",
               "apk/harw-1.apk": b"apk", "last-commit": b"abc\n", ".publish-app": b"temporary",
               "cli/harwness-0.1.0-source.tar.gz": b"foreign"}
        (self.feed / "apk").mkdir()
        for name, body in app.items():
            (self.feed / name).write_bytes(body)
        (self.cli / ".upload.old.part").write_bytes(b"interrupted")
        for minor in range(2, 6):
            self.published(f"0.{minor}.0", targets=[X86])
        # 0.1.0 is still live on stable, 0.2.0 belongs to no channel any more.
        self.assertEqual(self.archives(), {
            "harwness-0.1.0-source.tar.gz",
            *(archive_name(f"0.{minor}.0", X86) for minor in (1, 3, 4, 5))})
        contents = self.contents()
        for name, body in app.items():
            self.assertEqual(contents[name], body)
        self.assertEqual(self.manifest("stable")["version"], "0.1.0")
        previous = json.loads(contents["cli-previous-beta.json"])
        self.assertEqual([entry["version"] for entry in previous["releases"]], ["0.4.0", "0.3.0"])

    def test_failed_manifest_replacement_is_rolled_back_and_can_be_retried(self):
        self.published("0.11.0")
        before = self.contents()
        self.release("0.12.0")
        replace = os.replace

        def fail(source, target):
            if Path(target).name == "cli-latest-beta.json":
                raise OSError("injected")
            replace(source, target)

        arguments = (self.feed, BASE, "beta", "v0.12.0", self.dist, "")
        with mock.patch.object(publisher.os, "replace", fail):
            with self.assertRaisesRegex(OSError, "injected"):
                publisher.publish(*arguments)
        after = self.contents()
        self.assertEqual(set(after), set(before))
        self.assertEqual(after["cli-latest-beta.json"], before["cli-latest-beta.json"])
        publisher.publish(*arguments)
        self.assertEqual(self.manifest()["version"], "0.12.0")
        previous = json.loads((self.feed / "cli-previous-beta.json").read_bytes())
        self.assertEqual([entry["version"] for entry in previous["releases"]], ["0.11.0"])
        self.assertEqual(len(self.archives()), 4)

    def test_unconfirmed_durability_keeps_the_publication(self):
        self.release("0.12.0")
        durable = publisher.durable

        def fail(directory):
            if (self.feed / "cli-latest-beta.json").exists():
                raise OSError("injected")
            durable(directory)

        with mock.patch.object(publisher, "durable", fail):
            with self.assertRaisesRegex(publisher.Unconfirmed, "is published on beta"):
                publisher.publish(self.feed, BASE, "beta", "v0.12.0", self.dist, "")
        self.assertEqual(self.manifest()["version"], "0.12.0")
        self.assertEqual(self.archives(), {archive_name("0.12.0", X86), archive_name("0.12.0", ARM)})

    def test_promotion_reuses_the_beta_archive(self):
        self.published("0.12.0", targets=[X86])
        path = self.cli / archive_name("0.12.0", X86)
        inode = path.stat().st_ino
        result = self.run_script("0.12.0", "--channel", "stable")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(path.stat().st_ino, inode)
        self.assertEqual(self.manifest("stable")["artifacts"], self.manifest()["artifacts"])

    def test_published_name_never_gets_different_bytes(self):
        self.published("0.12.0", targets=[X86])
        self.archive("0.12.0", X86, harw=b"rebuilt 0.12.0")
        self.sums()
        before = self.contents()
        self.assert_refused(self.run_script("0.12.0", "--channel", "stable"), "different bytes")
        self.assertEqual(self.contents(), before)

    def test_make_target_defaults_to_beta_and_builds_nothing(self):
        env = {key: value for key, value in os.environ.items()
               if key not in ("CHANNEL", "NOTES", "DIST")}
        for options, channel in (([], "beta"), (["CHANNEL=stable"], "stable")):
            output = subprocess.run(
                ["make", "--no-print-directory", "-n", "publish-cli-update",
                 "RELEASE_TAG=v9.9.9", *options],
                cwd=ROOT, env=env, text=True, capture_output=True, check=True).stdout
            self.assertIn(f'publish-cli-update --channel "{channel}"', output)
            self.assertIn('"v9.9.9" "dist"', output)
            self.assertNotIn("cargo", output)


if __name__ == "__main__":
    unittest.main()
