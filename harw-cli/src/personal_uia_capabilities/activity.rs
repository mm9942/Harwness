//! Owner export and verification of existing personal WorkDriver admissions.

use std::{fs::File, num::NonZeroU64, path::Path};

use harw_job_runtime::{JobDisposition, JobOutcome, JobState, StoredJob};
use harw_job_store::LEASE_EXPIRED_EXHAUSTED_REASON;
use harw_protocol::uia::{
    AssistantInstanceRef, AssistantJobState, AssistantWorkDriverStatusReply,
    AssistantWorkDriverStatusRequest, CoordinatorRef,
};
use harw_session_host::{
    HostError, membership::VerifiedUserMembership, record::RecordStore,
    uia_catalog::PersonalUiaRecord,
};
use harw_session_store::JobStore;
use harw_types::{ApprovalActor, ContentDigest, IngressSurface, WorkId};
use jiff::Timestamp;

use super::{DetachedOrigin, open_target, origin, owner_fingerprint};
use crate::{cli::GlobalArgs, output::Printer};

const ATTEMPT_EPOCH: u64 = 1;
const RETIRED_FIRST_ATTEMPT_FENCE: u64 = ATTEMPT_EPOCH + 1;

fn unavailable() -> HostError {
    HostError::NotFound
}

/// The verified local binding and one atomic JobStore read. No private
/// source fields are released in the exported selector or status reply.
pub(crate) struct ApprovedWorkDriver {
    origin: DetachedOrigin,
    origin_member: VerifiedUserMembership,
    job: StoredJob,
    attempt_epoch: u64,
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
        let local = crate::runtime_entry::local_principal(IngressSurface::Tui);
        if job.job.id != *work_id
            || !harw_ops::work_driver::is_work_driver_job(&job)
            || !matches!(job.scope.submitter(), ApprovalActor::Operator { id } if id == local.id())
            || job.job.retry.max_attempts != 1
            || job.job.attempts > 1
        {
            return Err(unavailable());
        }
        let attempt_epoch = observation_attempt_epoch(&job).ok_or_else(unavailable)?;
        // Both independently persisted work-origin records are checked above.
        // Commit to the job creation and its exact execution policy, excluding
        // only lifecycle and lease renewal fields that are expected to move.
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
            ContentDigest::of(&origin_bytes),
            ContentDigest::of(&launch),
        ))
        .map_err(|_| unavailable())?;
        Ok(Self {
            origin,
            origin_member: source_member,
            job,
            attempt_epoch,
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

    pub(crate) fn status(
        self,
        request: &AssistantWorkDriverStatusRequest,
        now: Timestamp,
    ) -> Result<AssistantWorkDriverStatusReply, HostError> {
        if self.selector(request.instance.coordinator.epoch) != *request {
            return Err(unavailable());
        }
        let state = match (self.job.job.state, self.job.disposition()) {
            (JobState::Pending, JobDisposition::Active) => AssistantJobState::Pending,
            (JobState::Ready, JobDisposition::Active) => AssistantJobState::Ready,
            (JobState::Running, JobDisposition::Active) => {
                let lease = self
                    .job
                    .lease
                    .as_ref()
                    .filter(|lease| {
                        lease.work_id == self.job.job.id && lease.epoch == self.job.lease_epoch
                    })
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
        };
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

/// Cancellation or lease-expiry reconciliation advances the store fence
/// while retiring the first attempt. Only the expected durable terminal
/// transitions still describe that same attempt.
fn observation_attempt_epoch(job: &StoredJob) -> Option<u64> {
    if job.lease_epoch <= ATTEMPT_EPOCH {
        return Some(job.lease_epoch);
    }
    if job.lease_epoch != RETIRED_FIRST_ATTEMPT_FENCE || job.lease.is_some() {
        return None;
    }
    let completion = job
        .completion
        .as_ref()
        .filter(|completion| completion.completed_at == job.job.updated_at)?;
    match (
        job.job.state,
        job.job.attempts,
        &completion.outcome,
        &job.cancellation,
    ) {
        (JobState::Cancelled, 0, JobOutcome::Cancelled { reason }, Some(cancel))
            if cancel.cancelled_at == completion.completed_at && &cancel.reason == reason =>
        {
            Some(ATTEMPT_EPOCH)
        }
        (JobState::Failed, 1, JobOutcome::Failed { reason }, None)
            if reason == LEASE_EXPIRED_EXHAUSTED_REASON =>
        {
            Some(ATTEMPT_EPOCH)
        }
        _ => None,
    }
}

pub(crate) fn export(
    global: &GlobalArgs,
    device: &str,
    instance: Option<&str>,
    raw_job: &str,
) -> Result<(), String> {
    let work_id = WorkId::try_from_str(raw_job).map_err(|_| "Ungültige WorkDriver-Auftrags-ID.")?;
    let (home, target) = open_target(global, device, instance)?;
    crate::personal_uia_cycle::require_local_writer(&target).map_err(|error| error.to_string())?;
    let cwd = std::env::current_dir().map_err(|error| error.to_string())?;
    let profile =
        harw_home::profile_dir(&home, target.profile_name()).map_err(|error| error.to_string())?;
    let jobs = JobStore::new(&profile);
    let records = RecordStore::new(&target.remote_dir().join("host"));
    let selector = target
        .with_current_work_directory(|directory, record| {
            let epoch = records.durable_epoch()?;
            records
                .with_stable_epoch(epoch.get(), || {
                    let approved =
                        ApprovedWorkDriver::read(directory, record, &jobs, &work_id, |source| {
                            if source != &target.member().device {
                                return Err(unavailable());
                            }
                            Ok(target.member().clone())
                        })?;
                    if !approved.origin.work.require_workspace(&home, &cwd)
                        || crate::chat_work_driver::personal_activity_route(&jobs, &cwd, &work_id)
                            .is_none()
                        || crate::chat_work_driver::check_local_record(&approved.job, &cwd).is_err()
                    {
                        return Err(unavailable());
                    }
                    Ok(approved.selector(epoch))
                })
                .ok_or_else(unavailable)?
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
mod tests {
    use harw_job_runtime::{Budget, Job, JobKind, JobScope, RetryPolicy};
    use harw_protocol::uia::{
        AssistantInstanceId, AssistantInstanceKey, AssistantScope, DefinitionRef,
    };
    use harw_session_host::uia_catalog::PersonalUiaModelRoute;
    use harw_session_store::{CancelRequest, ClaimRequest, CompleteRequest};
    use harw_tui::WorkDriverLaunchPhase;
    use harw_types::{DeviceId, ModelId, NodeId, ProviderId, SessionId, TenantId, WorkspaceId};
    use jiff::SignedDuration;

    use super::*;

    #[test]
    fn personal_status_checks_the_durable_launch_and_same_job_attempt_across_reselection()
    -> Result<(), Box<dyn std::error::Error>> {
        exercise_terminal_observation(AssistantJobState::Failed)
    }

    #[test]
    fn personal_status_retains_the_original_attempt_after_running_job_cancellation()
    -> Result<(), Box<dyn std::error::Error>> {
        exercise_terminal_observation(AssistantJobState::Cancelled)
    }

    #[test]
    fn successful_work_driver_reselection_exposes_no_private_proposal()
    -> Result<(), Box<dyn std::error::Error>> {
        exercise_terminal_observation(AssistantJobState::Completed)
    }

    fn exercise_terminal_observation(terminal_state: AssistantJobState)
    -> Result<(), Box<dyn std::error::Error>> {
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
            instance: AssistantInstanceKey {
                instance_id: AssistantInstanceId::parse("named-assistant")?,
                scope: AssistantScope {
                    issuer: node.clone(),
                    issuer_key_fingerprint: [1; 32],
                    tenant: tenant.clone(),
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
        let work = origin::WorkOrigin::new(&record, SessionId::new(), &home, &workspace)?;
        let detached = DetachedOrigin {
            device: owner.device.clone(),
            owner: owner_fingerprint(&owner)?,
            work,
            endpoint: ContentDigest::of(b"approved provider endpoint"),
        };
        let work_id = WorkId::from_str(format!(
            "work-driver-{}",
            ContentDigest::of(b"approved long-running job")
        ));
        origin::publish(&state, &record, &detached.work)?;
        crate::chat_work_driver::bind_personal_route(&home, &profile_name, &work_id, &detached)?;
        crate::chat_work_driver::personal_launcher(&home, profile_name, &workspace)(
            &work_id,
            WorkDriverLaunchPhase::Prepare,
        )?;
        let original = |_: &DeviceId| Ok(owner.clone());
        assert!(ApprovedWorkDriver::read(&state, &record, &jobs, &work_id, original).is_err());
        origin::link_job(&state, &detached.work, &work_id)?;
        assert!(ApprovedWorkDriver::read(&state, &record, &jobs, &work_id, original).is_err());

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
        jobs.admit(&StoredJob {
            job,
            scope: JobScope::new(
                tenant,
                WorkspaceId::try_from_str("fixture-workspace")?,
                ApprovalActor::Operator {
                    id: crate::runtime_entry::local_principal(IngressSurface::Tui)
                        .id()
                        .to_owned(),
                },
            ),
            input: serde_json::json!({"fixture": "private job details"}),
            submitted_at: now,
            not_before: now,
            lease: None,
            lease_epoch: 0,
            completion: None,
            cancellation: None,
            revision: 0,
            trace: None,
        })?;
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
        assert!(ApprovedWorkDriver::read(&state, &changed, &jobs, &work_id, original).is_err());
        let ready = approved.status(&request, now)?;
        assert_eq!(ready.state, AssistantJobState::Ready);
        assert_eq!(ready.attempt_epoch, 0);

        let ttl = SignedDuration::from_secs(5);
        let claim = jobs.claim(
            &work_id,
            &ClaimRequest {
                worker_id: "fixture-worker".into(),
                lease_ttl: ttl,
                now,
            },
        )?;
        let observed = recover()?.status(&request, now)?;
        assert_eq!(observed.state, AssistantJobState::Running);
        assert_eq!(observed.attempt_epoch, claim.lease.epoch);
        assert!(observed.follows(&ready));
        let epoch = NonZeroU64::MIN
            .checked_add(1)
            .ok_or("coordinator successor")?;
        let after = recover()?;
        let repinned = after.selector(epoch);
        assert_eq!(repinned.admission, request.admission);
        if terminal_state == AssistantJobState::Completed {
            let at = now.checked_add(SignedDuration::from_secs(1))?;
            jobs.complete(
                &work_id,
                &CompleteRequest {
                    token: claim.token,
                    completed_at: at,
                    outcome: JobOutcome::Succeeded {
                        result: serde_json::json!({
                            "source": "work-driver", "job_id": work_id.as_str(),
                            "proposal": {"status": "achieved", "evidence_summary": "private proposal"},
                        }),
                    },
                },
            )?;
            let reopened = JobStore::new(&profile);
            let before = reopened.get(&work_id)?;
            let fresh = ApprovedWorkDriver::read(&state, &record, &reopened, &work_id, original)?;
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
        assert_eq!(terminal_row.lease_epoch, RETIRED_FIRST_ATTEMPT_FENCE);
        let mut unrelated_fence = terminal_row.clone();
        unrelated_fence.lease_epoch += 1;
        assert!(observation_attempt_epoch(&unrelated_fence).is_none());
        let mut unverified_terminal = terminal_row.clone();
        unverified_terminal.completion = None;
        assert!(observation_attempt_epoch(&unverified_terminal).is_none());

        // Both the original viewer and a freshly reauthorized viewer can
        // read the same terminal row without changing the execution fence.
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
        Ok(())
    }
}
