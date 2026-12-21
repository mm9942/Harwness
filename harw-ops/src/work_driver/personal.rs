//! Replace the ordinary status and stop handlers in a Personal Work root.
//! Tool names, role ceilings and mandatory human approval survive the
//! replacement. No context or child service can fall back to a general job
//! handler if the local origin or controller is missing.

use std::sync::Arc;

use harw_job_runtime::StoredJob;
use harw_operations::{
    ApprovalPolicy, OpArgsSchema, OpContext, OpError, OpFuture, OpInput, OpOutput, Operation,
    OperationMeta, Surface, registry::OperationRegistry,
};
use harw_session_store::JobStore;
use harw_types::{ContentDigest, SessionId};
use serde::Deserialize;

use super::{has_admitted_launch, host_owns_launch, load_driver_job};

/// The application supplies this from local custody at work-session startup.
/// A stop review is an attempt selector, never the operator's approval.
pub trait PersonalDriverControl: Send + Sync {
    fn session(&self) -> &SessionId;
    fn allow_reviewed_stop(&self) -> bool;
    fn perform(
        &self,
        jobs: &JobStore,
        observed: &StoredJob,
        stop_review: Option<ContentDigest>,
    ) -> Result<OpOutput, OpError>;
}

#[derive(Deserialize, harw_macros::OpArgs)]
#[serde(deny_unknown_fields)]
struct Status {
    /// Exact personal WorkDriver ID from the selected assistant.
    job_id: String,
}

#[derive(Deserialize, harw_macros::OpArgs)]
#[serde(deny_unknown_fields)]
struct Stop {
    /// Exact personal WorkDriver ID from the selected assistant.
    job_id: String,
    /// Copy the current stop_review from work_driver.status before asking to stop this attempt.
    stop_review: String,
}

struct GuardedOperation {
    meta: OperationMeta,
    control: Arc<dyn PersonalDriverControl>,
    stop: bool,
}

fn unavailable() -> OpError {
    OpError::NotAvailable("No matching approved personal WorkDriver attempt.".into())
}

impl Operation for GuardedOperation {
    fn meta(&self) -> &OperationMeta {
        &self.meta
    }

    fn run<'a>(&'a self, ctx: &'a OpContext, input: OpInput) -> OpFuture<'a> {
        Box::pin(async move {
            if !input.invocation.is_model_tool() || ctx.session_id() != self.control.session() {
                return Err(unavailable());
            }
            let args = input.invocation.json_args().clone();
            let (id, stop_review) = if self.stop {
                let stop: Stop = serde_json::from_value(args).map_err(|_| unavailable())?;
                let review = stop
                    .stop_review
                    .parse::<ContentDigest>()
                    .map_err(|_| unavailable())?;
                if !self.control.allow_reviewed_stop() || review.to_string() != stop.stop_review {
                    return Err(unavailable());
                }
                (stop.job_id, Some(review))
            } else {
                let status: Status = serde_json::from_value(args).map_err(|_| unavailable())?;
                (status.job_id, None)
            };
            if id.trim() != id {
                return Err(unavailable());
            }
            let jobs = ctx.service::<Arc<JobStore>>().ok_or_else(unavailable)?;
            // This also checks tenant, canonical workspace, principal,
            // original submitter and the TUI host's live launch filter.
            let record = load_driver_job(ctx, jobs, Some(&id)).map_err(|_| unavailable())?;
            if !has_admitted_launch(&record) || !host_owns_launch(ctx, jobs, &record) {
                return Err(unavailable());
            }
            self.control
                .perform(jobs, &record, stop_review)
                .map_err(|_| unavailable())
        })
    }
}

/// Restrict the existing registry in one pass. No operation is added to a
/// surface that lacked it. The model never receives a direct enqueue port.
#[must_use]
pub fn restrict_registry(
    original: &OperationRegistry,
    control: Option<&Arc<dyn PersonalDriverControl>>,
) -> OperationRegistry {
    let mut scoped = OperationRegistry::new();
    for operation in original.iter() {
        let stop = match operation.meta().name {
            "work_driver.status" => false,
            "work_driver.stop" => true,
            // The TUI supplies a prepared ID and verifies it at enqueue.
            // Keep its operator path available. The personal model guard
            // separately blocks direct enqueue and unrelated job tools.
            _ => {
                scoped.register(Arc::clone(operation));
                continue;
            }
        };
        let Some(control) = control.filter(|control| !stop || control.allow_reviewed_stop()) else {
            continue;
        };
        let mut meta = operation.meta().clone();
        meta.surfaces.retain(|surface| match surface {
            Surface::ModelTool {
                readonly: false,
                approval: ApprovalPolicy::Always,
            } => stop,
            Surface::ModelTool {
                readonly: true,
                approval: ApprovalPolicy::None,
            } => !stop,
            _ => false,
        });
        if meta.surfaces.len() != 1 {
            continue;
        }
        if stop {
            meta.summary =
                "Stoppt nach eigener Bestätigung den in work_driver.status geprüften Versuch.";
            meta.args_schema = Some(Stop::json_schema);
        } else {
            meta.summary =
                "Zeigt den belegten Zustand eines eigenen persönlichen WorkDriver-Auftrags.";
            meta.args_schema = Some(Status::json_schema);
        }
        scoped.register(Arc::new(GuardedOperation {
            meta,
            stop,
            control: Arc::clone(control),
        }));
    }
    scoped
}

#[cfg(test)]
mod tests;
