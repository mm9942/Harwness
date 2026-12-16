//! Project a final, fenced read-only cycle without creating a second ledger.
//! Both callers first resolve the original occurrence and a live observer.

use std::{num::NonZeroU64, path::Path};

use harw_job_runtime::{JobDisposition, JobOutcome, JobState, StoredJob};
use harw_plan_bridge::{
    CYCLE_RECORD_SCHEMA, CycleRecord, CycleRunOutcome, CycleStore, CycleTerminal,
    cycle_job::IntentCycleJobInput, job_outcome, trigger_cycle::PersonalTriggerCycles,
};
use harw_protocol::uia::AssistantCycleResult;
use harw_session_host::HostError;
use harw_session_store::{
    ApprovalStore, JobStore, TriggerAdmissionStore,
    trigger::{TriggerJobState, TriggerJobStatus},
};
use harw_types::{ContentDigest, WorkId};

use crate::{
    personal_uia_cycle::{recover_owner_status, trigger_key},
    personal_uia_grant::Target,
};

fn unavailable() -> HostError {
    HostError::Storage("A verified Personal UIA result is unavailable".into())
}

/// Only a successful terminal row has a completion proposal. Other states
/// remain individually observable, including blocked jobs and cancellations.
pub(crate) fn verified(
    jobs: &JobStore,
    status: &TriggerJobStatus,
) -> Result<Option<AssistantCycleResult>, HostError> {
    Ok(verified_checkpoint(jobs, status)?.map(|(result, _)| result))
}

fn verified_checkpoint(
    jobs: &JobStore,
    status: &TriggerJobStatus,
) -> Result<Option<(AssistantCycleResult, ContentDigest)>, HostError> {
    if status.state != TriggerJobState::Completed && status.disposition != JobDisposition::Succeeded
    {
        return Ok(None);
    }
    let job = jobs.get(&status.work_id).map_err(|_| unavailable())?;
    if !matches_completed_attempt(status, &job) {
        return Err(unavailable());
    }
    let store = CycleStore::open_existing_in_job_root(jobs.root())
        .map_err(|_| unavailable())?
        .ok_or_else(unavailable)?;
    let cycle = store
        .load(status.work_id.as_str())
        .map_err(|_| unavailable())?;
    let (result, digest) = project(&job, &cycle).ok_or_else(unavailable)?;
    // A replacement row can never inherit a prior completion. Reading a
    // result does not advance observation or delivery cursors.
    if jobs.get(&status.work_id).map_err(|_| unavailable())? != job {
        return Err(unavailable());
    }
    Ok(digest.map(|digest| (result, digest)))
}

fn matches_completed_attempt(status: &TriggerJobStatus, job: &StoredJob) -> bool {
    status.state == TriggerJobState::Completed
        && status.disposition == JobDisposition::Succeeded
        && status.revision != 0
        && job.job.id == status.work_id
        && job.revision == status.revision
        && job.job.updated_at == status.updated_at
        && job.job.state == JobState::Completed
        && job.disposition() == status.disposition
        && job.lease.is_none()
        && job.cancellation.is_none()
        && job
            .completion
            .as_ref()
            .is_some_and(|completion| completion.completed_at == status.updated_at)
}

fn project(
    job: &StoredJob,
    cycle: &CycleRecord,
) -> Option<(AssistantCycleResult, Option<ContentDigest>)> {
    let input = IntentCycleJobInput::from_job(job).ok()?;
    let checkpoint = &cycle.checkpoint;
    if input.tenant.as_ref() != Some(job.scope.tenant())
        || input.intent_id != format!("intent-{}", job.job.id.as_str())
        || cycle.schema_version != CYCLE_RECORD_SCHEMA
        || cycle.work_id != job.job.id
        || cycle.cycle_id != input.cycle_id
        || cycle.in_flight.is_some()
        || checkpoint.fence.epoch != job.lease_epoch
    {
        return None;
    }
    let plan = input.spec.plan(&input.intent_id).ok()?;
    let verified_criteria = plan.verified_criteria_at_completion(checkpoint)?;
    let JobOutcome::Succeeded {
        result: mut expected,
    } = job_outcome(
        &cycle.cycle_id,
        Ok(CycleRunOutcome::Terminal {
            terminal: CycleTerminal::CompletionProposed,
            checkpoint: checkpoint.clone(),
        }),
    )
    else {
        return None;
    };
    let JobOutcome::Succeeded { result: actual } = &job.completion.as_ref()?.outcome else {
        return None;
    };
    let digest = if actual == &expected {
        Some(serde_json::from_value(expected.as_object_mut()?.remove("checkpoint_digest")?).ok()?)
    } else {
        // Older completions can still show their lifecycle, but lack an exact
        // checkpoint commitment and cannot authorize a verified result.
        expected.as_object_mut()?.remove("checkpoint_digest")?;
        if actual != &expected {
            return None;
        }
        None
    };
    Some((
        AssistantCycleResult {
            attempt_epoch: NonZeroU64::new(job.lease_epoch)?,
            sequence: NonZeroU64::new(checkpoint.fence.sequence)?,
            verified_criteria,
            requires_owner_acceptance: true,
        },
        digest,
    ))
}

/// Called under the exact local owner's membership and catalog guards for
/// both preview and confirmation. No submission, transcript or artifact text
/// is carried to the selected model by this operation.
pub(crate) fn fact_body(
    home: &Path,
    target: &Target,
    trigger: &WorkId,
    work: &WorkId,
) -> Result<String, HostError> {
    Ok(reviewed_cycle(home, target, trigger, work)?.0)
}

/// Return the counts and the authenticated text from the same fenced read.
/// Neither callers nor reflection candidates get to supply verified counts.
pub(crate) fn reviewed_cycle(
    home: &Path,
    target: &Target,
    trigger: &WorkId,
    work: &WorkId,
) -> Result<(String, AssistantCycleResult), HostError> {
    crate::personal_uia_cycle::require_local_writer(target)?;
    let profile = harw_home::profile_dir(home, target.profile_name()).map_err(|_| unavailable())?;
    let directory = target.instance_dir();
    let approvals = ApprovalStore::new(&directory);
    let triggers = TriggerAdmissionStore::new(&directory);
    let jobs = JobStore::new(&profile);
    let cycles = PersonalTriggerCycles::new(&approvals, &triggers, &jobs);
    let key = trigger_key(target.record(), trigger.clone())?;
    let status = recover_owner_status(home, &cycles, &triggers, &jobs, &key, work)?;
    let (result, checkpoint_digest) =
        verified_checkpoint(&jobs, &status)?.ok_or_else(unavailable)?;
    let reference = ContentDigest::of(
        &serde_json::to_vec(&(
            "harw.personal-uia.reviewed-result/v1",
            &target.record().instance,
            &target.record().canonical_session,
            trigger,
            work,
            status.revision,
            checkpoint_digest,
            result,
        ))
        .map_err(|_| unavailable())?,
    );
    Ok((report(reference, result), result))
}

// Only internal rendering and its cross-module disclosure regression test use this.
pub(crate) fn report(reference: ContentDigest, result: AssistantCycleResult) -> String {
    format!(
        "Read-only cycle receipt {reference}.\nAttempt epoch {}, checkpoint {}. \
         All {} acceptance checks were independently verified at the recorded checkpoint. \
         The worker proposed completion. Owner acceptance remains outstanding.\n",
        result.attempt_epoch, result.sequence, result.verified_criteria,
    )
}

#[cfg(test)]
#[path = "personal_uia_result/tests.rs"]
mod end_to_end_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{TestResult, ctx, some_or};

    #[test]
    fn unavailable_attempt_cannot_create_a_ledger_by_observation() -> TestResult {
        let home = tempfile::tempdir().map_err(ctx("temporary profile"))?;
        let jobs = JobStore::new(home.path());
        let mut status = TriggerJobStatus {
            work_id: WorkId::try_from_str("uia-read-only-result").map_err(ctx("work id"))?,
            revision: 3,
            updated_at: jiff::Timestamp::UNIX_EPOCH,
            state: TriggerJobState::Running,
            disposition: JobDisposition::Active,
        };
        assert!(
            verified(&jobs, &status)
                .map_err(ctx("running status"))?
                .is_none()
        );
        status.state = TriggerJobState::OutcomeUnknown;
        assert!(
            verified(&jobs, &status)
                .map_err(ctx("unknown outcome"))?
                .is_none()
        );
        status.state = TriggerJobState::Completed;
        assert!(verified(&jobs, &status).is_err());
        status.disposition = JobDisposition::Succeeded;
        assert!(verified(&jobs, &status).is_err());
        assert!(!jobs.root().exists());
        Ok(())
    }

    #[test]
    fn result_disclosure_contains_only_a_stable_receipt_and_typed_counts() -> TestResult {
        let private = b"private objective /tmp/work/example";
        let result = AssistantCycleResult {
            attempt_epoch: NonZeroU64::MIN,
            sequence: some_or(NonZeroU64::new(4), "sequence")?,
            verified_criteria: std::num::NonZeroU32::MIN,
            requires_owner_acceptance: true,
        };
        let text = report(ContentDigest::of(private), result);
        assert!(text.contains("Owner acceptance remains outstanding."));
        assert!(text.ends_with('\n'));
        assert!(!text.contains("private") && !text.contains("/tmp/"));
        assert_eq!(text, report(ContentDigest::of(private), result));
        Ok(())
    }
}
