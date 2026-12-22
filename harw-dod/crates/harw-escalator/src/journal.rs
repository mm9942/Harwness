//! Private, restartable approval journal. A durable intent consumes the approval.

use std::cell::Cell;
use std::fs::File;
use std::io::{self, Read, Write};

use harw_dod_sentinel::spool::SpoolId;
use harw_dod_warden_proto::{AuthorizationBody, TimedFreezeStatus};
use harw_types::ContentDigest;
use rustix::fs::{AtFlags, Dir, Mode, OFlags, RenameFlags, openat, renameat_with, unlinkat};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use crate::wire::{Action, Outcome, Proposal};
use harw_dod_warden_proto::{WardenAction, thaw_binding};

const MAX_APPROVALS: usize = 256;
const MAX_BYTES: u64 = 8192;
const RETENTION_SECS: i64 = 900;
const UNCERTAIN_RETENTION_SECS: i64 = 86400;
const RETIRED_RECEIPTS: usize = 32;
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
    #[serde(default)]
    pub hold_settled: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct JournalKey {
    pub digest: ContentDigest,
    pub action: Action,
}

impl Entry {
    pub(super) fn holds_original(&self) -> bool {
        self.proposal.action.is_freeze()
            && !self.hold_settled
            && matches!(
                self.outcome,
                Outcome::ObservedFrozen | Outcome::RecordedExecution
            )
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RetiredReceipt {
    spool_id: String,
    requester: u32,
    #[serde(default)]
    action: Action,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Retirement {
    observed_through: i64,
    uncertain: Vec<RetiredReceipt>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum RetirementWire {
    Current(Retirement),
    Legacy(i64),
}

pub(super) struct Journal {
    directory: File,
    audit_pending: Cell<bool>,
}

impl Journal {
    pub(super) fn new(directory: File) -> Self {
        Self {
            directory,
            audit_pending: Cell::new(true),
        }
    }

    pub(super) fn publish_audit(&self, publisher: &mut harw_escalator_audit::AuditPublisher<'_>) {
        if self.audit_pending.get() {
            if self
                .directory
                .sync_all()
                .and_then(|()| publisher.publish_current())
                .is_ok()
            {
                self.audit_pending.set(false);
            } else {
                eprintln!("harw-escalator: outcome audit export unavailable");
            }
        }
    }

    /// No approval can be in flight while the single journal owner is here.
    /// Receipt queries cannot submit an action. A failed projection is retried
    /// on the next bounded pass, without changing its last good timestamp.
    pub(super) fn maintain_audit(
        &self,
        publisher: &mut harw_escalator_audit::AuditPublisher<'_>,
        cursor: &mut Option<String>,
        republish: bool,
    ) -> io::Result<()> {
        if publisher.reconcile_active(cursor)? || republish {
            self.audit_pending.set(true);
        }
        self.publish_audit(publisher);
        Ok(())
    }

    pub(super) fn get(&self, key: JournalKey) -> io::Result<Option<Entry>> {
        let entry: Option<Entry> = self.read(&entry_name(key))?;
        if entry.as_ref().is_some_and(|entry| {
            entry.proposal.record_digest != key.digest.to_string()
                || SpoolId::parse(&entry.spool_id).is_none_or(|id| id.digest() != key.digest)
                || entry.authorization.finding_id.as_str() != entry.proposal.finding
                || entry.authorization.target.kernel_id.get() != entry.proposal.kernel_id
                || entry.authorization.target.path.as_str() != entry.proposal.cgroup
                || entry.authorization.action.cgroup() != &entry.authorization.target.path
                || entry.proposal.action != key.action
                || !matches!(
                    (
                        key.action,
                        &entry.authorization.action,
                        &entry.proposal.original
                    ),
                    (Action::Freeze, WardenAction::FreezeCgroup { .. }, None)
                        | (Action::Thaw, WardenAction::ThawCgroup { .. }, Some(_))
                )
        }) {
            return Err(invalid());
        }
        Ok(entry)
    }

    /// Reopen existing records at startup and preserve the original authorization.
    pub(super) fn entries(&self) -> io::Result<Vec<(JournalKey, Entry)>> {
        let mut entries = Vec::new();
        for (index, item) in Dir::read_from(&self.directory)?.enumerate() {
            if index > MAX_APPROVALS * 4 + 8 {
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
            if entries.len() == MAX_APPROVALS * 2 {
                return Err(invalid());
            }
            let (digest, action) = digest
                .strip_suffix(".thaw")
                .map_or((digest, Action::Freeze), |digest| (digest, Action::Thaw));
            let key = JournalKey {
                digest: digest.parse().map_err(|_| invalid())?,
                action,
            };
            let entry = self.get(key)?.ok_or_else(invalid)?;
            entries.push((key, entry));
        }
        Ok(entries)
    }

    pub(super) fn prepare(&self, now: i64, observed_at: i64, action: Action) -> io::Result<bool> {
        let entries = self.entries()?;
        let mut retirement = self.retirement()?;
        let older_than = now.saturating_sub(RETENTION_SECS);
        let uncertain_until = now.saturating_sub(UNCERTAIN_RETENTION_SECS);
        let expired = |entry: &Entry| {
            if entry.outcome == Outcome::Unresolved {
                entry.authorization.expires_at.as_second() < uncertain_until
            } else {
                entry.authorization.target.first_seen.as_second() < older_than
                    && !entry.holds_original()
            }
        };
        let mut retire: Vec<_> = entries
            .iter()
            .filter(|(key, entry)| {
                expired(entry)
                    && (key.action.is_freeze()
                        || !entries.iter().any(|(original, row)| {
                            original.digest == key.digest
                                && original.action.is_freeze()
                                && !expired(row)
                        }))
            })
            .collect();
        if !retire.is_empty() {
            retire.sort_unstable_by(|(_, a), (_, b)| {
                a.authorization
                    .expires_at
                    .cmp(&b.authorization.expires_at)
                    .then_with(|| a.spool_id.cmp(&b.spool_id))
            });
            for (key, entry) in &retire {
                retirement.observed_through = retirement
                    .observed_through
                    .max(entry.authorization.target.first_seen.as_second());
                if entry.outcome == Outcome::Unresolved {
                    // A previous crash may have left both a tombstone and
                    // its original entry. Keep one exact recipient receipt.
                    retirement
                        .uncertain
                        .retain(|row| row.spool_id != entry.spool_id || row.action != key.action);
                    retirement.uncertain.push(RetiredReceipt {
                        spool_id: entry.spool_id.clone(),
                        requester: entry.requester_uid,
                        action: key.action,
                    });
                }
            }
            let excess = retirement.uncertain.len().saturating_sub(RETIRED_RECEIPTS);
            retirement.uncertain.drain(..excess);
            // Write the replay fence before pruning. A later clock rollback
            // cannot re-admit a previously retired source observation.
            self.write(FLOOR, &retirement, false)?;
        }
        for (digest, _) in &retire {
            unlinkat(&self.directory, entry_name(*digest), AtFlags::empty())?;
        }
        if !retire.is_empty() {
            self.directory.sync_all()?;
        }
        let count = entries
            .iter()
            .filter(|(key, _)| key.action == action)
            .count()
            - retire
                .iter()
                .filter(|(key, _)| key.action == action)
                .count();
        Ok(
            (!action.is_freeze() || observed_at > retirement.observed_through)
                && count < MAX_APPROVALS,
        )
    }

    fn retirement(&self) -> io::Result<Retirement> {
        let stored = self.read::<RetirementWire>(FLOOR)?;
        let result = match stored {
            Some(RetirementWire::Current(retirement)) => retirement,
            Some(RetirementWire::Legacy(observed_through)) => Retirement {
                observed_through,
                uncertain: Vec::new(),
            },
            None => Retirement {
                observed_through: i64::MIN,
                uncertain: Vec::new(),
            },
        };
        if result.uncertain.len() > RETIRED_RECEIPTS {
            return Err(invalid());
        }
        Ok(result)
    }

    pub(super) fn retired_unresolved(
        &self,
        spool_id: &str,
        requester: u32,
        action: Action,
    ) -> io::Result<bool> {
        Ok(self.retirement()?.uncertain.iter().any(|receipt| {
            receipt.requester == requester
                && receipt.spool_id == spool_id
                && receipt.action == action
        }))
    }

    /// Publish once before any signing or submission.
    pub(super) fn begin(&self, digest: JournalKey, entry: &Entry) -> io::Result<()> {
        if entry.outcome != Outcome::Unresolved || entry.submission_started {
            return Err(invalid());
        }
        self.write(&entry_name(digest), entry, true)
    }

    /// Commits the only possible submission opportunity before any signing.
    pub(super) fn mark_submission(&self, digest: JournalKey) -> io::Result<()> {
        let mut entry = self.get(digest)?.ok_or_else(invalid)?;
        if entry.outcome != Outcome::Unresolved || entry.submission_started {
            return Err(invalid());
        }
        entry.submission_started = true;
        self.write(&entry_name(digest), &entry, false)
    }

    /// Reconcile or finish an existing intent without accepting another authorization.
    pub(super) fn finish(&self, digest: JournalKey, outcome: Outcome) -> io::Result<()> {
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

    pub(super) fn apply_hold_status(
        &self,
        digest: ContentDigest,
        original_approval: &str,
        original_nonce: &str,
        status: TimedFreezeStatus,
    ) -> io::Result<()> {
        if !matches!(
            status,
            TimedFreezeStatus::Released | TimedFreezeStatus::Dropped | TimedFreezeStatus::Settled
        ) {
            return Ok(());
        }
        let key = JournalKey {
            digest,
            action: Action::Freeze,
        };
        let Some(mut entry) = self.get(key)? else {
            return Ok(());
        };
        if entry.proposal.digest != original_approval
            || thaw_binding::nonce_hex(&entry.authorization.nonce) != original_nonce
        {
            return Err(invalid());
        }
        if entry.holds_original() {
            entry.hold_settled = true;
            self.write(&entry_name(key), &entry, false)?;
        }
        Ok(())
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
        self.audit_pending.set(true);
        self.directory.sync_all()
    }
}

fn entry_name(key: JournalKey) -> String {
    let digest = key.digest;
    match key.action {
        Action::Freeze => format!("{digest}.approval"),
        Action::Thaw => format!("{digest}.thaw.approval"),
    }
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
