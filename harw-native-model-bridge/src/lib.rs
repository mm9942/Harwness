//! Composition library statically linked into a native model program. It uses
//! the real model lifecycle and Harw's existing authorized mounted memory
//! interface; it does not instantiate a second memory, job or permission
//! system. The model's input is a bounded observation, not private store text.
#![forbid(unsafe_code)]

use harw_digest::ContentDigest;
use harw_memory::routing::{
    MemorySpaceRef,
    mounted_facts::{
        CurrentFactAccess, MountedFactSource, NativeFactRevalidation, NativeRecallMetadata,
        NativeReviewCandidate, NativeReviewRefusal,
    },
};
use harw_native_model::{Engine, Error as ModelError, NativeModel};

pub mod registry;
#[cfg(feature="local-memory-features")]
pub mod local_memory_cpu;
#[cfg(feature = "local-dream-feedback")]
pub mod dream_feedback_cpu;
#[cfg(feature = "local-diary-density")]
pub mod diary_density_cpu;
#[cfg(feature = "local-workbench-density")]
pub mod workbench_density_cpu;
#[cfg(any(feature="local-goal-history",feature="local-plan-history",feature="local-job-history"))]
mod history_cpu_layers;
#[cfg(feature="local-goal-history")]
pub mod goal_history_cpu;
#[cfg(feature="local-plan-history")]
pub mod plan_history_cpu;
#[cfg(feature="local-job-history")]
pub mod job_history_cpu;

/// The compiled engine can abstain or propose a review of exactly the input
/// revision. It cannot certify evidence or directly promote a fact.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NativeMemoryAdvice {
    Abstain,
    ProposeReview { revision: ContentDigest },
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BridgeError {
    #[cfg(feature = "os-lifecycle")]
    Host(os_lifecycle::Error),
    Unreadable,
    InvalidAdvice,
    Model(ModelError),
    Review(NativeReviewRefusal),
}

/// Binds a model instance to an existing admitted, local memory mount. Only
/// trusted host code may construct the mount and scope; the coordinator must
/// derive both from the same authorized owner/session, not an external model
/// request. A scope digest is a stale-binding fence, not authority. The
/// current-access and independent verifier callbacks remain mandatory.
pub struct NativeMemoryBridge<
    'a,
    'store,
    E: Engine<Request = NativeRecallMetadata, Response = NativeMemoryAdvice>,
> {
    model: &'a NativeModel<E>,
    mount: &'a MountedFactSource<'store>,
    scope: ContentDigest,
    node: &'a str,
}
impl<'a, 'store, E: Engine<Request = NativeRecallMetadata, Response = NativeMemoryAdvice>>
    NativeMemoryBridge<'a, 'store, E>
{
    pub fn new(
        model: &'a NativeModel<E>,
        mount: &'a MountedFactSource<'store>,
        scope: ContentDigest,
        node: &'a str,
    ) -> Self {
        Self {
            model,
            mount,
            scope,
            node,
        }
    }
    /// Observe through the real current grant, call the already started
    /// compile-time engine, then verify the exact same fact and its current
    /// access again. `verify` must resolve independent evidence, not the
    /// model response or a count of earlier uses. Returning a candidate only
    /// permits review, not a write. No store or model locks are held while
    /// verification runs; final review acceptance must check authority again.
    pub fn review<'turn>(
        &self,
        name: &str,
        current_access: impl FnMut(MemorySpaceRef<'store>, &str) -> Option<CurrentFactAccess<'turn>>,
        verify: impl FnOnce(&NativeRecallMetadata) -> NativeFactRevalidation,
    ) -> Result<Option<NativeReviewCandidate>, BridgeError> {
        review_mounted(
            self.mount, name, self.node, current_access, verify,
            |observation| self.model.infer(self.scope, observation).map_err(BridgeError::Model),
        )
    }
}

// Both the in-process model and the isolated worker use precisely this
// capture and independent review. The dispatch closure is crate-private.
fn review_mounted<'store, 'turn>(
    mount: &MountedFactSource<'store>,
    name: &str,
    node: &str,
    mut current_access: impl FnMut(MemorySpaceRef<'store>, &str) -> Option<CurrentFactAccess<'turn>>,
    verify: impl FnOnce(&NativeRecallMetadata) -> NativeFactRevalidation,
    dispatch: impl FnOnce(NativeRecallMetadata) -> Result<NativeMemoryAdvice, BridgeError>,
) -> Result<Option<NativeReviewCandidate>, BridgeError> {
    let Some(observation) = mount
        .read_native_metadata(name, node, &mut current_access)
        .map_err(|_| BridgeError::Unreadable)?
    else {
        return Ok(None);
    };
    let revision = observation.revision;
    match dispatch(observation)? {
        NativeMemoryAdvice::Abstain => Ok(None),
        NativeMemoryAdvice::ProposeReview { revision: proposed } if proposed == revision => {
            mount
                .review_native_observation(
                    name,
                    node,
                    revision,
                    &mut current_access,
                    verify,
                )
                .map(Some)
                .map_err(BridgeError::Review)
        }
        _ => Err(BridgeError::InvalidAdvice),
    }
}

/// Optional directly linked verifier adapters, shared with the WorkDriver.
#[cfg(feature = "verification")]
pub mod verification;

/// Opt-in adapter for the existing admitted session context ledger.
#[cfg(feature = "session-context")]
pub mod session_context;

/// Opt-in advisory model input for the admitted WorkDriver state.
#[cfg(feature = "work-state")]
pub mod work_state;

/// Linux prerequisites and native engine lifecycle on an isolated job worker.
#[cfg(feature = "os-lifecycle")]
pub mod os_lifecycle;

/// Live AgentIR-bound advisory catalog selection, never a tool dispatcher.
#[cfg(feature = "tool-selection")]
pub mod tool_selection;
