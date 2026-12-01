//! Durable readback selectors. No runtime credential or replayable intent is stored.

use std::{
    ffi::OsStr,
    fs::File,
    io::{self, Read},
    os::{fd::AsFd, unix::fs::MetadataExt},
    path::Path,
};

use harw_fsutil::{
    AtomicWriteOptions, AtomicWriteOutcome, OpenMode, ensure_owned_directory,
    ensure_private_regular, mkdir_at, open_beneath, open_dir_at, open_dir_nofollow, same_file_at,
    write_atomic_at_with_outcome,
};
use serde::{Deserialize, Serialize};

use super::super::receipts::Caller;

const DIR: &str = "hosted-fleet-receipts";
const FILE: &str = "receipts.json";
const MAX_ENTRIES: usize = 32;
const MAX_BYTES: u64 = 256 * 1024;

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Peer {
    pub(super) alias: String,
    pub(super) node: String,
    pub(super) pin: String,
    pub(super) onion: String,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Kind {
    Handover,
    Process { profile: String },
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Record {
    pub(super) id: String,
    pub(super) fleet: String,
    pub(super) caller: Caller,
    pub(super) source: Peer,
    pub(super) kind: Kind,
    pub(super) token: String,
    pub(super) settled: bool,
}

impl Record {
    fn same_operation(&self, other: &Self) -> bool {
        self.id == other.id
            && self.fleet == other.fleet
            && self.caller == other.caller
            && self.source == other.source
            && self.kind == other.kind
            && self.token == other.token
    }

    fn blocks(&self, next: &Self) -> bool {
        !self.settled
            && self.caller == next.caller
            && self.fleet == next.fleet
            && match (&self.kind, &next.kind) {
                (Kind::Handover, Kind::Handover) => true,
                (Kind::Process { profile: a }, Kind::Process { profile: b }) => {
                    a == b
                        && self.source.node == next.source.node
                        && self.source.pin == next.source.pin
                }
                _ => false,
            }
    }
}

pub(super) struct Journal {
    dir: File,
    _lock: File,
    records: Vec<Record>,
}

impl Journal {
    pub(super) fn open(profile: &Path) -> io::Result<Self> {
        let parent = File::from(open_dir_nofollow(profile)?);
        ensure_owned_directory(&parent)?;
        mkdir_at(parent.as_fd(), Path::new(DIR), 0o700)?;
        let dir = open_dir_at(parent.as_fd(), Path::new(DIR))?;
        ensure_owned_directory(&dir)?;
        if dir.metadata()?.mode() & 0o077 != 0 {
            return Err(io::Error::other("Fleet receipt directory is not private"));
        }
        let lock = open_beneath(
            dir.as_fd(),
            Path::new("lock"),
            OpenMode {
                create: true,
                ..OpenMode::read_write()
            },
        )?;
        ensure_private_regular(&lock)?;
        lock.try_lock().map_err(|error| match error {
            std::fs::TryLockError::WouldBlock => {
                io::Error::new(io::ErrorKind::WouldBlock, "Fleet receipt journal busy")
            }
            std::fs::TryLockError::Error(error) => error,
        })?;
        if lock.metadata()?.nlink() != 1 || !same_file_at(dir.as_fd(), Path::new("lock"), &lock)? {
            return Err(io::Error::other("Fleet receipt lock changed"));
        }
        parent.sync_all()?;
        let records = match open_beneath(dir.as_fd(), Path::new(FILE), OpenMode::read_only()) {
            Ok(file) => {
                ensure_private_regular(&file)?;
                let mut bytes = Vec::new();
                file.take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
                if bytes.len() as u64 > MAX_BYTES {
                    return Err(io::Error::other(
                        "Fleet receipt journal exceeds its byte limit",
                    ));
                }
                let records: Vec<Record> = serde_json::from_slice(&bytes)?;
                if records.len() > MAX_ENTRIES {
                    return Err(io::Error::other(
                        "Fleet receipt journal exceeds its entry limit",
                    ));
                }
                records
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Vec::new(),
            Err(error) => return Err(error),
        };
        Ok(Self {
            dir,
            _lock: lock,
            records,
        })
    }

    pub(super) fn entries<'a>(
        &'a self,
        caller: &'a Caller,
        fleet: &'a str,
    ) -> impl Iterator<Item = &'a Record> {
        self.records
            .iter()
            .rev()
            .filter(move |record| record.caller == *caller && record.fleet == fleet)
    }

    pub(super) fn reserve(mut self, next: Record) -> Result<(), String> {
        if self
            .records
            .iter()
            .any(|record| record.id == next.id || record.blocks(&next))
        {
            return Err("A matching Fleet operation has an unresolved receipt. Look it up before another submission.".into());
        }
        if self.records.len() >= MAX_ENTRIES {
            let oldest = self
                .records
                .iter()
                .position(|record| record.settled)
                .ok_or("Fleet receipt storage is full of unresolved operations.")?;
            self.records.remove(oldest);
        }
        self.records.push(next);
        self.save()
    }

    pub(super) fn settle(mut self, exact: &Record) -> Result<(), String> {
        let record = self
            .records
            .iter_mut()
            .find(|row| row.same_operation(exact))
            .ok_or("The original Fleet receipt record changed.")?;
        record.settled = true;
        self.save()
    }

    fn save(&self) -> Result<(), String> {
        let bytes = serde_json::to_vec(&self.records).map_err(|error| error.to_string())?;
        if bytes.len() as u64 > MAX_BYTES {
            return Err("Fleet receipt journal is too large.".into());
        }
        match write_atomic_at_with_outcome(
            self.dir.as_fd(),
            OsStr::new(FILE),
            &bytes,
            AtomicWriteOptions::private(),
        )
        .map_err(|error| error.to_string())?
        {
            AtomicWriteOutcome::Committed => Ok(()),
            AtomicWriteOutcome::DurabilityUncertain(error) => Err(error.to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn caller() -> Caller {
        Caller {
            node: "owner".into(),
            key_fingerprint: "caller-pin".into(),
        }
    }

    fn record(id: &str, kind: Kind) -> Record {
        Record {
            id: id.into(),
            fleet: "test-fleet".into(),
            caller: caller(),
            source: Peer {
                alias: "original".into(),
                node: "worker".into(),
                pin: "worker-pin".into(),
                onion: "original-route".into(),
            },
            kind,
            token: format!("opaque-{id}"),
            settled: false,
        }
    }

    #[test]
    fn fleet_original_receipt_survives_reload_and_unknown_blocks_resubmission() -> TestResult {
        let home = tempfile::tempdir()?;
        let original = record("first", Kind::Handover);
        Journal::open(home.path())?.reserve(original.clone())?;
        let reopened = Journal::open(home.path())?;
        let owner = caller();
        let recovered = reopened
            .entries(&owner, "test-fleet")
            .next()
            .ok_or("missing retained operation")?;
        assert!(recovered.same_operation(&original));
        let other_owner = Caller {
            key_fingerprint: "changed".into(),
            ..owner.clone()
        };
        assert_eq!(reopened.entries(&other_owner, "test-fleet").count(), 0);
        assert_eq!(reopened.entries(&owner, "other-fleet").count(), 0);
        drop(reopened);
        let another = record("second", Kind::Handover);
        assert!(
            Journal::open(home.path())?
                .reserve(another.clone())
                .is_err()
        );
        let mut wrong = original.clone();
        wrong.source.pin = "changed".into();
        assert!(Journal::open(home.path())?.settle(&wrong).is_err());
        Journal::open(home.path())?.settle(&original)?;
        Journal::open(home.path())?.reserve(another)?;
        Ok(())
    }

    #[test]
    fn fleet_fixed_profile_keeps_exact_receipt_without_blocking_a_different_profile() -> TestResult
    {
        let home = tempfile::tempdir()?;
        let original = record(
            "first",
            Kind::Process {
                profile: "fixed".into(),
            },
        );
        Journal::open(home.path())?.reserve(original.clone())?;
        assert!(
            Journal::open(home.path())?
                .reserve(record("repeat", original.kind.clone()))
                .is_err()
        );
        Journal::open(home.path())?.reserve(record(
            "separate",
            Kind::Process {
                profile: "different".into(),
            },
        ))?;
        Ok(())
    }
}
