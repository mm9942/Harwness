"""Guest-only black-box check for the unprivileged filesystem probe."""

import json
import os
from pathlib import Path
import signal
import socket
import stat
import struct
import subprocess
import sys
import tempfile

PROGRAM = Path("/opt/harw-pr180/artifacts/probe-fs-program")
CHANNEL = Path("/run/harw/sentinel.sock")
ACCOUNT = 63180
READY = b"harw-probe-fs: metadata-only VM watch armed\n"


def require(condition):
    if not condition:
        raise RuntimeError("guest check refused")


def require_guest():
    require(sys.flags.isolated and sys.flags.no_site and os.getuid() == os.geteuid() == 0)
    require(Path("/sys/class/dmi/id/product_name").read_text().strip() == "HarwPR180-Disposable")
    require(Path("/proc/1/comm").read_text().strip() == "systemd")
    args = Path("/proc/cmdline").read_text().split()
    controls = [x for x in args if x.startswith("harw_pr180_") and not x.startswith("harw_pr180_kit=")]
    require(sorted(controls) == sorted([
        "harw_pr180_disposable=1", "harw_pr180_suite=fs", "harw_pr180_fs=1"
    ]))
    require({p.name for p in Path("/sys/class/net").iterdir()} == {"lo"})
    require(all(not Path(p).exists() for p in ["/dev/vsock", "/dev/virtio-ports", "/dev/kvm"]))
    require(os.path.samefile("/proc/self/ns/mnt", "/proc/1/ns/mnt"))
    mounts = Path("/proc/self/mountinfo").read_text().splitlines()
    require(any(row.split()[4] == "/run" and " - tmpfs " in row for row in mounts))
    require(all(" - 9p " not in row and " - virtiofs " not in row for row in mounts))
    require(not any(row.split()[4].startswith("/run/harw/") or
                    row.split()[4] == "/run/harw" for row in mounts))
    entry = PROGRAM.lstat()
    require(stat.S_ISREG(entry.st_mode) and entry.st_uid == 0 and entry.st_nlink == 1
            and not entry.st_mode & 0o022)
    require(PROGRAM.resolve(strict=True) == PROGRAM)


def receive(channel, pid):
    channel.settimeout(10)
    peer = channel.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, 12)
    require(struct.unpack("3i", peer) == (pid, ACCOUNT, ACCOUNT))
    packet = channel.recv(16385)
    require(0 < len(packet) <= 16384)
    event = json.loads(packet)
    require(set(event) == {"sensor", "observed_at", "actor", "kind"})
    require(event["sensor"] == "fsmon-0" and event["actor"] is None)
    require(isinstance(event["observed_at"], str) and bool(event["observed_at"]))
    return event["kind"]


def exercise(directory, listener):
    canary = directory / "root-owned"
    canary.touch(mode=0o600, exist_ok=False)
    require(canary.stat().st_uid == 0 and stat.S_IMODE(canary.stat().st_mode) == 0o600)
    command = [str(PROGRAM), "--metadata-only", "--scope-root", str(directory),
               "--sentinel-socket", str(CHANNEL)]
    opts = dict(cwd="/", user=ACCOUNT, group=ACCOUNT, extra_groups=(), umask=0o077,
                stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                close_fds=True, env={"LANG": "C", "TZ": "UTC"})
    # The compatibility invocation may not implicitly select metadata mode.
    refused = subprocess.run(command[:1] + command[2:], **opts, timeout=10)
    require(refused.returncode == 1 and not refused.stdout)
    with subprocess.Popen(command, **opts) as child:
        try:
            require(child.stdout.readline(128) == READY)
            link, _ = listener.accept()
            with link:
                with canary.open("wb") as file:
                    file.write(b"synthetic-private-content")
                require(receive(link, child.pid) == {"kind": "file-write", "path": str(canary)})
                # The kernel directory watch must never follow a replacement.
                previous = directory.with_name("retired")
                directory.rename(previous)
                directory.mkdir(mode=0o755)
                require(receive(link, child.pid) == {"kind": "sensor-degraded", "sensor": "fsmon-0"})
                require(link.recv(1) == b"")
            out, errors = child.communicate(timeout=10)
            require(child.returncode == 1 and not out)
            require(b"synthetic-private-content" not in errors and bytes(directory) not in errors)
        finally:
            # This invocation owns exactly one child in this disposable guest.
            if child.returncode is None:
                child.kill()
                child.wait()


def timeout(_signum, _frame):
    raise TimeoutError()


def main():
    require_guest()
    signal.signal(signal.SIGALRM, timeout)
    signal.alarm(40)
    os.umask(0o077)
    run = CHANNEL.parent
    if not run.exists():
        run.mkdir(mode=0o755)
        run.chmod(0o755)
    entry = run.lstat()
    require(stat.S_ISDIR(entry.st_mode) and entry.st_uid == 0
            and stat.S_IMODE(entry.st_mode) == 0o755)
    require(not os.path.lexists(CHANNEL))
    with tempfile.TemporaryDirectory(dir="/run", prefix="metadata-check-") as work:
        root = Path(work)
        root.chmod(0o755)
        directory = root / "observed"
        directory.mkdir()
        directory.chmod(0o755)
        with socket.socket(socket.AF_UNIX, socket.SOCK_SEQPACKET) as listener:
            listener.bind(str(CHANNEL))
            try:
                os.chown(CHANNEL, 0, ACCOUNT)
                CHANNEL.chmod(0o660)
                listener.listen(1)
                listener.settimeout(10)
                exercise(directory, listener)
            finally:
                CHANNEL.unlink()
    signal.alarm(0)
    print("HARW_PR180_FS_PROGRAM_OK")


if __name__ == "__main__":
    try:
        main()
    except Exception:
        sys.exit("filesystem metadata check failed")
