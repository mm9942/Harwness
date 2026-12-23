import fcntl
import hashlib
import importlib.util
import io
import json
import os
import stat
import subprocess
import sys
import tempfile
import unittest
from contextlib import contextmanager, nullcontext, redirect_stdout
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import patch


SCRIPT = Path(__file__).resolve().parents[1] / "provision-owner-profile.py"
PHONE = "phone-efce17fa6e840442e9c895ba3a853990"
PIN = "ab" * 32


def load_script(name):
    path = SCRIPT.with_name(name)
    spec = importlib.util.spec_from_file_location(path.stem, path)
    assert spec.loader is not None
    script = importlib.util.module_from_spec(spec)
    with patch.object(sys, "path", [str(SCRIPT.parent), *sys.path]):
        spec.loader.exec_module(script)
    return script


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
        cls.provisioner = load_script(SCRIPT.name)

    def test_terminal_limits_keep_installed_values_and_refuse_out_of_bounds(self):
        with patch.object(self.provisioner, "read_json", return_value={"limits": {"idle_secs": 600}}):
            self.assertEqual(
                self.provisioner.terminal_limits(["lifetime_secs=3600"]),
                {"idle_secs": 600, "lifetime_secs": 3600},
            )
            self.assertEqual(self.provisioner.terminal_limits(["idle_secs=default"]), {})
            for option in (
                "idle_secs=59",
                "idle_secs=28801",
                "sessions_per_node=0",
                "output_buffer_bytes=1",
                "max_block_bytes=1",
                "idle_secs",
            ):
                with self.subTest(option=option), self.assertRaises(self.provisioner.Refused):
                    self.provisioner.terminal_limits([option])
        with patch.object(self.provisioner, "read_json", side_effect=FileNotFoundError):
            self.assertEqual(self.provisioner.terminal_limits([]), {})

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
                protected.return_value.__enter__.assert_called_once_with()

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
                peers = f"{PHONE}|{'ab' * 1952}\n{other}".encode()
                with self.assertRaisesRegex(self.provisioner.Refused, "Owner identity refused"):
                    self.provisioner.check_peer_pins(peers)


class ProtectedBuildInputTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.provisioner = load_script(SCRIPT.name)
        cls.verifier = load_script("verify-owner-host.py")
        cls.paths = sys.modules["owner_profile_input"]

    @contextmanager
    def fixture_tree(self):
        with tempfile.TemporaryDirectory() as workdir:
            root = Path(workdir).resolve()
            ancestor_inodes = {(info.st_dev, info.st_ino)
                               for info in (path.stat() for path in root.parents)}
            check_directory = self.paths.check_directory

            def check_fixture_directory(fd):
                info = os.fstat(fd)
                if (info.st_dev, info.st_ino) not in ancestor_inodes:
                    check_directory(fd)

            # Replace only the test runner's enclosing trust boundary. The
            # files, modes and descriptor walk under the fixture are real.
            with (patch.object(self.paths, "ROOT_UID", os.getuid()),
                  patch.object(self.paths, "check_directory", check_fixture_directory)):
                yield root

    def test_requires_an_absolute_file_under_the_selected_non_root_directory(self):
        root = Path("/isolated/input")
        for selected, path in (
            (root, Path("manifest.json")),
            (root, root),
            (root, Path("/isolated/input-other/manifest.json")),
            (root, root / ".." / "manifest.json"),
            (Path("/"), Path("/manifest.json")),
        ):
            with self.subTest(root=selected, path=path):
                with self.assertRaisesRegex(ValueError, "inside"):
                    self.paths.input_relative_path(selected, path)

    def require_open_refusal(self, opener, *args, **kwargs):
        with opener(*args, **kwargs):
            self.fail("Opened refused protected input")

    def test_refuses_symlinked_paths_and_group_writable_directories(self):
        with self.fixture_tree() as fixture:
            root = fixture / "authorized"
            root.mkdir(mode=0o700)
            actual = root / "assets"
            actual.mkdir(mode=0o700)
            source = actual / "manifest.json"
            source.write_text("{}")
            source.chmod(0o600)
            (root / "alias").symlink_to(actual, target_is_directory=True)
            (root / "manifest.json").symlink_to(source)

            for path in (root / "alias" / source.name, root / source.name):
                with self.subTest(path=path):
                    with self.assertRaises(OSError):
                        self.require_open_refusal(self.paths.open_input, root, path)
            actual.chmod(0o770)
            with self.assertRaisesRegex(ValueError, "protected"):
                self.require_open_refusal(self.paths.open_input, root, source)

    def test_build_and_installed_reads_refuse_untrusted_entries_before_open(self):
        with self.fixture_tree() as root:
            regular = root / "manifest.json"
            regular.write_text("{}")
            alias = root / "second-link.json"
            os.link(regular, alias)
            writable = root / "writable.json"
            writable.write_text("{}")
            writable.chmod(0o660)
            fifo = root / "fifo"
            os.mkfifo(fifo, 0o600)
            real_open = os.open

            def refuse_attempt(name, flags, *args, **kwargs):
                if Path(name).name in {regular.name, alias.name, fifo.name, writable.name}:
                    self.fail(f"Opened untrusted leaf {name}")
                return real_open(name, flags, *args, **kwargs)

            with patch.object(os, "open", refuse_attempt):
                for path in (regular, alias, fifo, writable):
                    for bounds in ({}, {"input_root": root}):
                        with self.subTest(path=path, bounds=bounds):
                            with self.assertRaises((ValueError, OSError)):
                                self.require_open_refusal(self.provisioner.read_protected, path, **bounds)

    def test_entry_replaced_after_selection_is_refused_even_when_protected(self):
        with self.fixture_tree() as root:
            actual = root / "manifest.json"
            replacement = root / "other.json"
            real_open = os.open
            for bounds in ({}, {"input_root": root}):
                actual.write_text("reviewed")
                replacement.write_text("changed")
                swapped = []

                def change_entry(name, flags, *args, **kwargs):
                    if Path(name).name == actual.name:
                        replacement.replace(actual)
                        swapped.append(name)
                    return real_open(name, flags, *args, **kwargs)

                with self.subTest(bounds=bounds), patch.object(os, "open", change_entry):
                    with self.assertRaisesRegex(ValueError, "changed"):
                        self.require_open_refusal(self.provisioner.read_protected, actual, **bounds)
                    self.assertEqual(swapped, [actual.name])

    def test_rollback_preflights_every_destination_and_backup_before_mutation(self):
        for fault in ("changed destination", "corrupt backup"):
            with self.subTest(fault=fault), self.fixture_tree() as fixture:
                rollbacks = fixture / "rollbacks"
                directory = rollbacks / "deployment-fixture"
                directory.mkdir(parents=True, mode=0o700)
                destinations = (fixture / "first", fixture / "last")
                rows = []
                for slot, path in enumerate(destinations):
                    previous = b"original"
                    backup = directory / str(slot)
                    backup.write_bytes(previous)
                    backup.chmod(0o600)
                    path.write_bytes(b"installed")
                    path.chmod(0o600)
                    rows.append({
                        "path": str(path),
                        "before": self.provisioner.file_snapshot(backup),
                        "after": self.provisioner.file_snapshot(path),
                    })
                receipt = directory / "receipt.json"
                receipt.write_text(json.dumps({"files": rows}))
                receipt.chmod(0o600)
                if fault == "changed destination":
                    destinations[-1].write_bytes(b"independent")
                    expected_error = "independent change"
                else:
                    (directory / "1").write_bytes(b"corrupt")
                    expected_error = "backup digest mismatch"
                final_bytes = destinations[-1].read_bytes()
                with (patch.object(self.provisioner, "ROLLBACKS", rollbacks),
                      patch.object(self.provisioner, "DESTINATIONS", destinations)):
                    with self.assertRaisesRegex(self.provisioner.Refused, expected_error):
                        self.provisioner.rollback(receipt)
                self.assertEqual(destinations[0].read_bytes(), b"installed")
                self.assertEqual(destinations[-1].read_bytes(), final_bytes)

    def test_installed_read_uses_the_same_anchored_walk(self):
        with self.fixture_tree() as root:
            current = root / "current"
            current.mkdir(mode=0o700)
            source = current / "manifest with space.json"
            source.write_text("{}")
            source.chmod(0o600)
            self.assertEqual(self.provisioner.read_json(source), {})
            with self.assertRaises(FileNotFoundError):
                self.provisioner.read_json(current / "missing.json")
            with self.assertRaises(ValueError):
                self.provisioner.read_json(root / "current" / ".." / source.name)
            link = root / "alias"
            link.symlink_to(current)
            with self.assertRaises(OSError):
                self.provisioner.read_json(link / source.name)

    def test_provisioner_verifies_complete_release_in_explicit_isolated_root(self):
        with self.fixture_tree() as root:
            hashes = {}
            for name in self.provisioner.BINARIES:
                binary = root / name
                contents = name.encode()
                binary.write_bytes(contents)
                binary.chmod(0o555)
                hashes[name] = hashlib.sha256(contents).hexdigest()
            document = {"source_revision": "a" * 40, "sha256": hashes}
            manifest = root / "provenance.json"
            manifest.write_text(json.dumps(document))
            manifest.chmod(0o600)
            verified, _ = self.provisioner.verified_release(manifest, root)
            self.assertEqual(verified, document)

    def test_verifier_stages_approved_elf_owner_only_and_refuses_outside_assets(self):
        with self.fixture_tree() as fixture:
            root = fixture / "reviewed"
            root.mkdir(mode=0o700)
            source = root / "input"
            contents = b"\x7fELF stand-in bytes"
            source.write_bytes(contents)
            source.chmod(0o500)
            record = {"path": str(source), "sha256": hashlib.sha256(contents).hexdigest()}
            destination = fixture / "staged"
            with patch.object(self.verifier, "ROOT_HOME", fixture):
                self.verifier.stage_binary(record, destination, root)
                self.assertEqual(destination.read_bytes(), contents)
                self.assertEqual(stat.S_IMODE(destination.stat().st_mode), 0o500)

            manifest = root / "manifest.json"
            revision = "a" * 40
            assets = dict.fromkeys(self.verifier.ROLES, record)
            assets["trampoline"] = {**record, "path": str(destination)}
            manifest.write_text(json.dumps({"commit": revision, "assets": assets}))
            manifest.chmod(0o600)
            with patch.object(self.verifier, "git", side_effect=[revision, ""]):
                with self.assertRaisesRegex(ValueError, "inside"):
                    self.verifier.load_manifest(manifest, root)


class DodHandoffTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.provisioner = load_script(SCRIPT.name)
        cls.paths = sys.modules["owner_profile_input"]

    fixture_tree = ProtectedBuildInputTests.fixture_tree

    @contextmanager
    def installation(self):
        with self.fixture_tree() as root:
            state = b"legacy checkpoint"
            legacy = root / "legacy"
            release = root / "release"
            installed = root / "dod-watch"
            for directory in (legacy, release, installed, installed / "owner"):
                directory.mkdir()
                directory.chmod(0o700)
            for name, contents in (("owner.lock", b""), ("state.v1", state)):
                (legacy / name).write_bytes(contents)
                (legacy / name).chmod(0o600)
            stand_in = b"stand-in owner binary"
            (release / "harw-dod-owner").write_bytes(stand_in)
            (release / "harw-dod-owner").chmod(0o555)
            manifest = {"sha256": {"harw-dod-owner": hashlib.sha256(stand_in).hexdigest()}}
            real_protected_dir = self.provisioner.protected_dir

            def owned(path, uid=0, gid=None, mode=None):
                return real_protected_dir(path, uid=os.getuid(), mode=mode)

            account = SimpleNamespace(pw_uid=os.getuid(), pw_gid=os.getgid())
            # No handoff test reaches an installed path, account, lock or child.
            with (patch.object(self.provisioner, "LEGACY_DOD", legacy),
                  patch.object(self.provisioner, "DOD_STATE", installed),
                  patch.object(self.provisioner, "protected_dir", owned),
                  patch.object(self.provisioner, "protected_parents"),
                  patch.object(self.provisioner, "check_sentinel_layout"),
                  patch.object(self.provisioner, "dod_account", return_value=account),
                  patch.object(self.provisioner, "deploy_lock", return_value=nullcontext()),
                  patch.object(self.provisioner.grp, "getgrnam",
                               return_value=SimpleNamespace(gr_gid=4242)),
                  patch.object(self.provisioner.os, "fchown"),
                  patch.object(self.provisioner.subprocess, "run") as run):
                yield SimpleNamespace(legacy=legacy, release=release, manifest=manifest,
                                      run=run, state=state)

    def hand_over(self, setup, confirm=None):
        with redirect_stdout(io.StringIO()):
            self.provisioner.hand_over_dod(setup.manifest, setup.release, confirm)

    def reply(self, state, digest=PIN, returncode=0, stderr=b""):
        report = json.dumps({"state": state, "digest": digest}).encode()
        return subprocess.CompletedProcess([], returncode, report, stderr)

    def test_unsafe_legacy_state_is_refused_before_the_child_runs(self):
        for case, message in {
            "held lock": "legacy DoD owner is still active",
            "already handed over": "already handed over",
            "staged answer": "answer is still staged",
            "oversized": "exceeds the owner's size limit",
        }.items():
            with self.subTest(case=case), self.installation() as setup:
                mark = setup.legacy / "handed-over.v1"
                if case == "already handed over":
                    mark.write_bytes(b"earlier mark")
                    mark.chmod(0o600)
                elif case == "staged answer":
                    (setup.legacy / "answer-prepare.v1").write_bytes(b"staged")
                limit = 4 if case == "oversized" else self.provisioner.DOD_STATE_MAX
                with (setup.legacy / "owner.lock").open("rb") as holder:
                    if case == "held lock":
                        fcntl.flock(holder, fcntl.LOCK_EX)
                    with patch.object(self.provisioner, "DOD_STATE_MAX", limit):
                        with self.assertRaisesRegex(self.provisioner.Refused, message):
                            self.hand_over(setup, PIN)
                setup.run.assert_not_called()
                self.assertEqual((setup.legacy / "state.v1").read_bytes(), setup.state)
                if case == "already handed over":
                    self.assertEqual(mark.read_bytes(), b"earlier mark")
                else:
                    self.assertFalse(mark.exists())

    def test_confirmed_success_marks_the_unchanged_source(self):
        for state in ("published", "already-published"):
            with self.subTest(state=state), self.installation() as setup:
                setup.run.return_value = self.reply(state)
                self.hand_over(setup, PIN)
                mark = setup.legacy / "handed-over.v1"
                self.assertEqual(json.loads(mark.read_bytes()), {
                    "format": 1,
                    "handoff_digest": PIN,
                    "state_sha256": hashlib.sha256(setup.state).hexdigest(),
                })
                self.assertEqual(stat.S_IMODE(mark.stat().st_mode), 0o600)
                self.assertEqual((setup.legacy / "state.v1").read_bytes(), setup.state)
                setup.run.assert_called_once()
                args, kwargs = setup.run.call_args
                self.assertEqual(args[0], [str(setup.release / "harw-dod-owner"),
                                           "handoff", "--confirm", PIN])
                self.assertEqual(kwargs["input"], setup.state)
                self.assertEqual(kwargs["user"], os.getuid())
                self.assertEqual(kwargs["group"], os.getgid())
                self.assertEqual(kwargs["extra_groups"], [4242])

    def test_a_confirmation_that_is_no_digest_never_reaches_the_child(self):
        for confirm in ("--help", PIN.upper(), PIN[:-1], PIN + "\n", "0x" + PIN[2:]):
            with self.subTest(confirm=confirm), self.installation() as setup:
                with self.assertRaisesRegex(self.provisioner.Refused, "64 lowercase hex digits"):
                    self.hand_over(setup, confirm)
                setup.run.assert_not_called()
                self.assertFalse((setup.legacy / "handed-over.v1").exists())
                self.assertEqual((setup.legacy / "state.v1").read_bytes(), setup.state)

    def test_a_confirmed_digest_keeps_its_leading_zeros(self):
        digest = "00" + PIN[2:]
        with self.installation() as setup:
            setup.run.return_value = self.reply("published", digest=digest)
            self.hand_over(setup, digest)
            self.assertEqual(setup.run.call_args.args[0][1:], ["handoff", "--confirm", digest])

    def test_preview_writes_no_mark(self):
        for state in ("preview", "already-published"):
            with self.subTest(state=state), self.installation() as setup:
                setup.run.return_value = self.reply(state)
                self.hand_over(setup)
                self.assertFalse((setup.legacy / "handed-over.v1").exists())
                self.assertEqual(setup.run.call_args.args[0],
                                 [str(setup.release / "harw-dod-owner"), "handoff"])

    def test_unconfirmed_child_outcomes_leave_no_mark(self):
        for case, outcome, message in (
            ("failed", self.reply("published", returncode=1, stderr=b"refused"),
             "DoD handoff refused"),
            ("timed out", subprocess.TimeoutExpired("harw-dod-owner", 120), "outcome unknown"),
            ("preview reply", self.reply("preview"), "unexpected report"),
            ("other digest", self.reply("published", digest="cd" * 32), "unexpected report"),
            ("no report", subprocess.CompletedProcess([], 0, b"not json", b""), "no valid report"),
        ):
            with self.subTest(case=case), self.installation() as setup:
                # A one-item side effect returns a reply or raises the exception.
                setup.run.side_effect = [outcome]
                with self.assertRaisesRegex(self.provisioner.Refused, message):
                    self.hand_over(setup, PIN)
                setup.run.assert_called_once()
                self.assertFalse((setup.legacy / "handed-over.v1").exists())
                self.assertEqual((setup.legacy / "state.v1").read_bytes(), setup.state)
