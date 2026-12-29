//! A per-claim native WorkDriver model. This is the host-side composition
//! boundary for an embedded or externally verified engine, not a scheduler.
use super::{
    NativeWorkAdvice, WorkAdmission, WorkRefusal, permits_review, specialist,
    reconcile_checked_history,
};
use harw_digest::ContentDigest;
use crate::registry::{FeatureAbi, PackId, Registry, RegistryError};
use harw_native_model::{Engine, Error, NativeModel, PackagePin, Status, VerifiedPackage};
use harw_plan::Plan;
use harw_plan_bridge::native_work_state::{
    HistoricalCheck, NativeWorkFence, NativeWorkSpecialistInput, NativeWorkState,
    exact_work_source_receipt,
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
/// A compiled constructor receives only the authenticated immutable package.
/// It cannot choose the scope, pass back a previously running model, or claim
/// that a different package was installed. The host owns the live instance.
pub type CompiledWorkFactory = fn(VerifiedPackage<'static>) -> Result<ErasedWorkEngine, Error>;

/// Resolved once for the exact ABI and package. This is not admission. Only
/// activate after reading the live claim and consulting the host policy.
#[derive(Clone, Copy)]
pub struct WorkActivation {
    expected: PackagePin,
    interface: &'static [u8],
    weights: &'static [u8],
    factory: CompiledWorkFactory,
}

impl Registry<VerifiedPackage<'static>, Result<ErasedWorkEngine, Error>> {
    /// Consume the build inventory. No lookup by an ambient alias on use.
    pub fn bind_work(
        self,
        id: PackId,
        expected: PackagePin,
        weights: &'static [u8],
    ) -> Result<WorkActivation, RegistryError> {
        let abi = FeatureAbi::WorkStateV1;
        let factory = self.resolve(id, abi, expected.interface)?;
        let interface = self.registered_interface(id, abi)?;
        if weights.is_empty() || ContentDigest::of(weights) != expected.weights {
            return Err(RegistryError::InvalidPin);
        }
        Ok(WorkActivation { expected, interface, weights, factory })
    }
}

impl WorkActivation {
    /// The host creates a fresh empty slot. Re-read the entire live fence
    /// after hashing and again after constructing the engine, before it can
    /// become Ready. A revoked load drops the engine without publishing it.
    pub fn activate(
        &self,
        scope: ContentDigest,
        mut live: impl FnMut() -> Result<(), Error>,
    ) -> Result<NativeModel<ErasedWorkEngine>, Error> {
        let model = NativeModel::default();
        model.start(self.expected, self.interface, self.weights, scope, |package| {
            live()?;
            let engine = (self.factory)(package)?;
            live()?;
            Ok(engine)
        })?;
        if model.ready_package(scope)? != self.expected {
            model.stop()?;
            return Err(Error::PackageMismatch);
        }
        Ok(model)
    }
}

/// The model cannot outlive or rebind its original claimed job lease. The
/// trusted host reads the actual current owner and store fence before loading,
/// after loading, and before/after inference. Success is merely a typed review
/// hint. No result can bypass the WorkDriver's deterministic decision or its
/// own independent verifier/approval/lease checks.
pub struct ClaimedWorkModel<E> {
    model: NativeModel<E>,
    scope: ContentDigest,
    lease: ContentDigest,
    package: PackagePin,
}

impl<E: Engine<Request = NativeWorkState, Response = NativeWorkAdvice>> ClaimedWorkModel<E> {
    /// Call on the isolated work runtime, not the UI/reactor. `read` must be
    /// backed by live owner admission (e.g. the CLI revision gate) and exact
    /// durable job/goal/plan readback, not a stored model-issued digest.
    /// `load` is the compiler/host-selected verified native package factory.
    pub fn start(
        input: &WorkDriveInput<'_>,
        plan: &Plan,
        read: impl FnMut() -> Result<NativeWorkFence, WorkRefusal>,
        load: impl FnOnce(ContentDigest) -> Result<NativeModel<E>, Error>,
    ) -> Result<Self, WorkRefusal> {
        Self::start_checked(input, plan, read, |scope, _| load(scope).map_err(WorkRefusal::Model))
    }

    /// Revalidate the same admission even inside the package loader. A
    /// caller cannot replace a lease or source while the package is hashed.
    pub fn start_checked(
        input: &WorkDriveInput<'_>,
        plan: &Plan,
        mut read: impl FnMut() -> Result<NativeWorkFence, WorkRefusal>,
        load: impl FnOnce(
            ContentDigest,
            &mut dyn FnMut() -> Result<(), WorkRefusal>,
        ) -> Result<NativeModel<E>, WorkRefusal>,
    ) -> Result<Self, WorkRefusal> {
        let source = exact_work_source_receipt(input, plan).map_err(WorkRefusal::Projection)?;
        let first = read()?;
        if source != first.source {
            return Err(WorkRefusal::Stale);
        }
        let admission =
            WorkAdmission::new(first.scope, first.lease, input, plan).ok_or(WorkRefusal::Denied)?;
        // Validate the actual feature boundary before any model load.
        if !WorkDriver::has_review_budget(input) {
            return Err(WorkRefusal::Denied);
        }
        NativeWorkSpecialistInput::check_source(input, plan).map_err(WorkRefusal::Projection)?;
        admission.observe(input, plan, first.source)?;
        let mut live = || {
            if read()? != first {
                return Err(WorkRefusal::Stale);
            }
            Ok(())
        };
        let model = load(first.scope, &mut live)?;
        let package = model.ready_package(first.scope).map_err(WorkRefusal::Model)?;
        if let Err(refusal) = live() {
            model.stop().map_err(WorkRefusal::Model)?;
            return Err(refusal);
        }
        Ok(Self {
            model,
            scope: first.scope,
            lease: first.lease,
            package,
        })
    }

    /// Reuse a model only for a newly read round on the very same owner and
    /// lease. New rounds may legitimately change evidence and features, but
    /// every read for one invocation must match its exact current snapshot.
    /// This diagnostic has no command journal. A goal with command obligations
    /// requires the authenticated, history-bound turn instead.
    pub fn advise(
        &self,
        input: &WorkDriveInput<'_>,
        plan: &Plan,
        read: impl FnMut() -> Result<NativeWorkFence, WorkRefusal>,
    ) -> Result<NativeWorkAdvice, WorkRefusal> {
        self.checked_advice(input, plan, &[], read, || false).map(|(hint, _)| hint)
    }

    /// Return one deterministic plan and a separate hint. The fifth live
    /// read covers planning too. The host must still authorize each effect.
    pub fn decide_round(
        &self,
        input: &WorkDriveInput<'_>,
        plan: &Plan,
        read: impl FnMut() -> Result<NativeWorkFence, WorkRefusal>,
    ) -> Result<(WorkDrivePlan, NativeWorkAdvice), WorkRefusal> {
        self.decide_round_with_history(input, plan, &[], read)
    }

    /// Only the turn adapter supplies nonempty history. Its live callback
    /// checks the exact authorized journal on every snapshot read.
    pub(crate) fn decide_round_with_history(
        &self,
        input: &WorkDriveInput<'_>,
        plan: &Plan,
        checks: &[HistoricalCheck],
        read: impl FnMut() -> Result<NativeWorkFence, WorkRefusal>,
    ) -> Result<(WorkDrivePlan, NativeWorkAdvice), WorkRefusal> {
        self.decide_round_with_history_cancellable(input, plan, checks, read, || false)
    }

    pub(crate) fn decide_round_with_history_cancellable(
        &self,
        input: &WorkDriveInput<'_>,
        plan: &Plan,
        checks: &[HistoricalCheck],
        mut read: impl FnMut() -> Result<NativeWorkFence, WorkRefusal>,
        abort: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Result<(WorkDrivePlan, NativeWorkAdvice), WorkRefusal> {
        let abort = std::sync::Arc::new(abort);
        let engine_abort = abort.clone();
        let (hint, expected) = self.checked_advice(input, plan, checks, &mut read, move || engine_abort())?;
        if abort() { return Err(WorkRefusal::Model(Error::Cancelled)); }
        let decision = WorkDriver::decide_with_plan(input, plan);
        if read()? != expected {
            return Err(WorkRefusal::Stale);
        }
        if abort() { return Err(WorkRefusal::Model(Error::Cancelled)); }
        if self.model.status() != Status::Ready {
            return Err(WorkRefusal::Model(Error::NotRunning));
        }
        Ok((decision, hint))
    }

    fn checked_advice(
        &self,
        input: &WorkDriveInput<'_>,
        plan: &Plan,
        checks: &[HistoricalCheck],
        mut read: impl FnMut() -> Result<NativeWorkFence, WorkRefusal>,
        abort: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Result<(NativeWorkAdvice, NativeWorkFence), WorkRefusal> {
        if abort() { return Err(WorkRefusal::Model(Error::Cancelled)); }
        let source = exact_work_source_receipt(input, plan).map_err(WorkRefusal::Projection)?;
        let first = NativeWorkFence { scope: self.scope, lease: self.lease, source };
        let admission =
            WorkAdmission::new(self.scope, self.lease, input, plan).ok_or(WorkRefusal::Denied)?;
        // The claim reader also rechecks the full authorized journal, including
        // changes that would leave the same reduced expectation vector.
        let observation = specialist::observe(&admission, input, plan, first, checks, &mut read)?;
        if !permits_review(input, observation.command_history) {
            return Err(WorkRefusal::Denied);
        }
        // Only the existing linked V1 request crosses the engine boundary.
        // Never reinterpret the host's additional observations as weights,
        // new tensor columns or labels.
        let hint = self.model.infer_pinned_cancellable(
            first.scope, self.package, observation.state.clone(), abort,
        ).map_err(WorkRefusal::Model)?;
        if read()? != first {
            return Err(WorkRefusal::Stale);
        }
        let hint = reconcile_checked_history(input, observation.command_history, hint);
        let hint = specialist::restrict(&observation, hint);
        Ok((hint, first))
    }

    /// A host-side supervisor may stop the native instance; any concurrent
    /// inference still has the model cancellation and post-read fences.
    pub fn stop(&self) -> Result<(), Error> {
        self.model.stop()
    }
}
