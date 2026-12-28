//! Claim-local adapter for a statically linked, diagnostic WorkDriver engine.
//!
//! A trusted host creates one instance per admitted claim. Only the caller can
//! supply the live owner, lease and source readback. Run blocking methods on
//! the isolated work runtime. The returned hint has no effect authority.

pub mod turn;

use harw_native_model::Error;
use harw_native_model_bridge::work_state::{ClaimedWorkModel, ErasedWorkEngine};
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
    factory: CompiledWorkFactory,
    model: OnceLock<Model>,
    round: Mutex<()>,
    closed: AtomicBool,
}

impl NativeWorkClaim {
    /// Loading is deferred until the first admitted round.
    #[must_use]
    pub fn new(factory: CompiledWorkFactory) -> Self {
        Self {
            factory,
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
    /// `read` must revalidate the live claim independently of the engine.
    ///
    /// # Errors
    /// Refuses overlapping calls, lost admission, stale data and model errors.
    /// A refused review retires this host. Busy callers leave the owner alone.
    pub fn review(
        &self,
        input: &WorkDriveInput<'_>,
        plan: &Plan,
        mut read: impl FnMut() -> Result<NativeWorkFence, WorkRefusal>,
    ) -> Result<NativeWorkAdvice, WorkRefusal> {
        self.exclusive(|| {
            let mut live = || {
                self.check_open()?;
                let fence = read()?;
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
            let model = Model::start(input, plan, read, self.factory)?;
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

    /// Close admission synchronously. Engine destruction belongs to the
    /// blocking runtime, including when a supervisor drops its future.
    pub(crate) fn interrupt(self: &std::sync::Arc<Self>) {
        if self.closed.swap(true, Ordering::AcqRel) || self.model.get().is_none() {
            return;
        }
        let claim = std::sync::Arc::clone(self);
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            drop(runtime.spawn_blocking(move || {
                let _ = claim.stop();
            }));
        } else {
            let _ = claim.stop();
        }
    }

    fn check_open(&self) -> Result<(), WorkRefusal> {
        if self.closed.load(Ordering::Acquire) {
            return Err(WorkRefusal::Model(Error::Cancelled));
        }
        Ok(())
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
