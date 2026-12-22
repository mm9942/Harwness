//! One local foreground grant per profile. An exclusive OS lock proves
//! liveness. A separate reader gate orders normal withdrawal with publication.

use std::{
    fs::{File, TryLockError},
    io::Write,
    os::{fd::AsFd, unix::fs::MetadataExt},
    path::Path,
};

use harw_fsutil::{OpenMode, ensure_private_regular, open_beneath, same_file_at};
use harw_protocol::PortError;
use harw_types::ContentDigest;
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use super::{allow, checked};
use crate::plan_status::Grant;

const GATE: &str = ".plan-status-v1.lock";
const DATA: &str = ".plan-status-v1.json";
const LIMIT: u64 = 8192;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Lease {
    pub grant: Grant,
    pub recipient: ContentDigest,
    pub generation: u32,
    pub created: Timestamp,
    pub issued: Timestamp,
}

impl Lease {
    pub fn live(&self, now: Timestamp) -> Result<(), PortError> {
        let grant = &self.grant;
        allow(
            self.issued <= now
                && now < grant.expires_at
                && grant.expires_at.duration_since(self.issued)
                    <= jiff::SignedDuration::from_secs(
                        harw_protocol::plan_status::PLAN_STATUS_MAX_SECONDS,
                    )
                && grant.host_epoch != 0
                && grant.alias_key != [0; 32]
                && grant.selection.board.is_none()
                && (grant.selection.goal.is_some() || grant.selection.plan.is_some())
                && harw_protocol::endpoint::context::valid_session(grant.session_id.as_str()),
        )
    }
}

fn current(dir: &File, name: &str, file: &File) -> Result<(), PortError> {
    checked(ensure_private_regular(file))?;
    allow(
        checked(file.metadata())?.nlink() == 1
            && checked(same_file_at(dir.as_fd(), Path::new(name), file))?,
    )
}

fn open(dir: &File, name: &str, create: bool) -> Result<File, PortError> {
    let mode = if create {
        OpenMode {
            create: true,
            ..OpenMode::read_write()
        }
    } else {
        OpenMode::read_only()
    };
    let file = checked(open_beneath(dir.as_fd(), Path::new(name), mode))?;
    current(dir, name, &file)?;
    Ok(file)
}

pub(super) struct Held {
    gate: File,
    data: File,
}

impl Drop for Held {
    fn drop(&mut self) {
        // The only readers retain the gate through a synchronous reply.
        // An abrupt process exit independently releases the data lock.
        if self.gate.lock().is_ok() {
            let _ = self.data.set_len(0);
        }
    }
}

pub(super) fn publish(dir: &File, lease: &Lease) -> Result<Held, PortError> {
    lease.live(Timestamp::now())?;
    let bytes = checked(serde_json::to_vec(lease))?;
    allow(bytes.len() as u64 <= LIMIT)?;
    let gate = open(dir, GATE, true)?;
    checked(gate.try_lock())?;
    let mut data = open(dir, DATA, true)?;
    checked(data.try_lock())?;
    checked(data.set_len(0))?;
    checked(data.write_all(&bytes))?;
    current(dir, GATE, &gate)?;
    current(dir, DATA, &data)?;
    checked(gate.unlock())?;
    Ok(Held { gate, data })
}

pub(super) struct Read<'a> {
    dir: &'a File,
    gate: File,
    data: File,
    pub lease: Lease,
    pub revision: ContentDigest,
}

impl<'a> Read<'a> {
    pub fn open(dir: &'a File) -> Result<Self, PortError> {
        let gate = open(dir, GATE, false)?;
        checked(gate.try_lock_shared())?;
        let data = open(dir, DATA, false)?;
        let bytes = read(&data)?;
        let lease = checked(serde_json::from_slice(&bytes))?;
        let row = Self {
            dir,
            gate,
            data,
            lease,
            revision: ContentDigest::of(&bytes),
        };
        row.current()?;
        Ok(row)
    }

    pub fn current(&self) -> Result<(), PortError> {
        current(self.dir, GATE, &self.gate)?;
        current(self.dir, DATA, &self.data)?;
        allow(ContentDigest::of(&read(&self.data)?) == self.revision)?;
        self.lease.live(Timestamp::now())
    }
}

fn read(file: &File) -> Result<Vec<u8>, PortError> {
    use std::os::unix::fs::FileExt;
    let held = || matches!(file.try_lock_shared(), Err(TryLockError::WouldBlock));
    let before = checked(file.metadata())?;
    allow(held() && (1..=LIMIT).contains(&before.len()))?;
    let mut bytes = vec![0; checked(usize::try_from(before.len()))?];
    checked(file.read_exact_at(&mut bytes, 0))?;
    let after = checked(file.metadata())?;
    allow(
        held()
            && before.len() == after.len()
            && (before.ctime(), before.ctime_nsec()) == (after.ctime(), after.ctime_nsec()),
    )?;
    Ok(bytes)
}
