//! Read-only composition on the host's isolated worker. No model loading,
//! scheduling, memory writes or tool execution happen here.
use std::num::NonZeroU64;

use harw_plan::Plan;
use harw_plan_bridge::native_work_state::{
    HistoricalCheck, NativeWorkFence, NativeWorkState, exact_work_source_receipt,
};
use harw_plan_bridge::work_driver::{WorkDriveInput, WorkDrivePlan, WorkDriver};

use super::{AgentSession, ContentDigest, ContextAdmission, Engine, TurnActivity, TurnHandle};
use crate::work_state::{ClaimedWorkModel, NativeWorkAdvice, WorkAdmission, WorkRefusal};

/// Snapshot pinned before the round. The host must retire any bound model
/// and rotate the generation on restart, regrant, migration or remount.
/// The revision identifies the exact session, turn and ledger epoch.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct RoundFence {
    pub session_scope: ContentDigest,
    pub owner_generation: NonZeroU64,
    pub turn_revision: ContentDigest,
    /// Opaque registered tool and permission revision for this visit.
    /// No name, schema, approval or other authority enters the V1 engine.
    pub registered_tools: ContentDigest,
    pub activity: TurnActivity,
    pub claim: NativeWorkFence,
}

pub struct WorkRound<'a> {
    pub admission: &'a ContextAdmission,
    pub session: &'a AgentSession,
    pub handle: &'a TurnHandle,
    pub expected: RoundFence,
}

impl WorkRound<'_> {
    /// On every read the trusted host must authenticate the exact association
    /// of this turn with the live owner, job, lease and admitted mounts, then
    /// read the durable work fence and turn revision in one consistent view.
    /// A job scope includes the work ID. It cannot establish a turn binding.
    /// Fail closed if any check is unavailable. Recheck before any effect.
    ///
    /// Pass `None` with the erased engine type to skip inference entirely.
    /// An assisted refusal never triggers a second, unassisted attempt.
    pub fn step<E: Engine<Request = NativeWorkState, Response = NativeWorkAdvice>>(
        &self,
        model: Option<&ClaimedWorkModel<E>>,
        input: &WorkDriveInput<'_>,
        plan: &Plan,
        current: impl FnMut(&ContextAdmission) -> Result<RoundFence, WorkRefusal>,
    ) -> Result<(WorkDrivePlan, Option<NativeWorkAdvice>), WorkRefusal> {
        self.step_with_history(model, input, plan, &[], current)
    }

    /// The owner reads the exact current claim's journal and projection.
    /// Each `current` call must reject any change to either, including a
    /// replacement journal that projects to the same sequence of labels.
    /// Neither the projection nor its commitment crosses the engine ABI.
    /// The plain branch never infers, even on a conflicting observation.
    pub fn step_with_history<E: Engine<Request = NativeWorkState, Response = NativeWorkAdvice>>(
        &self,
        model: Option<&ClaimedWorkModel<E>>,
        input: &WorkDriveInput<'_>,
        plan: &Plan,
        checks: &[HistoricalCheck],
        current: impl FnMut(&ContextAdmission) -> Result<RoundFence, WorkRefusal>,
    ) -> Result<(WorkDrivePlan, Option<NativeWorkAdvice>), WorkRefusal> {
        self.step_with_history_cancellable(model, input, plan, checks, current, || false)
    }

    /// The checked hosted owner supplies its exact live turn and claim
    /// deadlines. This probe grants no source or execution rights; the full
    /// independent owner/journal readback remains mandatory.
    pub fn step_with_history_cancellable<E: Engine<Request = NativeWorkState, Response = NativeWorkAdvice>>(
        &self,
        model: Option<&ClaimedWorkModel<E>>,
        input: &WorkDriveInput<'_>,
        plan: &Plan,
        checks: &[HistoricalCheck],
        mut current: impl FnMut(&ContextAdmission) -> Result<RoundFence, WorkRefusal>,
        abort: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Result<(WorkDrivePlan, Option<NativeWorkAdvice>), WorkRefusal> {
        let abort = std::sync::Arc::new(abort);
        let mut read = || {
            if abort() { return Err(WorkRefusal::Model(harw_native_model::Error::Cancelled)); }
            if !self.admission.matches(self.session, self.handle)
                || self.expected.session_scope != self.admission.scope()
                || self.expected.session_scope.as_bytes() == &[0; 32]
                || self.expected.turn_revision.as_bytes() == &[0; 32]
            {
                return Err(WorkRefusal::Denied);
            }
            let live = current(self.admission)?;
            if live != self.expected
                || harw_core::turn_loop::capabilities::registered_tool_revision(self.session).ok()
                    != Some(self.expected.registered_tools)
            {
                return Err(WorkRefusal::Stale);
            }
            let activity = self
                .session
                .native_context_activity(self.handle)
                .ok_or(WorkRefusal::Denied)?;
            if activity != live.activity {
                return Err(WorkRefusal::Stale);
            }
            if abort() { return Err(WorkRefusal::Model(harw_native_model::Error::Cancelled)); }
            Ok(live.claim)
        };
        if let Some(model) = model {
            let engine_abort = abort.clone();
            let (decision, hint) = model.decide_round_with_history_cancellable(
                input, plan, checks, read, move || engine_abort(),
            )?;
            return Ok((decision, Some(hint)));
        }

        let claim = read()?;
        WorkAdmission::new(claim.scope, claim.lease, input, plan).ok_or(WorkRefusal::Denied)?;
        let receipt = exact_work_source_receipt(input, plan).map_err(WorkRefusal::Projection)?;
        if receipt != claim.source {
            return Err(WorkRefusal::Stale);
        }
        let decision = WorkDriver::decide_with_plan(input, plan);
        read()?;
        Ok((decision, None))
    }
}
