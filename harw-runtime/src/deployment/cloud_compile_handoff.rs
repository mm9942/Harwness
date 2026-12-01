//! Read-only preflight for a single registered owner-local compile template.
//!
//! Not a transport, deployment, lease, authorization issuer, or executor.
//! The host must supply the independently authenticated owner and locally
//! pinned source/toolchain bundle bytes. A successful check is a point-in-time
//! comparison, not a claim or a portable authority grant.

use std::fmt;
#[cfg(any(test, all(target_os = "linux", feature = "cloud-compile-owner")))]
use std::io::Write;
use std::io::{self, Read};
use std::os::fd::AsFd;
#[cfg(any(test, all(target_os = "linux", feature = "cloud-compile-owner")))]
use std::os::unix::fs::FileExt;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use harw_fsutil::{
    OpenMode, ensure_owned_directory, ensure_private_regular, open_beneath, open_dir_nofollow,
};
use harw_job_core::{
    IdempotencyKey, JobKind, JobScope, JobScopeId, JobSpec, JobSpecEnvelope, JobState,
    ResourceRequest, SandboxProfileName, SandboxRequirement, StoredJob, spec::CpuBandwidth,
};
use harw_job_runtime::CoordinatorStore;
use harw_placement_model::UnixMillis;
use harw_session_store::ApprovalStore;
use harw_types::{
    ContentDigest, IngressSurface, ItemId, PermissionTier, Principal, PrincipalKind,
    ReviewDecision, SessionId, ToolCallId, WorkId,
};
use jiff::{SignedDuration, Timestamp};
use serde_json::{Value, json};

use super::cloud_placement::{
    CloudWorkload, CloudWorkloadPolicy, ObservedDeployment, WorkloadDecision,
};

mod bundle_plan;
mod limits;
#[cfg(any(test, all(target_os = "linux", feature = "cloud-compile-owner")))]
mod materialize;
#[cfg(all(target_os = "linux", feature = "cloud-compile-owner"))]
pub mod owner;

use bundle_plan::BundleRole;
pub use bundle_plan::{CompileBundlePlan, CompileFileMode, CompilePlannedFile};
pub use limits::CompileLimits;

const APPROVAL_DOMAIN: &str = "harw.owner-local.compile.cargo-test-locked-offline.v3";
const MAX_APPROVAL_AGE: SignedDuration = SignedDuration::from_secs(300);

/// Exact content pins for owner-local input bundles. Retains opened private
/// files and verified plans without allocating their entire payloads.
pub struct PinnedCompileInputs {
    source_digest: ContentDigest,
    toolchain_digest: ContentDigest,
    source: PinnedBundle,
    toolchain: PinnedBundle,
    dependencies: Option<(ContentDigest, PinnedBundle)>,
    limits: CompileLimits,
}

impl PinnedCompileInputs {
    /// Read the two approved objects from a configured absolute owner-private
    /// directory. Only fixed, digest-derived object names are accepted;
    /// no symlinks in the store path or object names are followed. This is
    /// read-only and does not extract or run either object.
    ///
    /// # Errors
    /// Missing, unsafe, non-private, empty, oversized or altered objects.
    pub fn load_from_owner_store(
        root: &Path,
        source: ContentDigest,
        toolchain: ContentDigest,
    ) -> Result<Self, CompilePreflightError> {
        Self::load_reviewed(root, source, toolchain, None, CompileLimits::default())
    }

    /// Reads a bounded separately pinned offline Cargo registry cache in
    /// addition to the source and toolchain. All limits are locally reviewed.
    pub fn load_reviewed(
        root: &Path,
        source: ContentDigest,
        toolchain: ContentDigest,
        dependencies: Option<ContentDigest>,
        limits: CompileLimits,
    ) -> Result<Self, CompilePreflightError> {
        if source == toolchain
            || dependencies.is_some_and(|pin| pin == source || pin == toolchain)
            || !limits.valid()
        {
            return Err(CompilePreflightError::InputPin);
        }
        let relative_root = root
            .strip_prefix("/")
            .map_err(|_| CompilePreflightError::InputPin)?;
        let system_root =
            open_dir_nofollow(Path::new("/")).map_err(|_| CompilePreflightError::InputPin)?;
        let store = open_beneath(system_root.as_fd(), relative_root, OpenMode::read_only())
            .map_err(|_| CompilePreflightError::InputPin)?;
        ensure_owned_directory(&store).map_err(|_| CompilePreflightError::InputPin)?;
        let meta = store
            .metadata()
            .map_err(|_| CompilePreflightError::InputPin)?;
        if !meta.is_dir() || meta.mode() & 0o077 != 0 {
            return Err(CompilePreflightError::InputPin);
        }

        let limits_for = |bytes| (bytes, limits.files_per_bundle);
        let source_bundle = read_pinned_asset(
            &store,
            meta.uid(),
            "source",
            source,
            BundleRole::Source,
            limits_for(limits.source_bytes),
        )?;
        let toolchain_bundle = read_pinned_asset(
            &store,
            meta.uid(),
            "toolchain",
            toolchain,
            BundleRole::Toolchain,
            limits_for(limits.toolchain_bytes),
        )?;
        let dependencies = dependencies
            .map(|pin| {
                read_pinned_asset(
                    &store,
                    meta.uid(),
                    "dependencies",
                    pin,
                    BundleRole::Dependencies,
                    limits_for(limits.dependency_bytes),
                )
                .map(|bundle| (pin, bundle))
            })
            .transpose()?;
        Ok(Self {
            source_digest: source,
            toolchain_digest: toolchain,
            source: source_bundle,
            toolchain: toolchain_bundle,
            dependencies,
            limits,
        })
    }

    /// Sizes of the verified source and toolchain snapshots.
    #[must_use]
    pub fn byte_lengths(&self) -> (usize, usize) {
        (self.source.bytes, self.toolchain.bytes)
    }

    /// Source and toolchain plans in that order. The pin retains the exact
    /// bytes on which each plan was validated.
    #[must_use]
    pub const fn plans(&self) -> (&CompileBundlePlan, &CompileBundlePlan) {
        (&self.source.plan, &self.toolchain.plan)
    }

    /// Independently reviewed offline dependency bundle, if any.
    #[must_use]
    pub fn dependency_digest(&self) -> Option<ContentDigest> {
        self.dependencies.as_ref().map(|(pin, _)| *pin)
    }

    /// Quotas bound to these input objects.
    #[must_use]
    pub const fn limits(&self) -> CompileLimits {
        self.limits
    }

    #[cfg(all(target_os = "linux", feature = "cloud-compile-owner"))]
    fn minimum_workspace_bytes(&self) -> u64 {
        self.source.bytes as u64
            + self.toolchain.bytes as u64
            + self
                .dependencies
                .as_ref()
                .map_or(0, |(_, bundle)| bundle.bytes as u64)
            + self.limits.artifact_bytes
    }

    fn matches(&self, intent: &OwnerCompileIntent) -> bool {
        self.source_digest == intent.source && self.toolchain_digest == intent.toolchain
    }
}

struct PinnedBundle {
    file: std::fs::File,
    meta: std::fs::Metadata,
    bytes: usize,
    plan: CompileBundlePlan,
}

impl PinnedBundle {
    fn unchanged(&self) -> io::Result<()> {
        let current = self.file.metadata()?;
        ensure_private_regular(&self.file)?;
        if current.uid() != self.meta.uid()
            || current.nlink() != 1
            || current.len() != self.meta.len()
            || current.ctime() != self.meta.ctime()
            || current.ctime_nsec() != self.meta.ctime_nsec()
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "pinned compile object changed",
            ));
        }
        Ok(())
    }

    #[cfg(any(test, all(target_os = "linux", feature = "cloud-compile-owner")))]
    fn copy_entry(
        &self,
        item: &CompilePlannedFile,
        mut writer: impl Write,
        buffer: &mut [u8],
    ) -> io::Result<()> {
        let range = item.bundle_range();
        let mut digest = blake3::Hasher::new();
        let mut position = range.start;
        while position < range.end {
            let count = (range.end - position).min(buffer.len());
            self.file
                .read_exact_at(&mut buffer[..count], position as u64)?;
            digest.update(&buffer[..count]);
            writer.write_all(&buffer[..count])?;
            position += count;
        }
        if digest.finalize().as_bytes() != item.digest().as_bytes() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "pinned compile entry changed",
            ));
        }
        Ok(())
    }
}

fn read_pinned_asset(
    root: &std::fs::File,
    owner_uid: u32,
    purpose: &str,
    expected: ContentDigest,
    role: BundleRole,
    (max_bytes, max_files): (u64, usize),
) -> Result<PinnedBundle, CompilePreflightError> {
    let name = format!("{purpose}-{expected}");
    let file = open_beneath(root.as_fd(), Path::new(&name), OpenMode::read_only())
        .map_err(|_| CompilePreflightError::InputPin)?;
    ensure_private_regular(&file).map_err(|_| CompilePreflightError::InputPin)?;
    let meta = file
        .metadata()
        .map_err(|_| CompilePreflightError::InputPin)?;
    let len = meta.len();
    if meta.uid() != owner_uid || meta.nlink() != 1 || len == 0 || len > max_bytes {
        return Err(CompilePreflightError::InputPin);
    }
    let bytes = usize::try_from(len).map_err(|_| CompilePreflightError::InputPin)?;
    let (plan, digest) = CompileBundlePlan::read((&file).take(len), bytes, role, max_files)
        .ok_or(CompilePreflightError::InputManifest)?;
    if digest.as_bytes() != expected.as_bytes() {
        return Err(CompilePreflightError::InputPin);
    }
    let pinned = PinnedBundle {
        file,
        meta,
        bytes,
        plan,
    };
    pinned
        .unchanged()
        .map_err(|_| CompilePreflightError::InputPin)?;
    Ok(pinned)
}

/// Bindings resolved by the local job owner, not received in a client request.
#[derive(Debug)]
pub struct OwnerCompileIntent {
    /// Immutable durable authority of the job, including its authenticated submitter.
    pub scope: JobScope,
    /// Work ID chosen for this exact operation before issuing its approval.
    pub work: WorkId,
    /// Exact revision of the prepared Ready record accepted for preflight.
    pub record_revision: u64,
    /// Expected digest of the source bundle, not a branch name.
    pub source: ContentDigest,
    /// Expected digest of the complete offline toolchain input bundle.
    pub toolchain: ContentDigest,
    /// Owning session in the trusted approval store.
    pub approval_session: SessionId,
    /// Unique request ID in that session.
    pub approval_request: ItemId,
    /// Call identity associated with this exact receipt.
    pub approval_call: ToolCallId,
}

/// A trusted observation of the exact execution worker and current lane policy.
pub struct CompilePlacement<'a> {
    /// Current policy snapshot, not a lookalike replacement with the same number.
    pub policy: &'a CloudWorkloadPolicy,
    /// Advisory decision for an explicit observed target.
    pub advice: &'a WorkloadDecision,
    /// Independently verified current observation of that target.
    pub worker: &'a ObservedDeployment,
    /// Current server clock, not taken from the caller or worker lease.
    pub now: UnixMillis,
}

/// Refusal deliberately discloses no cross-tenant IDs or raw store data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompilePreflightError {
    Owner,
    InputPin,
    InputManifest,
    Placement,
    Binding,
    Receipt,
    Record,
}

impl fmt::Display for CompilePreflightError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Owner => "compile preflight requires the exact authenticated local owner",
            Self::InputPin => {
                "compile preflight requires exact owner-private source and toolchain snapshots"
            }
            Self::InputManifest => "compile input manifest failed closed validation",
            Self::Placement => "compile preflight placement is stale, unavailable, or not compile",
            Self::Binding => "compile preflight cannot construct the registered job contract",
            Self::Receipt => "compile preflight lacks a current exact owner approval receipt",
            Self::Record => "compile preflight durable job is missing, changed, or already claimed",
        })
    }
}

impl std::error::Error for CompilePreflightError {}

/// Canonical local values for one registered recipe; not signed or executable
/// on their own. Preparation does not write either store or create a job.
#[derive(Debug)]
pub struct CompileRegistration {
    intent: OwnerCompileIntent,
    approval_payload: Value,
    job_input: JobSpecEnvelope,
    #[cfg(all(target_os = "linux", feature = "cloud-compile-owner"))]
    binary: Option<owner::CargoBinary>,
}

/// Exact in-process snapshot from one owner-local store. There is deliberately
/// no claim, work-ID-only dispatch, or getter exposing the runnable job.
///
/// An eventual launch path must consume this exact record through
/// CoordinatorStore::claim_existing_job after safely materializing these
/// exact snapshots and verifying the installed executable/toolchain binding
/// through launch. The byte pins themselves cannot supply that guarantee.
pub struct CompileClaimPrerequisite<'a, S: CoordinatorStore> {
    registration: &'a CompileRegistration,
    approvals: &'a ApprovalStore,
    jobs: &'a S,
    inputs: &'a PinnedCompileInputs,
    record: StoredJob,
    checked_at: UnixMillis,
}

impl<S: CoordinatorStore> CompileClaimPrerequisite<'_, S> {
    /// Re-read the receipt and exact Ready record from the same owner stores.
    /// Refuses changes to the full stored record, not just its revision or
    /// executable fields. This remains a read-only snapshot comparison.
    ///
    /// # Errors
    /// Stale time, changed job, or any current preflight refusal.
    pub fn revalidate(
        &self,
        owner: &Principal,
        placement: CompilePlacement<'_>,
    ) -> Result<(), CompilePreflightError> {
        if placement.now.0 < self.checked_at.0 {
            return Err(CompilePreflightError::Placement);
        }
        let current = self.registration.verified_ready_snapshot(
            owner,
            self.inputs,
            placement,
            self.approvals,
            self.jobs,
        )?;
        if current != self.record {
            return Err(CompilePreflightError::Record);
        }
        Ok(())
    }
}

impl CompileRegistration {
    /// Build the fixed template contract using only host-resolved context.
    /// The caller must have independently authenticated the local owner and
    /// selected the exact work record, checkout, approval and lane.
    ///
    /// # Errors
    /// A non-owner principal, non-compile decision, or invalid typed binding.
    pub fn prepare(
        intent: OwnerCompileIntent,
        owner: &Principal,
        inputs: &PinnedCompileInputs,
        placement: CompilePlacement<'_>,
    ) -> Result<Self, CompilePreflightError> {
        if !owner_matches(owner, &intent.scope) {
            return Err(CompilePreflightError::Owner);
        }
        if !inputs.matches(&intent) || inputs.dependency_digest().is_some() {
            return Err(CompilePreflightError::InputPin);
        }
        let payload = bound_payload(&intent, owner, placement)?;
        let job_input = expected_job_input(&intent.scope, &payload)?;
        Ok(Self {
            intent,
            approval_payload: payload,
            job_input,
            #[cfg(all(target_os = "linux", feature = "cloud-compile-owner"))]
            binary: None,
        })
    }

    /// Exact payload the trusted approval issuer must attach to this request.
    #[must_use]
    pub const fn approval_payload(&self) -> &Value {
        &self.approval_payload
    }

    /// Expected process record payload for the trusted local job owner.
    #[must_use]
    pub const fn job_input(&self) -> &JobSpecEnvelope {
        &self.job_input
    }

    /// Refuse unless the exact stored owner receipt and untouched Ready record
    /// still match the pinned inputs and current worker policy.
    /// Reads the owner-local stores without writing, claiming or launching.
    ///
    /// Before a future dispatch, the owner still needs an executable/toolchain
    /// pin, stable source materialization, worker re-admission and an atomic
    /// exact-record claim. Passing this check does not make those optional.
    ///
    /// # Errors
    /// Missing, mismatched, expired, scheduled, cancelled or used evidence.
    pub fn preflight<'a, S: CoordinatorStore>(
        &'a self,
        owner: &Principal,
        inputs: &'a PinnedCompileInputs,
        placement: CompilePlacement<'_>,
        approvals: &'a ApprovalStore,
        jobs: &'a S,
    ) -> Result<CompileClaimPrerequisite<'a, S>, CompilePreflightError> {
        let checked_at = placement.now;
        let record = self.verified_ready_snapshot(owner, inputs, placement, approvals, jobs)?;
        Ok(CompileClaimPrerequisite {
            registration: self,
            approvals,
            jobs,
            inputs,
            record,
            checked_at,
        })
    }

    fn verified_ready_snapshot(
        &self,
        owner: &Principal,
        inputs: &PinnedCompileInputs,
        placement: CompilePlacement<'_>,
        approvals: &ApprovalStore,
        jobs: &impl CoordinatorStore,
    ) -> Result<StoredJob, CompilePreflightError> {
        let now = timestamp(placement.now)?;
        self.verify_authority(owner, inputs, placement, approvals)?;
        let record = jobs
            .load_job(&self.intent.work)
            .map_err(|_| CompilePreflightError::Record)?;
        self.verify_ready_record(&record, now)?;
        Ok(record)
    }

    fn verify_ready_record(
        &self,
        record: &StoredJob,
        now: Timestamp,
    ) -> Result<(), CompilePreflightError> {
        let intent = &self.intent;
        let input =
            serde_json::to_value(&self.job_input).map_err(|_| CompilePreflightError::Binding)?;
        if record.job.id != intent.work
            || record.scope != intent.scope
            || record.revision != intent.record_revision
            || record.job.kind != JobKind::Custom("process".to_owned())
            || record.job.state != JobState::Ready
            || now < record.not_before
            || record.job.attempts != 0
            || record.lease_epoch != 0
            || record.lease.is_some()
            || record.cancellation.is_some()
            || record.completion.is_some()
            || record.input != input
        {
            return Err(CompilePreflightError::Record);
        }
        Ok(())
    }

    fn verify_authority(
        &self,
        owner: &Principal,
        inputs: &PinnedCompileInputs,
        placement: CompilePlacement<'_>,
        approvals: &ApprovalStore,
    ) -> Result<(), CompilePreflightError> {
        let intent = &self.intent;
        if !owner_matches(owner, &intent.scope) {
            return Err(CompilePreflightError::Owner);
        }
        if !inputs.matches(intent) {
            return Err(CompilePreflightError::InputPin);
        }
        let now = timestamp(placement.now)?;
        #[cfg(all(target_os = "linux", feature = "cloud-compile-owner"))]
        let policy_digest = placement.policy.digest();
        let current = bound_payload(intent, owner, placement)?;
        #[cfg(all(target_os = "linux", feature = "cloud-compile-owner"))]
        let current = if let Some(binary) = &self.binary {
            binary.bound_approval(
                current,
                policy_digest,
                inputs.dependency_digest(),
                inputs.limits(),
            )
        } else {
            current
        };
        if current != self.approval_payload {
            return Err(CompilePreflightError::Placement);
        }

        let resolution = approvals
            .resolution(&intent.approval_session, &intent.approval_request)
            .map_err(|_| CompilePreflightError::Receipt)?
            .ok_or(CompilePreflightError::Receipt)?;
        let expires_at = resolution
            .resolved_at
            .checked_add(MAX_APPROVAL_AGE)
            .map_err(|_| CompilePreflightError::Receipt)?;
        if resolution.session != intent.approval_session
            || resolution.request != intent.approval_request
            || resolution.call_id != intent.approval_call
            || resolution.tenant.as_ref() != Some(intent.scope.tenant())
            || &resolution.actor != intent.scope.submitter()
            || resolution.decision != ReviewDecision::ApprovedOnce
            || now < resolution.resolved_at
            || now >= expires_at
        {
            return Err(CompilePreflightError::Receipt);
        }
        let stored_payload = approvals
            .payload(&intent.approval_session, &intent.approval_request)
            .map_err(|_| CompilePreflightError::Receipt)?;
        if stored_payload.as_ref() != Some(&self.approval_payload) {
            return Err(CompilePreflightError::Receipt);
        }
        Ok(())
    }
}

fn owner_matches(owner: &Principal, scope: &JobScope) -> bool {
    owner.kind() == PrincipalKind::Human
        && matches!(owner.surface(), IngressSurface::Cli | IngressSurface::Tui)
        && owner.tier() == PermissionTier::Owner
        && !owner.id().is_empty()
        && owner.approval_actor().as_ref() == Some(scope.submitter())
}

fn timestamp(now: UnixMillis) -> Result<Timestamp, CompilePreflightError> {
    let millis = i64::try_from(now.0).map_err(|_| CompilePreflightError::Placement)?;
    Timestamp::from_millisecond(millis).map_err(|_| CompilePreflightError::Placement)
}

fn bound_payload(
    intent: &OwnerCompileIntent,
    owner: &Principal,
    placements: CompilePlacement<'_>,
) -> Result<Value, CompilePreflightError> {
    let candidate = placements.advice.candidate();
    if candidate.workload() != CloudWorkload::Compile {
        return Err(CompilePreflightError::Placement);
    }
    placements
        .policy
        .revalidate_advice(placements.advice, placements.worker, placements.now)
        .map_err(|_| CompilePreflightError::Placement)?;
    Ok(json!({
        "domain": APPROVAL_DOMAIN,
        "owner_id": owner.id(),
        "scope": intent.scope,
        "work": intent.work,
        "record_revision": intent.record_revision,
        "source": intent.source,
        "toolchain": intent.toolchain,
        "approval_session": intent.approval_session,
        "approval_request": intent.approval_request,
        "approval_call": intent.approval_call,
        "node": candidate.node(),
        "instance": candidate.instance(),
        "policy_revision": candidate.policy_revision().get(),
        "activation_epoch": candidate.activation_epoch().get(),
        "backend": candidate.runtime().backend.as_str(),
    }))
}

fn expected_job_input(
    scope: &JobScope,
    payload: &Value,
) -> Result<JobSpecEnvelope, CompilePreflightError> {
    let scope_bytes = serde_json::to_vec(scope).map_err(|_| CompilePreflightError::Binding)?;
    let scope_id = JobScopeId::new(format!("cloud-compile:{}", ContentDigest::of(&scope_bytes)))
        .map_err(|_| CompilePreflightError::Binding)?;
    let payload_bytes = serde_json::to_vec(payload).map_err(|_| CompilePreflightError::Binding)?;
    let receipt_key = IdempotencyKey::new(format!(
        "cloud-compile-v3:{}",
        ContentDigest::of(&payload_bytes)
    ))
    .map_err(|_| CompilePreflightError::Binding)?;
    let spec = JobSpec::command("cargo")
        .args(["test", "--locked", "--offline"])
        .resources(ResourceRequest {
            cpu_max: Some(CpuBandwidth::cpus(2)),
            memory_max: Some(8 * 1024 * 1024 * 1024),
            pids_max: Some(256),
            wall_timeout: Some(SignedDuration::from_secs(600)),
            ..ResourceRequest::default()
        })
        .sandbox(SandboxProfileName::NoNetwork)
        .sandbox_requirement(SandboxRequirement::Required)
        .scope(scope_id)
        .idempotency_key(receipt_key)
        .build()
        .map_err(|_| CompilePreflightError::Binding)?;
    JobSpecEnvelope::new(spec).map_err(|_| CompilePreflightError::Binding)
}
