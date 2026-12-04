//! Durable exact DoD answer metadata. There is no replay operation.

use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, Read};
use std::os::fd::AsFd;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use harw_fsutil::{
    AtomicWriteOptions, AtomicWriteOutcome, OpenMode, ensure_owned_directory,
    ensure_private_regular, mkdir_at, open_beneath, open_dir_at, open_dir_nofollow, same_file_at,
    write_atomic_at_with_outcome,
};
use harwness_sdk::DodRecovery;
use serde::{Deserialize, Serialize};
use serde_json::Value;

const DIR: &str = "hosted-dod-receipts";
const FILE: &str = "pending.json";
const MAX_ENTRIES: usize = 32;
const MAX_BYTES: u64 = 64 * 1024;

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Caller {
    pub(super) node: String,
    pub(super) key_fingerprint: String,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Binding {
    pub(super) alias: String,
    pub(super) node: String,
    pub(super) pin: String,
    pub(super) route: String,
    pub(super) caller: Caller,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    binding: Binding,
    recovery: Value,
}

impl Entry {
    fn recovery(&self) -> Result<DodRecovery, String> {
        DodRecovery::from_metadata(self.recovery.clone()).map_err(|error| error.to_string())
    }
}

pub(super) struct Journal {
    dir: File,
    _lock: File,
    entries: Vec<Entry>,
}

impl Journal {
    pub(super) fn open(profile: &Path) -> io::Result<Self> {
        let parent = File::from(open_dir_nofollow(profile)?);
        ensure_owned_directory(&parent)?;
        mkdir_at(parent.as_fd(), Path::new(DIR), 0o700)?;
        let dir = open_dir_at(parent.as_fd(), Path::new(DIR))?;
        ensure_owned_directory(&dir)?;
        if dir.metadata()?.mode() & 0o077 != 0 {
            return Err(io::Error::other("DoD receipt directory is not private"));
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
                io::Error::new(io::ErrorKind::WouldBlock, "DoD receipt journal is busy")
            }
            std::fs::TryLockError::Error(error) => error,
        })?;
        if lock.metadata()?.nlink() != 1 || !same_file_at(dir.as_fd(), Path::new("lock"), &lock)? {
            return Err(io::Error::other("DoD receipt lock changed"));
        }
        parent.sync_all()?;
        let entries = match open_beneath(dir.as_fd(), Path::new(FILE), OpenMode::read_only()) {
            Ok(file) => {
                ensure_private_regular(&file)?;
                let mut bytes = Vec::new();
                file.take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
                if bytes.len() as u64 > MAX_BYTES {
                    return Err(io::Error::other("DoD receipts exceed their read limit"));
                }
                let entries: Vec<Entry> = serde_json::from_slice(&bytes)?;
                if entries.len() > MAX_ENTRIES {
                    return Err(io::Error::other("DoD receipts exceed their count limit"));
                }
                entries
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Vec::new(),
            Err(error) => return Err(error),
        };
        Ok(Self {
            dir,
            _lock: lock,
            entries,
        })
    }

    pub(super) fn pending(&self, binding: &Binding) -> Result<Vec<DodRecovery>, String> {
        self.entries
            .iter()
            .filter(|row| row.binding == *binding)
            .map(Entry::recovery)
            .collect()
    }

    pub(super) fn exact(&self, binding: &Binding, id: &str) -> Result<DodRecovery, String> {
        self.pending(binding)?
            .into_iter()
            .find(|row| row.request_id() == id)
            .ok_or_else(|| "No saved answer belongs to this original source and caller.".into())
    }

    pub(super) fn reserve(
        mut self,
        binding: &Binding,
        recovery: &DodRecovery,
    ) -> Result<(), String> {
        for row in &self.entries {
            let pending = row.recovery()?;
            if pending.request_id() == recovery.request_id() || pending.same_question(recovery) {
                return Err(
                    "This occurrence already has a saved answer. Look up its receipt.".into(),
                );
            }
        }
        if self.entries.len() >= MAX_ENTRIES {
            return Err("The DoD journal is full of unresolved answers.".into());
        }
        self.entries.push(Entry {
            binding: binding.clone(),
            recovery: recovery.metadata(),
        });
        self.commit()
    }

    pub(super) fn settled(
        mut self,
        binding: &Binding,
        recovery: &DodRecovery,
    ) -> Result<(), String> {
        let exact = self
            .entries
            .iter()
            .position(|row| row.binding == *binding && row.recovery == recovery.metadata());
        let Some(index) = exact else {
            return Err("The original DoD receipt record changed.".into());
        };
        self.entries.remove(index);
        self.commit()
    }

    fn commit(&self) -> Result<(), String> {
        let bytes = serde_json::to_vec(&self.entries).map_err(|error| error.to_string())?;
        if bytes.len() as u64 > MAX_BYTES {
            return Err("The DoD journal is over its storage limit.".into());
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
    use serde_json::json;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn binding() -> Binding {
        Binding {
            alias: "original".into(),
            node: "original-node".into(),
            pin: "server-pin".into(),
            route: "original-route".into(),
            caller: Caller {
                node: "caller-node".into(),
                key_fingerprint: "caller-pin".into(),
            },
        }
    }

    fn saved() -> Result<DodRecovery, harwness_sdk::DodError> {
        DodRecovery::from_metadata(json!({
            "version": 1,
            "node": "original-node",
            "pin": "12".repeat(32),
            "route": "34".repeat(32),
            "recipient": "56".repeat(32),
            "request": {
                "request_id": harw_types::SessionId::new().as_str(),
                "ticket": {
                    "owner_epoch": harw_types::SessionId::new().as_str(),
                    "finding_id": harw_types::SessionId::new().as_str(),
                    "record_digest": "78".repeat(32),
                    "revision": 1,
                },
                "answer": "treat_normally",
            },
        }))
    }

    #[test]
    fn dod_receipt_survives_reopen_and_never_adopts_another_scope_or_ticket() -> TestResult {
        let profile = tempfile::tempdir()?;
        let scope = binding();
        let original = saved()?;
        Journal::open(profile.path())?.reserve(&scope, &original)?;
        let restored = Journal::open(profile.path())?.exact(&scope, original.request_id())?;
        assert_eq!(restored.metadata(), original.metadata());
        for change in [
            Binding {
                alias: "other".into(),
                ..scope.clone()
            },
            Binding {
                pin: "changed".into(),
                ..scope.clone()
            },
            Binding {
                route: "changed".into(),
                ..scope.clone()
            },
            Binding {
                caller: Caller {
                    node: "other-caller".into(),
                    ..scope.caller.clone()
                },
                ..scope.clone()
            },
        ] {
            assert!(
                Journal::open(profile.path())?
                    .exact(&change, original.request_id())
                    .is_err()
            );
        }
        let mut retry = original.metadata();
        retry["request"]["request_id"] = json!(harw_types::SessionId::new().as_str());
        retry["request"]["answer"] = json!("treat_as_low");
        let retry = DodRecovery::from_metadata(retry)?;
        assert!(
            Journal::open(profile.path())?
                .reserve(&scope, &retry)
                .is_err()
        );
        assert!(
            Journal::open(profile.path())?
                .settled(&scope, &retry)
                .is_err()
        );
        Journal::open(profile.path())?.settled(&scope, &original)?;
        assert!(Journal::open(profile.path())?.pending(&scope)?.is_empty());
        Ok(())
    }

    #[test]
    fn dod_journal_rejects_a_symlink_and_persists_no_authority() -> TestResult {
        let profile = tempfile::tempdir()?;
        let other = tempfile::tempdir()?;
        std::os::unix::fs::symlink(other.path(), profile.path().join(DIR))?;
        assert!(Journal::open(profile.path()).is_err());
        assert_eq!(std::fs::read_dir(other.path())?.count(), 0);
        Ok(())
    }
}
