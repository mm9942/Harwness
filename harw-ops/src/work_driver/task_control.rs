//! Host-only task projection over an already authorized plan release.
//! No operation registration, new scheduler, request authority or raw wire format.
//! Rebuild for every read under the current selection and grant, then recheck
//! release rights at delivery. The host resolves cursors and pins privately.

use std::collections::{BTreeMap, BTreeSet};

use harw_plan::task_pin::TaskPin;
use harw_plan::{
    Plan, PlanApproval, PlanMeta, PlanNode, PlanNodeKind, PlanNodeStatus, TaskId,
};
use harw_plan_bridge::team_contribution::TeamLedgerView;
use harw_plan_bridge::team_plan::step_taken;
use harw_protocol::uia::{
    ASSISTANT_PLANNING_PAGE, AssistantPlanningAction, AssistantPlanningChange as Change,
    AssistantTaskRow,
};
use harw_types::{ContentDigest, TenantId};

mod driver;
pub mod handoff;
pub use driver::{Control, ControlReview, DriverObservation, Execution, RunLink, Validation};

/// Only terms authorized for release may influence a match.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Query {
    pub text: String,
    pub status: Option<PlanNodeStatus>,
    pub kind: Option<PlanNodeKind>,
    pub parent: Option<String>,
}

/// A bounded continuation kept by the host. Never expose the binding or digest.
pub struct Cursor {
    binding: ContentDigest,
    content: ContentDigest,
    query: Query,
    next: usize,
}

/// Only previously released aliases can appear in these edges.
pub struct Hit<'a> {
    pub row: &'a AssistantTaskRow,
    pub kind: PlanNodeKind,
    pub parent: Option<&'a str>,
    pub dependencies: Vec<&'a str>,
}

pub struct Page<'a> {
    pub hits: Vec<Hit<'a>>,
    pub more: Option<Cursor>,
}

struct Entry<'a> {
    node: &'a PlanNode,
    row: AssistantTaskRow,
}

/// One selected snapshot. Never cache beyond the guarded host read.
pub struct Selection<'a> {
    binding: ContentDigest,
    tenant: &'a TenantId,
    plan: &'a Plan,
    meta: PlanMeta,
    content: ContentDigest,
    by_alias: BTreeMap<String, Entry<'a>>,
    aliases: BTreeMap<TaskId, String>,
}

fn alias(value: &str) -> bool {
    value.len() == 16 && value.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn status(value: PlanNodeStatus) -> &'static str {
    match value {
        PlanNodeStatus::Draft => "draft",
        PlanNodeStatus::Ready => "ready",
        PlanNodeStatus::InProgress => "in_progress",
        PlanNodeStatus::Blocked => "blocked",
        PlanNodeStatus::Completed => "completed",
        PlanNodeStatus::Superseded => "superseded",
        PlanNodeStatus::Invalidated => "invalidated",
    }
}

impl<'a> Selection<'a> {
    /// The release callback returns a host-projected row only if its kind and
    /// links to other released rows may be seen too. Never pass model data here.
    /// The binding includes owner, workspace, project, session and release epoch.
    pub fn new(
        binding: ContentDigest,
        tenant: &'a TenantId,
        plan: &'a Plan,
        meta: PlanMeta,
        mut release: impl FnMut(&PlanNode) -> Option<AssistantTaskRow>,
    ) -> Option<Self> {
        if plan.tenant.as_ref() != Some(tenant) || meta.archived || !plan.id.is_valid()
            || plan.nodes.len() > usize::from(u16::MAX)
        {
            return None;
        }
        let mut ids = BTreeSet::new();
        let mut by_alias = BTreeMap::new();
        let mut aliases = BTreeMap::new();
        for node in &plan.nodes {
            let raw = node.id.as_str();
            if raw.trim().is_empty() || raw.chars().any(char::is_control) || !ids.insert(&node.id) {
                return None;
            }
            let Some(mut row) = release(node) else { continue };
            if !alias(&row.id) || !Change::valid_text(&row.objective)
                || row.status != status(node.status) || by_alias.contains_key(&row.id)
            {
                return None;
            }
            let idle = node.assignment.is_none() && (1..u64::MAX).contains(&plan.revision.value());
            row.can_edit &= idle && node.status == PlanNodeStatus::Draft
                && meta.approval == PlanApproval::Proposed && row.objective == node.objective;
            row.can_block &= idle && row.objective == node.objective && matches!(node.status, PlanNodeStatus::Draft | PlanNodeStatus::Ready);
            aliases.insert(node.id.clone(), row.id.clone());
            by_alias.insert(row.id.clone(), Entry { node, row });
        }
        let released: Vec<_> = by_alias.values().map(|e| &e.row).collect();
        let digest = harw_plan::parent_progress::snapshot_digest(plan).ok()?;
        let bytes = serde_json::to_vec(&("harw.task.release/v1", digest, meta, released)).ok()?;
        Some(Self { binding, tenant, plan, meta, content: ContentDigest::of(&bytes), by_alias, aliases })
    }

    /// Missing and unreleased tasks return the same answer.
    pub fn get(&self, id: &str) -> Option<Hit<'_>> {
        let entry = self.by_alias.get(id)?;
        let name = |key: &TaskId| self.aliases.get(key).map(String::as_str);
        Some(Hit {
            row: &entry.row,
            kind: entry.node.kind,
            parent: entry.node.parent.as_ref().and_then(name),
            dependencies: entry.node.dependencies.iter().filter_map(name).collect(),
        })
    }

    /// Stable alias order. Page size follows the existing planning protocol.
    /// Search only the released objective. No hidden counts, terms or samples.
    pub fn search(&self, query: &Query, cursor: Option<&Cursor>) -> Option<Page<'_>> {
        if (!query.text.is_empty() && !Change::valid_text(&query.text))
            || query.parent.as_deref().is_some_and(|id| !alias(id))
        {
            return None;
        }
        let start = match cursor {
            Some(c) if c.binding == self.binding && c.content == self.content && &c.query == query => c.next,
            Some(_) => return None,
            None => 0,
        };
        let term = query.text.to_lowercase();
        let mut matches = self.by_alias.values().filter(|e| {
            query.status.is_none_or(|s| s == e.node.status)
                && query.kind.is_none_or(|k| k == e.node.kind)
                && query.parent.as_ref().is_none_or(|p| {
                    e.node.parent.as_ref().and_then(|id| self.aliases.get(id)) == Some(p)
                })
                && (term.is_empty() || e.row.objective.to_lowercase().contains(&term))
        }).skip(start);
        let mut hits = Vec::new();
        for entry in matches.by_ref().take(ASSISTANT_PLANNING_PAGE) {
            hits.push(self.get(&entry.row.id)?);
        }
        let more = matches.next().map(|_| Cursor {
            binding: self.binding,
            content: self.content,
            query: query.clone(),
            next: start + hits.len(),
        });
        Some(Page { hits, more })
    }

    /// Keep the resulting pin server-side. It is not a grant.
    pub fn pin(&self, id: &str) -> Option<TaskPin> {
        let node = self.by_alias.get(id)?.node;
        TaskPin::capture(self.binding, self.tenant, self.plan, self.meta, &node.id).ok()?
    }

    fn exact(&self, id: &str, pin: &TaskPin) -> Option<&Entry<'a>> {
        let entry = self.by_alias.get(id)?;
        let node = pin.resolve(&self.binding, self.tenant, self.plan, self.meta).ok()??;
        (node.id == entry.node.id).then_some(entry)
    }

    /// Route only to existing review. The host validates/redacts the request,
    /// binds it to the active grant and publishes under its existing writer lock.
    pub fn preview(
        &self, id: &str, pin: &TaskPin, change: Change,
    ) -> Option<AssistantPlanningAction> {
        let entry = self.exact(id, pin)?;
        if change.expected() != self.plan.revision.value() {
            return None;
        }
        match &change {
            Change::EditTask { id: target, objective, .. }
                if target == id && entry.row.can_edit && Change::valid_text(objective)
                    && objective != &entry.row.objective => {}
            Change::BlockTask { id: target, .. } if target == id && entry.row.can_block => {}
            _ => return None,
        }
        Some(AssistantPlanningAction::Preview { change })
    }

    /// Proposal filtering only. Host supplies all current ledgers and the
    /// result of its private ready_steps check (including linked evidence).
    /// Never authorize dispatch from this answer.
    pub fn team_candidate(
        &self, id: &str, pin: &TaskPin, project: &str,
        ledgers: Option<&[TeamLedgerView]>, ready_steps: &[&PlanNode],
    ) -> bool {
        let (Some(entry), Some(views)) = (self.exact(id, pin), ledgers) else { return false };
        let node = entry.node;
        self.meta.approval == PlanApproval::Confirmed && !project.trim().is_empty()
            && !views.is_empty()
            && ready_steps.iter().any(|other| std::ptr::eq(*other, node))
            && super::work_driver_team_node_supported(node)
            && harw_plan::graph::blocked_by(self.plan, &node.id).is_empty()
            && !step_taken(views, project, &self.plan.id, self.plan.revision, &node.id, None)
    }
}

#[cfg(test)]
mod tests;
