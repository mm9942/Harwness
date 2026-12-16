#!/usr/bin/env python3
"""Exercise the actual detached Goal and Plan flows in disposable Linux terminals."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
from datetime import datetime, timezone


DRIVER = Path(__file__).resolve().with_name("tests") / "work_driver_pty.py"
CASES = ("decline", "goal", "plan")
UID = 61289


def sandbox(directory, bwrap):
    """Expose the Python runtime, a private fixture account and an isolated PTY."""
    passwd = directory / "passwd"
    group = directory / "group"
    passwd.write_text(f"fixture:x:{UID}:{UID}:fixture:/home/fixture:/bin/sh\n")
    group.write_text(f"fixture:x:{UID}:\n")
    args = [
        bwrap, "--die-with-parent", "--new-session",
        "--unshare-user", "--uid", str(UID), "--gid", str(UID),
        "--unshare-pid", "--unshare-ipc", "--unshare-uts", "--unshare-net",
        "--cap-drop", "ALL", "--hostname", "harw-fixture", "--clearenv",
        "--ro-bind", "/usr", "/usr",
        "--proc", "/proc", "--dev", "/dev",
        "--tmpfs", "/run", "--tmpfs", "/home",
        # The sandbox root is already ephemeral. Keep the workspace and
        # temporary files private and outside the profile and each other.
        "--perms", "0700", "--dir", "/work",
        "--perms", "0700", "--dir", "/scratch",
        "--perms", "0700", "--dir", "/home/fixture",
        "--dir", "/home/fixture/.config", "--dir", "/home/fixture/.cache",
        "--dir", "/home/fixture/.local",
        "--ro-bind", str(passwd), "/etc/passwd",
        "--ro-bind", str(group), "/etc/group",
        "--ro-bind", str(DRIVER), "/driver.py",
        "--chdir", "/work",
    ]
    for name in ("bin", "sbin", "lib", "lib64"):
        if (Path("/usr") / name).is_dir():
            args.extend(["--symlink", f"usr/{name}", f"/{name}"])
    for name in ("hosts", "nsswitch.conf", "services", "protocols", "ld.so.cache"):
        file = Path("/etc") / name
        if file.is_file():
            args.extend(["--ro-bind", str(file.resolve()), str(file)])
    for key, value in {
        "HOME": "/home/fixture", "USER": "fixture", "LOGNAME": "fixture",
        "PATH": "/usr/bin:/bin", "TMPDIR": "/scratch", "LANG": "C.UTF-8", "TZ": "UTC",
    }.items():
        args.extend(["--setenv", key, value])
    return args


def run(cmd, timeout):
    return subprocess.run(
        cmd,
        cwd="/",
        env={"PATH": "/usr/bin:/bin", "LANG": "C.UTF-8"},
        stdin=subprocess.DEVNULL,
        stdout=subprocess.PIPE,
        timeout=timeout,
        text=True,
        encoding="utf-8",
    )


def preflight(args):
    # Refuse to run on a host without the required namespaces or a private home.
    probe = """
import os, socket, pty
from pathlib import Path
for directory in (Path.home(), Path.cwd(), Path(os.environ["TMPDIR"])):
    info = directory.stat()
    if info.st_uid != os.geteuid() or info.st_mode & 0o077 or os.geteuid() == 0:
        raise RuntimeError("expected private scratch space for an unprivileged user")
if {name for _, name in socket.if_nameindex()} != {"lo"}:
    raise RuntimeError("loopback-only networking required")
socket.socket().bind(("127.0.0.1", 0))
pty.openpty()
compile(Path("/driver.py").read_text(), "/driver.py", "exec")
"""
    run([*args, "--", "/usr/bin/python3", "-IB", "-c", probe], 30).check_returncode()


def exercise(args, cli, digest, case, stream):
    cmd = [
        *args, "--ro-bind", str(cli), "/harw", "--", "/usr/bin/python3", "-IB",
        "/driver.py", "--case", case, "--source", f"sha256:{digest}",
    ]
    if stream and case != "decline":
        cmd.append("--stream-foreground")
    started = datetime.now(timezone.utc).isoformat()
    result = run(cmd, 420)
    data = json.loads(result.stdout)
    verified = (
        result.returncode == 0 and data.get("passed") is True
        and data.get("uid") == UID and data.get("case") == case
        and data.get("cli_sha256") == digest
        and data.get("stream_foreground") == (stream and case != "decline")
    )
    data.update(
        passed=verified,
        started_utc=started,
        driver_sha256=hashlib.sha256(DRIVER.read_bytes()).hexdigest(),
        exit=result.returncode,
    )
    print(json.dumps(data, sort_keys=True), flush=True)
    return verified


def selected_cases(requested):
    """Use the option as a filter. Only the fixed fixture names enter the command."""
    if requested is None:
        return CASES
    for case in CASES:
        if case == requested:
            return (case,)
    raise ValueError("unknown WorkDriver fixture")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, help="already built local Linux harw CLI")
    parser.add_argument("--case", choices=CASES, help="default runs all three cases")
    parser.add_argument("--stream-foreground", action="store_true",
                        help="also stream a foreground chat while the worker is parked")
    parser.add_argument("--preflight", action="store_true", help="check the sandbox and exit")
    options = parser.parse_args()
    bwrap = shutil.which("bwrap")
    if not bwrap:
        parser.error("Linux bubblewrap is required")
    if options.stream_foreground and options.case == "decline":
        parser.error("foreground streaming requires an accepted proposal")
    os.umask(0o077)
    with tempfile.TemporaryDirectory(prefix="harw-pty-") as root:
        args = sandbox(Path(root), bwrap)
        preflight(args)
        if options.preflight:
            return 0
        if not options.binary:
            parser.error("--binary is required to exercise the CLI")
        cli = options.binary.resolve(strict=True)
        if not cli.is_file() or not os.access(cli, os.X_OK):
            parser.error("expected a regular executable CLI")
        sha = hashlib.sha256()
        with cli.open("rb") as source:
            for block in iter(lambda: source.read(1024 * 1024), b""):
                sha.update(block)
        for case in selected_cases(options.case):
            if not exercise(args, cli, sha.hexdigest(), case, options.stream_foreground):
                return 1
    return 0


if __name__ == "__main__":
    try:
        sys.exit(main())
    except (OSError, ValueError, subprocess.SubprocessError) as error:
        sys.exit(f"WorkDriver PTY proof failed: {error}")
