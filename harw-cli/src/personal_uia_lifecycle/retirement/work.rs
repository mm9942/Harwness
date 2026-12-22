//! Cycles, work sessions and reflections of one assistant. The profile's job
//! store is shared by all assistants, so every row is matched against the
//! exact instance. Reading never lists a store, because a listing would
//! quarantine a damaged record.

use std::{
    collections::BTreeMap,
    fs::File,
    io::{self, Read as _},
    os::{fd::AsFd as _, unix::fs::MetadataExt as _},
    path::Path,
};

use harw_fsutil::{
    OpenMode, ensure_private_regular, open_beneath, open_dir_nofollow, read_dir_names, same_file_at,
};
use harw_job_runtime::{JobState, StoredJob};
use harw_job_store::RecordStore;
use harw_protocol::uia::{AssistantInstanceKey, AssistantInstanceRef};
use harw_session_host::{HostError, uia_catalog::PersonalUiaRecord};
use harw_session_store::{
    CancelRequest, JobStore, SessionStoreError, TriggerAdmissionStore, TriggerSchedule,
};
use harw_types::{ApprovalActor, ContentDigest, WorkId};
use jiff::Timestamp;
use serde::{Deserialize, de::DeserializeOwned};

use super::{Found, Holding, MAX_NAMES, OpenWorkState, Outcome, WorkItem, WorkKind, actor};
use crate::{personal_uia_cycle::trigger_key, personal_uia_grant::Target};

const CYCLES: &str = "personal-intent-cycles";
const TRIGGERS: &str = "assistant-triggers";
const ADMISSION: &str = "admission";
const ORIGINS: &str = "work-origins";
const MAX_SIDECAR: usize = 8 * 1024;
const MAX_ORIGIN: u64 = 16 * 1024;
const REASON: &str = "personal assistant retired by its owner";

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

/// The parts of a link between a work session and its job.
#[derive(Deserialize)]
struct JobLink {
    work: LinkedWork,
    job: WorkId,
}

#[derive(Deserialize)]
struct LinkedWork {
    instance: AssistantInstanceKey,
}

fn unreadable() -> HostError {
    HostError::Storage("Die offene Arbeit dieser Personal UIA ist nicht lesbar.".into())
}

fn terminal(state: JobState) -> bool {
    matches!(
        state,
        JobState::Completed | JobState::Failed | JobState::Cancelled
    )
}

fn open_state(state: JobState) -> Option<OpenWorkState> {
    Some(match state {
        JobState::Pending | JobState::Ready => OpenWorkState::Queued,
        JobState::Running => OpenWorkState::Running,
        JobState::Blocked => OpenWorkState::Waiting,
        JobState::Completed | JobState::Failed | JobState::Cancelled => return None,
    })
}

/// Sorted names of a bounded directory. An absent one is empty.
pub(super) fn names(path: &Path) -> Result<Vec<String>, HostError> {
    let directory = match open_dir_nofollow(path) {
        Ok(directory) => directory,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    let names = read_dir_names(directory.as_fd())?;
    if names.len() > MAX_NAMES {
        return Err(unreadable());
    }
    names
        .into_iter()
        .map(|name| name.into_string().map_err(|_| unreadable()))
        .collect()
}

/// Record IDs of one store directory. Only the temporary file of an unfinished
/// write is skipped. A quarantined record was open work of unknown state.
fn record_ids(path: &Path) -> Result<Vec<WorkId>, HostError> {
    names(path)?
        .iter()
        .filter(|name| !(name.starts_with('.') && name.ends_with(".tmp")))
        .map(|name| {
            let id = name.strip_suffix(".json").ok_or_else(unreadable)?;
            WorkId::try_from_str(id).map_err(|_| unreadable())
        })
        .collect()
}

fn sidecar<T: DeserializeOwned>(
    store: &RecordStore<()>,
    kind: &str,
    id: &WorkId,
) -> Result<T, HostError> {
    let bytes = store
        .read_sidecar(kind, id.as_str())
        .map_err(|_| unreadable())?
        .filter(|bytes| bytes.len() <= MAX_SIDECAR)
        .ok_or_else(unreadable)?;
    serde_json::from_slice(&bytes).map_err(|_| unreadable())
}

fn find(jobs: &JobStore, work: &WorkId) -> Result<Option<StoredJob>, HostError> {
    match jobs.get(work) {
        Ok(job) => Ok(Some(job)),
        Err(SessionStoreError::JobNotFound { .. }) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// Every unfinished job of the store below `root`, without changing it.
pub(crate) fn unfinished_jobs(root: &Path) -> Result<Vec<StoredJob>, HostError> {
    let jobs = JobStore::new(root);
    let mut open = Vec::new();
    for id in record_ids(&jobs.root().join("records"))? {
        let job = jobs.get(&id)?;
        if !terminal(job.job.state) {
            open.push(job);
        }
    }
    Ok(open)
}

fn profile_jobs(target: &Target) -> Result<JobStore, HostError> {
    harw_home::profile_dir(target.home(), target.profile_name())
        .map(|profile| JobStore::new(&profile))
        .map_err(|_| unreadable())
}

/// Every known occurrence of a cycle by its work ID, finished ones included.
/// A due trigger counts even if its cycle was never prepared.
fn occurrences(
    target: &Target,
    record: &PersonalUiaRecord,
    jobs: &JobStore,
) -> Result<BTreeMap<String, TriggerSchedule>, HostError> {
    let mut found = BTreeMap::new();
    let own = |schedule: &TriggerSchedule| -> Result<bool, HostError> {
        Ok(trigger_key(record, schedule.key.trigger.clone())? == schedule.key)
    };
    let store =
        |path: &Path| RecordStore::<()>::open_existing_ambient(path).map_err(|_| unreadable());
    if let Some(store) = store(jobs.root())? {
        for id in record_ids(&jobs.root().join(CYCLES))? {
            let cycle: Cycle = sidecar(&store, CYCLES, &id)?;
            if cycle.schedule.occurrence_id().as_ref() != Some(&id) {
                return Err(unreadable());
            }
            if cycle.binding.instance.key != record.instance {
                continue;
            }
            if !own(&cycle.schedule)? {
                return Err(unreadable());
            }
            found.insert(id.as_str().to_owned(), cycle.schedule);
        }
    }
    let instance_dir = target.instance_dir();
    let root = instance_dir.join(TRIGGERS);
    let triggers = TriggerAdmissionStore::new(&instance_dir);
    if let Some(store) = store(&root)? {
        for id in record_ids(&root.join(ADMISSION))? {
            let Trigger { schedule } = sidecar(&store, ADMISSION, &id)?;
            if !own(&schedule)?
                || triggers
                    .get(&schedule.key)
                    .map_err(|_| unreadable())?
                    .as_ref()
                    != Some(&schedule)
            {
                return Err(unreadable());
            }
            if let Some(work) = schedule.occurrence_id() {
                found.insert(work.as_str().to_owned(), schedule);
            }
        }
    }
    Ok(found)
}

/// Open cycles, and in `holdings` the triggers which would still start them.
pub(super) fn cycles(target: &Target, record: &PersonalUiaRecord) -> Result<Found, HostError> {
    let jobs = profile_jobs(target)?;
    let triggers = TriggerAdmissionStore::new(&target.instance_dir());
    let mut found = Found::default();
    for (work, schedule) in occurrences(target, record, &jobs)? {
        let id = WorkId::try_from_str(&work).map_err(|_| unreadable())?;
        let due = triggers
            .get(&schedule.key)
            .map_err(|_| unreadable())?
            .and_then(|current| current.occurrence_id())
            .as_ref()
            == Some(&id);
        let (state, attempt) = match find(&jobs, &id)? {
            Some(job) => match open_state(job.job.state) {
                Some(state) => (state, job.lease_epoch),
                None => continue,
            },
            // The admission may be under way. Only its fence settles this.
            None if due => (OpenWorkState::Uncertain, 0),
            None => continue,
        };
        if due {
            found.holdings.push(Holding {
                revision: Some(schedule.fence.trigger_revision),
                work: Some(work.clone()),
                ..Holding::ends("cycle_trigger", schedule.key.trigger.as_str())
            });
        }
        found.work.push(WorkItem {
            work,
            kind: WorkKind::Cycle,
            state,
            attempt,
            settleable: true,
        });
    }
    Ok(found)
}

/// Jobs which were linked to a work session of this assistant.
fn linked_jobs(target: &Target, record: &PersonalUiaRecord) -> Result<Vec<WorkId>, HostError> {
    let path = target.instance_dir().join(ORIGINS);
    let mut jobs = Vec::new();
    let names = names(&path)?;
    if names.is_empty() {
        return Ok(jobs);
    }
    let directory = File::from(open_dir_nofollow(&path)?);
    for name in names {
        if name == "latest.json" || name.starts_with("session-") || name.starts_with('.') {
            continue;
        }
        if !name.starts_with("job-") {
            return Err(unreadable());
        }
        let file = open_beneath(directory.as_fd(), Path::new(&name), OpenMode::read_only())?;
        ensure_private_regular(&file)?;
        let mut bytes = Vec::new();
        (&file).take(MAX_ORIGIN + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_ORIGIN
            || file.metadata()?.nlink() != 1
            || !same_file_at(directory.as_fd(), Path::new(&name), &file)?
        {
            return Err(unreadable());
        }
        let link: JobLink = serde_json::from_slice(&bytes).map_err(|_| unreadable())?;
        let id = ContentDigest::of(link.job.as_str().as_bytes());
        if name != format!("job-{id}.json") {
            return Err(unreadable());
        }
        if link.work.instance == record.instance {
            jobs.push(link.job);
        }
    }
    Ok(jobs)
}

/// Open work sessions and model reflections.
pub(super) fn sessions(
    target: &Target,
    record: &PersonalUiaRecord,
) -> Result<Vec<WorkItem>, HostError> {
    let jobs = profile_jobs(target)?;
    let mut items = Vec::new();
    for id in linked_jobs(target, record)? {
        let (state, attempt, settleable) = match find(&jobs, &id)? {
            Some(job) => match open_state(job.job.state) {
                Some(state) => (state, job.lease_epoch, true),
                None => continue,
            },
            // The launch was prepared. No record proves whether it ran.
            None => (OpenWorkState::Uncertain, 0, false),
        };
        items.push(WorkItem {
            work: id.as_str().to_owned(),
            kind: WorkKind::WorkDriver,
            state,
            attempt,
            settleable,
        });
    }
    for job in unfinished_jobs(&target.instance_dir())? {
        items.push(WorkItem {
            work: job.job.id.as_str().to_owned(),
            kind: WorkKind::Reflection,
            state: open_state(job.job.state).ok_or_else(unreadable)?,
            attempt: job.lease_epoch,
            settleable: true,
        });
    }
    Ok(items)
}

/// Stop one job, or report the result it already has.
fn stop(
    jobs: &JobStore,
    actor: ApprovalActor,
    work: &WorkId,
) -> Result<Option<Outcome>, HostError> {
    let Some(job) = find(jobs, work)? else {
        return Ok(None);
    };
    if !terminal(job.job.state) {
        let stopped = jobs.cancel_or_deny_blocked(
            work,
            &CancelRequest {
                cancelled_at: Timestamp::now(),
                cancelled_by: actor,
                reason: REASON.into(),
            },
        );
        // A worker may have finished first. Then its own result counts.
        if let Err(error) = stopped
            && !find(jobs, work)?.is_some_and(|job| terminal(job.job.state))
        {
            return Err(error.into());
        }
    }
    let job = find(jobs, work)?.ok_or_else(unreadable)?;
    match job.job.state {
        JobState::Completed => Ok(Some(Outcome::Completed)),
        JobState::Failed => Ok(Some(Outcome::Failed)),
        JobState::Cancelled if job.lease_epoch == 0 => Ok(Some(Outcome::Cancelled)),
        JobState::Cancelled => Ok(Some(Outcome::Stopped)),
        JobState::Pending | JobState::Ready | JobState::Running | JobState::Blocked => {
            Err(unreadable())
        }
    }
}

/// Fence the trigger before its job, so that no second admission can follow.
pub(super) fn settle_cycle(
    target: &Target,
    record: &PersonalUiaRecord,
    work: &str,
) -> Result<Outcome, HostError> {
    let id = WorkId::try_from_str(work).map_err(|_| unreadable())?;
    let jobs = profile_jobs(target)?;
    let triggers = TriggerAdmissionStore::new(&target.instance_dir());
    let schedule = occurrences(target, record, &jobs)?.remove(work);
    if let Some(schedule) = &schedule
        && let Some(current) = triggers.get(&schedule.key).map_err(|_| unreadable())?
        && current.occurrence_id().as_ref() == Some(&id)
    {
        let mut stopped = current.clone();
        stopped.due_at = None;
        stopped.fence.trigger_revision = current
            .fence
            .trigger_revision
            .checked_add(1)
            .ok_or_else(unreadable)?;
        triggers
            .replace(&current.fence, &stopped)
            .map_err(|_| unreadable())?;
    }
    // Without a record the fenced trigger can never admit this occurrence.
    let outcome = stop(&jobs, actor(target), &id)?.unwrap_or(Outcome::Cancelled);
    if let Some(schedule) = &schedule
        && triggers
            .get(&schedule.key)
            .map_err(|_| unreadable())?
            .is_some_and(|current| current.due_at.is_none())
        && triggers
            .reconcile(&schedule.key, &jobs)
            .map_err(|_| unreadable())?
            .is_some()
    {
        return Err(unreadable());
    }
    Ok(outcome)
}

pub(super) fn settle_driver(
    target: &Target,
    record: &PersonalUiaRecord,
    work: &str,
) -> Result<Outcome, HostError> {
    let id = linked_jobs(target, record)?
        .into_iter()
        .find(|id| id.as_str() == work)
        .ok_or(HostError::Revoked)?;
    stop(&profile_jobs(target)?, actor(target), &id)?.ok_or(HostError::Revoked)
}

pub(super) fn settle_reflection(target: &Target, work: &str) -> Result<Outcome, HostError> {
    let id = WorkId::try_from_str(work).map_err(|_| unreadable())?;
    let jobs = JobStore::new(&target.instance_dir());
    stop(&jobs, actor(target), &id)?.ok_or(HostError::Revoked)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use harw_job_runtime::{Budget, Job, JobKind, JobScope, RetryPolicy};
    use harw_session_store::ClaimRequest;
    use harw_types::{TenantId, WorkspaceId};
    use jiff::SignedDuration;

    use super::*;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    fn owner() -> ApprovalActor {
        ApprovalActor::Operator { id: "owner".into() }
    }

    fn ready_job(id: &WorkId) -> TestResult<StoredJob> {
        let now = Timestamp::now();
        let mut job = Job::new(
            id.clone(),
            JobKind::Dream,
            Budget {
                max_tokens: None,
                max_wall: None,
                max_tool_calls: None,
            },
            RetryPolicy::try_new(
                1,
                SignedDuration::from_secs(1),
                2.0,
                SignedDuration::from_secs(5),
            )?,
            now,
        );
        job.mark_ready(now)?;
        Ok(StoredJob {
            job,
            scope: JobScope::new(
                TenantId::try_from_str("tenant")?,
                WorkspaceId::from_str("fixture"),
                owner(),
            ),
            input: serde_json::json!({}),
            submitted_at: now,
            not_before: now,
            lease: None,
            lease_epoch: 0,
            completion: None,
            cancellation: None,
            revision: 0,
            trace: None,
        })
    }

    #[test]
    fn a_stop_reports_whether_the_job_had_started_and_can_be_repeated() -> TestResult {
        let root = tempfile::tempdir()?;
        assert!(unfinished_jobs(root.path())?.is_empty());
        assert_eq!(fs::read_dir(root.path())?.count(), 0);

        let jobs = JobStore::new(root.path());
        let waiting = WorkId::try_from_str("waiting")?;
        let started = WorkId::try_from_str("started")?;
        for id in [&waiting, &started] {
            jobs.admit(&ready_job(id)?)?;
        }
        let row = jobs.get(&started)?;
        jobs.claim_exact(
            &row,
            &ClaimRequest {
                now: Timestamp::now(),
                lease_ttl: SignedDuration::from_secs(60),
                worker_id: "worker".into(),
            },
        )?;
        assert_eq!(unfinished_jobs(root.path())?.len(), 2);
        for _ in 0..2 {
            assert_eq!(stop(&jobs, owner(), &waiting)?, Some(Outcome::Cancelled));
            assert_eq!(stop(&jobs, owner(), &started)?, Some(Outcome::Stopped));
        }
        assert!(unfinished_jobs(root.path())?.is_empty());
        let absent = WorkId::try_from_str("absent")?;
        assert_eq!(stop(&jobs, owner(), &absent)?, None);
        Ok(())
    }

    #[test]
    fn a_damaged_job_is_an_error_and_stays_where_it_is() -> TestResult {
        let root = tempfile::tempdir()?;
        let jobs = JobStore::new(root.path());
        jobs.admit(&ready_job(&WorkId::try_from_str("sound")?)?)?;
        let records = jobs.root().join("records");
        let damaged = records.join("damaged.json");
        fs::write(&damaged, b"{")?;
        let before = names(&records)?;
        assert!(unfinished_jobs(root.path()).is_err());
        assert_eq!(names(&records)?, before);
        assert_eq!(fs::read(&damaged)?, b"{");

        // An earlier quarantine leaves open work of unknown state.
        fs::rename(&damaged, records.join("damaged.json.corrupt-1"))?;
        assert!(unfinished_jobs(root.path()).is_err());
        fs::remove_file(records.join("damaged.json.corrupt-1"))?;
        assert_eq!(unfinished_jobs(root.path())?.len(), 1);
        Ok(())
    }
}
