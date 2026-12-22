//! Root-only withdrawal barrier. Warden takes shared locks on the same
//! private StateDirectory around startup recovery, requests and timer sweeps.
//! A successful check is valid only while the returned descriptor is held.

use std::{
    fs::{self, File},
    io::{self, Read as _},
    os::{fd::AsFd as _, unix::fs::MetadataExt as _},
    path::Path,
};

use harw_fsutil::{OpenMode, open_beneath, open_dir_nofollow};
use rustix::fs::{FlockOperation, flock};
use serde::Deserialize;

use super::{DodEnv, EXIT_REFUSED, Outcome};

const UNVERIFIED: &str = "Warden state cannot be verified";
const IN_USE: &str = "Warden or another maintenance operation is using the state directory";
const ACTIVE: &str = "a hold, a replacement or a containment marker remains";
const APPROVER: &str = "withdraw the Escalator opt-in and stop its socket and service first";
const MAX_EMPTY_STATE: u64 = 4096;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Holds {
    version: u16,
    holds: Vec<serde::de::IgnoredAny>,
    // Warden omits a missing replacement. Refuse even a null field of
    // unknown provenance instead of inferring that a transition settled.
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Containments {
    version: u16,
    #[serde(rename = "boot_id")]
    _boot_id: Option<String>,
    containments: Vec<serde::de::IgnoredAny>,
}

fn present(path: &Path) -> Result<bool, &'static str> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(_) => Err(UNVERIFIED),
    }
}

fn read<T: serde::de::DeserializeOwned>(
    dir: &File,
    uid: u32,
    name: &str,
) -> Result<Option<T>, &'static str> {
    let file = match open_beneath(dir.as_fd(), Path::new(name), OpenMode::read_only()) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(UNVERIFIED),
    };
    let meta = file.metadata().map_err(|_| UNVERIFIED)?;
    if !meta.is_file()
        || meta.uid() != uid
        || meta.mode() & 0o7777 != 0o600
        || meta.nlink() != 1
        || meta.len() > MAX_EMPTY_STATE
    {
        return Err(UNVERIFIED);
    }
    let mut bytes = Vec::new();
    file.take(MAX_EMPTY_STATE + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| UNVERIFIED)?;
    if bytes.len() as u64 != meta.len() {
        return Err(UNVERIFIED);
    }
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|_| UNVERIFIED)
}

fn markers(path: &Path, uid: Option<u32>) -> Result<(), &'static str> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(_) => return Err(UNVERIFIED),
    };
    if !meta.is_dir() || uid.is_some_and(|id| id != meta.uid()) || meta.mode() & 0o022 != 0 {
        return Err(UNVERIFIED);
    }
    for entry in fs::read_dir(path).map_err(|_| UNVERIFIED)? {
        let entry = entry.map_err(|_| UNVERIFIED)?;
        if entry.file_name() != "readback" || !entry.file_type().map_err(|_| UNVERIFIED)?.is_dir() {
            return Err(ACTIVE);
        }
    }
    Ok(())
}

fn state_lock(env: &DodEnv, operation: FlockOperation) -> Result<Option<File>, &'static str> {
    let path = env.doctor.root.join("var/lib/harw-warden");
    let state = match open_dir_nofollow(&path) {
        Ok(fd) => File::from(fd),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(UNVERIFIED),
    };
    flock(&state, operation).map_err(|_| IN_USE)?;
    let meta = state.metadata().map_err(|_| UNVERIFIED)?;
    let named = fs::symlink_metadata(path).map_err(|_| UNVERIFIED)?;
    if !meta.is_dir()
        || meta.mode() & 0o7777 != 0o700
        || (meta.dev(), meta.ino()) != (named.dev(), named.ino())
    {
        return Err(UNVERIFIED);
    }
    Ok(Some(state))
}

/// Permit ordinary activation for recovery of an existing hold. A competing
/// maintenance operation must finish before the static socket can be armed.
pub(super) fn activation(env: &DodEnv) -> Result<Option<File>, &'static str> {
    state_lock(env, FlockOperation::NonBlockingLockShared)
}

pub(super) fn acquire(env: &DodEnv) -> Result<Option<File>, &'static str> {
    let root = &env.doctor.root;
    if present(&env.client.warden_flag.with_file_name("escalator.enable"))?
        || present(&root.join("etc/harw-dod/escalator.enable"))?
        || present(&root.join("run/harw-escalator/approver.sock"))?
    {
        return Err(APPROVER);
    }
    let index = root.join("run/harw-warden/holds");
    let Some(state) = state_lock(env, FlockOperation::NonBlockingLockExclusive)? else {
        if present(&root.join("run/harw/warden.sock"))?
            || present(&env.client.warden_flag)?
            || present(&root.join("etc/harw-dod/warden.enable"))?
        {
            return Err(UNVERIFIED);
        }
        markers(&index, None)?;
        // No installed state or active endpoint (older observation packages).
        return Ok(None);
    };
    let owner = state.metadata().map_err(|_| UNVERIFIED)?.uid();
    if let Some(record) = read::<Holds>(&state, owner, "holds.v2.json")? {
        if record.version != 2 {
            return Err(UNVERIFIED);
        }
        if !record.holds.is_empty() {
            return Err(ACTIVE);
        }
    }
    if let Some(record) = read::<Containments>(&state, owner, "containment.v1.json")? {
        if record.version != 1 {
            return Err(UNVERIFIED);
        }
        if !record.containments.is_empty() {
            return Err(ACTIVE);
        }
    }
    markers(&index, Some(owner))?;
    Ok(Some(state))
}

pub(super) fn refused(action: &str, reason: &str) -> Outcome {
    Outcome::new(
        EXIT_REFUSED,
        format!(
            "Cannot {action}. {reason}. No unit changed. Keep Warden available until independent review and normal hold recovery are complete."
        ),
        serde_json::json!({
            "action": action, "ok": false, "refused": reason, "units_changed": false,
            "automatic_release": false,
        }),
    )
}
