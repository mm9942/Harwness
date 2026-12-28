//! One statically linked engine on an already isolated Job System worker.
//!
//! The neural engine owns inference and verified package loading. Compiled
//! Rust checks the host profile, live attempt and logical instance identity.
//! The existing executor owns Linux isolation, process exit and Job settlement.
//! Run these blocking entry points on the worker, outside UI and reactor tasks.
//! The trusted Linux host enables harw-job-runtime/bwrap and supplies a
//! dedicated parent per model slot. Sibling units use different parents.

use harw_digest::ContentDigest;
use harw_job_runtime::{
    BackendKind, EnforcementState, HostReport, JobClaim, JobKind, JobScope, JobSpec,
    JobState, NamespaceRegistry, NamespaceRegistryError, NamespaceSegment,
    RuntimeNamespace, SandboxProfileName, SandboxReport, SandboxRequirement, StoredJob, WorkId,
    predicted_dimensions,
};
use harw_native_model::{Engine, Error as ModelError, NativeModel, PackagePin, Status, VerifiedPackage};
use harw_types::{Clock, SystemClock};

#[cfg(test)]
mod tests;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    LinuxRequired,
    Missing(&'static str),
    InvalidSpec,
    WrongScope,
    StaleClaim,
    StillDraining,
    StaleInstance,
    Namespace(NamespaceRegistryError),
    Model(ModelError),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self:?}")
    }
}

impl std::error::Error for Error {}

impl From<NamespaceRegistryError> for Error {
    fn from(error: NamespaceRegistryError) -> Self {
        Self::Namespace(error)
    }
}

/// Preflight for the strict offline profile. This is only a prediction.
/// Obtain it on the host before entering the sandbox. Each live read must
/// separately supply observed enforcement for the exact isolated attempt.
#[derive(Clone, Copy)]
pub struct LinuxProfile(());

impl LinuxProfile {
    #[cfg(target_os = "linux")]
    pub fn probe(executor: &harw_job_runtime::LinuxExecutor) -> Result<Self, Error> {
        let options = executor.options();
        let root = options.cgroup_root.as_deref();
        let host = HostReport::probe_with_cgroup_root(root);
        Self::check(&host, options.sandbox.kind(), root.is_some())
    }

    #[cfg(not(target_os = "linux"))]
    pub fn probe() -> Result<Self, Error> {
        Err(Error::LinuxRequired)
    }

    fn check(host: &HostReport, backend: BackendKind, configured: bool) -> Result<Self, Error> {
        if host.target_os != "linux" {
            return Err(Error::LinuxRequired);
        }
        // The configured executor may pin an executable outside PATH.
        if !backend.uses_bwrap() {
            return Err(Error::Missing("bwrap"));
        }
        if host.user_namespaces != Some(true) {
            return Err(Error::Missing("user_namespaces"));
        }
        if !backend.uses_trampoline() {
            return Err(Error::Missing("trampoline"));
        }
        if !configured || !host.cgroup_v2_delegated {
            return Err(Error::Missing("cgroup"));
        }
        for (name, state) in predicted_dimensions(backend, host, configured) {
            if !state.is_enforced() {
                return Err(Error::Missing(name));
            }
        }
        Ok(Self(()))
    }
}

/// Supplied by the trusted worker owner for a single current invocation.
/// Read the stored record, exact admitted spec and actual isolation evidence
/// together. Return None on revocation, resource loss or uncertain provenance.
#[derive(Clone)]
pub struct LiveAttempt {
    pub profile: LinuxProfile,
    pub record: StoredJob,
    pub spec: JobSpec,
    pub parent: RuntimeNamespace,
    pub scope_pin: ContentDigest,
    pub package: PackagePin,
    pub sandbox: SandboxReport,
    pub os_namespace: EnforcementState,
    pub cgroup: EnforcementState,
}

pub trait Owner: Send + Sync {
    /// The coordinator's stable registry for the lifetime of this worker.
    fn namespaces(&self) -> &NamespaceRegistry;
    /// Recheck the owner policy and the exact live worker, including DoD
    /// restrictions, before exposing any of its observations.
    fn current(&self, work: &WorkId) -> Option<LiveAttempt>;
    /// Confirm actual shutdown for this exact prior attempt. A cancellation
    /// request or a newer lease alone cannot prove the worker has drained.
    fn drained(&self, work: &WorkId, epoch: u64, proof: ContentDigest) -> bool;
}

/// Opaque per-load identity, separate from the durable WorkId and namespace.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstanceId(WorkId);

/// Immutable bytes selected by the host. NativeModel checks both digests.
#[derive(Clone, Copy)]
pub struct Package<'a> {
    pub pin: PackagePin,
    pub interface: &'a [u8],
    pub weights: &'a [u8],
}

struct Binding {
    work: WorkId,
    kind: JobKind,
    scope: JobScope,
    epoch: u64,
    attempt: u32,
    proof: ContentDigest,
    scope_pin: ContentDigest,
    package: PackagePin,
    parent: RuntimeNamespace,
}

impl Binding {
    fn check(&self, owner: &dyn Owner) -> Result<(), Error> {
        let live = owner.current(&self.work).ok_or(Error::StaleClaim)?;
        let record = &live.record;
        if record.scope != self.scope || live.scope_pin != self.scope_pin
            || live.parent != self.parent || live.spec.scope != *self.parent.scope()
        {
            return Err(Error::WrongScope);
        }
        if record.job.id != self.work || record.job.kind != self.kind
            || !record.admits_endpoint_attempt(self.attempt, self.epoch, self.proof, SystemClock.now())
        {
            return Err(Error::StaleClaim);
        }
        if live.package != self.package {
            return Err(Error::Model(ModelError::PackageMismatch));
        }
        live.spec.validate().map_err(|_| Error::InvalidSpec)?;
        if live.spec.sandbox != SandboxRequirement::Required {
            return Err(Error::Missing("required_sandbox"));
        }
        if live.spec.sandbox_profile != SandboxProfileName::NoNetwork {
            return Err(Error::Missing("no_network_profile"));
        }
        let limits = &live.spec.resources;
        if limits.wall_timeout.is_none() || limits.memory_max.is_none() || limits.pids_max.is_none() {
            return Err(Error::Missing("bounded_resources"));
        }
        if !live.os_namespace.is_enforced() {
            return Err(Error::Missing("namespace"));
        }
        if !live.cgroup.is_enforced() {
            return Err(Error::Missing("cgroup"));
        }
        for (name, state) in live.sandbox.dimensions() {
            if !state.is_enforced() {
                return Err(Error::Missing(name));
            }
        }
        if !owner.namespaces().is_current(&self.parent)? {
            return Err(Error::StaleInstance);
        }
        Ok(())
    }
}

// Sole logical leaf for this engine. No subprocess or descendant is owned
// here. The namespace follows the model in drop order, including on unwind.
struct Leaf<'a> {
    registry: &'a NamespaceRegistry,
    identity: RuntimeNamespace,
    released: bool,
}

impl Leaf<'_> {
    fn release(&mut self) -> Result<(), Error> {
        if !self.released {
            if self.registry.is_current(&self.identity)? {
                self.registry.retire_subtree(&self.identity)?;
            }
            self.registry.confirm_drained(&self.identity)?;
            self.released = true;
        }
        Ok(())
    }
}

impl Drop for Leaf<'_> {
    fn drop(&mut self) {
        // A registry error leaves the generation fenced against reuse.
        let _ = self.release();
    }
}

pub struct NativeUnit<'a, E: Engine> {
    model: NativeModel<E>,
    leaf: Leaf<'a>,
    owner: &'a dyn Owner,
    binding: Binding,
    id: InstanceId,
}

impl<'a, E: Engine> NativeUnit<'a, E> {
    pub fn start(
        owner: &'a dyn Owner,
        parent: &RuntimeNamespace,
        claim: &JobClaim,
        scope_pin: ContentDigest,
        package: Package<'_>,
        load: impl FnOnce(VerifiedPackage<'_>) -> Result<E, ModelError>,
    ) -> Result<Self, Error> {
        if claim.job.state != JobState::Running || claim.job.id != claim.token.work_id
            || !claim.lease.matches_token(&claim.token)
        {
            return Err(Error::StaleClaim);
        }
        let binding = Binding {
            work: claim.job.id.clone(),
            kind: claim.job.kind.clone(),
            scope: claim.scope.clone(),
            epoch: claim.token.epoch,
            attempt: claim.job.attempts.checked_add(1).ok_or(Error::StaleClaim)?,
            proof: claim.token.endpoint_commitment(),
            scope_pin,
            package: package.pin,
            parent: parent.clone(),
        };
        binding.check(owner)?;
        let registry = owner.namespaces();
        let segment = NamespaceSegment::new("native-model")
            .map_err(NamespaceRegistryError::from)?;
        let unit = Self {
            model: NativeModel::default(),
            leaf: Leaf {
                registry,
                identity: registry.register_child(parent, segment)?,
                released: false,
            },
            owner,
            binding,
            id: InstanceId(WorkId::new()),
        };
        unit.model
            .start(package.pin, package.interface, package.weights, scope_pin, load)
            .map_err(Error::Model)?;
        unit.current()?;
        Ok(unit)
    }

    fn current(&self) -> Result<(), Error> {
        self.binding.check(self.owner)?;
        if !self.leaf.registry.is_current(&self.leaf.identity)? {
            return Err(Error::StaleInstance);
        }
        Ok(())
    }

    pub fn id(&self) -> &InstanceId {
        &self.id
    }

    pub fn namespace(&self) -> &RuntimeNamespace {
        &self.leaf.identity
    }

    /// Local phase only. Each inference rechecks authorization.
    pub fn status(&self) -> Status {
        self.model.status()
    }

    /// Return only a scoped observation. Effectful consumers still need
    /// their own ordered disclosure or commit gate.
    pub fn infer(&self, id: &InstanceId, request: E::Request) -> Result<E::Response, Error> {
        if id != &self.id {
            return Err(Error::StaleInstance);
        }
        self.current()?;
        let result = self.model.infer(self.binding.scope_pin, request);
        self.current()?;
        result.map_err(Error::Model)
    }

    /// Stop remains available after revocation. Running work drains cooperatively.
    pub fn stop(&self, id: &InstanceId) -> Result<(), Error> {
        if id != &self.id {
            return Err(Error::StaleInstance);
        }
        self.model.stop().map_err(Error::Model)
    }

    /// Stop and drain before replacing the engine. A failed replacement
    /// leaves the old handle stopped and permits another admitted attempt.
    pub fn restart(
        &mut self,
        claim: &JobClaim,
        package: Package<'_>,
        load: impl FnOnce(VerifiedPackage<'_>) -> Result<E, ModelError>,
    ) -> Result<(), Error> {
        if self.status() != Status::Stopped {
            return Err(Error::Model(ModelError::Busy));
        }
        if claim.scope != self.binding.scope {
            return Err(Error::WrongScope);
        }
        if claim.job.id == self.binding.work && claim.token.epoch <= self.binding.epoch {
            return Err(Error::StaleClaim);
        }
        let prior = &self.binding;
        if !self.owner.drained(&prior.work, prior.epoch, prior.proof) {
            return Err(Error::StillDraining);
        }
        let owner = self.owner;
        let parent = self.binding.parent.clone();
        let scope = self.binding.scope_pin;
        self.leaf.release()?;
        *self = Self::start(owner, &parent, claim, scope, package, load)?;
        Ok(())
    }
}
