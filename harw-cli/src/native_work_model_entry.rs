//! Product boundary for the compiler-linked WorkDriver adapter.
use crate::HomeChoice;
use harw_agent_artifact::ArtifactDigest;
use harw_agent_compiler::model_pack::{
    Availability, Capability, CompiledComponent, LinkError, ModelAbi, ModelIr, ModelPack,
    Requirement, Storage, WorkGuard,
};
use harw_native_model::{Error, NativeModel, PackagePin};
use harw_native_model_bridge::{
    registry::{ComponentEvidence, FeatureAbi, PackId, Registry},
    work_state::{CompiledWorkFactory, ErasedWorkEngine, WorkActivation},
};
use harw_types::ContentDigest;
use std::process::ExitCode;

pub use harw_agent_compiler::model_pack::WORK_INTERFACE_V1;

/// Reviewed, non-wire build inventory. The release digest pins the entire IR,
/// including its consumer artifact and exact provider manifest. The probe
/// must consult host policy and availability anew, never model output.
#[derive(Clone, Copy)]
pub struct WorkBuild {
    pub release: ArtifactDigest,
    pub target: &'static str,
    pub implementation: ArtifactDigest,
    pub factory: CompiledWorkFactory,
    pub availability: fn(PackId) -> Availability,
}

/// Only a successful compiler link and typed registry resolution can create
/// this token. No function pointer or mutable registry escapes it.
#[derive(Clone, Copy)]
pub struct LinkedWorkProduct {
    pub(crate) owner: ArtifactDigest,
    pub(crate) release: ArtifactDigest,
    evidence: ComponentEvidence,
    demand: Requirement,
    pub(crate) guard: WorkGuard,
    expected: PackagePin,
    activation: WorkActivation,
    availability: fn(PackId) -> Availability,
}

impl WorkBuild {
    /// This adapter provides precisely one weighted WorkStateV1 edge. No
    /// code-only, memory or context factory can stand in for that edge.
    /// The product retains a static immutable byte source. External mappings
    /// must already be authenticated and owned for the lifetime of this build.
    ///
    /// # Errors
    /// Rejects any unbound consumer, provider, byte source or ABI.
    pub fn compile(
        self,
        ir: &ModelIr,
        pack: &ModelPack,
        storage: Storage,
        weights: &'static [u8],
    ) -> Result<LinkedWorkProduct, LinkError> {
        let entries = [CompiledComponent {
            abi: ModelAbi::WorkStateV1,
            interface: WORK_INTERFACE_V1,
            implementation: self.implementation,
            factory: self.factory,
        }];
        let compiled = ir.compile(self.release, pack, self.target, &entries, Some((storage, weights)))?;
        let link = compiled.link();
        let entry = link.component(Capability::WorkAdvice)
            .ok_or(LinkError::Missing(Capability::WorkAdvice))?;
        let (descriptor, pin) = link.descriptor(Capability::WorkAdvice)
            .ok_or(LinkError::Missing(Capability::WorkAdvice))?;
        let pin = pin.ok_or(LinkError::Weights)?;
        // Expected pins come from the release-selected descriptor. Keep
        // the original immutable bytes and constructor on the provider side.
        let id = PackId(link.digest().to_hex().parse().map_err(|_| LinkError::Manifest)?);
        let abi = match descriptor.abi {
            ModelAbi::WorkStateV1 => FeatureAbi::WorkStateV1,
            ModelAbi::RecallMetadataV1 | ModelAbi::SessionContextV1 => return Err(LinkError::Abi),
        };
        let mut registry = Registry::default();
        registry.register(id, abi, entry.interface, entry.factory)
            .map_err(|_| LinkError::Components)?;
        let interface: ContentDigest = descriptor.interface.to_hex().parse()
            .map_err(|_| LinkError::Interface)?;
        let evidence = registry.discover(id, abi, interface)
            .map_err(|_| LinkError::Interface)?;
        let expected = PackagePin {
            interface: evidence.interface(),
            weights: pin.digest.to_hex().parse().map_err(|_| LinkError::Weights)?,
        };
        let activation = registry.bind_work(evidence.pack(), expected, weights)
            .map_err(|_| LinkError::Interface)?;
        Ok(LinkedWorkProduct {
            owner: compiled.contract().owner,
            release: self.release,
            evidence,
            demand: compiled.contract().work_advice,
            guard: compiled.contract().work_guard,
            expected,
            activation,
            availability: self.availability,
        })
    }
}

impl LinkedWorkProduct {
    pub(crate) fn check_live(&self) -> Result<(), Error> {
        match self.demand.resolve(true, (self.availability)(self.evidence.pack())) {
            Ok(true) => Ok(()),
            Err(Availability::NotInstalled) => Err(Error::NotInstalled),
            Err(Availability::Disabled) => Err(Error::Disabled),
            Err(Availability::Unknown) => Err(Error::UnknownAvailability),
            Err(Availability::Unavailable) => Err(Error::Unavailable),
            Ok(false) | Err(Availability::Available) => Err(Error::PackageMismatch),
        }
    }

    pub(crate) fn load(
        &self,
        scope: ContentDigest,
        mut read: impl FnMut() -> Result<(), Error>,
    ) -> Result<NativeModel<ErasedWorkEngine>, Error> {
        self.check_live()?;
        let model = self.activation.activate(scope, || {
            read()?;
            self.check_live()
        })?;
        if model.ready_package(scope)? != self.expected {
            model.stop()?;
            return Err(Error::PackageMismatch);
        }
        self.check_live()?;
        Ok(model)
    }
}

/// Compatibility ABI. A naked factory proves neither a release nor a live
/// owner. Never silently run an unassisted UIA after advice was requested.
/// Use HostedTurnOwner::step_linked on the originating work runtime.
#[must_use]
pub fn run_with_embedded_uia_and_work_model(
    _: &'static [u8],
    _: HomeChoice,
    _: CompiledWorkFactory,
) -> ExitCode {
    eprintln!("harw: native advice requires a linked model release and live hosted turn");
    ExitCode::from(2)
}

/// Live inputs held by the in-process session host. A detached job claim
/// cannot be used to construct the required originating control.
pub struct EmbeddedWorkRound<'a> {
    pub driver: &'a harw_session_driver::CoreTurnDriver,
    pub session: &'a harw_core::session::AgentSession,
    pub handle: &'a harw_core::session::TurnHandle,
    pub jobs: &'a harw_session_store::JobStore,
    pub claim: &'a harw_session_store::job_store::IssuedWorkerClaim,
    pub input: &'a harw_plan_bridge::work_driver::WorkDriveInput<'a>,
    pub plan: &'a harw_plan::Plan,
}

impl EmbeddedWorkRound<'_> {
    /// Entry for a personalized host on its isolated work runtime. The
    /// compiler link must succeed before the host receives the callback.
    /// No advice is ever interpreted as an authorization or completion.
    ///
    /// # Errors
    /// Refuses unlinked products and absent, expired or changed admissions.
    fn run(
        self,
        embedded: &crate::embedded_uia::EmbeddedUia,
        product: LinkedWorkProduct,
    ) -> Result<(
        harw_plan_bridge::work_driver::WorkDrivePlan,
        Option<crate::native_work_claim::NativeWorkAdvice>,
    ), crate::native_work_claim::WorkRefusal> {
        use crate::native_work_claim::{WorkRefusal, turn::HostedTurnOwner};
        let owner = HostedTurnOwner::from_claim(
            self.driver, self.session, self.handle, self.jobs, self.claim,
        ).and_then(|owner| owner.for_embedded(embedded)).ok_or(WorkRefusal::Denied)?;
        owner.step_linked(product, self.input, self.plan)
    }
}


/// In-process host callback, synchronous on the isolated work runtime.
/// The host supplies live borrows only. The generated entry owns the release,
/// link and enforcement. A host cannot report success by skipping the round.
pub type WorkRoundResult = Result<(
    harw_plan_bridge::work_driver::WorkDrivePlan,
    Option<crate::native_work_claim::NativeWorkAdvice>,
), crate::native_work_claim::WorkRefusal>;

pub type WorkHost = fn(
    &crate::embedded_uia::EmbeddedUia,
    &mut dyn for<'a> FnMut(EmbeddedWorkRound<'a>) -> WorkRoundResult,
) -> ExitCode;

/// All inputs are embedded by the generated crate. There is no runtime
/// plugin loader, symbol lookup or path supplied by the agent or model.
pub struct CompiledWorkInput {
    pub release: ArtifactDigest,
    pub target: &'static str,
    pub ir: &'static [u8],
    pub pack: &'static [u8],
    pub source: &'static [u8],
    pub weights: &'static [u8],
    pub factory: CompiledWorkFactory,
    pub availability: fn(PackId) -> Availability,
    pub host: WorkHost,
}

/// Entry of the generated, explicitly selected local work product. The host
/// must complete exactly one admitted round. This status records execution
/// of the review only, never completion of a job or permission to act.
#[must_use]
pub fn run_compiled_work_product(
    artifact: &'static [u8],
    home: HomeChoice,
    input: CompiledWorkInput,
) -> ExitCode {
    run_compiled_work(artifact, home, input, None)
}

/// Entry emitted by the new native compiler. The graph is embedded and
/// independently checked against the actual Work product before the host
/// callback. Legacy callers retain the original entry and its meaning.
#[must_use]
pub fn run_compiled_work_product_with_signal_graph(
    artifact: &'static [u8],
    home: HomeChoice,
    input: CompiledWorkInput,
    graph_pin: ArtifactDigest,
    graph: &'static [u8],
) -> ExitCode {
    run_compiled_work(artifact, home, input, Some((graph_pin, graph)))
}

fn run_compiled_work(
    artifact: &'static [u8],
    home: HomeChoice,
    input: CompiledWorkInput,
    graph: Option<(ArtifactDigest, &'static [u8])>,
) -> ExitCode {
    use harw_runtime::deployment::{admit_local_embedded_transport, selected_deployed_transport};
    let denied = ExitCode::from(2);
    let Ok(embedded) = crate::embedded_uia::verify_embedded(artifact) else {
        return denied;
    };
    // This local process has no launch attestation. Probing the host here
    // cannot establish confinement of a process that is already running.
    if embedded.ir.launch_contract.is_some_and(|c| !c.valid() || c.needs_enforced_launch()) {
        return denied;
    }
    let Ok(selected) = selected_deployed_transport(embedded.transport) else {
        return denied;
    };
    if admit_local_embedded_transport(embedded.transport, selected).is_err() {
        return denied;
    }
    let Ok(assembled) = harw_agent_compiler::model_pack::assemble_hosted_product(
        input.release, embedded.artifact.digest(), input.target, input.ir, input.pack,
        input.source, input.weights,
    ) else {
        return denied;
    };
    if let Some((pin, bytes)) = graph {
        if assembled.check_default_signal_graph(pin, bytes).is_err() {
            return denied;
        }
    }
    let HomeChoice::Named(name) = home else { return denied };
    if name.trim().is_empty() || harw_home::paths::sanitize_home_name(name) != name {
        return denied;
    }
    let build = WorkBuild {
        release: assembled.release(),
        target: input.target,
        implementation: ArtifactDigest::of(assembled.host()),
        factory: input.factory,
        availability: input.availability,
    };
    // Passive discovery and linkage precede both process-global home setup
    // and the host callback. Availability and activation require a live claim.
    let Ok(product) = build.compile(assembled.ir(), assembled.pack(), Storage::Embedded, assembled.weights()) else {
        return denied;
    };
    if harw_home::set_named_home(name).is_err() {
        return denied;
    }
    let mut attempted = false;
    let mut reviewed = false;
    let status = (input.host)(&embedded, &mut |round| {
        if std::mem::replace(&mut attempted, true) {
            reviewed = false;
            return Err(crate::native_work_claim::WorkRefusal::Denied);
        }
        let result = round.run(&embedded, product);
        reviewed = matches!(&result, Ok((_, Some(advice)))
            if *advice != crate::native_work_claim::NativeWorkAdvice::Abstain);
        result
    });
    if reviewed { status } else { denied }
}
