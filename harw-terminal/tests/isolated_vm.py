"""Root witness for the disposable terminal guest. All product processes run unprivileged."""

import json
import os
from pathlib import Path
import re
import select
import signal
import stat
import subprocess
import time


BIN = Path("/opt/harw-pr180/terminal")
BASE = Path("/run/harw-isolated")
WORK = Path("/home/harw-isolated")
UNIT = Path("/sys/fs/cgroup/system.slice/harw-pr180-observe.service")
OBSERVER = UNIT / "observer"
GATEWAY = 2003
ENV = {"PATH": "/usr/bin:/bin", "LC_ALL": "C"}
IDENTITY = dict(tenant="fixture", device="desktop", peer_node="enrolled-desktop",
                key_fingerprint=[17] * 32, node="gateway")
TERMINAL = (
    'printf "%s" "$EUID" > effect; printf "READY:%s\\n" "$EUID"; '
    'while IFS= read -r line; do '
    'if [[ $line == flood ]]; then printf "%0300000d\\n" 1; fi; '
    'printf "DONE:%s\\n" "$line"; done'
)
COMMAND = (
    'printf "%s" "$EUID" > effect; printf "O%070000d" 0; printf "E%070000d" 0 >&2; '
    'while [[ ! -e release ]]; do /usr/bin/sleep 0.1; done'
)


def require(condition, reason):
    if not condition:
        raise RuntimeError(reason)


def evidence(event, **fields):
    print("HARW_ISOLATED " + json.dumps(dict(event=event, **fields), sort_keys=True), flush=True)


def guard():
    require(os.getuid() == os.geteuid() == 0, "guest witness needs UID 0")
    require(Path("/sys/class/dmi/id/product_name").read_text().strip() == "HarwPR180-Disposable",
            "unexpected guest hardware")
    require(Path("/proc/1/comm").read_text().strip() == "systemd", "expected systemd")
    boot = Path("/proc/cmdline").read_text().split()
    for key, value in (("disposable", "1"), ("suite", "terminal"), ("terminal", "1")):
        prefix = "harw_pr180_" + key + "="
        require([entry for entry in boot if entry.startswith(prefix)] == [prefix + value],
                "dedicated terminal VM boot required")
    require(not any(entry.startswith(("harw_pr180_installed=", "harw_pr180_analysis="))
                    for entry in boot), "other guest suite selected")
    require(Path("/proc/self/cgroup").read_text().strip() ==
            "0::/system.slice/harw-pr180-observe.service/observer", "wrong cgroup delegation")
    require(not (UNIT / "cgroup.procs").read_text().strip(), "observer unit must be empty")
    require({"cpu", "memory", "pids"} <= set((UNIT / "cgroup.controllers").read_text().split()),
            "missing delegated controllers")
    for name in ("isolated", "harw-terminal-launcher", "harw-operator-command-launcher", "harw-job-exec"):
        binary = BIN / name
        meta = binary.stat()
        require(binary.resolve() == binary and binary.is_file() and meta.st_uid == 0
                and meta.st_mode & 0o7777 == 0o755, "expected installed root-owned binaries")


def mkdir(path, uid=0, mode=0o755):
    path.mkdir()
    os.chown(path, uid, uid)
    path.chmod(mode)
    return path


def publish(path, data):
    staging = path.with_suffix(".pending")
    with staging.open("x") as stream:
        json.dump(data, stream, default=str)
        stream.flush()
        os.fchmod(stream.fileno(), 0o644)
        os.fsync(stream.fileno())
    staging.replace(path)


def identity(directory):
    meta = directory.stat()
    return dict(device=meta.st_dev, inode=meta.st_ino)


def records(directory):
    return {entry.stem: json.loads(entry.read_text()) for entry in directory.glob("*.json")
            if re.fullmatch("[0-9a-f]{32}", entry.stem)}


def wait_for(predicate, description):
    deadline = time.monotonic() + 12
    while not predicate():
        require(time.monotonic() < deadline, "timed out waiting for " + description)
        time.sleep(0.025)


def stop(child):
    if child.poll() is None:
        child.kill()
    child.wait(timeout=5)


class Fixture:
    def __init__(self, role):
        self.terminal = role == "terminal"
        self.uid = 2001 if self.terminal else 2002
        self.profile = "shell" if self.terminal else "diagnostics"
        self.base = mkdir(BASE / role)
        self.workspace = mkdir(WORK / role, self.uid, 0o700)
        self.launcher_state = mkdir(self.base / "leases", self.uid, 0o700)
        self.broker_state = mkdir(self.base / "receipts", GATEWAY, 0o700)
        self.socket = mkdir(self.base / "socket", self.uid, 0o750) / "launcher.sock"
        self.root = UNIT / role
        self.root.mkdir()
        self.manager = self.root / "manager"
        self.manager.mkdir()
        for item in (self.root, self.root / "cgroup.procs", self.root / "cgroup.threads",
                     self.root / "cgroup.subtree_control"):
            os.chown(item, self.uid, self.uid)
        self.launcher = None
        self.pids = {}
        self.before = set()
        self.original = {}
        self.grants(1, True)
        profile = dict(launcher_uid=self.uid, socket=self.socket)
        self.gateway = dict(node="gateway", state_dir=self.broker_state, execution_scope="isolated",
                            state_dir_identity=identity(self.broker_state),
                            grant_file=self.base / "grants.json", profiles=[profile])
        launcher = dict(uid=self.uid, gateway_uid=GATEWAY, execution_scope="isolated",
                        state_dir=self.launcher_state, state_dir_identity=identity(self.launcher_state),
                        workspace=self.workspace, cgroup_root=self.root, socket=self.socket,
                        trampoline=BIN / "harw-job-exec")
        if self.terminal:
            profile.update(id=self.profile, account="pr180work")
            # Below the default, so this also proves that an explicit value wins.
            self.gateway.update(limits=dict(sessions_per_device=2))
            launcher.update(account="pr180work", program="/usr/bin/bash",
                            args=["-c", TERMINAL], probe_args=["-c", "exit 0"])
        else:
            info = dict(id=self.profile, account="pr180review", cwd="scratch",
                        argv=["/usr/bin/bash", "--noprofile", "--norc", "-c", COMMAND])
            profile.update(info=info)
            launcher.update(profile=info)
        publish(self.base / "launcher.json", launcher)

    def grants(self, revision, enabled):
        grant = dict(profile=self.profile, expires_unix_secs=2**64 - 1, identity=IDENTITY)
        publish(self.base / "grants.json",
                dict(revision=revision, execution_scope="isolated", grants=[grant] if enabled else [],
                     capability="terminal" if self.terminal else "operator_command"))

    def spawn_launcher(self):
        program = "harw-terminal-launcher" if self.terminal else "harw-operator-command-launcher"
        # Only the spawning witness moves, never the observing service or any
        # unrelated process. The child inherits membership in its management leaf.
        (self.manager / "cgroup.procs").write_text("0")
        try:
            self.launcher = subprocess.Popen(
                [BIN / program, "--config", self.base / "launcher.json"],
                user=self.uid, group=self.uid, extra_groups=[], env=ENV, cwd="/",
                stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
        finally:
            (OBSERVER / "cgroup.procs").write_text("0")

    def start(self):
        self.spawn_launcher()
        if not self.terminal:
            line = self.launcher.stdout.readline()
            prefix = "operator command launcher custody "
            require(line.startswith(prefix), "missing command launcher custody: " + line[:256])
            custody = json.loads(line[len(prefix):])
            require(len(custody) == 32 and any(custody), "invalid command launcher custody")
            self.gateway["profiles"][0]["custody"] = custody
        publish(self.base / "gateway.json", self.gateway)

        def ready():
            if self.launcher.poll() is not None:
                raise RuntimeError("launcher exited: " + self.launcher.stdout.read(512))
            leases = records(self.launcher_state)
            return self.socket.is_socket() and len(leases) == 1 and all(row["complete"] for row in leases.values())

        wait_for(ready, "launcher probe and verified tombstone")
        self.before = set(records(self.launcher_state))
        self.cleaned(self.before)
        evidence("probe", launcher_uid=self.uid, gateway_uid=GATEWAY)

    def close(self):
        if self.launcher:
            stop(self.launcher)
        for descriptors in self.pids.values():
            for fd in descriptors:
                os.close(fd)

    def paths(self, lease):
        require(re.fullmatch("[0-9a-f]{32}", lease), "invalid lease id")
        return (self.root / ("terminal-" + lease), self.workspace / ("terminal-" + lease))

    def live(self, lease):
        leaf, workspace = self.paths(lease)
        row = records(self.launcher_state)[lease]
        require(row["reap_pending"] and not row["complete"] and row["root"] == identity(self.root)
                and row["leaf"] == identity(leaf) and row["workspace_root"] == identity(self.workspace)
                and row["workspace"] == identity(workspace), "launcher custody mismatch")
        require("populated 1" in (leaf / "cgroup.events").read_text().splitlines(), "lease is empty")
        for control, expected in (("cpu.max", "100000 100000"), ("memory.max", "536870912"),
                                  ("pids.max", "64")):
            require((leaf / control).read_text().strip() == expected, "wrong lease limit " + control)
        marker = workspace / "effect"
        meta = marker.lstat()
        require(stat.S_ISREG(meta.st_mode) and meta.st_uid == self.uid and meta.st_nlink == 1
                and marker.read_text() == str(self.uid),
                "missing real non-root effect")
        descriptors = self.pids[lease] = []
        for pid in (leaf / "cgroup.procs").read_text().split():
            try:
                descriptors.append(os.pidfd_open(int(pid)))
            except ProcessLookupError:
                pass  # A short-lived sleep may have exited between read and pidfd_open.
        require(descriptors, "no live process witnessed")
        evidence("live", lease=lease, uid=self.uid, pidfds=len(descriptors), populated=1)

    def cleaned(self, leases, unresolved=False):
        for lease in leases:
            leaf, workspace = self.paths(lease)
            wait_for(lambda: "populated 0" in (leaf / "cgroup.events").read_text().splitlines(),
                     "empty cgroup")
            for fd in self.pids.pop(lease, []):
                require(select.select([fd], [], [], 5)[0], "original process remains live")
                os.close(fd)
            if not unresolved:
                wait_for(lambda: records(self.launcher_state)[lease]["complete"], "lease cleanup")
                require(not any(workspace.iterdir()), "workspace was not drained")
            row = records(self.launcher_state)[lease]
            require(row["leaf"] == identity(leaf) and row["workspace"] == identity(workspace)
                    and row["complete"] != unresolved and row["reap_pending"] == unresolved,
                    "unexpected cleanup proof")
            evidence("cleanup", lease=lease, populated=0, complete=row["complete"],
                     reap_pending=row["reap_pending"])

    def new_leases(self, expected):
        current = set(records(self.launcher_state))
        require(self.before <= current and len(current - self.before) == expected,
                "unexpected launcher lease count or eviction")
        additions = current - self.before
        self.before = current
        return additions

    def on_terminal(self, child, event, args):
        if event == "replace-policy":
            # PREPARED already has one stopped child, before COMMIT.
            lease, = self.new_leases(1)
            self.prepared = lease
            require(not (self.paths(lease)[1] / "effect").exists(), "unexpected pre-commit effect")
            self.grants(2, True)
        elif event == "cancelled-before-commit":
            self.cleaned([self.prepared])
        elif event == "revoke-detached":
            lease, = args
            require(self.new_leases(1) == {lease}, "unexpected detached lease")
            self.live(lease)
            self.grants(3, False)
            self.cleaned([lease])
            wait_for(lambda: records(self.broker_state)[lease]["snapshot"]["state"] == "revoked",
                     "durable detached revocation")
        elif event == "restore-policy":
            self.grants(4, True)
        elif event == "lost":
            request, lease = args
            require(self.original.pop(request) == lease, "broker returned a different Open receipt")
            self.new_leases(0)
        elif event in ("stop-broker", "stop-launcher"):
            require(len(args) == 2 and self.new_leases(2) == set(args), "expected two live leases")
            for lease in args:
                self.live(lease)
            if event == "stop-broker":
                snapshots = records(self.broker_state)
                self.original = {snapshots[i]["snapshot"]["open_request_id"]: i for i in args}
                stop(child)
                self.cleaned(args)
                return True
            # Same boot, no remaining process holds the original children's
            # reap proof. Verify termination of *both* leases and refusal to
            # offer a launcher, without manufacturing completed tombstones.
            stop(self.launcher)
            self.spawn_launcher()
            status = self.launcher.wait(timeout=12)
            diagnostic = self.launcher.stdout.read(1024)
            require(status != 0 and "2 terminal launcher recovery records unresolved" in diagnostic,
                    "unexpected isolated recovery result: " + diagnostic[:256])
            self.cleaned(args, unresolved=True)
            self.new_leases(0)
            evidence("launcher-restart-refused", pending=len(args))
        else:
            raise RuntimeError("unexpected terminal barrier")
        return False

    def command_record(self, request):
        matching = [row for row in records(self.broker_state).values()
                    if row["status"]["receipt"]["request_id"] == request]
        require(len(matching) == 1, "expected exactly one receipt")
        return matching[0]

    def on_command(self, child, event):
        if event in ("receipt-only", "unknown-only"):
            self.new_leases(0)
            request, expected = self.interrupted
            row = self.command_record(request)
            require(row["status"]["state"] == expected and row["recovery"] is None,
                    "unexpected recovered command state")
            evidence("receipt-recovered", request=request, state=expected, executions=1)
            return False
        require(event in ("lose-committed-reply", "lose-running-reply"), "unknown command barrier")
        lease, = self.new_leases(1)
        self.live(lease)
        rows = [row for row in records(self.broker_state).values() if row["recovery"]]
        require(len(rows) == 1 and rows[0]["recovery"]["id"] == lease, "wrong command journal lease")
        request = rows[0]["status"]["receipt"]["request_id"]
        if event == "lose-committed-reply":
            (self.paths(lease)[1] / "release").touch(exist_ok=False)
            wait_for(lambda: self.command_record(request)["status"]["state"] == "exited",
                     "committed command receipt")
            self.interrupted = request, "exited"
        else:
            self.interrupted = request, "outcome_unknown"
        stop(child)
        self.cleaned([lease])
        return True

    def broker(self, step, events=()):
        child = subprocess.Popen(
            [BIN / "isolated", "--ignored", "--exact", "guest_broker", "--nocapture", "--test-threads=1"],
            env=dict(ENV, HARW_ISOLATED_STEP=step), cwd="/", user=GATEWAY, group=GATEWAY,
            extra_groups=[self.uid], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT, text=True)
        expected = list(events)
        interrupted = False
        passed = False
        diagnostics = []
        try:
            for line in child.stdout:
                if not line.startswith("HARW_TERMINAL_BARRIER "):
                    passed |= "test result: ok. 1 passed; 0 failed" in line
                    if line.strip() and len(diagnostics) < 12:
                        diagnostics.append(line.rstrip()[:256])
                    continue
                _, event, *args = line.split()
                require(expected and event == expected.pop(0), "unexpected broker barrier " + event)
                if self.terminal:
                    interrupted = self.on_terminal(child, event, args)
                else:
                    interrupted = self.on_command(child, event)
                if interrupted:
                    break
                child.stdin.write("continue\n")
                child.stdin.flush()
            status = child.wait(timeout=5)
            if expected or not interrupted and (status != 0 or not passed):
                raise RuntimeError(f"{step} exit {status}, outstanding {expected}: " + "\n".join(diagnostics))
            if interrupted:
                require(status == -signal.SIGKILL, "broker did not receive expected interruption")
            evidence("broker-phase", step=step, interrupted=interrupted)
        finally:
            stop(child)


def main():
    guard()
    signal.alarm(240)
    mkdir(BASE)
    mkdir(WORK)
    (UNIT / "cgroup.subtree_control").write_text("+cpu +memory +pids")
    terminal = Fixture("terminal")
    try:
        terminal.start()
        terminal.broker("terminal-grants", ["replace-policy", "cancelled-before-commit",
                                             "revoke-detached", "restore-policy"])
        terminal.broker("terminal-live", ["stop-broker"])
        terminal.broker("terminal-reopen", ["lost", "lost"])
        require(not terminal.original, "missing original terminal receipt")
        terminal.broker("terminal-launcher", ["stop-launcher"])
    finally:
        terminal.close()

    command = Fixture("command")
    try:
        command.start()
        command.broker("command-live", ["lose-committed-reply"])
        command.broker("command-reopen", ["receipt-only", "lose-running-reply"])
        command.broker("command-unknown", ["unknown-only"])
        command.cleaned(command.new_leases(1))
        stop(command.launcher)
        command.broker("command-offline")
        command.new_leases(0)
        require(len(records(command.broker_state)) == 3, "unexpected final command ledger size")
    finally:
        command.close()
    evidence("complete", terminal_phases=4, command_phases=4)


if __name__ == "__main__":
    main()
