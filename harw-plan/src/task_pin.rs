//! Exact read-only task pins for authorized, selected plan snapshots.
//! A pin is neither an approval nor a capability. A host must check the
//! active selection, current grants and per-task visibility on every read.
//! Deliberately no deserialization or display of raw identifiers.

use crate::parent_progress::snapshot_digest;
use crate::{Plan, PlanId, PlanMeta, PlanNode, PlanResult, RevisionId, TaskId};
use harw_types::{ContentDigest, TenantId};

/// Host-only identity check within one authorized view. The host derives
/// the binding from the authenticated project, owner and release generation.
#[derive(Clone, PartialEq, Eq)]
pub struct TaskPin {
    binding: ContentDigest,
    plan: PlanId,
    revision: RevisionId,
    digest: ContentDigest,
    meta: PlanMeta,
    task: TaskId,
}

impl TaskPin {
    /// Capture one unambiguous node. This surface requires a positive tenant
    /// binding even for stores that also support legacy unscoped reads.
    ///
    /// # Errors
    /// Propagates failure to digest the typed snapshot.
    pub fn capture(
        binding: ContentDigest,
        tenant: &TenantId,
        plan: &Plan,
        meta: PlanMeta,
        task: &TaskId,
    ) -> PlanResult<Option<Self>> {
        if selected(tenant, plan, meta, task).is_none() {
            return Ok(None);
        }
        Ok(Some(Self {
            binding,
            plan: plan.id.clone(),
            revision: plan.revision,
            digest: snapshot_digest(plan)?,
            meta,
            task: task.clone(),
        }))
    }

    /// Non-authorizing commitment to a pin captured by the source owner.
    /// A later reader must independently establish the original scope and
    /// compare the pin against the exact admitted snapshot.
    #[must_use]
    pub fn commitment(&self) -> Option<ContentDigest> {
        let bytes = serde_json::to_vec(&("harw.task-pin/v1", self.binding, &self.plan,
            self.revision, self.digest, self.meta, &self.task)).ok()?;
        Some(ContentDigest::of(&bytes))
    }

    /// Local TUI plans have an explicitly absent plan tenant. Bind an
    /// isolated projection to the positive job tenant and project-session
    /// commitment without assigning that tenant to the plan. No transferable
    /// pin is returned. The regular tenant resolver is unchanged.
    ///
    /// # Errors
    /// Propagates failure to digest the typed snapshot.
    pub fn isolated_local_commitment(
        binding: ContentDigest, job_tenant: &TenantId, plan: &Plan, meta: PlanMeta, task: &TaskId,
    ) -> PlanResult<Option<ContentDigest>> {
        if plan.tenant.is_some() || job_tenant.as_str() != "tui" || binding.as_bytes() == &[0; 32]
            || meta.archived || meta.approval != crate::PlanApproval::Confirmed
            || !plan.id.is_valid() || task.as_str().trim().is_empty()
            || task.as_str().chars().any(char::is_control)
            || plan.nodes.iter().filter(|n| &n.id == task).count() != 1
        { return Ok(None); }
        let Some(bytes) = serde_json::to_vec(&("harw.task-pin/isolated-tui/v1", job_tenant, binding)).ok()
            else { return Ok(None) };
        let pin = Self { binding: ContentDigest::of(&bytes), plan: plan.id.clone(),
            revision: plan.revision, digest: snapshot_digest(plan)?, meta, task: task.clone() };
        Ok(pin.commitment())
    }

    /// Resolve against freshly authorized inputs. Never follow a newer tip.
    /// The returned node stays inside the host, pending field-level release.
    ///
    /// # Errors
    /// Propagates failure to digest the typed snapshot.
    pub fn resolve<'a>(
        &self,
        binding: &ContentDigest,
        tenant: &TenantId,
        plan: &'a Plan,
        meta: PlanMeta,
    ) -> PlanResult<Option<&'a PlanNode>> {
        if binding != &self.binding || plan.id != self.plan
            || plan.revision != self.revision || meta != self.meta
        {
            return Ok(None);
        }
        let Some(node) = selected(tenant, plan, meta, &self.task) else {
            return Ok(None);
        };
        Ok((snapshot_digest(plan)? == self.digest).then_some(node))
    }
}

fn selected<'a>(
    tenant: &TenantId,
    plan: &'a Plan,
    meta: PlanMeta,
    task: &TaskId,
) -> Option<&'a PlanNode> {
    let id = task.as_str();
    if plan.tenant.as_ref() != Some(tenant) || meta.archived || !plan.id.is_valid()
        || id.trim().is_empty() || id.chars().any(char::is_control)
    {
        return None;
    }
    let mut matches = plan.nodes.iter().filter(|n| &n.id == task);
    let node = matches.next()?;
    matches.next().is_none().then_some(node)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{base_node, base_plan};
    use crate::{PlanApproval, PlanError};

    fn fixture() -> (Plan, TenantId, ContentDigest) {
        let tenant = TenantId::from_str("tenant-a");
        let mut plan = base_plan();
        plan.tenant = Some(tenant.clone());
        plan.nodes.push(base_node("child"));
        (plan, tenant, ContentDigest::of(b"view-a"))
    }

    fn pin(plan: &Plan, tenant: &TenantId, view: ContentDigest) -> PlanResult<TaskPin> {
        TaskPin::capture(view, tenant, plan, PlanMeta::default(), &TaskId::new("child"))?
            .ok_or(PlanError::PlanNotFound)
    }

    #[test]
    fn local_task_does_not_convert_a_tenant_or_a_legacy_pin() -> PlanResult<()> {
        let (mut plan, other, view) = fixture();
        let tenant = TenantId::from_str("tui");
        let key = TaskId::new("child");
        let bind = |p: &Plan, t: &TenantId, v| TaskPin::isolated_local_commitment(
            v, t, p, PlanMeta::default(), &key);
        assert!(bind(&plan, &tenant, view)?.is_none());
        plan.tenant = None;
        let local = bind(&plan, &tenant, view)?;
        assert!(local.is_some());
        assert!(bind(&plan, &other, view)?.is_none());
        assert_ne!(bind(&plan, &tenant, ContentDigest::of(b"other session"))?, local);
        assert!(TaskPin::capture(view, &tenant, &plan, PlanMeta::default(), &key)?.is_none());
        plan.nodes.push(base_node("child"));
        assert!(bind(&plan, &tenant, view)?.is_none());
        Ok(())
    }

    #[test]
    fn exact_view_only() -> PlanResult<()> {
        let (p, t, v) = fixture();
        let key = pin(&p, &t, v.clone())?;
        let meta = PlanMeta::default();
        assert_eq!(key.resolve(&v, &t, &p, meta)?.map(|n| n.id.as_str()), Some("child"));
        let foreign = pin(&p, &t, ContentDigest::of(b"view-b"))?;
        assert_ne!(key.commitment(), foreign.commitment());
        assert!(key.resolve(&ContentDigest::of(b"view-b"), &t, &p, meta)?.is_none());
        assert!(key.resolve(&v, &TenantId::from_str("tenant-b"), &p, meta)?.is_none());
        Ok(())
    }

    #[test]
    fn rejects_drift_at_same_revision_and_new_revision() -> PlanResult<()> {
        let (p, t, v) = fixture();
        let key = pin(&p, &t, v.clone())?;
        let meta = PlanMeta::default();
        let mut other = p.clone();
        other.nodes.push(base_node("sibling"));
        assert!(key.resolve(&v, &t, &other, meta)?.is_none());
        let mut next = p.clone();
        next.revision = p.revision.next();
        assert!(key.resolve(&v, &t, &next, meta)?.is_none());
        let mut adjacent = p;
        adjacent.id = PlanId::new("another");
        assert!(key.resolve(&v, &t, &adjacent, meta)?.is_none());
        Ok(())
    }

    #[test]
    fn rejects_catalog_changes_even_when_plan_bytes_match() -> PlanResult<()> {
        let (p, t, v) = fixture();
        let key = pin(&p, &t, v.clone())?;
        let mut meta = PlanMeta { archived: true, ..PlanMeta::default() };
        assert!(key.resolve(&v, &t, &p, meta)?.is_none());
        meta.archived = false;
        meta.approval = PlanApproval::Proposed;
        assert!(key.resolve(&v, &t, &p, meta)?.is_none());
        Ok(())
    }

    #[test]
    fn rejects_missing_ambiguous_and_legacy_targets() -> PlanResult<()> {
        let (mut p, t, v) = fixture();
        let meta = PlanMeta::default();
        let id = TaskId::new("child");
        assert!(TaskPin::capture(v.clone(), &t, &p, meta, &TaskId::new("missing"))?.is_none());
        p.nodes.push(base_node("child"));
        assert!(TaskPin::capture(v.clone(), &t, &p, meta, &id)?.is_none());
        p.nodes.truncate(1);
        p.tenant = None;
        assert!(TaskPin::capture(v, &t, &p, meta, &id)?.is_none());
        Ok(())
    }
}
