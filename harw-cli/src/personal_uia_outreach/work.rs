//! Entries about finished, failed, blocked and waiting work. They are derived
//! from durable job state, so a restart loses and repeats nothing. An entry is
//! written at once: quiet hours concern alerts and never delay or hide it. The
//! text names only the outcome, never an objective, workspace, question,
//! result or ID.
//!
//! Work that other assistants did for this one is entered as well, only on the
//! side that asked for it and for one owner device, because the inbox binds an
//! entry to its device. The same pass also starts the workers of such work
//! that a restart left accepted.

use std::{
    collections::{HashMap, HashSet},
    fs::File,
    num::NonZeroU64,
    path::Path,
    sync::Arc,
};

use harw_config::UiLanguage;
use harw_job_store::RecordStore;
use harw_plan_bridge::team_contribution::{ContributionStatus, INCIDENT_TEAM, TeamContributionRow};
use harw_protocol::uia::{
    AssistantInstanceKey, AssistantInstanceRef, AssistantNoticeKind, AssistantNoticeSource,
    AssistantResultTarget, AssistantWorkCause, AssistantWorkGap as Gap, AssistantWorkKind as Kind,
    AssistantWorkRow, AssistantWorkState as State, AssistantWorkWaiting,
};
use harw_session_host::{
    HostError, SessionHost,
    membership::VerifiedUserMembership,
    uia_catalog::{PersonalUiaCatalog, PersonalUiaRecord},
    uia_grants::PersonalUiaGrantState,
};
use harw_session_store::JobStore;
use harw_tui::i18n::tr_for;
use harw_types::{ContentDigest, DeviceId, NodeId, WorkId};
use jiff::{SignedDuration, Timestamp};
use serde::Deserialize;

use super::{
    inbox::Reminders,
    notices::{self, Writer},
    storage::{self, invalid},
};
#[cfg(feature = "onion-internal-probe")]
use crate::personal_uia_team::peer;
use crate::{
    personal_uia_capabilities::{
        DetachedOrigin,
        activity::list::{self, Collected, WorkItem, WorkSources, WorkTarget},
    },
    personal_uia_cycle::require_local_writer,
    personal_uia_grant::{Target, require_delegate_owner},
    personal_uia_lifecycle::hosted_here,
    personal_uia_provision::{STORE, open_private},
    personal_uia_result::decidable,
    personal_uia_team::groups,
    personal_uia_workbench::setup::{Source, identity},
    session_serve_remote::personal_uia::load_profile,
};

/// Older events are never entered. The inbox keeps every row longer than this,
/// so a retired row cannot be entered a second time.
const WINDOW: SignedDuration = SignedDuration::from_hours(7 * 24);
/// Entries written for one instance in one pass. The next pass continues.
const MAX_WRITES: usize = 16;
const CYCLES: &str = "personal-intent-cycles";
const MAX_SIDECAR: usize = 8 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Outcome {
    Verified,
    Reported,
    Failed,
    TimedOut,
    Blocked,
    Waiting,
}

/// None for work that has not ended. An unknown outcome is no end, and a
/// cancellation is the owner's own act.
fn outcome(row: &AssistantWorkRow) -> Option<Outcome> {
    match row.state {
        State::Completed => Some(Outcome::Reported),
        State::Failed => Some(Outcome::Failed),
        State::TimedOut => Some(Outcome::TimedOut),
        State::Blocked if row.waiting == Some(AssistantWorkWaiting::Approval) => {
            Some(Outcome::Waiting)
        }
        State::Blocked => Some(Outcome::Blocked),
        State::Scheduled
        | State::Pending
        | State::Ready
        | State::Running
        | State::OutcomeUnknown
        | State::Cancelled
        | State::Skipped => None,
    }
}

impl Outcome {
    /// Part of the stored ID. Two outcomes share a tag if only a side record
    /// tells them apart, because that record can be unreadable for a moment.
    fn tag(self) -> &'static str {
        match self {
            Self::Verified | Self::Reported => "completed",
            Self::Failed => "failed",
            Self::TimedOut => "timed_out",
            Self::Blocked | Self::Waiting => "blocked",
        }
    }

    fn text(self, language: UiLanguage) -> &'static str {
        let (key, english) = match self {
            Self::Verified => (
                "uia_notices.work_verified",
                "Work is finished and passed all its checks. You can review the result and decide on it.",
            ),
            Self::Reported => (
                "uia_notices.work_reported",
                "Work was reported as finished. Its result has not been checked independently.",
            ),
            Self::Failed => (
                "uia_notices.work_failed",
                "Work failed. The work list shows its current state.",
            ),
            Self::TimedOut => (
                "uia_notices.work_timed_out",
                "Work ran out of time. The work list shows its current state.",
            ),
            Self::Blocked => (
                "uia_notices.work_blocked",
                "Work has stopped and cannot continue on its own. The work list shows its current state.",
            ),
            Self::Waiting => (
                "uia_notices.work_waiting",
                "Work has stopped and is waiting for your decision. The work list shows its current state.",
            ),
        };
        tr_for(language, key, english)
    }
}

struct Event {
    id: WorkId,
    /// The opaque handle of the work list.
    work: String,
    attempt: Option<u32>,
    outcome: Outcome,
    at: Timestamp,
    revision: u64,
    target: WorkTarget,
}

/// One attempt can park, be answered and park again. Only then does the job
/// revision tell two events of the same attempt apart.
fn event_id(
    record: &PersonalUiaRecord,
    row: &AssistantWorkRow,
    outcome: Outcome,
) -> Result<WorkId, HostError> {
    let episode = matches!(outcome, Outcome::Blocked | Outcome::Waiting).then_some(row.revision);
    let digest = super::digest(&(
        "harw.personal-uia.work-notice/v1",
        &record.instance,
        &row.work,
        row.attempt,
        outcome.tag(),
        episode,
    ))?;
    WorkId::try_from_str(format!("work-{digest}")).map_err(|_| invalid())
}

/// The entry which finished, failed or stopped work gets. None without one.
pub(crate) fn notice_id(
    record: &PersonalUiaRecord,
    row: &AssistantWorkRow,
) -> Result<Option<WorkId>, HostError> {
    outcome(row)
        .map(|outcome| event_id(record, row, outcome))
        .transpose()
}

/// None for work without an end and for events outside the window. Schedules
/// and their runs already reach the inbox through the notebook.
fn event(
    record: &PersonalUiaRecord,
    target: WorkTarget,
    row: &AssistantWorkRow,
    now: Timestamp,
) -> Result<Option<Event>, HostError> {
    let recent = row
        .updated_at
        .checked_add(WINDOW)
        .is_ok_and(|until| until > now);
    if !recent || matches!(target, WorkTarget::Schedule { .. } | WorkTarget::Run { .. }) {
        return Ok(None);
    }
    let Some(outcome) = outcome(row) else {
        return Ok(None);
    };
    Ok(Some(Event {
        id: event_id(record, row, outcome)?,
        work: row.work.clone(),
        attempt: row.attempt.filter(|attempt| *attempt != 0),
        outcome,
        at: row.updated_at,
        revision: row.revision,
        target,
    }))
}

/// Whether another assistant did this work. No approving device is recorded
/// for it here.
fn by_another(target: &WorkTarget) -> bool {
    match target {
        WorkTarget::Contribution { .. } => true,
        #[cfg(feature = "onion-internal-probe")]
        WorkTarget::Peer { .. } => true,
        WorkTarget::Driver { .. }
        | WorkTarget::Cycle { .. }
        | WorkTarget::Schedule { .. }
        | WorkTarget::Run { .. } => false,
    }
}

/// The row that the work list has for the same work of another assistant.
fn assisted_row(
    kind: Kind,
    state: State,
    revision: u64,
    attempt: Option<u32>,
    updated_at: Timestamp,
) -> AssistantWorkRow {
    AssistantWorkRow {
        work: String::new(),
        kind,
        title: None,
        state,
        revision,
        started_at: None,
        updated_at,
        due_at: None,
        attempt,
        cause: Some(AssistantWorkCause::Owner),
        waiting: None,
        evidence_count: None,
    }
}

/// None unless this is finished or failed work that `instance` asked for. The
/// other assistant never reports it, and an incident review has its own way.
fn contributed(
    instance: &AssistantInstanceKey,
    entry: &TeamContributionRow,
) -> Result<Option<WorkItem>, HostError> {
    let request = &entry.receipt.request;
    let state = match entry.receipt.status {
        ContributionStatus::Verified { .. } => State::Completed,
        ContributionStatus::Failed => State::Failed,
        _ => return Ok(None),
    };
    let Some(updated_at) = entry
        .updated_at
        .filter(|_| request.issuer.instance.key == *instance && request.team_id != INCIDENT_TEAM)
    else {
        return Ok(None);
    };
    let target = WorkTarget::Contribution {
        id: WorkId::try_from_str(entry.id.to_string()).map_err(|_| invalid())?,
    };
    let revision = entry.revision.get();
    let row = assisted_row(Kind::Contribution, state, revision, None, updated_at);
    WorkItem::recorded(instance, target, row).map(Some)
}

/// The same for work that was handed to an assistant on another server.
#[cfg(feature = "onion-internal-probe")]
fn handed_over(
    instance: &AssistantInstanceKey,
    work: peer::PeerWork,
) -> Result<Option<WorkItem>, HostError> {
    let state: State = work.state.into();
    let Some(updated_at) = work.updated_at.filter(|_| {
        !work.received && matches!(state, State::Completed | State::Failed | State::TimedOut)
    }) else {
        return Ok(None);
    };
    let row = assisted_row(
        Kind::PeerWork,
        state,
        work.revision,
        work.attempt,
        updated_at,
    );
    WorkItem::recorded(instance, WorkTarget::Peer { work: work.work }, row).map(Some)
}

/// All ended work of other assistants for this one. The second value is false
/// if a record could not be read. Takes no lock.
fn assisted(source: &Source, now: Timestamp) -> (Vec<WorkItem>, bool) {
    let instance = &source.instance.key;
    let mut found: Vec<Result<Option<WorkItem>, HostError>> = Vec::new();
    match groups::contributions(source, now) {
        Ok(rows) => found.extend(rows.iter().map(|row| contributed(instance, row))),
        Err(error) => found.push(Err(error)),
    }
    #[cfg(feature = "onion-internal-probe")]
    match peer::recorded(&source.remote, instance) {
        Ok((rows, damaged)) => {
            found.extend(rows.into_iter().map(|row| handed_over(instance, row)));
            if damaged {
                found.push(Err(invalid()));
            }
        }
        Err(error) => found.push(Err(error)),
    }
    let complete = found.iter().all(Result::is_ok);
    (found.into_iter().flatten().flatten().collect(), complete)
}

/// The device that approved the work, with the membership it had then. No
/// other device ever writes in its place. Work of another assistant is
/// reported to one approving device of the owner.
enum Approver {
    Driver(DriverApprover),
    Cycle(CycleApprover),
    Owner(VerifiedUserMembership),
}

#[derive(Deserialize)]
struct DriverApprover {
    device: DeviceId,
    owner: ContentDigest,
}

#[derive(Deserialize)]
struct CycleRecord {
    binding: CycleApprover,
}

#[derive(Deserialize)]
struct CycleApprover {
    device: DeviceId,
    member_node: NodeId,
    member_pin: [u8; 32],
    member_revision: u64,
}

impl Approver {
    /// None means that no approving device is recorded.
    fn read(jobs: &JobStore, target: &WorkTarget) -> Result<Option<Self>, HostError> {
        match target {
            WorkTarget::Driver { job } => {
                let (origin, _) = crate::chat_work_driver::personal_activity_binding(jobs, job)
                    .map_err(|_| invalid())?;
                let origin = serde_json::from_slice(&origin).map_err(|_| invalid())?;
                Ok(Some(Self::Driver(origin)))
            }
            WorkTarget::Cycle { job, .. } => {
                let store =
                    RecordStore::<()>::open_existing_ambient(jobs.root()).map_err(|_| invalid())?;
                let Some(store) = store else {
                    return Ok(None);
                };
                let Some(bytes) = store
                    .read_sidecar(CYCLES, job.as_str())
                    .map_err(|_| invalid())?
                else {
                    return Ok(None);
                };
                if bytes.len() > MAX_SIDECAR {
                    return Err(invalid());
                }
                let cycle: CycleRecord = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
                Ok(Some(Self::Cycle(cycle.binding)))
            }
            WorkTarget::Schedule { .. }
            | WorkTarget::Run { .. }
            | WorkTarget::Contribution { .. } => Ok(None),
            #[cfg(feature = "onion-internal-probe")]
            WorkTarget::Peer { .. } => Ok(None),
        }
    }

    fn device(&self) -> &DeviceId {
        match self {
            Self::Driver(origin) => &origin.device,
            Self::Cycle(binding) => &binding.device,
            Self::Owner(owner) => &owner.device,
        }
    }

    /// For a driver only the device. [`Self::approved`] compares its owner.
    fn names(&self, member: &VerifiedUserMembership) -> bool {
        self.device() == &member.device
            && match self {
                Self::Driver(_) => true,
                Self::Cycle(binding) => {
                    binding.member_node == member.node
                        && binding.member_pin == member.key_fingerprint
                        && binding.member_revision == member.issued_revision
                }
                Self::Owner(owner) => owner == member,
            }
    }

    /// Whether the opened device still has exactly the approving membership.
    fn approved(&self, target: &Target) -> Result<bool, HostError> {
        let same_owner = match self {
            Self::Driver(origin) => {
                DetachedOrigin::owner_of(target).map_err(|_| HostError::Revoked)? == origin.owner
            }
            Self::Cycle(_) => true,
            Self::Owner(_) => {
                require_delegate_owner(target.remote_dir(), target.member())?;
                true
            }
        };
        Ok(same_owner && self.names(target.member()))
    }
}

/// Called on a blocking thread for the currently mounted local instances. It
/// needs no cursor: a recorded entry, also a withdrawn one, is the receipt.
pub(crate) fn tick(
    home: &Path,
    host: &SessionHost,
    remote_dir: &Path,
    catalog: &PersonalUiaCatalog,
    instances: &[AssistantInstanceRef],
) -> Result<(), HostError> {
    let remote = open_private(remote_dir)?;
    let roster = load_profile(&remote)?;
    let root = open_private(&remote_dir.join(STORE))?;
    let profile = harw_home::active_profile_name(home);
    let jobs = JobStore::new(&harw_home::profile_dir(home, &profile).map_err(|_| invalid())?);
    let identity = identity(&remote)?;
    let mut failed = false;
    for instance in instances {
        if !host.admits_owner_epoch(instance.coordinator.epoch) {
            return Err(HostError::Revoked);
        }
        let pass = || -> Result<(), HostError> {
            let Some(record) = catalog
                .read_for_coordinator(instance)?
                .filter(PersonalUiaRecord::is_active)
            else {
                return Ok(());
            };
            let slot = roster.slot(&instance.key).ok_or(HostError::Revoked)?;
            let source = Source {
                home: home.to_owned(),
                remote: remote_dir.to_owned(),
                profile: profile.clone(),
                identity,
                instance: instance.clone(),
                directory: Arc::new(slot.open_root(&root, &instance.key)?),
            };
            source.current()?;
            let relative = slot.relative_root(&instance.key)?;
            Pass {
                host,
                jobs: &jobs,
                instance_dir: &remote_dir.join(STORE).join(relative),
                source: &source,
                record: &record,
            }
            .run()
        };
        // Contention only delays an entry. The caller logs without details.
        if !matches!(pass(), Ok(()) | Err(HostError::Busy(_))) {
            failed = true;
        }
    }
    if failed { Err(invalid()) } else { Ok(()) }
}

type Writers = [(VerifiedUserMembership, PersonalUiaGrantState)];

/// One pass over the work of one instance.
struct Pass<'a> {
    host: &'a SessionHost,
    jobs: &'a JobStore,
    instance_dir: &'a Path,
    source: &'a Source,
    record: &'a PersonalUiaRecord,
}

impl Pass<'_> {
    fn live(&self) -> bool {
        self.host
            .admits_owner_epoch(self.source.instance.coordinator.epoch)
    }

    /// The first writer that may approve work for the owner.
    fn owner<'w>(&self, writers: &'w Writers) -> Option<&'w VerifiedUserMembership> {
        writers
            .iter()
            .map(|(member, _)| member)
            .find(|member| require_delegate_owner(&self.source.remote, member).is_ok())
    }

    /// An error means that something could not be read or stored. All other
    /// work was still entered, and the next pass tries the rest again.
    fn run(&self) -> Result<(), HostError> {
        let writers = notices::authorized_writers(self.source, self.record)?;
        let Some((member, grant)) = writers.first() else {
            return Ok(());
        };
        let now = Timestamp::now();
        let owner = self.owner(&writers);
        // A failure here leaves the work accepted, and the next pass tries it
        // again.
        let resumed = owner.is_none_or(|owner| {
            matches!(
                groups::resume(self.source, &owner.device, now),
                Ok(()) | Err(HostError::Busy(_))
            )
        });
        // The device matters only for schedules, which are not entered here.
        let input = WorkSources {
            source: self.source,
            record: self.record,
            member,
            grant_revision: grant.revision,
            grant_expires_at: grant.expires_at,
            instance_dir: self.instance_dir,
            jobs: self.jobs,
            new_work_paused: None,
        };
        let Collected {
            mut items, gaps, ..
        } = list::collect(&input, now, &|| self.live())?;
        let mut complete = resumed
            && !gaps
                .iter()
                .any(|gap| matches!(gap, Gap::JobsUnreadable | Gap::ScanLimit));
        if owner.is_some() {
            let (found, readable) = assisted(self.source, now);
            items.extend(found);
            complete &= readable;
        }
        let known = recorded(&self.source.directory, &self.record.instance)?;
        let mut events = Vec::new();
        for item in items {
            // A recorded event is never offered again, because a new grant or
            // another language would make it look like a different one.
            if let Some(event) = event(self.record, item.target, &item.row, now)?
                && !known.contains(&event.id)
            {
                events.push(event);
            }
        }
        if !events.is_empty() {
            events.sort_by_key(|event| event.at);
            complete &= self.enter(events, &writers)?;
        }
        if complete { Ok(()) } else { Err(invalid()) }
    }

    /// Enter new events, oldest first. False if one has to be tried again
    /// because of a failure.
    fn enter(&self, events: Vec<Event>, writers: &Writers) -> Result<bool, HostError> {
        let home = &self.source.home;
        let language = crate::onboarding::setup_language(home).unwrap_or(UiLanguage::English);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let requested = self.source.instance.key.instance_id.as_str();
        let mut targets: HashMap<DeviceId, Option<Target>> = HashMap::new();
        let mut complete = true;
        let mut written = 0;
        for mut event in events {
            if written == MAX_WRITES {
                break;
            }
            if !self.live() {
                return Err(HostError::Revoked);
            }
            let approver = if by_another(&event.target) {
                Ok(self.owner(writers).cloned().map(Approver::Owner))
            } else {
                Approver::read(self.jobs, &event.target)
            };
            let approver = match approver {
                Ok(Some(approver)) => approver,
                Ok(None) => continue,
                Err(_) => {
                    complete = false;
                    continue;
                }
            };
            if !writers.iter().any(|(member, _)| approver.names(member)) {
                continue;
            }
            match self.verified(&event) {
                Ok(true) => event.outcome = Outcome::Verified,
                Ok(false) => {}
                // An unreadable check must not be stored as a missing one.
                Err(_) => {
                    complete = false;
                    continue;
                }
            }
            let device = approver.device();
            let target = targets.entry(device.clone()).or_insert_with(|| {
                runtime
                    .block_on(Target::open(home, device, Some(requested)))
                    .ok()
            });
            let Some(target) = target else {
                continue;
            };
            match self.publish(target, &approver, &event, event.outcome.text(language)) {
                Ok(()) => written += 1,
                Err(
                    HostError::Busy(_)
                    | HostError::Revoked
                    | HostError::NotFound
                    | HostError::Denied(_),
                ) => {}
                Err(_) => complete = false,
            }
        }
        Ok(complete)
    }

    /// Only a finished cycle has checks of its own. A finished job stays a
    /// report of its worker.
    fn verified(&self, event: &Event) -> Result<bool, HostError> {
        let (Outcome::Reported, WorkTarget::Cycle { trigger, job }) =
            (event.outcome, &event.target)
        else {
            return Ok(false);
        };
        let target = AssistantResultTarget::Cycle {
            trigger: trigger.clone(),
            work: job.clone(),
        };
        let result = decidable(
            &self.source.remote,
            self.instance_dir,
            self.jobs,
            self.record,
            &target,
        )?;
        Ok(result.is_some())
    }

    /// Whether the work still has exactly this outcome. Called under the guards
    /// of [`Self::publish`], so it takes no lock.
    fn unchanged(&self, event: &Event) -> Result<bool, HostError> {
        if let WorkTarget::Driver { job } | WorkTarget::Cycle { job, .. } = &event.target {
            return Ok(self.jobs.get(job)?.revision == event.revision);
        }
        let (found, _) = assisted(self.source, Timestamp::now());
        Ok(found.iter().any(|item| {
            item.target == event.target
                && item.row.revision == event.revision
                && outcome(&item.row) == Some(event.outcome)
        }))
    }

    /// The guard order of the notebook scheduler. The journal comes last.
    fn publish(
        &self,
        target: &Target,
        approver: &Approver,
        event: &Event,
        text: &str,
    ) -> Result<(), HostError> {
        let Source {
            home,
            remote,
            instance,
            directory,
            ..
        } = self.source;
        target.with_current_work_directory_at_live_epoch(|dir, _, record, epoch| {
            if target.remote_dir() != remote.as_path()
                || epoch != instance.coordinator.epoch
                || !self.host.admits_owner_epoch(epoch)
                || record.instance != instance.key
                || record.coordinator_node != instance.coordinator.node
                || record.coordinator_key != instance.coordinator.key_fingerprint
                || !record.is_active()
                || !record.lifecycle.visible_at(epoch)
                || !hosted_here(home, record)
                || harw_home::active_profile_name(home) != target.profile_name()
                || identity(dir)? != identity(directory)?
                || !approver.approved(target)?
            {
                return Err(HostError::Revoked);
            }
            require_local_writer(target)?;
            let grant = target.current_send_grant()?;
            target.with_current_work_grant(epoch, grant.revision, grant.expires_at, || {
                // The state may have moved on. The next pass sees the new one.
                if !self.unchanged(event)? {
                    return Err(HostError::Busy("Personal UIA work is changing".into()));
                }
                write(dir, record, target.member(), grant.revision, event, text)
            })
        })
    }
}

/// The IDs of all entries, also of withdrawn ones.
fn recorded(dir: &File, key: &AssistantInstanceKey) -> Result<HashSet<WorkId>, HostError> {
    Ok(storage::read::<Reminders>(dir, key)?
        .events
        .into_iter()
        .map(|row| row.id)
        .collect())
}

/// Whether the inbox holds this entry, also a withdrawn one.
pub(crate) fn reported(
    dir: &File,
    key: &AssistantInstanceKey,
    id: &WorkId,
) -> Result<bool, HostError> {
    Ok(recorded(dir, key)?.contains(id))
}

/// The caller holds the owner, epoch, catalog and grant guards. The retry time
/// ignores the end of the grant: a row retired inside the window would let the
/// same event be entered again under a new grant.
fn write(
    dir: &File,
    record: &PersonalUiaRecord,
    member: &VerifiedUserMembership,
    grant_revision: NonZeroU64,
    event: &Event,
    text: &str,
) -> Result<(), HostError> {
    notices::enqueue(
        &Writer {
            dir,
            record,
            member,
            grant_revision,
            due: None,
            created_at: event.at,
            retry_until: event.at.checked_add(WINDOW).map_err(|_| invalid())?,
        },
        AssistantNoticeKind::Work,
        &event.id,
        Some(AssistantNoticeSource::Work {
            work: event.work.clone(),
            attempt: event.attempt.map(u64::from),
        }),
        text,
        None,
    )
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU32;

    use harw_plan::{PlanId, RevisionId, TaskId};
    use harw_plan_bridge::team_contribution::{
        ApprovedArtifact, ArtifactRead, ContributionApproval, ContributionReceipt,
        ContributionRequest, TeamPeer,
    };
    use harw_protocol::uia::{AssistantInstanceId, CoordinatorRef};

    use super::super::{
        inbox::withdraw_reminder,
        tests::{fixture, private_directory},
    };
    use super::*;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    const ALL: [Outcome; 6] = [
        Outcome::Verified,
        Outcome::Reported,
        Outcome::Failed,
        Outcome::TimedOut,
        Outcome::Blocked,
        Outcome::Waiting,
    ];

    fn row(state: State, updated_at: Timestamp) -> AssistantWorkRow {
        AssistantWorkRow {
            work: format!("w-{}", ContentDigest::of(b"work")),
            kind: Kind::Job,
            title: None,
            state,
            revision: 4,
            started_at: None,
            updated_at,
            due_at: None,
            attempt: Some(1),
            cause: None,
            waiting: None,
            evidence_count: None,
        }
    }

    fn driver() -> TestResult<WorkTarget> {
        Ok(WorkTarget::Driver {
            job: WorkId::try_from_str("job-1")?,
        })
    }

    #[test]
    fn only_an_end_or_a_stop_is_an_event() {
        let now = Timestamp::now();
        for (state, expected) in [
            (State::Completed, Some(Outcome::Reported)),
            (State::Failed, Some(Outcome::Failed)),
            (State::TimedOut, Some(Outcome::TimedOut)),
            (State::Blocked, Some(Outcome::Blocked)),
            (State::Scheduled, None),
            (State::Pending, None),
            (State::Ready, None),
            (State::Running, None),
            (State::OutcomeUnknown, None),
            (State::Cancelled, None),
            (State::Skipped, None),
        ] {
            assert_eq!(outcome(&row(state, now)), expected, "{state:?}");
        }
        let mut parked = row(State::Blocked, now);
        parked.waiting = Some(AssistantWorkWaiting::Approval);
        assert_eq!(outcome(&parked), Some(Outcome::Waiting));
    }

    #[test]
    fn one_event_keeps_one_id_and_every_other_event_has_its_own() -> TestResult {
        let (record, _) = fixture()?;
        let ended = row(State::Completed, Timestamp::now());
        let id = event_id(&record, &ended, Outcome::Reported)?;
        assert_eq!(id, event_id(&record, &ended, Outcome::Verified)?);
        // Work ends only once, so its revision says nothing new.
        let mut later = ended.clone();
        later.revision += 1;
        assert_eq!(id, event_id(&record, &later, Outcome::Reported)?);

        let mut attempt = ended.clone();
        attempt.attempt = Some(2);
        let mut handle = ended.clone();
        handle.work = format!("w-{}", ContentDigest::of(b"other"));
        let mut foreign = record.clone();
        foreign.instance.instance_id = AssistantInstanceId::parse("second")?;
        let ids = HashSet::from([
            id,
            event_id(&record, &attempt, Outcome::Reported)?,
            event_id(&record, &handle, Outcome::Reported)?,
            event_id(&foreign, &ended, Outcome::Reported)?,
            event_id(&record, &ended, Outcome::Failed)?,
            event_id(&record, &ended, Outcome::TimedOut)?,
            // The same attempt stopped twice.
            event_id(&record, &ended, Outcome::Blocked)?,
            event_id(&record, &later, Outcome::Blocked)?,
        ]);
        assert_eq!(ids.len(), 8);
        assert_eq!(
            event_id(&record, &ended, Outcome::Blocked)?,
            event_id(&record, &ended, Outcome::Waiting)?
        );
        assert!(
            AssistantNoticeSource::Work {
                work: ended.work,
                attempt: Some(1),
            }
            .valid()
        );
        Ok(())
    }

    #[test]
    fn schedules_and_old_work_are_never_entered() -> TestResult {
        let (record, _) = fixture()?;
        let now = Timestamp::now();
        let ended = row(State::Failed, now);
        let id = WorkId::try_from_str("plan-1")?;
        for target in [
            WorkTarget::Schedule { id: id.clone() },
            WorkTarget::Run { work: id },
        ] {
            assert!(event(&record, target, &ended, now)?.is_none());
        }
        assert!(event(&record, driver()?, &row(State::Running, now), now)?.is_none());
        let entered = event(&record, driver()?, &ended, now)?.ok_or("no event")?;
        assert_eq!((entered.at, entered.attempt), (now, Some(1)));

        let edge = row(State::Failed, now.checked_sub(WINDOW)?);
        assert!(event(&record, driver()?, &edge, now)?.is_none());
        let after = edge.updated_at.checked_add(SignedDuration::from_secs(1))?;
        let recent = row(State::Failed, after);
        assert!(event(&record, driver()?, &recent, now)?.is_some());
        let endless = row(State::Failed, Timestamp::MAX);
        assert!(event(&record, driver()?, &endless, now)?.is_none());

        let mut unclaimed = ended;
        unclaimed.attempt = Some(0);
        let entered = event(&record, driver()?, &unclaimed, now)?.ok_or("no event")?;
        assert_eq!(entered.attempt, None);
        Ok(())
    }

    /// A check that the assistant of `fixture` asked `second` for.
    fn entry(
        record: &PersonalUiaRecord,
        status: ContributionStatus,
        updated_at: Option<Timestamp>,
    ) -> TestResult<TeamContributionRow> {
        let peer = |name: &str| -> TestResult<TeamPeer> {
            Ok(TeamPeer {
                instance: AssistantInstanceRef {
                    key: AssistantInstanceKey {
                        instance_id: AssistantInstanceId::parse(name)?,
                        ..record.instance.clone()
                    },
                    coordinator: CoordinatorRef {
                        node: record.coordinator_node.clone(),
                        key_fingerprint: record.coordinator_key,
                        epoch: NonZeroU64::MIN,
                    },
                },
                config_revision: NonZeroU64::MIN,
            })
        };
        Ok(TeamContributionRow {
            id: ContentDigest::of(b"contribution"),
            revision: NonZeroU64::MIN,
            receipt: ContributionReceipt {
                request: ContributionRequest {
                    team_id: "team".into(),
                    project: "project".into(),
                    plan_id: PlanId::parse("release")?,
                    plan_revision: RevisionId::new(4),
                    step: TaskId::new("step"),
                    contribution_revision: NonZeroU64::MIN,
                    occurrence: NonZeroU64::MIN,
                    issuer: peer("first")?,
                    recipient: peer("second")?,
                    grant_revision: NonZeroU64::MIN,
                    artifact: ApprovedArtifact {
                        digest: ContentDigest::of(b"artifact"),
                        max_bytes: NonZeroU32::MIN,
                    },
                    work: None,
                },
                intent: ContentDigest::of(b"intent"),
                reserved_bytes: 1,
                status,
            },
            approval: ContributionApproval::Current,
            work: None,
            running: false,
            updated_at,
            output: None,
            tokens: None,
            wall_secs: None,
            open_dependencies: false,
        })
    }

    #[test]
    fn work_of_another_assistant_is_entered_once_and_only_by_the_asking_one() -> TestResult {
        let (record, _) = fixture()?;
        let now = Timestamp::now();
        let verified = ContributionStatus::Verified {
            evidence: ArtifactRead {
                digest: ContentDigest::of(b"result"),
                bytes: 6,
            },
        };
        let mut other = record.instance.clone();
        other.instance_id = AssistantInstanceId::parse("second")?;
        for (status, expected) in [
            (verified, Outcome::Reported),
            (ContributionStatus::Failed, Outcome::Failed),
        ] {
            let found = entry(&record, status, Some(now))?;
            let item = contributed(&record.instance, &found)?.ok_or("no item")?;
            assert!(by_another(&item.target));
            // The entry leads to the same row of the work list.
            let handle = item.target.handle(&record.instance)?;
            assert_eq!(item.row.work, handle);
            let entered = event(&record, item.target, &item.row, now)?.ok_or("no event")?;
            assert_eq!((entered.outcome, entered.work), (expected, handle));
            // A second read is the same event.
            let again = contributed(&record.instance, &found)?.ok_or("no item")?;
            assert_eq!(event_id(&record, &again.row, expected)?, entered.id);
            assert!(contributed(&other, &found)?.is_none());

            let mut incident = found;
            incident.receipt.request.team_id = INCIDENT_TEAM.into();
            assert!(contributed(&record.instance, &incident)?.is_none());
            let undated = entry(&record, status, None)?;
            assert!(contributed(&record.instance, &undated)?.is_none());
        }
        for open in [
            ContributionStatus::Admitted,
            ContributionStatus::Pending,
            ContributionStatus::CancelledBeforeDispatch,
            ContributionStatus::Cancelled { started: true },
        ] {
            let found = entry(&record, open, Some(now))?;
            assert!(contributed(&record.instance, &found)?.is_none());
        }
        Ok(())
    }

    #[cfg(feature = "onion-internal-probe")]
    #[test]
    fn work_handed_to_another_server_is_entered_by_the_sender_only() -> TestResult {
        use harw_protocol::uia::AssistantJobState as Activity;

        let (record, _) = fixture()?;
        let now = Timestamp::now();
        let party = entry(&record, ContributionStatus::Failed, None)?;
        let request = party.receipt.request;
        let work = |state, received| -> TestResult<peer::PeerWork> {
            Ok(peer::PeerWork {
                work: WorkId::try_from_str("peer-work")?,
                state,
                revision: 3,
                updated_at: Some(now),
                attempt: Some(1),
                received,
                issuer: request.issuer.instance.clone(),
                recipient: request.recipient.instance.clone(),
                kind: None,
                budget: Default::default(),
                usage: None,
                parent: None,
                result: None,
            })
        };
        let item = handed_over(&record.instance, work(Activity::Failed, false)?)?;
        let item = item.ok_or("no item")?;
        assert_eq!(item.row.work, item.target.handle(&record.instance)?);
        assert_eq!(item.row.attempt, Some(1));
        assert!(by_another(&item.target));
        for hidden in [
            work(Activity::Failed, true)?,
            work(Activity::Running, false)?,
        ] {
            assert!(handed_over(&record.instance, hidden)?.is_none());
        }
        Ok(())
    }

    #[test]
    fn an_event_is_stored_once_and_stays_known_after_its_withdrawal() -> TestResult {
        let (folder, dir) = private_directory()?;
        let (record, member) = fixture()?;
        let now = Timestamp::now();
        let at = now.checked_sub(SignedDuration::from_secs(60))?;
        let ended = row(State::Failed, at);
        let event = event(&record, driver()?, &ended, now)?.ok_or("no event")?;
        assert!(recorded(&dir, &record.instance)?.is_empty());
        let text = event.outcome.text(UiLanguage::English);
        for _ in 0..2 {
            write(&dir, &record, &member, NonZeroU64::MIN, &event, text)?;
        }
        let stored = storage::read::<Reminders>(&dir, &record.instance)?;
        let [entry] = stored.events.as_slice() else {
            return Err("not exactly one row".into());
        };
        let body = entry.body.as_ref().ok_or("no body")?;
        assert!(body.kind == Some(AssistantNoticeKind::Work));
        assert!(
            body.source
                == Some(AssistantNoticeSource::Work {
                    work: ended.work,
                    attempt: Some(1),
                })
        );
        assert_eq!((body.created_at, body.due), (event.at, event.at));

        // A restart reads the journal again, also after a withdrawal.
        let reopened = open_private(folder.path())?;
        assert!(recorded(&reopened, &record.instance)?.contains(&event.id));
        withdraw_reminder(&reopened, &record, &member, &event.id)?;
        assert!(recorded(&reopened, &record.instance)?.contains(&event.id));
        Ok(())
    }

    #[test]
    fn a_text_names_only_the_outcome() {
        for outcome in ALL {
            for language in [
                UiLanguage::English,
                UiLanguage::German,
                UiLanguage::Spanish,
                UiLanguage::French,
            ] {
                let text = outcome.text(language);
                assert!(!text.trim().is_empty(), "{outcome:?}");
                assert!(!text.contains("w-") && !text.contains("work-"));
                assert!(!text.contains(|ch: char| ch.is_ascii_digit() || ch == '{'));
            }
        }
    }

    #[test]
    fn a_replaced_membership_never_writes_for_the_approving_device() -> TestResult {
        let (_, member) = fixture()?;
        let cycle: CycleRecord = serde_json::from_value(serde_json::json!({
            "schedule": {},
            "binding": {
                "device": &member.device,
                "member_node": &member.node,
                "member_pin": member.key_fingerprint,
                "member_revision": member.issued_revision,
                "profile": "default",
            },
        }))?;
        let cycle = Approver::Cycle(cycle.binding);
        let owner = Approver::Owner(member.clone());
        assert!(cycle.names(&member) && owner.names(&member));
        for replaced in [
            VerifiedUserMembership {
                device: DeviceId::try_from_str("tablet")?,
                ..member.clone()
            },
            VerifiedUserMembership {
                node: NodeId::try_from_str("replacement")?,
                ..member.clone()
            },
            VerifiedUserMembership {
                key_fingerprint: [9; 32],
                ..member.clone()
            },
            VerifiedUserMembership {
                issued_revision: 2,
                ..member
            },
        ] {
            assert!(!cycle.names(&replaced) && !owner.names(&replaced));
        }
        Ok(())
    }
}
