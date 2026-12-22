//! Replace the ordinary status and stop handlers in a Personal Work root.
//! Tool names, role ceilings and mandatory human approval survive the
//! replacement. No context or child service can fall back to a general job
//! handler if the local origin or controller is missing.

use std::sync::Arc;

use harw_job_runtime::{StoredJob, WorkId};
use harw_operations::{
    ApprovalPolicy, OpArgsSchema, OpContext, OpError, OpFuture, OpInput, OpOutput, Operation,
    OperationMeta, Surface, registry::OperationRegistry,
};
use harw_session_store::JobStore;
use harw_types::{ContentDigest, SessionId};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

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

/// Question of a job which its owner holds. A job can ask the same text, so
/// only the control record tells the two apart.
pub const OWNER_PAUSE: &str = "The owner paused this job from the conversation. It continues only \
                               when the owner resumes it.";

/// Instructions that may wait for the next safe point of one job.
pub const MAX_OPEN_INSTRUCTIONS: usize = 8;
/// Delivered instructions that are still known, without their text.
const MAX_DELIVERED: usize = 64;
const CONTROL_VERSION: u8 = 1;

/// What the owner asked of one running personal job. The host writes the
/// requests, the worker of the job marks what it took. The record grants
/// nothing, and it cannot answer a question of the job.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DriverControlRecord {
    version: u8,
    work: WorkId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pause: Option<OwnerPause>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    instructions: Vec<OwnerInstruction>,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OwnerPause {
    pub request: ContentDigest,
    pub requested_epoch: u64,
    /// The claim that took the pause. A taken pause never holds a later one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub taken_epoch: Option<u64>,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OwnerInstruction {
    pub request: ContentDigest,
    pub lease_epoch: u64,
    /// Empty once it was delivered.
    text: String,
    /// Written before the text is used, so that it is used at most once.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivered_at: Option<Timestamp>,
}

/// What a worker does before its next round.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct SafePoint {
    /// Park with [`OWNER_PAUSE`] as the question of the job.
    pub pause: bool,
    /// Always empty together with a pause.
    pub instructions: Vec<String>,
}

impl DriverControlRecord {
    #[must_use]
    pub fn new(work: WorkId) -> Self {
        Self {
            version: CONTROL_VERSION,
            work,
            pause: None,
            instructions: Vec::new(),
        }
    }

    /// Whether this is an intact record of exactly `work`.
    #[must_use]
    pub fn belongs_to(&self, work: &WorkId) -> bool {
        self.version == CONTROL_VERSION
            && self.work == *work
            && self.open_instructions() <= MAX_OPEN_INSTRUCTIONS
            && self.instructions.len() <= MAX_OPEN_INSTRUCTIONS + MAX_DELIVERED
    }

    #[must_use]
    pub fn pause(&self) -> Option<&OwnerPause> {
        self.pause.as_ref()
    }

    #[must_use]
    pub fn pause_pending(&self) -> bool {
        self.pause
            .as_ref()
            .is_some_and(|pause| pause.taken_epoch.is_none())
    }

    #[must_use]
    pub fn open_instructions(&self) -> usize {
        self.instructions
            .iter()
            .filter(|entry| entry.delivered_at.is_none())
            .count()
    }

    #[must_use]
    pub fn instruction(&self, request: &ContentDigest) -> Option<&OwnerInstruction> {
        self.instructions
            .iter()
            .find(|entry| entry.request == *request)
    }

    /// False while an earlier pause still waits. Then nothing changes.
    #[must_use]
    pub fn request_pause(&mut self, request: ContentDigest, epoch: u64) -> bool {
        if self.pause_pending() {
            return false;
        }
        self.pause = Some(OwnerPause {
            request,
            requested_epoch: epoch,
            taken_epoch: None,
        });
        true
    }

    /// False if the request is known or too many instructions wait. Then
    /// nothing changes.
    #[must_use]
    pub fn instruct(&mut self, request: ContentDigest, epoch: u64, text: String) -> bool {
        if self.instruction(&request).is_some()
            || self.open_instructions() >= MAX_OPEN_INSTRUCTIONS
        {
            return false;
        }
        self.instructions.push(OwnerInstruction {
            request,
            lease_epoch: epoch,
            text,
            delivered_at: None,
        });
        true
    }

    /// Mark what the claim `epoch` takes now. The caller writes the record
    /// durably before it uses the result, and uses nothing if that fails. A
    /// pause waits behind an open question, because resuming answers one.
    #[must_use]
    pub fn reach(&mut self, epoch: u64, question_pending: bool, now: Timestamp) -> SafePoint {
        if !question_pending
            && let Some(pause) = self
                .pause
                .as_mut()
                .filter(|pause| pause.taken_epoch.is_none() && pause.requested_epoch <= epoch)
        {
            pause.taken_epoch = Some(epoch);
            return SafePoint {
                pause: true,
                instructions: Vec::new(),
            };
        }
        let mut instructions = Vec::new();
        for entry in &mut self.instructions {
            if entry.delivered_at.is_none() && entry.lease_epoch <= epoch {
                entry.delivered_at = Some(now);
                instructions.push(std::mem::take(&mut entry.text));
            }
        }
        let mut surplus = self
            .instructions
            .iter()
            .filter(|entry| entry.delivered_at.is_some())
            .count()
            .saturating_sub(MAX_DELIVERED);
        self.instructions.retain(|entry| {
            let drop = surplus > 0 && entry.delivered_at.is_some();
            surplus -= usize::from(drop);
            !drop
        });
        SafePoint {
            pause: false,
            instructions,
        }
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod control_record_tests {
    use super::*;

    fn record() -> DriverControlRecord {
        DriverControlRecord::new(WorkId::from_str("work-driver-fixture"))
    }

    fn request(name: &str) -> ContentDigest {
        ContentDigest::of(name.as_bytes())
    }

    #[test]
    fn a_pause_is_taken_once_and_never_over_an_open_question() {
        let now = Timestamp::UNIX_EPOCH;
        let mut control = record();
        assert!(control.reach(1, false, now) == SafePoint::default());
        assert!(control.request_pause(request("pause"), 2));
        assert!(!control.request_pause(request("again"), 2));
        // Neither an older claim nor one with a question may take it.
        assert!(!control.reach(1, false, now).pause);
        assert!(!control.reach(2, true, now).pause);
        assert!(control.pause_pending());
        assert!(control.reach(2, false, now).pause);
        assert_eq!(control.pause().and_then(|pause| pause.taken_epoch), Some(2));
        for epoch in [2, 3, 9] {
            assert!(!control.reach(epoch, false, now).pause);
        }
        assert!(control.request_pause(request("again"), 3));
    }

    #[test]
    fn an_instruction_is_delivered_once_and_waits_behind_a_pause() {
        let now = Timestamp::UNIX_EPOCH;
        let mut control = record();
        assert!(control.instruct(request("one"), 1, "Leave out travel".into()));
        assert!(!control.instruct(request("one"), 1, "Leave out travel".into()));
        assert!(control.request_pause(request("pause"), 1));
        let held = control.reach(1, false, now);
        assert!(held.pause && held.instructions.is_empty());
        assert_eq!(control.open_instructions(), 1);
        assert_eq!(control.reach(2, false, now).instructions, ["Leave out travel"]);
        assert!(control.reach(2, false, now).instructions.is_empty());
        let entry = control.instruction(&request("one"));
        assert!(entry.is_some_and(|entry| entry.text.is_empty() && entry.delivered_at == Some(now)));
        // One for a later claim is not given to an earlier one.
        assert!(control.instruct(request("two"), 4, "Later".into()));
        assert!(control.reach(3, false, now).instructions.is_empty());
    }

    #[test]
    fn waiting_and_known_instructions_are_bounded() {
        let mut control = record();
        for round in 0..MAX_DELIVERED {
            for index in 0..MAX_OPEN_INSTRUCTIONS {
                let id = request(&format!("{round}-{index}"));
                assert!(control.instruct(id, 1, "Go on".into()));
            }
            assert!(!control.instruct(request("more"), 1, "Go on".into()));
            let point = control.reach(1, false, Timestamp::UNIX_EPOCH);
            assert_eq!(point.instructions.len(), MAX_OPEN_INSTRUCTIONS);
            assert!(control.belongs_to(&WorkId::from_str("work-driver-fixture")));
        }
        assert!(!control.belongs_to(&WorkId::from_str("work-driver-other")));
        assert_eq!(control.instructions.len(), MAX_DELIVERED);
    }

    #[test]
    fn the_stored_record_refuses_unknown_fields() -> Result<(), serde_json::Error> {
        let mut control = record();
        assert!(control.request_pause(request("pause"), 1));
        let mut value = serde_json::to_value(&control)?;
        assert!(serde_json::from_value::<DriverControlRecord>(value.clone())? == control);
        value["grant"] = true.into();
        assert!(serde_json::from_value::<DriverControlRecord>(value).is_err());
        Ok(())
    }
}
