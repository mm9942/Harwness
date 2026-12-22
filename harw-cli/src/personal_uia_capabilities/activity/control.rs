//! Model access in an explicitly selected local work root. The status reply
//! has no transcript, worker output, lease token, endpoint or acceptance text.
//! [`Work`] carries the changes which the owner asks for in the conversation,
//! and [`safe_point`] is where the worker of a job takes them.

use std::{
    fs::File,
    num::NonZeroU64,
    os::unix::fs::MetadataExt as _,
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
    time::Duration,
};

use harw_job_runtime::{LeaseToken, StoredJob};
use harw_job_store::{RecordStore, StoreError, mechanics::is_terminal};
use harw_operations::{OpError, OpOutput};
use harw_ops::work_driver::{
    WorkDriverRunInput, WorkDriverState,
    personal::{
        DriverControlRecord, MAX_OPEN_INSTRUCTIONS, OWNER_PAUSE, PersonalDriverControl, SafePoint,
    },
};
use harw_protocol::uia::{
    AssistantJobState, AssistantWorkOperation as Operation, AssistantWorkOutcome as Outcome,
};
use harw_runtime::model::PersonalWorkAdmission;
use harw_session_host::{
    HostError, membership::VerifiedUserMembership, uia_catalog::PersonalUiaRecord,
    uia_grants::PersonalUiaGrantState,
};
use harw_session_store::{CancelRequest, JobStore, SessionStoreError, TriggerAdmissionStore};
use harw_types::{ContentDigest, DeviceId, PermissionTier, SessionId, WorkId};
use jiff::Timestamp;
use serde_json::json;

use super::{ApprovedWorkDriver, job_state, owner_admission, owner_fingerprint, unavailable};
use crate::{
    personal_uia_cycle::trigger_key,
    personal_uia_grant::{Target, active_device},
};

type Workspace = Arc<OnceLock<(PathBuf, ContentDigest)>>;

struct Control {
    session: SessionId,
    home: PathBuf,
    target: Arc<Target>,
    admission: PersonalWorkAdmission,
    workspace: Workspace,
    endpoint: ContentDigest,
    epoch: NonZeroU64,
    grant: PersonalUiaGrantState,
    allow_stop: bool,
}

fn owner(target: &Target, stop: bool) -> Result<ContentDigest, HostError> {
    let device = active_device(target.remote_dir(), target.member())?;
    if device.tier != PermissionTier::Owner || (stop && !device.approve_optin) {
        return Err(unavailable());
    }
    // The device file has no monotonic approval revision. Bind a stop
    // proposal to the precise policy image even across disable/re-enable.
    let path = target
        .remote_dir()
        .join(harw_node_listener::identity::REGISTRY_FILE);
    let file = harw_fsutil::open_nofollow(&path, harw_fsutil::OpenMode::read_only())?;
    let meta = file.metadata()?;
    let snapshot = serde_json::to_vec(&(
        "harw/personal-work-driver/device-policy/v1",
        meta.dev(),
        meta.ino(),
        meta.ctime(),
        meta.ctime_nsec(),
        meta.len(),
    ))
    .map_err(|_| unavailable())?;
    Ok(ContentDigest::of(&snapshot))
}

/// A pre-existing chat grant never grants activity or job cancellation. A
/// missing activity grant keeps both model operations out of the registry.
pub(crate) fn bind(
    session: &SessionId,
    home: &Path,
    target: Arc<Target>,
    admission: PersonalWorkAdmission,
    workspace: Workspace,
    endpoint: ContentDigest,
    allow_stop: bool,
) -> Result<Option<Arc<dyn PersonalDriverControl>>, String> {
    let grants = target.with_current_work_directory_at_live_epoch(|_, _, record, epoch| {
        owner(&target, allow_stop)?;
        crate::personal_uia_cycle::require_local_writer(&target)?;
        if !record.lifecycle.visible_at(epoch) {
            return Err(unavailable());
        }
        let grant = target.current_send_grant()?;
        target.with_exact_activity_grant(epoch, &grant, || Ok((epoch, grant.clone())))
    });
    let Ok((epoch, grant)) = grants else {
        return if allow_stop {
            Err("Stoppprüfungen benötigen ein aktives Owner-Gerät mit approve, Nachrichten- und Aktivitätsfreigabe.".into())
        } else {
            Ok(None)
        };
    };
    Ok(Some(Arc::new(Control {
        session: session.clone(),
        home: home.to_owned(),
        target,
        admission,
        workspace,
        endpoint,
        epoch,
        grant,
        allow_stop,
    })))
}

impl Control {
    fn apply(
        &self,
        jobs: &JobStore,
        observed: &StoredJob,
        stop_review: Option<ContentDigest>,
    ) -> Result<OpOutput, HostError> {
        if !(self.admission)() || (stop_review.is_some() && !self.allow_stop) {
            return Err(unavailable());
        }
        let (cwd, _) = self.workspace.get().ok_or_else(unavailable)?;
        let target = &self.target;
        let work = &observed.job.id;
        target.with_current_work_directory_at_live_epoch(|directory, _, record, epoch| {
            let policy = owner(target, self.allow_stop)?;
            if epoch != self.epoch || !record.lifecycle.visible_at(epoch)
                || !crate::personal_uia_lifecycle::hosted_here(&self.home, record)
                || self.grant != target.current_send_grant()?
            {
                return Err(unavailable());
            }
            target.with_exact_activity_grant(epoch, &self.grant, || {
                let (local_jobs, approved) = owner_admission(
                    &self.home, cwd, target, directory, record, work,
                )?;
                if local_jobs.root() != jobs.root()
                    || &approved.job != observed
                    || approved.origin.endpoint != self.endpoint
                    || !harw_ops::work_driver::has_admitted_launch(observed)
                {
                    return Err(unavailable());
                }
                let selector = approved.selector(epoch);
                let continuation = approved.continuation;
                let status = approved.status(&selector, Timestamp::now())?;
                let review = if self.allow_stop {
                    jobs.personal_driver_stop_review(observed)?
                } else {
                    None
                };
                let token = review.map(|attempt| {
                    let owner = owner_fingerprint(target.member()).map_err(|_| unavailable())?;
                    let bytes = serde_json::to_vec(&(
                        "harw.personal-uia.operator-stop/v1", &self.session, owner, &self.grant,
                        policy, &selector, continuation, attempt,
                    )).map_err(|_| unavailable())?;
                    Ok::<_, HostError>(ContentDigest::of(&bytes))
                }).transpose()?;
                if let Some(requested) = stop_review {
                    if token != Some(requested) {
                        return Err(unavailable());
                    }
                    let transition = jobs.stop_personal_driver(
                        work, review.ok_or_else(unavailable)?, self.grant.expires_at,
                        &CancelRequest {
                            cancelled_at: Timestamp::now(),
                            cancelled_by: observed.scope.submitter().clone(),
                            reason: "Operator approved stopping the reviewed personal WorkDriver attempt".into(),
                        },
                    )?;
                    return Ok(OpOutput {
                        text: format!("WorkDriver {} cancellation recorded at revision {}.", work.as_str(), transition.revision),
                        data: Some(json!({
                            "job_id": work, "state": "cancelled", "revision": transition.revision,
                        })),
                    });
                }
                let mut data = json!({
                    "job_id": work,
                    "state": status.state,
                    "revision": status.job_revision,
                    "attempt_epoch": status.attempt_epoch,
                    "updated_at": status.updated_at,
                });
                if let Some(token) = token {
                    data["stop_review"] = json!(token);
                }
                if Timestamp::now() >= self.grant.expires_at {
                    return Err(unavailable());
                }
                Ok(OpOutput { text: data.to_string(), data: Some(data) })
            })
        })
    }
}

impl PersonalDriverControl for Control {
    fn session(&self) -> &SessionId {
        &self.session
    }

    fn allow_reviewed_stop(&self) -> bool {
        self.allow_stop
    }

    fn perform(
        &self,
        jobs: &JobStore,
        observed: &StoredJob,
        stop_review: Option<ContentDigest>,
    ) -> Result<OpOutput, OpError> {
        self.apply(jobs, observed, stop_review).map_err(|_| {
            OpError::NotAvailable("Personal WorkDriver approval or attempt is unavailable.".into())
        })
    }
}

/// Requests of the owner for one job. Work of other assistants or of the
/// profile never has such a record.
const CONTROL: &str = "personal-control";
const MAX_CONTROL_BYTES: usize = 128 * 1024;
/// A heartbeat can overtake a read. Nothing was changed then.
const ATTEMPTS: usize = 3;
const RETRY: Duration = Duration::from_millis(20);

/// Where a job stands. A heartbeat raises the revision inside one phase and
/// one lease epoch, so a change is bound to these two.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Phase {
    Ready,
    /// Claimed by a worker whose lease is still valid.
    Running,
    Parked,
}

impl Phase {
    pub(crate) const ALL: [Self; 3] = [Self::Ready, Self::Running, Self::Parked];

    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::Ready => "ready",
            Self::Running => "running",
            Self::Parked => "parked",
        }
    }
}

/// One job as it was read, with everything that is possible right now.
pub(crate) struct Stand {
    pub(crate) state: AssistantJobState,
    pub(crate) revision: u64,
    pub(crate) lease_epoch: u64,
    /// None for finished work and for an attempt with an unknown outcome.
    pub(crate) phase: Option<Phase>,
    pub(crate) can_cancel: bool,
    pub(crate) can_steer: bool,
    pub(crate) can_pause: bool,
    pub(crate) can_resume: bool,
    /// The device whose approval started a WorkDriver job. Only its launch
    /// can start the worker again.
    pub(crate) origin: Option<DeviceId>,
    job: StoredJob,
    fence: Option<ContentDigest>,
    /// Identifies the pause of the owner, never a question of the job.
    pause: Option<String>,
}

impl Stand {
    fn new(job: StoredJob, now: Timestamp) -> Result<Self, HostError> {
        let state = job_state(&job, now)?;
        Ok(Self {
            state,
            revision: job.revision,
            lease_epoch: job.lease_epoch,
            phase: match state {
                AssistantJobState::Pending | AssistantJobState::Ready => Some(Phase::Ready),
                AssistantJobState::Running => Some(Phase::Running),
                AssistantJobState::Blocked => Some(Phase::Parked),
                AssistantJobState::OutcomeUnknown
                | AssistantJobState::Completed
                | AssistantJobState::Failed
                | AssistantJobState::TimedOut
                | AssistantJobState::Cancelled => None,
            },
            can_cancel: false,
            can_steer: false,
            can_pause: false,
            can_resume: false,
            origin: None,
            job,
            fence: None,
            pause: None,
        })
    }

    fn finished(&self) -> bool {
        is_terminal(self.job.job.state)
    }

    /// The time of a change. A job never moves back in time.
    fn now(&self) -> Timestamp {
        Timestamp::now().max(self.job.job.updated_at)
    }
}

/// The phase and lease epoch that the owner confirmed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Attempt {
    pub(crate) phase: Phase,
    pub(crate) lease_epoch: u64,
}

impl Attempt {
    fn is(self, stand: &Stand) -> bool {
        stand.phase == Some(self.phase) && stand.lease_epoch == self.lease_epoch
    }
}

/// What is known right after one change was tried.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Act {
    /// It was recorded, or the job had already ended by itself.
    Accepted,
    /// Provably nothing was changed.
    Refused,
    Unknown,
}

/// One earlier change, read again from its receipt.
pub(crate) struct Past<'a> {
    pub(crate) operation: Operation,
    pub(crate) work: &'a WorkId,
    pub(crate) cycle: bool,
    /// The epoch that the change named. A resumption released it.
    pub(crate) lease_epoch: u64,
    pub(crate) request: ContentDigest,
    /// The host recorded that the change was accepted.
    pub(crate) accepted: bool,
}

/// The jobs of one assistant. The caller holds the right to observe them, and
/// for each change exactly the right to that change.
pub(crate) struct Work<'a> {
    pub(crate) directory: &'a File,
    pub(crate) record: &'a PersonalUiaRecord,
    pub(crate) jobs: &'a JobStore,
    pub(crate) member: &'a dyn Fn(&DeviceId) -> Result<VerifiedUserMembership, HostError>,
}

impl Work<'_> {
    /// Read one approved WorkDriver job.
    pub(crate) fn driver(&self, work: &WorkId) -> Result<Stand, HostError> {
        for _ in 0..ATTEMPTS {
            let approved =
                ApprovedWorkDriver::read(self.directory, self.record, self.jobs, work, self.member)?;
            let origin = approved.origin_member.device.clone();
            let job = approved.job;
            let fence = match self.jobs.personal_driver_stop_review(&job) {
                Ok(fence) => fence,
                // The same row again means that it cannot be stopped at all.
                Err(SessionStoreError::JobApprovalMismatch { .. })
                    if self.jobs.get(work).is_ok_and(|current| current == job) =>
                {
                    None
                }
                Err(error) if moved(&error) => {
                    std::thread::sleep(RETRY);
                    continue;
                }
                Err(error) => return Err(error.into()),
            };
            let mut stand = Stand::new(job, Timestamp::now())?;
            stand.can_cancel = fence.is_some() && stand.phase.is_some();
            stand.fence = fence;
            stand.origin = Some(origin);
            // A damaged record must never prevent a stop.
            if let Ok(control) = read_control(self.jobs, work) {
                let open = control.open_instructions();
                stand.pause = owner_pause(self.jobs, &stand.job, &control);
                stand.can_resume = stand.pause.is_some();
                stand.can_pause = stand.phase == Some(Phase::Running) && !control.pause_pending();
                stand.can_steer = open < MAX_OPEN_INSTRUCTIONS
                    && (stand.can_resume
                        || matches!(stand.phase, Some(Phase::Ready | Phase::Running)))
                    && matches!(
                        WorkDriverRunInput::from_job(&stand.job),
                        Ok(WorkDriverRunInput::Goal(_))
                    );
            }
            return Ok(stand);
        }
        Err(HostError::Busy("The job is changing. Try again.".into()))
    }

    /// Read one cycle, which the caller found among the work of this
    /// assistant. It can only be stopped.
    pub(crate) fn cycle(&self, work: &WorkId) -> Result<Stand, HostError> {
        let mut stand = Stand::new(self.jobs.get(work)?, Timestamp::now())?;
        stand.can_cancel = stand.phase.is_some();
        Ok(stand)
    }

    pub(crate) fn stop(
        &self,
        work: &WorkId,
        attempt: Attempt,
        expires_at: Timestamp,
        request: &ContentDigest,
    ) -> Act {
        for _ in 0..ATTEMPTS {
            let Ok(stand) = self.driver(work) else {
                return Act::Refused;
            };
            if stand.finished() {
                return Act::Accepted;
            }
            let Some(fence) = stand.fence.filter(|_| attempt.is(&stand)) else {
                return Act::Refused;
            };
            match self
                .jobs
                .stop_personal_driver(work, fence, expires_at, &stop_request(&stand, request))
            {
                Ok(_) => return Act::Accepted,
                Err(error) if moved(&error) => std::thread::sleep(RETRY),
                Err(_) => return Act::Unknown,
            }
        }
        Act::Refused
    }

    /// The trigger is fenced first, so that no second admission can follow.
    pub(crate) fn stop_cycle(
        &self,
        instance_dir: &Path,
        trigger: &WorkId,
        work: &WorkId,
        attempt: Attempt,
        request: &ContentDigest,
    ) -> Act {
        let Ok(key) = trigger_key(self.record, trigger.clone()) else {
            return Act::Refused;
        };
        match self.cycle(work) {
            Ok(stand) if stand.finished() => return Act::Accepted,
            Ok(stand) if attempt.is(&stand) => {}
            _ => return Act::Refused,
        }
        let triggers = TriggerAdmissionStore::new(instance_dir);
        let Ok(current) = triggers.get(&key) else {
            return Act::Refused;
        };
        if let Some(current) = current
            && current.occurrence_id().as_ref() == Some(work)
        {
            let Some(revision) = current.fence.trigger_revision.checked_add(1) else {
                return Act::Refused;
            };
            let mut stopped = current.clone();
            stopped.due_at = None;
            stopped.fence.trigger_revision = revision;
            if triggers.replace(&current.fence, &stopped).is_err() {
                return Act::Unknown;
            }
        }
        // From here on something was changed, so a refusal proves nothing.
        let act = self.stop_fenced(work, attempt, request);
        if act == Act::Accepted && triggers.reconcile(&key, self.jobs).is_err() {
            tracing::warn!("work_control.trigger_not_reconciled");
        }
        act
    }

    fn stop_fenced(&self, work: &WorkId, attempt: Attempt, request: &ContentDigest) -> Act {
        for _ in 0..ATTEMPTS {
            let Ok(stand) = self.cycle(work) else {
                return Act::Unknown;
            };
            if stand.finished() {
                return Act::Accepted;
            }
            if !attempt.is(&stand) {
                return Act::Unknown;
            }
            match self
                .jobs
                .cancel_or_deny_blocked(work, &stop_request(&stand, request))
            {
                Ok(_) => return Act::Accepted,
                Err(error) if moved(&error) => std::thread::sleep(RETRY),
                Err(_) => return Act::Unknown,
            }
        }
        Act::Unknown
    }

    pub(crate) fn pause(&self, work: &WorkId, attempt: Attempt, request: ContentDigest) -> Act {
        let possible = |stand: &Stand| stand.can_pause;
        self.ask(work, attempt, possible, |control| {
            control.request_pause(request, attempt.lease_epoch)
        })
    }

    pub(crate) fn steer(
        &self,
        work: &WorkId,
        attempt: Attempt,
        request: ContentDigest,
        text: &str,
    ) -> Act {
        let possible = |stand: &Stand| stand.can_steer;
        self.ask(work, attempt, possible, |control| {
            control.instruct(request, attempt.lease_epoch, text.to_owned())
        })
    }

    /// Leave one request for the next safe point of the job.
    fn ask(
        &self,
        work: &WorkId,
        attempt: Attempt,
        possible: impl FnOnce(&Stand) -> bool,
        change: impl FnOnce(&mut DriverControlRecord) -> bool,
    ) -> Act {
        match self.driver(work) {
            Ok(stand) if stand.finished() => return Act::Accepted,
            Ok(stand) if attempt.is(&stand) && possible(&stand) => {}
            _ => return Act::Refused,
        }
        let Ok(Some(store)) = control_store(self.jobs) else {
            return Act::Refused;
        };
        let Ok(_lock) = store.lock(&control_lock(work)) else {
            return Act::Refused;
        };
        let Ok(mut control) = read_control(self.jobs, work) else {
            return Act::Refused;
        };
        if !change(&mut control) {
            return Act::Refused;
        }
        match write_control(&store, work, &control) {
            Ok(()) => Act::Accepted,
            Err(_) => Act::Unknown,
        }
    }

    /// Release a pause of the owner. A question of the job stays open.
    pub(crate) fn resume(&self, work: &WorkId, attempt: Attempt) -> Act {
        for _ in 0..ATTEMPTS {
            let Ok(stand) = self.driver(work) else {
                return Act::Refused;
            };
            if stand.finished() {
                return Act::Accepted;
            }
            let Some(pause) = stand.pause.as_deref().filter(|_| attempt.is(&stand)) else {
                return Act::Refused;
            };
            match self.jobs.unblock_reviewed(
                work,
                Some(pause),
                stand.now(),
                stand.job.scope.submitter().clone(),
                None,
            ) {
                Ok(_) => return Act::Accepted,
                Err(error) if moved(&error) => std::thread::sleep(RETRY),
                Err(_) => return Act::Unknown,
            }
        }
        Act::Refused
    }

    /// What became of an earlier change, with the revision of its job. This
    /// reads only and never repeats the change.
    pub(crate) fn outcome(&self, past: &Past<'_>) -> Result<(Outcome, Option<u64>), HostError> {
        let job = match self.jobs.get(past.work) {
            Ok(job) => job,
            Err(SessionStoreError::JobNotFound { .. }) => return Ok((Outcome::Unconfirmed, None)),
            Err(error) => return Err(error.into()),
        };
        let finished = is_terminal(job.job.state);
        let outcome = match past.operation {
            // Started work has its own durable record.
            Operation::Admit => return Err(HostError::Revoked),
            Operation::Cancel => {
                let ours = job
                    .cancellation
                    .as_ref()
                    .is_some_and(|stop| stop.reason == stop_reason(&past.request));
                match (finished, ours) {
                    (true, true) if self.stopped(&job, past) => Outcome::Cancelled,
                    (true, true) => Outcome::Requested,
                    (true, false) => Outcome::AlreadyTerminal,
                    (false, _) => Outcome::Unconfirmed,
                }
            }
            Operation::Pause => {
                let control = read_control(self.jobs, past.work)?;
                match control
                    .pause()
                    .filter(|pause| pause.request == past.request)
                    .map(|pause| pause.taken_epoch)
                {
                    _ if finished => Outcome::AlreadyTerminal,
                    None => Outcome::Unconfirmed,
                    Some(None) => Outcome::Requested,
                    Some(Some(taken)) if job.lease_epoch != taken => Outcome::Paused,
                    Some(Some(_)) => match Stand::new(job.clone(), Timestamp::now())?.phase {
                        // Released again, but not claimed yet.
                        Some(Phase::Ready) => Outcome::Paused,
                        Some(Phase::Running) => Outcome::Requested,
                        Some(Phase::Parked)
                            if owner_pause(self.jobs, &job, &control).is_some() =>
                        {
                            Outcome::Paused
                        }
                        Some(Phase::Parked) | None => Outcome::Unconfirmed,
                    },
                }
            }
            Operation::Resume => match (past.accepted, finished) {
                (true, _) if job.lease_epoch > past.lease_epoch => Outcome::Resumed,
                (_, true) => Outcome::AlreadyTerminal,
                (true, false) if job.job.state == harw_job_runtime::JobState::Ready => {
                    Outcome::Requested
                }
                _ => Outcome::Unconfirmed,
            },
            Operation::Steer => {
                let control = read_control(self.jobs, past.work)?;
                match control
                    .instruction(&past.request)
                    .map(|entry| entry.delivered_at.is_some())
                {
                    Some(true) => Outcome::Delivered,
                    _ if finished => Outcome::AlreadyTerminal,
                    Some(false) => Outcome::Requested,
                    None => Outcome::Unconfirmed,
                }
            }
        };
        Ok((outcome, Some(job.revision)))
    }

    /// Whether the work behind a cancelled job has provably ended. Only a stop
    /// of a claimed attempt advances the epoch, and its worker may still run.
    fn stopped(&self, job: &StoredJob, past: &Past<'_>) -> bool {
        if past.cycle {
            return job.lease_epoch == 0;
        }
        job.lease_epoch == past.lease_epoch
            || crate::chat_work_driver::worker_gone(self.jobs, past.work).unwrap_or(false)
    }
}

/// Provably nothing was written, so the job may be read again.
fn moved(error: &SessionStoreError) -> bool {
    matches!(
        error,
        SessionStoreError::JobApprovalMismatch { .. }
            | SessionStoreError::JobLockContended { .. }
            | SessionStoreError::JobNotCancellable { .. }
            | SessionStoreError::JobAlreadyTerminal { .. }
            | SessionStoreError::JobNotBlocked { .. }
    )
}

/// Names the request, so that its receipt can prove this stop later.
fn stop_reason(request: &ContentDigest) -> String {
    format!("Stopped by the owner from the conversation, request {request}")
}

fn stop_request(stand: &Stand, request: &ContentDigest) -> CancelRequest {
    CancelRequest {
        cancelled_at: stand.now(),
        cancelled_by: stand.job.scope.submitter().clone(),
        reason: stop_reason(request),
    }
}

fn control_store(jobs: &JobStore) -> Result<Option<RecordStore<StoredJob>>, StoreError> {
    RecordStore::open_existing_ambient(jobs.root())
}

/// Not the lock of the job, which a heartbeat needs.
fn control_lock(work: &WorkId) -> String {
    format!("{CONTROL}-{}", work.as_str())
}

/// An absent record is an empty one. A damaged record is an error.
fn read_control(jobs: &JobStore, work: &WorkId) -> Result<DriverControlRecord, HostError> {
    let damaged = || HostError::Storage("The control record of a job is unreadable".into());
    let bytes = match control_store(jobs).map_err(|_| damaged())? {
        Some(store) => store
            .read_sidecar(CONTROL, work.as_str())
            .map_err(|_| damaged())?,
        None => None,
    };
    let Some(bytes) = bytes else {
        return Ok(DriverControlRecord::new(work.clone()));
    };
    if bytes.len() > MAX_CONTROL_BYTES {
        return Err(damaged());
    }
    serde_json::from_slice::<DriverControlRecord>(&bytes)
        .ok()
        .filter(|control| control.belongs_to(work))
        .ok_or_else(damaged)
}

/// The caller holds [`control_lock`].
fn write_control(
    store: &RecordStore<StoredJob>,
    work: &WorkId,
    control: &DriverControlRecord,
) -> Result<(), HostError> {
    let failed = || HostError::Storage("The control record of a job was not written".into());
    let bytes = serde_json::to_vec(control).map_err(|_| failed())?;
    if bytes.len() > MAX_CONTROL_BYTES {
        return Err(failed());
    }
    store
        .write_sidecar_checked::<StoreError>(CONTROL, work.as_str(), &bytes, || Ok(()))
        .map_err(|_| failed())
}

/// The pause of the owner that holds this job. All three must agree: the job
/// is parked, its question is the one of a pause, and the record names the
/// claim that parked it. A model that asks the same text has no such record.
fn owner_pause(
    jobs: &JobStore,
    job: &StoredJob,
    control: &DriverControlRecord,
) -> Option<String> {
    let taken = control.pause()?.taken_epoch?;
    let pause = jobs.work_driver_pause(job).ok()??;
    let state: WorkDriverState = serde_json::from_slice(&pause.checkpoint).ok()?;
    (state.paused_question.as_deref() == Some(OWNER_PAUSE)
        && state.paused_lease_epoch == Some(taken))
    .then_some(pause.approval_id)
}

/// Whether the owner holds this parked job. Any doubt is a no.
pub(super) fn is_owner_pause(jobs: &JobStore, job: &StoredJob) -> bool {
    read_control(jobs, &job.job.id)
        .is_ok_and(|control| owner_pause(jobs, job, &control).is_some())
}

/// Take the waiting requests of the owner before the next round of the claim
/// `token`. They are marked durably first, so each one is used at most once.
/// If that fails, nothing is taken. Blocking.
///
/// `question_pending` is true while a worker waits for an answer. Resuming a
/// pause would answer it, so the pause then waits.
pub(crate) fn safe_point(
    jobs: &JobStore,
    token: &LeaseToken,
    question_pending: bool,
) -> SafePoint {
    take(jobs, token, question_pending).unwrap_or_default()
}

fn take(jobs: &JobStore, token: &LeaseToken, question_pending: bool) -> Option<SafePoint> {
    let work = &token.work_id;
    let store = control_store(jobs).ok()??;
    // Most jobs have no record. They need no lock.
    store.read_sidecar(CONTROL, work.as_str()).ok()??;
    let _lock = store.lock(&control_lock(work)).ok()?;
    let mut control = read_control(jobs, work).ok()?;
    let point = control.reach(token.epoch, question_pending, Timestamp::now());
    if point != SafePoint::default() {
        write_control(&store, work, &control).ok()?;
    }
    Some(point)
}

#[cfg(test)]
mod tests {
    use harw_job_runtime::{
        Budget, Job, JobClaim, JobKind, JobOutcome, JobScope, JobState, RetryPolicy,
    };
    use harw_ops::work_driver::{
        WORK_DRIVER_INPUT_SCHEMA_VERSION, WORK_DRIVER_JOB_KIND, WORK_DRIVER_STATE_SCHEMA_VERSION,
        WorkDriverCaller, write_state_sidecar,
    };
    use harw_protocol::uia::{
        AssistantInstanceId, AssistantInstanceKey, AssistantScope, DefinitionRef,
    };
    use harw_session_host::uia_catalog::PersonalUiaModelRoute;
    use harw_session_store::{ClaimRequest, CompleteRequest, RenewalRequest};
    use harw_tui::WorkDriverLaunchPhase;
    use harw_types::{ApprovalActor, IngressSurface, ModelId, NodeId, ProviderId, TenantId};
    use jiff::SignedDuration;

    use super::*;
    use crate::personal_uia_capabilities::{DetachedOrigin, origin};

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    /// One approved and linked job of an assistant, without a worker process.
    struct Fixture {
        temp: tempfile::TempDir,
        directory: File,
        record: PersonalUiaRecord,
        owner: VerifiedUserMembership,
        jobs: JobStore,
        work: WorkId,
    }

    impl Fixture {
        fn new() -> TestResult<Self> {
            let temp = tempfile::tempdir()?;
            let home = temp.path().join("home");
            let profile_name = harw_home::active_profile_name(&home);
            let jobs = JobStore::new(&harw_home::profile_dir(&home, &profile_name)?);
            let workspace = temp.path().join("workspace");
            std::fs::create_dir(&workspace)?;
            harw_home::trust::trust_project(&home, &workspace)?;
            let directory = File::open(temp.path())?;
            let tenant = TenantId::try_from_str("fixture-tenant")?;
            let owner = VerifiedUserMembership {
                user_id: "fixture-owner".into(),
                tenant: tenant.clone(),
                device: DeviceId::try_from_str("origin")?,
                node: NodeId::try_from_str("origin-node")?,
                key_fingerprint: [6; 32],
                issued_revision: 1,
            };
            let node = NodeId::try_from_str("coordinator")?;
            let record = PersonalUiaRecord {
                created_at: None,
                lifecycle: Default::default(),
                profile_policy: None,
                instance: AssistantInstanceKey {
                    instance_id: AssistantInstanceId::parse("personal")?,
                    scope: AssistantScope {
                        issuer: node.clone(),
                        issuer_key_fingerprint: [1; 32],
                        tenant,
                        user_id: owner.user_id.clone(),
                    },
                },
                coordinator_node: node,
                coordinator_key: [1; 32],
                canonical_session: SessionId::new(),
                definition: DefinitionRef {
                    id: "fixture.personal@1".into(),
                    revision: NonZeroU64::MIN,
                    digest: ContentDigest::of(b"definition"),
                },
                config_revision: NonZeroU64::MIN,
                model_route: Some(PersonalUiaModelRoute {
                    provider: ProviderId::try_from_str("fixture-provider")?,
                    model: ModelId::try_from_str("fixture-model")?,
                }),
            };
            let link = origin::WorkOrigin::new(&record, SessionId::new(), &home, &workspace)?;
            let detached = DetachedOrigin {
                device: owner.device.clone(),
                owner: owner_fingerprint(&owner)?,
                work: link,
                endpoint: ContentDigest::of(b"approved provider endpoint"),
            };
            let work =
                WorkId::from_str(format!("work-driver-{}", ContentDigest::of(b"controlled")));
            origin::publish(&directory, &record, &detached.work)?;
            crate::chat_work_driver::bind_personal_route(&home, &profile_name, &work, &detached)?;
            crate::chat_work_driver::personal_launcher(&home, profile_name, &workspace)(
                &work,
                WorkDriverLaunchPhase::Prepare,
            )?;
            origin::link_job(&directory, &detached.work, &work)?;
            let now = Timestamp::now();
            let mut job = Job::new(
                work.clone(),
                JobKind::Custom(WORK_DRIVER_JOB_KIND.to_owned()),
                Budget::unbounded(),
                RetryPolicy {
                    max_attempts: 1,
                    base_delay: SignedDuration::from_secs(1),
                    factor: 1.0,
                    max_delay: SignedDuration::from_secs(1),
                    jitter: 0.0,
                },
                now,
            );
            job.mark_ready(now)?;
            let sandbox = harw_runtime::root_sandbox(harw_runtime::EntryKind::Tui, &workspace)?;
            let local = crate::runtime_entry::local_principal(IngressSurface::Tui);
            jobs.admit(&StoredJob {
                job,
                scope: JobScope::new(
                    sandbox.workspace().tenant().clone(),
                    sandbox.workspace().workspace().clone(),
                    ApprovalActor::Operator {
                        id: local.id().to_owned(),
                    },
                ),
                input: json!({
                    "schema_version": WORK_DRIVER_INPUT_SCHEMA_VERSION,
                    "requested_by": local.id(),
                    "orchestrator_role": "user-interface",
                    "spec": WorkDriverCaller::uia_default_spec(),
                    "goal_id": "private goal",
                    "admitted_launch_digest": jobs
                        .work_driver_launch_digest(&work)?
                        .ok_or("fixture launch absent")?,
                }),
                submitted_at: now,
                not_before: now,
                lease: None,
                lease_epoch: 0,
                completion: None,
                cancellation: None,
                revision: 0,
                trace: None,
            })?;
            Ok(Self {
                temp,
                directory,
                record,
                owner,
                jobs,
                work,
            })
        }

        fn with<T>(&self, run: impl FnOnce(&Work<'_>) -> T) -> T {
            run(&Work {
                directory: &self.directory,
                record: &self.record,
                jobs: &self.jobs,
                member: &|_| Ok(self.owner.clone()),
            })
        }

        fn stand(&self) -> Result<Stand, HostError> {
            self.with(|work| work.driver(&self.work))
        }

        fn attempt(&self) -> TestResult<Attempt> {
            let stand = self.stand()?;
            Ok(Attempt {
                phase: stand.phase.ok_or("the job has ended")?,
                lease_epoch: stand.lease_epoch,
            })
        }

        fn stop(&self, attempt: Attempt, request: &ContentDigest) -> Act {
            self.with(|work| work.stop(&self.work, attempt, Timestamp::MAX, request))
        }

        fn outcome(
            &self,
            operation: Operation,
            request: ContentDigest,
            lease_epoch: u64,
        ) -> Result<Outcome, HostError> {
            self.with(|work| {
                work.outcome(&Past {
                    operation,
                    work: &self.work,
                    cycle: false,
                    lease_epoch,
                    request,
                    accepted: true,
                })
            })
            .map(|(outcome, _)| outcome)
        }

        fn claim(&self) -> TestResult<JobClaim> {
            Ok(self.jobs.claim(
                &self.work,
                &ClaimRequest {
                    worker_id: "fixture-worker".into(),
                    lease_ttl: SignedDuration::from_secs(60),
                    now: Timestamp::now(),
                },
            )?)
        }

        /// What the worker does when it waits for the owner.
        fn park(&self, claim: &JobClaim, question: &str) -> TestResult {
            let now = Timestamp::now();
            let state = serde_json::from_value(json!({
                "schema_version": WORK_DRIVER_STATE_SCHEMA_VERSION,
                "work_id": self.work,
                "iteration": 0,
                "updated_at": now,
                "paused_lease_epoch": claim.token.epoch,
                "paused_question": question,
            }))?;
            write_state_sidecar(&self.jobs, &claim.token, &state)?;
            self.jobs.complete(
                &self.work,
                &CompleteRequest {
                    token: claim.token.clone(),
                    completed_at: now,
                    outcome: JobOutcome::Blocked {
                        reason: question.to_owned(),
                    },
                },
            )?;
            Ok(())
        }

        fn launch_lock(&self) -> TestResult<harw_job_store::RecordLock> {
            let store = control_store(&self.jobs)?.ok_or("job store")?;
            Ok(store.lock(&format!("local-launch-{}", self.work.as_str()))?)
        }
    }

    fn request(name: &str) -> ContentDigest {
        ContentDigest::of(name.as_bytes())
    }

    #[test]
    fn unclaimed_and_parked_work_is_stopped_at_once() -> TestResult {
        let host = Fixture::new()?;
        let ready = host.attempt()?;
        assert_eq!((ready.phase, ready.lease_epoch), (Phase::Ready, 0));
        assert!(host.stand()?.can_cancel);
        assert_eq!(host.stop(ready, &request("stop")), Act::Accepted);
        let cancel = |id, epoch| host.outcome(Operation::Cancel, request(id), epoch);
        assert_eq!(cancel("stop", 0)?, Outcome::Cancelled);
        // Somebody else ended it from the view of another request.
        assert_eq!(host.stop(ready, &request("late")), Act::Accepted);
        assert_eq!(cancel("late", 0)?, Outcome::AlreadyTerminal);
        assert!(!host.stand()?.can_cancel);

        let host = Fixture::new()?;
        host.park(&host.claim()?, "Which offer?")?;
        let parked = host.attempt()?;
        assert_eq!((parked.phase, parked.lease_epoch), (Phase::Parked, 1));
        assert_eq!(host.stop(parked, &request("stop")), Act::Accepted);
        assert_eq!(
            host.outcome(Operation::Cancel, request("stop"), 1)?,
            Outcome::Cancelled
        );
        Ok(())
    }

    #[test]
    fn a_running_stop_stays_requested_until_its_worker_is_gone() -> TestResult {
        let host = Fixture::new()?;
        let worker = host.launch_lock()?;
        let before = host.attempt()?;
        let claim = host.claim()?;
        // A new claim is another attempt than the confirmed one.
        assert_eq!(host.stop(before, &request("old")), Act::Refused);
        assert_eq!(host.jobs.get(&host.work)?.job.state, JobState::Running);
        let running = host.attempt()?;
        // A heartbeat keeps the attempt.
        host.jobs.renew(&RenewalRequest {
            token: claim.token.clone(),
            now: Timestamp::now(),
        })?;
        assert_eq!(host.attempt()?, running);
        assert_eq!(host.stop(running, &request("stop")), Act::Accepted);
        let outcome = || host.outcome(Operation::Cancel, request("stop"), running.lease_epoch);
        assert_eq!(outcome()?, Outcome::Requested);
        drop(worker);
        assert_eq!(outcome()?, Outcome::Cancelled);
        Ok(())
    }

    #[test]
    fn an_unproven_stop_stays_unconfirmed() -> TestResult {
        let host = Fixture::new()?;
        for accepted in [false, true] {
            let (outcome, revision) = host.with(|work| {
                work.outcome(&Past {
                    operation: Operation::Cancel,
                    work: &host.work,
                    cycle: false,
                    lease_epoch: 0,
                    request: request("lost"),
                    accepted,
                })
            })?;
            assert_eq!(outcome, Outcome::Unconfirmed);
            assert!(revision.is_some());
        }
        Ok(())
    }

    #[test]
    fn a_pause_holds_the_job_until_the_owner_resumes_it() -> TestResult {
        let host = Fixture::new()?;
        assert!(!host.stand()?.can_pause);
        let claim = host.claim()?;
        let running = host.attempt()?;
        let pause = |id| host.with(|work| work.pause(&host.work, running, request(id)));
        assert_eq!(pause("pause"), Act::Accepted);
        assert_eq!(pause("again"), Act::Refused);
        let paused = || host.outcome(Operation::Pause, request("pause"), 1);
        assert_eq!(paused()?, Outcome::Requested);
        // The worker of this claim takes it once, and not over a question.
        assert!(!safe_point(&host.jobs, &claim.token, true).pause);
        assert!(safe_point(&host.jobs, &claim.token, false).pause);
        assert!(!safe_point(&host.jobs, &claim.token, false).pause);
        assert_eq!(paused()?, Outcome::Requested);
        host.park(&claim, OWNER_PAUSE)?;
        assert_eq!(paused()?, Outcome::Paused);
        let stand = host.stand()?;
        assert!(stand.can_resume && stand.can_steer && stand.can_cancel && !stand.can_pause);
        assert!(is_owner_pause(&host.jobs, &host.jobs.get(&host.work)?));

        let held = host.attempt()?;
        assert_eq!(host.with(|work| work.resume(&host.work, held)), Act::Accepted);
        let resumed = || host.outcome(Operation::Resume, request("resume"), held.lease_epoch);
        assert_eq!(resumed()?, Outcome::Requested);
        let next = host.claim()?;
        assert_eq!(resumed()?, Outcome::Resumed);
        assert!(!safe_point(&host.jobs, &next.token, false).pause);
        assert_eq!(paused()?, Outcome::Paused);
        Ok(())
    }

    #[test]
    fn a_question_with_the_same_text_is_not_released() -> TestResult {
        let host = Fixture::new()?;
        host.park(&host.claim()?, OWNER_PAUSE)?;
        let stand = host.stand()?;
        assert!(!stand.can_resume && !stand.can_steer);
        let parked = host.attempt()?;
        assert_eq!(host.with(|work| work.resume(&host.work, parked)), Act::Refused);
        let job = host.jobs.get(&host.work)?;
        assert_eq!(job.job.state, JobState::Blocked);
        assert!(!is_owner_pause(&host.jobs, &job));
        Ok(())
    }

    #[test]
    fn an_instruction_reaches_the_job_once() -> TestResult {
        let host = Fixture::new()?;
        let ready = host.attempt()?;
        let steer = |id, text| host.with(|work| work.steer(&host.work, ready, request(id), text));
        assert_eq!(steer("one", "Leave out travel"), Act::Accepted);
        let outcome = || host.outcome(Operation::Steer, request("one"), 0);
        assert_eq!(outcome()?, Outcome::Requested);
        let claim = host.claim()?;
        // Without a durable mark the text is not handed out.
        let store = control_store(&host.jobs)?.ok_or("job store")?;
        let lock = store.lock(&control_lock(&host.work))?;
        assert!(safe_point(&host.jobs, &claim.token, false) == SafePoint::default());
        assert_eq!(outcome()?, Outcome::Requested);
        drop(lock);
        let point = safe_point(&host.jobs, &claim.token, false);
        assert_eq!(point.instructions, ["Leave out travel"]);
        assert_eq!(outcome()?, Outcome::Delivered);
        assert!(safe_point(&host.jobs, &claim.token, false) == SafePoint::default());
        Ok(())
    }

    #[test]
    fn a_damaged_control_record_never_prevents_a_stop() -> TestResult {
        let host = Fixture::new()?;
        let store = control_store(&host.jobs)?.ok_or("job store")?;
        store.write_sidecar(CONTROL, host.work.as_str(), b"{}")?;
        let stand = host.stand()?;
        assert!(stand.can_cancel && !stand.can_steer && !stand.can_pause);
        assert!(host.outcome(Operation::Steer, request("one"), 0).is_err());
        assert_eq!(host.stop(host.attempt()?, &request("stop")), Act::Accepted);
        assert!(host.temp.path().is_dir());
        Ok(())
    }
}
