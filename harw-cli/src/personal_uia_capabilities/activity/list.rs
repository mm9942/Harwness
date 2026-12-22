//! Read-only rows of everything one personal instance is working on. Reading
//! never claims, reconciles or acknowledges work and never lists the shared
//! job store. A row that is not provably bound to the instance is skipped
//! without a count, and a source that cannot be read is reported as a gap.

use std::{
    collections::{BTreeMap, HashSet},
    io,
    os::fd::AsFd as _,
    path::Path,
};

use harw_fsutil::{open_dir_nofollow, read_dir_names};
use harw_job_runtime::JobKind;
use harw_job_store::RecordStore;
use harw_ops::workbench::agenda::Status;
use harw_plan_bridge::{INTENT_CYCLE_JOB_KIND, cycle_job::needs_personal_launcher};
use harw_protocol::uia::{
    AssistantInstanceKey, AssistantPresence, AssistantPresenceReason as Reason,
    AssistantPresenceState as Presence, AssistantWorkCause as Cause, AssistantWorkDetail,
    AssistantWorkFilter, AssistantWorkGap as Gap, AssistantWorkKind as Kind, AssistantWorkOpen,
    AssistantWorkPlanKind, AssistantWorkPlanRef, AssistantWorkResultRef, AssistantWorkRow,
    AssistantWorkState as State, AssistantWorkTransition, AssistantWorkWaiting as Waiting,
};
use harw_session_host::AssistantNotebookWitness;
use harw_session_store::{
    TriggerAdmissionStore, TriggerSchedule,
    trigger::{TriggerJobState, TriggerJobStatus},
};
use harw_types::DeviceId;
use serde::{Deserialize, de::DeserializeOwned};

use super::{
    ApprovalActor, ApprovedWorkDriver, AssistantInstanceRef, ContentDigest, HostError, JobOutcome,
    JobState, JobStore, NonZeroU64, ObservedDriver, PersonalUiaRecord, SessionStoreError,
    StoredJob, Timestamp, VerifiedUserMembership, WorkDriverRunInput, WorkId, control,
    matches_proposal, observe_linked, origin, workbench::cycle_state,
};
use crate::{
    personal_uia_cycle::trigger_key,
    personal_uia_lifecycle::retirement::unfinished_jobs,
    personal_uia_workbench::setup::{ScheduledOutcome, ScheduledRun, ScheduledWork, Source},
};

/// Records read per source. A longer source is reported, never cut silently.
const MAX_SCAN: usize = 1024;
const MAX_SIDECAR: usize = 8 * 1024;
const CYCLES: &str = "personal-intent-cycles";
const TRIGGERS: &str = "assistant-triggers";
const ADMISSION: &str = "admission";
const CHECKS: &str = "notebook-runtime";

/// Everything one read may look at. The caller has already proven the grant.
pub(crate) struct WorkSources<'a> {
    pub(crate) source: &'a Source,
    pub(crate) record: &'a PersonalUiaRecord,
    pub(crate) member: &'a VerifiedUserMembership,
    pub(crate) grant_revision: NonZeroU64,
    pub(crate) grant_expires_at: Timestamp,
    pub(crate) instance_dir: &'a Path,
    pub(crate) jobs: &'a JobStore,
    /// None means the switch could not be read.
    pub(crate) new_work_paused: Option<bool>,
}

/// What a handle stands for. It never leaves this host.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum WorkTarget {
    Driver { job: WorkId },
    Cycle { trigger: WorkId, job: WorkId },
    Schedule { id: WorkId },
    Run { work: WorkId },
    /// One contribution between two assistants of the owner.
    Contribution { id: WorkId },
    /// One request between assistants on two gateways.
    #[cfg(feature = "onion-internal-probe")]
    Peer { work: WorkId },
}

impl WorkTarget {
    /// Opaque to clients. It reveals neither the source nor the stored ID.
    pub(crate) fn handle(&self, instance: &AssistantInstanceKey) -> Result<String, HostError> {
        let (source, id) = match self {
            Self::Driver { job } => ("driver", job),
            Self::Cycle { job, .. } => ("cycle", job),
            Self::Schedule { id } => ("schedule", id),
            Self::Run { work } => ("run", work),
            Self::Contribution { id } => ("contribution", id),
            #[cfg(feature = "onion-internal-probe")]
            Self::Peer { work } => ("peer", work),
        };
        let digest = digest(&("harw.personal-uia.work/v1", instance, source, id))?;
        Ok(format!("w-{digest}"))
    }
}

pub(crate) struct WorkItem {
    pub(crate) target: WorkTarget,
    pub(crate) row: AssistantWorkRow,
    /// Only for a cycle, to verify its result when it is shown.
    cycle: Option<TriggerJobStatus>,
}

impl WorkItem {
    /// A row from another record than the jobs and schedules read here. Its
    /// handle is set from the target.
    pub(crate) fn recorded(
        instance: &AssistantInstanceKey,
        target: WorkTarget,
        mut row: AssistantWorkRow,
    ) -> Result<Self, HostError> {
        row.work = target.handle(instance)?;
        Ok(Self {
            target,
            row,
            cycle: None,
        })
    }

    /// The row with the evidence of a verified cycle. Counting it needs the
    /// checkpoint, so this happens only for rows which are returned.
    pub(crate) fn shown(&self, jobs: &JobStore) -> AssistantWorkRow {
        let mut row = self.row.clone();
        row.evidence_count = self.verified(jobs);
        row
    }

    fn verified(&self, jobs: &JobStore) -> Option<u32> {
        let status = self
            .cycle
            .as_ref()
            .filter(|status| status.state == TriggerJobState::Completed)?;
        let result = crate::personal_uia_result::verified(jobs, status).ok()??;
        Some(result.verified_criteria.get())
    }
}

pub(crate) struct Collected {
    pub(crate) items: Vec<WorkItem>,
    pub(crate) gaps: Vec<Gap>,
    /// Present if schedules were read. Their notebook must still be current
    /// when the answer is sent.
    pub(crate) schedules: Option<Box<dyn AssistantNotebookWitness>>,
    /// Taken after the last read.
    pub(crate) checked_at: Timestamp,
}

fn digest(value: &impl serde::Serialize) -> Result<ContentDigest, HostError> {
    serde_json::to_vec(value)
        .map(|bytes| ContentDigest::of(&bytes))
        .map_err(|_| unreadable())
}

fn unreadable() -> HostError {
    HostError::Storage("Personal UIA work is unavailable".into())
}

fn invalid_cursor() -> HostError {
    HostError::Protocol("invalid work cursor".into())
}

pub(crate) fn add_gap(gaps: &mut Vec<Gap>, gap: Gap) {
    if !gaps.contains(&gap) {
        gaps.push(gap);
    }
}

/// Read all sources. `now` decides about leases and due times.
pub(crate) fn collect(
    input: &WorkSources<'_>,
    now: Timestamp,
    attached: &dyn Fn() -> bool,
) -> Result<Collected, HostError> {
    let mut reader = Reader {
        input,
        now,
        attached,
        items: Vec::new(),
        gaps: Vec::new(),
    };
    reader.drivers()?;
    reader.cycles()?;
    let schedules = reader.schedules()?;
    reader.attached()?;
    let Reader {
        items, mut gaps, ..
    } = reader;
    let checked_at = Timestamp::now();
    Ok(Collected {
        items: settle(items, &mut gaps, checked_at),
        gaps,
        schedules,
        checked_at,
    })
}

/// Drop what could not be true at `checked_at`, because one such row would
/// invalidate the whole answer.
fn settle(items: Vec<WorkItem>, gaps: &mut Vec<Gap>, checked_at: Timestamp) -> Vec<WorkItem> {
    let mut seen = HashSet::new();
    let mut kept = Vec::with_capacity(items.len());
    for mut item in items {
        let row = &mut item.row;
        if row.updated_at > checked_at || !seen.insert(row.work.clone()) {
            add_gap(
                gaps,
                match row.kind {
                    Kind::Wake => Gap::SchedulesUnreadable,
                    _ => Gap::JobsUnreadable,
                },
            );
            continue;
        }
        row.started_at = row.started_at.filter(|time| *time <= row.updated_at);
        kept.push(item);
    }
    kept
}

/// The fields every source knows. Everything else starts as not known.
fn row(
    work: String,
    kind: Kind,
    cause: Cause,
    state: State,
    revision: u64,
    updated_at: Timestamp,
) -> AssistantWorkRow {
    AssistantWorkRow {
        work,
        kind,
        title: None,
        state,
        revision,
        started_at: None,
        updated_at,
        due_at: None,
        attempt: None,
        cause: Some(cause),
        waiting: None,
        evidence_count: None,
    }
}

/// Zero means that no attempt has begun.
fn attempt(epoch: u64) -> Option<u32> {
    u32::try_from(epoch).ok().filter(|epoch| *epoch != 0)
}

/// Known only for the first claim. A later lease says nothing about it.
fn started_at(job: &StoredJob) -> Option<Timestamp> {
    current_lease(job)
        .filter(|_| job.lease_epoch == 1)
        .map(|lease| lease.acquired_at)
}

fn current_lease(job: &StoredJob) -> Option<&harw_job_runtime::Lease> {
    job.lease
        .as_ref()
        .filter(|lease| lease.work_id == job.job.id && lease.epoch == job.lease_epoch)
}

/// The parts of a prepared cycle that decide whose work it is.
#[derive(Deserialize)]
struct Cycle {
    schedule: TriggerSchedule,
    binding: CycleBinding,
}

#[derive(Deserialize)]
struct CycleBinding {
    instance: AssistantInstanceRef,
}

#[derive(Deserialize)]
struct Trigger {
    schedule: TriggerSchedule,
}

struct Reader<'a> {
    input: &'a WorkSources<'a>,
    now: Timestamp,
    attached: &'a dyn Fn() -> bool,
    items: Vec<WorkItem>,
    gaps: Vec<Gap>,
}

impl Reader<'_> {
    fn attached(&self) -> Result<(), HostError> {
        (self.attached)().then_some(()).ok_or(HostError::Revoked)
    }

    fn gap(&mut self, gap: Gap) {
        add_gap(&mut self.gaps, gap);
    }

    fn handle(&self, target: &WorkTarget) -> Result<String, HostError> {
        target.handle(&self.input.record.instance)
    }

    fn drivers(&mut self) -> Result<(), HostError> {
        let input = self.input;
        let Ok(linked) = origin::linked_jobs(&input.source.directory, input.record, MAX_SCAN)
        else {
            self.gap(Gap::JobsUnreadable);
            return Ok(());
        };
        if linked.truncated {
            self.gap(Gap::ScanLimit);
        }
        if linked.damaged {
            self.gap(Gap::JobsUnreadable);
        }
        for link in &linked.jobs {
            self.attached()?;
            match observe_linked(input.jobs, link, self.now) {
                Ok(Some(driver)) => self.driver(driver)?,
                Ok(None) => {}
                Err(_) => self.gap(Gap::JobsUnreadable),
            }
        }
        Ok(())
    }

    fn driver(&mut self, driver: ObservedDriver) -> Result<(), HostError> {
        let job = &driver.job;
        let target = WorkTarget::Driver {
            job: job.job.id.clone(),
        };
        // A pause of the owner is no question to the owner.
        let parked = job.job.state == JobState::Blocked
            && matches!(self.input.jobs.work_driver_pause(job), Ok(Some(_)))
            && !control::is_owner_pause(self.input.jobs, job);
        let row = AssistantWorkRow {
            started_at: started_at(job),
            attempt: attempt(driver.attempt),
            waiting: parked.then_some(Waiting::Approval),
            ..row(
                self.handle(&target)?,
                Kind::Job,
                Cause::Owner,
                driver.state.into(),
                job.revision,
                job.job.updated_at,
            )
        };
        self.items.push(WorkItem {
            target,
            row,
            cycle: None,
        });
        Ok(())
    }

    fn cycles(&mut self) -> Result<(), HostError> {
        let triggers = TriggerAdmissionStore::new(self.input.instance_dir);
        for schedule in self.occurrences()?.into_values() {
            self.attached()?;
            match self.cycle(&triggers, &schedule) {
                Ok(Some(item)) => self.items.push(item),
                Ok(None) => {}
                Err(_) => self.gap(Gap::JobsUnreadable),
            }
        }
        Ok(())
    }

    /// The same checks as the exact status read of one occurrence.
    fn cycle(
        &self,
        triggers: &TriggerAdmissionStore,
        schedule: &TriggerSchedule,
    ) -> Result<Option<WorkItem>, HostError> {
        let Some(work) = schedule.occurrence_id() else {
            return Ok(None);
        };
        let job = match self.input.jobs.get(&work) {
            Ok(job) => job,
            Err(SessionStoreError::JobNotFound { .. }) => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let kind = JobKind::Custom(INTENT_CYCLE_JOB_KIND.to_owned());
        if job.scope.tenant() != &schedule.key.tenant
            || job.job.kind != kind
            || !matches!(job.scope.submitter(), ApprovalActor::Operator { id } if !id.trim().is_empty())
        {
            return Ok(None);
        }
        let read = if needs_personal_launcher(&job) {
            TriggerAdmissionStore::read_existing_single_attempt_job
        } else {
            TriggerAdmissionStore::read_existing_job
        };
        let Some(status) = read(
            triggers,
            schedule,
            &job.scope,
            &kind,
            &work,
            self.input.jobs,
        )
        .map_err(|_| unreadable())?
        else {
            return Ok(None);
        };
        let target = WorkTarget::Cycle {
            trigger: schedule.key.trigger.clone(),
            job: work,
        };
        let row = AssistantWorkRow {
            started_at: started_at(&job),
            attempt: attempt(job.lease_epoch),
            ..row(
                self.handle(&target)?,
                Kind::Cycle,
                Cause::Message,
                cycle_state(&status)?.into(),
                status.revision,
                status.updated_at,
            )
        };
        Ok(Some(WorkItem {
            target,
            row,
            cycle: Some(status),
        }))
    }

    /// Every known occurrence by its work ID. The prepared cycles are shared
    /// by the profile, the admitted triggers belong to this instance.
    fn occurrences(&mut self) -> Result<BTreeMap<String, TriggerSchedule>, HostError> {
        let input = self.input;
        let record = input.record;
        let own = |schedule: &TriggerSchedule| {
            trigger_key(record, schedule.key.trigger.clone()).is_ok_and(|key| key == schedule.key)
        };
        let mut found = BTreeMap::new();
        let mut add = |schedule: TriggerSchedule| {
            if let Some(work) = schedule.occurrence_id() {
                found.insert(work.as_str().to_owned(), schedule);
            }
        };
        self.sidecars(input.jobs.root(), CYCLES, |id, cycle: Cycle| {
            if cycle.binding.instance.key != record.instance {
                return true;
            }
            let intact = own(&cycle.schedule)
                && cycle
                    .schedule
                    .occurrence_id()
                    .is_some_and(|work| work.as_str() == id);
            if intact {
                add(cycle.schedule);
            }
            intact
        })?;
        let triggers = input.instance_dir.join(TRIGGERS);
        self.sidecars(&triggers, ADMISSION, |_, Trigger { schedule }| {
            let intact = own(&schedule);
            if intact {
                add(schedule);
            }
            intact
        })?;
        Ok(found)
    }

    /// Decode at most `MAX_SCAN` sidecars of one kind. `accept` returns false
    /// for a record that contradicts its own name or instance.
    fn sidecars<T: DeserializeOwned>(
        &mut self,
        root: &Path,
        kind: &str,
        mut accept: impl FnMut(&str, T) -> bool,
    ) -> Result<(), HostError> {
        let (Ok(store), Ok(names)) = (
            RecordStore::<()>::open_existing_ambient(root),
            record_names(&root.join(kind)),
        ) else {
            self.gap(Gap::JobsUnreadable);
            return Ok(());
        };
        let Some(store) = store else {
            return Ok(());
        };
        if names.len() > MAX_SCAN {
            self.gap(Gap::ScanLimit);
        }
        for name in names.iter().take(MAX_SCAN) {
            self.attached()?;
            // A quarantined record was work of unknown state.
            let intact = name.strip_suffix(".json").is_some_and(|id| {
                store
                    .read_sidecar(kind, id)
                    .ok()
                    .flatten()
                    .filter(|bytes| bytes.len() <= MAX_SIDECAR)
                    .and_then(|bytes| serde_json::from_slice(&bytes).ok())
                    .is_some_and(|value| accept(id, value))
            });
            if !intact {
                self.gap(Gap::JobsUnreadable);
            }
        }
        Ok(())
    }

    fn schedules(&mut self) -> Result<Option<Box<dyn AssistantNotebookWitness>>, HostError> {
        self.attached()?;
        let input = self.input;
        let (entries, witness) = match input.source.scheduled_work(
            input.record,
            input.member,
            input.grant_revision,
            input.grant_expires_at,
        ) {
            Ok(Some(found)) => found,
            // This device has no notebook, so there is nothing to miss.
            Ok(None) => return Ok(None),
            Err(_) => {
                self.gap(Gap::SchedulesUnreadable);
                return Ok(None);
            }
        };
        let reserved = entries
            .iter()
            .filter(|entry| entry.reserved_at.is_some())
            .count();
        let live = reserved != 0 && self.live_checks() >= reserved;
        let mut left = MAX_SCAN;
        for entry in &entries {
            self.attached()?;
            let target = WorkTarget::Schedule {
                id: entry.id.clone(),
            };
            let current = schedule_row(
                entry,
                self.handle(&target)?,
                live,
                input.new_work_paused,
                self.now,
            );
            let mut rows: Vec<_> = current.map(|row| (target, row)).into_iter().collect();
            for run in entry.runs.iter().rev() {
                let target = WorkTarget::Run {
                    work: run.work.clone(),
                };
                let row = run_row(run, self.handle(&target)?);
                rows.push((target, row));
            }
            if rows.len() > left {
                self.gap(Gap::ScanLimit);
                rows.truncate(left);
            }
            left -= rows.len();
            self.items
                .extend(rows.into_iter().map(|(target, row)| WorkItem {
                    target,
                    row,
                    cycle: None,
                }));
        }
        Ok(Some(witness))
    }

    /// Running checks with a valid lease. They carry no schedule ID, so the
    /// caller may only conclude from their number.
    fn live_checks(&mut self) -> usize {
        match unfinished_jobs(&self.input.instance_dir.join(CHECKS)) {
            Ok(jobs) => jobs
                .iter()
                .filter(|job| {
                    job.job.state == JobState::Running
                        && current_lease(job).is_some_and(|lease| !lease.is_expired(self.now))
                })
                .count(),
            Err(_) => {
                self.gap(Gap::JobsUnreadable);
                0
            }
        }
    }
}

/// Sorted names of one directory without unfinished writes. An absent
/// directory is empty.
fn record_names(path: &Path) -> io::Result<Vec<String>> {
    let directory = match open_dir_nofollow(path) {
        Ok(directory) => directory,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    Ok(read_dir_names(directory.as_fd())?
        .into_iter()
        .map(|name| name.to_string_lossy().into_owned())
        .filter(|name| !(name.starts_with('.') && name.ends_with(".tmp")))
        .collect())
}

/// `live` means that every reserved schedule has a running check.
fn schedule_row(
    entry: &ScheduledWork,
    work: String,
    live: bool,
    new_work_paused: Option<bool>,
    now: Timestamp,
) -> Option<AssistantWorkRow> {
    let last = entry.runs.iter().map(|run| run.completed_at).max();
    let changed = last.map_or(entry.approved_at, |last| last.max(entry.approved_at));
    let wake = |state, updated_at| {
        row(
            work,
            Kind::Wake,
            Cause::Schedule,
            state,
            entry.revision,
            updated_at,
        )
    };
    if let Some(reserved_at) = entry.reserved_at {
        let state = if live {
            State::Running
        } else {
            State::OutcomeUnknown
        };
        return Some(AssistantWorkRow {
            started_at: Some(reserved_at),
            ..wake(state, reserved_at)
        });
    }
    let state = match entry.status {
        Status::Scheduled | Status::Paused => State::Scheduled,
        Status::Cancelled | Status::Revoked | Status::SourceChanged => State::Cancelled,
        Status::Expired => State::Skipped,
        // Its runs already say how it ended.
        Status::Finished if !entry.runs.is_empty() => return None,
        Status::Finished => State::Completed,
    };
    if state != State::Scheduled {
        return Some(wake(state, changed));
    }
    let held = entry.status == Status::Paused || (new_work_paused == Some(true) && entry.check);
    let waiting = if held {
        Some(Waiting::Paused)
    } else {
        entry
            .next_due
            .is_some_and(|due| due > now)
            .then_some(Waiting::NotDue)
    };
    Some(AssistantWorkRow {
        due_at: entry.next_due,
        waiting,
        ..wake(state, changed)
    })
}

fn run_row(run: &ScheduledRun, work: String) -> AssistantWorkRow {
    let state = match run.outcome {
        ScheduledOutcome::Completed => State::Completed,
        ScheduledOutcome::TimedOut => State::TimedOut,
        ScheduledOutcome::Failed => State::Failed,
        ScheduledOutcome::Unknown => State::OutcomeUnknown,
    };
    AssistantWorkRow {
        started_at: Some(run.started_at),
        ..row(
            work,
            Kind::Wake,
            Cause::Schedule,
            state,
            run.revision,
            run.completed_at,
        )
    }
}

/// Find a handle among the rows computed for this instance. An unknown and a
/// foreign handle look the same.
pub(crate) fn resolve<'a>(items: &'a [WorkItem], work: &str) -> Result<&'a WorkItem, HostError> {
    items
        .iter()
        .find(|item| item.row.work == work)
        .ok_or(HostError::NotFound)
}

/// Bound to the instance and the filter, so that it cannot continue a
/// different list.
fn cursor(
    instance: &AssistantInstanceKey,
    state: Option<AssistantWorkFilter>,
    updated_at: Timestamp,
    work: &str,
) -> Result<String, HostError> {
    let time = u128::try_from(updated_at.as_nanosecond()).map_err(|_| invalid_cursor())?;
    let handle = work.strip_prefix("w-").ok_or_else(invalid_cursor)?;
    let check = digest(&(
        "harw.personal-uia.work-cursor/v1",
        instance,
        state,
        time.to_string(),
        work,
    ))?
    .to_string();
    let check = check.get(..32).ok_or_else(invalid_cursor)?;
    Ok(format!("c1-{time:032x}-{handle}-{check}"))
}

fn position(
    instance: &AssistantInstanceKey,
    state: Option<AssistantWorkFilter>,
    after: &str,
) -> Result<(Timestamp, String), HostError> {
    let mut parts = after.split('-');
    let (Some("c1"), Some(time), Some(handle), Some(_), None) = (
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
    ) else {
        return Err(invalid_cursor());
    };
    let updated_at = i128::from_str_radix(time, 16)
        .ok()
        .and_then(|time| Timestamp::from_nanosecond(time).ok())
        .ok_or_else(invalid_cursor)?;
    let work = format!("w-{handle}");
    if cursor(instance, state, updated_at, &work)? != after {
        return Err(invalid_cursor());
    }
    Ok((updated_at, work))
}

/// Newest first, strictly after the cursor. The handle breaks ties, so no row
/// is lost or repeated between two pages of unchanged work.
pub(crate) fn page<'a>(
    items: &'a [WorkItem],
    instance: &AssistantInstanceKey,
    state: Option<AssistantWorkFilter>,
    after: Option<&str>,
    limit: u8,
) -> Result<(Vec<&'a WorkItem>, Option<String>), HostError> {
    let after = after
        .map(|after| position(instance, state, after))
        .transpose()?;
    let key = |item: &'a WorkItem| (item.row.updated_at, item.row.work.as_str());
    let mut rows: Vec<&WorkItem> = items
        .iter()
        .filter(|item| state.is_none_or(|filter| item.row.state.filter() == filter))
        .filter(|&item| {
            after
                .as_ref()
                .is_none_or(|(time, work)| key(item) < (*time, work.as_str()))
        })
        .collect();
    rows.sort_by(|&left, &right| key(right).cmp(&key(left)));
    let more = rows.len() > usize::from(limit);
    rows.truncate(usize::from(limit));
    let next = match rows.last() {
        Some(last) if more => Some(cursor(
            instance,
            state,
            last.row.updated_at,
            &last.row.work,
        )?),
        _ => None,
    };
    Ok((rows, next))
}

/// Everything recorded about one row. `member` resolves the device that
/// approved a WorkDriver job, which decides whether it can be opened.
pub(crate) fn detail(
    input: &WorkSources<'_>,
    item: &WorkItem,
    member: impl FnOnce(&DeviceId) -> Result<VerifiedUserMembership, HostError>,
) -> Result<AssistantWorkDetail, HostError> {
    let mut detail = AssistantWorkDetail {
        row: item.shown(input.jobs),
        history: Vec::new(),
        summary: None,
        plan: None,
        evidence: Vec::new(),
        result: None,
        open: None,
        attribution: None,
        gaps: Vec::new(),
    };
    let (WorkTarget::Driver { job: work } | WorkTarget::Cycle { job: work, .. }) = &item.target
    else {
        if let Some(started_at) = detail.row.started_at {
            detail.history.push(AssistantWorkTransition {
                state: State::Running,
                at: started_at,
                attempt: None,
            });
            if detail.row.state != State::Running {
                detail.history.push(AssistantWorkTransition {
                    state: detail.row.state,
                    at: detail.row.updated_at,
                    attempt: None,
                });
            }
        }
        detail.gaps.push(Gap::HistoryIncomplete);
        return Ok(detail);
    };
    let job = input.jobs.get(work)?;
    if job.revision != detail.row.revision {
        return Err(HostError::Busy("Personal UIA work is changing".into()));
    }
    let (history, complete) = job_history(&job, &detail.row);
    detail.history = history;
    if !complete {
        detail.gaps.push(Gap::HistoryIncomplete);
    }
    let driver = matches!(item.target, WorkTarget::Driver { .. });
    let proven = if driver {
        detail.plan = plan(&job);
        matches!(
            job.completion.as_ref().map(|completion| &completion.outcome),
            Some(JobOutcome::Succeeded { result }) if matches_proposal(&job, result)
        )
    } else {
        detail.row.evidence_count.is_some()
    };
    if detail.row.state == State::Completed && proven {
        detail.result = Some(AssistantWorkResultRef {
            digest: digest(&(
                "harw.personal-uia.work-list-result/v1",
                job.completion.as_ref().ok_or_else(unreadable)?,
            ))?,
            revision: job.revision,
            requires_owner_acceptance: true,
        });
    }
    let opens = !driver
        || ApprovedWorkDriver::read(
            &input.source.directory,
            input.record,
            input.jobs,
            work,
            member,
        )
        .is_ok();
    if opens {
        detail.open = Some(AssistantWorkOpen::Job {
            node: input.record.coordinator_node.clone(),
            job: work.clone(),
        });
    }
    Ok(detail)
}

/// The facts of one job, oldest first, and whether they are all of them. The
/// store keeps no earlier leases or pauses.
fn job_history(job: &StoredJob, row: &AssistantWorkRow) -> (Vec<AssistantWorkTransition>, bool) {
    let step = |state, at, attempt| AssistantWorkTransition { state, at, attempt };
    let last = step(row.state, row.updated_at, row.attempt);
    let mut history = vec![step(State::Pending, job.submitted_at, None)];
    let lease = current_lease(job);
    if let Some(lease) = lease {
        history.push(step(State::Running, lease.acquired_at, row.attempt));
    }
    // A renewed lease moves the update time without another transition.
    if row.state != State::Pending && !(row.state == State::Running && lease.is_some()) {
        history.push(last);
    }
    let sorted = history.is_sorted_by_key(|step| step.at)
        && history.iter().all(|step| step.at <= row.updated_at);
    if !sorted {
        history = vec![last];
    }
    let untouched = matches!(row.state, State::Pending | State::Ready) && job.lease_epoch == 0;
    (history, sorted && untouched)
}

fn plan(job: &StoredJob) -> Option<AssistantWorkPlanRef> {
    let (target, id) = match WorkDriverRunInput::from_job(job).ok()? {
        WorkDriverRunInput::Goal(input) => (AssistantWorkPlanKind::Goal, input.goal_id),
        WorkDriverRunInput::Plan(input) => (AssistantWorkPlanKind::Plan, input.target.plan_id),
    };
    plan_id(&id).then_some(AssistantWorkPlanRef {
        target,
        id,
        title: None,
    })
}

/// Same form as on the wire. Any other ID could carry free text.
fn plan_id(id: &str) -> bool {
    (1..=80).contains(&id.len())
        && id.as_bytes().first().is_some_and(u8::is_ascii_alphanumeric)
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

/// Derived from all rows with a fixed precedence. Missing knowledge is never
/// reported as idle.
pub(crate) fn presence(
    items: &[WorkItem],
    new_work_paused: Option<bool>,
    route: bool,
    gaps: &[Gap],
) -> AssistantPresence {
    let plain = |state, reason| AssistantPresence {
        state,
        since: None,
        reason,
        work: None,
    };
    let unread = gaps.iter().any(|gap| {
        matches!(
            gap,
            Gap::ScanLimit
                | Gap::SchedulesUnreadable
                | Gap::JobsUnreadable
                | Gap::PeersUnreadable
        )
    });
    if unread || new_work_paused.is_none() {
        return plain(Presence::Degraded, Some(Reason::RecordsUnreadable));
    }
    if !route {
        return plain(Presence::Degraded, Some(Reason::RouteUnavailable));
    }
    let rows = || items.iter().map(|item| &item.row);
    let asks = |row: &AssistantWorkRow| {
        row.state == State::Blocked
            && matches!(row.waiting, Some(Waiting::Question | Waiting::Approval))
    };
    // Work between assistants that cannot go on does not stop this one.
    let stuck = |row: &AssistantWorkRow| {
        !matches!(row.kind, Kind::Contribution | Kind::PeerWork)
            && (row.state == State::OutcomeUnknown || (row.state == State::Blocked && !asks(row)))
    };
    if let Some(row) = first(rows().filter(|row| stuck(row)), |row| Some(row.updated_at)) {
        return derived(Presence::Blocked, Reason::Work, Some(row.updated_at), row);
    }
    if let Some(row) = first(rows().filter(|row| asks(row)), |row| Some(row.updated_at)) {
        let reason = if row.waiting == Some(Waiting::Question) {
            Reason::Question
        } else {
            Reason::Work
        };
        return derived(
            Presence::WaitingForApproval,
            reason,
            Some(row.updated_at),
            row,
        );
    }
    let activity = |row: &AssistantWorkRow| match row.kind {
        Kind::Cycle => Some(Presence::Reasoning),
        Kind::Contribution | Kind::PeerWork if row.cause == Some(Cause::Peer) => {
            Some(Presence::Reasoning)
        }
        Kind::Job | Kind::Contribution | Kind::PeerWork => Some(Presence::Delegated),
        Kind::Wake => Some(Presence::Observing),
        Kind::Goal | Kind::Request => None,
    };
    for state in [
        Presence::Reasoning,
        Presence::Delegated,
        Presence::Observing,
    ] {
        let running =
            rows().filter(|row| row.state == State::Running && activity(row) == Some(state));
        if let Some(row) = first(running, |row| row.started_at) {
            return derived(state, Reason::Work, row.started_at, row);
        }
    }
    let due =
        rows().filter(|row| row.state == State::Scheduled && row.waiting != Some(Waiting::Paused));
    if let Some(row) = first(due, |row| row.due_at) {
        return derived(Presence::Scheduled, Reason::Schedule, None, row);
    }
    let queued = rows().filter(|row| matches!(row.state, State::Pending | State::Ready));
    if let Some(row) = first(queued, |row| Some(row.updated_at)) {
        return derived(Presence::Scheduled, Reason::Work, None, row);
    }
    if new_work_paused == Some(true) {
        return plain(Presence::Paused, Some(Reason::WorkPaused));
    }
    plain(Presence::Idle, None)
}

fn derived(
    state: Presence,
    reason: Reason,
    since: Option<Timestamp>,
    row: &AssistantWorkRow,
) -> AssistantPresence {
    AssistantPresence {
        state,
        since,
        reason: Some(reason),
        work: Some(row.work.clone()),
    }
}

/// The row with the earliest time. A missing time comes last and the handle
/// breaks ties, so the same work always gives the same answer.
fn first<'a>(
    rows: impl Iterator<Item = &'a AssistantWorkRow>,
    time: impl Fn(&AssistantWorkRow) -> Option<Timestamp>,
) -> Option<&'a AssistantWorkRow> {
    rows.min_by(|left, right| {
        let key = |row: &AssistantWorkRow| {
            let time = time(row);
            (time.is_none(), time)
        };
        key(left)
            .cmp(&key(right))
            .then_with(|| left.work.cmp(&right.work))
    })
}

#[cfg(test)]
mod tests {
    use harw_protocol::uia::{
        AssistantInstanceId, AssistantScope, AssistantWorkListAction, AssistantWorkListReply,
        AssistantWorkListRequest, AssistantWorkListResult, CoordinatorRef, DefinitionRef,
    };
    use harw_types::{NodeId, TenantId};

    use super::*;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    fn at(second: i64) -> TestResult<Timestamp> {
        Ok(Timestamp::from_second(second)?)
    }

    fn instance(name: &str) -> TestResult<AssistantInstanceKey> {
        Ok(AssistantInstanceKey {
            instance_id: AssistantInstanceId::parse(name)?,
            scope: AssistantScope {
                issuer: NodeId::try_from_str("fixture-node")?,
                issuer_key_fingerprint: [1; 32],
                tenant: TenantId::try_from_str("fixture-tenant")?,
                user_id: "owner".into(),
            },
        })
    }

    fn item(id: &str, kind: Kind, state: State, updated: i64) -> TestResult<WorkItem> {
        let target = WorkTarget::Run {
            work: WorkId::try_from_str(id)?,
        };
        Ok(WorkItem {
            row: row(
                target.handle(&instance("own")?)?,
                kind,
                Cause::Owner,
                state,
                1,
                at(updated)?,
            ),
            target,
            cycle: None,
        })
    }

    fn many(count: usize) -> TestResult<Vec<WorkItem>> {
        (0..count)
            .map(|index| {
                // Five rows share each time.
                let updated = 100 + i64::try_from(index / 5)?;
                let state = if index % 2 == 0 {
                    State::Completed
                } else {
                    State::Running
                };
                item(&format!("run-{index}"), Kind::Job, state, updated)
            })
            .collect()
    }

    fn request(action: AssistantWorkListAction) -> TestResult<AssistantWorkListRequest> {
        Ok(AssistantWorkListRequest {
            instance: AssistantInstanceRef {
                key: instance("own")?,
                coordinator: CoordinatorRef {
                    node: NodeId::try_from_str("fixture-node")?,
                    key_fingerprint: [1; 32],
                    epoch: NonZeroU64::MIN,
                },
            },
            definition: DefinitionRef {
                id: "fixture.personal@1".into(),
                revision: NonZeroU64::MIN,
                digest: ContentDigest::of(b"definition"),
            },
            config_revision: NonZeroU64::MIN,
            grant_revision: NonZeroU64::MIN,
            action,
        })
    }

    fn accepted(
        action: AssistantWorkListAction,
        presence: AssistantPresence,
        result: AssistantWorkListResult,
    ) -> TestResult<bool> {
        let request = request(action)?;
        let reply = AssistantWorkListReply {
            instance: request.instance.clone(),
            definition: request.definition.clone(),
            config_revision: request.config_revision,
            grant_revision: request.grant_revision,
            checked_at: at(1000)?,
            expires_at: at(1090)?,
            presence,
            result,
        };
        Ok(reply.validate_for(&request).is_ok())
    }

    #[test]
    fn pages_lose_and_repeat_nothing_and_pass_the_wire_check() -> TestResult {
        let own = instance("own")?;
        let items = many(45)?;
        for state in [
            None,
            Some(AssistantWorkFilter::Running),
            Some(AssistantWorkFilter::Finished),
        ] {
            let expected = items
                .iter()
                .filter(|item| state.is_none_or(|filter| item.row.state.filter() == filter))
                .count();
            let mut seen = Vec::new();
            let mut after = None;
            loop {
                let (rows, next) = page(&items, &own, state, after.as_deref(), 20)?;
                let rows: Vec<_> = rows.into_iter().map(|item| item.row.clone()).collect();
                seen.extend(rows.iter().map(|row| (row.updated_at, row.work.clone())));
                let action = AssistantWorkListAction::Page {
                    state,
                    after,
                    limit: 20,
                };
                let result = AssistantWorkListResult::Page {
                    rows,
                    next: next.clone(),
                    gaps: Vec::new(),
                };
                assert!(accepted(
                    action,
                    presence(&items, Some(false), true, &[]),
                    result
                )?);
                after = next;
                if after.is_none() {
                    break;
                }
            }
            assert_eq!(seen.len(), expected);
            assert!(seen.windows(2).all(|pair| pair[0] > pair[1]));
        }
        let (rows, next) = page(&items, &own, Some(AssistantWorkFilter::Waiting), None, 20)?;
        assert!(rows.is_empty() && next.is_none());
        Ok(())
    }

    #[test]
    fn a_cursor_belongs_to_one_instance_and_one_filter() -> TestResult {
        let own = instance("own")?;
        let items = many(25)?;
        let running = Some(AssistantWorkFilter::Running);
        let next = page(&items, &own, None, None, 20)?.1.ok_or("next")?;
        assert!(page(&items, &own, None, Some(&next), 20).is_ok());
        let refused = |instance: &AssistantInstanceKey, state, after: &str| {
            matches!(
                page(&items, instance, state, Some(after), 20),
                Err(HostError::Protocol(_))
            )
        };
        assert!(refused(&own, running, &next));
        assert!(refused(&instance("other")?, None, &next));
        for garbage in [
            "",
            "c1",
            "c1---",
            &next.to_uppercase(),
            &format!("{next}-"),
            &next.replacen("c1-0", "c1-+", 1),
            &next[..next.len() - 1],
        ] {
            assert!(refused(&own, None, garbage));
        }
        Ok(())
    }

    #[test]
    fn handles_differ_by_instance_and_source_and_resolve_only_known_rows() -> TestResult {
        let id = WorkId::try_from_str("same")?;
        let own = instance("own")?;
        let targets = [
            WorkTarget::Driver { job: id.clone() },
            WorkTarget::Cycle {
                trigger: id.clone(),
                job: id.clone(),
            },
            WorkTarget::Schedule { id: id.clone() },
            WorkTarget::Run { work: id },
        ];
        let mut handles = HashSet::new();
        for target in &targets {
            for instance in [&own, &instance("other")?] {
                let work = target.handle(instance)?;
                assert!(!work.contains("same"));
                request(AssistantWorkListAction::Detail { work: work.clone() })?.validate()?;
                assert!(handles.insert(work));
            }
        }
        let items = [item("known", Kind::Wake, State::Completed, 5)?];
        let found = resolve(&items, &items[0].row.work)?;
        assert_eq!(found.target, items[0].target);
        let foreign = items[0].target.handle(&instance("other")?)?;
        assert!(matches!(
            resolve(&items, &foreign),
            Err(HostError::NotFound)
        ));
        Ok(())
    }

    #[test]
    fn impossible_rows_become_a_gap_instead_of_an_invalid_answer() -> TestResult {
        let mut early = item("early", Kind::Job, State::Running, 50)?;
        early.row.started_at = Some(at(60)?);
        let items = vec![
            early,
            item("later", Kind::Wake, State::Completed, 2000)?,
            item("early", Kind::Job, State::Running, 40)?,
        ];
        let mut gaps = Vec::new();
        let kept = settle(items, &mut gaps, at(1000)?);
        assert_eq!(gaps, [Gap::SchedulesUnreadable, Gap::JobsUnreadable]);
        assert_eq!(kept.len(), 1);
        assert!(kept[0].row.started_at.is_none());
        add_gap(&mut gaps, Gap::JobsUnreadable);
        assert_eq!(gaps.len(), 2);
        Ok(())
    }

    fn schedule(status: Status) -> TestResult<ScheduledWork> {
        Ok(ScheduledWork {
            id: WorkId::try_from_str("check")?,
            status,
            check: true,
            revision: 3,
            approved_at: at(10)?,
            next_due: Some(at(500)?),
            reserved_at: None,
            runs: Vec::new(),
        })
    }

    #[test]
    fn schedules_keep_unknown_outcomes_and_held_checks_apart() -> TestResult {
        let shown = |entry: &ScheduledWork, live, paused, now| -> TestResult<_> {
            Ok(schedule_row(entry, "w-check".into(), live, paused, at(now)?))
        };
        let mut entry = schedule(Status::Scheduled)?;
        let row = shown(&entry, false, Some(false), 100)?.ok_or("row")?;
        assert_eq!(row.state, State::Scheduled);
        assert_eq!(row.waiting, Some(Waiting::NotDue));
        assert_eq!(row.due_at, Some(at(500)?));
        assert!(row.started_at.is_none());
        let row = shown(&entry, false, Some(false), 600)?.ok_or("row")?;
        assert_eq!(row.waiting, None);
        let row = shown(&entry, false, Some(true), 600)?.ok_or("row")?;
        assert_eq!(row.waiting, Some(Waiting::Paused));
        entry.check = false;
        let row = shown(&entry, false, Some(true), 100)?.ok_or("row")?;
        assert_eq!(row.waiting, Some(Waiting::NotDue));

        entry.reserved_at = Some(at(510)?);
        for (live, state) in [(true, State::Running), (false, State::OutcomeUnknown)] {
            let row = shown(&entry, live, Some(false), 600)?.ok_or("row")?;
            assert_eq!(row.state, state);
            assert_eq!(row.started_at, entry.reserved_at);
            assert!(row.due_at.is_none());
        }

        let mut finished = schedule(Status::Finished)?;
        let row = shown(&finished, false, Some(false), 600)?.ok_or("row")?;
        assert_eq!(row.state, State::Completed);
        finished.runs.push(ScheduledRun {
            work: WorkId::try_from_str("first")?,
            started_at: at(20)?,
            completed_at: at(30)?,
            revision: 2,
            outcome: ScheduledOutcome::Unknown,
        });
        assert!(shown(&finished, false, Some(false), 600)?.is_none());
        let row = run_row(&finished.runs[0], "w-run".into());
        assert_eq!(row.state, State::OutcomeUnknown);
        let expired = shown(&schedule(Status::Expired)?, false, Some(false), 600)?;
        assert_eq!(expired.ok_or("row")?.state, State::Skipped);
        Ok(())
    }

    #[test]
    fn presence_follows_its_precedence_and_never_hides_missing_records() -> TestResult {
        let mut items = Vec::new();
        let seen = |items: &[WorkItem], paused, route, gaps: &[Gap]| {
            let found = presence(items, paused, route, gaps);
            (found.state, found.reason)
        };
        assert_eq!(
            seen(&items, Some(false), true, &[]),
            (Presence::Idle, None)
        );
        assert_eq!(
            seen(&items, Some(true), true, &[]),
            (Presence::Paused, Some(Reason::WorkPaused))
        );
        let mut held = item("held", Kind::Wake, State::Scheduled, 1)?;
        held.row.waiting = Some(Waiting::Paused);
        items.push(held);
        assert_eq!(
            seen(&items, Some(true), true, &[]),
            (Presence::Paused, Some(Reason::WorkPaused))
        );

        // Each added row outranks all rows before it.
        let mut wake = item("wake", Kind::Wake, State::Scheduled, 2)?;
        wake.row.waiting = Some(Waiting::NotDue);
        let mut approval = item("approval", Kind::Job, State::Blocked, 7)?;
        approval.row.waiting = Some(Waiting::Approval);
        for (added, state, reason) in [
            (
                item("ready", Kind::Job, State::Ready, 2)?,
                Presence::Scheduled,
                Reason::Work,
            ),
            (wake, Presence::Scheduled, Reason::Schedule),
            (
                item("check", Kind::Wake, State::Running, 4)?,
                Presence::Observing,
                Reason::Work,
            ),
            (
                item("job", Kind::Job, State::Running, 5)?,
                Presence::Delegated,
                Reason::Work,
            ),
            (
                item("cycle", Kind::Cycle, State::Running, 6)?,
                Presence::Reasoning,
                Reason::Work,
            ),
            (approval, Presence::WaitingForApproval, Reason::Work),
            (
                item("lost", Kind::Wake, State::OutcomeUnknown, 8)?,
                Presence::Blocked,
                Reason::Work,
            ),
        ] {
            let work = added.row.work.clone();
            items.push(added);
            let found = presence(&items, Some(true), true, &[]);
            assert_eq!((found.state, found.reason), (state, Some(reason)));
            assert_eq!(found.work, Some(work));
        }
        assert_eq!(
            seen(&items, Some(false), false, &[]),
            (Presence::Degraded, Some(Reason::RouteUnavailable))
        );
        let unread = (Presence::Degraded, Some(Reason::RecordsUnreadable));
        assert_eq!(seen(&[], None, true, &[]), unread);
        for gap in [
            Gap::ScanLimit,
            Gap::SchedulesUnreadable,
            Gap::JobsUnreadable,
        ] {
            assert_eq!(seen(&[], Some(false), true, &[gap]), unread);
        }
        Ok(())
    }
}
