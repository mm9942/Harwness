"""Checks of the isolated launcher files and their script. No installed path is touched."""

import hashlib
import importlib.util
import io
import json
import os
import sys
import tempfile
import unittest
from contextlib import contextmanager, nullcontext, redirect_stdout
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import patch


ROOT = next(parent for parent in Path(__file__).resolve().parents
            if (parent / "scripts/provision-isolated-launchers.py").is_file())
SCRIPT = ROOT / "scripts/provision-isolated-launchers.py"
BOOT = "11111111-2222-3333-4444-555555555555"
PIN = list(range(1, 33))


def load_script():
    spec = importlib.util.spec_from_file_location("provision_isolated_launchers", SCRIPT)
    script = importlib.util.module_from_spec(spec)
    with patch.object(sys, "path", [str(SCRIPT.parent), *sys.path]):
        spec.loader.exec_module(script)
    return script


class ProvisionerCase(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.script = load_script()
        cls.paths = sys.modules["owner_profile_input"]

    def plan(self, argv=("/usr/bin/id",)):
        account = lambda uid: SimpleNamespace(pw_name=f"account-{uid}", pw_uid=uid, pw_gid=uid)
        script = self.script
        return script.Plan(
            gateway=account(901), accounts={"terminal": account(902), "commands": account(903)},
            node="gateway", argv=list(argv), shell="/usr/bin/bash", limits={"idle_secs": 600},
            manifest={"source_revision": "a" * 40, "sha256": dict.fromkeys(script.BINARIES, "b" * 64)},
            release=script.RELEASES / ("a" * 12 + "-" + "c" * 16))

    def rendered(self, plan, identity=None):
        names = ("terminal-launcher", "terminal-gateway", "commands-launcher", "commands-gateway")
        return self.script.render(plan, dict.fromkeys(names, identity))

    @contextmanager
    def host(self):
        """The script's paths below a temporary directory owned by this user."""
        with tempfile.TemporaryDirectory() as workdir:
            root = Path(workdir).resolve()
            ancestors = {(info.st_dev, info.st_ino) for info in (path.stat() for path in root.parents)}
            check_directory = self.paths.check_directory

            def check_fixture_directory(fd):
                info = os.fstat(fd)
                if (info.st_dev, info.st_ino) not in ancestors:
                    check_directory(fd)

            for name in ("etc", "state", "cgroup"):
                (root / name).mkdir(mode=0o700)
            for name in self.script.NAMES:
                (root / "state" / f"{name}-launcher").mkdir(mode=0o700)
            with (patch.object(self.paths, "ROOT_UID", os.getuid()),
                  patch.object(self.paths, "check_directory", check_fixture_directory),
                  patch.object(os, "fchown"),
                  patch.multiple(self.script, CONFIG=root / "etc", STATE=root / "state",
                                 CGROUPS=root / "cgroup", PINNED=root / "etc/commands-gateway.json",
                                 LEASE_SECONDS=0, START_SECONDS=0),
                  patch.object(self.script, "deploy_lock", side_effect=lambda *_: nullcontext()),
                  patch.object(self.script, "boot_id", return_value=BOOT)):
                yield root

    def write(self, path, document, mode=0o640):
        path.write_text(document if isinstance(document, str) else json.dumps(document))
        path.chmod(mode)

    def write_grants(self, root, name, **changes):
        policy = {"capability": self.script.CAPABILITIES[name], "execution_scope": "isolated",
                  "revision": 7, "grants": [{"profile": "fixture"}], **changes}
        self.write(root / "etc" / f"{name}-grants.json", policy)


class TemplateTests(ProvisionerCase):
    def test_units_stay_unprivileged_and_have_no_socket_unit(self):
        directory = self.script.TEMPLATES
        self.assertEqual(sorted(path.name for path in directory.glob("*.service")),
                         sorted(self.script.UNITS))
        self.assertEqual(list(directory.glob("*.socket")), [])
        for unit in self.script.UNITS:
            with self.subTest(unit=unit):
                lines = (directory / unit).read_text().splitlines()
                account = "harw-isolated-" + ("terminal" if "terminal" in unit else "commands")
                for line in (f"User={account}", f"Group={account}", f"Slice={account}.slice",
                             "NoNewPrivileges=yes", "CapabilityBoundingSet=", "AmbientCapabilities=",
                             "PrivateNetwork=yes", "ProtectSystem=strict"):
                    self.assertIn(line, lines)
                root_steps = [line for line in lines if line.startswith("Exec") and "=+" in line]
                custody = unit.endswith("-cgroup.service")
                self.assertEqual(len(root_steps), 1 if custody else 0)
                self.assertEqual("[Install]" in lines, not custody)
                self.assertTrue(any("@RELEASE@" in line for line in lines) != custody)

    def test_destinations_exclude_grants_markers_and_the_owner_profile(self):
        self.assertEqual(len(set(self.script.DESTINATIONS)), 10)
        for path in map(str, self.script.DESTINATIONS):
            self.assertNotIn("owner", path)
            self.assertNotIn("grants", path)
            self.assertFalse(path.endswith(".enable"))

    def test_render_fills_every_value_and_keeps_the_scope_isolated(self):
        plan = self.plan()
        files = self.rendered(plan, {"device": 1, "inode": 2})
        self.assertEqual(set(files), set(self.script.DESTINATIONS))
        for path, (data, mode, gid) in files.items():
            with self.subTest(path=path):
                self.assertNotIn(b"@RELEASE@", data)
                if path.suffix == ".json":
                    self.assertNotIn(b"null", data)
                    self.assertEqual(json.loads(data)["execution_scope"], "isolated")
                    self.assertEqual(mode, 0o640)
                    self.assertIn(gid, (901, 902, 903))
                else:
                    self.assertEqual((mode, gid), (0o644, 0))
        launcher, gateway = (json.loads(files[self.script.CONFIG / f"commands-{side}.json"][0])
                             for side in ("launcher", "gateway"))
        self.assertEqual(launcher["profile"], gateway["profiles"][0]["info"])
        self.assertNotIn("custody", gateway["profiles"][0])
        self.assertEqual((launcher["uid"], launcher["gateway_uid"]), (903, 901))


class ReviewTests(ProvisionerCase):
    def test_digest_ignores_only_identities_and_the_custody_pin(self):
        plan = self.plan()
        digest = lambda files: self.script.review_digest(plan.manifest["sha256"], plan.release, files)
        previewed = digest(self.rendered(plan))
        installed = self.rendered(plan, {"device": 1, "inode": 2})
        data, mode, gid = installed[self.script.PINNED]
        config = json.loads(data)
        config["profiles"][0]["custody"] = PIN
        installed[self.script.PINNED] = (json.dumps(config).encode(), mode, gid)
        self.assertEqual(digest(installed), previewed)

        installed[self.script.PINNED] = (data, 0o644, gid)
        self.assertNotEqual(digest(installed), previewed)
        self.assertNotEqual(digest(self.rendered(self.plan(argv=["/usr/bin/uptime"]))), previewed)

    def test_argv_follows_the_protocol_rules(self):
        self.assertTrue(self.script.valid_argv(["/usr/bin/printf", "%s", ""]))
        for argv in ([], "x", ["/usr/bin/id", 1], ["/opt/id"], ["/usr/bin/../sbin/x"], ["/usr/bin/"],
                     ["/usr/bin//id"], ["/usr/bin/id", "a\n"], ["/usr/bin/id", "\x85"],
                     ["/usr/bin/id", "ä" * 129], ["/usr/bin/id"] * 17, ["/usr/bin/id", *["x" * 256] * 2]):
            with self.subTest(argv=argv):
                self.assertFalse(self.script.valid_argv(argv))

    def test_options_of_another_action_are_refused(self):
        parser = self.script.argument_parser()
        for arguments in (["--digest", "a"], ["--install", "--only", "terminal"],
                          ["--enable", "--node", "x"], ["--revoke", "--digest", "a"],
                          ["--rollback", "/r", "--only", "commands"]):
            with self.subTest(arguments=arguments):
                with self.assertRaisesRegex(self.script.Refused, "does not belong"):
                    self.script.selected_action(parser.parse_args(arguments))
        self.assertEqual(self.script.selected_action(parser.parse_args([])), "preview")

    def test_enable_changes_nothing_when_the_digest_differs(self):
        files = self.rendered(self.plan(), {"device": 1, "inode": 2})
        with (patch.object(self.script, "deploy_lock", return_value=nullcontext()),
              patch.object(self.script, "installed_files", return_value=files),
              patch.object(self.script.shared, "file_hash", return_value="b" * 64),
              patch.object(self.script, "activate") as activate,
              patch.object(self.script, "run") as run):
            with self.assertRaisesRegex(self.script.Refused, "nothing was changed"):
                self.script.enable("0" * 64, self.script.NAMES)
        activate.assert_not_called()
        run.assert_not_called()


class ServiceTests(ProvisionerCase):
    def test_install_and_rollback_require_known_stopped_and_disabled_units(self):
        for output, marker, allowed in (
            (b"ActiveState=inactive\nUnitFileState=\n", False, True),
            (b"ActiveState=failed\nUnitFileState=disabled\n", False, True),
            (b"ActiveState=active\nUnitFileState=disabled\n", False, False),
            (b"ActiveState=activating\nUnitFileState=disabled\n", False, False),
            (b"ActiveState=inactive\nUnitFileState=enabled\n", False, False),
            (b"ActiveState=inactive\nUnitFileState=disabled\n", True, False),
            (b"", False, False),
        ):
            result = SimpleNamespace(returncode=0, stdout=output, stderr=b"")
            with (self.subTest(output=output, marker=marker), self.host() as root,
                  patch.object(self.script.subprocess, "run", return_value=result)):
                if marker:
                    (root / "etc/commands.enable").touch()
                if allowed:
                    self.script.require_off()
                else:
                    with self.assertRaises(self.script.Refused):
                        self.script.require_off()

    def test_failed_start_removes_the_marker_and_switches_the_unit_off(self):
        commands = []

        def run(*command, timeout):
            commands.append(command[1:])
            return "ActiveState=failed\n"

        with self.host() as root, patch.object(self.script, "run", run):
            with self.assertRaisesRegex(self.script.Refused, "did not become active"):
                self.script.activate("terminal", "a" * 64, os.getuid())
            self.assertFalse((root / "etc/terminal.enable").exists())
        unit = "harw-isolated-terminal.service"
        self.assertEqual(commands[-2:], [("disable", unit), ("stop", unit)])

    def test_custody_needs_exactly_one_valid_line_of_the_current_run(self):
        line = f"{self.script.CUSTODY_LINE}{json.dumps(PIN)}\n"
        for journal, expected in ((f"start\n{line}", PIN), ("", None), (line * 2, None),
                                  (f"{self.script.CUSTODY_LINE}{[0] * 32}\n", None),
                                  (f"{self.script.CUSTODY_LINE}{[256] * 32}\n", None)):
            def run(*command, timeout):
                if command[0] == "journalctl":
                    self.assertIn(f"_SYSTEMD_INVOCATION_ID={'d' * 32}", command)
                    self.assertIn("_UID=903", command)
                    return journal
                return f"InvocationID={'d' * 32}\n"

            with self.subTest(journal=journal), patch.object(self.script, "run", run):
                if expected:
                    self.assertEqual(self.script.read_custody(903, 0), expected)
                else:
                    with self.assertRaises(self.script.Refused):
                        self.script.read_custody(903, 0)

    def test_only_unfinished_records_of_this_boot_are_unresolved(self):
        with self.host() as root:
            state = root / "state/terminal-launcher"
            for index, record in enumerate(({"boot": BOOT, "complete": True},
                                            {"boot": BOOT, "complete": False}, {"boot": BOOT},
                                            {"boot": "earlier", "complete": False})):
                self.write(state / f"{index:032x}.json", record, 0o600)
            self.write(state / "harw-job-exec-1-2-3.plan.json", "not a record", 0o600)
            self.assertEqual(self.script.unresolved_records("terminal", BOOT), 2)
            self.write(state / f"{9:032x}.json", "damaged", 0o600)
            with self.assertRaises(self.script.Refused):
                self.script.unresolved_records("terminal", BOOT)


class RevokeTests(ProvisionerCase):
    def test_grants_are_withdrawn_with_the_next_revision(self):
        with self.host() as root:
            self.write_grants(root, "commands")
            self.script.withdraw_grants("commands")
            self.assertEqual(json.loads((root / "etc/commands-grants.json").read_text()),
                             {"capability": "operator_command", "execution_scope": "isolated",
                              "revision": 8, "grants": []})
            for changes in ({"capability": "terminal"}, {"execution_scope": "owner_host"},
                            {"revision": True}, {"revision": 2**64 - 1}, {"grants": None},
                            {"unknown": 1}):
                with self.subTest(changes=changes):
                    self.write_grants(root, "commands", **changes)
                    before = (root / "etc/commands-grants.json").read_bytes()
                    with self.assertRaisesRegex(self.script.Refused, "Malformed"):
                        self.script.withdraw_grants("commands")
                    self.assertEqual((root / "etc/commands-grants.json").read_bytes(), before)

    def test_revoke_goes_on_after_a_damaged_grant_file_and_keeps_custody(self):
        commands = []

        def run(*command, timeout):
            commands.append(command[1:])
            return ""

        with self.host() as root, patch.object(self.script, "run", run):
            self.write(root / "etc/terminal-grants.json", "damaged")
            self.write_grants(root, "commands")
            for name in self.script.NAMES:
                (root / "etc" / f"{name}.enable").touch()
            record = root / "state/terminal-launcher" / f"{1:032x}.json"
            self.write(record, {"boot": BOOT, "complete": False}, 0o600)
            before = record.read_bytes()
            output = io.StringIO()
            with redirect_stdout(output):
                with self.assertRaisesRegex(self.script.Refused, "Malformed grant file"):
                    self.script.revoke(self.script.NAMES)
            self.assertEqual(list((root / "etc").glob("*.enable")), [])
            self.assertEqual(json.loads((root / "etc/commands-grants.json").read_text())["grants"], [])
            self.assertEqual(record.read_bytes(), before)
        self.assertIn("terminal: 1 unresolved records", output.getvalue())
        self.assertEqual(commands, [(verb, f"harw-isolated-{name}.service")
                                    for name in self.script.NAMES for verb in ("disable", "stop")])

    def test_unknown_boot_is_not_reported_as_zero_records(self):
        with (self.host() as root, patch.object(self.script, "run", return_value=""),
              patch.object(self.script, "boot_id", side_effect=OSError("unreadable"))):
            for name in self.script.NAMES:
                self.write_grants(root, name)
            output = io.StringIO()
            with redirect_stdout(output), self.assertRaises(self.script.Refused):
                self.script.revoke(self.script.NAMES)
        self.assertIn("terminal: unknown number of unresolved records", output.getvalue())


class RollbackTests(ProvisionerCase):
    def test_custody_pin_is_no_independent_change(self):
        config = {"node": "gateway", "profiles": [{"launcher_uid": 903}]}
        with self.host() as root:
            path = root / "etc/commands-gateway.json"
            self.write(path, "")
            row = {"before": None, "after": {
                "mode": 0o640, "gid": path.stat().st_gid,
                "sha256": hashlib.sha256(self.script.shared.json_bytes(config)).hexdigest()}}
            pinned = {**config, "profiles": [{"launcher_uid": 903, "custody": PIN}]}
            self.write(path, pinned)
            self.assertEqual(self.script.rollback_entry(path, row, root / "0"), (path, None, root / "0"))
            self.write(path, {**pinned, "node": "other"})
            with self.assertRaisesRegex(self.script.Refused, "independent change"):
                self.script.rollback_entry(path, row, root / "0")


if __name__ == "__main__":
    unittest.main()
