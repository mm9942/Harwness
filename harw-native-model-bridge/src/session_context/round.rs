//! Read-only composition on the host's isolated worker. No model loading,
//! scheduling, memory writes or tool execution happen here.
use std::num::NonZeroU64;

use harw_plan::Plan;
use harw_plan_bridge::native_work_state::{
    NativeWorkFence, NativeWorkState, exact_work_source_receipt,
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
        mut current: impl FnMut(&ContextAdmission) -> Result<RoundFence, WorkRefusal>,
    ) -> Result<(WorkDrivePlan, Option<NativeWorkAdvice>), WorkRefusal> {
        let mut read = || {
            if !self.admission.matches(self.session, self.handle)
                || self.expected.session_scope != self.admission.scope()
                || self.expected.session_scope.as_bytes() == &[0; 32]
                || self.expected.turn_revision.as_bytes() == &[0; 32]
            {
                return Err(WorkRefusal::Denied);
            }
            let live = current(self.admission)?;
            if live != self.expected {
                return Err(WorkRefusal::Stale);
            }
            let activity = self
                .session
                .native_context_activity(self.handle)
                .ok_or(WorkRefusal::Denied)?;
            if activity != live.activity {
                return Err(WorkRefusal::Stale);
            }
            Ok(live.claim)
        };
        if let Some(model) = model {
            let (decision, hint) = model.decide_round(input, plan, read)?;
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
