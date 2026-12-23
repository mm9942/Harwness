//! The one private file with requests, decisions, default durations and
//! permanent approvals.
//!
//! Readers take no lock, because every write replaces the file at once. A
//! damaged file is reported and never rewritten. Only a write whose outcome is
//! uncertain answers `Storage`; every refusal before it uses another error.

use std::{
    collections::HashSet,
    ffi::OsStr,
    fs::{File, TryLockError},
    io::{self, Read as _},
    num::NonZeroU64,
    os::{fd::AsFd as _, unix::fs::MetadataExt as _},
    path::{Path, PathBuf},
    time::Duration,
};

use harw_fsutil::{
    AtomicWriteOptions, AtomicWriteOutcome, OpenMode, ensure_private_regular, open_beneath,
    same_file_at, write_atomic_at_with_outcome,
};
use harw_protocol::{
    device_access::{Choice, End, Enrollment, Kind, RequestId, Row, State, Term},
    uia::AssistantInstanceKey,
};
use harw_session_host::HostError;
use harw_types::{ContentDigest, DeviceId, PermissionTier};
use serde::{Deserialize, Serialize};

use super::{changed, terms::key_code};
use crate::{personal_uia_grant::ReviewedGrant, personal_uia_provision::open_private};

const FILE: &str = "device-access-v1.json";
const LOCK: &str = "device-access-v1.lock";
const WORKER_LOCK: &str = "device-access-worker.lock";

const VERSION: u8 = 1;
const MAX_BYTES: u64 = 2 * 1024 * 1024;
pub(super) const MAX_OPEN: usize = 64;
const MAX_DECIDED: usize = 200;
const MAX_PERMANENT: usize = 256;
/// The first default of every role.
const DEFAULT_TERM: Term = Term::Seconds(30 * 86_400);

/// Attempts and pause for the short list lock.
const LOCK_ATTEMPTS: u32 = 20;
const LOCK_PAUSE: Duration = Duration::from_millis(5);
/// A reader can open the old file just before it is replaced.
const READ_ATTEMPTS: u32 = 5;

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Defaults {
    observer: Term,
    operator: Term,
    maintainer: Term,
}

/// One request with everything its decision is bound to.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Stored {
    pub(super) row: Row,
    pub(super) key_fingerprint: [u8; 32],
    /// End of the role when the request was made. Absent for a new device.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) role_end: Option<End>,
    /// Whether the device may answer approvals. False for a new device.
    pub(super) approvals: bool,
    /// The person the device belongs to, or will belong to after approval of a
    /// row with `needs_membership`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) user: Option<String>,
    /// Present exactly when the row contains an assistant.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) grant: Option<ReviewedGrant>,
    /// Kept only while a new device waits or is being added.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) enrollment: Option<Enrollment>,
    /// Asked for by the device itself.
    pub(super) asked: bool,
    /// The confirmation that was decided.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) review: Option<ContentDigest>,
    /// The role part of an approval is in effect.
    pub(super) role_done: bool,
}

impl Stored {
    pub(super) fn is_open(&self) -> bool {
        matches!(self.row.state, State::Open | State::Applying)
    }

    pub(super) fn is_valid(&self) -> bool {
        let row = &self.row;
        let subject = &row.subject;
        let grant = match (&self.grant, &row.assistant) {
            (Some(grant), Some(assistant)) => {
                grant.instance.instance_id == assistant.instance
                    && grant.device == subject.device
                    && grant.node == subject.node
                    && grant.key_fingerprint == self.key_fingerprint
                    && self.user.as_ref() == Some(&grant.instance.scope.user_id)
                    && row.needs_membership == grant.membership_revision.is_none()
            }
            (None, None) => !row.needs_membership,
            _ => false,
        };
        let join = row.kind == Kind::Join;
        let enrollment = self
            .enrollment
            .as_ref()
            .map_or(!join || !self.is_open(), |new| {
                join && self.is_open() && new.validate().is_ok() && new.node == subject.node
            });
        row.validate().is_ok()
            && self.key_fingerprint != [0; 32]
            && subject.key_code == key_code(&self.key_fingerprint)
            && self.role_end.is_some() != join
            && row.current_role.is_some() != join
            && self.review.is_some() == row.decision.is_some()
            && (!self.role_done
                || (matches!(row.kind, Kind::Role | Kind::Join) && row.decision.is_some()))
            && grant
            && enrollment
    }
}

/// The explicit choice to let one device without the Owner role keep one grant
/// until it is revoked. It counts only for exactly this grant revision, key and
/// role, and never replaces the requirements of a single right.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Permanent {
    pub(crate) device: DeviceId,
    pub(crate) key_fingerprint: [u8; 32],
    pub(crate) instance: AssistantInstanceKey,
    pub(crate) role: PermissionTier,
    pub(crate) grant_revision: NonZeroU64,
}

impl Permanent {
    fn same_grant(&self, other: &Self) -> bool {
        self.device == other.device
            && self.instance == other.instance
            && self.grant_revision == other.grant_revision
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Book {
    version: u8,
    /// Revision of the default durations.
    pub(super) revision: u64,
    defaults: Defaults,
    /// Undecided and approved but not yet applied rows, oldest first.
    pub(super) open: Vec<Stored>,
    /// Closed rows, oldest first.
    pub(super) decided: Vec<Stored>,
    pub(super) permanent: Vec<Permanent>,
}

impl Default for Book {
    fn default() -> Self {
        Self {
            version: VERSION,
            revision: 0,
            defaults: Defaults {
                observer: DEFAULT_TERM,
                operator: DEFAULT_TERM,
                maintainer: DEFAULT_TERM,
            },
            open: Vec::new(),
            decided: Vec::new(),
            permanent: Vec::new(),
        }
    }
}

impl Book {
    /// An Owner device keeps its rights until revoked, whatever is stored.
    pub(super) fn default_term(&self, role: PermissionTier) -> Term {
        match role {
            PermissionTier::Observer => self.defaults.observer,
            PermissionTier::Operator => self.defaults.operator,
            PermissionTier::Maintainer => self.defaults.maintainer,
            PermissionTier::Owner => Term::UntilRevoked,
        }
    }

    pub(super) fn default_terms(&self) -> Vec<(PermissionTier, Term)> {
        [
            PermissionTier::Observer,
            PermissionTier::Operator,
            PermissionTier::Maintainer,
        ]
        .map(|role| (role, self.default_term(role)))
        .to_vec()
    }

    pub(super) fn set_default(
        &mut self,
        role: PermissionTier,
        term: Term,
        revision: u64,
    ) -> Result<(), HostError> {
        if self.revision != revision {
            return Err(changed());
        }
        let slot = match role {
            PermissionTier::Observer => &mut self.defaults.observer,
            PermissionTier::Operator => &mut self.defaults.operator,
            PermissionTier::Maintainer => &mut self.defaults.maintainer,
            PermissionTier::Owner => {
                return Err(HostError::Denied(
                    "an owner device has no default duration".into(),
                ));
            }
        };
        *slot = term;
        self.revision = self.revision.checked_add(1).ok_or_else(changed)?;
        Ok(())
    }

    pub(super) fn rows(&self) -> impl Iterator<Item = &Stored> {
        self.open.iter().chain(&self.decided)
    }

    pub(super) fn find(&self, id: &RequestId) -> Option<&Stored> {
        self.rows().find(|stored| stored.row.id == *id)
    }

    /// Change one row that is not closed yet. This is the only place that
    /// raises a row revision. A row closed by the change leaves the open ones.
    pub(super) fn change(
        &mut self,
        id: &RequestId,
        edit: impl FnOnce(&mut Stored),
    ) -> Result<Stored, HostError> {
        let at = self
            .open
            .iter()
            .position(|stored| stored.row.id == *id)
            .ok_or_else(changed)?;
        let mut next = self.open.remove(at);
        let before = next.row.clone();
        edit(&mut next);
        if next.row != before {
            next.row.revision = before.revision.checked_add(1).ok_or_else(changed)?;
        }
        if next.is_open() {
            self.open.insert(at, next.clone());
        } else {
            next.enrollment = None;
            self.decided.push(next.clone());
            let surplus = self.decided.len().saturating_sub(MAX_DECIDED);
            self.decided.drain(..surplus);
        }
        Ok(next)
    }

    fn is_valid(&self) -> bool {
        let mut ids = HashSet::new();
        let defaults = &self.defaults;
        self.version == VERSION
            && [defaults.observer, defaults.operator, defaults.maintainer]
                .iter()
                .all(|term| term.validate().is_ok())
            && self.open.len() <= MAX_OPEN
            && self.decided.len() <= MAX_DECIDED
            && self.permanent.len() <= MAX_PERMANENT
            && self.open.iter().all(Stored::is_open)
            && !self.decided.iter().any(Stored::is_open)
            && self
                .rows()
                .all(|stored| stored.is_valid() && ids.insert(&stored.row.id))
            && self.permanent.iter().enumerate().all(|(at, entry)| {
                entry.role != PermissionTier::Owner
                    && entry.key_fingerprint != [0; 32]
                    && entry.instance.scope.validate().is_ok()
                    && !self
                        .permanent
                        .iter()
                        .take(at)
                        .any(|other| other.same_grant(entry))
            })
    }
}

/// Whether the choice contains an assistant access.
pub(super) fn has_assistant(choice: &Choice) -> bool {
    matches!(choice, Choice::Approve(approval) if approval.assistant.is_some())
}

fn damaged() -> HostError {
    HostError::Denied("the device access list is unreadable or damaged".into())
}

fn busy() -> HostError {
    HostError::Busy("the device access list is busy".into())
}

/// Changes with every replacement of the file.
pub(super) type Identity = (u64, u64, i64, i64, u64);

#[derive(Clone)]
pub(super) struct Ledger {
    remote_dir: PathBuf,
}

impl Ledger {
    pub(super) fn new(remote_dir: &Path) -> Self {
        Self {
            remote_dir: remote_dir.to_path_buf(),
        }
    }

    /// The last complete list. A missing file is an empty list with defaults.
    ///
    /// # Errors
    /// `Denied` when the list cannot be read in full, `Busy` when it is being
    /// replaced again and again.
    pub(super) fn load(&self) -> Result<Book, HostError> {
        read(&open_private(&self.remote_dir).map_err(|_| damaged())?)
    }

    /// Change the list once under its short lock and write it only if it
    /// differs. Take no policy, membership or grant lock in `change`.
    ///
    /// # Errors
    /// Passes a refusal of `change` through. `Storage` only when the new list
    /// may have been written.
    pub(super) fn update<T>(
        &self,
        change: impl FnOnce(&mut Book) -> Result<T, HostError>,
    ) -> Result<T, HostError> {
        let dir = open_private(&self.remote_dir).map_err(|_| damaged())?;
        let _lock = lock(&dir)?;
        let before = read(&dir)?;
        let mut book = before.clone();
        let value = change(&mut book)?;
        if book == before {
            return Ok(value);
        }
        let unusable = || HostError::Denied("the device access list cannot take this entry".into());
        if !book.is_valid() {
            return Err(unusable());
        }
        let bytes = serde_json::to_vec(&book).map_err(|_| unusable())?;
        if bytes.len() as u64 > MAX_BYTES {
            return Err(unusable());
        }
        match write_atomic_at_with_outcome(
            dir.as_fd(),
            OsStr::new(FILE),
            &bytes,
            AtomicWriteOptions::private(),
        ) {
            Ok(AtomicWriteOutcome::Committed) => Ok(value),
            Ok(AtomicWriteOutcome::DurabilityUncertain(_)) => Err(HostError::Storage(
                "the device access list may not have been saved".into(),
            )),
            // An error means that the old list is still in place.
            Err(_) => Err(HostError::Denied(
                "the device access list cannot be written".into(),
            )),
        }
    }

    /// `None` while there is no list.
    pub(super) fn identity(&self) -> Option<Identity> {
        let metadata = std::fs::symlink_metadata(self.remote_dir.join(FILE)).ok()?;
        Some((
            metadata.dev(),
            metadata.ino(),
            metadata.ctime(),
            metadata.ctime_nsec(),
            metadata.len(),
        ))
    }
}

fn read(dir: &File) -> Result<Book, HostError> {
    for _ in 0..READ_ATTEMPTS {
        match read_bytes(dir).map_err(|_| damaged())? {
            Content::Missing => return Ok(Book::default()),
            Content::Replaced => {}
            Content::Complete(bytes) => {
                return serde_json::from_slice::<Book>(&bytes)
                    .ok()
                    .filter(Book::is_valid)
                    .ok_or_else(damaged);
            }
        }
    }
    Err(busy())
}

enum Content {
    Missing,
    /// The opened file was replaced by a newer list.
    Replaced,
    Complete(Vec<u8>),
}

fn read_bytes(dir: &File) -> io::Result<Content> {
    let path = Path::new(FILE);
    let file = match open_beneath(dir.as_fd(), path, OpenMode::read_only()) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Content::Missing),
        Err(error) => return Err(error),
    };
    ensure_private_regular(&file)?;
    let mut bytes = Vec::new();
    (&file).take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
    match file.metadata()?.nlink() {
        0 => return Ok(Content::Replaced),
        1 if bytes.len() as u64 <= MAX_BYTES => {}
        _ => return Err(io::ErrorKind::InvalidData.into()),
    }
    match same_file_at(dir.as_fd(), path, &file) {
        Ok(true) => Ok(Content::Complete(bytes)),
        Ok(false) => Ok(Content::Replaced),
        Err(error) => Err(error),
    }
}

fn open_lock(dir: &File, name: &str) -> io::Result<File> {
    let file = open_beneath(
        dir.as_fd(),
        Path::new(name),
        OpenMode {
            create: true,
            mode: 0o600,
            ..OpenMode::read_write()
        },
    )?;
    require_lock_file(&file)?;
    Ok(file)
}

fn require_lock_file(file: &File) -> io::Result<()> {
    ensure_private_regular(file)?;
    if file.metadata()?.nlink() != 1 {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(())
}

fn lock(dir: &File) -> Result<File, HostError> {
    let file = open_lock(dir, LOCK).map_err(|_| damaged())?;
    for _ in 0..LOCK_ATTEMPTS {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(TryLockError::WouldBlock) => std::thread::sleep(LOCK_PAUSE),
            Err(TryLockError::Error(_)) => return Err(damaged()),
        }
    }
    Err(busy())
}

/// Held by the one process that applies decisions. Released on drop.
pub(crate) struct WorkerLock(#[allow(dead_code, reason = "holds the lock")] File);

fn worker_error() -> HostError {
    HostError::Denied("the device access worker lock is unusable".into())
}

/// Whether a gateway that applies decisions is running for this directory.
///
/// # Errors
/// Reports an unusable lock file, never as "not running".
pub(crate) fn worker_running(remote_dir: &Path) -> Result<bool, HostError> {
    let dir = open_private(remote_dir).map_err(|_| worker_error())?;
    let file = match open_beneath(dir.as_fd(), Path::new(WORKER_LOCK), OpenMode::read_only()) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(_) => return Err(worker_error()),
    };
    require_lock_file(&file).map_err(|_| worker_error())?;
    match file.try_lock_shared() {
        Ok(()) => Ok(false),
        Err(TryLockError::WouldBlock) => Ok(true),
        Err(TryLockError::Error(_)) => Err(worker_error()),
    }
}

/// Become the one process that applies decisions, or `None` while another one
/// is. Never waits.
///
/// # Errors
/// Reports an unusable lock file.
pub(crate) fn take_worker_lock(remote_dir: &Path) -> Result<Option<WorkerLock>, HostError> {
    let dir = open_private(remote_dir).map_err(|_| worker_error())?;
    let file = open_lock(&dir, WORKER_LOCK).map_err(|_| worker_error())?;
    match file.try_lock() {
        Ok(()) => Ok(Some(WorkerLock(file))),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(_)) => Err(worker_error()),
    }
}
