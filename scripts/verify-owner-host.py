#!/usr/bin/env python3
"""Run the verified public Onion Owner host acceptance ELF in a disposable cgroup."""

import argparse
import errno
import hashlib
import json
import os
import re
import shutil
import signal
import stat
import subprocess
import sys
import time
import uuid
from contextlib import contextmanager
from pathlib import Path

from owner_profile_input import input_relative_path, is_protected_file, open_input


CHECKOUT = Path(__file__).resolve().parents[1]
CGROUP_MOUNT = Path("/sys/fs/cgroup")
CGROUP_SUBTREE_CONTROL = "cgroup.subtree_control"
CGROUP_CONTROLLERS = ("cpu", "memory", "pids")
CGROUP_LIMITS = {"pids.max": "256", "memory.max": "2147483648", "memory.swap.max": "0"}
ROOT_HOME = Path("/root")
DIR_FLAGS = os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW | os.O_CLOEXEC
READ_FLAGS = os.O_RDONLY | os.O_NOFOLLOW | os.O_CLOEXEC | os.O_NONBLOCK
WRITE_FLAGS = os.O_WRONLY | os.O_NOFOLLOW | os.O_CLOEXEC
CASE = "exact_owner_uses_real_root_terminal_and_commands_over_public_onion"
ROLES = ("public_fixture", "terminal_launcher", "command_launcher", "trampoline")
CASE_OK = f"test {CASE} ... ok"
RESULT_OK = "test result: ok. 1 passed; 0 failed; 0 ignored"
BOOTSTRAP = {"version": 1, "tenant": "fixture-owner-tenant", "owner_device": "fixture-owner-device",
             "owner_node": "fixture-owner", "target_node": "fixture-owner-host"}
SCOPE = {"execution_scope": "owner_host"}
PROFILE = "owner-root"
COMMAND = {"id": PROFILE, "account": "root", "cwd": str(ROOT_HOME), "argv": ["/usr/bin/id"]}
LOCAL_ENV = {"PATH": "/usr/bin:/bin", "LANG": "C.UTF-8"}
JOIN_AND_EXEC = """
import os
import sys
group = int(sys.argv[1])
with os.fdopen(os.open('cgroup.procs', os.O_WRONLY | os.O_NOFOLLOW, dir_fd=group), 'w') as control:
    control.write(str(os.getpid()) + '\\n')
os.close(group)
os.execv(sys.argv[2], sys.argv[2:])
"""


class Refused(RuntimeError):
    pass


def require(condition, message):
    if not condition:
        raise Refused(message)


def trusted_directory(path):
    require(path.is_absolute() and path.resolve(strict=True) == path,
            f"Expected an absolute canonical directory: {path}")
    for ancestor in (*reversed(path.parents), path):
        info = ancestor.lstat()
        require(stat.S_ISDIR(info.st_mode) and info.st_uid == 0 and not info.st_mode & 0o022,
                f"Unprotected directory: {ancestor}")


@contextmanager
def trusted_file(path, input_root, executable=False):
    with open_input(input_root, path) as file:
        info = os.fstat(file.fileno())
        require(is_protected_file(info), f"Unprotected input file: {path}")
        if executable:
            require(info.st_mode & 0o111 and not info.st_mode & 0o6000,
                    f"Expected an ordinary executable: {path}")
        yield file


def inode(info):
    return info.st_dev, info.st_ino


def stamp(info):
    return info.st_dev, info.st_ino, info.st_size, info.st_mtime_ns, info.st_ctime_ns


def identity(path):
    info = path.lstat()
    return {"device": info.st_dev, "inode": info.st_ino}


def git(*args):
    return subprocess.check_output(
        ["/usr/bin/git", "-C", str(CHECKOUT), *args], env={**LOCAL_ENV, "HOME": str(ROOT_HOME)},
        text=True, timeout=30,
    ).strip()


def load_manifest(path, input_root):
    with trusted_file(path, input_root) as file:
        manifest = json.load(file)
    require(isinstance(manifest, dict) and set(manifest) == {"commit", "assets"},
            "Expected verified build metadata with commit and assets")
    require(isinstance(manifest["commit"], str) and re.fullmatch(r"[0-9a-f]{40}", manifest["commit"]),
            "Expected a complete source commit")
    require(manifest["commit"] == git("rev-parse", "HEAD") and not git("status", "--porcelain"),
            "Checkout HEAD must match the verified build and be clean")
    assets = manifest["assets"]
    require(isinstance(assets, dict) and set(assets) == set(ROLES), "Incorrect build asset set")
    for role, record in assets.items():
        require(isinstance(record, dict) and set(record) == {"path", "sha256"}
                and isinstance(record["path"], str) and Path(record["path"]).is_absolute()
                and isinstance(record["sha256"], str) and re.fullmatch(r"[0-9a-f]{64}", record["sha256"]),
                f"Invalid verified build asset: {role}")
        input_relative_path(input_root, Path(record["path"]))
    return manifest


def stage_binary(record, destination, input_root):
    source = Path(record["path"])
    digest = hashlib.sha256()
    with (trusted_file(source, input_root, executable=True) as input_file,
          destination.open("xb") as output_file):
        initial = stamp(os.fstat(input_file.fileno()))
        magic = input_file.read(4)
        require(magic == b"\x7fELF", f"Build asset is not an ELF: {source}")
        output_file.write(magic)
        digest.update(magic)
        for piece in iter(lambda: input_file.read(1024 * 1024), b""):
            digest.update(piece)
            output_file.write(piece)
        require(digest.hexdigest() == record["sha256"], f"Build hash mismatch: {source}")
        require(initial == stamp(os.fstat(input_file.fileno())) == stamp(source.lstat()),
                f"Build asset changed while staging: {source}")
        output_file.flush()
        os.fchmod(output_file.fileno(), stat.S_IRUSR | stat.S_IXUSR)
        os.fsync(output_file.fileno())
    with trusted_file(destination, ROOT_HOME, executable=True) as copied:
        require(hashlib.file_digest(copied, "sha256").hexdigest() == record["sha256"],
                f"Staged ELF digest mismatch: {destination.name}")


def read_at(directory, name, limit):
    with os.fdopen(os.open(name, READ_FLAGS, dir_fd=directory), "rb") as file:
        before = os.fstat(file.fileno())
        require(stat.S_ISREG(before.st_mode), f"Expected a regular file: {name}")
        contents = file.read(limit + 1)
        require(len(contents) <= limit, f"Input exceeds fixture bound: {name}")
        after = os.fstat(file.fileno())
        require(stamp(before) == stamp(after) == stamp(os.stat(name, dir_fd=directory, follow_symlinks=False)),
                f"Fixture input raced: {name}")
        return contents, before


def write_at(directory, name, data, mode=None):
    flags = WRITE_FLAGS if mode is None else WRITE_FLAGS | os.O_CREAT | os.O_EXCL
    with os.fdopen(os.open(name, flags, mode or 0, dir_fd=directory), "wb") as file:
        file.write(data)
        if mode is not None:
            file.flush()
            os.fchmod(file.fileno(), mode)
            os.fsync(file.fileno())
    if mode is not None:
        os.fsync(directory)


def json_at(directory, name, value):
    write_at(directory, name, (json.dumps(value, indent=2, sort_keys=True) + "\n").encode(), 0o600)


def cgroup_parent():
    entries = Path("/proc/self/cgroup").read_text().splitlines()
    unified = [entry.removeprefix("0::") for entry in entries if entry.startswith("0::/")]
    require(len(unified) == 1, "A unified cgroup v2 host is required")
    current = CGROUP_MOUNT / unified[0].lstrip("/")
    parent = current.parent
    require(current.resolve(strict=True) == current and parent != CGROUP_MOUNT
            and parent.is_relative_to(CGROUP_MOUNT),
            "Run the controller from a delegated cgroup leaf below the cgroup v2 mount")
    return parent


def group_meta(parent, name, fd):
    info = os.stat(name, dir_fd=parent, follow_symlinks=False)
    require(stat.S_ISDIR(info.st_mode) and inode(info) == inode(os.fstat(fd)),
            f"Fixture directory identity changed: {name}")
    return info


def remove_cgroups(fd, device):
    for name in os.listdir(fd):
        info = os.stat(name, dir_fd=fd, follow_symlinks=False)
        if not stat.S_ISDIR(info.st_mode):
            continue
        child = os.open(name, DIR_FLAGS, dir_fd=fd)
        try:
            require(inode(info) == inode(os.fstat(child)) and info.st_dev == device,
                    f"Unexpected descendant cgroup: {name}")
            remove_cgroups(child, device)
            group_meta(fd, name, child)
            os.rmdir(name, dir_fd=fd)
        finally:
            os.close(child)


class Fixture:
    def __init__(self, evidence):
        self.nonce = uuid.uuid4().hex
        self.name = f"harw-owner-host-fixture-{self.nonce}"
        self.root = ROOT_HOME / self.name
        self.evidence = evidence / self.name
        self.parent = cgroup_parent()
        self.group = self.parent / self.name
        self.root_fd = None
        self.home_fd = None
        self.parent_fd = None
        self.group_fd = None
        self.created_root = False
        self.created_group = False
        self.children = []

    def setup(self):
        self.home_fd = os.open(ROOT_HOME, DIR_FLAGS)
        self.parent_fd = os.open(self.parent, DIR_FLAGS)
        parent_controls = read_at(self.parent_fd, CGROUP_SUBTREE_CONTROL, 4096)[0].decode().split()
        require(set(CGROUP_CONTROLLERS) <= set(parent_controls),
                "Delegated parent must provide cpu, memory, and pids controllers")
        os.mkdir(self.name, 0o700, dir_fd=self.home_fd)
        self.created_root = True
        self.root_fd = os.open(self.name, DIR_FLAGS, dir_fd=self.home_fd)
        group_meta(self.home_fd, self.name, self.root_fd)
        os.mkdir(self.name, 0o700, dir_fd=self.parent_fd)
        self.created_group = True
        self.group_fd = os.open(self.name, DIR_FLAGS, dir_fd=self.parent_fd)
        group_meta(self.parent_fd, self.name, self.group_fd)
        require(not read_at(self.group_fd, "cgroup.procs", 4096)[0].strip(),
                "The fixture must enable controllers before admitting processes")
        for control, value in CGROUP_LIMITS.items():
            write_at(self.group_fd, control, f"{value}\n".encode())
            require(read_at(self.group_fd, control, 4096)[0].decode().strip() == value,
                    f"The kernel did not apply the fixture limit for {control}")
        controllers = " ".join(f"+{name}" for name in CGROUP_CONTROLLERS)
        write_at(self.group_fd, CGROUP_SUBTREE_CONTROL, f"{controllers}\n".encode())
        enabled = read_at(self.group_fd, CGROUP_SUBTREE_CONTROL, 4096)[0].decode().split()
        require(set(CGROUP_CONTROLLERS) <= set(enabled), "Fixture controller enablement failed")
        for name in ("launcher", "listener", "terminal", "commands"):
            os.mkdir(name, 0o700, dir_fd=self.group_fd)
        require((self.group / "cgroup.kill").is_file(), "The fixture needs kernel cgroup.kill")
        (self.root / "bin").mkdir(mode=0o700)
        (self.root / "tmp").mkdir(mode=0o700)

    def spawn(self, binary, args, label, cgroup, proof, extra_env=None):
        group_fd = os.open(cgroup, DIR_FLAGS, dir_fd=self.group_fd)
        env = {**LOCAL_ENV, "HOME": str(self.root), "TMPDIR": str(self.root / "tmp"),
               **(extra_env or {})}
        stdout_path = self.evidence / f"{label}.stdout"
        stderr_path = self.evidence / f"{label}.stderr"
        try:
            with stdout_path.open("xb") as stdout, stderr_path.open("xb") as stderr:
                process = subprocess.Popen(
                    [sys.executable, "-I", "-B", "-c", JOIN_AND_EXEC, str(group_fd), str(binary), *args],
                    pass_fds=(group_fd,), stdin=subprocess.DEVNULL, stdout=stdout, stderr=stderr,
                    env=env, cwd=self.root,
                )
                self.children.append((process, None, label))
                self.children[-1] = (process, os.pidfd_open(process.pid), label)
        finally:
            os.close(group_fd)
        proof["processes"][label] = {"pid": process.pid, "stdout": str(stdout_path),
                                      "stderr": str(stderr_path)}
        return process

    def wait_sockets(self):
        deadline = time.monotonic() + 15
        wait_for = [self.root / "terminal.sock", self.root / "commands.sock"]
        while wait_for:
            path = wait_for[-1]
            try:
                info = path.lstat()
            except FileNotFoundError:
                require(time.monotonic() < deadline, f"Launcher socket startup deadline: {path.name}")
                time.sleep(0.05)
                continue
            require(stat.S_ISSOCK(info.st_mode) and info.st_uid == 0 and info.st_gid == 0
                    and stat.S_IMODE(info.st_mode) == 0o600, f"Unexpected Owner launcher socket: {path}")
            wait_for.pop()

    def read_bootstrap(self):
        deadline = time.monotonic() + 30
        while True:
            try:
                data, info = read_at(self.root_fd, "bootstrap.json", 4096)
            except FileNotFoundError:
                require(time.monotonic() < deadline, "Fixture public key bootstrap deadline")
                time.sleep(0.05)
                continue
            require(info.st_uid == 0 and info.st_nlink == 1 and not info.st_mode & 0o077,
                    "Invalid bootstrap custody")
            result = json.loads(data)
            expected = {**BOOTSTRAP, "nonce": self.nonce}
            require(isinstance(result, dict) and set(result) == {*expected, "key_fingerprint"}
                    and type(result["version"]) is int and all(result[name] == value for name, value in expected.items()),
                    "Fixture bootstrap scope mismatch")
            pin = result["key_fingerprint"]
            require(type(pin) is list and len(pin) == 32 and any(pin)
                    and all(type(value) is int and 0 <= value <= 255 for value in pin),
                    "Invalid fixture enrolled public key fingerprint")
            return result

    def cleanup_processes(self, proof):
        for process, pidfd, _ in self.children:
            try:
                if pidfd is None:
                    # The child has not been reaped and Popen owns its status.
                    process.kill()
                else:
                    signal.pidfd_send_signal(pidfd, signal.SIGKILL)
            except ProcessLookupError:
                pass
        if self.group_fd is not None:
            group_meta(self.parent_fd, self.name, self.group_fd)
            write_at(self.group_fd, "cgroup.kill", b"1\n")
        for process, _, label in self.children:
            result = process.wait(timeout=10)
            proof["processes"].setdefault(label, {"pid": process.pid})["exit"] = result

    def cleanup_groups(self):
        if self.group_fd is None:
            require(not self.created_group, "Preserving the unpinned fixture cgroup")
            return
        device = group_meta(self.parent_fd, self.name, self.group_fd).st_dev
        for attempt in range(20):
            try:
                remove_cgroups(self.group_fd, device)
                group_meta(self.parent_fd, self.name, self.group_fd)
                os.rmdir(self.name, dir_fd=self.parent_fd)
                return
            except OSError as error:
                if error.errno not in (errno.EBUSY, errno.ENOTEMPTY) or attempt == 19:
                    raise
                time.sleep(0.1)

    def cleanup_files(self):
        if self.root_fd is None:
            require(not self.created_root, "Preserving the unpinned fixture directory")
            return
        group_meta(self.home_fd, self.name, self.root_fd)
        require(shutil.rmtree.avoids_symlink_attacks, "Descriptor-based fixture cleanup is unavailable")
        prefix = os.fsencode(self.root)
        for line in Path("/proc/self/mountinfo").read_bytes().splitlines():
            mount = line.split()[4]
            require(mount != prefix and not mount.startswith(prefix + b"/"),
                    "Preserving fixture directory because it contains a mount")
        shutil.rmtree(self.name, dir_fd=self.home_fd)

    def close(self):
        for _, pidfd, _ in self.children:
            if pidfd is not None:
                os.close(pidfd)
        for fd in (self.group_fd, self.parent_fd, self.root_fd, self.home_fd):
            if fd is not None:
                os.close(fd)


def provision_launcher(fixture, capability, binary, trampoline, proof):
    name = "terminal" if capability == "terminal" else "commands"
    state = fixture.root / f"{name}-launcher-state"
    state.mkdir(mode=0o700)
    config = {**SCOPE, "uid": 0, "gateway_uid": 0, "state_dir": str(state),
              "state_dir_identity": identity(state), "socket": str(fixture.root / f"{name}.sock"),
              "trampoline": str(trampoline), "cgroup_root": str(fixture.group / name)}
    if name == "terminal":
        config.update(account="root", program="/usr/bin/bash", args=["--noprofile", "--norc", "-i"],
                      probe_args=["--noprofile", "--norc", "-c", 'test "$UID:$PWD" = 0:/root'])
    else:
        config["profile"] = COMMAND
    config_name = f"{name}-launcher.json"
    json_at(fixture.root_fd, config_name, config)
    fixture.spawn(binary, ["--config", str(fixture.root / config_name)], config_name.removesuffix(".json"),
                  "launcher", proof)


def provision_gateways(fixture, bootstrap):
    grant = {"identity": {"tenant": BOOTSTRAP["tenant"], "device": BOOTSTRAP["owner_device"],
                          "peer_node": BOOTSTRAP["owner_node"], "node": BOOTSTRAP["target_node"],
                          "key_fingerprint": bootstrap["key_fingerprint"]},
             "profile": PROFILE, "expires_unix_secs": int(time.time()) + 1800}
    for name, capability in (("terminal", "terminal"), ("commands", "operator_command")):
        state = fixture.root / f"{name}-gateway-state"
        state.mkdir(mode=0o700)
        grant_name = f"{name}-grant.json"
        json_at(fixture.root_fd, grant_name, {**SCOPE, "capability": capability, "revision": 1, "grants": [grant]})
        profile = {"id": PROFILE, "account": "root"} if name == "terminal" else {"info": COMMAND}
        profile.update(launcher_uid=0, socket=str(fixture.root / f"{name}.sock"))
        json_at(fixture.root_fd, f"{name}-gateway.json", {
            **SCOPE, "node": BOOTSTRAP["target_node"], "state_dir": str(state),
            "state_dir_identity": identity(state), "grant_file": str(fixture.root / grant_name),
            "profiles": [profile],
        })
    write_at(fixture.root_fd, "ready", (fixture.nonce + "\n").encode(), 0o400)


def run_case(fixture, manifest, proof, input_root):
    fixture.setup()
    proof["directory_identity"] = identity(fixture.root)
    proof["cgroup_identity"] = identity(fixture.group)
    proof["parent_controllers"] = read_at(fixture.parent_fd, CGROUP_SUBTREE_CONTROL, 4096)[0].decode().strip()
    proof["fixture_limits"] = CGROUP_LIMITS
    assets = {}
    for role, record in manifest["assets"].items():
        target = fixture.root / "bin" / role
        stage_binary(record, target, input_root)
        assets[role] = target
    provision_launcher(fixture, "terminal", assets["terminal_launcher"], assets["trampoline"], proof)
    provision_launcher(fixture, "operator_command", assets["command_launcher"], assets["trampoline"], proof)
    fixture.wait_sockets()
    client = fixture.spawn(
        assets["public_fixture"], [CASE, "--exact", "--ignored", "--nocapture", "--test-threads=1"],
        "public-onion", "listener", proof,
        {"HARW_FIXTURE_OWNER_HOST_DIR": str(fixture.root),
         "HARW_FIXTURE_OWNER_HOST_TERMINAL_CGROUP": str(fixture.group / "terminal")},
    )
    proof["bootstrap"] = fixture.read_bootstrap()
    provision_gateways(fixture, proof["bootstrap"])
    proof["test_exit"] = client.wait(timeout=900)
    require(proof["test_exit"] == 0, "Public Onion acceptance exited unsuccessfully")
    with (fixture.evidence / "public-onion.stdout").open(encoding="utf-8", errors="replace") as stdout:
        exact_case = False
        for line in stdout:
            exact_case |= line.strip() == CASE_OK
            if line.startswith(RESULT_OK):
                proof["test_summary"] = line.rstrip()
    require(exact_case and "test_summary" in proof, "Expected one actual passing public Onion acceptance case")
    for name in ("terminal", "commands"):
        events = (fixture.group / name / "cgroup.events").read_text().splitlines()
        require("populated 0" in events, f"Verified test left processes in the {name} execution cgroup")
    proof["exact_case_passed"] = CASE


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("manifest", type=Path, help="protected build metadata JSON")
    parser.add_argument("--input-root", type=Path, default=ROOT_HOME,
                        help="absolute protected directory containing the manifest and assets (default: /root)")
    parser.add_argument("--evidence-dir", type=Path, default=Path("/root/harw-verification"))
    args = parser.parse_args()
    try:
        require(os.getresuid() == (0, 0, 0) and os.getresgid() == (0, 0, 0), "Fixture requires real root UID and GID")
        require("NoNewPrivs:\t0" in Path("/proc/self/status").read_text().splitlines(),
                "Fixture requires a root context with NoNewPrivileges clear")
        os.umask(0o077)
        trusted_directory(ROOT_HOME)
        trusted_directory(args.evidence_dir)
        manifest = load_manifest(args.manifest, args.input_root)
        fixture = Fixture(args.evidence_dir)
        fixture.evidence.mkdir(mode=0o700)
    except (OSError, ValueError, Refused, subprocess.SubprocessError) as error:
        print(f"Owner host acceptance refused: {error}", file=sys.stderr)
        return 1

    proof = {"scope": "public Onion Owner host acceptance", "source_commit": manifest["commit"],
             "fixture": str(fixture.root), "cgroup": str(fixture.group), "assets": manifest["assets"],
             "controller_sha256": hashlib.sha256(Path(__file__).read_bytes()).hexdigest(), "processes": {}}
    try:
        run_case(fixture, manifest, proof, args.input_root)
    except (Exception, KeyboardInterrupt) as error:
        proof["error"] = f"{type(error).__name__}: {error}"
    finally:
        try:
            fixture.cleanup_processes(proof)
            fixture.cleanup_groups()
            fixture.cleanup_files()
            if "parent_controllers" in proof:
                final = read_at(fixture.parent_fd, CGROUP_SUBTREE_CONTROL, 4096)[0].decode().strip()
                require(final == proof["parent_controllers"], "Parent cgroup controllers changed during acceptance")
            proof["cleanup_confirmed"] = True
        except Exception as error:
            proof["cleanup_error"] = f"{type(error).__name__}: {error}"
        finally:
            fixture.close()
    proof["passed"] = (proof.get("exact_case_passed") == CASE and proof.get("cleanup_confirmed") is True
                       and "error" not in proof and "cleanup_error" not in proof)
    evidence_fd = os.open(fixture.evidence, DIR_FLAGS)
    try:
        json_at(evidence_fd, "proof.json", proof)
    finally:
        os.close(evidence_fd)
    print(json.dumps({"proof": str(fixture.evidence / "proof.json"), "passed": proof["passed"],
                      "error": proof.get("error"), "cleanup_error": proof.get("cleanup_error")}))
    return 0 if proof["passed"] else 1


if __name__ == "__main__":
    sys.exit(main())
