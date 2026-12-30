//! Claim-local adapter for a statically linked, diagnostic WorkDriver engine.
//!
//! A trusted host creates one instance per admitted claim. Only the caller can
//! supply the live owner, lease and source readback. Run blocking methods on
//! the isolated work runtime. The returned hint has no effect authority.

pub mod turn;

pub use crate::native_work_model_entry::{
    CompiledWorkInput, EmbeddedWorkRound, LinkedWorkProduct, WORK_INTERFACE_V1, WorkBuild,
    WorkHost, WorkRoundResult, run_compiled_work_product, run_compiled_work_product_with_signal_graph,
};
pub use harw_agent_compiler::model_pack::Availability;
pub use harw_native_model_bridge::registry::PackId;

use harw_agent_artifact::ArtifactDigest;
use harw_agent_compiler::model_pack::WorkGuard;
use harw_native_model::Error;
use harw_native_model_bridge::work_state::{
    ClaimedWorkModel, ErasedWorkEngine, history_allows_advice,
};
use harw_plan::Plan;
use harw_plan_bridge::work_driver::WorkDriveInput;
use std::sync::{
    Mutex, OnceLock, TryLockError,
    atomic::{AtomicBool, Ordering},
};

pub use harw_native_model_bridge::work_state::{CompiledWorkFactory, NativeWorkAdvice, WorkRefusal};
pub use harw_plan_bridge::native_work_state::NativeWorkFence;

type Model = ClaimedWorkModel<ErasedWorkEngine>;

/// Host lifecycle, including the time spent checking admission and readback.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ClaimStatus {
    Idle,
    Starting,
    Reviewing,
    Ready,
    Draining,
    Stopped,
    Faulted,
}

/// A single-use claim binding. A later claim needs a fresh host, even when
/// the same statically linked function is used to construct both engines.
pub struct NativeWorkClaim {
    product: LinkedWorkProduct,
    model: OnceLock<Model>,
    round: Mutex<()>,
    closed: AtomicBool,
}

impl NativeWorkClaim {
    /// Loading is deferred until the first admitted round.
    #[must_use]
    pub fn new(product: LinkedWorkProduct) -> Self {
        Self {
            product,
            model: OnceLock::new(),
            round: Mutex::new(()),
            closed: AtomicBool::new(false),
        }
    }

    #[must_use]
    pub fn status(&self) -> ClaimStatus {
        let guard = self.round.try_lock();
        if matches!(guard, Err(TryLockError::Poisoned(_))) {
            return ClaimStatus::Faulted;
        }
        match (self.closed.load(Ordering::Acquire), guard.is_ok(), self.model.get()) {
            (true, false, _) => ClaimStatus::Draining,
            (true, true, _) => ClaimStatus::Stopped,
            (false, false, None) => ClaimStatus::Starting,
            (false, false, Some(_)) => ClaimStatus::Reviewing,
            (false, true, None) => ClaimStatus::Idle,
            (false, true, Some(_)) => ClaimStatus::Ready,
        }
    }

    /// Start on first use and review one immutable round. Every call to
    /// `read` must revalidate the consumer artifact and live claim independently
    /// of the engine. A turn-bound release requires NativeTurnClaim::step.
    /// A diagnostic claim has no authenticated command journal and cannot
    /// review a goal with command criteria or command invariants.
    ///
    /// # Errors
    /// Refuses overlapping calls, lost admission, stale data and model errors.
    /// A refused review retires this host. Busy callers leave the owner alone.
    pub fn review(
        &self,
        input: &WorkDriveInput<'_>,
        plan: &Plan,
        mut read: impl FnMut() -> Result<(ArtifactDigest, NativeWorkFence), WorkRefusal>,
    ) -> Result<NativeWorkAdvice, WorkRefusal> {
        self.exclusive(|| {
            if self.product.guard != WorkGuard::LiveClaimV1 {
                return Err(WorkRefusal::Denied);
            }
            let mut checked_projection = false;
            let mut live = || {
                self.check_open()?;
                let (owner, fence) = read()?;
                if owner != self.product.owner {
                    return Err(WorkRefusal::Denied);
                }
                // Check the immutable input once at the first owner read,
                // before either a factory or an already loaded engine runs.
                if !checked_projection {
                    if !history_allows_advice(input, plan, &[])? {
                        return Err(WorkRefusal::Denied);
                    }
                    checked_projection = true;
                }
                self.check_open()?;
                Ok(fence)
            };
            self.model_for(input, plan, &mut live)?.advise(input, plan, live)
        })
    }

    fn model_for(
        &self,
        input: &WorkDriveInput<'_>,
        plan: &Plan,
        read: impl FnMut() -> Result<NativeWorkFence, WorkRefusal>,
    ) -> Result<&Model, WorkRefusal> {
        if self.model.get().is_none() {
            let model = Model::start_checked(input, plan, read, |scope, live| {
                // Preserve the exact stale/denied reason through the lower
                // lifecycle API without exposing session data to the factory.
                let mut refusal = None;
                let result = self.product.load(scope, || {
                    live().map_err(|reason| {
                        refusal = Some(reason);
                        Error::Cancelled
                    })
                });
                result.map_err(|error| refusal.unwrap_or(WorkRefusal::Model(error)))
            })?;
            // Only the holder of the round lock can publish an instance.
            self.model.set(model).map_err(|_| WorkRefusal::Denied)?;
        }
        self.check_open()?;
        self.model.get().ok_or(WorkRefusal::Denied)
    }

    fn exclusive<T>(
        &self,
        run: impl FnOnce() -> Result<T, WorkRefusal>,
    ) -> Result<T, WorkRefusal> {
        let _round = self.round.try_lock().map_err(|error| match error {
            TryLockError::WouldBlock => WorkRefusal::Model(Error::Busy),
            TryLockError::Poisoned(_) => WorkRefusal::Model(Error::Unavailable),
        })?;
        let result = (|| {
            self.check_open()?;
            let output = run()?;
            self.check_open()?;
            Ok(output)
        })();
        if result.is_err() {
            let _ = self.stop();
        }
        result
    }

    fn check_open(&self) -> Result<(), WorkRefusal> {
        if self.closed.load(Ordering::Acquire) {
            return Err(WorkRefusal::Model(Error::Cancelled));
        }
        self.product.check_live().map_err(WorkRefusal::Model)
    }

    /// Permanently close admission and request cooperative cancellation.
    /// Stop never waits for the active round lock.
    ///
    /// # Errors
    /// Returns the native engine's shutdown error if its state is unavailable.
    pub fn stop(&self) -> Result<(), Error> {
        self.closed.store(true, Ordering::Release);
        if let Some(model) = self.model.get() {
            model.stop()?;
        }
        Ok(())
    }
}


impl Drop for NativeWorkClaim {
    fn drop(&mut self) {
        // Also retire a ready model on early exit or a host unwind.
        let _ = self.stop();
    }
}
