//! Owner export and verification of existing personal WorkDriver admissions.

use std::{fs::File, num::NonZeroU64, path::Path};

use harw_job_runtime::{JobDisposition, JobOutcome, JobState, StoredJob};
use harw_job_store::LEASE_EXPIRED_EXHAUSTED_REASON;
use harw_ops::work_driver::{WORK_DRIVER_INPUT_SCHEMA_VERSION, WorkDriverRunInput};
use harw_protocol::uia::{
    AssistantInstanceRef, AssistantJobState, AssistantWorkDriverStatusReply,
    AssistantWorkDriverStatusRequest, CoordinatorRef,
};
use harw_session_host::{
    HostError, membership::VerifiedUserMembership, uia_catalog::PersonalUiaRecord,
};
use harw_session_store::{JobStore, SessionStoreError};
use harw_types::{ApprovalActor, ContentDigest, IngressSurface, WorkId};
use jiff::Timestamp;

use super::{DetachedOrigin, open_target, origin, owner_fingerprint};
use crate::{cli::GlobalArgs, output::Printer};

pub(crate) mod approvals;
pub(crate) mod control;
pub(crate) mod list;
pub(crate) mod workbench;

const ATTEMPT_EPOCH: u64 = 1;
const RETIRED_FIRST_ATTEMPT_FENCE: u64 = ATTEMPT_EPOCH + 1;

fn unavailable() -> HostError {
    HostError::NotFound
}

/// The verified local binding and one atomic JobStore read. No private
/// source fields are released in the exported selector or status reply.
pub(crate) struct ApprovedWorkDriver {
    origin: DetachedOrigin,
    origin_digest: ContentDigest,
    origin_member: VerifiedUserMembership,
    job: StoredJob,
    attempt_epoch: u64,
    continuation: Option<ContentDigest>,
    record: PersonalUiaRecord,
    admission: ContentDigest,
}

impl ApprovedWorkDriver {
    pub(crate) fn read(
        directory: &File,
        record: &PersonalUiaRecord,
        jobs: &JobStore,
        work_id: &WorkId,
        membership: impl FnOnce(&harw_types::DeviceId) -> Result<VerifiedUserMembership, HostError>,
    ) -> Result<Self, HostError> {
        let (origin_bytes, launch) =
            crate::chat_work_driver::personal_activity_binding(jobs, work_id)
                .map_err(|_| unavailable())?;
        let origin: DetachedOrigin =
            serde_json::from_slice(&origin_bytes).map_err(|_| unavailable())?;
        origin::require_current(directory, record, &origin.work).map_err(|_| unavailable())?;
        origin::require_job(directory, &origin.work, work_id).map_err(|_| unavailable())?;
        let source_member = membership(&origin.device)?;
        if source_member.device != origin.device
            || source_member.tenant != record.instance.scope.tenant
            || source_member.user_id != record.instance.scope.user_id
            || owner_fingerprint(&source_member).map_err(|_| unavailable())? != origin.owner
        {
            return Err(unavailable());
        }
        let job = jobs.get(work_id).map_err(|_| unavailable())?;
        if !approved_launch(&job, work_id, &launch) {
            return Err(unavailable());
        }
        let (attempt_epoch, continuation) = observed_attempt(jobs, &job).ok_or_else(unavailable)?;
        // Both independently persisted work-origin records are checked above.
        // Commit to the job creation and its exact execution policy, excluding
        // only lifecycle and lease renewal fields that are expected to move.
        let origin_digest = ContentDigest::of(&origin_bytes);
        let binding = serde_json::to_vec(&(
            "harw.personal-uia.work-driver-activity/v1",
            ATTEMPT_EPOCH,
            &job.job.id,
            &job.scope,
            &job.job.kind,
            &job.job.budget,
            &job.job.retry,
            &job.input,
            job.job.created_at,
            job.submitted_at,
            origin_digest,
            ContentDigest::of(&launch),
        ))
        .map_err(|_| unavailable())?;
        Ok(Self {
            origin,
            origin_digest,
            origin_member: source_member,
            job,
            attempt_epoch,
            continuation,
            record: record.clone(),
            admission: ContentDigest::of(&binding),
        })
    }

    pub(crate) fn origin_member(&self) -> &VerifiedUserMembership {
        &self.origin_member
    }

    fn selector(&self, epoch: NonZeroU64) -> AssistantWorkDriverStatusRequest {
        let record = &self.record;
        AssistantWorkDriverStatusRequest {
            version: AssistantWorkDriverStatusRequest::VERSION,
            instance: AssistantInstanceRef {
                key: record.instance.clone(),
                coordinator: CoordinatorRef {
                    node: record.coordinator_node.clone(),
                    key_fingerprint: record.coordinator_key,
                    epoch,
                },
            },
            config_revision: record.config_revision,
            work_id: self.job.job.id.clone(),
            admission: self.admission,
        }
    }

    fn require_local_workspace(
        &self,
        jobs: &JobStore,
        home: &Path,
        cwd: &Path,
    ) -> Result<(), HostError> {
        let route = crate::chat_work_driver::personal_activity_route(jobs, cwd, &self.job.job.id)
            .ok_or_else(unavailable)?;
        if ContentDigest::of(&route) != self.origin_digest
            || !self.origin.work.require_workspace(home, cwd)
            || crate::chat_work_driver::check_local_record(&self.job, cwd, Some(&route)).is_err()
        {
            return Err(unavailable());
        }
        Ok(())
    }

    fn success_receipt(&self, epoch: NonZeroU64) -> Result<ContentDigest, HostError> {
        let job = &self.job;
        let completion = job.completion.as_ref().ok_or_else(unavailable)?;
        let JobOutcome::Succeeded { result } = &completion.outcome else {
            return Err(unavailable());
        };
        if job.job.state != JobState::Completed
            || job.job.updated_at != completion.completed_at
            || job.job.attempts != 0
            || job.lease_epoch == 0
            || (job.lease_epoch > ATTEMPT_EPOCH) != self.continuation.is_some()
            || self.attempt_epoch != ATTEMPT_EPOCH
            || job.lease.is_some()
            || job.cancellation.is_some()
            || job.revision == 0
            || !matches_proposal(job, result)
        {
            return Err(unavailable());
        }
        let selector = self.selector(epoch);
        selector.validate().map_err(|_| unavailable())?;
        // Preserve the original receipt bytes for uninterrupted jobs.
        let bytes = match self.continuation {
            Some(approval) => serde_json::to_vec(&(
                "harw.personal-uia.work-driver-resumed-completion/v1",
                job.lease_epoch,
                approval,
                completion,
            )),
            None => {
                serde_json::to_vec(&("harw.personal-uia.work-driver-completion/v1", completion))
            }
        }
        .map_err(|_| unavailable())?;
        let completion_digest = ContentDigest::of(&bytes);
        let binding = serde_json::to_vec(&(
            "harw.personal-uia.reviewed-work-driver-result/v1",
            selector,
            &self.record.canonical_session,
            self.attempt_epoch,
            job.revision,
            completion_digest,
        ))
        .map_err(|_| unavailable())?;
        Ok(ContentDigest::of(&binding))
    }

    fn success_report(&self, jobs: &JobStore, epoch: NonZeroU64) -> Result<String, HostError> {
        let reference = self.success_receipt(epoch)?;
        // A replaced row cannot inherit the receipt even at the same revision.
        if jobs.get(&self.job.job.id).map_err(|_| unavailable())? != self.job
            || observed_attempt(jobs, &self.job) != Some((self.attempt_epoch, self.continuation))
        {
            return Err(unavailable());
        }
        Ok(format!(
            "WorkDriver receipt {reference}.\nCoordinator epoch at review {epoch}, attempt {}, \
             job revision {}. The job completed successfully. This receipt does not establish \
             verification, owner acceptance or publication.\n",
            self.attempt_epoch, self.job.revision,
        ))
    }

    pub(crate) fn status(
        self,
        request: &AssistantWorkDriverStatusRequest,
        now: Timestamp,
    ) -> Result<AssistantWorkDriverStatusReply, HostError> {
        if self.selector(request.instance.coordinator.epoch) != *request {
            return Err(unavailable());
        }
        let state = job_state(&self.job, now)?;
        let result = AssistantWorkDriverStatusReply {
            request: request.clone(),
            job_revision: self.job.revision,
            attempt_epoch: self.attempt_epoch,
            state,
            updated_at: self.job.job.updated_at,
        };
        result.validate_for(request).map_err(|_| unavailable())?;
        Ok(result)
    }
}

/// The stored job is still the one a local operator approved for this launch.
fn approved_launch(job: &StoredJob, work_id: &WorkId, launch: &[u8]) -> bool {
    let local = crate::runtime_entry::local_principal(IngressSurface::Tui);
    job.job.id == *work_id
        && harw_ops::work_driver::is_work_driver_job(job)
        && harw_ops::work_driver::admitted_launch_matches(job, Some(ContentDigest::of(launch)))
        && matches!(job.scope.submitter(), ApprovalActor::Operator { id } if id == local.id())
        && job.job.retry.max_attempts == 1
        && job.job.attempts <= 1
}

fn job_state(job: &StoredJob, now: Timestamp) -> Result<AssistantJobState, HostError> {
    Ok(match (job.job.state, job.disposition()) {
        (JobState::Pending, JobDisposition::Active) => AssistantJobState::Pending,
        (JobState::Ready, JobDisposition::Active) => AssistantJobState::Ready,
        (JobState::Running, JobDisposition::Active) => {
            let lease = job
                .lease
                .as_ref()
                .filter(|lease| lease.work_id == job.job.id && lease.epoch == job.lease_epoch)
                .ok_or_else(unavailable)?;
            if lease.is_expired(now) {
                AssistantJobState::OutcomeUnknown
            } else {
                AssistantJobState::Running
            }
        }
        (JobState::Blocked, JobDisposition::Blocked) => AssistantJobState::Blocked,
        (JobState::Completed, JobDisposition::Succeeded) => AssistantJobState::Completed,
        (JobState::Failed, JobDisposition::Failed) => AssistantJobState::Failed,
        (JobState::Failed, JobDisposition::TimedOut) => AssistantJobState::TimedOut,
        (JobState::Cancelled, JobDisposition::Cancelled) => AssistantJobState::Cancelled,
        _ => return Err(unavailable()),
    })
}

/// One linked job for the read-only list, without any authority over it.
struct ObservedDriver {
    job: StoredJob,
    state: AssistantJobState,
    attempt: u64,
}

/// The caller obtained `link` from [`origin::linked_jobs`] for its record.
/// `None` means there is no such job or it is not the approved one. A record
/// that cannot be read is an error, never a missing job. The stored job scope
/// carries the local sandbox tenant, so the link alone binds the instance.
fn observe_linked(
    jobs: &JobStore,
    link: &origin::JobLink,
    now: Timestamp,
) -> Result<Option<ObservedDriver>, HostError> {
    let job = match jobs.get(&link.job) {
        Ok(job) => job,
        Err(SessionStoreError::JobNotFound { .. }) => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let (origin, launch) = crate::chat_work_driver::personal_activity_binding(jobs, &link.job)
        .map_err(|_| unavailable())?;
    let origin: DetachedOrigin = serde_json::from_slice(&origin).map_err(|_| unavailable())?;
    if origin.work != link.work || !approved_launch(&job, &link.job, &launch) {
        return Ok(None);
    }
    let Some((attempt, _)) = observed_attempt(jobs, &job) else {
        return Ok(None);
    };
    Ok(Some(ObservedDriver {
        state: job_state(&job, now)?,
        job,
        attempt,
    }))
}

// Both WorkDriver success formats are proposals. Match the private target
// against the admitted input locally, without rendering any outcome fields.
fn matches_proposal(job: &StoredJob, result: &serde_json::Value) -> bool {
    let field = |key: &str| result.get(key).and_then(serde_json::Value::as_str);
    if field("source") != Some("work-driver") || field("job_id") != Some(job.job.id.as_str()) {
        return false;
    }
    let status = result
        .pointer("/proposal/status")
        .and_then(serde_json::Value::as_str);
    match WorkDriverRunInput::from_job(job) {
        Ok(WorkDriverRunInput::Goal(input)) => {
            input.schema_version == WORK_DRIVER_INPUT_SCHEMA_VERSION
                && !input.goal_id.is_empty()
                && input.goal_id.trim() == input.goal_id
                && input
                    .tenant
                    .as_ref()
                    .is_none_or(|tenant| tenant == job.scope.tenant())
                && matches!(
                    job.scope.submitter(),
                    ApprovalActor::Operator { id } if id == &input.requested_by
                )
                && field("goal_id") == Some(input.goal_id.as_str())
                && status == Some("achieved")
        }
        Ok(WorkDriverRunInput::Plan(input)) => {
            field("plan_id") == Some(input.target.plan_id.as_str())
                && result
                    .get("plan_revision")
                    .and_then(serde_json::Value::as_u64)
                    == Some(input.target.plan_revision)
                && status == Some("completed")
        }
        Err(_) => false,
    }
}

/// An operator can unblock the same attempt. Each subsequent claim advances
/// its lease fence. A retry increments attempts and cannot reuse this selector.
fn observed_attempt(jobs: &JobStore, job: &StoredJob) -> Option<(u64, Option<ContentDigest>)> {
    let cancelled = job.cancellation.is_some();
    let exhausted = job.job.attempts != 0;
    if (cancelled || exhausted) && !verified_terminal_transition(job) {
        return None;
    }
    let claims = if exhausted {
        job.lease_epoch.checked_sub(1)?
    } else {
        job.lease_epoch
    };
    if claims == 0 || (claims == ATTEMPT_EPOCH && job.job.state != JobState::Ready && !cancelled) {
        return Some((claims, None));
    }

    // Only the latest unblock is persisted. Each completed pause requires at
    // least claim, block and unblock revisions. Heartbeats may add revisions.
    let Some(approval) = jobs.get_approval(&job.job.id).ok()? else {
        // Before the first unblock, denying Blocked leaves fence 1 intact
        // and cancelling Running retires its lease at fence 2.
        return (cancelled && claims <= RETIRED_FIRST_ATTEMPT_FENCE)
            .then_some((ATTEMPT_EPOCH, None));
    };
    if approval.work_id != job.job.id
        || !matches!(&approval.approved_by, ApprovalActor::Operator { .. })
        || approval.approved_at < job.submitted_at
        || approval.approved_at > job.job.updated_at
    {
        return None;
    }
    let delta = job.revision.checked_sub(approval.revision)?;
    let pauses = match job.job.state {
        JobState::Cancelled if cancelled => {
            // Only cancellation of a running job retires a live lease.
            let released = approval.unblocked_lease_epoch?;
            match job.lease_epoch.checked_sub(released)? {
                0 if delta == 1 => released, // Ready, cancelled before claim
                1 if delta >= 3 => released, // claimed, blocked again, denied
                2 if delta >= 2 => released, // claimed, cancelled while running
                _ => return None,
            }
        }
        JobState::Ready
            if delta == 0
                && approval.approved_at == job.job.updated_at
                && job.lease.is_none()
                && job.completion.is_none() =>
        {
            claims
        }
        JobState::Running
            if delta >= 1
                && job.completion.is_none()
                && approval.approved_at <= job.lease.as_ref()?.acquired_at =>
        {
            claims.checked_sub(1)?
        }
        JobState::Blocked | JobState::Completed | JobState::Failed | JobState::Cancelled
            if delta >= 2
                && job.lease.is_none()
                && job.completion.as_ref()?.completed_at == job.job.updated_at =>
        {
            claims.checked_sub(1)?
        }
        _ => return None,
    };
    // A previous approval can still be on disk if a later sidecar write
    // failed. Its revision may also satisfy the lower bound after renewals.
    // The exact pre-claim fence is captured under the job lock.
    if pauses == 0
        || approval.unblocked_lease_epoch != Some(pauses)
        || approval.revision < pauses.checked_mul(3)?
    {
        return None;
    }
    let digest = ContentDigest::of(&serde_json::to_vec(&approval).ok()?);
    Some((ATTEMPT_EPOCH, Some(digest)))
}

/// Only an exhausted lease can account for a failure counter on this attempt.
fn verified_terminal_transition(job: &StoredJob) -> bool {
    if job.lease.is_some() {
        return false;
    }
    let Some(completion) = job
        .completion
        .as_ref()
        .filter(|completion| completion.completed_at == job.job.updated_at)
    else {
        return false;
    };
    match (
        job.job.state,
        job.job.attempts,
        &completion.outcome,
        &job.cancellation,
    ) {
        (JobState::Cancelled, 0, JobOutcome::Cancelled { reason }, Some(cancel)) => {
            cancel.cancelled_at == completion.completed_at && &cancel.reason == reason
        }
        (JobState::Failed, 1, JobOutcome::Failed { reason }, None) => {
            // Keep the scheduling check for older records. Equal timestamps
            // cannot distinguish a historical worker report from expiry.
            // New worker completions cannot write this exact store marker.
            job.lease_epoch >= RETIRED_FIRST_ATTEMPT_FENCE
                && job.not_before == job.submitted_at
                && reason == LEASE_EXPIRED_EXHAUSTED_REASON
        }
        _ => false,
    }
}

// The caller holds the local membership, live host epoch and exact catalog
// record. Re-entering the epoch guard here would invert the lock order.
fn owner_admission(
    home: &Path,
    cwd: &Path,
    target: &crate::personal_uia_grant::Target,
    directory: &File,
    record: &PersonalUiaRecord,
    work: &WorkId,
) -> Result<(JobStore, ApprovedWorkDriver), HostError> {
    crate::personal_uia_cycle::require_local_writer(target)?;
    if target.record() != record {
        return Err(unavailable());
    }
    let profile = harw_home::profile_dir(home, target.profile_name()).map_err(|_| unavailable())?;
    let jobs = JobStore::new(&profile);
    let approved = ApprovedWorkDriver::read(directory, record, &jobs, work, |source| {
        if source != &target.member().device {
            return Err(unavailable());
        }
        Ok(target.member().clone())
    })?;
    approved.require_local_workspace(&jobs, home, cwd)?;
    Ok((jobs, approved))
}

/// Recompute the same private admission and successful completion for both
/// preview and confirmation under Target::with_current_work_directory_at_live_epoch.
pub(crate) fn fact_body(
    home: &Path,
    cwd: &Path,
    target: &crate::personal_uia_grant::Target,
    directory: &File,
    record: &PersonalUiaRecord,
    work: &WorkId,
    epoch: NonZeroU64,
) -> Result<String, HostError> {
    let (jobs, approved) = owner_admission(home, cwd, target, directory, record, work)?;
    // Sharing a result is a new effect, so it needs the exact record of the work.
    if !approved.origin.work.exact_record(record) {
        return Err(unavailable());
    }
    approved.success_report(&jobs, epoch)
}

pub(crate) fn export(
    global: &GlobalArgs,
    device: &str,
    instance: Option<&str>,
    raw_job: &str,
) -> Result<(), String> {
    let work_id = WorkId::try_from_str(raw_job).map_err(|_| "Ungültige WorkDriver-Auftrags-ID.")?;
    let (home, target) = open_target(global, device, instance)?;
    let selector = target
        .with_current_work_directory_at_live_epoch(|directory, _, record, epoch| {
            let cwd = std::env::current_dir().map_err(|_| unavailable())?;
            let (_, approved) = owner_admission(&home, &cwd, &target, directory, record, &work_id)?;
            Ok(approved.selector(epoch))
        })
        .map_err(|error| error.to_string())?;
    let wire = selector
        .encode_document()
        .map_err(|error| error.to_string())?;
    let text = std::str::from_utf8(&wire).map_err(|error| error.to_string())?;
    let json = serde_json::from_slice(&wire).map_err(|error| error.to_string())?;
    Printer::new(global.output()).value(text, json)
}

#[cfg(test)]
pub(crate) use tests::{complete_fixture, control_fixture};

#[cfg(test)]
mod tests {
    use harw_job_runtime::{Budget, Job, JobKind, JobScope, RetryPolicy};
    use harw_protocol::uia::{
        AssistantInstanceId, AssistantInstanceKey, AssistantScope, DefinitionRef,
    };
    use harw_session_host::uia_catalog::PersonalUiaModelRoute;
    use harw_session_store::{CancelRequest, ClaimRequest, CompleteRequest};
    use harw_tui::WorkDriverLaunchPhase;
    use harw_types::{DeviceId, ModelId, NodeId, ProviderId, SessionId, TenantId};
    use jiff::SignedDuration;

    use super::*;

    #[test]
    fn personal_status_checks_the_durable_launch_and_same_job_attempt_across_reselection()
    -> Result<(), Box<dyn std::error::Error>> {
        exercise_terminal_observation(AssistantJobState::Failed, false, 0)
    }

    #[test]
    fn personal_status_retains_the_original_attempt_after_running_job_cancellation()
    -> Result<(), Box<dyn std::error::Error>> {
        exercise_terminal_observation(AssistantJobState::Cancelled, false, 0)
    }

    #[test]
    fn successful_work_driver_reselection_exposes_no_private_proposal()
    -> Result<(), Box<dyn std::error::Error>> {
        exercise_terminal_observation(AssistantJobState::Completed, false, 0)
    }

    #[test]
    fn successful_plan_only_work_driver_binds_the_admitted_plan_revision()
    -> Result<(), Box<dyn std::error::Error>> {
        exercise_terminal_observation(AssistantJobState::Completed, true, 0)
    }

    #[test]
    fn approved_work_driver_continuations_keep_the_same_personal_attempt_after_restart()
    -> Result<(), Box<dyn std::error::Error>> {
        for terminal in [
            AssistantJobState::Completed,
            AssistantJobState::Cancelled,
            AssistantJobState::Failed,
        ] {
            exercise_terminal_observation(terminal, false, 2)?;
        }
        exercise_terminal_observation(AssistantJobState::Completed, true, 1)
    }

    #[test]
    fn personal_work_driver_cancellation_between_claims_survives_reopen_but_retry_does_not()
    -> Result<(), Box<dyn std::error::Error>> {
        for phase in [JobState::Ready, JobState::Blocked] {
            for pauses in [1, 2, 3] {
                exercise_observation(
                    AssistantJobState::Cancelled,
                    false,
                    pauses,
                    Some(phase),
                    SignedDuration::from_secs(1),
                )?;
            }
        }
        Ok(())
    }

    #[test]
    fn same_instant_retry_cannot_impersonate_expiry_of_the_first_personal_attempt()
    -> Result<(), Box<dyn std::error::Error>> {
        exercise_observation(
            AssistantJobState::Cancelled,
            false,
            1,
            Some(JobState::Ready),
            SignedDuration::ZERO,
        )
    }

    fn fixture_payload(
        work: &WorkId,
        operator: &str,
        plan_only: bool,
    ) -> (serde_json::Value, serde_json::Value) {
        use harw_ops::work_driver::WorkDriverCaller;
        use serde_json::json;

        let mut input = json!({
            "schema_version": WORK_DRIVER_INPUT_SCHEMA_VERSION,
            "requested_by": operator,
            "orchestrator_role": "user-interface",
            "spec": WorkDriverCaller::uia_default_spec(),
        });
        let mut result = json!({
            "source": "work-driver", "job_id": work.as_str(), "summary": "private proposal",
        });
        if plan_only {
            input["target"] = json!({"plan_id": "private job details", "plan_revision": 5});
            input["admitted_plan"] = json!({
                "schema_version": 1, "plan_id": "private job details", "plan_revision": 5,
                "snapshot_digest": ContentDigest::of(b"private snapshot"),
            });
            input["frozen_scope"] = json!({"plan_revision": 5, "scope_summary": "private scope"});
            result["plan_id"] = json!("private job details");
            result["plan_revision"] = json!(5);
            result["proposal"] = json!({"status": "completed", "verified_nodes": ["private node"]});
        } else {
            input["goal_id"] = json!("private job details");
            result["goal_id"] = json!("private job details");
            result["proposal"] = json!({
                "status": "achieved", "evidence_summary": "private evidence",
            });
        }
        (input, result)
    }

    pub(crate) fn complete_fixture(
        home: &Path,
        workspace: &Path,
        target: &crate::personal_uia_grant::Target,
    ) -> Result<WorkId, Box<dyn std::error::Error>> {
        let profile = harw_home::profile_dir(home, target.profile_name())?;
        let jobs = JobStore::new(&profile);
        let state = File::open(target.instance_dir())?;
        let (_, work, now, result) = admit_fixture(
            home,
            workspace,
            &state,
            target.record(),
            target.member(),
            &jobs,
            false,
        )?;
        let claim = jobs.claim(
            &work,
            &ClaimRequest {
                worker_id: "fixture-worker".into(),
                lease_ttl: SignedDuration::from_secs(5),
                now,
            },
        )?;
        jobs.complete(
            &work,
            &CompleteRequest {
                token: claim.token,
                completed_at: now.checked_add(SignedDuration::from_secs(1))?,
                outcome: JobOutcome::Succeeded { result },
            },
        )?;
        Ok(work)
    }

    type FixtureAdmission = (DetachedOrigin, WorkId, Timestamp, serde_json::Value);

    pub(crate) fn control_fixture(
        home: &Path,
        workspace: &Path,
        target: &crate::personal_uia_grant::Target,
    ) -> Result<(WorkId, ContentDigest), Box<dyn std::error::Error>> {
        let jobs = JobStore::new(&harw_home::profile_dir(home, target.profile_name())?);
        let state = File::open(target.instance_dir())?;
        let (origin, id, _, _) = admit_fixture(
            home,
            workspace,
            &state,
            target.record(),
            target.member(),
            &jobs,
            false,
        )?;
        Ok((id, origin.endpoint))
    }

    fn admit_fixture(
        home: &Path,
        workspace: &Path,
        state: &File,
        record: &PersonalUiaRecord,
        owner: &VerifiedUserMembership,
        jobs: &JobStore,
        plan_only: bool,
    ) -> Result<FixtureAdmission, Box<dyn std::error::Error>> {
        let profile_name = harw_home::active_profile_name(home);
        let work = origin::WorkOrigin::new(record, SessionId::new(), home, workspace)?;
        let detached = DetachedOrigin {
            device: owner.device.clone(),
            owner: owner_fingerprint(owner)?,
            work,
            endpoint: ContentDigest::of(b"approved provider endpoint"),
        };
        let work_id = WorkId::from_str(format!(
            "work-driver-{}",
            ContentDigest::of(b"approved long-running job")
        ));
        origin::publish(state, record, &detached.work)?;
        crate::chat_work_driver::bind_personal_route(home, &profile_name, &work_id, &detached)?;
        crate::chat_work_driver::personal_launcher(home, profile_name, workspace)(
            &work_id,
            WorkDriverLaunchPhase::Prepare,
        )?;
        let original = |_: &DeviceId| Ok(owner.clone());
        assert!(ApprovedWorkDriver::read(state, record, jobs, &work_id, original).is_err());
        origin::link_job(state, &detached.work, &work_id)?;
        assert!(ApprovedWorkDriver::read(state, record, jobs, &work_id, original).is_err());

        let now = Timestamp::now();
        let mut job = Job::new(
            work_id.clone(),
            JobKind::Custom(harw_ops::work_driver::WORK_DRIVER_JOB_KIND.to_owned()),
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
        let sandbox = harw_runtime::root_sandbox(harw_runtime::EntryKind::Tui, workspace)?;
        let local = crate::runtime_entry::local_principal(IngressSurface::Tui);
        let (mut input, result) = fixture_payload(&work_id, local.id(), plan_only);
        input["admitted_launch_digest"] = serde_json::json!(
            jobs.work_driver_launch_digest(&work_id)?
                .ok_or("fixture launch absent")?
        );
        jobs.admit(&StoredJob {
            job,
            scope: JobScope::new(
                sandbox.workspace().tenant().clone(),
                sandbox.workspace().workspace().clone(),
                ApprovalActor::Operator {
                    id: local.id().to_owned(),
                },
            ),
            input,
            submitted_at: now,
            not_before: now,
            lease: None,
            lease_epoch: 0,
            completion: None,
            cancellation: None,
            revision: 0,
            trace: None,
        })?;
        Ok((detached, work_id, now, result))
    }

    fn exercise_terminal_observation(
        terminal_state: AssistantJobState,
        plan_only: bool,
        pauses: u8,
    ) -> Result<(), Box<dyn std::error::Error>> {
        exercise_observation(
            terminal_state,
            plan_only,
            pauses,
            None,
            SignedDuration::from_secs(1),
        )
    }

    fn exercise_observation(
        terminal_state: AssistantJobState,
        plan_only: bool,
        pauses: u8,
        cancel_at: Option<JobState>,
        pause_step: SignedDuration,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let home = temp.path().join("home");
        let profile_name = harw_home::active_profile_name(&home);
        let profile = harw_home::profile_dir(&home, &profile_name)?;
        let workspace = temp.path().join("workspace");
        std::fs::create_dir(&workspace)?;
        harw_home::trust::trust_project(&home, &workspace)?;
        let state = File::open(temp.path())?;
        let jobs = JobStore::new(&profile);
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
                instance_id: AssistantInstanceId::parse("named-assistant")?,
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
        let (detached, work_id, now, result) =
            admit_fixture(&home, &workspace, &state, &record, &owner, &jobs, plan_only)?;
        let original = |_: &DeviceId| Ok(owner.clone());
        let recover = || ApprovedWorkDriver::read(&state, &record, &jobs, &work_id, original);
        let approved = recover()?;
        let request = approved.selector(NonZeroU64::MIN);
        let encoded = request.encode_document()?;
        assert!(AssistantWorkDriverStatusRequest::decode_document(&encoded)? == request);
        let encoded = String::from_utf8(encoded)?;
        assert!(!encoded.contains("private job details"));
        assert!(!encoded.contains(detached.work.session.as_str()));
        let mut forged = request.clone();
        forged.admission = ContentDigest::of(b"bare job ID is insufficient");
        assert!(recover()?.status(&forged, now).is_err());
        let mut substituted = owner.clone();
        substituted.key_fingerprint = [9; 32];
        assert!(
            ApprovedWorkDriver::read(&state, &record, &jobs, &work_id, |_| Ok(substituted))
                .is_err()
        );
        let mut changed = record.clone();
        changed.config_revision = changed.config_revision.checked_add(1).ok_or("revision")?;
        // Admitted work outlives a later configuration, but not a pause.
        ApprovedWorkDriver::read(&state, &changed, &jobs, &work_id, original)?;
        changed.lifecycle.state = harw_session_host::uia_catalog::PersonalUiaState::Paused;
        assert!(ApprovedWorkDriver::read(&state, &changed, &jobs, &work_id, original).is_err());
        approved.require_local_workspace(&jobs, &home, &workspace)?;
        assert!(
            approved
                .require_local_workspace(&jobs, &home, temp.path())
                .is_err()
        );
        assert!(approved.success_report(&jobs, NonZeroU64::MIN).is_err());
        let ready = approved.status(&request, now)?;
        assert_eq!(ready.state, AssistantJobState::Ready);
        assert_eq!(ready.attempt_epoch, 0);
        // The list reads the same state and attempt as the exact selector.
        let mut links = origin::linked_jobs(&state, &record, 8)?.jobs;
        let mut link = links.pop().ok_or("missing link")?;
        assert!(links.is_empty() && link.job == work_id);
        let same = |link: &origin::JobLink,
                    status: &AssistantWorkDriverStatusReply,
                    now: Timestamp|
         -> Result<bool, HostError> {
            Ok(observe_linked(&jobs, link, now)?.is_some_and(|seen| {
                seen.job.job.id == work_id
                    && seen.state == status.state
                    && seen.attempt == status.attempt_epoch
            }))
        };
        assert!(same(&link, &ready, now)?);

        let ttl = SignedDuration::from_secs(5);
        let mut claim = jobs.claim(
            &work_id,
            &ClaimRequest {
                worker_id: "fixture-worker".into(),
                lease_ttl: ttl,
                now,
            },
        )?;
        let mut observed = recover()?.status(&request, now)?;
        assert_eq!(observed.state, AssistantJobState::Running);
        assert_eq!(observed.attempt_epoch, claim.lease.epoch);
        assert!(observed.follows(&ready));
        assert!(same(&link, &observed, now)?);
        link.job = WorkId::new();
        assert!(observe_linked(&jobs, &link, now)?.is_none());
        link.job = work_id.clone();
        let epoch = NonZeroU64::MIN
            .checked_add(1)
            .ok_or("coordinator successor")?;
        let after = recover()?;
        assert!(after.success_report(&jobs, epoch).is_err());
        let repinned = after.selector(epoch);
        assert_eq!(repinned.admission, request.admission);
        let mut now = now;
        for pause in 1..=pauses {
            now = now.checked_add(pause_step)?;
            let checkpoint = serde_json::from_value(serde_json::json!({
                "schema_version": harw_ops::work_driver::WORK_DRIVER_STATE_SCHEMA_VERSION,
                "work_id": work_id,
                "iteration": pause,
                "updated_at": now,
                "paused_lease_epoch": claim.token.epoch,
            }))?;
            harw_ops::work_driver::write_state_sidecar(&jobs, &claim.token, &checkpoint)?;
            jobs.complete(
                &work_id,
                &CompleteRequest {
                    token: claim.token.clone(),
                    completed_at: now,
                    outcome: JobOutcome::Blocked {
                        reason: "private question".into(),
                    },
                },
            )?;
            let blocked = recover()?.status(&repinned, now)?;
            assert_eq!(blocked.state, AssistantJobState::Blocked);
            assert!(same(&link, &blocked, now)?);
            assert!(blocked.follows(&observed));
            assert!(recover()?.success_report(&jobs, epoch).is_err());
            let reopened = JobStore::new(&profile);
            let start = ClaimRequest {
                worker_id: "resumed-worker".into(),
                lease_ttl: ttl,
                now: now.checked_add(pause_step)?,
            };
            assert!(reopened.claim(&work_id, &start).is_err());
            let stop = cancel_at.filter(|_| pause == pauses);
            let pending = if stop == Some(JobState::Blocked) {
                blocked
            } else {
                let pause = reopened
                    .work_driver_pause(&reopened.get(&work_id)?)?
                    .ok_or("missing parked question")?;
                reopened.unblock_reviewed(
                    &work_id,
                    Some(&pause.approval_id),
                    start.now,
                    ApprovalActor::Operator {
                        id: "local-command".into(),
                    },
                    Some("private answer".into()),
                )?;
                let ready = recover()?.status(&repinned, start.now)?;
                assert_eq!(ready.state, AssistantJobState::Ready);
                assert!(ready.follows(&blocked));
                ready
            };
            if let Some(phase) = stop {
                let prior = reopened.get(&work_id)?;
                let operator = ApprovalActor::Operator {
                    id: "local-command".into(),
                };
                let transition = reopened.cancel_or_deny_blocked(
                    &work_id,
                    &CancelRequest {
                        cancelled_at: start.now,
                        cancelled_by: operator.clone(),
                        reason: "stop before another claim".into(),
                    },
                )?;
                assert_eq!(transition.previous_state, phase);
                assert!(transition.prior_lease.is_none());
                let store = JobStore::new(&profile);
                let cancelled = store.get(&work_id)?;
                assert_eq!(cancelled.lease_epoch, prior.lease_epoch);
                assert!(store.claim_exact(&prior, &start).is_err());
                let read = ApprovedWorkDriver::read(&state, &record, &store, &work_id, original)?;
                assert!(read.success_report(&store, epoch).is_err());
                let status = read.status(&repinned, start.now)?;
                assert_eq!(status.state, AssistantJobState::Cancelled);
                assert_eq!(status.attempt_epoch, ATTEMPT_EPOCH);
                assert!(status.follows(&pending));
                assert_eq!(store.get(&work_id)?, cancelled);

                // Requeueing cannot authorize a new claim, even at the exact
                // timestamp of the original admission or the previous pause.
                store.retry(
                    &work_id,
                    &harw_session_store::RetryRequest {
                        retried_at: start.now,
                        retried_by: operator,
                    },
                )?;
                assert!(recover().is_err());
                let store = JobStore::new(&profile);
                let retried = store.get(&work_id)?;
                assert_eq!(retried.job.state, JobState::Ready);
                assert_eq!(retried.job.attempts, 1);
                assert_eq!(retried.not_before, start.now);
                if pause_step == SignedDuration::ZERO {
                    assert_eq!(retried.not_before, retried.submitted_at);
                }
                for attempt in [
                    store.claim_exact(&retried, &start),
                    store.claim(&work_id, &start),
                ] {
                    assert!(matches!(
                        attempt,
                        Err(harw_session_store::SessionStoreError::JobApprovalMismatch { work_id: rejected })
                            if rejected == work_id
                    ));
                }
                // A stale worker cannot turn this retry into a reported
                // expiry of the approved attempt by reusing the reserved text.
                assert!(
                    store
                        .complete(
                            &work_id,
                            &CompleteRequest {
                                token: claim.token.clone(),
                                completed_at: start.now,
                                outcome: JobOutcome::Failed {
                                    reason: LEASE_EXPIRED_EXHAUSTED_REASON.into(),
                                },
                            },
                        )
                        .is_err()
                );
                assert_eq!(JobStore::new(&profile).get(&work_id)?, retried);
                assert!(observed_attempt(&store, &retried).is_none());
                assert!(recover().is_err());
                return Ok(());
            }
            let stale = claim.token;
            let row = reopened.get(&work_id)?;
            claim = reopened.claim_exact(&row, &start)?;
            assert!(claim.token.epoch > stale.epoch);
            now = start.now;
            let outdated = CompleteRequest {
                token: stale,
                completed_at: now,
                outcome: JobOutcome::Succeeded {
                    result: result.clone(),
                },
            };
            assert!(reopened.complete(&work_id, &outdated).is_err());
            observed = recover()?.status(&repinned, now)?;
            assert_eq!(observed.state, AssistantJobState::Running);
            assert_eq!(observed.attempt_epoch, ATTEMPT_EPOCH);
            assert!(observed.follows(&pending));
            assert!(!serde_json::to_string(&observed)?.contains("private answer"));
            assert!(recover()?.status(&forged, now).is_err());
        }
        let after = recover()?;
        if terminal_state == AssistantJobState::Completed {
            let at = now.checked_add(SignedDuration::from_secs(1))?;
            jobs.complete(
                &work_id,
                &CompleteRequest {
                    token: claim.token,
                    completed_at: at,
                    outcome: JobOutcome::Succeeded { result },
                },
            )?;
            let reopened = JobStore::new(&profile);
            let before = reopened.get(&work_id)?;
            let fresh = ApprovedWorkDriver::read(&state, &record, &reopened, &work_id, original)?;
            fresh.require_local_workspace(&reopened, &home, &workspace)?;
            let receipt = fresh.success_receipt(epoch)?;
            let text = fresh.success_report(&reopened, epoch)?;
            assert_eq!(text, recover()?.success_report(&jobs, epoch)?);
            assert_eq!(text, harw_memory::facts::redact(&text));
            assert_eq!(
                text,
                format!(
                    "WorkDriver receipt {receipt}.\nCoordinator epoch at review 2, attempt 1, \
                     job revision {}. The job completed successfully. This receipt does not \
                     establish verification, owner acceptance or publication.\n",
                    before.revision,
                )
            );
            assert_ne!(receipt, fresh.success_receipt(NonZeroU64::MIN)?);
            let mut altered = recover()?;
            altered.admission = forged.admission;
            assert_ne!(receipt, altered.success_receipt(epoch)?);
            altered.admission = request.admission;
            altered.job.revision += 1;
            assert_ne!(receipt, altered.success_receipt(epoch)?);
            altered.job.revision = before.revision;
            let completion = altered
                .job
                .completion
                .as_mut()
                .ok_or("missing completion")?;
            let JobOutcome::Succeeded { result } = &mut completion.outcome else {
                return Err("wrong outcome".into());
            };
            let mut wrong = result.clone();
            wrong["job_id"] = serde_json::json!("another job");
            assert!(!matches_proposal(&before, &wrong));
            let mut other_target = result.clone();
            if plan_only {
                other_target["plan_revision"] = serde_json::json!(6);
            } else {
                other_target["goal_id"] = serde_json::json!("another goal");
            }
            assert!(!matches_proposal(&before, &other_target));
            result["summary"] = serde_json::json!("different private outcome");
            assert_ne!(receipt, altered.success_receipt(epoch)?);
            assert!(altered.success_report(&reopened, epoch).is_err());
            altered.job.completion = None;
            assert!(altered.success_receipt(epoch).is_err());
            if pauses != 0 {
                let mut stale = before.clone();
                stale.job.attempts = 1;
                assert!(observed_attempt(&reopened, &stale).is_none());
                stale = before.clone();
                stale.lease_epoch += 1;
                assert!(observed_attempt(&reopened, &stale).is_none());
                let approval = reopened.get_approval(&work_id)?.ok_or("missing unblock")?;
                let mut changed = approval.clone();
                changed.note = Some("different answer".into());
                let store = harw_job_store::RecordStore::<StoredJob>::open_existing_ambient(
                    reopened.root(),
                )?
                .ok_or("job store")?;
                let replace = |row: &harw_session_store::JobApproval|
                 -> Result<(), Box<dyn std::error::Error>> {
                    store.write_sidecar("approvals", work_id.as_str(), &serde_json::to_vec(row)?)?;
                    Ok(())
                };
                replace(&changed)?;
                assert!(fresh.success_report(&reopened, epoch).is_err());
                assert_ne!(recover()?.success_receipt(epoch)?, receipt);
                changed.revision = before.revision;
                replace(&changed)?;
                assert!(recover().is_err());
                // A prior pause may have a plausible revision and timestamp
                // but cannot stand in for the release of this exact claim.
                assert_eq!(approval.unblocked_lease_epoch, Some(u64::from(pauses)));
                for fence in [None, Some(u64::from(pauses) - 1), Some(before.lease_epoch)] {
                    changed = approval.clone();
                    changed.unblocked_lease_epoch = fence;
                    replace(&changed)?;
                    assert!(recover().is_err());
                    assert!(fresh.success_report(&reopened, epoch).is_err());
                }
                changed = approval.clone();
                changed.work_id = WorkId::from_str("foreign-job");
                replace(&changed)?;
                assert!(recover().is_err());
                replace(&approval)?;
                assert_eq!(recover()?.success_report(&jobs, epoch)?, text);
            }
            let terminal = fresh.status(&repinned, at)?;
            assert_eq!(terminal.state, AssistantJobState::Completed);
            assert_eq!(terminal.job_revision, before.revision);
            assert!(terminal.follows(&observed));
            let wire = serde_json::to_string(&terminal)?;
            assert!(!wire.contains("private proposal"));
            assert!(!wire.contains("private job details"));
            assert!(!wire.contains(detached.work.session.as_str()));
            assert_eq!(reopened.get(&work_id)?, before);
            return Ok(());
        }
        let expired = after.status(&repinned, now.checked_add(ttl)?)?;
        assert_eq!(expired.state, AssistantJobState::OutcomeUnknown);
        assert_eq!(expired.job_revision, observed.job_revision);
        assert!(expired.follows(&observed));
        assert!(!observed.follows(&expired));
        let mut delayed = expired.clone();
        delayed.state = AssistantJobState::Running;
        delayed.job_revision += 1;
        assert!(!delayed.follows(&expired));
        for state in [
            AssistantJobState::Completed,
            AssistantJobState::Cancelled,
            AssistantJobState::Failed,
            AssistantJobState::TimedOut,
        ] {
            let terminal = AssistantWorkDriverStatusReply {
                state,
                job_revision: expired.job_revision + 1,
                ..expired.clone()
            };
            assert!(terminal.follows(&expired));
            for stale in [AssistantJobState::Ready, AssistantJobState::Running] {
                let revived = AssistantWorkDriverStatusReply {
                    state: stale,
                    job_revision: terminal.job_revision + 1,
                    ..terminal.clone()
                };
                assert!(!revived.follows(&terminal));
            }
        }
        assert_eq!(jobs.get(&work_id)?.job.state, JobState::Running);

        let terminal_at = claim.lease.expires_at;
        if terminal_state == AssistantJobState::Cancelled {
            let transition = jobs.cancel(
                &work_id,
                &CancelRequest {
                    cancelled_at: terminal_at,
                    cancelled_by: ApprovalActor::Operator {
                        id: "fixture-operator".to_owned(),
                    },
                    reason: "stop fixture worker".to_owned(),
                },
            )?;
            assert_eq!(transition.previous_state, JobState::Running);
        } else {
            let page = jobs.reconcile_expired(terminal_at, 1, None)?;
            assert_eq!(page.expired.len(), 1);
            assert_eq!(page.expired[0].work_id, work_id);
            assert!(page.expired[0].retry_scheduled_for.is_none());
        }
        let terminal_row = jobs.get(&work_id)?;
        assert_eq!(
            terminal_row.lease_epoch,
            RETIRED_FIRST_ATTEMPT_FENCE + u64::from(pauses)
        );
        let mut unrelated_fence = terminal_row.clone();
        unrelated_fence.lease_epoch += 1;
        assert!(observed_attempt(&jobs, &unrelated_fence).is_none());
        let mut unverified_terminal = terminal_row.clone();
        unverified_terminal.completion = None;
        assert!(observed_attempt(&jobs, &unverified_terminal).is_none());

        // Both the original viewer and a freshly reauthorized viewer can
        // read the same terminal row without changing the execution fence.
        assert!(recover()?.success_report(&jobs, epoch).is_err());
        let final_original = recover()?.status(&request, terminal_at)?;
        let final_repinned = recover()?.status(&repinned, terminal_at)?;
        assert_eq!(final_original.state, terminal_state);
        assert_eq!(final_original.attempt_epoch, observed.attempt_epoch);
        assert_eq!(final_original.job_revision, terminal_row.revision);
        assert_eq!(final_original.job_revision, final_repinned.job_revision);
        assert_eq!(final_original.attempt_epoch, final_repinned.attempt_epoch);
        assert!(final_repinned.follows(&expired));
        assert!(final_repinned.follows(&final_original));
        assert_eq!(jobs.get(&work_id)?, terminal_row);
        if terminal_state == AssistantJobState::Cancelled && pauses != 0 {
            jobs.retry(
                &work_id,
                &harw_session_store::RetryRequest {
                    retried_at: terminal_at,
                    retried_by: ApprovalActor::Operator {
                        id: "local-command".into(),
                    },
                },
            )?;
            let retry = jobs.get(&work_id)?;
            assert_eq!(retry.job.state, JobState::Ready);
            assert!(recover().is_err());
            assert_eq!(jobs.get(&work_id)?, retry);
        }
        Ok(())
    }
}
