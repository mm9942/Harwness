//! Model-facing draft checks live in planning. Host-only review below still
//! requires the full original rights. The separate supervised feature
//! accepts only a reviewed typed job. It cannot publish files.
//!
//! The host supplies a session-private store, the current authenticated job
//! scope and call context, policy limits and a pinned environment. None are
//! deserialized from model arguments. Rebuild Host at each boundary.
//! A Workbench projection revision covers the manifest and hypotheses only.
//! It cannot replace a writer guard or a durable approval transaction.

#[cfg(feature = "supervised-worker")]
pub mod supervised;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use harw_authority::{FileWriteScope, Permission};
use harw_job_core::JobScope;
use harw_knowledge::KnowledgeStore;
use harw_knowledge::workbench::{WorkbenchScope, read_context_snapshot, with_session_revision};
use harw_python_core::{
    AdapterIdentity, AdapterRegistration, Catalog, CheckedDraft, EffectKind, ExecutionBounds,
    ExportCsv, Filter, FrozenPlan, GroupSum, LoadCsv, NetworkScope, OperationId, PlanDigest,
    PyError, PyPlanDraft, ResolvedBindings, ResolvedEnv, ReviewAdapterFor, decode_draft,
    first_party_registrations, freeze, validate,
};
use harw_session_store::{ApprovalRecord, ApprovalStore};
use harw_tools::ToolExecutionContext;
use harw_types::cancel::CancelToken;
use harw_types::{
    ApprovalActor, Clock, ContentDigest, ItemId, Principal, PrincipalKind, PermissionTier,
    ReviewDecision, SessionId, SystemClock, ToolCallId,
    TurnId,
};

/// This is the entire model-controlled input. Both forms use the same catalog.
pub enum Draft<'a> {
    Wire(&'a [u8]),
    Typed(PyPlanDraft),
}

/// Current trusted composition inputs. The caller must enforce project memory
/// visibility before providing the store. Project and shared scopes are excluded.
pub struct Host<'a> {
    /// Fresh identities from the authenticated session and human connection.
    /// The revision comes from the actual admitted executable AgentIR.
    pub actor: &'a Principal,
    pub reviewer: &'a Principal,
    pub agent_snapshot: &'a str,
    pub store: &'a KnowledgeStore,
    pub approvals: &'a ApprovalStore,
    pub context: &'a ToolExecutionContext,
    pub call: &'a ToolCallId,
    pub job: &'a JobScope,
    pub environment: &'a ResolvedEnv,
    pub adapters: &'a ReviewAdapters,
    pub limits: ExecutionBounds,
}

/// Internal rejection reasons. Do not forward raw parse diagnostics to a model.
#[derive(Debug)]
pub enum Refusal {
    Plan(PyError),
    ContextUnavailable,
    Cancelled,
    ScopeMismatch,
    PermissionMissing(Permission),
    WriteOutsideScope,
    UnsupportedEffect,
    EnvironmentChanged,
    StaleReview,
    WrongRequest,
    RequestExpired,
    RequestDenied,
    RequestAlreadyResolved,
    StopUnavailable,
    AdapterChanged,
    WorkerChanged,
    ExecutionUnavailable,
}

impl From<PyError> for Refusal {
    fn from(error: PyError) -> Self {
        Self::Plan(error)
    }
}

// Deliberately neither serializable nor Debug. Store roots stay host-private.
#[derive(PartialEq, Eq)]
struct Binding {
    actor: Principal,
    reviewer: Principal,
    agent_snapshot: String,
    scope: JobScope,
    session: SessionId,
    turn: TurnId,
    call: ToolCallId,
    store_root: PathBuf,
    approval_root: PathBuf,
    write_scope: FileWriteScope,
    workspace_root: PathBuf,
    projection: ContentDigest,
    environment: ResolvedEnv,
    limits: ExecutionBounds,
}

impl Binding {
    fn ensure_current(&self, current: &Self) -> Result<(), Refusal> {
        if self != current {
            return Err(Refusal::StaleReview);
        }
        Ok(())
    }
}

// This is an identity comparison, never a grant. A gateway human does
// not have a surface alias. The hosted decision records the exact principal
// and Operator from the enrolled connection and is rechecked at release.
fn reviewer_matches(reviewer: &Principal, actor: &ApprovalActor) -> bool {
    reviewer.kind() == PrincipalKind::Human && reviewer.tier() >= PermissionTier::Operator
        && matches!(actor, ApprovalActor::Operator { id } if id == reviewer.id())
        && (reviewer.approval_actor().as_ref() == Some(actor)
            || (reviewer.surface() == harw_types::IngressSurface::Gateway
                && reviewer.tier() == PermissionTier::Owner)
            || (reviewer.surface() == harw_types::IngressSurface::Tui
                && reviewer.id().strip_prefix("uid:").is_some_and(|s|
                    s.parse::<u32>().is_ok_and(|uid| uid.to_string() == s))))
}

impl Host<'_> {
    fn snapshot(&self) -> Result<Binding, Refusal> {
        check_stop(self.context.cancel())?;
        let exact = |value: &str| !value.is_empty() && value.trim() == value
            && !value.chars().any(char::is_control);
        if self.actor.kind() != PrincipalKind::Model || self.actor.approval_actor().is_some()
            || !exact(self.actor.id()) || self.actor.id() == self.reviewer.id()
            || !exact(self.reviewer.id()) || !exact(self.agent_snapshot)
            || !reviewer_matches(self.reviewer, self.job.submitter())
        {
            return Err(Refusal::StaleReview);
        }
        let sandbox = self.context.sandbox();
        let workspace = sandbox.workspace();
        if workspace.tenant() != self.job.tenant() || workspace.workspace() != self.job.workspace() {
            return Err(Refusal::ScopeMismatch);
        }
        for &permission in harw_tools::discovery::PYTHON_HOST_RIGHTS {
            if !sandbox.permissions().contains(permission) {
                return Err(Refusal::PermissionMissing(permission));
            }
        }
        let session = self.context.session_id();
        let scope = WorkbenchScope::Session(session.as_str().to_owned());
        let projection = read_context_snapshot(self.store, &scope)
            .map_err(|_| Refusal::ContextUnavailable)?
            .revision();
        Ok(Binding {
            actor: self.actor.clone(),
            reviewer: self.reviewer.clone(),
            agent_snapshot: self.agent_snapshot.to_owned(),
            scope: self.job.clone(),
            session: session.clone(),
            turn: self.context.turn_id().clone(),
            call: self.call.clone(),
            store_root: self.store.root().to_owned(),
            approval_root: self.approvals.root().to_owned(),
            write_scope: sandbox.write_scope().clone(),
            workspace_root: workspace.canonical_root().to_owned(),
            projection,
            environment: self.environment.clone(),
            limits: self.limits,
        })
    }

    fn verify(&self, expected: &Binding, checked: &CheckedDraft) -> Result<(), Refusal> {
        expected.ensure_current(&self.snapshot()?)?;
        check_writes(self.context.sandbox().write_scope(), checked)
    }
}

fn check_writes(writes: &FileWriteScope, checked: &CheckedDraft) -> Result<(), Refusal> {
    for output in &checked.draft().outputs {
        if !writes.allows_path(Path::new(output.target.as_str())) {
            return Err(Refusal::WriteOutsideScope);
        }
    }
    Ok(())
}

/// Trusted identities used for *review*. Absence is allowed until a plan
/// demands the operation. This registry cannot launch a worker or consume approval.
pub struct ReviewAdapters {
    worker: ContentDigest,
    identities: BTreeMap<OperationId, AdapterIdentity>,
}

impl ReviewAdapters {
    /// Link the complete first-party profile. Adding a declaration to the core
    /// requires extending this provider bound before the profile compiles.
    pub fn first_party(
        worker: ContentDigest,
        owner: &(impl ReviewAdapterFor<LoadCsv>
              + ReviewAdapterFor<Filter>
              + ReviewAdapterFor<GroupSum>
              + ReviewAdapterFor<ExportCsv>),
    ) -> Result<Self, Refusal> {
        Self::assemble(worker, first_party_registrations(owner)?)
    }

    /// Accept only canonical first-party contracts. Independent declarations
    /// with the same version must agree on every type, effect and scheduling rule.
    pub fn assemble(
        worker: ContentDigest,
        registrations: impl IntoIterator<Item = AdapterRegistration>,
    ) -> Result<Self, Refusal> {
        let trusted = catalog()?;
        let mut identities = BTreeMap::new();
        let mut digests = BTreeMap::new();
        for row in registrations {
            if !row.is_first_party() {
                return Err(Refusal::AdapterChanged);
            }
            let (descriptor, identity) = row.into_parts();
            let contract = descriptor.contract();
            let id = contract.id();
            if trusted.get(id).map(|entry| entry.contract()) != Some(contract) {
                return Err(Refusal::AdapterChanged);
            }
            if digests.insert(identity.id.clone(), identity.digest)
                .is_some_and(|known| known != identity.digest)
            {
                return Err(Refusal::AdapterChanged);
            }
            if identities.insert(id.clone(), identity).is_some() {
                return Err(PyError::DuplicateOperation { operation: id.clone() }.into());
            }
        }
        Ok(Self { worker, identities })
    }

    // Only the used subset is mandatory. Snapshot it before file resolution
    // so replacing both a registry and its resolver cannot rebind a pending plan.
    fn for_plan(&self, checked: &CheckedDraft) -> Result<Self, Refusal> {
        let mut identities = BTreeMap::new();
        for id in checked.contracts().keys() {
            let identity = self.identities.get(id)
                .ok_or_else(|| PyError::MissingAdapter { operation: id.clone() })?;
            identities.insert(id.clone(), identity.clone());
        }
        Ok(Self { worker: self.worker, identities })
    }

    fn verify(&self, checked: &CheckedDraft, current: &ResolvedBindings) -> Result<(), Refusal> {
        if self.worker != current.worker {
            return Err(Refusal::WorkerChanged);
        }
        for id in checked.contracts().keys() {
            let identity = self.identities.get(id)
                .ok_or_else(|| PyError::MissingAdapter { operation: id.clone() })?;
            if current.adapters.get(id) != Some(identity) {
                return Err(Refusal::AdapterChanged);
            }
        }
        Ok(())
    }
}

/// A scoped request for host resolution, never a job or permission.
pub struct Pending {
    binding: Binding,
    stop: Option<CancelToken>,
    adapters: ReviewAdapters,
    checked: CheckedDraft,
}

/// A frozen review candidate. Its digest identifies the plan, not the actor,
/// session or approval. Those stay bound separately in this host object.
pub struct Review {
    binding: Binding,
    stop: Option<CancelToken>,
    plan: FrozenPlan,
}

/// Catalog for the host's schema renderer. Pair step_schema() with
/// harw_python_core::schema_definitions() at the document root.
pub fn catalog() -> Result<Catalog, Refusal> {
    Ok(Catalog::first_party()?)
}

/// Pure plan validation. No sandbox, file resolution, review or worker
/// authority is accepted or returned. Revalidate on host preparation.
///
/// # Errors
/// Reject invalid bounds, unsupported effects and environment mismatches.
pub fn check(
    input: Draft<'_>,
    limits: &ExecutionBounds,
    environment: &ResolvedEnv,
) -> Result<CheckedDraft, Refusal> {
    let draft = match input {
        Draft::Wire(bytes) => decode_draft(bytes, &limits.graph)?,
        Draft::Typed(draft) => draft,
    };
    let checked = validate(draft, &catalog()?, limits)?;
    if checked.draft().requested_env != environment.revision {
        return Err(Refusal::EnvironmentChanged);
    }
    // This slice resolves workspace files and same-plan step references only.
    if !checked.requested_artifacts().is_empty() {
        return Err(Refusal::UnsupportedEffect);
    }
    for contract in checked.contracts().values() {
        for effect in contract.effects().iter() {
            match effect {
                EffectKind::ReadFile | EffectKind::ReadArtifact | EffectKind::WriteArtifact => {}
                EffectKind::Network => return Err(Refusal::UnsupportedEffect),
            }
        }
    }
    Ok(checked)
}

/// Validate against generated descriptors before asking the host for file,
/// target, worker and adapter identities. No text in Workbench is interpreted.
pub fn prepare(host: &Host<'_>, input: Draft<'_>) -> Result<Pending, Refusal> {
    let checked = check(input, &host.limits, host.environment)?;
    let binding = host.snapshot()?;
    let adapters = host.adapters.for_plan(&checked)?;
    host.verify(&binding, &checked)?;
    Ok(Pending { binding, stop: host.context.cancel().cloned(), adapters, checked })
}

fn bind(
    checked: CheckedDraft,
    environment: &ResolvedEnv,
    resolved: ResolvedBindings,
) -> Result<FrozenPlan, Refusal> {
    if &resolved.env != environment {
        return Err(Refusal::EnvironmentChanged);
    }
    if resolved.network != NetworkScope::Denied {
        return Err(Refusal::UnsupportedEffect);
    }
    Ok(freeze(checked, resolved)?)
}

impl Pending {
    /// The trusted resolver uses requested_files(), outputs and contracts().
    pub fn checked(&self) -> &CheckedDraft {
        &self.checked
    }

    /// Bind only identities resolved by the host. This does not verify files
    /// on disk or imply that a target will remain unchanged.
    pub fn freeze_for_review(
        self,
        host: &Host<'_>,
        resolved: ResolvedBindings,
    ) -> Result<Review, Refusal> {
        check_stop(self.stop.as_ref())?;
        self.adapters.verify(&self.checked, &resolved)?;
        host.adapters.verify(&self.checked, &resolved)?;
        let plan = bind(self.checked, &self.binding.environment, resolved)?;
        host.verify(&self.binding, plan.checked())?;
        Ok(Review {
            binding: self.binding,
            stop: self.stop,
            plan,
        })
    }
}

// A rebuilt context cannot hide cancellation of the originating turn.
fn check_stop(token: Option<&CancelToken>) -> Result<(), Refusal> {
    if token.is_some_and(CancelToken::is_cancelled) {
        return Err(Refusal::Cancelled);
    }
    Ok(())
}

/// Trusted server-side selection. The plan digest is a correlation constraint.
/// Existing approval records cannot attest to this plan, workspace or revision.
pub struct ReleaseRequest<'a> {
    pub request: &'a ItemId,
    pub reviewer: &'a ApprovalActor,
    pub digest: PlanDigest,
}

impl Review {
    /// Revalidate a live request against the actual approval and Workbench
    /// owners. The pending and resolved reads are diagnostic only. Neither is
    /// a transaction or a grant. No supervised worker / atomic job owner is
    /// installed, so this boundary cannot yield a receipt or consume consent.
    pub fn release(
        &self,
        host: &Host<'_>,
        current: &ResolvedBindings,
        selected: ReleaseRequest<'_>,
    ) -> Result<std::convert::Infallible, Refusal> {
        if selected.digest != self.digest() {
            return Err(Refusal::StaleReview);
        }
        if self.stop.is_none() || host.context.cancel().is_none() {
            return Err(Refusal::StopUnavailable);
        }
        self.preview(host, current)?;
        let session = &self.binding.session;
        let request = host.approvals.pending(session, selected.request)
            .map_err(|_| Refusal::WrongRequest)?;
        self.check_request_route(host, current, selected.request, &request, selected.reviewer)?;
        if let Some(result) = host.approvals.resolution(session, selected.request)
            .map_err(|_| Refusal::WrongRequest)?
        {
            if result.call_id != request.call_id || result.actor != request.actor
                || result.tenant != request.tenant || result.resolved_at < request.issued_at
            {
                return Err(Refusal::WrongRequest);
            }
            return Err(match result.decision {
                ReviewDecision::Rejected => Refusal::RequestDenied,
                ReviewDecision::Approved | ReviewDecision::ApprovedOnce => Refusal::RequestAlreadyResolved,
            });
        }
        let expires = request.issued_at.checked_add(host.approvals.ttl())
            .map_err(|_| Refusal::RequestExpired)?;
        with_session_revision(host.store, session.as_str(), self.binding.projection, || {
            check_stop(self.stop.as_ref())?;
            check_stop(host.context.cancel())?;
            let now = SystemClock.now();
            if now < request.issued_at || now >= expires {
                return Err(Refusal::RequestExpired);
            }
            // Never fall back to shell, generic job.start or ApprovalStore::resolve.
            Err(Refusal::ExecutionUnavailable)
        })
        .map_err(|_| Refusal::ContextUnavailable)?
        .ok_or(Refusal::StaleReview)?
    }

    pub fn digest(&self) -> PlanDigest {
        self.plan.digest()
    }

    /// Re-read Workbench and rights, then compare exact current host bindings.
    /// The result is for server-side rendering. No check here is atomic with
    /// publication, job creation or approval consumption.
    pub fn preview(
        &self,
        host: &Host<'_>,
        current: &ResolvedBindings,
    ) -> Result<&FrozenPlan, Refusal> {
        check_stop(self.stop.as_ref())?;
        host.verify(&self.binding, self.plan.checked())?;
        host.adapters.verify(self.plan.checked(), current)?;
        self.compare_bindings(current)
    }

    fn compare_bindings(&self, current: &ResolvedBindings) -> Result<&FrozenPlan, Refusal> {
        if current != self.plan.bindings() {
            return Err(Refusal::StaleReview);
        }
        Ok(&self.plan)
    }

    /// Correlate the pending request with the host's authenticated reviewer.
    /// A legacy tenantless request fails closed. ApprovalRecord has no plan
    /// digest or decision. This never accepts, consumes or issues a grant.
    pub fn check_request_route(
        &self,
        host: &Host<'_>,
        current: &ResolvedBindings,
        expected_request: &ItemId,
        request: &ApprovalRecord,
        reviewer: &ApprovalActor,
    ) -> Result<(), Refusal> {
        self.preview(host, current)?;
        if &request.request != expected_request
            || request.tenant.as_ref() != Some(self.binding.scope.tenant())
            || request.session != self.binding.session
            || request.call_id != self.binding.call
            || &request.actor != reviewer || reviewer != self.binding.scope.submitter()
        {
            return Err(Refusal::WrongRequest);
        }
        Ok(())
    }
}

pub mod planning;

#[cfg(test)]
mod tests;
