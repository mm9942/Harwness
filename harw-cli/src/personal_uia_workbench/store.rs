//! Single commit point for private notes, research topics, reviewed calendar,
//! watches and publication receipts. The small cleartext routing prefix
//! contains only a revision, device ID and next UTC wake, and the devices with
//! running watches. It is authenticated with the encrypted body and never
//! grants authority. A sweep can skip idle notebooks without decrypting notes
//! or touching AuthHub.

use std::{
    collections::BTreeSet,
    ffi::OsStr,
    fs::File,
    io::{self, Read},
    num::NonZeroU64,
    os::{fd::AsFd as _, unix::fs::MetadataExt as _},
    path::Path,
};

use harw_fsutil::{
    AtomicWriteOptions, AtomicWriteOutcome, EntryType, OpenMode, atomic::write_atomic_at_checked,
    ensure_private_regular, entry_type_at, open_beneath, same_file_at,
};
use harw_knowledge::workbench::{
    assistant::{AssistantScope, Notebook},
    topic::Availability,
};
use harw_ops::workbench::{
    agenda::{
        Action, Agenda, Binding, Entry, MAX_ACTIVE, MAX_SCHEDULES, MAX_SURVEY_BYTES,
        MAX_WAKE_BYTES, Notification, Status,
    },
    watch::Watch,
};
use harw_protocol::uia::AssistantWatchStatus;
use harw_session_host::{
    HostError,
    uia_catalog::{PersonalUiaCatalog, PersonalUiaRecord},
    uia_grants::PersonalUiaGrantState,
};
use harw_types::{ContentDigest, DeviceId, WorkId};
use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use crate::{
    personal_uia_grant::Target,
    personal_uia_lifecycle::retirement::{
        Found, Holding, OpenWorkState, WorkItem, WorkKind, unfinished_jobs,
    },
    personal_uia_memory::custody,
    personal_uia_provision::open_private,
};

use super::unavailable;

const DATA: &str = "personal-notebook.v1";
const LOCK: &str = ".personal-notebook.lock";
const PURPOSE: &str = "workbench";
const MAX_ROUTING: usize = 8192;
const MAX_BODY: usize = 8 * 1024 * 1024;
const MAX_FILE: usize = 4 * MAX_BODY + 64 * 1024;
pub(super) const MAX_DEVICES: usize = 8;
const RETAINED_SCHEDULES: usize = 64;
const SETTLED_AFTER: SignedDuration = SignedDuration::from_secs(48 * 60 * 60);

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Wake {
    device: DeviceId,
    at: Timestamp,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Header {
    version: u8,
    revision: u64,
    wake: Vec<Wake>,
    /// Devices whose watches need the next pass.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    watching: Vec<DeviceId>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct State {
    pub(super) notes: Notebook,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) setup_proposal: Option<super::setup::Pending>,
    /// Enrollments that may read the setup plan, until each one is revoked.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) setup_steps: Vec<ContentDigest>,
    pub(super) agenda: Agenda,
    pub(super) enrolled: Vec<Binding>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) sharing: Vec<Sharing>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) planning: Vec<super::planning::Grant>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) scheduling: Vec<super::scheduling::Grant>,
    #[serde(default, skip_serializing_if = "super::diagnosis::History::empty")]
    pub(super) diagnosis: super::diagnosis::History,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) watches: Vec<Watch>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Sharing {
    pub(super) binding: Binding,
    pub(super) revision: std::num::NonZeroU64,
    pub(super) writable: bool,
}

impl State {
    fn valid_sharing(&self, revision: u64) -> bool {
        super::scheduling::valid(self, revision)
            && super::planning::valid(&self.planning, &self.enrolled, revision)
            && super::watches::valid(self, revision)
            && self.sharing.len() <= self.enrolled.len()
            && self.sharing.iter().enumerate().all(|(index, share)| {
                share.revision.get() <= revision
                    && share.revision.get() > share.binding.enrollment
                    && self.enrolled.contains(&share.binding)
                    && !self.sharing[..index]
                        .iter()
                        .any(|other| other.binding.device == share.binding.device)
            })
    }

    fn wake(&self) -> Vec<Wake> {
        self.enrolled
            .iter()
            .filter_map(|binding| {
                let at = self
                    .agenda
                    .entries
                    .iter()
                    .filter(|row| &row.binding == binding)
                    .filter_map(|row| row.wake())
                    .min()?;
                Some(Wake {
                    device: binding.device.clone(),
                    at,
                })
            })
            .collect()
    }

    /// Devices with an active watch or an undelivered event.
    fn watching(&self) -> Vec<DeviceId> {
        self.enrolled
            .iter()
            .filter(|binding| {
                self.watches.iter().any(|watch| {
                    &watch.binding == *binding
                        && (watch.status == AssistantWatchStatus::Active
                            || !watch.pending.is_empty())
                })
            })
            .map(|binding| binding.device.clone())
            .collect()
    }

    /// Follow withdrawn and removed runs in the research topics. Running in
    /// every save, it puts the mark into the same commit as its cause. A
    /// revoked schedule or an ended grant does not withdraw a measurement.
    pub(super) fn settle_topics(&mut self, now: Timestamp) {
        let Self { notes, agenda, .. } = self;
        notes.settle_topic_evidence(now, |schedule, run| {
            let inbox = agenda
                .find(schedule)
                .and_then(|entry| entry.runs.iter().find(|row| &row.work_id == run))
                .map(|row| row.inbox);
            match inbox {
                None => Availability::Expired,
                Some(Notification::Withdrawn) => Availability::Withdrawn,
                Some(_) => Availability::Available,
            }
        });
    }

    /// Keep room for results and tombstones on already admitted work. An
    /// unrelated note write cannot prevent a confirmed reminder publication.
    fn remaining_space(&self) -> usize {
        let reserve = self
            .agenda
            .entries
            .iter()
            .filter(|row| row.status.active())
            .map(|row| {
                // A recurring reminder has many receipts, but none of
                // them holds evidence.
                let receipt = if row.plan.recurrence.is_some()
                    && matches!(row.plan.action, Action::Reminder)
                {
                    1024
                } else if row.plan.thinks() {
                    MAX_WAKE_BYTES
                } else if row.plan.surveys() {
                    MAX_SURVEY_BYTES
                } else {
                    4096
                };
                usize::from(row.plan.max_runs())
                    .saturating_sub(row.runs.len())
                    .saturating_mul(receipt)
            })
            .fold(0usize, usize::saturating_add);
        MAX_BODY.saturating_sub(reserve)
    }

    /// Whether further active schedules would exceed a calendar limit.
    pub(super) fn crowded(&self, incoming: usize) -> bool {
        let entries = &self.agenda.entries;
        let active = entries.iter().filter(|row| row.status.active()).count();
        entries.len().saturating_add(incoming) > MAX_SCHEDULES
            || active.saturating_add(incoming) > MAX_ACTIVE
    }

    /// Called only for a reviewed new schedule that would exceed a limit.
    /// Rows with a reservation need a job fence and are left to the local
    /// operator path. Without settled rows the calendar stays full.
    pub(super) fn make_room(&mut self, incoming: usize, now: Timestamp) {
        if !self.crowded(incoming) {
            return;
        }
        for row in &mut self.agenda.entries {
            if row.status.active()
                && now >= row.plan.expires_at
                && row.reservation.is_none()
                && !row
                    .runs
                    .iter()
                    .any(|run| run.inbox == Notification::Pending)
            {
                row.stop(Status::Expired);
            }
        }
        let total = self.agenda.entries.len().saturating_add(incoming);
        if total <= MAX_SCHEDULES {
            return;
        }
        let mut excess = total.saturating_sub(RETAINED_SCHEDULES);
        let mut removed: Vec<WorkId> = Vec::new();
        self.agenda.entries.retain(|row| {
            if excess == 0 || !settled(row, now) {
                return true;
            }
            excess -= 1;
            removed.push(row.plan.id.clone());
            false
        });
        // A scheduling grant may only list reminders that still exist.
        for grant in &mut self.scheduling {
            grant.reminders.retain(|id| !removed.contains(id));
        }
    }
}

/// Whether nothing can execute, publish, replay or display this row again.
/// Plan validation refuses a due time older than 24 hours, so after 48 hours
/// the same reviewed command cannot revive a cancelled or finished schedule.
/// A cancelled future row is kept until then. A changed source or withdrawn
/// approval that was never due is already dead. Once due, it may have left a
/// stopped trigger under the same occurrence key and waits like the others.
fn settled(row: &Entry, now: Timestamp) -> bool {
    if row.status.active() || row.reservation.is_some() || row.wake().is_some() {
        return false;
    }
    let replaceable = match &row.plan.action {
        // A consumed calendar year must stay visible to has_anniversary.
        Action::PersonaAnniversary { .. } => row.runs.is_empty(),
        // The setup projection still shows a finished current observation.
        Action::SetupHealth { .. } => now >= row.plan.expires_at,
        Action::Reminder
        | Action::Research { .. }
        | Action::Briefing { .. }
        | Action::Reflect { .. }
        | Action::Survey { .. } => true,
    };
    let last = row.runs.last().map(|run| run.completed_at);
    let boundary = match row.status {
        Status::SourceChanged | Status::Revoked => {
            last.or_else(|| (row.plan.due_at <= now).then_some(row.plan.due_at))
        }
        _ => Some(last.map_or(row.plan.due_at, |at| at.max(row.plan.due_at))),
    };
    replaceable
        && boundary.is_none_or(|at| at.checked_add(SETTLED_AFTER).is_ok_and(|end| end <= now))
}

fn routing(file: &mut File) -> Result<(Header, Vec<u8>), HostError> {
    let mut length = [0; 4];
    file.read_exact(&mut length)?;
    let len = u32::from_be_bytes(length) as usize;
    if !(1..=MAX_ROUTING).contains(&len) {
        return Err(unavailable());
    }
    let mut bytes = vec![0; len];
    file.read_exact(&mut bytes)?;
    let header: Header = serde_json::from_slice(&bytes).map_err(|_| unavailable())?;
    if header.version != 1
        || header.revision == 0
        || header.wake.len() > MAX_DEVICES
        || header.watching.len() > MAX_DEVICES
    {
        return Err(unavailable());
    }
    Ok((header, bytes))
}

fn data(dir: &File) -> Result<Option<File>, HostError> {
    let path = Path::new(DATA);
    match entry_type_at(dir.as_fd(), path)? {
        None => return Ok(None),
        Some(EntryType::File) => {}
        _ => return Err(unavailable()),
    }
    let file = open_beneath(dir.as_fd(), path, OpenMode::read_only())?;
    ensure_private_regular(&file)?;
    let meta = file.metadata()?;
    if meta.nlink() != 1 || meta.len() > MAX_FILE as u64 || !same_file_at(dir.as_fd(), path, &file)?
    {
        return Err(unavailable());
    }
    Ok(Some(file))
}

/// A routing hint only. The command path reopens the exact mounted target
/// with its live catalog, epoch, enrollment and grant before decrypting.
pub(super) fn due_devices(dir: &File, now: Timestamp) -> Result<Vec<DeviceId>, HostError> {
    let Some(mut file) = data(dir)? else {
        return Ok(Vec::new());
    };
    let (header, _) = routing(&mut file)?;
    Ok(header
        .wake
        .into_iter()
        .filter(|row| row.at <= now)
        .map(|row| row.device)
        .collect())
}

/// Also only a routing hint, see [`due_devices`]. Whether a watch is due is
/// known after decrypting.
pub(super) fn watching_devices(dir: &File) -> Result<Vec<DeviceId>, HostError> {
    let Some(mut file) = data(dir)? else {
        return Ok(Vec::new());
    };
    let (header, _) = routing(&mut file)?;
    Ok(header.watching)
}

pub(super) struct Session<'a> {
    dir: &'a File,
    lock: File,
    scope: ContentDigest,
    revision: u64,
    pub(super) state: State,
}

/// Identity of one encrypted snapshot. Pin the descriptor across a delayed
/// response to prevent inode reuse, retaining no plaintext across the wait.
pub(super) struct Snapshot {
    file: File,
    changed: (i64, i64, u64),
}

impl Snapshot {
    pub(super) fn capture(dir: &File) -> Result<Self, HostError> {
        let file = data(dir)?.ok_or(HostError::Revoked)?;
        let meta = file.metadata()?;
        Ok(Self {
            file,
            changed: (meta.ctime(), meta.ctime_nsec(), meta.len()),
        })
    }

    pub(super) fn confirm(&self, dir: &File) -> Result<(), HostError> {
        let meta = self.file.metadata()?;
        if self.changed != (meta.ctime(), meta.ctime_nsec(), meta.len())
            || meta.nlink() != 1
            || !same_file_at(dir.as_fd(), Path::new(DATA), &self.file)?
        {
            return Err(HostError::Revoked);
        }
        Ok(())
    }

    pub(super) fn hold(&self, dir: &File) -> Result<File, HostError> {
        let lock = Session::lock(dir, false)?;
        self.confirm(dir)?;
        Ok(lock)
    }
}

fn context(scope: ContentDigest, prefix: &[u8]) -> Result<Vec<u8>, HostError> {
    serde_json::to_vec(&(
        "harw.personal-uia.notebook/v1",
        scope,
        ContentDigest::of(prefix),
    ))
    .map_err(|_| unavailable())
}

impl<'a> Session<'a> {
    pub(super) fn open(dir: &'a File, scope: ContentDigest) -> Result<Self, HostError> {
        Self::open_inner(dir, scope, true)
    }

    pub(super) fn existing(dir: &'a File, scope: ContentDigest) -> Result<Option<Self>, HostError> {
        if data(dir)?.is_none() {
            return Ok(None);
        }
        Self::open_inner(dir, scope, false).map(Some)
    }

    fn lock(dir: &File, create: bool) -> Result<File, HostError> {
        let path = Path::new(LOCK);
        if entry_type_at(dir.as_fd(), path)?.is_some_and(|kind| kind != EntryType::File) {
            return Err(unavailable());
        }
        let lock = open_beneath(
            dir.as_fd(),
            path,
            OpenMode {
                create,
                ..OpenMode::read_write()
            },
        )?;
        ensure_private_regular(&lock)?;
        lock.try_lock()
            .map_err(|_| HostError::Busy("Notizbuch wird gerade geändert.".into()))?;
        if lock.metadata()?.nlink() != 1 || !same_file_at(dir.as_fd(), path, &lock)? {
            return Err(unavailable());
        }
        Ok(lock)
    }

    fn open_inner(dir: &'a File, scope: ContentDigest, create: bool) -> Result<Self, HostError> {
        let lock = Self::lock(dir, create)?;
        let binding = AssistantScope::from_catalog_digest(scope);
        let Some(mut file) = data(dir)? else {
            return Ok(Self {
                dir,
                lock,
                scope,
                revision: 0,
                state: State {
                    notes: Notebook::new(binding),
                    setup_proposal: None,
                    setup_steps: Vec::new(),
                    agenda: Agenda::default(),
                    enrolled: Vec::new(),
                    sharing: Vec::new(),
                    planning: Vec::new(),
                    scheduling: Vec::new(),
                    diagnosis: Default::default(),
                    watches: Vec::new(),
                },
            });
        };
        let (header, prefix) = routing(&mut file)?;
        let mut sealed = Vec::new();
        (&file)
            .take((MAX_FILE + 1) as u64)
            .read_to_end(&mut sealed)?;
        if 4 + prefix.len() + sealed.len() > MAX_FILE
            || !same_file_at(dir.as_fd(), Path::new(DATA), &file)?
        {
            return Err(unavailable());
        }
        let bytes = custody::open(dir, PURPOSE, &context(scope, &prefix)?, &sealed)?;
        if bytes.len() > MAX_BODY {
            return Err(unavailable());
        }
        let state: State = serde_json::from_slice(&bytes).map_err(|_| unavailable())?;
        if !state.notes.belongs_to(binding)
            || state.enrolled.len() > MAX_DEVICES
            || !state.valid_sharing(header.revision)
            || !state.diagnosis.valid(&state.enrolled)
            || state.setup_steps.iter().enumerate().any(|(index, digest)| {
                state.setup_steps[..index].contains(digest)
                    || !state.enrolled.iter().any(|row| row.digest == *digest)
            })
            || state.wake() != header.wake
            || state.watching() != header.watching
        {
            return Err(unavailable());
        }
        Ok(Self {
            dir,
            lock,
            scope,
            revision: header.revision,
            state,
        })
    }

    pub(super) fn next_revision(&self) -> Result<u64, HostError> {
        self.revision.checked_add(1).ok_or_else(unavailable)
    }

    pub(super) fn save(&mut self, deadline: Timestamp) -> Result<(), HostError> {
        self.save_checked(deadline, None)
    }

    pub(super) fn save_checked(
        &mut self,
        deadline: Timestamp,
        live: Option<std::time::Instant>,
    ) -> Result<(), HostError> {
        self.save_guarded(deadline, live, || true)
    }

    pub(super) fn save_guarded(
        &mut self,
        deadline: Timestamp,
        live: Option<std::time::Instant>,
        current: impl Fn() -> bool,
    ) -> Result<(), HostError> {
        let now = Timestamp::now();
        self.state.diagnosis.prune(now);
        self.state.settle_topics(now);
        if self
            .state
            .setup_proposal
            .as_ref()
            .is_some_and(|pending| !pending.retain(&self.state, now))
        {
            self.state.setup_proposal = None;
        }
        if !self.state.diagnosis.valid(&self.state.enrolled) {
            return Err(unavailable());
        }
        let enrolled = &self.state.enrolled;
        self.state
            .setup_steps
            .retain(|digest| enrolled.iter().any(|row| row.digest == *digest));
        let revision = self.next_revision()?;
        if !self.state.valid_sharing(revision) {
            return Err(unavailable());
        }
        let prefix = serde_json::to_vec(&Header {
            version: 1,
            revision,
            wake: self.state.wake(),
            watching: self.state.watching(),
        })
        .map_err(|_| unavailable())?;
        let bytes = Zeroizing::new(serde_json::to_vec(&self.state).map_err(|_| unavailable())?);
        if prefix.len() > MAX_ROUTING || bytes.len() > self.state.remaining_space() {
            return Err(HostError::Busy(
                "Das Notizbuch hat seine Speichergrenze erreicht.".into(),
            ));
        }
        let sealed = custody::seal(self.dir, PURPOSE, &context(self.scope, &prefix)?, &bytes)?;
        let mut file = Vec::with_capacity(4 + prefix.len() + sealed.len());
        file.extend_from_slice(&(prefix.len() as u32).to_be_bytes());
        file.extend_from_slice(&prefix);
        file.extend_from_slice(&sealed);
        if file.len() > MAX_FILE {
            return Err(unavailable());
        }
        let outcome = write_atomic_at_checked(
            self.dir.as_fd(),
            OsStr::new(DATA),
            &file,
            AtomicWriteOptions::private(),
            || {
                if !current()
                    || Timestamp::now() >= deadline
                    || live.is_some_and(|until| std::time::Instant::now() >= until)
                    || !same_file_at(self.dir.as_fd(), Path::new(LOCK), &self.lock)?
                    || self.lock.metadata()?.nlink() != 1
                {
                    return Err(io::Error::from(io::ErrorKind::PermissionDenied));
                }
                Ok(())
            },
        )?;
        match outcome {
            AtomicWriteOutcome::Committed => {
                self.revision = revision;
                Ok(())
            }
            AtomicWriteOutcome::DurabilityUncertain(_) => Err(HostError::Storage(
                "Speicherbestätigung unklar. Dieselbe Notizrevision oder Termin-ID erneut prüfen."
                    .into(),
            )),
        }
    }
}

impl Target {
    /// What a retirement ends or keeps of the notebook, without a change. A
    /// notebook that is being edited is reported as an error, never as empty.
    pub(crate) fn notebook_holdings(&self, record: &PersonalUiaRecord) -> Result<Found, HostError> {
        let dir = open_private(&self.instance_dir())?;
        let session = Session::existing(&dir, super::notebook_scope(record)?)?;
        let runtime = self.instance_dir().join("notebook-runtime");
        let jobs = unfinished_jobs(&runtime)?.len();
        let found = session
            .as_ref()
            .map_or_else(Found::default, |session| holdings(&session.state));
        // A job without a reservation could not be stopped through the calendar.
        if jobs > found.work.len() {
            return Err(unavailable());
        }
        Ok(found)
    }

    /// End every schedule except the kept reservations and every watch, then
    /// withdraw planning, scheduling and sharing. Notes and enrolled devices stay as they are.
    ///
    /// The instance is already paused, so this only reduces and asks for no
    /// device grant. The caller holds the exact catalog record and the epoch.
    pub(crate) fn retire_notebook(
        &self,
        catalog: &PersonalUiaCatalog,
        record: &PersonalUiaRecord,
        epoch: NonZeroU64,
        keep: &BTreeSet<String>,
    ) -> Result<(), HostError> {
        let dir = open_private(&self.instance_dir())?;
        // A separate file, which can exist without a notebook.
        super::diagnosis::retire(&dir)?;
        super::wake::retire(&dir, record)?;
        let scope = super::notebook_scope(record)?;
        let Some(mut session) = Session::existing(&dir, scope)? else {
            return Ok(());
        };
        let member = self.member();
        // The stop never reads this grant. It stays revoked, so that no other
        // path could use it.
        let grant = PersonalUiaGrantState {
            node: member.node.clone(),
            key_fingerprint: member.key_fingerprint,
            membership_revision: member.issued_revision,
            revision: NonZeroU64::MIN,
            expires_at: Timestamp::MIN,
            capabilities: Vec::new(),
            revoked: true,
        };
        let owner = super::Owner {
            home: self.home(),
            dir: &dir,
            catalog,
            target: self,
            record,
            epoch,
            grant: &grant,
            scope,
        };
        let state = &mut session.state;
        let mut changed = !state.scheduling.is_empty()
            || !state.planning.is_empty()
            || !state.sharing.is_empty()
            || !state.watches.is_empty();
        for row in &mut state.agenda.entries {
            if row.status.active() {
                if row.reservation.is_some() && keep.contains(row.plan.id.as_str()) {
                    continue;
                }
                super::scheduler::invalidate(&owner, row, Status::Revoked)?;
                changed = true;
            } else if notice_pending(row) {
                row.suppress_pending();
                changed = true;
            }
        }
        // A device watch is only valid beside its scheduling grant, and that
        // grant beside the matching sharing row.
        state.watches.clear();
        state.scheduling.clear();
        state.planning.clear();
        state.sharing.clear();
        if changed {
            session.save(Timestamp::MAX)?;
        }
        Ok(())
    }
}

fn notice_pending(row: &Entry) -> bool {
    row.runs
        .iter()
        .any(|run| run.inbox == Notification::Pending)
}

fn holdings(state: &State) -> Found {
    let mut found = Found::default();
    for row in &state.agenda.entries {
        let id = row.plan.id.as_str();
        let active = row.status.active();
        if !active && !notice_pending(row) {
            continue;
        }
        let reserved = active && row.reservation.is_some();
        let kind = if active {
            "notebook_schedule"
        } else {
            "notebook_notice"
        };
        found.holdings.push(Holding {
            revision: Some(row.revision),
            work: reserved.then(|| id.to_owned()),
            ..Holding::ends(kind, id)
        });
        // The occurrence was handed over. Whether it took effect is only
        // settled by the stop of its trigger and job.
        if reserved {
            found.work.push(WorkItem {
                work: id.to_owned(),
                kind: WorkKind::Notebook,
                state: OpenWorkState::Uncertain,
                attempt: 0,
                settleable: true,
            });
        }
    }
    for watch in &state.watches {
        if watch.status == AssistantWatchStatus::Active {
            found.holdings.push(Holding {
                revision: Some(super::watches::REVISION),
                ..Holding::ends("notebook_watch", watch.id.as_str())
            });
        }
    }
    let mut access = |kind, binding: &Binding, revision: NonZeroU64| {
        found.access.push(Holding {
            revision: Some(revision.get()),
            ..Holding::ends(kind, binding.device.as_str())
        });
    };
    for row in &state.sharing {
        access("notebook_sharing", &row.binding, row.revision);
    }
    for row in &state.planning {
        access("notebook_planning", &row.binding, row.revision);
    }
    for row in &state.scheduling {
        access("notebook_scheduling", &row.binding, row.revision);
    }
    found
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod watch_tests {
    use std::{fs, os::unix::fs::PermissionsExt as _};

    use super::*;
    use crate::personal_uia_workbench::{scheduling::Grant, watches::sample};

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    fn private() -> TestResult<(tempfile::TempDir, File)> {
        let root = tempfile::tempdir()?;
        fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700))?;
        let dir = File::open(root.path())?;
        Ok((root, dir))
    }

    fn scope() -> ContentDigest {
        ContentDigest::of(b"instance A")
    }

    #[test]
    fn a_notebook_without_watches_keeps_its_stored_bytes() -> TestResult {
        let (_root, dir) = private()?;
        let mut store = Session::open(&dir, scope())?;
        assert!(!serde_json::to_string(&store.state)?.contains("watches"));
        store.save(Timestamp::MAX)?;
        drop(store);
        let (header, prefix) = routing(&mut data(&dir)?.ok_or("data")?)?;
        assert!(header.watching.is_empty());
        assert!(!String::from_utf8(prefix)?.contains("watching"));
        assert!(watching_devices(&dir)?.is_empty());
        Ok(())
    }

    #[test]
    fn only_devices_with_running_watches_are_routed() -> TestResult {
        let (_root, dir) = private()?;
        let watch = sample("one")?;
        let device = watch.binding.device.clone();
        let mut store = Session::open(&dir, scope())?;
        // A watch needs the enrollment of its device.
        store.state.watches.push(watch.clone());
        assert!(store.save(Timestamp::MAX).is_err());
        store.state.enrolled.push(watch.binding.clone());
        store.save(Timestamp::MAX)?;
        drop(store);
        assert_eq!(watching_devices(&dir)?, vec![device]);
        // A watch cannot wake the calendar.
        assert!(due_devices(&dir, Timestamp::MAX)?.is_empty());

        let mut store = Session::open(&dir, scope())?;
        store.state.watches.push(watch);
        assert!(!store.state.valid_sharing(9));
        store.state.watches.truncate(1);
        assert_eq!(holdings(&store.state).holdings.len(), 1);
        for watch in &mut store.state.watches {
            watch.status = AssistantWatchStatus::Expired;
        }
        assert!(holdings(&store.state).holdings.is_empty());
        store.save(Timestamp::MAX)?;
        drop(store);
        assert!(watching_devices(&dir)?.is_empty());
        Ok(())
    }

    #[test]
    fn a_cancelled_wake_is_settled_after_its_replay_window() -> TestResult {
        use harw_knowledge::workbench::assistant::{Author, NoteChange, NoteContent};
        use harw_ops::workbench::agenda::{Plan, Question};

        let (_root, dir) = private()?;
        let mut state = Session::open(&dir, scope())?.state;
        let now = Timestamp::UNIX_EPOCH;
        let later = |hours| now.checked_add(SignedDuration::from_hours(hours));
        let source = state
            .notes
            .apply(
                &WorkId::try_from_str("question")?,
                0,
                NoteChange::Create {
                    author: Author::Owner,
                    content: NoteContent {
                        title: None,
                        text: "Which offer fits?".into(),
                        tags: Vec::new(),
                        checklist: Vec::new(),
                    },
                },
                now,
            )?
            .note;
        let id = WorkId::try_from_str("think")?;
        let plan = Plan {
            id: id.clone(),
            source,
            action: Action::Reflect {
                about: Question::Note {},
                memories: Vec::new(),
                processor: ContentDigest::of(b"route"),
            },
            due_at: later(1)?,
            timezone: "UTC".into(),
            expires_at: later(3)?,
            recurrence: None,
            quiet_hours: None,
        };
        let binding = sample("one")?.binding;
        let approval = ContentDigest::of(b"review");
        state
            .agenda
            .register(plan, &state.notes, binding, approval, now, later(24)?)?;
        let row = state.agenda.find_mut(&id).ok_or("schedule")?;
        assert!(!settled(row, later(100)?));
        row.status = Status::Cancelled;
        row.next_due = None;
        assert!(!settled(row, later(2)?));
        assert!(settled(row, later(100)?));
        Ok(())
    }

    #[test]
    fn a_device_watch_needs_the_right_of_its_device() -> TestResult {
        let mut watch = sample("one")?;
        watch.granted = true;
        let binding = watch.binding.clone();
        let (_root, dir) = private()?;
        let mut state = Session::open(&dir, scope())?.state;
        state.enrolled.push(binding.clone());
        state.watches.push(watch);
        assert!(!state.valid_sharing(5));
        let revision = |value| NonZeroU64::new(value).ok_or("revision");
        state.sharing.push(Sharing {
            binding: binding.clone(),
            revision: revision(2)?,
            writable: false,
        });
        state.scheduling.push(Grant {
            binding,
            revision: revision(3)?,
            config_revision: revision(1)?,
            notebook_revision: revision(2)?,
            reminders: Vec::new(),
            key: [7; 32],
            automation_reminders: true,
            automation_research: true,
            automation_thinking: false,
            watches: false,
        });
        assert!(!state.valid_sharing(5));
        for grant in &mut state.scheduling {
            grant.watches = true;
        }
        assert!(state.valid_sharing(5));
        Ok(())
    }

    #[test]
    fn a_stored_watch_cannot_differ_from_the_routing_prefix() -> TestResult {
        let (root, dir) = private()?;
        let watch = sample("one")?;
        let mut store = Session::open(&dir, scope())?;
        store.state.enrolled.push(watch.binding.clone());
        store.state.watches.push(watch);
        // Seal a valid body behind a prefix which hides the device.
        let prefix = serde_json::to_vec(&Header {
            version: 1,
            revision: 1,
            wake: Vec::new(),
            watching: Vec::new(),
        })?;
        let body = serde_json::to_vec(&store.state)?;
        let sealed = custody::seal(&dir, PURPOSE, &context(scope(), &prefix)?, &body)?;
        drop(store);
        let mut file = u32::try_from(prefix.len())?.to_be_bytes().to_vec();
        file.extend_from_slice(&prefix);
        file.extend_from_slice(&sealed);
        let path = root.path().join(DATA);
        fs::write(&path, file)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
        assert!(Session::open(&dir, scope()).is_err());
        Ok(())
    }
}
