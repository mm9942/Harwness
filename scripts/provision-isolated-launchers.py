#!/usr/bin/env python3
"""Preview, install, enable, revoke and roll back the isolated Terminal and Commands launchers.

The Owner profile is separate. Nothing here reads or changes its files or units.
"""

import argparse
import errno
import fcntl
import grp
import hashlib
import importlib.util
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
import unicodedata
from contextlib import ExitStack, contextmanager
from pathlib import Path
from typing import NamedTuple


def load_shared():
    """The protected-file helpers of the Owner profile script, unchanged."""
    path = Path(__file__).with_name("provision-owner-profile.py")
    spec = importlib.util.spec_from_file_location("provision_owner_profile", path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


shared = load_shared()
Refused = shared.Refused

NAMES = ("terminal", "commands")
CAPABILITIES = {"terminal": "terminal", "commands": "operator_command"}
DEFAULT_INPUT_ROOT = Path("/root")
TEMPLATES = Path(__file__).resolve().parents[1] / "deploy/isolated-launchers"
CONFIG = Path("/etc/harw-isolated-launchers")
STATE = Path("/var/lib/harw-isolated-launchers")
RELEASES = Path("/usr/local/lib/harw-isolated-launchers")
ROLLBACKS = STATE / "rollbacks"
WORKSPACES = Path("/srv/harw-isolated")
RUNTIME = Path("/run")
CGROUPS = Path("/sys/fs/cgroup/harw.slice/harw-isolated.slice")
SYSTEM_UNITS = Path("/etc/systemd/system")
SYSUSERS = "harw-isolated-launchers.sysusers.conf"
TMPFILES = "harw-isolated-launchers.tmpfiles.conf"
TRAMPOLINE = "harw-job-exec"
BINARIES = ("harw-terminal-launcher", "harw-operator-command-launcher", TRAMPOLINE)
CONFIG_FILES = tuple(f"{name}-{side}.json" for name in NAMES for side in ("launcher", "gateway"))
UNITS = tuple(f"harw-isolated-{name}{part}.service" for name in NAMES for part in ("-cgroup", ""))
SNIPPETS = {
    Path("/etc/sysusers.d/harw-isolated-launchers.conf"): SYSUSERS,
    Path("/etc/tmpfiles.d/harw-isolated-launchers.conf"): TMPFILES,
}
# Grant files and enable markers are not deployment files: a rollback must
# never bring back an old grant.
DESTINATIONS = (*[CONFIG / name for name in CONFIG_FILES],
                *[SYSTEM_UNITS / name for name in UNITS], *SNIPPETS)
# The only installed file that enabling changes afterwards.
PINNED = CONFIG / "commands-gateway.json"
ENVIRONMENT = {"PATH": "/usr/bin:/bin"}
LAUNCHER_CONFIG_MAX = 8192
RECORD_MAX = 8192
GRANTS_MAX = 128 * 1024
CUSTODY_LINE = "operator command launcher custody "
START_SECONDS = 20
LEASE_SECONDS = 15
KILL_SECONDS = 5
LOCK_SECONDS = 60
POLL_SECONDS = 0.25


class Plan(NamedTuple):
    """Everything that preview and install derive from the command line."""
    gateway: pwd.struct_passwd
    accounts: dict
    node: str
    argv: list
    shell: str
    limits: dict
    manifest: dict
    release: Path


def account_name(name):
    return f"harw-isolated-{name}"


def unit_name(name):
    return f"harw-isolated-{name}.service"


def marker_path(name):
    return CONFIG / f"{name}.enable"


def grant_path(name):
    return CONFIG / f"{name}-grants.json"


def run(*command, timeout):
    try:
        result = subprocess.run(command, env=ENVIRONMENT, cwd="/", stdin=subprocess.DEVNULL,
                                capture_output=True, timeout=timeout, check=False)
    except subprocess.TimeoutExpired as error:
        raise Refused(f"{' '.join(command[:2])} did not finish within {timeout} seconds") from error
    if result.returncode != 0:
        reason = result.stderr[:512].decode("utf-8", "replace").strip()
        raise Refused(f"{' '.join(command[:2])} failed: {reason or 'no reason reported'}")
    return result.stdout.decode("utf-8", "replace")


def unit_property(name, *properties):
    output = run("systemctl", "show", f"--property={','.join(properties)}", unit_name(name),
                 timeout=15)
    state = dict(line.split("=", 1) for line in output.splitlines() if "=" in line)
    if not set(properties) <= state.keys():
        raise Refused(f"The state of {unit_name(name)} cannot be read")
    return state


def active_state(name):
    return unit_property(name, "ActiveState")["ActiveState"]


def require_off():
    """Refuse unless both launchers are known to be stopped and disabled."""
    for name in NAMES:
        state = unit_property(name, "ActiveState", "UnitFileState")
        if (state["ActiveState"] not in ("inactive", "failed")
                or state["UnitFileState"] not in ("", "disabled")
                or os.path.lexists(marker_path(name))):
            raise Refused(f"{unit_name(name)} is active or enabled, revoke first")


def gateway_account(lookup, key):
    try:
        gateway = lookup(key)
    except KeyError as error:
        raise Refused("The gateway account does not exist") from error
    if gateway.pw_uid == 0:
        raise Refused("The isolated launchers require a nonroot gateway account")
    return gateway


def launcher_accounts(gateway):
    accounts = {}
    for name in NAMES:
        label = account_name(name)
        try:
            owner = pwd.getpwnam(label)
            group = grp.getgrnam(label)
        except KeyError as error:
            raise Refused(f"Missing account {label}, create it with: "
                          f"systemd-sysusers {TEMPLATES / SYSUSERS}") from error
        shared_ids = [other for other in pwd.getpwall() if other.pw_name != label
                      and (other.pw_uid == owner.pw_uid or other.pw_gid == group.gr_gid)]
        shared_groups = [other for other in grp.getgrall() if other.gr_name != label
                         and other.gr_gid == group.gr_gid]
        if (owner.pw_uid in (0, gateway.pw_uid) or group.gr_gid == 0
                or owner.pw_gid != group.gr_gid or owner.pw_shell != "/usr/sbin/nologin"
                or shared_ids or shared_groups or set(group.gr_mem) - {gateway.pw_name}
                or set(os.getgrouplist(label, owner.pw_gid)) != {owner.pw_gid}):
            raise Refused(f"{label} must be a dedicated nonroot account whose group has no "
                          "member except the gateway")
        accounts[name] = owner
    return accounts


def membership_command(gateway, names):
    """The command that lets the gateway reach the sockets, or None if it can."""
    missing = [account_name(name) for name in names
               if gateway.pw_name not in grp.getgrnam(account_name(name)).gr_mem]
    return f"usermod -aG {','.join(missing)} {gateway.pw_name}" if missing else None


def valid_argv(argv):
    """The rules of valid_argv in harw-protocol/src/operator_command.rs."""
    return (isinstance(argv, list) and 1 <= len(argv) <= 16
            and all(isinstance(arg, str) for arg in argv)
            and argv[0].startswith(("/usr/bin/", "/bin/"))
            and not any(piece in ("", ".", "..") for piece in argv[0][1:].split("/"))
            and all(len(arg.encode()) <= 256 for arg in argv)
            and sum(len(arg.encode()) for arg in argv) <= 512
            and not any(unicodedata.category(char) == "Cc" for arg in argv for char in arg))


def protected_executable(path):
    if path.resolve(strict=True) != path:
        raise Refused(f"{path} is not a canonical path, use {path.resolve()}")
    with shared.read_protected(path, executable=True):
        return str(path)


def terminal_limits(options):
    """Keep the installed limits unless this run changes them."""
    try:
        installed = shared.read_json(CONFIG / "terminal-gateway.json")
    except FileNotFoundError:
        installed = {}
    limits = installed.get("limits", {}) if isinstance(installed, dict) else None
    if not isinstance(limits, dict):
        raise Refused("The installed terminal configuration has no valid limits object")
    # The broker reads null as a missing field.
    limits = {name: value for name, value in limits.items() if value is not None}
    known = shared.TERMINAL_LIMITS
    for option in options:
        name, _, value = option.partition("=")
        if name not in known or re.fullmatch(r"[0-9]{1,10}|default", value) is None:
            raise Refused(f"Expected --terminal-limit NAME=VALUE with NAME from {', '.join(known)}")
        if value == "default":
            limits.pop(name, None)
        else:
            limits[name] = int(value)
    for name, value in limits.items():
        if name not in known:
            raise Refused(f"Unknown terminal limit {name} in the installed configuration")
        low, high = known[name]
        if type(value) is not int or not low <= value <= high:
            raise Refused(f"Terminal limit {name} must be between {low} and {high}")
    return limits


def verified_release(path, input_root):
    manifest = shared.read_json(path, input_root=input_root)
    if not isinstance(manifest, dict) or manifest.keys() != {"source_revision", "sha256"}:
        raise Refused("Expected a provenance manifest with source_revision and sha256")
    revision = manifest["source_revision"]
    hashes = manifest["sha256"]
    if (not shared.is_hex(revision, 40) or not isinstance(hashes, dict)
            or set(hashes) != set(BINARIES)
            or any(not shared.is_hex(digest, 64) for digest in hashes.values())):
        raise Refused("Invalid source revision or incomplete binary digest set")
    for name in BINARIES:
        candidate = shared.file_hash(path.parent / name, mode=0o555, executable=True,
                                     input_root=input_root)
        if candidate != hashes[name]:
            raise Refused(f"SHA-256 mismatch for {name}")
    release_id = revision[:12] + "-" + hashlib.sha256(shared.json_bytes(manifest)).hexdigest()[:16]
    return manifest, RELEASES / release_id


def build_plan(args):
    required = {"--manifest": args.manifest, "--gateway-user": args.gateway_user, "--node": args.node}
    missing = [option for option, value in required.items() if value is None]
    if missing:
        raise Refused(f"Supply {', '.join(missing)}")
    if re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9._-]{0,127}", args.node) is None:
        raise Refused("Expected --node as the exact node ID of the gateway")
    argv = ["/usr/bin/id"] if args.command_argv is None else json.loads(args.command_argv)
    if not valid_argv(argv):
        raise Refused("--command-argv must be a JSON list with a program below /usr/bin or /bin "
                      "and at most 16 bounded arguments")
    gateway = gateway_account(pwd.getpwnam, args.gateway_user)
    accounts = launcher_accounts(gateway)
    for program in (argv[0], "/usr/bin/true"):
        protected_executable(Path(program))
    shell = protected_executable(Path("/bin/bash").resolve(strict=True))
    manifest, release = verified_release(args.manifest, args.input_root or DEFAULT_INPUT_ROOT)
    return Plan(gateway, accounts, args.node, argv, shell,
                terminal_limits(args.terminal_limit or []), manifest, release)


def template(name):
    return json.loads((TEMPLATES / name).read_text())


def render(plan, identities):
    """All deployment files as {path: (data, mode, gid)}."""
    files = {}
    for name in NAMES:
        owner = plan.accounts[name]
        launcher = template(f"{name}-launcher.json")
        launcher.update(uid=owner.pw_uid, gateway_uid=plan.gateway.pw_uid,
                        state_dir_identity=identities[f"{name}-launcher"],
                        trampoline=str(plan.release / TRAMPOLINE))
        gateway = template(f"{name}-gateway.json")
        gateway.update(node=plan.node, state_dir_identity=identities[f"{name}-gateway"])
        profile = gateway["profiles"][0]
        profile["launcher_uid"] = owner.pw_uid
        if name == "terminal":
            launcher["program"] = plan.shell
            gateway["limits"] = plan.limits
        else:
            launcher["profile"]["argv"] = plan.argv
            profile["info"]["argv"] = plan.argv
        data = shared.json_bytes(launcher)
        if len(data) > LAUNCHER_CONFIG_MAX:
            raise Refused(f"The {name} launcher configuration exceeds the launcher's read limit")
        files[CONFIG / f"{name}-launcher.json"] = (data, 0o640, owner.pw_gid)
        files[CONFIG / f"{name}-gateway.json"] = (shared.json_bytes(gateway), 0o640,
                                                  plan.gateway.pw_gid)
    for unit in UNITS:
        text = (TEMPLATES / unit).read_text().replace("@RELEASE@", str(plan.release))
        files[SYSTEM_UNITS / unit] = (text.encode(), 0o644, 0)
    for path, name in SNIPPETS.items():
        files[path] = ((TEMPLATES / name).read_bytes(), 0o644, 0)
    return files


def parse_config(data):
    document = json.loads(data)
    profiles = document.get("profiles", []) if isinstance(document, dict) else None
    if not isinstance(profiles, list) or not all(isinstance(row, dict) for row in profiles):
        raise Refused("An installed launcher or gateway configuration is malformed")
    return document


def without_custody(document):
    for profile in document.get("profiles", []):
        profile.pop("custody", None)
    return document


def review_bytes(path, data):
    """The reviewed part of a file.

    A preview knows neither the directory identities nor the custody pin.
    Both are left out here and checked separately when enabling.
    """
    if path.suffix != ".json":
        return data
    document = without_custody(parse_config(data))
    document["state_dir_identity"] = None
    return shared.json_bytes(document)


def review_digest(binaries, release, files):
    rows = {str(path): {"mode": mode, "gid": gid,
                        "sha256": hashlib.sha256(review_bytes(path, data)).hexdigest()}
            for path, (data, mode, gid) in files.items()}
    review = {"binaries": binaries, "release": str(release), "files": rows}
    return hashlib.sha256(shared.json_bytes(review)).hexdigest()


def missing_grants(gateway):
    """Empty initial grant files, only for those that do not exist yet."""
    return {grant_path(name): (shared.json_bytes(template(f"{name}-grants.json")), 0o640,
                               gateway.pw_gid)
            for name in NAMES if not os.path.lexists(grant_path(name))}


def readable(files):
    return {str(path): {"mode": oct(mode), "gid": gid, "contents": data.decode()}
            for path, (data, mode, gid) in files.items()}


def preview(plan):
    unknown = {f"{name}-{side}": None for name in NAMES for side in ("launcher", "gateway")}
    files = render(plan, unknown)
    report = {
        "digest": review_digest(plan.manifest["sha256"], plan.release, files),
        "release": str(plan.release),
        "provenance": plan.manifest,
        "gateway_group_command": membership_command(plan.gateway, NAMES),
        "gateway_environment": {
            "HARW_ONION_TERMINAL_CONFIG": str(CONFIG / "terminal-gateway.json"),
            "HARW_ONION_OPERATOR_COMMAND_CONFIG": str(CONFIG / "commands-gateway.json"),
        },
        "files": readable(files),
        "initial_grants": readable(missing_grants(plan.gateway)),
    }
    print(shared.json_bytes(report).decode(), end="")


@contextmanager
def deploy_lock(wait=0):
    path = STATE / "deploy.lock"
    shared.protected_parents(path)
    fd = os.open(path, os.O_RDWR | os.O_CREAT | os.O_NOFOLLOW | os.O_NONBLOCK, 0o600)
    with os.fdopen(fd, "rb") as file:
        metadata = os.fstat(file.fileno())
        if (not stat.S_ISREG(metadata.st_mode) or metadata.st_uid != 0 or metadata.st_nlink != 1
                or stat.S_IMODE(metadata.st_mode) != 0o600):
            raise Refused("Unsafe deployment lock")
        deadline = time.monotonic() + wait
        while True:
            try:
                fcntl.flock(file, fcntl.LOCK_EX | fcntl.LOCK_NB)
                break
            except BlockingIOError as error:
                if time.monotonic() >= deadline:
                    raise Refused("Another provisioning run holds the lock") from error
                time.sleep(POLL_SECONDS)
        yield


def directory_identity(metadata):
    return {"device": metadata.st_dev, "inode": metadata.st_ino}


def setup_directories(plan):
    """Create the directories of the tmpfiles snippet and the gateway's state."""
    for line in (TEMPLATES / TMPFILES).read_text().splitlines():
        if not line or line.startswith("#"):
            continue
        kind, path, mode, user, group, age = line.split()
        if (kind, age) != ("d", "-"):
            raise Refused(f"Unexpected entry for {path} in {TMPFILES}")
        shared.setup_dir(Path(path), int(mode, 8), pwd.getpwnam(user).pw_uid,
                         grp.getgrnam(group).gr_gid)
    identities = {}
    for name in NAMES:
        for side, owner in (("launcher", plan.accounts[name]), ("gateway", plan.gateway)):
            metadata = shared.setup_dir(STATE / f"{name}-{side}", 0o700, owner.pw_uid, owner.pw_gid)
            identities[f"{name}-{side}"] = directory_identity(metadata)
    return identities


def stage_release(source, plan, input_root):
    shared.setup_dir(RELEASES, 0o755)
    shared.setup_dir(plan.release, 0o755)
    for name, digest in plan.manifest["sha256"].items():
        try:
            installed = shared.file_hash(plan.release / name, mode=0o555, executable=True)
        except FileNotFoundError:
            shared.copy_binary(source / name, plan.release / name, digest, input_root=input_root)
        else:
            if installed != digest:
                raise Refused(f"Release path has unexpected binary contents: {name}")
    provenance = plan.release / "provenance.json"
    try:
        existing = shared.read_json(provenance)
    except FileNotFoundError:
        shared.atomic_bytes(shared.json_bytes(plan.manifest), provenance, 0o444)
    else:
        if existing != plan.manifest:
            raise Refused("Release path has different provenance")


def save_rollback(changes, provenance):
    shared.setup_dir(ROLLBACKS, 0o700)
    directory = Path(tempfile.mkdtemp(prefix="deployment-", dir=ROLLBACKS))
    entries = []
    for slot, path in enumerate(DESTINATIONS):
        before = None
        try:
            with shared.read_protected(path) as (file, metadata):
                digest = shared.atomic_copy(file, directory / str(slot), 0o600)
                before = {"mode": stat.S_IMODE(metadata.st_mode), "gid": metadata.st_gid,
                          "sha256": digest}
        except FileNotFoundError:
            shared.protected_parents(path)
        entries.append({"path": str(path), "after": changes[path], "before": before})
    receipt = directory / "receipt.json"
    shared.atomic_bytes(shared.json_bytes({"files": entries, "provenance": provenance}), receipt)
    shared.sync_directory(ROLLBACKS)
    return receipt


def rollback_entry(path, row, backup):
    """Verify one rollback target and its protected backup before mutating either."""
    try:
        with shared.read_protected(path) as (file, metadata):
            data = file.read()
    except FileNotFoundError:
        current = None
    else:
        current = {"mode": stat.S_IMODE(metadata.st_mode), "gid": metadata.st_gid,
                   "sha256": hashlib.sha256(data).hexdigest()}
    before = row["before"]
    if current == before:
        return None
    if current is not None and current != row["after"] and path == PINNED:
        # Enabling adds the custody pin, which is no independent change.
        unpinned = shared.json_bytes(without_custody(parse_config(data)))
        current["sha256"] = hashlib.sha256(unpinned).hexdigest()
    if current != row["after"]:
        raise Refused(f"Refusing to overwrite an independent change to {path}")
    if before and shared.file_hash(backup, mode=0o600) != before["sha256"]:
        raise Refused(f"Rollback backup digest mismatch for {path}")
    return path, before, backup


def restore(receipt):
    if receipt.parent.parent != ROLLBACKS or receipt.name != "receipt.json":
        raise Refused("Expected a rollback receipt from this installation")
    rows = shared.read_json(receipt, mode=0o600)["files"]
    paths = [Path(row["path"]) for row in rows]
    if set(paths) != set(DESTINATIONS) or len(paths) != len(DESTINATIONS):
        raise Refused("Unexpected rollback destinations")
    pending = []
    for slot, (path, row) in enumerate(zip(paths, rows)):
        entry = rollback_entry(path, row, receipt.parent / str(slot))
        if entry is not None:
            pending.append(entry)
    for path, before, backup in reversed(pending):
        if before:
            with shared.read_protected(backup, mode=0o600) as (file, _):
                shared.atomic_copy(file, path, before["mode"], before["gid"], before["sha256"])
        else:
            path.unlink()
            shared.sync_directory(path.parent)


def reload_units():
    run("systemctl", "daemon-reload", timeout=60)


def publish(files):
    for path, (data, mode, gid) in files.items():
        shared.atomic_copy(io.BytesIO(data), path, mode, gid)


def install(plan, source, input_root):
    shared.setup_dir(STATE, 0o755)
    with deploy_lock():
        require_off()
        identities = setup_directories(plan)
        for path in SNIPPETS:
            if not os.path.lexists(path.parent):
                shared.setup_dir(path.parent, 0o755)
        stage_release(source, plan, input_root)
        files = render(plan, identities)
        changes = {path: {"mode": mode, "gid": gid, "sha256": hashlib.sha256(data).hexdigest()}
                   for path, (data, mode, gid) in files.items()}
        receipt = save_rollback(changes, plan.manifest)
        print(f"Rollback receipt: {receipt}", flush=True)
        try:
            publish(files)
            publish(missing_grants(plan.gateway))
        except (OSError, ValueError, subprocess.SubprocessError):
            restore(receipt)
            raise
        reload_units()
    print(f"Digest: {review_digest(plan.manifest['sha256'], plan.release, files)}")
    print("Installed. Nothing is enabled or started. Compare the digest with the preview, then "
          "run --enable --digest DIGEST.")


def rollback(receipt):
    with deploy_lock():
        require_off()
        restore(receipt)
        reload_units()
    print("Deployment files restored. Grants, state, workspaces, releases and accounts were kept.")


def installed_files():
    files = {}
    for path in DESTINATIONS:
        try:
            with shared.read_protected(path) as (file, metadata):
                files[path] = (file.read(), stat.S_IMODE(metadata.st_mode), metadata.st_gid)
        except FileNotFoundError as error:
            raise Refused(f"Not installed: {path} is missing") from error
    return files


def installed_release(launchers):
    trampolines = {str(launcher.get("trampoline")) for launcher in launchers.values()}
    path = Path(trampolines.pop())
    if (trampolines or path.name != TRAMPOLINE or path.parent.parent != RELEASES
            or re.fullmatch(r"[0-9a-f]{12}-[0-9a-f]{16}", path.parent.name) is None):
        raise Refused("The installed launchers do not name one release of this installation")
    return path.parent


def check_custody(launchers, gateways):
    """Compare accounts, directories and pinned identities with the host."""
    gateway_uids = {launcher.get("gateway_uid") for launcher in launchers.values()}
    gateway_uid = gateway_uids.pop()
    if gateway_uids or type(gateway_uid) is not int:
        raise Refused("The installed launchers do not name one gateway account")
    gateway = gateway_account(pwd.getpwuid, gateway_uid)
    accounts = launcher_accounts(gateway)
    for name in NAMES:
        owner = accounts[name]
        if (launchers[name].get("uid") != owner.pw_uid
                or gateways[name]["profiles"][0].get("launcher_uid") != owner.pw_uid):
            raise Refused(f"The configured UID of {account_name(name)} is not its current UID")
        shared.protected_dir(WORKSPACES / name, owner.pw_uid, owner.pw_gid, 0o700)
        for side, config, account in (("launcher", launchers[name], owner),
                                      ("gateway", gateways[name], gateway)):
            path = STATE / f"{name}-{side}"
            metadata = shared.protected_dir(path, account.pw_uid, account.pw_gid, 0o700)
            if config.get("state_dir_identity") != directory_identity(metadata):
                raise Refused(f"{path} is not the state directory pinned at installation")
    return gateway, accounts


def boot_id():
    return Path("/proc/sys/kernel/random/boot_id").read_text().strip()


def unresolved_records(name, boot):
    """Count this boot's launcher records without a finished cleanup. Read only."""
    directory = STATE / f"{name}-launcher"
    count = 0
    for entry in os.listdir(directory):
        if re.fullmatch(r"[0-9a-f]{32}\.json", entry) is None:
            continue
        try:
            fd = os.open(directory / entry,
                         os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK | os.O_CLOEXEC)
        except FileNotFoundError:
            continue
        with os.fdopen(fd, "rb") as file:
            data = file.read(RECORD_MAX + 1)
        try:
            record = json.loads(data) if len(data) <= RECORD_MAX else None
        except ValueError:
            record = None
        if not isinstance(record, dict):
            raise Refused(f"A launcher record in {directory} cannot be read")
        count += record.get("boot") == boot and record.get("complete") is not True
    return count


def socket_ready(name, uid):
    try:
        metadata = (RUNTIME / account_name(name) / "launcher.sock").lstat()
    except FileNotFoundError:
        return False
    return stat.S_ISSOCK(metadata.st_mode) and metadata.st_uid == uid


def wait_active(name, uid, deadline):
    while True:
        state = active_state(name)
        if state == "active" and socket_ready(name, uid):
            return
        if state == "failed" or time.monotonic() >= deadline:
            raise Refused(f"{unit_name(name)} did not become active with its socket, "
                          f"see journalctl -u {unit_name(name)}")
        time.sleep(POLL_SECONDS)


def parse_custody(text):
    pin = json.loads(text)
    if (not isinstance(pin, list) or len(pin) != 32
            or any(type(value) is not int or not 0 <= value <= 255 for value in pin)
            or not any(pin)):
        raise Refused("The commands launcher reported an invalid custody value")
    return pin


def current_invocation(name):
    invocation = unit_property(name, "InvocationID")["InvocationID"]
    if not shared.is_hex(invocation, 32):
        raise Refused(f"{unit_name(name)} has no current invocation")
    return invocation


def read_custody(uid, deadline):
    """The custody value that this exact run of the commands launcher printed."""
    while True:
        invocation = current_invocation("commands")
        output = run("journalctl", "--no-pager", "-o", "cat",
                     f"_SYSTEMD_INVOCATION_ID={invocation}", f"_UID={uid}", timeout=15)
        found = [line.removeprefix(CUSTODY_LINE) for line in output.splitlines()
                 if line.startswith(CUSTODY_LINE)]
        if len(found) > 1:
            raise Refused("The journal holds more than one custody value for this launcher run")
        if found:
            pin = parse_custody(found[0])
            if current_invocation("commands") != invocation:
                raise Refused("The commands launcher restarted while its custody was read")
            return pin
        if time.monotonic() >= deadline:
            raise Refused("The journal holds no custody value for this launcher run")
        time.sleep(POLL_SECONDS)


def publish_custody(pin):
    with shared.read_protected(PINNED) as (file, metadata):
        config = parse_config(file.read())
        config["profiles"][0]["custody"] = pin
        shared.atomic_copy(io.BytesIO(shared.json_bytes(config)), PINNED,
                           stat.S_IMODE(metadata.st_mode), metadata.st_gid)


def attempt(errors, action, *args, **kwargs):
    """Run one step of a sequence that must go on after a failure."""
    try:
        return action(*args, **kwargs)
    except (OSError, ValueError, KeyError, subprocess.SubprocessError) as error:
        errors.append(str(error))
        return None


def remove_marker(name):
    path = marker_path(name)
    try:
        path.unlink()
    except FileNotFoundError:
        return
    shared.sync_directory(path.parent)


def switch_off(name, errors):
    """Disable and stop the launcher. Its custody unit keeps running."""
    attempt(errors, run, "systemctl", "disable", unit_name(name), timeout=60)
    attempt(errors, run, "systemctl", "stop", unit_name(name), timeout=120)


def activate(name, digest, uid):
    try:
        marker = io.BytesIO(shared.json_bytes({"digest": digest}))
        shared.atomic_copy(marker, marker_path(name), 0o644)
        reload_units()
        run("systemctl", "enable", unit_name(name), timeout=60)
        run("systemctl", "start", unit_name(name), timeout=60)
        deadline = time.monotonic() + START_SECONDS
        wait_active(name, uid, deadline)
        if name == "commands":
            publish_custody(read_custody(uid, deadline))
    except BaseException:
        errors = []
        attempt(errors, remove_marker, name)
        switch_off(name, errors)
        for error in errors:
            print(f"While switching {unit_name(name)} off again: {error}", file=sys.stderr)
        raise


def enable(digest, names):
    with deploy_lock():
        files = installed_files()
        launchers, gateways = ({name: parse_config(files[CONFIG / f"{name}-{side}.json"][0])
                                for name in NAMES} for side in ("launcher", "gateway"))
        release = installed_release(launchers)
        binaries = {name: shared.file_hash(release / name, mode=0o555, executable=True)
                    for name in BINARIES}
        if review_digest(binaries, release, files) != digest:
            raise Refused("The installed files do not have this digest, nothing was changed")
        gateway, accounts = check_custody(launchers, gateways)
        command = membership_command(gateway, names)
        if command:
            raise Refused(f"The gateway account cannot reach the launcher sockets, run: {command}")
        boot = boot_id()
        for name in names:
            # A running launcher owns its open records: they are live leases.
            if active_state(name) != "active" and unresolved_records(name, boot):
                raise Refused(f"The {name} launcher has unresolved records from this boot, "
                              "reboot before enabling")
        for name in names:
            activate(name, digest, accounts[name].pw_uid)
            print(f"{unit_name(name)} is enabled and active.", flush=True)
    print(f"Restart the gateway, then run `harw dod doctor` as {gateway.pw_name}. An active unit "
          "does not prove that its launcher is ready.")


def withdraw_grants(name):
    """Publish the next grant revision without any grant."""
    path = grant_path(name)
    try:
        with shared.read_protected(path) as (file, metadata):
            data = file.read(GRANTS_MAX + 1)
    except FileNotFoundError as error:
        raise Refused(f"Missing grant file {path}") from error
    try:
        policy = json.loads(data) if len(data) <= GRANTS_MAX else None
    except ValueError:
        policy = None
    if (not isinstance(policy, dict)
            or policy.keys() - {"capability", "execution_scope", "revision", "grants"}
            or policy.get("capability", "terminal") != CAPABILITIES[name]
            or policy.get("execution_scope", "isolated") != "isolated"
            or type(policy.get("revision")) is not int
            or not 0 < policy["revision"] < 2**64 - 1
            or not isinstance(policy.get("grants"), list)):
        raise Refused(f"Malformed grant file {path}, its grants were not withdrawn")
    policy.update(revision=policy["revision"] + 1, grants=[])
    shared.atomic_copy(io.BytesIO(shared.json_bytes(policy)), path,
                       stat.S_IMODE(metadata.st_mode), metadata.st_gid)


def wait_for_leases(name, boot):
    """Give the gateway time to end the sessions whose grant is gone."""
    deadline = time.monotonic() + LEASE_SECONDS
    while unresolved_records(name, boot) and time.monotonic() < deadline:
        time.sleep(POLL_SECONDS)


def populated(leaf):
    try:
        events = (leaf / "cgroup.events").read_text().splitlines()
    except OSError as error:
        if error.errno in (errno.ENOENT, errno.ENODEV):
            return False
        raise
    if "populated 0" in events:
        return False
    if "populated 1" in events:
        return True
    raise Refused(f"The state of {leaf} cannot be read")


def kill_leaf(leaf):
    if not populated(leaf):
        return
    (leaf / "cgroup.kill").write_text("1")
    deadline = time.monotonic() + KILL_SECONDS
    while populated(leaf):
        if time.monotonic() >= deadline:
            raise Refused(f"{leaf} still has processes")
        time.sleep(0.05)


def job_leaves(name):
    # Fixed paths: a damaged configuration must not keep a job alive.
    account = account_name(name)
    root = CGROUPS / f"{account}.slice" / f"{account}-cgroup.service"
    try:
        entries = os.listdir(root)
    except FileNotFoundError:
        return []
    return [root / entry for entry in entries if re.fullmatch(r"terminal-[0-9a-f]{32}", entry)]


def revoke(names):
    """Stop intake, end every session and stop the launchers. No step depends on another."""
    errors = []
    with ExitStack() as held:
        # A held or damaged lock is reported, but it must not keep a launcher running.
        attempt(errors, held.enter_context, deploy_lock(LOCK_SECONDS))
        boot = attempt(errors, boot_id)
        for name in names:
            attempt(errors, remove_marker, name)
            attempt(errors, withdraw_grants, name)
        for name in names:
            attempt(errors, wait_for_leases, name, boot)
            switch_off(name, errors)
            for leaf in attempt(errors, job_leaves, name) or []:
                attempt(errors, kill_leaf, leaf)
        for name in names:
            count = None if boot is None else attempt(errors, unresolved_records, name, boot)
            print(f"{name}: {'unknown number of' if count is None else count} unresolved records")
            if count:
                print(f"Reboot before enabling the {name} launcher again. Keep its records.")
    if errors:
        raise Refused("; ".join(["revoke is incomplete", *errors]))
    print("Revoked. The custody units keep running, and stopping them requires a reboot before "
          "the next enable.")


PLAN_OPTIONS = {"manifest", "input_root", "gateway_user", "node", "command_argv", "terminal_limit"}
OPTIONS = {
    "preview": PLAN_OPTIONS,
    "install": PLAN_OPTIONS,
    "enable": {"digest", "only"},
    "revoke": {"only"},
    "rollback": set(),
}


def selected_action(args):
    """The requested action, refusing every option that it does not use."""
    action = next((name for name in OPTIONS if getattr(args, name)), "preview")
    for option in sorted(set().union(*OPTIONS.values()) - OPTIONS[action]):
        if getattr(args, option) is not None:
            raise Refused(f"--{option.replace('_', '-')} does not belong to --{action}")
    return action


def argument_parser():
    parser = argparse.ArgumentParser(description=__doc__)
    actions = parser.add_mutually_exclusive_group()
    actions.add_argument("--preview", action="store_true",
                         help="print the complete plan and its digest, read-only (default)")
    actions.add_argument("--install", action="store_true",
                         help="install files without enabling or starting anything")
    actions.add_argument("--enable", action="store_true",
                         help="enable and start the installed launchers whose preview had --digest; "
                              "run it again after a reboot to renew the Commands custody pin")
    actions.add_argument("--revoke", action="store_true",
                         help="withdraw all grants, end every session and disable the launchers")
    actions.add_argument("--rollback", type=Path, metavar="RECEIPT",
                         help="restore unit and configuration files from an installation receipt")
    parser.add_argument("--manifest", type=Path,
                        help="absolute path to the recorded release digest manifest")
    parser.add_argument("--input-root", type=Path,
                        help="absolute protected directory containing the manifest and binaries "
                             "(default: /root)")
    parser.add_argument("--gateway-user", help="nonroot account that runs the gateway")
    parser.add_argument("--node", help="node ID of the gateway")
    parser.add_argument("--command-argv", metavar="JSON",
                        help='the one fixed command as a JSON list (default: ["/usr/bin/id"])')
    parser.add_argument("--terminal-limit", action="append", metavar="NAME=VALUE",
                        help="set one terminal limit, or NAME=default to remove it (repeatable)")
    parser.add_argument("--digest", metavar="HEX", help="the exact digest that the preview printed")
    parser.add_argument("--only", choices=NAMES, help="enable or revoke only this launcher")
    return parser


def main():
    args = argument_parser().parse_args()
    try:
        action = selected_action(args)
        if os.getuid() != 0 or os.geteuid() != 0:
            raise Refused("Provisioning requires root")
        os.umask(0o077)
        names = (args.only,) if args.only else NAMES
        if action == "enable":
            if not shared.is_hex(args.digest, 64):
                raise Refused("--enable requires --digest with the 64 hex digits of the preview")
            enable(args.digest, names)
        elif action == "revoke":
            revoke(names)
        elif action == "rollback":
            rollback(args.rollback)
        else:
            plan = build_plan(args)
            if action == "install":
                install(plan, args.manifest.parent, args.input_root or DEFAULT_INPUT_ROOT)
            else:
                preview(plan)
        return 0
    except (OSError, ValueError, KeyError, subprocess.SubprocessError) as error:
        print(f"Provisioning refused: {error}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
