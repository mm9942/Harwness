#!/bin/sh
# Source only from root maintenance scripts. Inherited descriptor 9 stays
# open in the calling shell until all service changes have finished.
withdrawal_refused() {
    printf '%s\n' "DoD withdrawal refused. $1" \
        'Keep Warden available for independent review and normal hold recovery.' >&2
    exit 3
}

# Recovery must still be able to start with unresolved holds. Take only the
# shared directory lock so a concurrent withdrawal cannot race socket start.
guard_warden_activation() {
    warden_state=/var/lib/harw-warden
    if [ ! -e "$warden_state" ] && [ ! -L "$warden_state" ]; then
        return
    fi
    if [ ! -d "$warden_state" ] || [ -L "$warden_state" ]; then
        printf '%s\n' 'Warden activation refused. Check the private state directory.' >&2
        exit 3
    fi
    exec 9< "$warden_state"
    if ! /usr/bin/python3 -I -S -B - <<'PY'
import fcntl
import os
import stat
import sys

try:
    fcntl.flock(9, fcntl.LOCK_SH | fcntl.LOCK_NB)
    held = os.fstat(9)
    current = os.lstat("/var/lib/harw-warden")
    if (not stat.S_ISDIR(held.st_mode) or stat.S_IMODE(held.st_mode) != 0o700
            or not os.path.samestat(held, current)):
        sys.exit(3)
except OSError:
    sys.exit(3)
PY
    then
        printf '%s\n' 'Warden activation refused during maintenance or with unverified state.' >&2
        exit 3
    fi
}

require_withdrawal() {
    warden_locked=0
    warden_state=/var/lib/harw-warden
    for access in /etc/harw-dod/escalator.enable "$1/escalator.enable" /run/harw-escalator/approver.sock; do
        if [ -e "$access" ] || [ -L "$access" ]; then
            withdrawal_refused 'Withdraw Escalator access and stop the approver socket and service first.'
        fi
    done
    if [ -d "$warden_state" ] && [ ! -L "$warden_state" ]; then
        exec 9< "$warden_state"
        warden_locked=1
    elif [ -e "$warden_state" ] || [ -L "$warden_state" ] ||
         [ -e "$1/warden.enable" ] || [ -L "$1/warden.enable" ] ||
         [ -e /etc/harw-dod/warden.enable ] || [ -L /etc/harw-dod/warden.enable ] ||
         [ -e /run/harw/warden.sock ] || [ -L /run/harw/warden.sock ]; then
        withdrawal_refused 'Missing or invalid private state directory.'
    fi
    # Match harw-cli/src/dod_cmd/withdrawal.rs. No daemon invocation,
    # ledger or key reads, dynamic code, or accepting caller-selected paths.
    /usr/bin/python3 -I -S -B - "$warden_locked" <<'PY' || withdrawal_refused 'Pending work, concurrent use or unverified state.'
import fcntl
import json
import os
import stat
import sys

def require(condition):
    if not condition:
        raise ValueError()

def unique(items):
    result = dict(items)
    require(len(items) == len(result))
    return result

def empty(filename, key, version, owner):
    flags = os.O_RDONLY | os.O_CLOEXEC | os.O_NONBLOCK | os.O_NOFOLLOW
    try:
        fd = os.open(filename, flags, dir_fd=9)
    except FileNotFoundError:
        return
    try:
        meta = os.fstat(fd)
        require(stat.S_ISREG(meta.st_mode) and meta.st_uid == owner and meta.st_nlink == 1)
        require(stat.S_IMODE(meta.st_mode) == 0o600 and meta.st_size <= 4096)
        raw = os.read(fd, 4097)
        require(len(raw) == meta.st_size)
    finally:
        os.close(fd)
    record = json.loads(raw.decode("utf-8"), object_pairs_hook=unique)
    require(isinstance(record, dict))
    if key == "containments":
        require(type(record.pop("boot_id", None)) in (str, type(None)))
    require(type(record.get("version")) == int)
    require(record == {"version": version, key: []})

def verify():
    owner = None
    if sys.argv[1] == "1":
        directory = os.fstat(9)
        require(stat.S_ISDIR(directory.st_mode) and stat.S_IMODE(directory.st_mode) == 0o700)
        fcntl.flock(9, fcntl.LOCK_EX | fcntl.LOCK_NB)
        require(os.path.samestat(directory, os.lstat("/var/lib/harw-warden")))
        owner = directory.st_uid
        empty("holds.v2.json", "holds", 2, owner)
        empty("containment.v1.json", "containments", 1, owner)
    index = "/run/harw-warden/holds"
    try:
        meta = os.lstat(index)
    except FileNotFoundError:
        return
    require(stat.S_ISDIR(meta.st_mode) and meta.st_mode & 0o022 == 0)
    require(owner is None or owner == meta.st_uid)
    with os.scandir(index) as entries:
        for entry in entries:
            require(entry.name == "readback" and entry.is_dir(follow_symlinks=False))

try:
    verify()
except (OSError, ValueError, RecursionError, TypeError):
    sys.exit(3)
PY
}
