#!/usr/bin/env python3
"""Publish the compile test's local review inputs from root-selected assets.

The controller prepares the disposable directories, delegated cgroup and
digest-named bundles before invoking this helper. The child supplies public
Fleet identities only. This helper performs no networking or execution.
"""

import argparse
import json
import os
from pathlib import Path
import re
import stat


LIMIT = 16 * 1024
REGISTRATION = "fleet-compile-fixture"
WORK = "fleet-compile-fixture-work"
FLEET = "public-onion-fleet"
MIB = 1024 * 1024


def canonical(path):
    if not path.is_absolute() or path.resolve(strict=True) != path:
        raise ValueError(f"expected a canonical existing absolute path: {path}")
    return path


def protected_directory(path, uid, exact_mode=None):
    path = canonical(path)
    meta = path.stat()
    if not stat.S_ISDIR(meta.st_mode) or meta.st_uid != uid:
        raise ValueError(f"unexpected directory owner or kind: {path}")
    if exact_mode is not None and stat.S_IMODE(meta.st_mode) != exact_mode:
        raise ValueError(f"unexpected directory mode: {path}")
    if uid == 0:
        for directory in (path, *path.parents):
            entry = directory.stat()
            if entry.st_uid != 0 or entry.st_mode & 0o022:
                raise ValueError(f"unprotected root directory: {directory}")
    return path


def read_json(path, uid, mode):
    directory = os.open(path.parent, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
    try:
        fd = os.open(
            path.name,
            os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK | os.O_CLOEXEC,
            dir_fd=directory,
        )
        with os.fdopen(fd, "rb") as file:
            meta = os.fstat(file.fileno())
            if (
                not stat.S_ISREG(meta.st_mode)
                or meta.st_uid != uid
                or stat.S_IMODE(meta.st_mode) != mode
                or meta.st_nlink != 1
                or not 0 < meta.st_size <= LIMIT
            ):
                raise ValueError(f"unsafe fixture input: {path}")
            data = file.read(LIMIT + 1)
            after = os.fstat(file.fileno())
            if len(data) != meta.st_size or after.st_ctime_ns != meta.st_ctime_ns:
                raise ValueError(f"fixture input changed: {path}")
            return json.loads(data)
    finally:
        os.close(directory)


def exact_fields(obj, fields):
    if not isinstance(obj, dict) or set(obj) != set(fields.split()):
        raise ValueError("unexpected fixture fields")
    return obj


def fingerprint(pin):
    if (
        not isinstance(pin, list)
        or len(pin) != 32
        or not all(type(byte) is int and 0 <= byte <= 255 for byte in pin)
        or not any(pin)
    ):
        raise ValueError("invalid ephemeral node pin")


def validate_bootstrap(data, nonce):
    exact_fields(data, "version nonce fleet actor worker")
    if (
        type(data["version"]) is not int
        or data["version"] != 1
        or data["nonce"] != nonce
        or data["fleet"] != FLEET
    ):
        raise ValueError("wrong fixture version, nonce or Fleet")
    actor = exact_fields(data["actor"], "tenant user device node fingerprint issued_revision")
    if (
        actor["tenant"] != "fleet-tenant"
        or actor["user"] != "fixture-owner"
        or actor["device"] != "owner-device"
        or actor["node"] != "fleet-owner"
        or type(actor["issued_revision"]) is not int
        or actor["issued_revision"] != 1
    ):
        raise ValueError("wrong fixture Owner binding")
    worker = exact_fields(data["worker"], "node fingerprint onion")
    locator = worker["onion"]
    if (
        worker["node"] != "worker-one"
        or not isinstance(locator, str)
        or not re.fullmatch(r"[a-z2-7]{56}\.onion:[1-9][0-9]{0,4}", locator)
        or int(locator.rsplit(":", 1)[1]) > 65535
    ):
        raise ValueError("wrong original fixture Worker")
    fingerprint(actor["fingerprint"])
    fingerprint(worker["fingerprint"])
    if actor["fingerprint"] == worker["fingerprint"]:
        raise ValueError("fixture Owner and Worker must use independent keys")
    return actor, worker


def validate_digest(digest):
    if not isinstance(digest, str) or not re.fullmatch(r"[a-f0-9]{64}", digest):
        raise ValueError("expected an independently computed BLAKE3 pin")
    if digest == "0" * 64:
        raise ValueError("invalid empty BLAKE3 pin")


def validate_binary(pin):
    exact_fields(pin, "path digest")
    path = canonical(Path(pin["path"]))
    protected_directory(path.parent, 0)
    meta = path.stat()
    if not stat.S_ISREG(meta.st_mode) or meta.st_uid != 0 or meta.st_mode & 0o7022:
        raise ValueError(f"unprotected fixture platform input: {path}")
    validate_digest(pin["digest"])


def validate_assets(assets, bundle_store):
    exact_fields(assets, "source toolchain dependencies target platform bwrap trampoline")
    if assets["target"] != "x86_64-unknown-linux-gnu":
        raise ValueError("this fixture pins the native Linux x86_64 target")
    for role in ("source", "toolchain", "dependencies"):
        pin = assets[role]
        if pin is None and role == "dependencies":
            continue
        validate_digest(pin)
        entry = bundle_store.joinpath(f"{role}-{pin}").lstat()
        if not stat.S_ISREG(entry.st_mode) or entry.st_nlink != 1:
            raise ValueError("a pinned fixture bundle is missing or unsafe")
    if not isinstance(assets["platform"], list) or len(assets["platform"]) > 32:
        raise ValueError("unexpected platform pin set")
    for pin in assets["platform"] + [assets["bwrap"], assets["trampoline"]]:
        validate_binary(pin)
    if [pin["path"] for pin in assets["platform"]] != sorted(
        {pin["path"] for pin in assets["platform"]}
    ):
        raise ValueError("platform pins must be unique and sorted")


def toml(value):
    if type(value) is int:
        return str(value)
    if isinstance(value, str):
        return json.dumps(value, ensure_ascii=False)
    if isinstance(value, list):
        return "[" + ", ".join(toml(item) for item in value) + "]"
    if isinstance(value, dict):
        return "{ " + ", ".join(f"{key} = {toml(item)}" for key, item in value.items()) + " }"
    raise ValueError("unexpected registration value")


def publish(dir_fd, name, data):
    try:
        os.stat(name, dir_fd=dir_fd, follow_symlinks=False)
    except FileNotFoundError:
        pass
    else:
        raise FileExistsError(name)
    pending = f".{name}.new"
    fd = os.open(
        pending,
        os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW | os.O_CLOEXEC,
        0o600,
        dir_fd=dir_fd,
    )
    try:
        with os.fdopen(fd, "wb") as file:
            file.write(data.encode())
            file.flush()
            os.fchmod(file.fileno(), 0o444)
            os.fsync(file.fileno())
        os.rename(pending, name, src_dir_fd=dir_fd, dst_dir_fd=dir_fd)
    finally:
        try:
            os.unlink(pending, dir_fd=dir_fd)
        except FileNotFoundError:
            pass
    os.fsync(dir_fd)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("control", "outbox", "stage", "cgroup", "assets"):
        parser.add_argument(f"--{name}", type=Path, required=True)
    parser.add_argument("--uid", type=int, required=True)
    parser.add_argument("--nonce", required=True)
    args = parser.parse_args()
    if os.geteuid() != 0 or args.uid <= 0 or not re.fullmatch(r"[a-f0-9]{32}", args.nonce):
        raise ValueError("requires root and a disposable non-root UID with a fresh nonce")
    control = protected_directory(args.control, 0)
    outbox = protected_directory(args.outbox, args.uid, 0o700)
    stage = protected_directory(args.stage, args.uid, 0o700)
    cgroup = canonical(args.cgroup)
    if (
        len({control, outbox, stage}) != 3
        or cgroup == Path("/sys/fs/cgroup")
        or not cgroup.is_relative_to("/sys/fs/cgroup")
    ):
        raise ValueError("fixture roots must be distinct and cgroup delegated")
    protected_directory(outbox.parent, 0)
    protected_directory(stage.parent, 0)
    protected_directory(args.assets.parent, 0)
    assets = read_json(canonical(args.assets), 0, 0o444)
    paths = {}
    for name in ("jobs", "approvals", "artifacts", "plans", "exits", "bundles"):
        paths[name] = protected_directory(outbox / name, args.uid, 0o700)
    validate_assets(assets, paths["bundles"])
    actor, worker = validate_bootstrap(
        read_json(outbox / "bootstrap.json", args.uid, 0o600), args.nonce
    )
    config = {
        "version": 1,
        "local_owner_uid": args.uid,
        "actor": actor,
        "fleet": FLEET,
        "worker": worker,
        "worker_epoch": 1,
        "registration": REGISTRATION,
        "instance": "compile-fixture",
        "tenant": "fleet-tenant",
        "workspace": "compile-fixture-workspace",
        "work": WORK,
        "approval_session": "fleet-compile-fixture-session",
        "approval_request": "fleet-compile-fixture-approval",
        "approval_call": "fleet-compile-fixture-call",
        "policy": str(control / "policy.toml"),
        "bundle_store": str(paths["bundles"]),
        "binary": "fleet_compile_fixture",
        "jobs": str(paths["jobs"]),
        "approval_root": str(paths["approvals"]),
        "workspace_root": str(stage),
        "artifact_store": str(paths["artifacts"]),
        "plans": str(paths["plans"]),
        "exits": str(paths["exits"]),
        "cgroup": str(cgroup),
        "limits": {
            "source_bytes": 4 * MIB,
            "toolchain_bytes": 1024 * MIB,
            "dependency_bytes": 256 * MIB if assets["dependencies"] else 0,
            "files_per_bundle": 20000,
            "artifact_bytes": 128 * MIB,
            "workspace_bytes": 2048 * MIB,
            "workspace_inodes": 131072,
            "scratch_bytes": 128 * MIB,
            "memory_bytes": 2048 * MIB,
            "cpu_count": 2,
            "process_count": 128,
            "runtime_seconds": 900,
        },
        **{key: value for key, value in assets.items() if value is not None},
    }
    policy = """version = 1
revision = 1

[[nodes]]
node = "worker-one"
profiles = ["compile-hub"]
workloads = ["compile"]
"""
    control_fd = os.open(control, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
    try:
        publish(control_fd, "policy.toml", policy)
        publish(control_fd, "registration.toml", "".join(f"{key} = {toml(value)}\n" for key, value in config.items()))
        publish(control_fd, "ready", f"{args.nonce}\n")
    finally:
        os.close(control_fd)


if __name__ == "__main__":
    main()
