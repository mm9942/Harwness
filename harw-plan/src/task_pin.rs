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
    fn exact_view_only() -> PlanResult<()> {
        let (p, t, v) = fixture();
        let key = pin(&p, &t, v.clone())?;
        let meta = PlanMeta::default();
        assert_eq!(key.resolve(&v, &t, &p, meta)?.map(|n| n.id.as_str()), Some("child"));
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
