//! Reuse the tenant-scoped overview projection for independent job visits.
//! A cursor describes the same immutable launch and monotone record position.

use super::*;
use harw_protocol::channel::{JobAction, JobControl, JobEvents, JobObservation};
use harw_types::ContentDigest;

#[cfg(test)]
mod tests;

pub(super) fn cursor(record: &StoredJob, audience: ContentDigest) -> Result<JobCursor, HostError> {
    let source = serde_json::to_vec(&(
        "harw.job-observation.source/v1",
        audience,
        &record.scope,
        &record.job.id,
        &record.job.kind,
        record.submitted_at,
    ))
    .map_err(|_| HostError::Revoked)?;
    Ok(JobCursor {
        work_id: record.job.id.clone(),
        source: ContentDigest::of(&source),
        attempt: record.job.attempts,
        lease_epoch: record.lease_epoch,
        revision: record.revision,
    })
}

pub(super) fn detail(record: &StoredJob) -> JobDetail {
    let now = Timestamp::now();
    JobDetail {
        job: row_of(record, now),
        spec_summary: spec_summary(&record.input),
        history: history_of(record),
        holder: active_lease(record, now).map(|lease| lease.holder.clone()),
        output_tail: output_tail(record),
    }
}

impl Overview {
    pub(crate) fn job_events(
        &self,
        tenant: Option<&TenantId>,
        audience: ContentDigest,
        input: &JobEvents,
    ) -> Result<JobObservation, HostError> {
        let row = self.visible_job(tenant, input.work_id.as_str())?;
        let cursor = cursor(&row, audience)?;
        let progress = cursor
            .progress(input.after.as_ref())
            .ok_or(HostError::Revoked)?;
        Ok(JobObservation {
            cursor,
            progress,
            detail: detail(&row),
        })
    }

    pub(crate) fn job_control(
        &self,
        tenant: Option<&TenantId>,
        audience: ContentDigest,
        actor: &ApprovalActor,
        input: &JobControl,
    ) -> Result<CommandRunResult, HostError> {
        let row = self.visible_job(tenant, input.expected.work_id.as_str())?;
        if cursor(&row, audience)? != input.expected {
            return Err(HostError::Busy(
                "job changed, refresh before deciding".into(),
            ));
        }
        let store = self.store()?;
        let outcome = match input.action {
            JobAction::Cancel => store
                .cancel_observed(
                    &row,
                    &CancelRequest {
                        cancelled_at: Timestamp::now(),
                        cancelled_by: actor.clone(),
                        reason: "abgebrochen über die Übersicht".to_owned(),
                    },
                )
                .map(|event| event.revision),
            JobAction::Retry => store
                .retry_observed(
                    &row,
                    &RetryRequest {
                        retried_at: Timestamp::now(),
                        retried_by: actor.clone(),
                    },
                )
                .map(|event| event.revision),
        };
        match outcome {
            Ok(revision) => {
                let action = match input.action {
                    JobAction::Cancel => "abgebrochen",
                    JobAction::Retry => "erneut angefordert",
                };
                let mut result = applied(format!(
                    "Job {} {action} (Revision {revision}).",
                    row.job.id
                ));
                result.data = Some(serde_json::json!({
                    "request": input.client_msg_id, "expected": input.expected, "revision": revision,
                }));
                Ok(result)
            }
            Err(SessionStoreError::JobClaimChanged { .. }) => Err(HostError::Busy(
                "job changed, refresh before deciding".into(),
            )),
            Err(error) => Ok(refused(&error)),
        }
    }
}
