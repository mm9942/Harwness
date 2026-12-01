//! Private, restartable approval journal. A durable intent consumes the approval.

use std::fs::File;
use std::io::{self, Read, Write};

use harw_dod_sentinel::spool::SpoolId;
use harw_dod_warden_proto::AuthorizationBody;
use harw_types::ContentDigest;
use rustix::fs::{AtFlags, Dir, Mode, OFlags, RenameFlags, openat, renameat_with, unlinkat};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use crate::wire::{Outcome, Proposal};

const MAX_APPROVALS: usize = 256;
const MAX_BYTES: u64 = 8192;
const RETENTION_SECS: i64 = 900;
const FLOOR: &str = "retired-through";

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Authentication {
    /// The action requires administrator authentication. pkcheck returns a direct
    /// decision and does not report which administrator authenticated.
    PolkitAuthAdmin,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Entry {
    pub spool_id: String,
    pub proposal: Proposal,
    pub policy_digest: ContentDigest,
    pub requester_uid: u32,
    pub requester_pid: u32,
    pub requester_start_ticks: u64,
    pub authentication: Authentication,
    pub administrator_uid: Option<u32>,
    pub authorization: AuthorizationBody,
    pub submission_started: bool,
    pub outcome: Outcome,
}

pub(super) struct Journal {
    directory: File,
}

impl Journal {
    pub(super) fn new(directory: File) -> Self {
        Self { directory }
    }

    pub(super) fn get(&self, digest: ContentDigest) -> io::Result<Option<Entry>> {
        let entry: Option<Entry> = self.read(&entry_name(digest))?;
        if entry.as_ref().is_some_and(|entry| {
            entry.proposal.record_digest != digest.to_string()
                || SpoolId::parse(&entry.spool_id).is_none_or(|id| id.digest() != digest)
                || entry.authorization.finding_id.as_str() != entry.proposal.finding
                || entry.authorization.target.kernel_id.get() != entry.proposal.kernel_id
                || entry.authorization.target.path.as_str() != entry.proposal.cgroup
        }) {
            return Err(invalid());
        }
        Ok(entry)
    }

    /// Reopen existing records at startup and preserve the original authorization.
    pub(super) fn entries(&self) -> io::Result<Vec<(ContentDigest, Entry)>> {
        let mut entries = Vec::new();
        for (index, item) in Dir::read_from(&self.directory)?.enumerate() {
            if index > MAX_APPROVALS * 2 + 8 {
                return Err(invalid());
            }
            let item = item?;
            let name = item.file_name().to_str().map_err(|_| invalid())?;
            let Some(digest) = name.strip_suffix(".approval") else {
                // Do not admit further enforcement over pre-release two-file journals.
                if name.ends_with(".intent") || name.ends_with(".outcome") {
                    return Err(invalid());
                }
                continue;
            };
            if entries.len() == MAX_APPROVALS {
                return Err(invalid());
            }
            let digest = digest.parse().map_err(|_| invalid())?;
            let entry = self.get(digest)?.ok_or_else(invalid)?;
            entries.push((digest, entry));
        }
        Ok(entries)
    }

    pub(super) fn prepare(&self, now: i64, observed_at: i64) -> io::Result<bool> {
        let entries = self.entries()?;
        let old_floor = self.read::<i64>(FLOOR)?.unwrap_or(i64::MIN);
        let older_than = now.saturating_sub(RETENTION_SECS);
        let retire: Vec<_> = entries
            .iter()
            .filter(|(_, entry)| {
                entry.outcome != Outcome::Unresolved
                    && entry.authorization.target.first_seen.as_second() < older_than
            })
            .collect();
        let floor = retire.iter().fold(old_floor, |floor, (_, entry)| {
            floor.max(entry.authorization.target.first_seen.as_second())
        });
        if floor > old_floor {
            // Write the replay fence before pruning. A later clock rollback
            // cannot re-admit a previously retired source observation.
            self.write(FLOOR, &floor, false)?;
        }
        for (digest, _) in &retire {
            unlinkat(&self.directory, entry_name(*digest), AtFlags::empty())?;
        }
        if !retire.is_empty() {
            self.directory.sync_all()?;
        }
        Ok(observed_at > floor && entries.len() - retire.len() < MAX_APPROVALS)
    }

    /// Publish once before any signing or submission.
    pub(super) fn begin(&self, digest: ContentDigest, entry: &Entry) -> io::Result<()> {
        if entry.outcome != Outcome::Unresolved || entry.submission_started {
            return Err(invalid());
        }
        self.write(&entry_name(digest), entry, true)
    }

    /// Commits the only possible submission opportunity before any signing.
    pub(super) fn mark_submission(&self, digest: ContentDigest) -> io::Result<()> {
        let mut entry = self.get(digest)?.ok_or_else(invalid)?;
        if entry.outcome != Outcome::Unresolved || entry.submission_started {
            return Err(invalid());
        }
        entry.submission_started = true;
        self.write(&entry_name(digest), &entry, false)
    }

    /// Reconcile or finish an existing intent without accepting another authorization.
    pub(super) fn finish(&self, digest: ContentDigest, outcome: Outcome) -> io::Result<()> {
        let mut entry = self.get(digest)?.ok_or_else(invalid)?;
        if entry.outcome == outcome {
            return Ok(());
        }
        if entry.outcome != Outcome::Unresolved
            || (!entry.submission_started && outcome != Outcome::Denied)
        {
            return Err(invalid());
        }
        entry.outcome = outcome;
        self.write(&entry_name(digest), &entry, false)
    }

    fn read<T: DeserializeOwned>(&self, name: &str) -> io::Result<Option<T>> {
        let file = match openat(
            &self.directory,
            name,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        ) {
            Ok(file) => File::from(file),
            Err(error) if error == rustix::io::Errno::NOENT => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        use std::os::unix::fs::MetadataExt;
        let meta = file.metadata()?;
        if !meta.is_file()
            || meta.mode() & 0o7777 != 0o600
            || meta.nlink() != 1
            || meta.uid() != rustix::process::geteuid().as_raw()
        {
            return Err(invalid());
        }
        let mut bytes = Vec::new();
        file.take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_BYTES {
            return Err(invalid());
        }
        serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(io::Error::other)
    }

    fn write(&self, name: &str, value: &impl Serialize, exclusive: bool) -> io::Result<()> {
        let bytes = serde_json::to_vec(value)?;
        if bytes.len() as u64 > MAX_BYTES {
            return Err(invalid());
        }
        let temporary = format!("{name}.tmp");
        match unlinkat(&self.directory, &temporary, AtFlags::empty()) {
            Ok(()) | Err(rustix::io::Errno::NOENT) => (),
            Err(error) => return Err(error.into()),
        }
        let mut file = File::from(openat(
            &self.directory,
            &temporary,
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        )?);
        file.write_all(&bytes)?;
        file.sync_all()?;
        let flags = if exclusive {
            RenameFlags::NOREPLACE
        } else {
            RenameFlags::empty()
        };
        renameat_with(&self.directory, &temporary, &self.directory, name, flags)?;
        self.directory.sync_all()
    }
}

fn entry_name(digest: ContentDigest) -> String {
    format!("{digest}.approval")
}

fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "invalid private approval ledger",
    )
}

#[cfg(test)]
#[path = "journal_tests.rs"]
mod tests;
