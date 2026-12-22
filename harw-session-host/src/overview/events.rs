//! Reuse the tenant-scoped overview projection for independent job visits.
//! A cursor describes the same immutable launch and monotone record position.

use super::*;
use harw_protocol::channel::{JobAction, JobControl, JobEvents, JobObservation};

#[cfg(test)]
mod tests;

/// The observed identity of a job. For a project job it includes the ledger, so
/// it never matches a job of another ledger.
pub(super) fn cursor(
    ledger: Option<&LedgerId>,
    record: &StoredJob,
    audience: ContentDigest,
) -> Result<JobCursor, HostError> {
    let source = match ledger {
        None => serde_json::to_vec(&(
            "harw.job-observation.source/v1",
            audience,
            &record.scope,
            &record.job.id,
            &record.job.kind,
            record.submitted_at,
        )),
        Some(ledger) => serde_json::to_vec(&(
            "harw.job-observation.source/v2",
            audience,
            ledger.as_str(),
            &record.scope,
            &record.job.id,
            &record.job.kind,
            record.submitted_at,
        )),
    }
    .map_err(|_| HostError::Revoked)?;
    Ok(JobCursor {
        work_id: projects::wire_id(ledger, &record.job.id),
        source: ContentDigest::of(&source),
        attempt: record.job.attempts,
        lease_epoch: record.lease_epoch,
        revision: record.revision,
    })
}

pub(super) fn detail(ledger: Option<&LedgerId>, record: &StoredJob) -> JobDetail {
    let now = Timestamp::now();
    JobDetail {
        job: listed_row(ledger, record, now),
        spec_summary: spec_summary(&record.input),
        history: history_of(record),
        holder: active_lease(record, now).map(|lease| lease.holder.clone()),
        output_tail: output_tail(record),
    }
}

impl Overview {
    /// `jobs.events.v1`: one job and its progress since the cursor in `input`.
    ///
    /// # Errors
    /// [`HostError::NotFound`] for an unknown or foreign job,
    /// [`HostError::Revoked`] for a cursor of another job or audience.
    pub fn job_events(
        &self,
        tenant: Option<&TenantId>,
        audience: ContentDigest,
        input: &JobEvents,
    ) -> Result<JobObservation, HostError> {
        self.jobs_view(JobLedgers::Profile)
            .job_events(tenant, audience, input)
    }

    /// `jobs.control.v1`: cancels or retries exactly the observed job.
    ///
    /// # Errors
    /// [`HostError::NotFound`] for an unknown or foreign job,
    /// [`HostError::Busy`] when it changed since it was observed.
    pub fn job_control(
        &self,
        tenant: Option<&TenantId>,
        audience: ContentDigest,
        actor: &ApprovalActor,
        input: &JobControl,
    ) -> Result<CommandRunResult, HostError> {
        self.jobs_view(JobLedgers::Profile)
            .job_control(tenant, audience, actor, input)
    }
}

impl JobsView<'_> {
    /// As [`Overview::job_events`]. Reads only the ledger the id names.
    ///
    /// # Errors
    /// As for [`Overview::job_events`], and [`HostError::Busy`] when the project
    /// of the job cannot be read.
    pub fn job_events(
        &self,
        tenant: Option<&TenantId>,
        audience: ContentDigest,
        input: &JobEvents,
    ) -> Result<JobObservation, HostError> {
        let found = self.find(tenant, input.work_id.as_str())?;
        let cursor = cursor(found.ledger.as_ref(), &found.record, audience)?;
        let progress = cursor
            .progress(input.after.as_ref())
            .ok_or(HostError::Revoked)?;
        Ok(JobObservation {
            cursor,
            progress,
            detail: detail(found.ledger.as_ref(), &found.record),
        })
    }

    /// As [`Overview::job_control`], only in the ledger where the job was
    /// observed.
    ///
    /// # Errors
    /// As for [`Overview::job_control`], and [`HostError::Busy`] when the project
    /// of the job cannot be read.
    pub fn job_control(
        &self,
        tenant: Option<&TenantId>,
        audience: ContentDigest,
        actor: &ApprovalActor,
        input: &JobControl,
    ) -> Result<CommandRunResult, HostError> {
        let found = self.find(tenant, input.expected.work_id.as_str())?;
        if cursor(found.ledger.as_ref(), &found.record, audience)? != input.expected {
            return Err(HostError::Busy(
                "job changed, refresh before deciding".into(),
            ));
        }
        let store = &found.store;
        let outcome = match input.action {
            JobAction::Cancel => store
                .cancel_observed(
                    &found.record,
                    &CancelRequest {
                        cancelled_at: Timestamp::now(),
                        cancelled_by: actor.clone(),
                        reason: "abgebrochen über die Übersicht".to_owned(),
                    },
                )
                .map(|event| event.revision),
            JobAction::Retry => store
                .retry_observed(
                    &found.record,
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
                    found.wire_id()
                ));
                result.data = Some(serde_json::json!({
                    "request": input.client_msg_id, "expected": input.expected, "revision": revision,
                }));
                Ok(result)
            }
            Err(SessionStoreError::JobClaimChanged { .. }) => Err(HostError::Busy(
                "job changed, refresh before deciding".into(),
            )),
            Err(error) => Ok(found.refused(&error)),
        }
    }
}
