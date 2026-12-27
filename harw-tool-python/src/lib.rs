//! Host-side admission to review only. No model tool registration, approval
//! decision, job submission, environment activation or Workbench writes.
//!
//! The host supplies a session-private store, the current authenticated job
//! scope and call context, policy limits and a pinned environment. None are
//! deserialized from model arguments. Rebuild Host at each boundary.
//! A Workbench projection revision covers the manifest and hypotheses only.
//! It cannot replace a writer guard or a durable approval transaction.

use std::path::{Path, PathBuf};

use harw_authority::{FileWriteScope, Permission};
use harw_job_core::JobScope;
use harw_knowledge::KnowledgeStore;
use harw_knowledge::workbench::{WorkbenchScope, read_context_snapshot};
use harw_python_core::{
    Catalog, CheckedDraft, EffectKind, ExecutionBounds, FrozenPlan, NetworkScope, PlanDigest,
    PyError, PyPlanDraft, ResolvedBindings, ResolvedEnv, decode_draft, freeze, validate,
};
use harw_session_store::ApprovalRecord;
use harw_tools::ToolExecutionContext;
use harw_types::{ApprovalActor, ContentDigest, ItemId, SessionId, ToolCallId, TurnId};

/// This is the entire model-controlled input. Both forms use the same catalog.
pub enum Draft<'a> {
    Wire(&'a [u8]),
    Typed(PyPlanDraft),
}

/// Current trusted composition inputs. The caller must enforce project memory
/// visibility before providing the store. Project and shared scopes are excluded.
pub struct Host<'a> {
    pub store: &'a KnowledgeStore,
    pub context: &'a ToolExecutionContext,
    pub call: &'a ToolCallId,
    pub job: &'a JobScope,
    pub environment: &'a ResolvedEnv,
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
}

impl From<PyError> for Refusal {
    fn from(error: PyError) -> Self {
        Self::Plan(error)
    }
}

// Deliberately neither serializable nor Debug. Store roots stay host-private.
#[derive(PartialEq, Eq)]
struct Binding {
    scope: JobScope,
    session: SessionId,
    turn: TurnId,
    call: ToolCallId,
    store_root: PathBuf,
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

impl Host<'_> {
    fn snapshot(&self) -> Result<Binding, Refusal> {
        if self.context.cancel().is_some_and(|token| token.is_cancelled()) {
            return Err(Refusal::Cancelled);
        }
        let sandbox = self.context.sandbox();
        let workspace = sandbox.workspace();
        if workspace.tenant() != self.job.tenant() || workspace.workspace() != self.job.workspace() {
            return Err(Refusal::ScopeMismatch);
        }
        for permission in [
            Permission::ReadWorkspace,
            Permission::WriteWorkspace,
            Permission::ExecuteProcess,
        ] {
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
            scope: self.job.clone(),
            session: session.clone(),
            turn: self.context.turn_id().clone(),
            call: self.call.clone(),
            store_root: self.store.root().to_owned(),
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

/// A scoped request for host resolution, never a job or permission.
pub struct Pending {
    binding: Binding,
    checked: CheckedDraft,
}

/// A frozen review candidate. Its digest identifies the plan, not the actor,
/// session or approval. Those stay bound separately in this host object.
pub struct Review {
    binding: Binding,
    plan: FrozenPlan,
}

/// Catalog for the host's schema renderer. Pair step_schema() with
/// harw_python_core::schema_definitions() at the document root.
pub fn catalog() -> Result<Catalog, Refusal> {
    Ok(Catalog::first_party()?)
}

fn check(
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
    let binding = host.snapshot()?;
    let checked = check(input, &host.limits, host.environment)?;
    host.verify(&binding, &checked)?;
    Ok(Pending { binding, checked })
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
        let plan = bind(self.checked, &self.binding.environment, resolved)?;
        host.verify(&self.binding, plan.checked())?;
        Ok(Review {
            binding: self.binding,
            plan,
        })
    }
}

impl Review {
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
        host.verify(&self.binding, self.plan.checked())?;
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
            || &request.actor != reviewer
        {
            return Err(Refusal::WrongRequest);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
