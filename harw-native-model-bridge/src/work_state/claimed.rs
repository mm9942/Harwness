//! A per-claim native WorkDriver model. This is the host-side composition
//! boundary for an embedded or externally verified engine, not a scheduler.
use super::{NativeWorkAdvice, WorkAdmission, WorkRefusal, infer_work_advice};
use harw_digest::ContentDigest;
use harw_native_model::{Engine, Error, NativeModel, Status};
use harw_plan::Plan;
use harw_plan_bridge::native_work_state::{
    NativeWorkFence, NativeWorkState, exact_work_source_receipt,
};
use harw_plan_bridge::work_driver::{WorkDriveInput, WorkDrivePlan, WorkDriver};

/// Type erasure only at the statically linked host boundary. The inner
/// engine still implements the typed WorkDriver request and response.
pub struct ErasedWorkEngine(
    Box<dyn Engine<Request = NativeWorkState, Response = NativeWorkAdvice>>,
);
impl ErasedWorkEngine {
    pub fn new<E: Engine<Request = NativeWorkState, Response = NativeWorkAdvice>>(
        engine: E,
    ) -> Self {
        Self(Box::new(engine))
    }
}
impl Engine for ErasedWorkEngine {
    type Request = NativeWorkState;
    type Response = NativeWorkAdvice;
    fn infer(
        &self,
        request: NativeWorkState,
        cancel: &harw_native_model::Cancellation,
    ) -> Result<NativeWorkAdvice, Error> {
        self.0.infer(request, cancel)
    }
}
/// A compiled model loader, never an ambient model instance. This function
/// pointer captures no tenant or session and must start a fresh verified
/// NativeModel for the independently authenticated scope it receives.
pub type CompiledWorkFactory = fn(ContentDigest) -> Result<NativeModel<ErasedWorkEngine>, Error>;

/// The model cannot outlive or rebind its original claimed job lease. The
/// trusted host reads the actual current owner and store fence before loading,
/// after loading, and before/after inference. Success is merely a typed review
/// hint. No result can bypass the WorkDriver's deterministic decision or its
/// own independent verifier/approval/lease checks.
pub struct ClaimedWorkModel<E> {
    model: NativeModel<E>,
    scope: ContentDigest,
    lease: ContentDigest,
}

impl<E: Engine<Request = NativeWorkState, Response = NativeWorkAdvice>> ClaimedWorkModel<E> {
    /// Call on the isolated work runtime, not the UI/reactor. `read` must be
    /// backed by live owner admission (e.g. the CLI revision gate) and exact
    /// durable job/goal/plan readback, not a stored model-issued digest.
    /// `load` is the compiler/host-selected verified native package factory.
    pub fn start(
        input: &WorkDriveInput<'_>,
        plan: &Plan,
        mut read: impl FnMut() -> Result<NativeWorkFence, WorkRefusal>,
        load: impl FnOnce(ContentDigest) -> Result<NativeModel<E>, Error>,
    ) -> Result<Self, WorkRefusal> {
        let source = exact_work_source_receipt(input, plan).map_err(WorkRefusal::Projection)?;
        let first = read()?;
        if source != first.source {
            return Err(WorkRefusal::Stale);
        }
        let admission =
            WorkAdmission::new(first.scope, first.lease, input, plan).ok_or(WorkRefusal::Denied)?;
        // Validate the actual feature boundary before any model load.
        admission.observe(input, plan, first.source)?;
        let model = load(first.scope).map_err(WorkRefusal::Model)?;
        if model.status() != Status::Ready {
            return Err(WorkRefusal::Model(Error::NotRunning));
        }
        if read()? != first {
            return Err(WorkRefusal::Stale);
        }
        Ok(Self {
            model,
            scope: first.scope,
            lease: first.lease,
        })
    }

    /// Reuse a model only for a newly read round on the very same owner and
    /// lease. New rounds may legitimately change evidence and features, but
    /// every read for one invocation must match its exact current snapshot.
    pub fn advise(
        &self,
        input: &WorkDriveInput<'_>,
        plan: &Plan,
        read: impl FnMut() -> Result<NativeWorkFence, WorkRefusal>,
    ) -> Result<NativeWorkAdvice, WorkRefusal> {
        self.checked_advice(input, plan, read).map(|(hint, _)| hint)
    }

    /// Return one deterministic plan and a separate hint. The fifth live
    /// read covers planning too. The host must still authorize each effect.
    pub fn decide_round(
        &self,
        input: &WorkDriveInput<'_>,
        plan: &Plan,
        mut read: impl FnMut() -> Result<NativeWorkFence, WorkRefusal>,
    ) -> Result<(WorkDrivePlan, NativeWorkAdvice), WorkRefusal> {
        let (hint, expected) = self.checked_advice(input, plan, &mut read)?;
        let decision = WorkDriver::decide_with_plan(input, plan);
        if read()? != expected {
            return Err(WorkRefusal::Stale);
        }
        if self.model.status() != Status::Ready {
            return Err(WorkRefusal::Model(Error::NotRunning));
        }
        Ok((decision, hint))
    }

    fn checked_advice(
        &self,
        input: &WorkDriveInput<'_>,
        plan: &Plan,
        mut read: impl FnMut() -> Result<NativeWorkFence, WorkRefusal>,
    ) -> Result<(NativeWorkAdvice, NativeWorkFence), WorkRefusal> {
        let source = exact_work_source_receipt(input, plan).map_err(WorkRefusal::Projection)?;
        let first = read()?;
        if first.scope != self.scope || first.lease != self.lease || first.source != source {
            return Err(WorkRefusal::Stale);
        }
        let admission =
            WorkAdmission::new(self.scope, self.lease, input, plan).ok_or(WorkRefusal::Denied)?;
        let hint = infer_work_advice(&self.model, &admission, |a| {
            if read()? != first {
                return Err(WorkRefusal::Stale);
            }
            a.observe(input, plan, first.source)
        })?;
        Ok((hint, first))
    }

    /// A host-side supervisor may stop the native instance; any concurrent
    /// inference still has the model cancellation and post-read fences.
    pub fn stop(&self) -> Result<(), Error> {
        self.model.stop()
    }
}
