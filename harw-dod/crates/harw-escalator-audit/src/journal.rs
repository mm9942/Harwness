//! The read side of the Escalator's durable approval journal schema.
//!
//! Audit reads and exact recovery share the deployed owner's lock.

use std::fs::File;
use std::io::{self, Read as _};
use std::os::fd::AsFd as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::Path;

use harw_dod_sentinel::spool::SpoolId;
use harw_dod_warden_proto::{AuthorizationBody, WardenAction};
use harw_fsutil::{
    AtomicWriteOptions, OpenMode, open_beneath, same_file_at, write_atomic_at_with_outcome,
};
use harw_types::dod_audit::{DefenseAction, DefenseAudit, DefenseAuditRow, DefenseOutcome};
use harw_types::{ContentDigest, FindingId};
use jiff::Timestamp;
use rustix::fs::{Dir, FlockOperation, flock};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

const MAX_APPROVALS: usize = 256;
const MAX_RECORD_BYTES: u64 = 8192;
const RETIRED_RECEIPTS: usize = 32;
const FLOOR: &str = "retired-through";
const LOCK: &str = "owner.lock";

#[derive(Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Entry {
    spool_id: String,
    proposal: Proposal,
    #[serde(rename = "policy_digest")]
    _policy_digest: ContentDigest,
    #[serde(rename = "requester_uid")]
    _requester_uid: u32,
    #[serde(rename = "requester_pid")]
    _requester_pid: u32,
    #[serde(rename = "requester_start_ticks")]
    _requester_start_ticks: u64,
    #[serde(rename = "authentication")]
    _authentication: Authentication,
    #[serde(rename = "administrator_uid")]
    _administrator_uid: Option<u32>,
    pub(super) authorization: AuthorizationBody,
    pub(super) submission_started: bool,
    pub(super) outcome: DefenseOutcome,
    #[serde(default)]
    pub(super) hold_settled: bool,
}

impl Entry {
    pub(super) fn record_digest(&self) -> ContentDigest {
        self.proposal.record_digest
    }
}

#[derive(Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Authentication {
    PolkitAuthAdmin,
}

#[derive(Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Proposal {
    #[serde(rename = "digest")]
    _digest: ContentDigest,
    finding: FindingId,
    record_digest: ContentDigest,
    #[serde(rename = "rule")]
    _rule: String,
    #[serde(rename = "severity")]
    _severity: String,
    cgroup: String,
    kernel_id: u64,
    #[serde(rename = "hold_secs")]
    _hold_secs: u32,
    #[serde(rename = "expires_at")]
    _expires_at: i64,
    #[serde(default = "freeze")]
    action: DefenseAction,
    original: Option<OriginalFreeze>,
}

#[derive(Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct OriginalFreeze {
    #[serde(rename = "approval_digest")]
    _approval_digest: ContentDigest,
    #[serde(rename = "nonce")]
    _nonce: String,
    #[serde(rename = "thaw_at")]
    _thaw_at: Timestamp,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RetiredReceipt {
    #[serde(rename = "spool_id")]
    _spool_id: String,
    #[serde(rename = "requester")]
    _requester: u32,
    #[serde(default = "freeze", rename = "action")]
    _action: DefenseAction,
}

#[derive(Deserialize)]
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

fn freeze() -> DefenseAction {
    DefenseAction::Freeze
}

pub(super) struct Journal<'owner> {
    directory: &'owner File,
    uid: u32,
    owner_lock: &'owner File,
}

pub(super) fn open_owner_lock(directory: &File) -> io::Result<File> {
    open_beneath(directory.as_fd(), Path::new(LOCK), OpenMode::read_only())
}

impl<'owner> Journal<'owner> {
    pub(super) fn attach(
        directory: &'owner File,
        owner_lock: &'owner File,
        uid: u32,
    ) -> io::Result<Self> {
        let journal = Self {
            directory,
            uid,
            owner_lock,
        };
        journal.confirm_owner()?;
        // Clones of the owner's open file description retain the same lock.
        // Another process opening the same inode cannot bypass a held lock.
        flock(owner_lock, FlockOperation::NonBlockingLockExclusive)?;
        journal.confirm_owner()?;
        Ok(journal)
    }

    pub(super) fn confirm_owner(&self) -> io::Result<()> {
        let metadata = self.directory.metadata()?;
        if metadata.uid() != self.uid || metadata.mode() & 0o7777 != 0o700 {
            return Err(invalid());
        }
        check_private_file(self.owner_lock, self.uid)?;
        if !same_file_at(self.directory.as_fd(), Path::new(LOCK), self.owner_lock)? {
            return Err(invalid());
        }
        Ok(())
    }

    pub(super) fn entries(&self) -> io::Result<Vec<(String, Entry)>> {
        let mut entries = Vec::new();
        for (index, item) in Dir::read_from(self.directory)?.enumerate() {
            if index > MAX_APPROVALS * 4 + 8 {
                return Err(invalid());
            }
            let item = item?;
            let name = item.file_name().to_str().map_err(|_| invalid())?;
            let Some(stem) = name.strip_suffix(".approval") else {
                if name.ends_with(".intent") || name.ends_with(".outcome") {
                    return Err(invalid());
                }
                continue;
            };
            if entries.len() == MAX_APPROVALS * 2 {
                return Err(invalid());
            }
            let (digest, action) = stem
                .strip_suffix(".thaw")
                .map_or((stem, DefenseAction::Freeze), |digest| {
                    (digest, DefenseAction::Thaw)
                });
            let record_digest: ContentDigest = digest.parse().map_err(|_| invalid())?;
            if record_digest.to_string() != digest {
                return Err(invalid());
            }
            let entry = self.read::<Entry>(name)?.ok_or_else(invalid)?;
            project(&entry, record_digest, action)?;
            entries.push((name.to_owned(), entry));
        }
        entries.sort_unstable_by(|(left, _), (right, _)| left.cmp(right));
        Ok(entries)
    }

    pub(super) fn snapshot(&self) -> io::Result<DefenseAudit> {
        let rows = self
            .entries()?
            .into_iter()
            .map(|(_, entry)| DefenseAuditRow {
                record_digest: entry.proposal.record_digest,
                issued_unix: entry.authorization.issued_at.as_second(),
                action: entry.proposal.action,
                outcome: entry.outcome,
            })
            .collect();
        let retired = match self.read::<RetirementWire>(FLOOR)? {
            Some(RetirementWire::Legacy(observed)) => observed != i64::MIN,
            Some(RetirementWire::Current(retirement)) => {
                if retirement.uncertain.len() > RETIRED_RECEIPTS {
                    return Err(invalid());
                }
                retirement.observed_through != i64::MIN || !retirement.uncertain.is_empty()
            }
            None => false,
        };
        let report = DefenseAudit::capture(Timestamp::now().as_second(), retired, rows);
        Ok(report)
    }

    pub(super) fn record_reconciliation(
        &self,
        name: &str,
        expected: &Entry,
        outcome: DefenseOutcome,
        hold_settled: bool,
    ) -> io::Result<()> {
        self.confirm_owner()?;
        let current = self.read::<Entry>(name)?.ok_or_else(invalid)?;
        let outcome_is_valid = outcome == expected.outcome
            || expected.outcome == DefenseOutcome::Unresolved
                && if expected.submission_started {
                    matches!(
                        outcome,
                        DefenseOutcome::RecordedExecution | DefenseOutcome::RecordedFailure
                    )
                } else {
                    outcome == DefenseOutcome::Denied
                };
        let settling = hold_settled && !expected.hold_settled;
        if &current != expected
            || !outcome_is_valid
            || expected.hold_settled && !hold_settled
            || settling
                && !(expected.proposal.action == DefenseAction::Freeze
                    && matches!(
                        outcome,
                        DefenseOutcome::ObservedFrozen | DefenseOutcome::RecordedExecution
                    ))
        {
            return Err(invalid());
        }
        let entry = Entry {
            outcome,
            hold_settled,
            ..current
        };
        let bytes = serde_json::to_vec(&entry)?;
        if bytes.len() as u64 > MAX_RECORD_BYTES {
            return Err(invalid());
        }
        let result = write_atomic_at_with_outcome(
            self.directory.as_fd(),
            Path::new(name).as_os_str(),
            &bytes,
            AtomicWriteOptions::private(),
        )?;
        if let harw_fsutil::AtomicWriteOutcome::DurabilityUncertain(error) = result {
            // Recover the visible result only after directory durability is proven.
            self.directory.sync_all().map_err(|_| error)?;
        }
        Ok(())
    }

    fn read<T: DeserializeOwned>(&self, name: &str) -> io::Result<Option<T>> {
        let name = Path::new(name);
        let file = match open_beneath(self.directory.as_fd(), name, OpenMode::read_only()) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        check_private_file(&file, self.uid)?;
        let before = file.metadata()?;
        let mut bytes = Vec::new();
        (&file).take(MAX_RECORD_BYTES + 1).read_to_end(&mut bytes)?;
        let after = file.metadata()?;
        if bytes.len() as u64 > MAX_RECORD_BYTES
            || bytes.len() as u64 != before.len()
            || before.len() != after.len()
            || (before.ctime(), before.ctime_nsec()) != (after.ctime(), after.ctime_nsec())
            || !same_file_at(self.directory.as_fd(), name, &file)?
        {
            return Err(invalid());
        }
        serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(io::Error::other)
    }
}

fn check_private_file(file: &File, uid: u32) -> io::Result<()> {
    let metadata = file.metadata()?;
    if !metadata.is_file()
        || metadata.mode() & 0o7777 != 0o600
        || metadata.nlink() != 1
        || metadata.uid() != uid
    {
        return Err(invalid());
    }
    Ok(())
}

fn project(entry: &Entry, record_digest: ContentDigest, action: DefenseAction) -> io::Result<()> {
    if entry.proposal.record_digest != record_digest
        || SpoolId::parse(&entry.spool_id).is_none_or(|id| id.digest() != record_digest)
        || entry.authorization.finding_id != entry.proposal.finding
        || entry.authorization.target.kernel_id.get() != entry.proposal.kernel_id
        || entry.authorization.target.path.as_str() != entry.proposal.cgroup
        || entry.authorization.action.cgroup() != &entry.authorization.target.path
        || entry.proposal.action != action
        || !matches!(
            (
                action,
                &entry.authorization.action,
                &entry.proposal.original
            ),
            (
                DefenseAction::Freeze,
                WardenAction::FreezeCgroup { .. },
                None
            ) | (
                DefenseAction::Thaw,
                WardenAction::ThawCgroup { .. },
                Some(_)
            )
        )
        || (!entry.submission_started
            && !matches!(
                entry.outcome,
                DefenseOutcome::Denied | DefenseOutcome::Unresolved
            ))
    {
        return Err(invalid());
    }
    Ok(())
}

fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "invalid private Escalator approval journal",
    )
}
