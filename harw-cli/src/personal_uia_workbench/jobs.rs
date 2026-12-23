//! One occurrence = one existing trigger outbox and one private JobStore job.
//! The runtime directory belongs to the mounted instance. Ordinary profile
//! workers cannot accidentally take a personal job or read its result.
//! Job metadata contains opaque commitments only. A terminal result is
//! sealed before JobStore completion and can be replayed after a lost ACK.

use std::{
    fs::File,
    num::NonZeroU64,
    os::unix::fs::MetadataExt as _,
    path::{Path, PathBuf},
    time::Duration,
};

use data_encoding::BASE64URL_NOPAD;
use harw_job_runtime::{
    Budget, BudgetUsage, Job, JobKind, JobOutcome, JobScope, JobState, LeaseToken, RetryPolicy,
    StoredJob,
};
use harw_ops::workbench::agenda::{
    Action, Entry, Gap, Observation, ResearchStep, Reservation, SetupScope,
};
use harw_session_host::HostError;
use harw_session_store::{
    CancelRequest, ClaimRequest, CompleteRequest, JobStore, SessionStoreError,
    TriggerAdmissionStore, TriggerFence, TriggerSchedule,
};
use harw_types::{ApprovalActor, ContentDigest, WorkId, WorkspaceId};
use jiff::{SignedDuration, Timestamp};
use serde_json::json;
use zeroize::Zeroizing;

use crate::{
    personal_uia_cycle::trigger_key,
    personal_uia_memory::custody,
    personal_uia_provision::{open_private, private_child},
};

use super::{
    Owner, digest,
    research::{self, pipeline::Call},
    unavailable,
};

mod cancellation;
#[cfg(test)]
pub(crate) use cancellation::reserve_for_restart;
const ROOT: &str = "notebook-runtime";
const LEASE: SignedDuration = SignedDuration::from_secs(45);
/// Ends an extended setup check while its lease still holds.
const SETUP_LIMIT: Duration = Duration::from_secs(35);
const RESULT_PURPOSE: &str = "workbench-result";

pub(super) struct Attempt {
    pub(super) reservation: Reservation,
    pub(super) epoch: NonZeroU64,
    token: LeaseToken,
    started_at: Timestamp,
    previous_wall: SignedDuration,
    /// Measured tokens of a model call. The job record has no word for unknown
    /// use, the result of a wake does.
    pub(super) tokens: u64,
}

pub(super) struct Receipt {
    pub(super) work_id: WorkId,
    pub(super) completed_at: Timestamp,
    pub(super) observation: Observation,
}

/// The extended checks of one claimed attempt. They ask the service manager,
/// read the device registry and may send one request, so they only run after
/// every guard of the owner and the notebook was released.
pub(super) struct SetupCheck {
    home: PathBuf,
    profile: String,
    receipt: ContentDigest,
    scope: SetupScope,
    grant_end: Timestamp,
    user_id: String,
}

impl SetupCheck {
    pub(super) async fn observe(self) -> Observation {
        let check = tokio::task::spawn_blocking(move || {
            crate::setup_cmd::extended_health(
                &self.home,
                &self.profile,
                self.receipt,
                &self.scope,
                self.grant_end,
                &self.user_id,
            )
        });
        match tokio::time::timeout(SETUP_LIMIT, check).await {
            Ok(Ok(Ok(snapshot))) => Observation::Setup(snapshot),
            Ok(Ok(Err(_))) => Observation::Unavailable(Gap::Refused),
            Ok(Err(_)) => Observation::Unavailable(Gap::Interrupted),
            Err(_) => Observation::Unavailable(Gap::Timeout),
        }
    }
}

pub(super) enum Step {
    Fetch(Attempt, research::Started),
    /// The claimed attempt of an extended setup check.
    Setup(Attempt, Box<SetupCheck>),
    /// The claimed attempt of a wake. Its result comes from `wake.rs`.
    Think(Attempt),
    /// The claimed attempt of one step of a topic research.
    Research(Attempt, Box<Call>),
    Committed(Receipt),
    Waiting,
    Cancelled,
}

struct Occurrence {
    triggers: TriggerAdmissionStore,
    jobs: JobStore,
    schedule: TriggerSchedule,
    draft: StoredJob,
}

fn runtime_root(owner: &Owner<'_>) -> Result<std::path::PathBuf, HostError> {
    let dir = private_child(owner.dir, ROOT)?;
    let path = owner.target.instance_dir().join(ROOT);
    let from_path = open_private(&path)?;
    if (dir.metadata()?.dev(), dir.metadata()?.ino())
        != (from_path.metadata()?.dev(), from_path.metadata()?.ino())
    {
        return Err(HostError::Revoked);
    }
    Ok(path)
}

/// The trigger outbox owns one approved occurrence. A new anchor gets its
/// own one-shot key, so prior outbox receipts remain independently
/// reconcilable and the same intent cannot move when the clock advances.
fn occurrence_digest(
    scope: ContentDigest,
    row: &Entry,
    reserved: Reservation,
) -> Result<ContentDigest, HostError> {
    // A topic research has several jobs on one calendar date. Each step is
    // reserved later than the one before it.
    if row.plan.surveys() {
        return digest(&(
            "harw.personal-uia.notebook.research-step/v1",
            scope,
            &row.plan.id,
            row.approval,
            reserved.due_at,
            reserved.reserved_at,
        ));
    }
    match (row.occurrence_key(), &row.plan.recurrence) {
        // One schedule and anchor is one job, whatever its revision or delay.
        // The approval separates a later schedule that reuses the ID.
        (Some(key), Some(_)) => digest(&(
            "harw.personal-uia.notebook.recurring-occurrence/v1",
            scope,
            key,
            row.approval,
        )),
        // Work in flight before an update depends on these exact bytes.
        (None, None) => digest(&(
            "harw.personal-uia.notebook.occurrence/v1",
            scope,
            &row.plan.id,
            reserved.revision,
            reserved.due_at,
        )),
        _ => Err(HostError::Revoked),
    }
}

fn schedule(owner: &Owner<'_>, row: &Entry) -> Result<TriggerSchedule, HostError> {
    let reserved = row.reservation.ok_or_else(unavailable)?;
    let key = occurrence_digest(owner.scope, row, reserved)?;
    let key = trigger_key(owner.record, WorkId::from_str(format!("notebook-{key}")))?;
    Ok(TriggerSchedule {
        key,
        fence: TriggerFence {
            owner_epoch: owner.epoch.get(),
            grant_revision: row.binding.grant_revision.get(),
            trigger_revision: 1,
        },
        source: row.plan.source.receipt,
        source_revision: row.plan.source.revision,
        approval: row.approval,
        due_at: Some(reserved.due_at),
    })
}

fn job(
    schedule: &TriggerSchedule,
    scope: ContentDigest,
    actor: ContentDigest,
    reserved: Reservation,
    action: &Action,
) -> Result<StoredJob, HostError> {
    let research = matches!(action, Action::Research { .. });
    let surveys = matches!(action, Action::Survey { .. });
    let thinks = matches!(action, Action::Briefing { .. } | Action::Reflect { .. });
    // Every other setup check keeps the exact job of earlier versions.
    let online = matches!(
        action,
        Action::SetupHealth {
            scope: Some(scope),
            ..
        } if scope.online_update_check
    );
    let mut job = Job::new(
        schedule.occurrence_id().ok_or_else(unavailable)?,
        JobKind::Custom(
            match action {
                Action::Research { .. } => "personal-uia.researcher-web",
                Action::Reminder | Action::PersonaAnniversary { .. } => "personal-uia.reminder",
                Action::SetupHealth { .. } => "personal-uia.setup-health",
                Action::Briefing { .. } | Action::Reflect { .. } => "personal-uia.wake",
                Action::Survey { .. } => "personal-uia.research",
            }
            .into(),
        ),
        Budget {
            // The scheduler reserves the upper bound of a wake and of a step.
            max_tokens: (!thinks && !surveys).then_some(0),
            max_wall: Some(if research {
                LEASE
            } else {
                LEASE.saturating_add(LEASE)
            }),
            max_tool_calls: Some(u32::from(research || surveys || online)),
        },
        RetryPolicy::try_new(
            // Neither a request nor a model call is ever repeated.
            if research || thinks || surveys || online {
                1
            } else {
                2
            },
            SignedDuration::from_secs(1),
            2.0,
            SignedDuration::from_secs(5),
        )
        .map_err(|_| unavailable())?,
        reserved.reserved_at,
    );
    job.mark_ready(reserved.reserved_at)
        .map_err(|_| unavailable())?;
    Ok(StoredJob {
        job,
        scope: JobScope::new(
            schedule.key.tenant.clone(),
            WorkspaceId::from_str(format!("notebook-{scope}")),
            ApprovalActor::Operator {
                id: format!("notebook-{actor}"),
            },
        ),
        input: json!({
            "version": 1,
            "effect": digest(&("harw.personal-uia.notebook.job/v1", schedule, reserved, scope, actor))?,
        }),
        submitted_at: reserved.reserved_at,
        not_before: reserved.due_at,
        lease: None,
        lease_epoch: 0,
        completion: None,
        cancellation: None,
        revision: 0,
        trace: None,
    })
}

fn current_schedule(
    root: &Path,
    expected: TriggerSchedule,
) -> Result<(TriggerAdmissionStore, JobStore, TriggerSchedule), HostError> {
    let triggers = TriggerAdmissionStore::new(root);
    let jobs = JobStore::new(root);
    let previous = triggers.get(&expected.key).map_err(|_| unavailable())?;
    let Some(previous) = previous else {
        return Ok((triggers, jobs, expected));
    };
    let mut restored = expected.clone();
    restored.fence.owner_epoch = previous.fence.owner_epoch;
    restored.fence.trigger_revision = previous.fence.trigger_revision;
    if previous != restored || previous.fence.owner_epoch > expected.fence.owner_epoch {
        return Err(HostError::Revoked);
    }
    // A previous owner may have durably admitted this exact job before a
    // restart. Preserve its WorkId and immutable request. Only an unadmitted
    // old intent may be fenced and reissued under the live owner epoch.
    if previous.fence.owner_epoch < expected.fence.owner_epoch {
        let work = previous.occurrence_id().ok_or_else(unavailable)?;
        match jobs.get(&work) {
            Ok(_) => {}
            Err(SessionStoreError::JobNotFound { .. }) => {
                let mut next = expected;
                next.fence.trigger_revision = previous
                    .fence
                    .trigger_revision
                    .checked_add(1)
                    .ok_or_else(unavailable)?;
                triggers
                    .replace(&previous.fence, &next)
                    .map_err(|_| unavailable())?;
                restored = next;
            }
            Err(_) => return Err(unavailable()),
        }
    }
    Ok((triggers, jobs, restored))
}

impl Occurrence {
    fn open(owner: &Owner<'_>, row: &Entry) -> Result<Self, HostError> {
        let root = runtime_root(owner)?;
        let (triggers, jobs, schedule) = current_schedule(&root, schedule(owner, row)?)?;
        let draft = job(
            &schedule,
            owner.scope,
            row.binding.digest,
            row.reservation.ok_or_else(unavailable)?,
            &row.plan.action,
        )?;
        Ok(Self {
            triggers,
            jobs,
            schedule,
            draft,
        })
    }

    fn admit(&self, now: Timestamp) -> Result<StoredJob, HostError> {
        self.triggers
            .create_or_verify(&self.schedule)
            .map_err(|_| unavailable())?;
        // Also clears an interrupted replacement's old, unadmitted intent.
        self.triggers
            .reconcile(&self.schedule.key, &self.jobs)
            .map_err(|_| unavailable())?;
        let occurrence = self
            .triggers
            .commit_due(&self.schedule, &self.draft, now)
            .map_err(|_| unavailable())?;
        if let Some(claim) = self
            .triggers
            .claim(&self.schedule, &occurrence)
            .map_err(|_| unavailable())?
        {
            claim
                .admit_or_reconcile(&self.jobs, &self.draft)
                .map_err(|_| unavailable())?;
        }
        let stored = self
            .jobs
            .get(occurrence.work_id())
            .map_err(|_| unavailable())?;
        self.validate(&stored)?;
        Ok(stored)
    }

    fn validate(&self, stored: &StoredJob) -> Result<(), HostError> {
        if stored.job.id != self.draft.job.id
            || stored.scope != self.draft.scope
            || stored.job.kind != self.draft.job.kind
            || stored.job.budget != self.draft.job.budget
            || stored.job.retry != self.draft.job.retry
            || stored.submitted_at != self.draft.submitted_at
            || stored.job.created_at != self.draft.job.created_at
            || stored.input != self.draft.input
        {
            return Err(HostError::Revoked);
        }
        Ok(())
    }

    /// Charge the one web request of this job and start it under the live
    /// lease and owner.
    fn request<T>(
        &self,
        owner: &Owner<'_>,
        row: &Entry,
        attempt: &Attempt,
        start: impl FnOnce() -> Result<T, Gap>,
    ) -> Result<Result<T, Gap>, HostError> {
        let work = &self.draft.job.id;
        self.jobs
            .record_usage(
                work,
                &attempt.token,
                &BudgetUsage {
                    tool_calls: 1,
                    ..BudgetUsage::default()
                },
            )
            .map_err(|_| unavailable())?;
        self.jobs
            .with_admitted_endpoint_attempt(
                work,
                1,
                attempt.token.epoch,
                attempt.token.endpoint_commitment(),
                |live| {
                    self.validate(live)?;
                    owner.require_live(row.plan.expires_at)?;
                    Ok::<_, HostError>(start())
                },
            )
            .map_err(|_| unavailable())?
            .ok_or(HostError::Revoked)?
    }

    fn context(&self, completed_at: Timestamp) -> Result<Vec<u8>, HostError> {
        serde_json::to_vec(&(
            "harw.personal-uia.notebook.receipt/v1",
            &self.draft.job.id,
            &self.draft.input,
            &self.draft.scope,
            completed_at,
        ))
        .map_err(|_| unavailable())
    }

    fn complete(
        &self,
        dir: &File,
        attempt: &Attempt,
        observation: Observation,
        deadline: Timestamp,
    ) -> Result<Receipt, HostError> {
        let now = Timestamp::now();
        if now < attempt.started_at || now >= deadline || self.draft.job.id != attempt.token.work_id
        {
            return Err(HostError::Revoked);
        }
        let usage = BudgetUsage {
            tokens: attempt.tokens,
            wall: attempt
                .previous_wall
                .saturating_add(now.duration_since(attempt.started_at)),
            tool_calls: match &observation {
                // A model call of a topic research sends no web request.
                Observation::Step(step) if step.model() => 0,
                _ => self
                    .draft
                    .job
                    .budget
                    .max_tool_calls
                    .ok_or_else(unavailable)?,
            },
        };
        if self
            .draft
            .job
            .budget
            .max_wall
            .is_some_and(|max| usage.wall > max)
        {
            return Err(HostError::Revoked);
        }
        self.jobs
            .record_usage(&self.draft.job.id, &attempt.token, &usage)
            .map_err(|_| unavailable())?;
        let body = Zeroizing::new(serde_json::to_vec(&observation).map_err(|_| unavailable())?);
        let sealed = custody::seal(dir, RESULT_PURPOSE, &self.context(now)?, &body)?;
        let encoded = BASE64URL_NOPAD.encode(&sealed);
        let outcome = if matches!(observation, Observation::Unavailable(_)) {
            JobOutcome::Failed { reason: encoded }
        } else {
            JobOutcome::Succeeded {
                result: json!(encoded),
            }
        };
        self.jobs
            .complete_checked(
                &self.draft.job.id,
                &CompleteRequest {
                    token: attempt.token.clone(),
                    completed_at: now,
                    outcome,
                },
                |lease| Timestamp::now() < deadline.min(lease),
            )
            .map_err(|_| unavailable())?;
        let committed = self
            .jobs
            .get(&self.draft.job.id)
            .map_err(|_| unavailable())?;
        self.receipt(dir, &committed)
    }

    fn receipt(&self, dir: &File, stored: &StoredJob) -> Result<Receipt, HostError> {
        self.validate(stored)?;
        let completion = stored.completion.as_ref().ok_or_else(unavailable)?;
        let completed_at = completion.completed_at;
        let work_id = stored.job.id.clone();
        let encoded = match (&stored.job.state, &completion.outcome) {
            (JobState::Completed, JobOutcome::Succeeded { result }) => {
                result.as_str().ok_or_else(unavailable)?
            }
            (JobState::Failed, JobOutcome::Failed { .. })
                if stored.job.attempts >= stored.job.retry.max_attempts =>
            {
                return Ok(Receipt {
                    work_id,
                    completed_at,
                    observation: Observation::Unavailable(Gap::Interrupted),
                });
            }
            (JobState::Failed, JobOutcome::Failed { reason }) => reason,
            _ => return Err(unavailable()),
        };
        if encoded.len() > 64 * 1024 {
            return Err(unavailable());
        }
        let sealed = BASE64URL_NOPAD
            .decode(encoded.as_bytes())
            .map_err(|_| unavailable())?;
        let bytes = custody::open(dir, RESULT_PURPOSE, &self.context(completed_at)?, &sealed)?;
        let observation: Observation = serde_json::from_slice(&bytes).map_err(|_| unavailable())?;
        if (stored.job.state == JobState::Failed)
            != matches!(observation, Observation::Unavailable(_))
        {
            return Err(unavailable());
        }
        Ok(Receipt {
            work_id,
            completed_at,
            observation,
        })
    }
}

enum Claimed {
    /// The only attempt, or one of a local notice.
    Attempt(Box<Occurrence>, Attempt),
    /// Nothing to start: waiting, cancelled or finished before.
    Settled(Step),
}

/// Caller holds exact current membership, enrollment, source and calendar.
/// `attempted` stays false only if this pass certainly claimed no job.
fn claim(owner: &Owner<'_>, row: &Entry, attempted: &mut bool) -> Result<Claimed, HostError> {
    if cancellation::resume(owner, row)? {
        return Ok(Claimed::Settled(Step::Cancelled));
    }
    let occurrence = Occurrence::open(owner, row)?;
    owner.require_live(row.plan.expires_at)?;
    let now = Timestamp::now();
    let mut stored = occurrence.admit(now)?;
    let work = &occurrence.draft.job.id;
    if stored.job.state == JobState::Running {
        let lease = stored.lease.as_ref().ok_or_else(unavailable)?;
        if !lease.is_expired(now) {
            return Ok(Claimed::Settled(Step::Waiting));
        }
        occurrence
            .jobs
            .reclaim(work, now, occurrence.draft.scope.submitter().clone())
            .map_err(|_| unavailable())?;
        stored = occurrence.jobs.get(work).map_err(|_| unavailable())?;
        occurrence.validate(&stored)?;
    }
    let single = row.plan.research()
        || row.plan.thinks()
        || row.plan.surveys()
        || row.plan.requests_update();
    match stored.job.state {
        JobState::Failed | JobState::Completed => {
            return occurrence
                .receipt(owner.dir, &stored)
                .map(|receipt| Claimed::Settled(Step::Committed(receipt)));
        }
        JobState::Cancelled => return Ok(Claimed::Settled(Step::Cancelled)),
        JobState::Ready if stored.not_before > now => {
            return Ok(Claimed::Settled(Step::Waiting));
        }
        JobState::Ready
            if stored.job.attempts < stored.job.retry.max_attempts
                && (!single
                    || (stored.lease_epoch == 0 && stored.job.usage == BudgetUsage::default())) => {
        }
        _ => return Err(HostError::Revoked),
    }
    // Set before the call: an uncertain claim counts as an attempt.
    *attempted = true;
    let claim = occurrence
        .jobs
        .claim_exact(
            &stored,
            &ClaimRequest {
                worker_id: format!("notebook-{}", owner.epoch),
                lease_ttl: if row.plan.thinks() || row.plan.surveys() {
                    LEASE.saturating_add(LEASE)
                } else {
                    LEASE
                },
                now,
            },
        )
        .map_err(|_| unavailable())?;
    let attempt = Attempt {
        token: claim.token,
        epoch: owner.epoch,
        reservation: row.reservation.ok_or_else(unavailable)?,
        started_at: now,
        previous_wall: stored.job.usage.wall,
        tokens: 0,
    };
    Ok(Claimed::Attempt(Box::new(occurrence), attempt))
}

/// The same requirements as for [`claim`].
pub(super) fn begin(
    owner: &Owner<'_>,
    row: &Entry,
    attempted: &mut bool,
) -> Result<Step, HostError> {
    if row.plan.surveys() {
        return Err(HostError::Revoked);
    }
    let (occurrence, attempt) = match claim(owner, row, attempted)? {
        Claimed::Attempt(occurrence, attempt) => (occurrence, attempt),
        Claimed::Settled(step) => return Ok(step),
    };
    let observed = match &row.plan.action {
        Action::Briefing { .. } | Action::Reflect { .. } => return Ok(Step::Think(attempt)),
        Action::Survey { .. } => return Err(HostError::Revoked),
        Action::Reminder | Action::PersonaAnniversary { .. } => Observation::Reminder,
        Action::SetupHealth {
            receipt,
            scope: Some(scope),
            ..
        } => {
            owner.require_live(row.plan.expires_at)?;
            let admitted = if row.plan.requests_update() {
                occurrence.request(owner, row, &attempt, || Ok(()))?
            } else {
                Ok(())
            };
            match admitted {
                Ok(()) => {
                    let check = SetupCheck {
                        home: owner.home.to_owned(),
                        profile: owner.target.profile_name().to_owned(),
                        receipt: *receipt,
                        scope: scope.clone(),
                        grant_end: owner.grant.expires_at,
                        user_id: owner.target.member().user_id.clone(),
                    };
                    return Ok(Step::Setup(attempt, Box::new(check)));
                }
                Err(gap) => Observation::Unavailable(gap),
            }
        }
        Action::SetupHealth {
            receipt,
            scope: None,
            ..
        } => {
            owner.require_live(row.plan.expires_at)?;
            match crate::setup_cmd::scheduled_health(
                owner.home,
                owner.target.profile_name(),
                *receipt,
            ) {
                Ok(snapshot) => Observation::Setup(snapshot),
                Err(_) => Observation::Unavailable(Gap::Refused),
            }
        }
        Action::Research { url, term, .. } => {
            let started = occurrence.request(owner, row, &attempt, || {
                research::begin(owner.home, owner.target.profile_name(), url, term)
            })?;
            match started {
                Ok(request) => return Ok(Step::Fetch(attempt, request)),
                Err(gap) => Observation::Unavailable(gap),
            }
        }
    };
    occurrence
        .complete(
            owner.dir,
            &attempt,
            observed,
            row.plan.expires_at.min(owner.grant.expires_at),
        )
        .map(Step::Committed)
}

/// A model call is not even prepared once a record of its research is
/// withdrawn.
fn start_model<T>(records: bool, start: impl FnOnce() -> Result<T, Gap>) -> Result<T, Gap> {
    if records {
        start()
    } else {
        Err(Gap::SourceWithdrawn)
    }
}

/// Claim and start one reserved step of a topic research. `start` runs at most
/// once and only for a job that nobody claimed before. A `model` call is only
/// handed over here and checks its authority itself.
pub(super) fn begin_step(
    owner: &Owner<'_>,
    row: &Entry,
    model: bool,
    start: impl FnOnce() -> Result<Call, Gap>,
    attempted: &mut bool,
) -> Result<Step, HostError> {
    let Action::Survey { records, .. } = &row.plan.action else {
        return Err(HostError::Revoked);
    };
    // A busy memory store ends the pass here, before anything is claimed.
    let stands = !model || research::records_stand(owner, records)?;
    let (occurrence, attempt) = match claim(owner, row, attempted)? {
        Claimed::Attempt(occurrence, attempt) => (occurrence, attempt),
        Claimed::Settled(step) => return Ok(step),
    };
    let started = if model {
        start_model(stands, start)
    } else {
        occurrence.request(owner, row, &attempt, start)?
    };
    match started {
        Ok(call) => Ok(Step::Research(attempt, Box::new(call))),
        Err(gap) => occurrence
            .complete(
                owner.dir,
                &attempt,
                Observation::Step(Box::new(ResearchStep::Failed {
                    model,
                    gap,
                    tokens: model.then_some(0),
                })),
                row.plan.expires_at.min(owner.grant.expires_at),
            )
            .map(Step::Committed),
    }
}

pub(super) fn complete(
    owner: &Owner<'_>,
    row: &Entry,
    attempt: &Attempt,
    observation: Observation,
) -> Result<Receipt, HostError> {
    if owner.epoch != attempt.epoch || row.reservation != Some(attempt.reservation) {
        return Err(HostError::Revoked);
    }
    owner.require_live(row.plan.expires_at)?;
    let occurrence = Occurrence::open(owner, row)?;
    occurrence.complete(
        owner.dir,
        attempt,
        observation,
        row.plan.expires_at.min(owner.grant.expires_at),
    )
}

/// Whether the job of this reservation was claimed or stopped before. False
/// means that nothing was ever sent for it. The caller holds the notebook
/// lock, under which alone these jobs are created and claimed.
pub(super) fn claimed(owner: &Owner<'_>, row: &Entry) -> Result<bool, HostError> {
    let root = runtime_root(owner)?;
    let expected = schedule(owner, row)?;
    let Some(current) = TriggerAdmissionStore::new(&root)
        .get(&expected.key)
        .map_err(|_| unavailable())?
    else {
        return Ok(false);
    };
    let Some(work) = current.occurrence_id() else {
        return Ok(true);
    };
    match JobStore::new(&root).get(&work) {
        Ok(stored) => Ok(stored.job.state != JobState::Ready || stored.lease_epoch > 0),
        Err(SessionStoreError::JobNotFound { .. }) => Ok(false),
        Err(_) => Err(unavailable()),
    }
}

/// Fence a reserved handoff before the encrypted calendar drops its reservation.
pub(super) fn cancel(owner: &Owner<'_>, row: &Entry) -> Result<(), HostError> {
    cancellation::stop(owner, row)
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod wake_tests {
    use harw_ops::workbench::agenda::Question;
    use harw_session_store::TriggerKey;
    use harw_types::TenantId;

    use super::*;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    fn draft(action: &Action) -> TestResult<StoredJob> {
        let now = Timestamp::now();
        let schedule = TriggerSchedule {
            key: TriggerKey {
                tenant: TenantId::try_from_str("tenant")?,
                instance: WorkId::try_from_str("instance")?,
                trigger: WorkId::try_from_str("reviewed-source")?,
            },
            fence: TriggerFence {
                owner_epoch: 1,
                trigger_revision: 1,
                grant_revision: 1,
            },
            source: ContentDigest::of(b"note"),
            source_revision: 1,
            approval: ContentDigest::of(b"review"),
            due_at: Some(now),
        };
        let reserved = Reservation {
            due_at: now,
            reserved_at: now,
            revision: 1,
        };
        Ok(job(
            &schedule,
            ContentDigest::of(b"scope"),
            ContentDigest::of(b"owner"),
            reserved,
            action,
        )?)
    }

    #[test]
    fn a_wake_is_one_attempt_without_tools() -> TestResult {
        let processor = ContentDigest::of(b"route");
        for action in [
            Action::Briefing { processor },
            Action::Reflect {
                about: Question::Note {},
                memories: Vec::new(),
                processor,
            },
        ] {
            let wake = draft(&action)?;
            assert_eq!(wake.job.kind, JobKind::Custom("personal-uia.wake".into()));
            assert_eq!(wake.job.retry.max_attempts, 1);
            assert_eq!(wake.job.budget.max_tool_calls, Some(0));
            // Without a bound, never a promise of zero tokens.
            assert_eq!(wake.job.budget.max_tokens, None);
            assert_eq!(
                wake.job.budget.max_wall,
                Some(SignedDuration::try_from(super::super::wake::WALL)?)
            );
            assert!(!serde_json::to_string(&wake)?.contains(&processor.to_string()));
        }
        let reminder = draft(&Action::Reminder)?;
        assert_eq!(reminder.job.budget.max_tokens, Some(0));
        assert_eq!(reminder.job.retry.max_attempts, 2);
        Ok(())
    }

    #[test]
    fn only_a_setup_check_with_a_request_is_limited_to_one_attempt() -> TestResult {
        let setup = |scope| Action::SetupHealth {
            receipt: ContentDigest::of(b"receipt"),
            scope,
            interval_seconds: 3600,
            max_runs: 2,
            notify_changes: true,
        };
        let scope = |online_update_check| {
            Some(SetupScope {
                baseline: ContentDigest::of(b"approved"),
                online_update_check,
            })
        };
        for (scope, requests, attempts) in [(None, 0, 2), (scope(false), 0, 2), (scope(true), 1, 1)]
        {
            let check = draft(&setup(scope))?;
            assert_eq!(
                check.job.kind,
                JobKind::Custom("personal-uia.setup-health".into())
            );
            assert_eq!(check.job.budget.max_tokens, Some(0));
            assert_eq!(check.job.budget.max_tool_calls, Some(requests));
            assert_eq!(
                check.job.budget.max_wall,
                Some(SignedDuration::from_secs(90))
            );
            assert_eq!(check.job.retry.max_attempts, attempts);
        }
        assert!(SignedDuration::try_from(SETUP_LIMIT)? < LEASE);
        Ok(())
    }

    #[test]
    fn a_research_step_is_one_attempt_and_names_nothing() -> TestResult {
        let step = draft(&Action::Survey {
            topic: WorkId::try_from_str("private-topic")?,
            search_host: "search.example.org".into(),
            processor: ContentDigest::of(b"route"),
            only_changes: false,
            records: Vec::new(),
        })?;
        assert_eq!(
            step.job.kind,
            JobKind::Custom("personal-uia.research".into())
        );
        assert_eq!(step.job.retry.max_attempts, 1);
        assert_eq!(step.job.budget.max_tool_calls, Some(1));
        assert_eq!(step.job.budget.max_tokens, None);
        let bytes = serde_json::to_string(&step)?;
        assert!(!bytes.contains("private-topic") && !bytes.contains("search.example.org"));
        Ok(())
    }

    #[test]
    fn a_withdrawn_record_never_starts_a_model_call() {
        let mut started = 0;
        let mut start = |stands| {
            start_model(stands, || {
                started += 1;
                Ok(())
            })
        };
        assert_eq!(start(false), Err(Gap::SourceWithdrawn));
        assert_eq!(start(true), Ok(()));
        assert_eq!(started, 1);
    }
}
