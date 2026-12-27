#!/usr/bin/env python3
"""Prepare and install the exact gateway-mobile Owner profile for Owner devices."""

import argparse
import fcntl
import grp
import hashlib
import io
import json
import os
import pwd
import re
import stat
import subprocess
import sys
import tempfile
import time
from contextlib import contextmanager
from pathlib import Path

from owner_profile_input import is_protected_file, open_input, open_protected_file


TENANT = "mobile"
NODE = "gateway-mobile"
PROFILE = "owner-root"
ROOT_HOME = Path("/root")
HOME = ROOT_HOME / ".harw"
DEFAULT_INPUT_ROOT = ROOT_HOME
REGISTRY = HOME / "profiles/default/session-host/remote/node-devices.conf"
PEERS = REGISTRY.with_name("node-peers.conf")
GATEWAY = ROOT_HOME / ".local/bin/harw"
SENTINEL = Path("/usr/local/libexec/harw-dod/harw-sentinel")
GATEWAY_DROPIN = ROOT_HOME / ".config/systemd/user/harw-gateway.service.d/zz-phone-owner-profile.conf"
SYSTEM_UNITS = Path("/etc/systemd/system")
CONFIG = Path("/etc/harw-owner-profile")
EXEC_STATE = Path("/var/lib/harw-owner-execution")
DOD_STATE = Path("/var/lib/harw-dod-watch")
SENTINEL_STATE = Path("/var/lib/harw-dod")
LEGACY_DOD = HOME / "dod/watch-v1"
# harw-runtime/src/dod_watch.rs refuses a legacy namespace that holds this mark.
HANDED_OVER = "handed-over.v1"
DOD_STATE_MAX = 32 * 1024 * 1024
DOD_SOCKET = Path("/run/harw-dod-owner/owner.sock")
DECISIONS = DOD_STATE / "decisions"
RELEASES = Path("/usr/local/lib/harw-owner-profile")
ROLLBACKS = HOME / "admin/owner-profile-rollbacks"
TEMPLATES = Path(__file__).resolve().parents[1] / "deploy/owner-profile"
CGROUPS = Path("/sys/fs/cgroup/system.slice/harw-owner-execution-cgroups.service")
UNITS = (
    "harw-owner-execution-cgroups.service", "harw-owner-terminal.service",
    "harw-owner-commands.service", "harw-dod-owner.service",
)
BINARIES = (
    "harw", "harw-sentinel", "harw-terminal-launcher",
    "harw-operator-command-launcher", "harw-job-exec", "harw-dod-owner",
)
ACTIVE_BINARIES = {GATEWAY: "harw", SENTINEL: "harw-sentinel"}
CONFIG_FILES = (
    "terminal-gateway.json", "terminal-grant.json", "terminal-launcher.json",
    "commands-gateway.json", "commands-grant.json", "commands-launcher.json",
    "dod-owner-client.json", "gateway.env",
)
STATE_DIRS = ("terminal-gateway", "terminal-launcher", "commands-gateway", "commands-launcher")
DESTINATIONS = (*[CONFIG / name for name in CONFIG_FILES],
                *[SYSTEM_UNITS / name for name in UNITS], GATEWAY, SENTINEL, GATEWAY_DROPIN)
POLICY_MAX_BYTES = 1024 * 1024
# The terminal broker enforces both bounds for each grant file.
GRANTS_MAX = 128
GRANT_POLICY_MAX_BYTES = 128 * 1024
# The gateway reads one four-field grant from each, for the same device.
DOD_GRANT_VARIABLES = ("HARW_DOD_MOBILE_READ_GRANT", "HARW_DOD_MOBILE_ANSWER_GRANT")
# The bounds the terminal broker enforces at startup (harw-terminal/README.md).
TERMINAL_LIMITS = {
    "lifetime_secs": (60, 8 * 60 * 60),
    "idle_secs": (60, 8 * 60 * 60),
    "detached_grace_secs": (60, 8 * 60 * 60),
    "sessions_per_device": (1, 8),
    "sessions_per_node": (1, 8),
    "output_buffer_bytes": (16 * 1024, 1024 * 1024),
}
# `harw device` and the session listener trim Rust's Unicode White_Space set.
RUST_WHITESPACE = "\t\n\v\f\r \x85\xa0\u1680\u2000\u2001\u2002\u2003\u2004\u2005\u2006\u2007\u2008\u2009\u200a\u2028\u2029\u202f\u205f\u3000"


class Refused(ValueError):
    pass


def json_bytes(value):
    return (json.dumps(value, indent=2, sort_keys=True) + "\n").encode()


def is_hex(value, size):
    return isinstance(value, str) and re.fullmatch(rf"[0-9a-f]{{{size}}}", value) is not None


def requested_devices(names):
    if not names:
        raise Refused("Name every Owner device with --device")
    devices = tuple(names)
    if len(devices) > GRANTS_MAX:
        raise Refused(f"Expected at most {GRANTS_MAX} --device names")
    for device in devices:
        # The charset the gateway accepts in a security-watch grant.
        if re.fullmatch(r"[A-Za-z0-9._:-]{1,256}", device) is None:
            raise Refused(f"Invalid --device name {device!r}")
    if len(set(devices)) != len(devices):
        raise Refused("Name each --device only once")
    return devices


def owner_pin(report, device):
    if not isinstance(report, dict):
        raise Refused("Owner identity refused: expected a device list report")
    devices = report.get("devices")
    rejected = report.get("rejected_lines")
    if not isinstance(devices, list) or not all(isinstance(row, dict) for row in devices):
        raise Refused("Owner identity refused: missing device list")
    if rejected != []:
        raise Refused("Owner identity refused: malformed registry rows or missing diagnostics")
    matches = [row for row in devices if device in (row.get("device"), row.get("node_id"))]
    if len(matches) != 1:
        raise Refused(f"Owner identity refused: device or node {device} is unknown or ambiguous")
    row = matches[0]
    if (row.get("device"), row.get("node_id"), row.get("tenant"), row.get("tier"),
            row.get("status")) != (device, device, TENANT, "owner", "active"):
        raise Refused(f"Owner identity refused: expected {device} as an exact active mobile Owner")
    pin = row.get("cloud_files_fingerprint")
    if not is_hex(pin, 64) or pin == "0" * 64:
        raise Refused("Owner identity refused: no complete vetted public-key fingerprint")
    if any(other is not row and other.get("cloud_files_fingerprint") == pin for other in devices):
        raise Refused("Owner identity refused: device key is also pinned to another device")
    return pin


def owner_pins(report, devices):
    return {device: owner_pin(report, device) for device in devices}


def protected_dir(path, uid=0, gid=None, mode=None):
    metadata = path.lstat()
    if (not stat.S_ISDIR(metadata.st_mode) or metadata.st_uid != uid
            or metadata.st_mode & 0o022 or (gid is not None and metadata.st_gid != gid)
            or (mode is not None and stat.S_IMODE(metadata.st_mode) != mode)):
        raise Refused(f"Unsafe directory {path}")
    return metadata


def protected_parents(path):
    if path.anchor != "/" or ".." in path.parts:
        raise Refused(f"Expected a canonical absolute path: {path}")
    for parent in reversed(path.parents):
        protected_dir(parent)


@contextmanager
def read_protected(path, mode=None, executable=False, input_root=None):
    source = open_protected_file(path) if input_root is None else open_input(input_root, path)
    with source as file:
        metadata = os.fstat(file.fileno())
        if (not is_protected_file(metadata)
                or (mode is not None and stat.S_IMODE(metadata.st_mode) != mode)
                or (executable and (not metadata.st_mode & 0o111 or metadata.st_mode & 0o6000))):
            raise Refused(f"Unsafe file {path}")
        yield file, metadata


def read_json(path, **requirements):
    with read_protected(path, **requirements) as (file, _):
        return json.load(file)


def fingerprint_stamp(metadata):
    return metadata.st_dev, metadata.st_ino, metadata.st_mtime_ns, metadata.st_ctime_ns


def check_peer_pins(raw, devices):
    """Apply the gateway's bounded UTF-8 pin-table admission before deriving a grant."""
    if len(raw) > POLICY_MAX_BYTES:
        raise Refused("Owner identity refused: peer pins exceed the gateway read limit")
    try:
        peer_text = raw.decode("utf-8")
    except UnicodeDecodeError as error:
        raise Refused("Owner identity refused: peer pins are not valid UTF-8") from error
    keys = {}
    for line in peer_text.split("\n"):
        line = line.strip(RUST_WHITESPACE)
        if not line or line.startswith("#"):
            continue
        node, _, key = line.partition("|")
        node = node.strip(RUST_WHITESPACE)
        key = key.strip(RUST_WHITESPACE)
        if not node or node in keys or re.fullmatch(r"[0-9a-fA-F]{3904}", key) is None:
            raise Refused("Owner identity refused: malformed or ambiguous peer pins")
        keys[node] = key.lower()
    for device in devices:
        if device not in keys:
            raise Refused(f"Owner identity refused: expected exactly one ML-DSA-65 pin for {device}")
        if any(node != device and key == keys[device] for node, key in keys.items()):
            raise Refused("Owner identity refused: device key is also pinned to another peer node")


def live_pins(devices):
    with (read_protected(GATEWAY, executable=True),
          read_protected(REGISTRY) as (_, registry),
          read_protected(PEERS) as (peers, peer_file)):
        if registry.st_size > POLICY_MAX_BYTES:
            raise Refused("Owner identity refused: registry exceeds the gateway read limit")
        check_peer_pins(peers.read(POLICY_MAX_BYTES + 1), devices)
        report = subprocess.run(
            [str(GATEWAY), "--home", str(HOME), "--profile", "default", "device", "list", "--json"],
            env={"HOME": str(ROOT_HOME), "PATH": "/usr/bin:/bin"}, cwd=HOME,
            capture_output=True, check=True, timeout=30,
        )
        if (fingerprint_stamp(REGISTRY.lstat()) != fingerprint_stamp(registry)
                or fingerprint_stamp(PEERS.lstat()) != fingerprint_stamp(peer_file)):
            raise Refused("Owner identity refused: registry or pin changed during preflight")
    document = json.loads(report.stdout)
    if not isinstance(document, dict) or document.get("registry") != str(REGISTRY):
        raise Refused("Owner identity refused: trusted CLI reported a different registry")
    return owner_pins(document, devices)


def hash_stream(source, target=None):
    digest = hashlib.sha256()
    for block in iter(lambda: source.read(1024 * 1024), b""):
        digest.update(block)
        if target is not None:
            target.write(block)
    return digest.hexdigest()


def file_hash(path, **requirements):
    with read_protected(path, **requirements) as (file, _):
        return hash_stream(file)


def verified_release(path, input_root):
    manifest = read_json(path, input_root=input_root)
    if (not isinstance(manifest, dict) or not {"source_revision", "sha256"} <= manifest.keys()
            or manifest.keys() - {"source_revision", "sentinel_source_revision", "sha256"}):
        raise Refused("Expected a provenance manifest with source_revision and sha256")
    revision = manifest["source_revision"]
    hashes = manifest["sha256"]
    if (not is_hex(revision, 40) or not is_hex(manifest.get("sentinel_source_revision", revision), 40)
            or not isinstance(hashes, dict) or set(hashes) != set(BINARIES)
            or any(not is_hex(digest, 64) for digest in hashes.values())):
        raise Refused("Invalid source revision or incomplete binary digest set")
    for name in BINARIES:
        if file_hash(path.parent / name, mode=0o555, executable=True, input_root=input_root) != hashes[name]:
            raise Refused(f"SHA-256 mismatch for {name}")
    release_id = revision[:12] + "-" + hashlib.sha256(json_bytes(manifest)).hexdigest()[:16]
    return manifest, RELEASES / release_id


def setup_dir(path, mode, uid=0, gid=0):
    protected_parents(path)
    try:
        path.mkdir(mode=mode)
    except FileExistsError:
        pass
    else:
        os.chown(path, uid, gid)
        path.chmod(mode)
        sync_directory(path.parent)
    return protected_dir(path, uid=uid, gid=gid, mode=mode)


def sync_directory(path):
    fd = os.open(path, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
    try:
        os.fsync(fd)
    finally:
        os.close(fd)


def atomic_copy(source, path, mode, gid=0, expected=None):
    fd, temporary = tempfile.mkstemp(prefix=".owner-profile-", dir=path.parent)
    try:
        with os.fdopen(fd, "wb") as target:
            digest = hash_stream(source, target)
            if expected is not None and digest != expected:
                raise Refused(f"Input digest changed for {path.name}")
            os.fchown(target.fileno(), 0, gid)
            os.fchmod(target.fileno(), mode)
            target.flush()
            os.fsync(target.fileno())
        os.replace(temporary, path)
        sync_directory(path.parent)
        return digest
    finally:
        Path(temporary).unlink(missing_ok=True)


def atomic_bytes(data, path, mode=0o600):
    return atomic_copy(io.BytesIO(data), path, mode)


def file_snapshot(path, executable=False):
    with read_protected(path, executable=executable) as (file, metadata):
        return {"mode": stat.S_IMODE(metadata.st_mode), "gid": metadata.st_gid,
                "sha256": hash_stream(file)}


def executable_plan(manifest):
    plan = {}
    for path, name in ACTIVE_BINARIES.items():
        previous = file_snapshot(path, executable=True)
        digest = manifest["sha256"][name]
        replace = previous["sha256"] != digest
        after = {"mode": 0o555, "gid": 0, "sha256": digest} if replace else previous
        plan[path] = (name, after, replace)
    return plan


def copy_binary(source, path, expected, **requirements):
    with read_protected(source, mode=0o555, executable=True, **requirements) as (file, _):
        atomic_copy(file, path, 0o555, expected=expected)


def stage_release(directory, release, manifest, input_root):
    setup_dir(RELEASES, 0o755)
    setup_dir(release, 0o755)
    for name, digest in manifest["sha256"].items():
        try:
            installed = file_hash(release / name, mode=0o555, executable=True)
        except FileNotFoundError:
            copy_binary(directory / name, release / name, digest, input_root=input_root)
        else:
            if installed != digest:
                raise Refused(f"Release path has unexpected binary contents: {name}")
    provenance = release / "provenance.json"
    try:
        existing = read_json(provenance)
    except FileNotFoundError:
        atomic_bytes(json_bytes(manifest), provenance, 0o444)
    else:
        if existing != manifest:
            raise Refused("Release path has different provenance")


def dod_account():
    owner = pwd.getpwnam("harw-dod-owner")
    owner_group = grp.getgrnam("harw-dod-owner")
    readers = grp.getgrnam("harw-dod-readers")
    sentinel_account = pwd.getpwnam("harw-sentinel")
    aliases = [account for account in pwd.getpwall() if account.pw_name != owner.pw_name
               and (account.pw_uid == owner.pw_uid or account.pw_gid == owner_group.gr_gid)]
    if (owner.pw_uid in (0, sentinel_account.pw_uid)
            or owner_group.gr_gid in (0, sentinel_account.pw_gid, readers.gr_gid)
            or owner.pw_gid != owner_group.gr_gid or owner.pw_shell != "/usr/sbin/nologin"
            or aliases or set(owner_group.gr_mem) - {owner.pw_name}
            or set(os.getgrouplist(owner.pw_name, owner.pw_gid)) != {owner.pw_gid, readers.gr_gid}):
        raise Refused("The DoD owner must be a dedicated nonroot export-reader account")
    return owner


def check_sentinel_layout():
    with read_protected(SENTINEL, executable=True):
        sentinel_account = pwd.getpwnam("harw-sentinel")
    readers = grp.getgrnam("harw-dod-readers")
    if sentinel_account.pw_uid == 0 or readers.gr_gid == 0:
        raise Refused("Sentinel exports require dedicated nonroot ownership")
    protected_parents(SENTINEL_STATE)
    protected_dir(SENTINEL_STATE, sentinel_account.pw_uid, readers.gr_gid, 0o710)
    export = SENTINEL_STATE / "export"
    protected_dir(export, sentinel_account.pw_uid, readers.gr_gid, 0o2750)
    for path in (export / "findings.jsonl", export / "health.json"):
        try:
            metadata = path.lstat()
        except FileNotFoundError:
            continue
        if (not stat.S_ISREG(metadata.st_mode) or metadata.st_uid != sentinel_account.pw_uid
                or metadata.st_gid != readers.gr_gid or stat.S_IMODE(metadata.st_mode) != 0o640
                or metadata.st_nlink != 1):
            raise Refused(f"Unsafe Sentinel export {path}")


def setup_state(owner):
    setup_dir(CONFIG, 0o700)
    setup_dir(EXEC_STATE, 0o700)
    directory_ids = {}
    for name in STATE_DIRS:
        metadata = setup_dir(EXEC_STATE / name, 0o700)
        directory_ids[name] = {"device": metadata.st_dev, "inode": metadata.st_ino}
    setup_dir(DOD_STATE, 0o755)
    setup_dir(DOD_STATE / "owner", 0o700, owner.pw_uid, owner.pw_gid)
    setup_dir(DECISIONS, 0o2750, gid=owner.pw_gid)
    lock = DECISIONS / "lock"
    try:
        with lock.open("xb") as file:
            os.fchown(file.fileno(), 0, owner.pw_gid)
            os.fchmod(file.fileno(), 0o640)
            os.fsync(file.fileno())
        sync_directory(DECISIONS)
    except FileExistsError:
        pass
    with read_protected(lock, mode=0o640) as (_, metadata):
        if metadata.st_gid != owner.pw_gid:
            raise Refused("Unexpected DoD decision lock group")
    return directory_ids


def owner_terminal_shell():
    for name, startup_flags, probe_flags in (
        ("zsh", [], ["-f"]),
        ("bash", ["--noprofile", "--norc"], ["--noprofile", "--norc"]),
    ):
        try:
            executable = Path("/bin", name).resolve(strict=True)
        except FileNotFoundError:
            continue
        # The launcher requires a canonical, protected executable path.
        with read_protected(executable, executable=True):
            return {
                "program": str(executable),
                "args": [*startup_flags, "-i"],
                "probe_args": [*probe_flags, "-c", 'test "${UID}:${PWD}" = 0:/root'],
            }
    raise Refused("The Owner terminal requires /bin/zsh or /bin/bash")


def terminal_limits(options):
    """Keep the installed terminal limits unless this run changes them."""
    try:
        installed = read_json(CONFIG / "terminal-gateway.json")
    except FileNotFoundError:
        installed = {}
    limits = installed.get("limits", {}) if isinstance(installed, dict) else None
    if not isinstance(limits, dict):
        raise Refused("The installed terminal configuration has no valid limits object")
    # The broker reads null as a missing field.
    limits = {name: value for name, value in limits.items() if value is not None}
    for option in options:
        name, _, value = option.partition("=")
        if name not in TERMINAL_LIMITS or re.fullmatch(r"[0-9]{1,10}|default", value) is None:
            raise Refused(f"Expected --terminal-limit NAME=VALUE with NAME from {', '.join(TERMINAL_LIMITS)}")
        if value == "default":
            limits.pop(name, None)
        else:
            limits[name] = int(value)
    for name, value in limits.items():
        if name not in TERMINAL_LIMITS:
            raise Refused(f"Unknown terminal limit {name} in the installed configuration")
        low, high = TERMINAL_LIMITS[name]
        if type(value) is not int or not low <= value <= high:
            raise Refused(f"Terminal limit {name} must be between {low} and {high}")
    return limits


def installed_dod_device():
    """Return the device the installed environment file grants the security watch."""
    path = CONFIG / "gateway.env"
    try:
        with read_protected(path) as (file, _):
            text = file.read().decode("utf-8")
    except FileNotFoundError:
        return None
    except UnicodeDecodeError as error:
        raise Refused(f"Installed {path} is not valid UTF-8") from error
    found = {}
    for line in text.split("\n"):
        line = line.strip()
        if not line or line[0] in "#;":
            continue
        name, _, value = line.partition("=")
        name = name.strip()
        if name not in DOD_GRANT_VARIABLES:
            continue
        if name in found:
            raise Refused(f"Installed {path} sets {name} more than once")
        value = value.strip()
        if len(value) > 1 and value[0] == value[-1] and value[0] in "\"'":
            value = value[1:-1]
        fields = value.split()
        if len(fields) != 4:
            raise Refused(f"Installed {path} has a malformed {name}")
        found[name] = fields[1]
    if len(set(found.values())) > 1:
        raise Refused(f"Installed {path} grants the security watch to different devices")
    return next(iter(found.values()), None)


def installed_grants():
    """Map each device in the installed files to its grants, expired ones included."""
    granted = {}
    for name in ("terminal", "commands"):
        path = CONFIG / f"{name}-grant.json"
        try:
            policy = read_json(path)
        except FileNotFoundError:
            continue
        grants = policy.get("grants") if isinstance(policy, dict) else None
        if not isinstance(grants, list):
            raise Refused(f"Installed {path} has no valid grant list")
        for grant in grants:
            identity = grant.get("identity") if isinstance(grant, dict) else None
            device = identity.get("device") if isinstance(identity, dict) else None
            if not isinstance(device, str) or not device:
                raise Refused(f"Installed {path} has a grant without a valid device")
            granted.setdefault(device, set()).add(name)
    device = installed_dod_device()
    if device is not None:
        granted.setdefault(device, set()).add("dod_watch")
    return granted


def device_plan(devices, confirmed):
    """Compare the requested devices with the installed grants."""
    installed = installed_grants()
    # Request order never moves the watch away from a device that stays.
    dod_device = next((device for device in devices if "dod_watch" in installed.get(device, ())),
                      devices[0])
    removed = sorted(installed.keys() - set(devices))
    for device in confirmed:
        if device not in removed:
            raise Refused(f"--confirm-remove {device!r} names no device this change would remove")
    plan = {"dod_watch": dod_device, "stay": [], "added": [],
            "would_be_removed": [{"device": device, "installed_grants": sorted(installed[device]),
                                  "confirmed": device in confirmed} for device in removed],
            "without_dod_watch": [device for device in devices if device != dod_device]}
    for device in devices:
        planned = ["commands", "dod_watch", "terminal"] if device == dod_device else ["commands", "terminal"]
        plan["stay" if device in installed else "added"].append({
            "device": device, "installed_grants": sorted(installed.get(device, ())),
            "planned_grants": planned})
    return plan


def require_confirmed_removals(plan):
    missing = [row["device"] for row in plan["would_be_removed"] if not row["confirmed"]]
    if missing:
        raise Refused(f"This apply would remove granted devices: {', '.join(missing)}. Keep each one "
                      "with --device or name it with --confirm-remove")


def deployment_files(pins, dod_device, revision, expires, release, directory_ids, owner_uid,
                     limits=None):
    scope = {"execution_scope": "owner_host"}
    grants = [{"identity": {"tenant": TENANT, "device": device, "peer_node": device, "node": NODE,
                            "key_fingerprint": list(bytes.fromhex(pin))},
               "profile": PROFILE, "expires_unix_secs": expires} for device, pin in pins.items()]
    command = {"id": PROFILE, "account": "root", "cwd": str(ROOT_HOME), "argv": ["/usr/bin/id"]}
    files = {}
    for name, capability in (("terminal", "terminal"), ("commands", "operator_command")):
        grant_path = CONFIG / f"{name}-grant.json"
        socket = f"/run/harw-owner-{name}/launcher.sock"
        launcher = {"uid": 0, "gateway_uid": 0, "socket": socket,
                    "cgroup_root": str(CGROUPS / name), "trampoline": str(release / "harw-job-exec")}
        if name == "terminal":
            launcher.update(account="root", **owner_terminal_shell())
            profile = {"id": PROFILE, "account": "root"}
        else:
            launcher["profile"] = command
            profile = {"info": command}
        gateway = {"node": NODE, "grant_file": str(grant_path),
                   "profiles": [{**profile, "launcher_uid": 0, "socket": socket}]}
        if name == "terminal" and limits:
            gateway["limits"] = limits
        for side, config in (("gateway", gateway), ("launcher", launcher)):
            state = f"{name}-{side}"
            config.update(scope, state_dir=str(EXEC_STATE / state),
                          state_dir_identity=directory_ids[state])
            files[CONFIG / f"{state}.json"] = (json_bytes(config), 0o600)
        policy = json_bytes({**scope, "capability": capability, "revision": revision, "grants": grants})
        if len(policy) > GRANT_POLICY_MAX_BYTES:
            raise Refused(f"Too many devices: {grant_path} would exceed the gateway read limit")
        files[grant_path] = (policy, 0o600)

    client = {"socket": str(DOD_SOCKET), "owner_uid": owner_uid, "decision_dir": str(DECISIONS)}
    files[CONFIG / "dod-owner-client.json"] = (json_bytes(client), 0o600)
    dod_grant = f"{TENANT} {dod_device} {dod_device} {pins[dod_device]}"
    files[CONFIG / "gateway.env"] = (f"""HARW_ONION_TERMINAL_CONFIG={CONFIG}/terminal-gateway.json
HARW_ONION_OPERATOR_COMMAND_CONFIG={CONFIG}/commands-gateway.json
HARW_DOD_OWNER_CONFIG={CONFIG}/dod-owner-client.json
HARW_DOD_MOBILE_READ_GRANT=\"{dod_grant}\"
HARW_DOD_MOBILE_ANSWER_GRANT=\"{dod_grant}\"
""".encode(), 0o600)
    for unit in UNITS:
        data = (TEMPLATES / unit).read_text().replace("@RELEASE@", str(release))
        files[SYSTEM_UNITS / unit] = (data.encode(), 0o644)
    files[GATEWAY_DROPIN] = (f"[Service]\nEnvironmentFile={CONFIG}/gateway.env\n".encode(), 0o600)
    return files


@contextmanager
def deploy_lock():
    path = ROLLBACKS.parent / "owner-profile.lock"
    protected_parents(path)
    fd = os.open(path, os.O_RDWR | os.O_CREAT | os.O_NOFOLLOW | os.O_NONBLOCK, 0o600)
    with os.fdopen(fd, "rb") as file:
        metadata = os.fstat(file.fileno())
        if (not stat.S_ISREG(metadata.st_mode) or metadata.st_uid != 0 or metadata.st_nlink != 1
                or stat.S_IMODE(metadata.st_mode) != 0o600):
            raise Refused("Unsafe deployment lock")
        fcntl.flock(file, fcntl.LOCK_EX | fcntl.LOCK_NB)
        yield


@contextmanager
def legacy_dod_state():
    """Hold the legacy DoD owner's lock and yield its exact checkpoint bytes."""
    try:
        protected_parents(LEGACY_DOD)
        protected_dir(LEGACY_DOD, mode=0o700)
    except FileNotFoundError as error:
        raise Refused("No legacy DoD state to hand over") from error
    lock = LEGACY_DOD / "owner.lock"
    with read_protected(lock, mode=0o600) as (file, _):
        try:
            # The same flock as File::try_lock in the gateway.
            fcntl.flock(file, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError as error:
            raise Refused("Stop the gateway first: the legacy DoD owner is still active") from error
        if not os.path.samestat(os.fstat(file.fileno()), lock.lstat()):
            raise Refused("The legacy DoD owner lock was replaced")
        if os.path.lexists(LEGACY_DOD / HANDED_OVER):
            raise Refused("The legacy DoD state was already handed over")
        if os.path.lexists(LEGACY_DOD / "answer-prepare.v1"):
            raise Refused("A legacy DoD answer is still staged")
        with read_protected(LEGACY_DOD / "state.v1", mode=0o600) as (source, _):
            state = source.read(DOD_STATE_MAX + 1)
        if len(state) > DOD_STATE_MAX:
            raise Refused("The legacy DoD state exceeds the owner's size limit")
        yield state


def run_dod_handoff(binary, owner, state, confirm):
    """Let the installed owner binary judge the checkpoint as its own account."""
    command = [str(binary), "handoff"]
    if confirm:
        if not is_hex(confirm, 64):
            raise Refused("Expected --confirm-digest as 64 lowercase hex digits")
        # Written anew from its number, so no given text can become an option.
        command += ["--confirm", f"{int(confirm, 16):064x}"]
    try:
        result = subprocess.run(
            command,
            input=state, user=owner.pw_uid, group=owner.pw_gid,
            extra_groups=[grp.getgrnam("harw-dod-readers").gr_gid],
            env={"PATH": "/usr/bin:/bin"}, cwd="/", capture_output=True, timeout=120, check=False,
        )
    except subprocess.TimeoutExpired as error:
        raise Refused("DoD handoff outcome unknown; run the same command again") from error
    if result.returncode != 0:
        reason = result.stderr[:512].decode("utf-8", "replace").strip()
        raise Refused(f"DoD handoff refused: {reason or 'no reason reported'}")
    try:
        report = json.loads(result.stdout)
    except ValueError as error:
        raise Refused("DoD handoff returned no valid report; run the same command again") from error
    accepted = ("published" if confirm else "preview", "already-published")
    if (not isinstance(report, dict) or not is_hex(report.get("digest"), 64)
            or report.get("state") not in accepted
            or (confirm and report["digest"] != confirm)):
        raise Refused("DoD handoff returned an unexpected report; run the same command again")
    return report


def hand_over_dod(manifest, release, confirm):
    """Preview the handoff of the legacy DoD state, or publish the confirmed one."""
    check_sentinel_layout()
    owner = dod_account()
    protected_dir(DOD_STATE)
    protected_dir(DOD_STATE / "owner", owner.pw_uid, owner.pw_gid, 0o700)
    binary = release / "harw-dod-owner"
    try:
        installed = file_hash(binary, mode=0o555, executable=True)
    except FileNotFoundError:
        installed = None
    if installed != manifest["sha256"]["harw-dod-owner"]:
        raise Refused("Apply this release before the DoD handoff")
    with deploy_lock(), legacy_dod_state() as state:
        report = run_dod_handoff(binary, owner, state, confirm)
        if confirm:
            # Published first, marked second. After a crash in between, the same
            # command finds the published state and only writes the mark.
            mark = {"format": 1, "handoff_digest": confirm,
                    "state_sha256": hashlib.sha256(state).hexdigest()}
            atomic_bytes(json_bytes(mark), LEGACY_DOD / HANDED_OVER)
    print(json_bytes(report).decode(), end="")
    if confirm:
        print("DoD state handed over. The legacy source is marked and its state is unchanged.")
    else:
        print(f"Nothing was handed over. To continue, rerun with --confirm-digest {report['digest']}")


def save_rollback(changes, provenance):
    setup_dir(ROLLBACKS, 0o700)
    directory = Path(tempfile.mkdtemp(prefix="deployment-", dir=ROLLBACKS))
    entries = []
    for slot, (path, after) in enumerate(changes.items()):
        before = None
        try:
            with read_protected(path) as (file, metadata):
                digest = atomic_copy(file, directory / str(slot), 0o600)
                before = {"mode": stat.S_IMODE(metadata.st_mode), "gid": metadata.st_gid,
                          "sha256": digest}
        except FileNotFoundError:
            protected_parents(path)
        entries.append({"path": str(path), "after": after, "before": before})
    receipt = directory / "receipt.json"
    atomic_bytes(json_bytes({"files": entries, "provenance": provenance}), receipt)
    sync_directory(ROLLBACKS)
    return receipt


def prepare_rollback_entry(path, row, backup):
    """Verify one rollback target and its protected backup before mutating either."""
    try:
        current = file_snapshot(path)
    except FileNotFoundError:
        current = None
    before = row["before"]
    if current == before:
        return None
    if current != row["after"]:
        raise Refused(f"Refusing to overwrite an independent change to {path}")
    if before and file_hash(backup, mode=0o600) != before["sha256"]:
        raise Refused(f"Rollback backup digest mismatch for {path}")
    return path, before, backup


def rollback(receipt):
    if receipt.parent.parent != ROLLBACKS or receipt.name != "receipt.json":
        raise Refused("Expected a rollback receipt from this installation")
    rows = read_json(receipt)["files"]
    paths = [Path(row["path"]) for row in rows]
    if set(paths) != set(DESTINATIONS) or len(paths) != len(DESTINATIONS):
        raise Refused("Unexpected rollback destinations")
    pending = []
    for slot, (path, row) in enumerate(zip(paths, rows)):
        entry = prepare_rollback_entry(path, row, receipt.parent / str(slot))
        if entry is not None:
            pending.append(entry)
    for path, before, backup in reversed(pending):
        if before:
            with read_protected(backup, mode=0o600) as (file, _):
                atomic_copy(file, path, before["mode"], before["gid"], before["sha256"])
        else:
            path.unlink()
            sync_directory(path.parent)


def ensure_grant_revision(revision):
    for name in ("terminal", "commands"):
        path = CONFIG / f"{name}-grant.json"
        try:
            previous = read_json(path)
        except FileNotFoundError:
            continue
        if revision <= previous["revision"]:
            raise Refused(f"Grant revision must increase for {path}")


def install(args, devices, pins, manifest, release):
    with deploy_lock():
        if live_pins(devices) != pins or args.expires <= int(time.time()):
            raise Refused("Owner identity or grant expiry changed during preflight")
        ensure_grant_revision(args.revision)
        plan = device_plan(devices, args.confirm_remove)
        require_confirmed_removals(plan)
        limits = terminal_limits(args.terminal_limit)
        owner = dod_account()
        executables = executable_plan(manifest)
        stage_release(args.manifest.parent, release, manifest, args.input_root)
        ids = setup_state(owner)
        files = deployment_files(pins, plan["dod_watch"], args.revision, args.expires, release, ids,
                                 owner.pw_uid, limits)
        changes = {path: {"mode": mode, "gid": 0, "sha256": hashlib.sha256(data).hexdigest()}
                   for path, (data, mode) in files.items()}
        changes.update({path: after for path, (_, after, _) in executables.items()})
        provenance = {**manifest, "device_key_fingerprints": pins,
                      "grant_revision": args.revision, "grant_expiry": args.expires}
        if len(devices) == 1:
            provenance["device_key_fingerprint"] = pins[devices[0]]
        receipt = save_rollback(changes, provenance)
        print(f"Rollback receipt: {receipt}", flush=True)
        try:
            if live_pins(devices) != pins or args.expires <= int(time.time()):
                raise Refused("Owner identity or grant expiry changed before publication")
            for path, (data, mode) in files.items():
                if path != GATEWAY_DROPIN:
                    atomic_bytes(data, path, mode)
            for path, (name, after, replace) in executables.items():
                if replace:
                    copy_binary(release / name, path, after["sha256"])
            data, mode = files[GATEWAY_DROPIN]
            atomic_bytes(data, GATEWAY_DROPIN, mode)
        except (OSError, ValueError, subprocess.SubprocessError):
            rollback(receipt)
            raise
        if plan["without_dod_watch"]:
            print("The gateway accepts one security-watch device. Installed without that grant: "
                  + ", ".join(plan["without_dod_watch"]))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    actions = parser.add_mutually_exclusive_group()
    actions.add_argument("--prepare", action="store_true", help="read-only preflight (default)")
    actions.add_argument("--apply", action="store_true", help="install files without restarting services")
    actions.add_argument("--rollback", type=Path, metavar="RECEIPT", help="restore files from a deployment receipt")
    actions.add_argument("--check-identity", action="store_true", help="inspect a device list report from stdin")
    actions.add_argument("--dod-handoff", action="store_true",
                         help="hand the legacy DoD state to the installed owner; stop the gateway and "
                              "harw-dod-owner.service first; previews unless --confirm-digest is given")
    parser.add_argument("--manifest", type=Path, help="absolute path to the recorded release digest manifest")
    parser.add_argument("--input-root", type=Path, default=DEFAULT_INPUT_ROOT,
                        help="absolute protected directory containing the manifest and binaries (default: /root)")
    parser.add_argument("--device", action="append", metavar="DEVICE",
                        help="Owner device to grant; repeat for each device "
                             "(required for --prepare, --apply and --check-identity)")
    parser.add_argument("--confirm-remove", action="append", default=[], metavar="DEVICE",
                        help="name one already granted device that this apply may remove (repeatable)")
    parser.add_argument("--revision", type=int, help="positive, increasing grant publication revision")
    parser.add_argument("--expires", type=int, help="grant expiration as UTC Unix seconds")
    parser.add_argument("--terminal-limit", action="append", default=[], metavar="NAME=VALUE",
                        help="set one terminal limit, or NAME=default to remove it (repeatable)")
    parser.add_argument("--confirm-digest", metavar="DIGEST",
                        help="publish the DoD handoff whose preview reported this digest")
    args = parser.parse_args()
    try:
        if args.confirm_digest is not None and not args.dod_handoff:
            raise Refused("--confirm-digest requires --dod-handoff")
        if args.device is not None and (args.rollback or args.dod_handoff):
            raise Refused("--device does not apply to --rollback or --dod-handoff")
        if args.confirm_remove and (args.rollback or args.dod_handoff or args.check_identity):
            raise Refused("--confirm-remove requires --prepare or --apply")
        if args.check_identity:
            devices = requested_devices(args.device)
            print("\n".join(owner_pins(json.load(sys.stdin), devices).values()))
            return 0
        if os.getuid() != 0 or os.geteuid() != 0:
            raise Refused("Live provisioning requires root")
        os.umask(0o077)
        if args.rollback:
            with deploy_lock():
                rollback(args.rollback)
            print("Deployment files restored. Reload the affected service managers before restart.")
            return 0
        if args.dod_handoff:
            if args.manifest is None:
                raise Refused("Supply --manifest for the DoD handoff")
            if args.confirm_digest is not None and not is_hex(args.confirm_digest, 64):
                raise Refused("Expected --confirm-digest as 64 lowercase hex digits")
            manifest, release = verified_release(args.manifest, args.input_root)
            hand_over_dod(manifest, release, args.confirm_digest)
            return 0
        if (args.manifest is None or args.revision is None or not 0 < args.revision < 2**64
                or args.expires is None or not int(time.time()) < args.expires < 2**64):
            raise Refused("Supply --manifest, a positive --revision and future --expires")
        devices = requested_devices(args.device)
        manifest, release = verified_release(args.manifest, args.input_root)
        pins = live_pins(devices)
        check_sentinel_layout()
        plan = device_plan(devices, args.confirm_remove)
        ensure_grant_revision(args.revision)
        # Built for an apply too, so an oversized grant policy is refused before any change.
        files = deployment_files(pins, plan["dod_watch"], args.revision, args.expires, release,
                                 dict.fromkeys(STATE_DIRS), None, terminal_limits(args.terminal_limit))
        if args.apply:
            install(args, devices, pins, manifest, release)
        else:
            executables = executable_plan(manifest)
            preview = {"owner_devices": plan, "key_fingerprints": pins, "tenant": TENANT,
                       "target": NODE, "revision": args.revision, "expires": args.expires,
                       "release": str(release), "provenance": manifest,
                       "replace_executables": [str(path) for path, (_, _, replace) in executables.items()
                                               if replace],
                       "files": {str(path): {"mode": oct(mode), "contents": data.decode()}
                                 for path, (data, mode) in files.items()}}
            if len(devices) == 1:
                preview.update(device=devices[0], peer_node=devices[0],
                               key_fingerprint=pins[devices[0]])
            print(json_bytes(preview).decode(), end="")
        return 0
    except (OSError, ValueError, KeyError, subprocess.SubprocessError) as error:
        print(f"Provisioning refused: {error}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
