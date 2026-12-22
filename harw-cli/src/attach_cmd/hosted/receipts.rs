//! Local recovery records for hosted chat mutations with unknown outcomes.

use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, Read};
use std::os::fd::AsFd;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use harw_fsutil::{
    AtomicWriteOptions, AtomicWriteOutcome, OpenMode, ensure_owned_directory,
    ensure_private_regular, mkdir_at, open_beneath, open_dir_at, open_dir_nofollow,
    write_atomic_at_with_outcome,
};
use harw_protocol::PortError;
use harw_tui::hosted::HostedMutation;
use serde::{Deserialize, Serialize};

const DIR: &str = "hosted-chat-receipts";
const FILE: &str = "pending.json";
const MAX_ENTRIES: usize = 32;
const MAX_BYTES: u64 = 64 * 1024;

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Caller {
    pub(super) node: String,
    pub(super) key_fingerprint: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Entry {
    pub(super) id: String,
    pub(super) operation: String,
    pub(super) session: Option<String>,
    pub(super) alias: String,
    pub(super) node: String,
    pub(super) pin: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) caller: Option<Caller>,
}

impl Entry {
    fn same_source(&self, node: &str, pin: &str, caller: &Caller) -> bool {
        self.node == node && self.pin == pin && self.caller.as_ref() == Some(caller)
    }
}

pub(super) struct Journal {
    dir: File,
    _lock: File,
    entries: Vec<Entry>,
}

impl Journal {
    pub(super) fn open(profile: &Path) -> Result<Self, PortError> {
        Self::open_inner(profile).map_err(journal_error)
    }

    fn open_inner(profile: &Path) -> io::Result<Self> {
        let parent = File::from(open_dir_nofollow(profile)?);
        ensure_owned_directory(&parent)?;
        mkdir_at(parent.as_fd(), Path::new(DIR), 0o700)?;
        let dir = open_dir_at(parent.as_fd(), Path::new(DIR))?;
        ensure_owned_directory(&dir)?;
        if dir.metadata()?.mode() & 0o077 != 0 {
            return Err(io::Error::other("receipt directory is not private"));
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
            std::fs::TryLockError::WouldBlock => io::Error::new(
                io::ErrorKind::WouldBlock,
                "another hosted operation is in progress",
            ),
            std::fs::TryLockError::Error(error) => error,
        })?;
        // This is also necessary if a previous process created the directory
        // and exited before syncing its parent.
        parent.sync_all()?;
        let entries = match open_beneath(dir.as_fd(), Path::new(FILE), OpenMode::read_only()) {
            Ok(file) => {
                ensure_private_regular(&file)?;
                let mut bytes = Vec::new();
                file.take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
                if bytes.len() as u64 > MAX_BYTES {
                    return Err(io::Error::other("hosted receipt file exceeds its limit"));
                }
                let entries: Vec<Entry> = serde_json::from_slice(&bytes)?;
                if entries.len() > MAX_ENTRIES {
                    return Err(io::Error::other("too many pending hosted receipts"));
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

    pub(super) fn begin(mut self, entry: Entry) -> Result<Box<dyn HostedMutation>, PortError> {
        let caller = entry.caller.as_ref().ok_or_else(|| {
            PortError::Denied("Hosted receipt requires a verified caller.".into())
        })?;
        if let Some(pending) = self
            .entries
            .iter()
            .find(|row| row.same_source(&entry.node, &entry.pin, caller))
        {
            return Err(PortError::Busy(format!(
                "Review {} on {} before another change. Use /receipts, then /review {} after inspecting the worker.",
                pending.operation, pending.alias, pending.id,
            )));
        }
        if self.entries.len() >= MAX_ENTRIES {
            return Err(PortError::Busy(
                "Hosted receipts are full. Review pending receipts first.".into(),
            ));
        }
        self.entries.push(entry);
        self.save()?;
        Ok(Box::new(self))
    }

    pub(super) fn labels(self, caller: &Caller) -> Vec<String> {
        self.labels_for(caller, false)
    }

    pub(super) fn local_labels(self, caller: &Caller) -> Vec<String> {
        self.labels_for(caller, true)
    }

    fn labels_for(self, caller: &Caller, local: bool) -> Vec<String> {
        let mut labels = Vec::new();
        let mut legacy = 0;
        let mut other_caller = 0;
        for entry in self.entries {
            match &entry.caller {
                None => legacy += 1,
                Some(recorded) if recorded != caller => other_caller += 1,
                Some(_) => {
                    let session = entry
                        .session
                        .map_or_else(String::new, |id| format!(" · session {id}"));
                    if local {
                        labels.push(format!(
                            "{} · outcome unknown · {} · local workspace {} · {}{}",
                            entry.id, entry.operation, entry.pin, caller.node, session,
                        ));
                        continue;
                    }
                    labels.push(format!(
                        "{} · outcome unknown · {} · {} · node {} · pin {} · caller {} · caller key {}{}",
                        entry.id, entry.operation, entry.alias, entry.node, entry.pin,
                        caller.node, caller.key_fingerprint, session,
                    ));
                }
            }
        }
        if legacy > 0 {
            labels.push(format!(
                "{legacy} legacy hosted receipt(s) retained with unknown caller identity."
            ));
        }
        if other_caller > 0 {
            labels.push(format!(
                "{other_caller} hosted receipt(s) retained for a different enrolled caller."
            ));
        }
        labels
    }

    pub(super) fn review(
        mut self,
        id: &str,
        node: &str,
        pin: &str,
        caller: &Caller,
    ) -> Result<(), PortError> {
        let position = self
            .entries
            .iter()
            .position(|row| row.id == id && row.same_source(node, pin, caller));
        let position = position.ok_or_else(|| {
            PortError::Denied(
                "Review that receipt from its original pinned worker and enrolled caller.".into(),
            )
        })?;
        self.entries.remove(position);
        self.save()
    }

    fn save(&self) -> Result<(), PortError> {
        let bytes =
            serde_json::to_vec(&self.entries).map_err(|error| journal_error(error.into()))?;
        if bytes.len() as u64 > MAX_BYTES {
            return Err(PortError::Busy(
                "Hosted receipts exceed their storage limit.".into(),
            ));
        }
        match write_atomic_at_with_outcome(
            self.dir.as_fd(),
            OsStr::new(FILE),
            &bytes,
            AtomicWriteOptions::private(),
        )
        .map_err(journal_error)?
        {
            AtomicWriteOutcome::Committed => Ok(()),
            AtomicWriteOutcome::DurabilityUncertain(error) => Err(journal_error(error)),
        }
    }
}

impl HostedMutation for Journal {
    fn settled(mut self: Box<Self>) -> Result<(), PortError> {
        self.entries.pop();
        self.save()
    }
}

fn journal_error(error: io::Error) -> PortError {
    PortError::Busy(format!(
        "The local hosted receipt journal is unavailable: {error}."
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn caller() -> Caller {
        Caller {
            node: "first-caller".into(),
            key_fingerprint: "first-caller-pin".into(),
        }
    }

    fn entry(id: &str, node: &str, pin: &str) -> Entry {
        Entry {
            id: id.into(),
            operation: "Submit".into(),
            session: Some("equal-host-local-session".into()),
            alias: node.into(),
            node: node.into(),
            pin: pin.into(),
            caller: Some(caller()),
        }
    }

    #[test]
    fn unknown_receipt_survives_reopen_and_blocks_only_its_pinned_source()
    -> Result<(), Box<dyn std::error::Error>> {
        let profile = tempfile::tempdir()?;
        let path = profile.path();
        let pending =
            Journal::open(path)?.begin(entry("first-request", "node-a", "trusted-key"))?;
        assert!(Journal::open(path).is_err());
        drop(pending);
        assert!(
            Journal::open(path)?
                .begin(entry("retry", "node-a", "trusted-key"))
                .is_err()
        );
        Journal::open(path)?
            .begin(entry("another", "node-b", "trusted-key"))?
            .settled()?;
        assert!(
            Journal::open(path)?
                .review("first-request", "node-b", "trusted-key", &caller())
                .is_err()
        );
        assert!(
            Journal::open(path)?
                .review("first-request", "node-a", "other-key", &caller())
                .is_err()
        );
        let labels = Journal::open(path)?.labels(&caller());
        assert_eq!(labels.len(), 1);
        assert!(labels[0].contains("first-request"));
        assert!(labels[0].contains("node-a"));
        Journal::open(path)?.review("first-request", "node-a", "trusted-key", &caller())?;
        Journal::open(path)?
            .begin(entry("new-intent", "node-a", "trusted-key"))?
            .settled()?;
        assert!(Journal::open(path)?.labels(&caller()).is_empty());
        Ok(())
    }

    #[test]
    fn re_enrollment_and_key_rotation_keep_old_receipts_without_transferring_ownership()
    -> Result<(), Box<dyn std::error::Error>> {
        let profile = tempfile::tempdir()?;
        let path = profile.path();
        let mut journal = Journal::open(path)?;
        let mut legacy = entry("old-format", "node-a", "trusted-key");
        legacy.caller = None;
        journal.entries.push(legacy);
        journal.save()?;
        drop(journal);

        drop(Journal::open(path)?.begin(entry("old-caller", "node-a", "trusted-key"))?);
        for fresh in [
            Caller {
                node: caller().node,
                key_fingerprint: "rotated-key".into(),
            },
            Caller {
                node: "new-caller".into(),
                key_fingerprint: caller().key_fingerprint,
            },
        ] {
            let labels = Journal::open(path)?.labels(&fresh);
            assert!(
                labels
                    .iter()
                    .any(|label| label.contains("legacy") && label.contains("unknown caller"))
            );
            assert!(
                labels
                    .iter()
                    .any(|label| label.contains("different enrolled caller"))
            );
            assert!(!labels.iter().any(|label| label.contains("old-caller")));
            assert!(
                Journal::open(path)?
                    .review("old-caller", "node-a", "trusted-key", &fresh)
                    .is_err()
            );
            assert!(
                Journal::open(path)?
                    .review("old-format", "node-a", "trusted-key", &fresh)
                    .is_err()
            );

            let mut independent = entry("independent", "node-a", "trusted-key");
            independent.caller = Some(fresh);
            Journal::open(path)?.begin(independent)?.settled()?;
        }
        assert!(
            Journal::open(path)?
                .labels(&caller())
                .iter()
                .any(|label| label.contains("old-caller"))
        );
        assert!(
            Journal::open(path)?
                .review("old-format", "node-a", "trusted-key", &caller())
                .is_err()
        );
        Ok(())
    }
}
