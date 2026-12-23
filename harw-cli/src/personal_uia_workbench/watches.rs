//! Read-only watches of a personal instance: the reader of their sources, the
//! gateway pass, the shared remote review and the local commands.
//!
//! The engine in `harw_ops::workbench::watch` compares two readings and owns
//! every rule about events. Here a source is always read before the notebook
//! is opened, because reading the work list opens the notebook itself. Only
//! states, titles and times are read, never a transcript, a job input or a
//! result. A new event is stored in the notebook first and entered into the
//! inbox afterwards. Its entry is the receipt, so a restart in between finds
//! it and enters nothing twice.
//!
//! [`remote`] reads a source on another server of the owner. It gives the last
//! answer with the time of that answer, so the same one never counts twice.
//! Without an answer nothing is applied.
//!
//! The `watches` enrollment of a device decides about creating and removing.
//! It carries no other right. Watches of the local command only need the
//! notebook of their device and its right to observe activity. The same
//! enrollment reaches the switch for decisions after an event, see
//! [`super::wake`].

use std::{
    cell::OnceCell,
    collections::{BTreeMap, HashMap, HashSet},
    fs::File,
    num::{NonZeroU16, NonZeroU64},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use harw_config::UiLanguage;
use harw_home::ProjectMemoryState;
use harw_job_runtime::JobDisposition;
use harw_ops::{
    work_driver::WorkDriverRunInput,
    workbench::{
        agenda::Binding,
        watch::{
            Condition, Event, MAX_WATCHES, Notice, Observation, Outage, Reading, Watch, step,
            supports,
        },
    },
};
use harw_protocol::{
    HostedState,
    uia::{
        ASSISTANT_DOMAIN_REVIEW_SECS, AssistantCapability, AssistantInstanceRef,
        AssistantNoticeKind, AssistantNoticeSource, AssistantWatchChange as Change,
        AssistantWatchEvent, AssistantWatchField, AssistantWatchGap, AssistantWatchGapReason,
        AssistantWatchPredicate, AssistantWatchRefusal, AssistantWatchRow, AssistantWatchSource,
        AssistantWatchStatus, AssistantWatchesAction as Action, AssistantWatchesReply,
        AssistantWatchesRequest, AssistantWatchesResult as Reply, AssistantWorkGap,
        AssistantWorkRow, AssistantWorkState, AssistantWorkWaiting, CoordinatorRef, DefinitionRef,
    },
};
use harw_session_host::{
    AssistantAdmission, AssistantGrantAuthority, AssistantNotebookWitness,
    AssistantWatchesProvider, HostError, SessionHost,
    membership::VerifiedUserMembership,
    record::{HostedSessionRecord, RecordStore},
    uia_catalog::{PersonalUiaCatalog, PersonalUiaRecord},
    uia_grants::UNTIL_REVOKED,
};
use harw_session_store::{
    JobStore, SessionStoreError,
    meta::{SessionMeta, load_for_catalog},
    session_part,
};
use harw_tui::i18n::tr_for;
use harw_types::{ContentDigest, SessionId, WorkId};
use jiff::{SignedDuration, Timestamp};
use serde::Serialize;
use serde_json::{Value, json};
use subtle::ConstantTimeEq;
use zeroize::Zeroizing;

use super::{
    Mount, Owner, Session, authorized_owner,
    commands::confirmed,
    denied, digest,
    scheduling::Grant,
    setup::{Opened, Source, Witness, identity},
    store::{Snapshot, State, watching_devices},
    unavailable, wake,
};
use crate::{
    personal_uia_capabilities::activity::list::{self, WorkItem, WorkSources, WorkTarget},
    personal_uia_grant::Target,
    personal_uia_outreach::notices::{self, Writer},
    personal_uia_provision::{STORE, open_private},
    session_serve_remote::personal_uia::load_profile,
};

mod remote;

/// The definition of a watch never changes. A removal answers the next one.
pub(super) const REVISION: u64 = 1;
/// Longest end of a watch, as on the wire.
const HORIZON: SignedDuration = SignedDuration::from_hours(366 * 24);
/// The work notice of the approving device comes first and says more.
const HEAD_START: SignedDuration = SignedDuration::from_secs(60);
/// Retry window of one entry, equal to the work notices.
const RETRY: SignedDuration = SignedDuration::from_hours(7 * 24);
/// Every save moves the notebook revision. A mere verification waits.
const VERIFICATION: SignedDuration = SignedDuration::from_secs(15 * 60);
const MAX_LABEL_BYTES: usize = 256;

type Projection = (AssistantWatchesReply, Box<dyn AssistantNotebookWitness>);

/// Verifications which are not stored yet. Losing them only makes a row look
/// older until the next pass.
static VERIFIED: Mutex<BTreeMap<(ContentDigest, String, u64), Timestamp>> =
    Mutex::new(BTreeMap::new());

fn verified(scope: ContentDigest, watch: &Watch) -> Option<Timestamp> {
    let key = (scope, watch.id.as_str().to_owned(), watch.created);
    let recent = VERIFIED
        .lock()
        .ok()
        .and_then(|times| times.get(&key).copied());
    watch.last_verified_at.max(recent)
}

fn remember(scope: ContentDigest, watch: &Watch) {
    if let (Some(at), Ok(mut times)) = (watch.last_verified_at, VERIFIED.lock()) {
        times.insert((scope, watch.id.as_str().to_owned(), watch.created), at);
    }
}

fn forget_removed(scope: ContentDigest, state: &State) {
    if let Ok(mut times) = VERIFIED.lock() {
        times.retain(|(other, id, created), _| {
            *other != scope
                || state
                    .watches
                    .iter()
                    .any(|watch| watch.id.as_str() == id && watch.created == *created)
        });
    }
}

/// The caller checks the enrolled devices and the scheduling grants.
pub(super) fn valid(state: &State, revision: u64) -> bool {
    state.watches.len() <= MAX_WATCHES
        && state.watches.iter().enumerate().all(|(index, watch)| {
            watch.valid()
                && watch.created <= revision
                && !state.watches[..index]
                    .iter()
                    .any(|other| other.id == watch.id)
                && state.enrolled.contains(&watch.binding)
                && (!watch.granted
                    || state
                        .scheduling
                        .iter()
                        .any(|grant| grant.watches && grant.binding == watch.binding))
        })
}

/// Whether the source is read here, also if this coordinator is named
/// explicitly. The others are left to [`remote`].
fn here(source: &AssistantWatchSource, record: &PersonalUiaRecord) -> bool {
    use AssistantWatchSource as S;
    match source {
        S::Session { node, .. }
        | S::Project { node, .. }
        | S::Job { node, .. }
        | S::Goal { node, .. } => node
            .as_ref()
            .is_none_or(|node| *node == record.coordinator_node),
        S::Work { .. } | S::Approvals => true,
        S::Node { .. } => false,
    }
}

/// One reading of a source together with the title the owner may see now.
pub(super) struct Sighting {
    observation: Observation,
    label: Option<String>,
    /// When another server gave this answer. None if it was read here.
    at: Option<Timestamp>,
    /// Why a source on another server cannot be watched.
    refusal: Option<AssistantWatchRefusal>,
}

impl Sighting {
    fn plain(observation: Observation) -> Self {
        Self {
            observation,
            label: None,
            at: None,
            refusal: None,
        }
    }

    /// None as long as another server has not answered.
    fn elsewhere(look: remote::Look) -> Option<Self> {
        match look {
            remote::Look::Seen(answer) => Some(Self {
                label: answer.label,
                at: Some(answer.at),
                ..Self::plain(answer.observation)
            }),
            remote::Look::Asking => None,
            remote::Look::Refused(refusal) => Some(Self {
                refusal: Some(refusal),
                ..Self::plain(match refusal {
                    AssistantWatchRefusal::NotReachable => Observation::Unavailable,
                    _ => Observation::Lost,
                })
            }),
        }
    }

    /// A new watch needs proof that its source exists. Only the approvals may
    /// be empty, and a server may be off.
    fn proves(&self, source: &AssistantWatchSource) -> bool {
        if matches!(source, AssistantWatchSource::Node { .. }) {
            return self.refusal.is_none() && self.observation != Observation::Lost;
        }
        match &self.observation {
            Observation::Readings(rows) => {
                !rows.is_empty() || matches!(source, AssistantWatchSource::Approvals)
            }
            Observation::Unavailable | Observation::Lost => false,
        }
    }
}

/// The same limits as on the wire. Another title is left out, never changed.
pub(super) fn shown(title: Option<&str>) -> Option<String> {
    title
        .filter(|text| {
            !text.is_empty()
                && text.len() <= MAX_LABEL_BYTES
                && text.trim() == *text
                && !text.chars().any(|ch| {
                    ch.is_control()
                        || matches!(ch, '\u{061c}' | '\u{200e}'..='\u{200f}'
                            | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{206f}')
                })
        })
        .map(str::to_owned)
}

fn session_state(state: &HostedState) -> Condition {
    match state {
        HostedState::Idle => Condition::Idle,
        HostedState::Running | HostedState::WaitingForChild | HostedState::Queued { .. } => {
            Condition::Active
        }
        HostedState::WaitingForApproval => Condition::Waiting,
        HostedState::Interrupted => Condition::Blocked,
        HostedState::Failed => Condition::Failed,
        HostedState::Closed => Condition::Ended,
    }
}

fn session_reading(row: &HostedSessionRecord) -> Reading {
    Reading {
        key: ContentDigest::of(row.session_id.as_str().as_bytes()),
        state: session_state(&row.state),
        changed_at: row.updated_at,
        revision: 0,
        title: ContentDigest::of(row.title.as_deref().unwrap_or_default().as_bytes()),
        shared: None,
    }
}

fn work_state(row: &AssistantWorkRow) -> Condition {
    use AssistantWorkState as S;
    match row.state {
        S::Completed => Condition::Completed,
        S::Failed | S::TimedOut => Condition::Failed,
        S::Blocked if row.waiting == Some(AssistantWorkWaiting::Approval) => Condition::Waiting,
        S::Blocked => Condition::Blocked,
        S::OutcomeUnknown => Condition::Stale,
        S::Cancelled | S::Skipped => Condition::Ended,
        S::Scheduled | S::Pending | S::Ready | S::Running => Condition::Active,
    }
}

fn job_state(disposition: JobDisposition) -> Condition {
    match disposition {
        JobDisposition::Active => Condition::Active,
        JobDisposition::Succeeded => Condition::Completed,
        JobDisposition::Failed | JobDisposition::TimedOut => Condition::Failed,
        JobDisposition::Blocked => Condition::Blocked,
        JobDisposition::Cancelled => Condition::Ended,
    }
}

/// A hosted session of the owner with the folder it belongs to.
struct Folder {
    key: String,
    root: PathBuf,
    reading: Reading,
    /// The session belongs to a project with its own memory. Its reading is
    /// never used, but its presence ends a watch of that project.
    isolated: bool,
}

/// Project key and folder of a session. The folder of its record counts only
/// if its metadata names none.
pub(super) fn folder(
    meta: Option<SessionMeta>,
    workspace: Option<&str>,
) -> Option<(String, PathBuf)> {
    let (key, root) = meta.map_or((None, None), |meta| {
        (meta.project_key, meta.project_root.or(meta.cwd))
    });
    let root = root.or_else(|| workspace.map(PathBuf::from))?;
    if let Some(key) = key {
        return Some((key, root));
    }
    let project = harw_home::project::discover_project(&root, &[]).ok()?;
    let key = harw_home::project::project_key(&project.root);
    Some((key, project.root))
}

struct Work {
    items: Vec<WorkItem>,
    /// Some work could not be read, so a missing row proves nothing.
    partial: bool,
}

impl Work {
    fn missing(&self) -> Sighting {
        Sighting::plain(if self.partial {
            Observation::Unavailable
        } else {
            Observation::Lost
        })
    }
}

/// Everything one pass or one visit may look at, read at most once. Never read
/// a source of this coordinator while the notebook is open.
struct Sight<'a> {
    source: &'a Source,
    record: &'a PersonalUiaRecord,
    member: &'a VerifiedUserMembership,
    grant_revision: NonZeroU64,
    grant_expires_at: Timestamp,
    /// The device grant holds the right to observe activity.
    observe: bool,
    instance_dir: &'a Path,
    jobs: &'a JobStore,
    attached: &'a dyn Fn() -> bool,
    work: OnceCell<Option<Work>>,
    folders: OnceCell<Option<Vec<Folder>>>,
}

impl Sight<'_> {
    /// An error only delays the caller. It says nothing about the source, and
    /// neither does None, which means that another server is still asked.
    fn read(
        &self,
        source: &AssistantWatchSource,
        ask: remote::Ask,
    ) -> Result<Option<Sighting>, HostError> {
        use AssistantWatchSource as S;
        if !(self.attached)() {
            return Err(HostError::Revoked);
        }
        if !self.observe {
            return Ok(Some(Sighting::plain(Observation::Lost)));
        }
        if !here(source, self.record) {
            return Ok(Sighting::elsewhere(remote::look(
                &self.source.home,
                &self.record.instance.scope,
                &self.record.coordinator_node,
                source,
                ask,
            )));
        }
        match source {
            S::Session { session, .. } => Ok(self.session(session)),
            S::Project { project, .. } => Ok(self.project(project)),
            S::Job { job, .. } => self.job(job),
            S::Goal { goal, .. } => self.goal(goal),
            S::Work { work } => self.work_row(|item| item.row.work == *work),
            S::Approvals => self.approvals(),
            // Never read here, see above.
            S::Node { .. } => Ok(Sighting::plain(Observation::Lost)),
        }
        .map(Some)
    }

    fn sessions(&self) -> RecordStore {
        RecordStore::new(&self.source.remote.join("host"))
    }

    /// A record without a tenant belongs to nobody. The conversation of the
    /// assistant itself is no source.
    fn owns(&self, row: &HostedSessionRecord) -> bool {
        row.tenant.as_ref() == Some(&self.member.tenant)
            && row.session_id != self.record.canonical_session
    }

    /// Whether the session belongs to no project with its own memory. None if
    /// that cannot be verified.
    fn ordinary(&self, id: &SessionId) -> Option<bool> {
        let sessions = crate::runtime_entry::profile_sessions_root(&self.source.home).ok()?;
        session_part(&sessions, id).ok().map(|part| part.is_none())
    }

    /// What a source in this folder answers instead of its reading. None if it
    /// may be read, also while a damaged registry leaves an unmarked folder.
    fn closed(&self, root: &Path) -> Option<Observation> {
        match crate::runtime_entry::profile_memory_context(&self.source.home, root) {
            Ok(context) if context.memory.state() == ProjectMemoryState::Isolated => {
                Some(Observation::Lost)
            }
            Ok(_) => None,
            Err(_) => Some(Observation::Unavailable),
        }
    }

    /// The folder of a session. None if it cannot be verified.
    fn root(&self, row: &HostedSessionRecord) -> Option<PathBuf> {
        let sessions = crate::runtime_entry::profile_sessions_root(&self.source.home).ok()?;
        let meta = load_for_catalog(&sessions, &row.session_id).ok()?;
        folder(meta, row.workspace.as_deref()).map(|(_, root)| root)
    }

    fn session(&self, id: &SessionId) -> Sighting {
        let row = match self.sessions().load(id) {
            Ok(Some(row)) if self.owns(&row) => row,
            Ok(_) => return Sighting::plain(Observation::Lost),
            Err(_) => return Sighting::plain(Observation::Unavailable),
        };
        // A session without its own files yet is only known by its folder.
        let refused = match self.ordinary(id) {
            Some(true) => match self.root(&row) {
                Some(root) => self.closed(&root),
                None => Some(Observation::Unavailable),
            },
            Some(false) => Some(Observation::Lost),
            None => Some(Observation::Unavailable),
        };
        if let Some(observation) = refused {
            return Sighting::plain(observation);
        }
        Sighting {
            label: shown(row.title.as_deref()),
            ..Sighting::plain(Observation::Readings(vec![session_reading(&row)]))
        }
    }

    /// None if the sessions cannot be read. A session with damaged metadata or
    /// an unverifiable project is left out, and the engine keeps its last known
    /// state.
    fn folders(&self) -> Option<&[Folder]> {
        self.folders
            .get_or_init(|| {
                let rows = self.sessions().list().ok()?;
                let sessions =
                    crate::runtime_entry::profile_sessions_root(&self.source.home).ok()?;
                let mut folders = Vec::new();
                for row in rows.iter().filter(|row| self.owns(row)) {
                    let Ok(part) = session_part(&sessions, &row.session_id) else {
                        continue;
                    };
                    let Ok(meta) = load_for_catalog(&sessions, &row.session_id) else {
                        continue;
                    };
                    if let Some((key, root)) = folder(meta, row.workspace.as_deref()) {
                        folders.push(Folder {
                            key,
                            root,
                            reading: session_reading(row),
                            isolated: part.is_some(),
                        });
                    }
                }
                Some(folders)
            })
            .as_deref()
    }

    fn project(&self, project: &str) -> Sighting {
        let Some(folders) = self.folders() else {
            return Sighting::plain(Observation::Unavailable);
        };
        let own = folders
            .iter()
            .filter(|folder| folder.key == project)
            .collect::<Vec<_>>();
        // Empty readings would keep the watch alive, so it has to end here.
        if own.iter().any(|folder| folder.isolated) {
            return Sighting::plain(Observation::Lost);
        }
        for root in own
            .iter()
            .map(|folder| &folder.root)
            .collect::<HashSet<_>>()
        {
            if let Some(observation) = self.closed(root) {
                return Sighting::plain(observation);
            }
            let trusted = harw_home::paths::config_layers_report_at_profile(
                &self.source.home,
                &self.source.profile,
                root,
            );
            match trusted {
                Ok(report) if report.untrusted_repo.is_none() => {}
                Ok(_) => return Sighting::plain(Observation::Lost),
                Err(_) => return Sighting::plain(Observation::Unavailable),
            }
        }
        let name = own
            .first()
            .and_then(|folder| folder.root.file_name())
            .and_then(|name| name.to_str());
        Sighting {
            label: shown(name),
            ..Sighting::plain(Observation::Readings(
                own.iter().map(|folder| folder.reading.clone()).collect(),
            ))
        }
    }

    /// None if the work cannot be read. A notebook in use only delays.
    fn work(&self) -> Result<Option<&Work>, HostError> {
        if self.work.get().is_none() {
            let input = WorkSources {
                source: self.source,
                record: self.record,
                member: self.member,
                grant_revision: self.grant_revision,
                grant_expires_at: self.grant_expires_at,
                instance_dir: self.instance_dir,
                jobs: self.jobs,
                new_work_paused: None,
            };
            let work = match list::collect(&input, Timestamp::now(), self.attached) {
                Ok(found) => Some(Work {
                    partial: found.gaps.iter().any(|gap| {
                        matches!(
                            gap,
                            AssistantWorkGap::JobsUnreadable | AssistantWorkGap::ScanLimit
                        )
                    }),
                    // Schedules and their runs already reach the inbox.
                    items: found
                        .items
                        .into_iter()
                        .filter(|item| {
                            matches!(
                                item.target,
                                WorkTarget::Driver { .. } | WorkTarget::Cycle { .. }
                            )
                        })
                        .collect(),
                }),
                Err(error @ HostError::Busy(_)) => return Err(error),
                Err(_) if !(self.attached)() => return Err(HostError::Revoked),
                Err(_) => None,
            };
            return Ok(self.work.get_or_init(|| work).as_ref());
        }
        Ok(self.work.get().and_then(Option::as_ref))
    }

    fn item(&self, item: &WorkItem) -> Result<Reading, HostError> {
        Ok(Reading {
            key: ContentDigest::of(item.row.work.as_bytes()),
            state: work_state(&item.row),
            changed_at: item.row.updated_at,
            revision: item.row.revision,
            title: ContentDigest::of(b""),
            shared: notices::work_notice_id(self.record, &item.row)?,
        })
    }

    fn found(&self, item: &WorkItem) -> Result<Sighting, HostError> {
        Ok(Sighting {
            label: shown(item.row.title.as_deref()),
            ..Sighting::plain(Observation::Readings(vec![self.item(item)?]))
        })
    }

    fn work_row(&self, wanted: impl Fn(&WorkItem) -> bool) -> Result<Sighting, HostError> {
        let Some(work) = self.work()? else {
            return Ok(Sighting::plain(Observation::Unavailable));
        };
        match work.items.iter().find(|item| wanted(item)) {
            Some(item) => self.found(item),
            None => Ok(work.missing()),
        }
    }

    /// An incomplete list never reads as "nothing is waiting".
    fn approvals(&self) -> Result<Sighting, HostError> {
        let Some(work) = self.work()?.filter(|work| !work.partial) else {
            return Ok(Sighting::plain(Observation::Unavailable));
        };
        let waiting = work
            .items
            .iter()
            .filter(|item| work_state(&item.row) == Condition::Waiting)
            .map(|item| self.item(item))
            .collect::<Result<_, _>>()?;
        Ok(Sighting::plain(Observation::Readings(waiting)))
    }

    /// The job which drives this goal now. An earlier run is no source.
    fn goal(&self, goal: &str) -> Result<Sighting, HostError> {
        let Some(work) = self.work()? else {
            return Ok(Sighting::plain(Observation::Unavailable));
        };
        let mut unreadable = false;
        let mut newest: Option<&WorkItem> = None;
        for item in &work.items {
            let WorkTarget::Driver { job } = &item.target else {
                continue;
            };
            let input = match self.jobs.get(job) {
                Ok(job) => WorkDriverRunInput::from_job(&job).ok(),
                Err(SessionStoreError::JobNotFound { .. }) => continue,
                Err(_) => None,
            };
            match input {
                Some(WorkDriverRunInput::Goal(input)) if input.goal_id == goal => {
                    if newest.is_none_or(|old| old.row.updated_at < item.row.updated_at) {
                        newest = Some(item);
                    }
                }
                Some(_) => {}
                None => unreadable = true,
            }
        }
        match newest {
            Some(item) => self.found(item),
            None if unreadable => Ok(Sighting::plain(Observation::Unavailable)),
            None => Ok(work.missing()),
        }
    }

    fn job(&self, id: &WorkId) -> Result<Sighting, HostError> {
        let row = match self.jobs.get(id) {
            Ok(row) => row,
            Err(SessionStoreError::JobNotFound { .. }) => {
                return Ok(Sighting::plain(Observation::Lost));
            }
            Err(_) => return Ok(Sighting::plain(Observation::Unavailable)),
        };
        match self.jobs.is_ordinary_profile_job(&row) {
            Ok(true) => {}
            // Personal work is visible only through its own bound list.
            Ok(false) => {
                return self.work_row(|item| {
                    matches!(&item.target,
                        WorkTarget::Driver { job } | WorkTarget::Cycle { job, .. } if job == id)
                });
            }
            Err(_) => return Ok(Sighting::plain(Observation::Unavailable)),
        }
        if row.scope.tenant() != &self.member.tenant {
            return Ok(Sighting::plain(Observation::Lost));
        }
        Ok(Sighting::plain(Observation::Readings(vec![Reading {
            key: ContentDigest::of(id.as_str().as_bytes()),
            state: job_state(row.disposition()),
            changed_at: row.job.updated_at,
            revision: row.revision,
            title: ContentDigest::of(b""),
            shared: None,
        }])))
    }
}

/// The text names no source, title, ID or number.
fn text(notice: Notice, language: UiLanguage) -> &'static str {
    use AssistantWatchEvent as E;
    let (key, english) = match notice {
        Notice::Event(E::Waiting) => (
            "uia_watches.notice_waiting",
            "A watched source is waiting for you.",
        ),
        Notice::Event(E::Completed) => (
            "uia_watches.notice_completed",
            "A watched source has stopped working and is ready.",
        ),
        Notice::Event(E::Failed) => (
            "uia_watches.notice_failed",
            "A watched source reported a failure.",
        ),
        Notice::Event(E::Blocked) => (
            "uia_watches.notice_blocked",
            "A watched source has stopped and cannot continue on its own.",
        ),
        Notice::Event(E::Stale) => (
            "uia_watches.notice_stale",
            "The state of a watched source is no longer certain.",
        ),
        Notice::Event(E::Unreachable) => (
            "uia_watches.notice_unreachable",
            "A watched source cannot be read right now. Events may be missing.",
        ),
        Notice::Event(E::Available) => (
            "uia_watches.notice_available",
            "A watched source is available again.",
        ),
        Notice::Changed => (
            "uia_watches.notice_changed",
            "A watched source has changed.",
        ),
        Notice::AccessLost => (
            "uia_watches.notice_access_lost",
            "A watch has ended because its source is gone or no longer visible to you.",
        ),
    };
    tr_for(language, key, english)
}

/// The inbox of one owner device, under the guards of its grant.
struct Outlet<'a> {
    dir: &'a File,
    record: &'a PersonalUiaRecord,
    member: &'a VerifiedUserMembership,
    grant_revision: NonZeroU64,
    language: UiLanguage,
}

enum Delivery {
    Entered,
    /// The next pass tries again.
    Later,
    /// The inbox accepts this event no longer.
    Missed,
}

impl Outlet<'_> {
    fn key(&self, watch: &Watch, event: &Event) -> Result<WorkId, HostError> {
        if let Some(shared) = &event.shared {
            return Ok(shared.clone());
        }
        let digest = digest(&(
            "harw.personal-uia.watch-notice/v1",
            &self.record.instance,
            &watch.id,
            watch.created,
            event.sequence,
        ))?;
        WorkId::try_from_str(format!("watch-{digest}")).map_err(|_| unavailable())
    }

    fn deliver(&self, watch: &Watch, event: &Event, now: Timestamp) -> Result<Delivery, HostError> {
        let key = self.key(watch, event)?;
        // An existing entry can come from another grant or language, so it is
        // recognised by its ID and never written again.
        let reported = || notices::reported(self.dir, &self.record.instance, &key);
        if reported()? {
            return Ok(Delivery::Entered);
        }
        let retry_until = event.at.checked_add(RETRY).map_err(|_| unavailable())?;
        if now >= retry_until {
            return Ok(Delivery::Missed);
        }
        if event.shared.is_some() && now.duration_since(event.at) < HEAD_START {
            return Ok(Delivery::Later);
        }
        let entered = notices::enqueue(
            &Writer {
                dir: self.dir,
                record: self.record,
                member: self.member,
                grant_revision: self.grant_revision,
                due: None,
                created_at: event.at,
                retry_until,
            },
            AssistantNoticeKind::Watch,
            &key,
            Some(AssistantNoticeSource::Watch {
                id: watch.id.as_str().to_owned(),
            }),
            text(event.notice, self.language),
            None,
        );
        match entered {
            Ok(()) => Ok(Delivery::Entered),
            Err(HostError::Revoked) if reported()? => Ok(Delivery::Entered),
            Err(HostError::Revoked | HostError::Busy(_)) => Ok(Delivery::Later),
            Err(error) => Err(error),
        }
    }

    /// Enter what is pending. The first value tells whether the notebook has
    /// to be saved, the second whether an entry failed.
    fn settle(&self, watch: &mut Watch, now: Timestamp) -> (bool, bool) {
        let (mut settled, mut failed) = (false, false);
        for event in watch.pending.clone() {
            match self.deliver(watch, &event, now) {
                Ok(Delivery::Entered) => {}
                Ok(Delivery::Missed) => {
                    watch.gap = Some(AssistantWatchGap {
                        reason: AssistantWatchGapReason::SourceUnavailable,
                        since: event.at,
                    });
                }
                Ok(Delivery::Later) => continue,
                Err(_) => {
                    failed = true;
                    continue;
                }
            }
            watch.settle(event.sequence);
            settled = true;
        }
        (settled, failed)
    }
}

/// Due watches of one device with everything needed to read their sources.
struct Due {
    binding: Binding,
    scope: ContentDigest,
    record: PersonalUiaRecord,
    grant_revision: NonZeroU64,
    grant_expires_at: Timestamp,
    observe: bool,
    watches: Vec<Watch>,
}

struct Driver<'a> {
    source: &'a Source,
    instance_dir: &'a Path,
    jobs: &'a JobStore,
    live: &'a dyn Fn() -> bool,
}

fn observes(owner: &Owner<'_>) -> bool {
    owner
        .grant
        .capabilities
        .contains(&AssistantCapability::ObserveActivity)
}

impl Driver<'_> {
    fn device(&self, target: &Target) -> Result<(), HostError> {
        let home = &self.source.home;
        let mount = Mount {
            remote: &self.source.remote,
            instance: &self.source.instance,
        };
        // Before the reading, so that a later change has a later time.
        let started = Timestamp::now();
        let due = authorized_owner(home, target, Some(mount), |owner| {
            let Some(session) = Session::existing(owner.dir, owner.scope)? else {
                return Ok(None);
            };
            let binding = owner.enrollment(&session)?;
            forget_removed(owner.scope, &session.state);
            let watches = session
                .state
                .watches
                .iter()
                .filter(|watch| {
                    watch.binding == binding && watch.due(verified(owner.scope, watch), started)
                })
                .cloned()
                .collect::<Vec<_>>();
            Ok((!watches.is_empty()).then(|| Due {
                binding,
                scope: owner.scope,
                record: owner.record.clone(),
                grant_revision: owner.grant.revision,
                grant_expires_at: owner.grant.expires_at,
                observe: observes(owner),
                watches,
            }))
        })?;
        let Some(due) = due else {
            return Ok(());
        };
        // No guard is held here, because the work list takes the same ones.
        let sight = Sight {
            source: self.source,
            record: &due.record,
            member: target.member(),
            grant_revision: due.grant_revision,
            grant_expires_at: due.grant_expires_at,
            observe: due.observe,
            instance_dir: self.instance_dir,
            jobs: self.jobs,
            attached: self.live,
            work: OnceCell::new(),
            folders: OnceCell::new(),
        };
        let mut seen = Vec::with_capacity(due.watches.len());
        for watch in &due.watches {
            let sighting = if watch.reads(verified(due.scope, watch), started) {
                sight.read(&watch.source, remote::Ask::Pass)?
            } else {
                None
            };
            let observed = sighting.map(|seen| (seen.observation, seen.at.unwrap_or(started)));
            seen.push((watch, observed));
        }
        let language = crate::onboarding::setup_language(home).unwrap_or(UiLanguage::English);
        authorized_owner(home, target, Some(mount), |owner| {
            let mut session =
                Session::existing(owner.dir, owner.scope)?.ok_or(HostError::Revoked)?;
            // A device watch without its release cannot be opened at all.
            if owner.enrollment(&session)? != due.binding || !(self.live)() {
                return Err(HostError::Revoked);
            }
            let (changed, moved) = advance(&mut session.state, due.scope, seen, started);
            if changed {
                session.save(owner.grant.expires_at)?;
            }
            for watch in &moved {
                remember(due.scope, watch);
            }
            let outlet = Outlet {
                dir: owner.dir,
                record: owner.record,
                member: owner.target.member(),
                grant_revision: owner.grant.revision,
                language,
            };
            let now = Timestamp::now();
            let (mut settled, mut failed) = (false, false);
            for watch in &mut session.state.watches {
                if watch.binding == due.binding {
                    let (entered, broken) = outlet.settle(watch, now);
                    settled |= entered;
                    failed |= broken;
                }
            }
            if settled {
                session.save(owner.grant.expires_at)?;
            }
            if failed { Err(unavailable()) } else { Ok(()) }
        })
    }
}

/// Apply the readings to the watches which are still the same. The first value
/// tells whether they have to be stored, the second holds the new ones. Each
/// reading counts for its own time.
fn advance(
    state: &mut State,
    scope: ContentDigest,
    seen: Vec<(&Watch, Option<(Observation, Timestamp)>)>,
    now: Timestamp,
) -> (bool, Vec<Watch>) {
    let mut changed = false;
    let mut moved = Vec::with_capacity(seen.len());
    for (before, observation) in seen {
        let Some(stored) = state.watches.iter_mut().find(|watch| *watch == before) else {
            continue;
        };
        let mut next = stored.clone();
        next.last_verified_at = verified(scope, stored);
        // An answer from before the last reading says nothing new.
        let fresh = observation.filter(|(_, at)| {
            *at == now || next.last_verified_at.is_none_or(|verified| *at >= verified)
        });
        if let Some((observation, at)) = fresh {
            next = step(next, observation, at).0;
        }
        next.status = next.status_at(now);
        let old = stored.last_verified_at;
        changed |= !next.unchanged_since(stored)
            || next
                .last_verified_at
                .is_some_and(|at| old.is_none_or(|old| at.duration_since(old) >= VERIFICATION));
        *stored = next.clone();
        moved.push(next);
    }
    (changed, moved)
}

impl Source {
    /// Called on a blocking thread for the currently mounted local instances.
    /// Without a watching device nothing is decrypted.
    pub(crate) fn watch_tick(
        home: &Path,
        host: &SessionHost,
        remote_dir: &Path,
        catalog: &PersonalUiaCatalog,
        instances: &[AssistantInstanceRef],
    ) -> Result<(), HostError> {
        remote::sweep();
        let remote = open_private(remote_dir)?;
        let roster = load_profile(&remote)?;
        let root = open_private(&remote_dir.join(STORE))?;
        let profile = harw_home::active_profile_name(home);
        let jobs =
            JobStore::new(&harw_home::profile_dir(home, &profile).map_err(|_| unavailable())?);
        let identity = identity(&remote)?;
        let mut failed = false;
        for instance in instances {
            let live = || host.admits_owner_epoch(instance.coordinator.epoch);
            if !live() {
                return Err(HostError::Revoked);
            }
            let pass = || -> Result<bool, HostError> {
                let slot = roster.slot(&instance.key).ok_or(HostError::Revoked)?;
                let directory = slot.open_root(&root, &instance.key)?;
                let devices = watching_devices(&directory)?;
                let running = !devices.is_empty()
                    && catalog
                        .read_for_coordinator(instance)?
                        .is_some_and(|record| record.is_active());
                if !running {
                    return Ok(true);
                }
                let source = Source {
                    home: home.to_owned(),
                    remote: remote_dir.to_owned(),
                    profile: profile.clone(),
                    identity,
                    instance: instance.clone(),
                    directory: Arc::new(directory),
                };
                source.current()?;
                let relative = slot.relative_root(&instance.key)?;
                let driver = Driver {
                    source: &source,
                    instance_dir: &remote_dir.join(STORE).join(relative),
                    jobs: &jobs,
                    live: &live,
                };
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()?;
                let requested = Some(instance.key.instance_id.as_str());
                let mut complete = true;
                for device in &devices {
                    if !live() {
                        return Err(HostError::Revoked);
                    }
                    // A device without a current membership authorizes nothing.
                    let Ok(target) = runtime.block_on(Target::open(home, device, requested)) else {
                        continue;
                    };
                    complete &= matches!(
                        driver.device(&target),
                        Ok(())
                            | Err(HostError::Busy(_)
                                | HostError::Revoked
                                | HostError::NotFound
                                | HostError::Denied(_))
                    );
                }
                Ok(complete)
            };
            // Contention only delays an event. The caller logs no details.
            if !matches!(pass(), Ok(true) | Err(HostError::Busy(_))) {
                failed = true;
            }
        }
        if failed { Err(unavailable()) } else { Ok(()) }
    }

    /// Each instance comes with its pinned private directory, that path and
    /// its device grants.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn install_watches(
        host: &SessionHost,
        home: &Path,
        remote: &Path,
        pinned: &File,
        profile: &str,
        catalog: Arc<PersonalUiaCatalog>,
        jobs: JobStore,
        instances: impl Iterator<
            Item = (
                AssistantInstanceRef,
                Arc<File>,
                PathBuf,
                Arc<dyn AssistantGrantAuthority>,
            ),
        >,
    ) -> Result<(), HostError> {
        let mut mounted = HashMap::new();
        let identity = identity(pinned)?;
        for (instance, directory, path, grants) in instances {
            let source = Source {
                home: home.to_owned(),
                remote: remote.to_owned(),
                profile: profile.to_owned(),
                identity,
                instance: instance.clone(),
                directory,
            };
            let entry = Mounted {
                source,
                directory: path,
                grants,
            };
            if mounted.insert(instance, entry).is_some() {
                return Err(HostError::Revoked);
            }
        }
        host.install_persistent_uia_watches(Arc::new(Watches {
            instances: mounted,
            catalog,
            jobs,
        }))
    }

    fn watches(
        &self,
        opened: Opened<'_>,
        seat: &wake::Seat<'_>,
        request: &AssistantWatchesRequest,
        seen: Option<&Sighting>,
        expires_at: Timestamp,
        attached: &dyn Fn() -> bool,
    ) -> Result<Projection, HostError> {
        let Opened {
            mut session,
            mut snapshot,
            binding,
            scope,
        } = opened;
        let record = seat.record;
        let grant = released(&session.state, &binding, record.config_revision)?;
        let sharing_revision = grant.revision;
        let key = Zeroizing::new(grant.key);
        let checked_at = Timestamp::now();
        if request.instance != self.instance
            || request.definition != record.definition
            || request.config_revision != record.config_revision
            || request.grant_revision != binding.grant_revision
            || request
                .sharing_revision
                .is_some_and(|revision| revision != sharing_revision)
            || !record.is_active()
            || checked_at >= expires_at
            || !attached()
        {
            return Err(HostError::Revoked);
        }
        let seal = Seal {
            key: &key,
            scope,
            binding: &binding,
            instance: &request.instance,
            definition: &request.definition,
            config_revision: request.config_revision,
            sharing_revision,
        };
        let created = session.next_revision()?;
        let mut pending: Option<wake::Pending<'_>> = None;
        let decision = match &request.action {
            Action::Page { after, limit } => Decision {
                result: page(
                    &session.state,
                    scope,
                    &binding,
                    after.as_deref(),
                    usize::from(*limit),
                    checked_at,
                ),
                until: expires_at,
                save: None,
            },
            Action::Preview { change } => decide(
                &mut session.state,
                &seal,
                change,
                seen,
                None,
                created,
                checked_at,
                expires_at,
            )?,
            Action::Apply {
                change,
                review,
                review_until,
            } => decide(
                &mut session.state,
                &seal,
                change,
                seen,
                Some((review.as_str(), *review_until)),
                created,
                checked_at,
                expires_at,
            )?,
            Action::Decisions { action } => {
                let visit =
                    wake::visit(seat, &session.state, &seal, action, checked_at, expires_at)?;
                pending = visit.pending;
                Decision {
                    result: Reply::Decisions {
                        result: Box::new(visit.result),
                    },
                    until: visit.until,
                    save: None,
                }
            }
        };
        let Decision {
            result,
            until,
            save,
        } = decision;
        let reply = AssistantWatchesReply {
            instance: self.instance.clone(),
            definition: record.definition.clone(),
            config_revision: record.config_revision,
            grant_revision: binding.grant_revision,
            sharing_revision,
            checked_at,
            expires_at,
            writable: true,
            result,
        };
        // An answer the peer would refuse must not follow a commit.
        reply
            .validate_for(request)
            .map_err(|_| HostError::Revoked)?;
        if let Some(deadline) = save {
            session.save_guarded(deadline, None, || {
                self.current().is_ok() && snapshot.confirm(&self.directory).is_ok() && attached()
            })?;
            snapshot = Snapshot::capture(&self.directory)?;
        }
        // The notebook stays as it is, so its snapshot still stands.
        if let Some(pending) = pending {
            pending.save(|| {
                self.current().is_ok() && snapshot.confirm(&self.directory).is_ok() && attached()
            })?;
        }
        self.current()?;
        snapshot.confirm(&self.directory)?;
        if !attached() || Timestamp::now() >= until {
            return Err(HostError::Revoked);
        }
        Ok((
            reply,
            Box::new(Witness {
                source: self.clone(),
                snapshot,
                until,
            }),
        ))
    }
}

struct Mounted {
    source: Source,
    directory: PathBuf,
    grants: Arc<dyn AssistantGrantAuthority>,
}

struct Watches {
    instances: HashMap<AssistantInstanceRef, Mounted>,
    catalog: Arc<PersonalUiaCatalog>,
    jobs: JobStore,
}

impl AssistantWatchesProvider for Watches {
    fn execute(
        &self,
        admission: &AssistantAdmission,
        record: &PersonalUiaRecord,
        request: &AssistantWatchesRequest,
        attached: &dyn Fn() -> bool,
    ) -> Result<Projection, HostError> {
        let mounted = self
            .instances
            .get(admission.instance())
            .ok_or(HostError::Revoked)?;
        let source = &mounted.source;
        request.validate().map_err(|_| HostError::Revoked)?;
        let (member, revision, expires_at) = (
            admission.member(),
            admission.grant_revision(),
            admission.expires_at(),
        );
        // The host admits a review with the conversation right only.
        mounted
            .grants
            .with_current_delivery(
                &source.instance,
                member,
                revision,
                expires_at,
                AssistantCapability::ObserveActivity,
                &mut || Ok(()),
            )
            .map_err(|error| match error {
                HostError::Busy(_) => error,
                _ => HostError::Denied("Personal UIA watches are unavailable".into()),
            })?;
        let created = match &request.action {
            Action::Preview { change } | Action::Apply { change, .. } => match change {
                Change::Create { id, source, .. } => Some((id, source)),
                Change::Remove { .. } => None,
            },
            Action::Page { .. } | Action::Decisions { .. } => None,
        };
        let sight = Sight {
            source,
            record,
            member,
            grant_revision: revision,
            grant_expires_at: expires_at,
            observe: true,
            instance_dir: &mounted.directory,
            jobs: &self.jobs,
            attached,
            work: OnceCell::new(),
            folders: OnceCell::new(),
        };
        let mut seen = None;
        if let Some((_, wanted)) = created.filter(|(_, wanted)| here(wanted, record)) {
            source.current()?;
            seen = sight.read(wanted, remote::Ask::Create)?;
        }
        let opened = source.open(record, member, revision, expires_at)?;
        if let Some((id, wanted)) = created.filter(|(_, wanted)| !here(wanted, record)) {
            // Another server is asked only for a device with the right for
            // watches, and never about an ID which is taken.
            let state = &opened.session.state;
            released(state, &opened.binding, record.config_revision)?;
            if !state.watches.iter().any(|watch| watch.id.as_str() == id) {
                seen = sight.read(wanted, remote::Ask::Create)?;
                if seen.is_none() {
                    return Err(HostError::Busy("The other server is being asked".into()));
                }
            }
        }
        let seat = wake::Seat {
            home: &source.home,
            remote: &source.remote,
            profile: &source.profile,
            dir: &source.directory,
            catalog: &self.catalog,
            record,
            member,
            // Checked above, and the host has just read this record.
            observe: true,
            same: true,
        };
        source.watches(opened, &seat, request, seen.as_ref(), expires_at, attached)
    }
}

/// The release of this device, only with its own right for watches.
fn released<'a>(
    state: &'a State,
    binding: &Binding,
    config_revision: NonZeroU64,
) -> Result<&'a Grant, HostError> {
    state
        .scheduling
        .iter()
        .find(|grant| &grant.binding == binding && grant.watches && grant.covers(config_revision))
        .ok_or(HostError::Revoked)
}

/// Everything a review stays bound to besides the exact change.
pub(super) struct Seal<'a> {
    pub(super) key: &'a [u8; 32],
    pub(super) scope: ContentDigest,
    pub(super) binding: &'a Binding,
    pub(super) instance: &'a AssistantInstanceRef,
    pub(super) definition: &'a DefinitionRef,
    pub(super) config_revision: NonZeroU64,
    pub(super) sharing_revision: NonZeroU64,
}

impl Seal<'_> {
    fn review(
        &self,
        change: &Change,
        existing: Option<u64>,
        until: Timestamp,
    ) -> Result<String, HostError> {
        self.sign(
            "harw.personal-uia.watches.review/v1",
            &(change, existing),
            until,
        )
    }

    /// Each kind of review has its own `domain`, so none stands for another.
    pub(super) fn sign(
        &self,
        domain: &str,
        subject: &impl Serialize,
        until: Timestamp,
    ) -> Result<String, HostError> {
        let reviewed = Zeroizing::new(
            serde_json::to_vec(&(
                domain,
                self.scope,
                self.binding,
                self.instance,
                self.definition,
                self.config_revision,
                self.sharing_revision,
                subject,
                until,
            ))
            .map_err(|_| HostError::Revoked)?,
        );
        Ok(blake3::keyed_hash(self.key, &reviewed).to_hex().to_string())
    }
}

/// A stored watch at `now`. Its title is not stored, so a row has none. The
/// clock may have moved back since, but no time may lie in the future.
fn row(scope: ContentDigest, watch: &Watch, now: Timestamp) -> AssistantWatchRow {
    let past = |time: Timestamp| time.min(now);
    let last_verified_at = verified(scope, watch).map(past);
    AssistantWatchRow {
        id: watch.id.as_str().to_owned(),
        revision: REVISION,
        source: watch.source.clone(),
        predicate: watch.predicate.clone(),
        label: None,
        status: watch.status_at(now),
        freshness: watch.freshness(last_verified_at, now),
        last_verified_at,
        gap: watch.gap.map(|gap| AssistantWatchGap {
            since: past(gap.since),
            ..gap
        }),
        events: watch.events,
        last_event_at: watch.last_event_at.map(past),
        expires_at: watch.expires_at,
        max_events: watch.max_events,
    }
}

fn own<'a>(state: &'a State, binding: &Binding) -> Vec<&'a Watch> {
    let mut rows = state
        .watches
        .iter()
        .filter(|watch| &watch.binding == binding)
        .collect::<Vec<_>>();
    rows.sort_by(|left, right| left.id.as_str().cmp(right.id.as_str()));
    rows
}

fn page(
    state: &State,
    scope: ContentDigest,
    binding: &Binding,
    after: Option<&str>,
    limit: usize,
    now: Timestamp,
) -> Reply {
    let own = own(state, binding);
    let mut rest = own
        .iter()
        .filter(|watch| after.is_none_or(|after| watch.id.as_str() > after));
    let rows = rest
        .by_ref()
        .take(limit)
        .map(|watch| row(scope, watch, now))
        .collect::<Vec<_>>();
    let more = rest.next().is_some();
    Reply::Page {
        next: rows.last().filter(|_| more).map(|row| row.id.clone()),
        rows,
        total: u32::try_from(own.len()).ok(),
    }
}

/// Reasons stay local. A device only learns the kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Refusal {
    Conflict,
    Protected,
    Limit,
}

struct Staged {
    /// The same watch is stored already and still untouched.
    replay: bool,
    /// Creation of the watch which this change meets.
    existing: Option<u64>,
    label: Option<String>,
    end: Option<Timestamp>,
}

/// Apply one change to the opened state. The caller saves it or drops the
/// session. `granted` tells a device release from the local command.
#[allow(clippy::too_many_arguments)]
fn stage(
    state: &mut State,
    binding: &Binding,
    granted: bool,
    change: &Change,
    seen: Option<&Sighting>,
    created: u64,
    now: Timestamp,
    grant_expires_at: Timestamp,
) -> Result<Staged, Refusal> {
    if !change.valid() {
        return Err(Refusal::Protected);
    }
    let (id, source, predicate, expires_at, max_events) = match change {
        Change::Create {
            id,
            source,
            predicate,
            expires_at,
            max_events,
        } => (id, source, predicate, *expires_at, *max_events),
        Change::Remove { id, expected } => {
            let index = state
                .watches
                .iter()
                .position(|watch| watch.id.as_str() == id && &watch.binding == binding)
                .filter(|_| *expected == REVISION)
                .ok_or(Refusal::Conflict)?;
            let removed = state.watches.remove(index);
            return Ok(Staged {
                replay: false,
                existing: Some(removed.created),
                label: None,
                end: None,
            });
        }
    };
    let key = WorkId::try_from_str(id.as_str()).map_err(|_| Refusal::Protected)?;
    if !supports(source, predicate) {
        return Err(Refusal::Protected);
    }
    if let Some(stored) = state.watches.iter().find(|watch| watch.id == key) {
        if &stored.binding != binding {
            return Err(Refusal::Protected);
        }
        let untouched = stored.status_at(now) == AssistantWatchStatus::Active
            && stored.events == 0
            && stored.same_definition(source, predicate, expires_at, max_events);
        return if untouched {
            Ok(Staged {
                replay: true,
                existing: Some(stored.created),
                label: seen.and_then(|seen| seen.label.clone()),
                end: expires_at,
            })
        } else {
            Err(Refusal::Conflict)
        };
    }
    let seen = seen
        .filter(|seen| seen.proves(source))
        .ok_or(Refusal::Protected)?;
    // A watch never outlives the access of its device unnoticed.
    let timed = grant_expires_at != UNTIL_REVOKED;
    if expires_at.is_some_and(|end| end <= now || end.duration_since(now) > HORIZON)
        || timed && expires_at.is_none_or(|end| end > grant_expires_at)
    {
        return Err(Refusal::Protected);
    }
    if state.watches.len() >= MAX_WATCHES {
        let oldest = state
            .watches
            .iter()
            .enumerate()
            .filter(|(_, watch)| {
                watch.status_at(now) != AssistantWatchStatus::Active && watch.pending.is_empty()
            })
            .min_by_key(|(_, watch)| watch.created)
            .map(|(index, _)| index)
            .ok_or(Refusal::Limit)?;
        state.watches.remove(oldest);
    }
    // The first pass takes the current state. Until then nothing is verified.
    state.watches.push(Watch {
        id: key,
        created,
        binding: binding.clone(),
        granted,
        source: source.clone(),
        predicate: predicate.clone(),
        expires_at,
        max_events,
        status: AssistantWatchStatus::Active,
        cursor: None,
        last_verified_at: None,
        unreachable_since: None,
        outage_reported: Outage::default(),
        gap: None,
        events: 0,
        last_event_at: None,
        sequence: 0,
        pending: Vec::new(),
    });
    Ok(Staged {
        replay: false,
        existing: None,
        label: seen.label.clone(),
        end: expires_at,
    })
}

struct Decision {
    result: Reply,
    /// The answer may not be sent later.
    until: Timestamp,
    /// Deadline of the commit, only for a new change.
    save: Option<Timestamp>,
}

#[allow(clippy::too_many_arguments)]
fn decide(
    state: &mut State,
    seal: &Seal<'_>,
    change: &Change,
    seen: Option<&Sighting>,
    confirmation: Option<(&str, Timestamp)>,
    created: u64,
    now: Timestamp,
    expires_at: Timestamp,
) -> Result<Decision, HostError> {
    let answer = |result| Decision {
        result,
        until: expires_at,
        save: None,
    };
    let staged = match stage(
        state,
        seal.binding,
        true,
        change,
        seen,
        created,
        now,
        expires_at,
    ) {
        Ok(staged) => staged,
        Err(Refusal::Conflict) => return Ok(answer(Reply::Conflict)),
        Err(Refusal::Protected) => {
            let reason = seen.and_then(|seen| seen.refusal);
            return Ok(answer(Reply::Protected { reason }));
        }
        Err(Refusal::Limit) => return Ok(answer(Reply::LimitReached)),
    };
    let latest = now
        .checked_add(SignedDuration::from_secs(ASSISTANT_DOMAIN_REVIEW_SECS))
        .map_err(|_| HostError::Revoked)?
        .min(expires_at)
        .min(staged.end.unwrap_or(expires_at));
    let Some((review, until)) = confirmation else {
        return Ok(Decision {
            result: Reply::Review {
                review: seal.review(change, staged.existing, latest)?,
                review_until: latest,
                label: staged.label,
            },
            until: latest,
            save: None,
        });
    };
    // A lost answer is repeated. Its review named no stored watch yet.
    let confirmed = staged.replay
        || bool::from(
            review
                .as_bytes()
                .ct_eq(seal.review(change, staged.existing, until)?.as_bytes()),
        );
    if until <= now || until > latest || !confirmed {
        return Ok(answer(Reply::Conflict));
    }
    let result = match change {
        Change::Create { id, .. } => {
            let stored = state
                .watches
                .iter()
                .find(|watch| watch.id.as_str() == id)
                .ok_or_else(unavailable)?;
            Reply::Applied {
                row: Box::new(row(seal.scope, stored, now)),
            }
        }
        Change::Remove { id, .. } => Reply::Removed {
            id: id.clone(),
            revision: REVISION + 1,
        },
    };
    Ok(Decision {
        result,
        until: expires_at,
        save: (!staged.replay).then_some(until),
    })
}

#[derive(Debug, clap::Args)]
pub(super) struct Args {
    #[command(subcommand)]
    command: Command,
}

#[derive(clap::ValueEnum, Clone, Copy, Debug)]
enum On {
    /// Wartet auf eine Eingabe oder Freigabe.
    Waiting,
    /// Auftrag oder Ziel wurde als fertig gemeldet, eine Sitzung ist wieder bereit.
    Completed,
    /// Fehlgeschlagen, auch durch Zeitüberschreitung.
    Failed,
    /// Kann nicht von selbst fortfahren.
    Blocked,
    /// Stand unklar oder seit 10 Minuten nicht mehr geprüft.
    Stale,
    /// Seit mindestens 60 Sekunden nicht lesbar.
    Unreachable,
}

#[derive(clap::ValueEnum, Clone, Copy, Debug)]
enum Field {
    /// Zustand der Quelle.
    State,
    /// Titel einer Sitzung, auch innerhalb eines Projekts.
    Title,
}

#[derive(Debug, clap::Args)]
#[command(
    group(clap::ArgGroup::new("watched").required(true)
        .args(["session", "project", "job", "goal", "work", "approvals"])),
    group(clap::ArgGroup::new("trigger").required(true).args(["on", "change"])),
)]
struct Create {
    /// Stabile ID (1 bis 80 ASCII-Buchstaben, Ziffern, Bindestrich oder Unterstrich).
    #[arg(long)]
    id: String,
    /// ID einer Sitzung dieses Gateways.
    #[arg(long)]
    session: Option<String>,
    /// Projektschlüssel eines vertrauten Ordners.
    #[arg(long)]
    project: Option<String>,
    /// ID eines gespeicherten Auftrags.
    #[arg(long)]
    job: Option<String>,
    /// ID eines Ziels, das bearbeitet wird.
    #[arg(long)]
    goal: Option<String>,
    /// Kennung aus der Arbeitsliste, nur für Aufträge und Zyklen.
    #[arg(long)]
    work: Option<String>,
    /// Alle Arbeiten dieser UIA, die auf eine Entscheidung warten.
    #[arg(long)]
    approvals: bool,
    /// Ereignisse, die einmal gemeldet werden, durch Komma getrennt.
    #[arg(long, value_enum, value_delimiter = ',')]
    on: Vec<On>,
    /// Stattdessen nur Änderungen dieser Felder melden, durch Komma getrennt.
    #[arg(long, value_enum, value_delimiter = ',', requires = "poll_seconds")]
    change: Vec<Field>,
    /// Abstand der Prüfungen für --change, 60 bis 86400 Sekunden.
    #[arg(long, requires = "change")]
    poll_seconds: Option<u32>,
    /// Ende mit UTC-Offset (RFC 3339). Ohne Ende gilt die Beobachtung, bis sie entfernt wird.
    #[arg(long)]
    until: Option<String>,
    /// Endet nach so vielen Meldungen.
    #[arg(long)]
    max_events: Option<NonZeroU16>,
    /// Bestätigung der Vorschau mit unveränderten Parametern.
    #[arg(long)]
    confirm: Option<String>,
}

#[derive(Debug, clap::Subcommand)]
enum Command {
    /// Legt eine lesende Beobachtung an.
    ///
    /// Jedes Ereignis erscheint einmal im eigenen Posteingang. Die Quelle erfährt davon nichts.
    Create(Box<Create>),
    /// Zeigt die Beobachtungen dieses Geräts mit Stand, Lücken und Zahl der Ereignisse.
    List,
    /// Entfernt eine Beobachtung dieses Geräts.
    Remove {
        #[arg(long)]
        id: String,
        /// Bestätigung der Vorschau mit unveränderten Parametern.
        #[arg(long)]
        confirm: Option<String>,
    },
}

impl Create {
    fn source(&self) -> Result<AssistantWatchSource, HostError> {
        use AssistantWatchSource as S;
        let invalid = || denied("Ungültige Quellen-ID.");
        Ok(
            match (
                &self.session,
                &self.project,
                &self.job,
                &self.goal,
                &self.work,
                self.approvals,
            ) {
                (Some(session), None, None, None, None, false) => S::Session {
                    node: None,
                    session: SessionId::try_from_str(session.as_str()).map_err(|_| invalid())?,
                },
                (None, Some(project), None, None, None, false) => S::Project {
                    node: None,
                    project: project.clone(),
                },
                (None, None, Some(job), None, None, false) => S::Job {
                    node: None,
                    job: WorkId::try_from_str(job.as_str()).map_err(|_| invalid())?,
                },
                (None, None, None, Some(goal), None, false) => S::Goal {
                    node: None,
                    goal: goal.clone(),
                },
                (None, None, None, None, Some(work), false) => S::Work { work: work.clone() },
                (None, None, None, None, None, true) => S::Approvals,
                _ => return Err(denied("Genau eine Quelle auswählen.")),
            },
        )
    }

    /// The same change and limits as a remote request.
    fn change(&self) -> Result<Change, HostError> {
        let predicate = match self.poll_seconds {
            Some(poll_seconds) => AssistantWatchPredicate::Change {
                fields: self
                    .change
                    .iter()
                    .map(|field| match field {
                        Field::State => AssistantWatchField::State,
                        Field::Title => AssistantWatchField::Title,
                    })
                    .collect(),
                poll_seconds,
            },
            None => AssistantWatchPredicate::Events {
                on: self
                    .on
                    .iter()
                    .map(|event| match event {
                        On::Waiting => AssistantWatchEvent::Waiting,
                        On::Completed => AssistantWatchEvent::Completed,
                        On::Failed => AssistantWatchEvent::Failed,
                        On::Blocked => AssistantWatchEvent::Blocked,
                        On::Stale => AssistantWatchEvent::Stale,
                        On::Unreachable => AssistantWatchEvent::Unreachable,
                    })
                    .collect(),
            },
        };
        let source = self.source()?;
        let fits = supports(&source, &predicate);
        let change = Change::Create {
            id: self.id.clone(),
            source,
            predicate,
            expires_at: self
                .until
                .as_deref()
                .map(|until| {
                    until
                        .parse::<Timestamp>()
                        .map_err(|_| denied("Ungültiges Ende mit UTC-Offset."))
                })
                .transpose()?,
            max_events: self.max_events,
        };
        if !fits || !change.valid() {
            return Err(denied(
                "ID, Quelle oder Auslöser sind ungültig oder passen nicht zusammen.",
            ));
        }
        Ok(change)
    }
}

const NOT_OBSERVING: &str = "Dieses Gerät darf Aktivität nicht beobachten.";

/// Read the source of a new watch before the notebook is opened.
pub(super) fn look(
    home: &Path,
    target: &Target,
    args: &Args,
) -> Result<Option<Sighting>, HostError> {
    let Command::Create(create) = &args.command else {
        return Ok(None);
    };
    create.change()?;
    let wanted = create.source()?;
    let (source, record, grant_revision, grant_expires_at, observe) =
        authorized_owner(home, target, None, |owner| {
            let source = Source {
                home: home.to_owned(),
                remote: target.remote_dir().to_owned(),
                profile: target.profile_name().to_owned(),
                identity: target.directory_identity()?,
                instance: AssistantInstanceRef {
                    key: owner.record.instance.clone(),
                    coordinator: CoordinatorRef {
                        node: owner.record.coordinator_node.clone(),
                        key_fingerprint: owner.record.coordinator_key,
                        epoch: owner.epoch,
                    },
                },
                directory: Arc::new(owner.dir.try_clone()?),
            };
            Ok((
                source,
                owner.record.clone(),
                owner.grant.revision,
                owner.grant.expires_at,
                observes(owner),
            ))
        })?;
    if !observe {
        return Err(denied(NOT_OBSERVING));
    }
    let profile = harw_home::profile_dir(home, target.profile_name()).map_err(|_| unavailable())?;
    let sight = Sight {
        source: &source,
        record: &record,
        member: target.member(),
        grant_revision,
        grant_expires_at,
        observe,
        instance_dir: &target.instance_dir(),
        jobs: &JobStore::new(&profile),
        attached: &|| true,
        work: OnceCell::new(),
        folders: OnceCell::new(),
    };
    sight.read(&wanted, remote::Ask::Create)
}

/// Bound to the reviewed change and the watch it meets. The notebook revision
/// is left out, because the gateway saves observations in the background.
fn approval(
    binding: &Binding,
    record: &PersonalUiaRecord,
    epoch: NonZeroU64,
    change: &Change,
    existing: Option<u64>,
) -> Result<ContentDigest, HostError> {
    digest(&(
        "harw.personal-uia.notebook.watch/v1",
        binding,
        record,
        epoch,
        change,
        existing,
    ))
}

pub(super) fn manage(
    owner: &Owner<'_>,
    session: &mut Session<'_>,
    binding: &Binding,
    args: Args,
    seen: Option<&Sighting>,
) -> Result<Value, HostError> {
    if !observes(owner) {
        return Err(denied(NOT_OBSERVING));
    }
    let now = Timestamp::now();
    let (change, confirm) = match args.command {
        Command::List => {
            let rows = own(&session.state, binding)
                .into_iter()
                .map(|watch| {
                    let row = row(owner.scope, watch, now);
                    json!({
                        "id": row.id, "source": row.source, "predicate": row.predicate,
                        "status": row.status, "freshness": row.freshness,
                        "last_verified_at": row.last_verified_at, "gap": row.gap,
                        "events": row.events, "last_event_at": row.last_event_at,
                        "undelivered_events": watch.pending.len(),
                        "expires_at": row.expires_at, "max_events": row.max_events,
                        "created_through_device_grant": watch.granted,
                    })
                })
                .collect::<Vec<_>>();
            return Ok(json!({"watches": rows}));
        }
        Command::Create(create) => (create.change()?, create.confirm),
        Command::Remove { id, confirm } => (
            Change::Remove {
                id,
                expected: REVISION,
            },
            confirm,
        ),
    };
    let created = session.next_revision()?;
    let staged = stage(
        &mut session.state,
        binding,
        false,
        &change,
        seen,
        created,
        now,
        owner.grant.expires_at,
    )
    .map_err(|refusal| {
        denied(match refusal {
            Refusal::Conflict => {
                "Diese Beobachtung fehlt oder besteht bereits in anderer Form. Stand mit watch list prüfen."
            }
            Refusal::Protected => {
                "Die Quelle ist nicht sichtbar oder das Ende ist nicht zulässig. Bei befristeter Gerätefreigabe ist ein Ende innerhalb der Freigabe nötig."
            }
            Refusal::Limit => {
                "Die Höchstzahl der Beobachtungen ist erreicht. Zuerst eine Beobachtung entfernen."
            }
        })
    })?;
    if staged.replay {
        return Ok(json!({"state": "unchanged", "change": change}));
    }
    let token = approval(binding, owner.record, owner.epoch, &change, staged.existing)?;
    if !confirmed(confirm.as_deref(), token)? {
        return Ok(json!({
            "state": "preview", "device": binding.device, "change": change,
            "label": staged.label, "confirmation": token,
            "reads": ["state", "title", "timestamps"], "reported_to": "own_inbox_once_per_event",
            "sends_to_source": false, "can_approve": false, "model_access": false,
            "until_removed": matches!(&change,
                Change::Create { expires_at: None, max_events: None, .. }),
        }));
    }
    session.save_guarded(owner.grant.expires_at, None, || {
        owner.require_live(owner.grant.expires_at).is_ok()
    })?;
    Ok(json!({"state": "applied", "change": change}))
}

/// One untouched local watch of a fixed device.
#[cfg(test)]
pub(super) fn sample(id: &str) -> Result<Watch, Box<dyn std::error::Error>> {
    Ok(Watch {
        id: WorkId::try_from_str(id)?,
        created: 1,
        binding: Binding {
            device: harw_types::DeviceId::try_from_str("phone")?,
            enrollment: 1,
            grant_revision: NonZeroU64::MIN,
            digest: ContentDigest::of(b"phone"),
        },
        granted: false,
        source: AssistantWatchSource::Work { work: "job".into() },
        predicate: AssistantWatchPredicate::Events {
            on: vec![AssistantWatchEvent::Completed, AssistantWatchEvent::Failed],
        },
        expires_at: None,
        max_events: None,
        status: AssistantWatchStatus::Active,
        cursor: None,
        last_verified_at: None,
        unreachable_since: None,
        outage_reported: Outage::default(),
        gap: None,
        events: 0,
        last_event_at: None,
        sequence: 0,
        pending: Vec::new(),
    })
}

#[cfg(test)]
mod tests {
    use std::{fs, os::unix::fs::PermissionsExt as _};

    use clap::Parser;
    use harw_types::{DeviceId, NodeId};

    use super::*;
    use crate::personal_uia_workbench::store::Sharing;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    fn record() -> TestResult<PersonalUiaRecord> {
        Ok(serde_json::from_value(json!({
            "instance": {"scope": {"issuer": "issuer", "issuer_key_fingerprint": vec![1_u8; 32],
                "tenant": "tenant", "user_id": "user"}, "instance_id": "assistant"},
            "coordinator_node": "issuer",
            "coordinator_key": vec![1_u8; 32],
            "canonical_session": "canonical",
            "definition": {"id": "definition", "revision": 1, "digest": "ab".repeat(32)},
            "config_revision": 1,
        }))?)
    }

    fn member() -> TestResult<VerifiedUserMembership> {
        Ok(VerifiedUserMembership {
            user_id: "user".into(),
            tenant: "tenant".try_into()?,
            device: DeviceId::try_from_str("phone")?,
            node: NodeId::try_from_str("phone-node")?,
            key_fingerprint: [2; 32],
            issued_revision: 1,
        })
    }

    struct Fixture {
        _root: tempfile::TempDir,
        dir: File,
        scope: ContentDigest,
        record: PersonalUiaRecord,
        member: VerifiedUserMembership,
        now: Timestamp,
    }

    impl Fixture {
        /// The scope is unique, because verifications are kept per process.
        fn new() -> TestResult<Self> {
            let root = tempfile::tempdir()?;
            fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700))?;
            Ok(Self {
                dir: File::open(root.path())?,
                scope: ContentDigest::of(root.path().to_string_lossy().as_bytes()),
                _root: root,
                record: record()?,
                member: member()?,
                now: Timestamp::now(),
            })
        }

        /// A notebook whose device may manage watches.
        fn state(&self) -> TestResult<State> {
            let mut state = Session::open(&self.dir, self.scope)?.state;
            let binding = sample("one")?.binding;
            let revision = |value| NonZeroU64::new(value).ok_or("revision");
            state.enrolled.push(binding.clone());
            state.sharing.push(Sharing {
                binding: binding.clone(),
                revision: revision(2)?,
                writable: false,
            });
            state.scheduling.push(Grant {
                binding,
                revision: revision(3)?,
                config_revision: self.record.config_revision,
                notebook_revision: revision(2)?,
                reminders: Vec::new(),
                key: [7; 32],
                automation_reminders: false,
                automation_research: false,
                automation_thinking: false,
                watches: true,
            });
            Ok(state)
        }

        fn instance(&self) -> AssistantInstanceRef {
            AssistantInstanceRef {
                key: self.record.instance.clone(),
                coordinator: CoordinatorRef {
                    node: self.record.coordinator_node.clone(),
                    key_fingerprint: self.record.coordinator_key,
                    epoch: NonZeroU64::MIN,
                },
            }
        }

        /// Answer on a copy and keep it only like the provider would save it.
        fn call(
            &self,
            state: &mut State,
            action: Action,
            seen: Option<&Sighting>,
            created: u64,
            expires_at: Timestamp,
        ) -> TestResult<Reply> {
            let mut copy: State = serde_json::from_value(serde_json::to_value(&*state)?)?;
            let binding = sample("one")?.binding;
            let instance = self.instance();
            let grant = released(&copy, &binding, self.record.config_revision)?;
            let (key, sharing_revision) = (grant.key, grant.revision);
            let seal = Seal {
                key: &key,
                scope: self.scope,
                binding: &binding,
                instance: &instance,
                definition: &self.record.definition,
                config_revision: self.record.config_revision,
                sharing_revision,
            };
            let (result, save) = match &action {
                Action::Page { after, limit } => (
                    page(
                        &copy,
                        self.scope,
                        &binding,
                        after.as_deref(),
                        usize::from(*limit),
                        self.now,
                    ),
                    None,
                ),
                Action::Preview { change } => {
                    let decision = decide(
                        &mut copy, &seal, change, seen, None, created, self.now, expires_at,
                    )?;
                    (decision.result, decision.save)
                }
                Action::Apply {
                    change,
                    review,
                    review_until,
                } => {
                    let decision = decide(
                        &mut copy,
                        &seal,
                        change,
                        seen,
                        Some((review.as_str(), *review_until)),
                        created,
                        self.now,
                        expires_at,
                    )?;
                    (decision.result, decision.save)
                }
                // Tested with the switch itself.
                Action::Decisions { .. } => return Err("decisions".into()),
            };
            let request = AssistantWatchesRequest {
                instance: instance.clone(),
                definition: self.record.definition.clone(),
                config_revision: self.record.config_revision,
                grant_revision: NonZeroU64::MIN,
                sharing_revision: Some(sharing_revision),
                action,
            };
            let reply = AssistantWatchesReply {
                instance,
                definition: self.record.definition.clone(),
                config_revision: self.record.config_revision,
                grant_revision: NonZeroU64::MIN,
                sharing_revision,
                checked_at: self.now,
                expires_at,
                writable: true,
                result,
            };
            reply.validate_for(&request).map_err(|_| "wire contract")?;
            if save.is_some() {
                assert!(valid(&copy, created));
                *state = copy;
            }
            Ok(reply.result)
        }

        fn outlet(&self, grant_revision: NonZeroU64, language: UiLanguage) -> Outlet<'_> {
            Outlet {
                dir: &self.dir,
                record: &self.record,
                member: &self.member,
                grant_revision,
                language,
            }
        }
    }

    fn create(id: &str, expires_at: Option<Timestamp>) -> TestResult<Change> {
        let watch = sample(id)?;
        Ok(Change::Create {
            id: id.into(),
            source: watch.source,
            predicate: watch.predicate,
            expires_at,
            max_events: None,
        })
    }

    fn sight(rows: usize, now: Timestamp) -> Sighting {
        let reading = Reading {
            key: ContentDigest::of(b"job"),
            state: Condition::Active,
            changed_at: now,
            revision: 1,
            title: ContentDigest::of(b""),
            shared: None,
        };
        Sighting {
            label: Some("Nightly build".into()),
            ..Sighting::plain(Observation::Readings(vec![reading; rows]))
        }
    }

    fn list() -> Action {
        Action::Page {
            after: None,
            limit: 16,
        }
    }

    fn reviewed(change: &Change, reply: Reply) -> TestResult<Action> {
        let Reply::Review {
            review,
            review_until,
            ..
        } = reply
        else {
            return Err("no review".into());
        };
        Ok(Action::Apply {
            change: change.clone(),
            review,
            review_until,
        })
    }

    #[test]
    fn a_lasting_watch_is_reviewed_applied_repeated_and_removed() -> TestResult {
        let fixture = Fixture::new()?;
        let mut state = fixture.state()?;
        let seen = sight(1, fixture.now);
        let change = create("one", None)?;
        let preview = Action::Preview {
            change: change.clone(),
        };
        let mut call = |action: &Action, seen, created| {
            fixture.call(&mut state, action.clone(), seen, created, UNTIL_REVOKED)
        };
        let review = call(&preview, Some(&seen), 5)?;
        assert!(matches!(&review, Reply::Review { label: Some(_), .. }));
        let apply = reviewed(&change, review)?;
        let mut other = apply.clone();
        if let Action::Apply { review, .. } = &mut other {
            *review = "cd".repeat(32);
        }
        assert!(matches!(call(&other, Some(&seen), 5)?, Reply::Conflict));
        let Reply::Applied { row } = call(&apply, Some(&seen), 5)? else {
            return Err("not applied".into());
        };
        assert!(row.expires_at.is_none() && row.max_events.is_none());
        // The same request again is no second watch, also after other saves.
        assert!(matches!(
            call(&apply, Some(&seen), 9)?,
            Reply::Applied { .. }
        ));
        assert!(matches!(
            call(&list(), None, 9)?,
            Reply::Page { rows, total: Some(1), next: None } if rows.len() == 1
        ));

        let wrong = Change::Remove {
            id: "one".into(),
            expected: 2,
        };
        let refused = call(&Action::Preview { change: wrong }, None, 9)?;
        assert!(matches!(refused, Reply::Conflict));
        let remove = Change::Remove {
            id: "one".into(),
            expected: REVISION,
        };
        let review = call(
            &Action::Preview {
                change: remove.clone(),
            },
            None,
            9,
        )?;
        let remove = reviewed(&remove, review)?;
        assert!(matches!(
            call(&remove, None, 9)?,
            Reply::Removed { revision: 2, .. }
        ));
        assert!(matches!(call(&remove, None, 10)?, Reply::Conflict));
        Ok(())
    }

    #[test]
    fn a_device_without_the_right_is_refused_and_sees_only_its_own_watches() -> TestResult {
        let fixture = Fixture::new()?;
        let mut state = fixture.state()?;
        let binding = sample("one")?.binding;
        for grant in &mut state.scheduling {
            grant.watches = false;
        }
        let config = fixture.record.config_revision;
        assert!(released(&state, &binding, config).is_err());
        assert!(
            fixture
                .call(&mut state, list(), None, 5, UNTIL_REVOKED)
                .is_err()
        );
        for grant in &mut state.scheduling {
            grant.watches = true;
        }
        assert!(released(&state, &binding, config).is_ok());
        // A later revision of the instance keeps the release, an earlier one has none.
        let later = NonZeroU64::new(2).ok_or("config")?;
        assert!(released(&state, &binding, later).is_ok());
        for grant in &mut state.scheduling {
            grant.config_revision = later;
        }
        assert!(released(&state, &binding, config).is_err());
        for grant in &mut state.scheduling {
            grant.config_revision = config;
        }

        let mut foreign = sample("foreign")?;
        foreign.binding.device = DeviceId::try_from_str("tablet")?;
        state.enrolled.push(foreign.binding.clone());
        state.watches = vec![sample("two")?, foreign, sample("one")?];
        let page = fixture.call(&mut state, list(), None, 5, UNTIL_REVOKED)?;
        let Reply::Page { rows, total, .. } = page else {
            return Err("no page".into());
        };
        let ids = rows.iter().map(|row| row.id.as_str()).collect::<Vec<_>>();
        assert_eq!((ids, total), (vec!["one", "two"], Some(2)));
        let next = Action::Page {
            after: None,
            limit: 1,
        };
        assert!(matches!(
            fixture.call(&mut state, next, None, 5, UNTIL_REVOKED)?,
            Reply::Page { next: Some(next), .. } if next == "one"
        ));

        // The ID of another device is refused without a reason, also a removal.
        let seen = sight(1, fixture.now);
        let taken = stage(
            &mut state,
            &binding,
            true,
            &create("foreign", None)?,
            Some(&seen),
            5,
            fixture.now,
            UNTIL_REVOKED,
        );
        assert_eq!(taken.err(), Some(Refusal::Protected));
        let remove = Change::Remove {
            id: "foreign".into(),
            expected: REVISION,
        };
        let taken = stage(
            &mut state,
            &binding,
            true,
            &remove,
            None,
            5,
            fixture.now,
            UNTIL_REVOKED,
        );
        assert_eq!(taken.err(), Some(Refusal::Conflict));
        assert_eq!(state.watches.len(), 3);
        Ok(())
    }

    #[test]
    fn a_device_still_manages_its_watches_after_a_model_change_or_a_pause() -> TestResult {
        let mut fixture = Fixture::new()?;
        let mut state = fixture.state()?;
        let seen = sight(1, fixture.now);
        let change = create("one", None)?;
        let preview = Action::Preview {
            change: change.clone(),
        };
        let review = fixture.call(&mut state, preview.clone(), Some(&seen), 5, UNTIL_REVOKED)?;
        let earlier = reviewed(&change, review)?;

        fixture.record.config_revision = NonZeroU64::new(3).ok_or("config")?;
        // The review from before the change stays invalid.
        assert!(matches!(
            fixture.call(&mut state, earlier, Some(&seen), 5, UNTIL_REVOKED)?,
            Reply::Conflict
        ));
        assert!(state.watches.is_empty());
        let review = fixture.call(&mut state, preview, Some(&seen), 5, UNTIL_REVOKED)?;
        let apply = reviewed(&change, review)?;
        assert!(matches!(
            fixture.call(&mut state, apply, Some(&seen), 5, UNTIL_REVOKED)?,
            Reply::Applied { .. }
        ));
        assert_eq!(state.watches.len(), 1);
        Ok(())
    }

    #[test]
    fn a_new_watch_needs_a_visible_source_and_an_end_within_a_timed_grant() -> TestResult {
        let fixture = Fixture::new()?;
        let now = fixture.now;
        let later = |hours| now.checked_add(SignedDuration::from_hours(hours));
        let binding = sample("one")?.binding;
        let visible = sight(1, now);
        let empty = sight(0, now);
        let lost = Sighting::plain(Observation::Lost);
        let unreadable = Sighting::plain(Observation::Unavailable);
        for (seen, end, grant, accepted) in [
            (Some(&visible), None, UNTIL_REVOKED, true),
            (Some(&empty), None, UNTIL_REVOKED, false),
            (Some(&lost), None, UNTIL_REVOKED, false),
            (Some(&unreadable), None, UNTIL_REVOKED, false),
            (None, None, UNTIL_REVOKED, false),
            (Some(&visible), None, later(24)?, false),
            (Some(&visible), Some(later(25)?), later(24)?, false),
            (Some(&visible), Some(later(23)?), later(24)?, true),
            (Some(&visible), Some(now), UNTIL_REVOKED, false),
            (Some(&visible), Some(later(367 * 24)?), UNTIL_REVOKED, false),
        ] {
            let mut state = fixture.state()?;
            let staged = stage(
                &mut state,
                &binding,
                true,
                &create("one", end)?,
                seen,
                5,
                now,
                grant,
            );
            assert_eq!(staged.err(), (!accepted).then_some(Refusal::Protected));
            assert_eq!(state.watches.len(), usize::from(accepted));
        }
        Ok(())
    }

    #[test]
    fn a_full_notebook_replaces_only_an_ended_and_delivered_watch() -> TestResult {
        let fixture = Fixture::new()?;
        let binding = sample("one")?.binding;
        let mut state = fixture.state()?;
        for index in 0..MAX_WATCHES {
            state.watches.push(sample(&format!("watch-{index}"))?);
        }
        let seen = sight(1, fixture.now);
        let add = |state: &mut State| -> TestResult<Option<Refusal>> {
            let change = create("new", None)?;
            let staged = stage(
                state,
                &binding,
                true,
                &change,
                Some(&seen),
                5,
                fixture.now,
                UNTIL_REVOKED,
            );
            Ok(staged.err())
        };
        assert_eq!(add(&mut state)?, Some(Refusal::Limit));
        state.watches[3].status = AssistantWatchStatus::Expired;
        state.watches[3].sequence = 1;
        state.watches[3].pending.push(Event {
            sequence: 1,
            notice: Notice::Changed,
            at: fixture.now,
            shared: None,
        });
        assert_eq!(add(&mut state)?, Some(Refusal::Limit));
        state.watches[3].settle(1);
        assert_eq!(add(&mut state)?, None);
        assert_eq!(state.watches.len(), MAX_WATCHES);
        assert!(!state.watches.iter().any(|w| w.id.as_str() == "watch-3"));
        assert!(valid(&state, 5));
        Ok(())
    }

    fn failed(watch: Watch, shared: Option<WorkId>, at: Timestamp) -> Watch {
        let reading = Reading {
            key: ContentDigest::of(b"job"),
            state: Condition::Failed,
            changed_at: at,
            revision: 3,
            title: ContentDigest::of(b""),
            shared,
        };
        step(watch, Observation::Readings(vec![reading]), at).0
    }

    #[test]
    fn a_crash_after_the_entry_repeats_nothing() -> TestResult {
        let fixture = Fixture::new()?;
        let at = fixture.now;
        let stored = failed(sample("one")?, None, at);
        assert_eq!(stored.pending.len(), 1);
        let entries = |watch: &Watch| -> TestResult<bool> {
            let event = watch.pending.first().ok_or("event")?;
            let outlet = fixture.outlet(NonZeroU64::MIN, UiLanguage::English);
            let key = outlet.key(watch, event)?;
            Ok(notices::reported(
                &fixture.dir,
                &fixture.record.instance,
                &key,
            )?)
        };
        assert!(!entries(&stored)?);
        let first = fixture.outlet(NonZeroU64::MIN, UiLanguage::English);
        let mut lost = stored.clone();
        assert_eq!(first.settle(&mut lost, at), (true, false));
        assert!(lost.pending.is_empty() && lost.gap.is_none());
        // The notebook was not saved. The next pass has another grant and
        // language and still recognises the entry.
        assert!(entries(&stored)?);
        let second = fixture.outlet(NonZeroU64::new(2).ok_or("grant")?, UiLanguage::German);
        let mut again = stored.clone();
        assert_eq!(second.settle(&mut again, at), (true, false));
        assert!(again.pending.is_empty());

        // An ID which is used again gets its own entries.
        let mut renewed = stored;
        renewed.created = 7;
        assert!(!entries(&renewed)?);
        // An event which the inbox accepts no longer becomes a visible gap.
        let late = at.checked_add(RETRY)?;
        let undelivered = renewed.clone();
        assert_eq!(first.settle(&mut renewed, late), (true, false));
        assert!(!entries(&undelivered)?);
        assert!(renewed.gap.is_some_and(|gap| gap.since == at));
        Ok(())
    }

    #[test]
    fn a_shared_entry_is_left_to_the_work_notice_and_never_doubled() -> TestResult {
        let fixture = Fixture::new()?;
        let shared = WorkId::try_from_str("work-entry")?;
        let at = fixture.now.checked_sub(HEAD_START)?;
        let mut watch = failed(sample("one")?, Some(shared.clone()), at);
        let outlet = fixture.outlet(NonZeroU64::MIN, UiLanguage::English);
        let early = at.checked_add(SignedDuration::from_secs(59))?;
        assert_eq!(outlet.settle(&mut watch, early), (false, false));
        assert_eq!(watch.pending.len(), 1);
        notices::enqueue(
            &Writer {
                dir: &fixture.dir,
                record: &fixture.record,
                member: &fixture.member,
                grant_revision: NonZeroU64::MIN,
                due: None,
                created_at: at,
                retry_until: at.checked_add(RETRY)?,
            },
            AssistantNoticeKind::Work,
            &shared,
            None,
            "Work failed.",
            None,
        )?;
        assert_eq!(outlet.settle(&mut watch, early), (true, false));
        assert!(watch.pending.is_empty() && watch.events == 1);

        // Without a work notice the watch enters it after the head start.
        let other = WorkId::try_from_str("work-other")?;
        let mut alone = failed(sample("two")?, Some(other.clone()), at);
        assert_eq!(outlet.settle(&mut alone, fixture.now), (true, false));
        assert!(notices::reported(
            &fixture.dir,
            &fixture.record.instance,
            &other
        )?);
        Ok(())
    }

    #[test]
    fn a_mere_verification_is_stored_only_now_and_then() -> TestResult {
        let fixture = Fixture::new()?;
        let mut state = fixture.state()?;
        state.watches.push(sample("one")?);
        let reading = || sight(1, fixture.now).observation;
        let mut pass = |seconds: i64| -> TestResult<bool> {
            let now = fixture
                .now
                .checked_add(SignedDuration::from_secs(seconds))?;
            let before = state.watches.clone();
            let seen = before
                .iter()
                .map(|watch| (watch, Some((reading(), now))))
                .collect();
            let (changed, moved) = advance(&mut state, fixture.scope, seen, now);
            for watch in &moved {
                remember(fixture.scope, watch);
            }
            if !changed {
                state.watches = before;
            }
            Ok(changed)
        };
        assert!(pass(0)?);
        assert!(!pass(20)?);
        assert!(!pass(899)?);
        assert!(pass(900)?);
        let watch = state.watches.first().ok_or("watch")?;
        assert_eq!(verified(fixture.scope, watch), watch.last_verified_at);
        state.watches.clear();
        forget_removed(fixture.scope, &state);
        assert!(verified(fixture.scope, &sample("one")?).is_none());
        Ok(())
    }

    #[test]
    fn a_local_confirmation_survives_an_unrelated_save() -> TestResult {
        let fixture = Fixture::new()?;
        let binding = sample("one")?.binding;
        let change = create("one", None)?;
        let seen = sight(1, fixture.now);
        let token = |state: &mut State, created| -> TestResult<ContentDigest> {
            let staged = stage(
                state,
                &binding,
                false,
                &change,
                Some(&seen),
                created,
                fixture.now,
                UNTIL_REVOKED,
            )
            .map_err(|_| "stage")?;
            Ok(approval(
                &binding,
                &fixture.record,
                NonZeroU64::MIN,
                &change,
                staged.existing,
            )?)
        };
        let first = token(&mut fixture.state()?, 5)?;
        assert_eq!(first, token(&mut fixture.state()?, 9)?);
        // A stored watch with this ID is something else to confirm.
        let mut occupied = fixture.state()?;
        occupied.watches.push(sample("one")?);
        assert_ne!(first, token(&mut occupied, 9)?);
        Ok(())
    }

    #[test]
    fn a_foreign_node_has_no_reader() -> TestResult {
        let record = record()?;
        let session = |node: Option<&str>| -> TestResult<AssistantWatchSource> {
            Ok(AssistantWatchSource::Session {
                node: node.map(NodeId::try_from_str).transpose()?,
                session: "one".try_into()?,
            })
        };
        assert!(here(&session(None)?, &record));
        assert!(here(&session(Some("issuer"))?, &record));
        assert!(!here(&session(Some("other"))?, &record));
        let node = AssistantWatchSource::Node {
            node: "issuer".try_into()?,
        };
        assert!(!here(&node, &record));
        Ok(())
    }

    fn elsewhere(session: &str) -> TestResult<AssistantWatchSource> {
        Ok(AssistantWatchSource::Session {
            node: Some("other".try_into()?),
            session: session.try_into()?,
        })
    }

    #[test]
    fn only_a_source_on_another_server_is_refused_with_its_reason() -> TestResult {
        use AssistantWatchRefusal as Why;
        let fixture = Fixture::new()?;
        let mut state = fixture.state()?;
        let mut change = create("one", None)?;
        let mut preview = |change: &Change, seen: &Sighting| {
            let action = Action::Preview {
                change: change.clone(),
            };
            fixture.call(&mut state, action, Some(seen), 5, UNTIL_REVOKED)
        };
        let lost = Sighting::plain(Observation::Lost);
        assert!(matches!(
            preview(&change, &lost)?,
            Reply::Protected { reason: None }
        ));

        if let Change::Create { source, .. } = &mut change {
            *source = elsewhere("one")?;
        }
        for why in [
            Why::NotConnected,
            Why::NotReachable,
            Why::NoRight,
            Why::NotOffered,
        ] {
            let seen = Sighting::elsewhere(remote::Look::Refused(why)).ok_or("sighting")?;
            // Not reachable is no proof that the source is missing.
            assert_eq!(
                seen.observation == Observation::Unavailable,
                why == Why::NotReachable
            );
            assert!(matches!(
                preview(&change, &seen)?,
                Reply::Protected { reason: Some(found) } if found == why
            ));
        }
        assert!(Sighting::elsewhere(remote::Look::Asking).is_none());
        let seen = Sighting::elsewhere(remote::Look::Seen(remote::Answer {
            at: fixture.now,
            observation: sight(1, fixture.now).observation,
            label: Some("Nightly build".into()),
        }))
        .ok_or("sighting")?;
        assert_eq!(seen.at, Some(fixture.now));
        assert!(matches!(
            preview(&change, &seen)?,
            Reply::Review { label: Some(_), .. }
        ));
        Ok(())
    }

    #[test]
    fn a_server_may_be_added_while_it_is_off() -> TestResult {
        let fixture = Fixture::new()?;
        let mut state = fixture.state()?;
        let change = Change::Create {
            id: "server".into(),
            source: AssistantWatchSource::Node {
                node: "other".try_into()?,
            },
            predicate: AssistantWatchPredicate::Events {
                on: vec![AssistantWatchEvent::Unreachable],
            },
            expires_at: None,
            max_events: None,
        };
        let mut add = |seen: &Sighting| -> TestResult<Option<Refusal>> {
            let staged = stage(
                &mut state,
                &sample("one")?.binding,
                true,
                &change,
                Some(seen),
                5,
                fixture.now,
                UNTIL_REVOKED,
            );
            Ok(staged.err())
        };
        let refused = remote::Look::Refused(AssistantWatchRefusal::NotConnected);
        let refused = Sighting::elsewhere(refused).ok_or("sighting")?;
        assert_eq!(add(&refused)?, Some(Refusal::Protected));
        assert_eq!(add(&Sighting::plain(Observation::Unavailable))?, None);
        assert_eq!(state.watches.len(), 1);
        assert!(valid(&state, 5));
        Ok(())
    }

    #[test]
    fn an_answer_of_another_server_counts_once_and_a_lost_connection_is_none() -> TestResult {
        use Condition as C;
        let fixture = Fixture::new()?;
        let mut state = fixture.state()?;
        state.watches.push(Watch {
            source: elsewhere("one")?,
            predicate: AssistantWatchPredicate::Events {
                on: vec![
                    AssistantWatchEvent::Waiting,
                    AssistantWatchEvent::Completed,
                    AssistantWatchEvent::Unreachable,
                ],
            },
            ..sample("one")?
        });
        let after = |seconds| fixture.now.checked_add(SignedDuration::from_secs(seconds));
        // The answer and its time, then the time of the pass and all events.
        for (seen, at, now, events) in [
            (Some((C::Active, 0)), 0, 20, 0),
            (Some((C::Waiting, 30)), 40, 60, 1),
            // The same answer again, also after a restart.
            (Some((C::Waiting, 30)), 40, 80, 1),
            // A late answer from before the last one.
            (Some((C::Idle, 35)), 39, 90, 1),
            (None, 100, 120, 1),
            (None, 100, 180, 1),
            (None, 159, 190, 1),
            (None, 160, 200, 2),
            (None, 300, 320, 2),
            (Some((C::Idle, 350)), 400, 420, 3),
        ] {
            let before = state.watches.clone();
            let watch = before.first().ok_or("watch")?;
            let observation = match seen {
                Some((state, changed)) => Observation::Readings(vec![Reading {
                    key: ContentDigest::of(b"other/one"),
                    state,
                    changed_at: after(changed)?,
                    revision: 0,
                    title: ContentDigest::of(b""),
                    shared: None,
                }]),
                None => Observation::Unavailable,
            };
            let observed = vec![(watch, Some((observation, after(at)?)))];
            advance(&mut state, fixture.scope, observed, after(now)?);
            state = serde_json::from_value(serde_json::to_value(&state)?)?;
            let moved = state.watches.first().ok_or("watch")?;
            assert_eq!(moved.events, events, "answer at {at}, pass at {now}");
            if seen.is_none() {
                assert_eq!(moved.cursor, watch.cursor);
                assert_eq!(moved.last_verified_at, watch.last_verified_at);
            }
            assert!(moved.status == AssistantWatchStatus::Active && valid(&state, 5));
        }
        let watch = state.watches.first().ok_or("watch")?;
        let notices = watch.pending.iter().map(|event| event.notice);
        assert_eq!(
            notices.collect::<Vec<_>>(),
            [
                Notice::Event(AssistantWatchEvent::Waiting),
                Notice::Event(AssistantWatchEvent::Unreachable),
                Notice::Event(AssistantWatchEvent::Completed),
            ]
        );

        // Without any answer only the end of the watch counts.
        state.watches[0].expires_at = Some(after(500)?);
        for (now, status) in [
            (499, AssistantWatchStatus::Active),
            (500, AssistantWatchStatus::Expired),
        ] {
            let before = state.watches.clone();
            let observed = before.iter().map(|watch| (watch, None)).collect();
            advance(&mut state, fixture.scope, observed, after(now)?);
            assert!(state.watches[0].status == status && state.watches[0].events == 3);
        }
        Ok(())
    }

    #[test]
    fn a_watch_stored_before_other_servers_were_read_stays_valid() -> TestResult {
        let mut stored = serde_json::to_value(sample("one")?)?;
        stored["source"] = json!({"kind": "session", "session": "one"});
        let watch: Watch = serde_json::from_value(stored.clone())?;
        assert!(watch.valid() && here(&watch.source, &record()?));
        assert_eq!(serde_json::to_value(&watch)?, stored);
        Ok(())
    }

    #[test]
    fn a_title_which_the_wire_refuses_is_left_out() {
        assert_eq!(shown(Some("Build")).as_deref(), Some("Build"));
        for title in ["", " Build", "a\nb", "a\u{202e}b", &"a".repeat(257)] {
            assert!(shown(Some(title)).is_none());
        }
        assert!(shown(None).is_none());
    }

    #[test]
    fn a_project_with_its_own_memory_is_no_source() -> TestResult {
        use crate::runtime_entry::memory_fixture::World;

        let world = World::new()?;
        let open = world.folder("open")?;
        let closed = world.isolated("canary-closed")?;
        // Only a record names this folder, as if its session had no files yet.
        let bare = world.isolated("canary-bare")?;
        world.session(&open, "open")?;
        world.session(&closed, "closed")?;
        world.session(&closed, "torn")?;
        for folder in [&open, &closed, &bare] {
            harw_home::trust::trust_project(&world.home, folder)?;
        }
        let route = world.sessions()?.join(".isolated/routes/torn.route.json");
        fs::write(route, b"damaged")?;

        let fixture = Fixture::new()?;
        let source = Source {
            remote: world.home.join("remote-fixture"),
            profile: "default".into(),
            identity: (0, 0),
            instance: fixture.instance(),
            directory: Arc::new(File::open(&world.home)?),
            home: world.home.clone(),
        };
        let host = RecordStore::new(&source.remote.join("host"));
        for (session, folder) in [
            ("open", &open),
            ("closed", &closed),
            ("torn", &closed),
            ("bare", &bare),
        ] {
            host.save(&HostedSessionRecord {
                session_id: session.try_into()?,
                tenant: Some(fixture.member.tenant.clone()),
                owner_principal: "uid:fixture".into(),
                fresh_human_origin: true,
                creator_execution: None,
                manual_cloud_work_receipt: None,
                exact_rewrites: Vec::new(),
                workspace: Some(folder.to_string_lossy().into_owned()),
                title: Some("canary title".into()),
                created_at: fixture.now,
                updated_at: fixture.now,
                state: HostedState::Idle,
                host_epoch: 1,
                generation: 1,
                owner_agent: None,
                tool_agents: Vec::new(),
                agent: None,
            })?;
        }
        let profile_dir = world.profile_dir();
        let jobs = JobStore::new(&profile_dir);
        let attached = || true;
        // Everything is read once, so each state needs a new reader.
        let sight = || Sight {
            source: &source,
            record: &fixture.record,
            member: &fixture.member,
            grant_revision: NonZeroU64::MIN,
            grant_expires_at: UNTIL_REVOKED,
            observe: true,
            instance_dir: &profile_dir,
            jobs: &jobs,
            attached: &attached,
            work: OnceCell::new(),
            folders: OnceCell::new(),
        };
        let key = |folder: &Path| harw_home::project::project_key(folder);
        let read = |row: &Sighting| matches!(&row.observation, Observation::Readings(rows) if !rows.is_empty());

        let row = sight().session(&"open".try_into()?);
        assert!(read(&row));
        assert_eq!(row.label.as_deref(), Some("canary title"));
        let row = sight().session(&"closed".try_into()?);
        assert_eq!((row.observation, row.label), (Observation::Lost, None));
        let row = sight().session(&"torn".try_into()?);
        assert_eq!(
            (row.observation, row.label),
            (Observation::Unavailable, None)
        );
        let row = sight().session(&"bare".try_into()?);
        assert_eq!((row.observation, row.label), (Observation::Lost, None));

        let row = sight().project(&key(&open));
        assert!(read(&row));
        assert_eq!(row.label.as_deref(), Some("open"));
        for folder in [&closed, &bare] {
            let row = sight().project(&key(folder));
            assert_eq!((row.observation, row.label), (Observation::Lost, None));
        }

        world.damage_registry()?;
        assert!(read(&sight().project(&key(&open))));
        assert!(read(&sight().session(&"open".try_into()?)));
        for row in [
            sight().project(&key(&bare)),
            sight().session(&"bare".try_into()?),
        ] {
            assert_eq!(
                (row.observation, row.label),
                (Observation::Unavailable, None)
            );
        }
        Ok(())
    }

    #[derive(Parser)]
    struct Parse {
        #[command(flatten)]
        args: Args,
    }

    #[test]
    fn a_command_names_one_source_and_one_kind_of_trigger() -> TestResult {
        let parse = |tail: &[&str]| {
            Parse::try_parse_from([&["watch", "create", "--id", "one"][..], tail].concat())
        };
        for tail in [
            &["--session", "a"][..],
            &["--on", "failed"],
            &["--session", "a", "--approvals", "--on", "waiting"],
            &["--session", "a", "--change", "state"],
            &["--session", "a", "--on", "failed", "--poll-seconds", "60"],
            &[
                "--session",
                "a",
                "--on",
                "failed",
                "--change",
                "state",
                "--poll-seconds",
                "60",
            ],
        ] {
            assert!(parse(tail).is_err(), "{tail:?}");
        }
        let change = |tail: &[&str]| -> TestResult<Result<Change, HostError>> {
            match parse(tail)?.args.command {
                Command::Create(create) => Ok(create.change()),
                _ => Err("command".into()),
            }
        };
        let lasting = change(&["--approvals", "--on", "waiting"])??;
        assert!(matches!(
            lasting,
            Change::Create {
                source: AssistantWatchSource::Approvals,
                expires_at: None,
                max_events: None,
                ..
            }
        ));
        let titles = ["--change", "state,title", "--poll-seconds", "60"];
        assert!(change(&[&["--project", "app"][..], &titles].concat())?.is_ok());
        assert!(change(&[&["--job", "one"][..], &titles].concat())?.is_err());
        assert!(change(&["--approvals", "--on", "failed"])?.is_err());
        Ok(())
    }
}
