//! Conservative host join for one admitted background child. Pass only
//! already authorized, correlated records from the same observation. No
//! transcript or ledger scans, role matching heuristics or scheduling here.
use harw_core::child_controller::ChildRecoveryView;
use harw_job_runtime::{JobKind, JobScope, JobState, StoredJob};
use harw_plan::task_pin::TaskPin;
use harw_protocol::{AgentOrchestrationEvent, AgentOrchestrationStatus};
use harw_session_store::ChildLeaseRecord;
use harw_types::background_result::{BackgroundResult, BackgroundSource};
use harw_types::{ContentDigest, SessionId, ToolCallId, WorkId};

use super::Selection;
use std::collections::{BTreeMap, BTreeSet};

/// Visit-local attempt keys, allocated only from host-proven execution
/// bindings. Never convert a task ID, array offset, or lease counter to one.
pub struct Endpoint<'a> {
    pub alias: &'a str,
    pub pin: &'a TaskPin,
    pub session: &'a SessionId,
    pub attempt: u64,
}

pub struct HandoffRead<'a> {
    pub root: &'a SessionId,
    pub scope: &'a JobScope,
    pub parent: Endpoint<'a>,
    pub child: Endpoint<'a>,
    pub call: &'a ToolCallId,
    pub work: &'a WorkId,
    pub event: &'a AgentOrchestrationEvent,
    pub lease: &'a ChildLeaseRecord,
    pub job: &'a StoredJob,
}

/// Private correlation only. Map the key to a collision-checked, visit-local
/// integer for the visualizer. This is neither an outcome nor a grant.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Edge {
    binding: ContentDigest,
    key: ContentDigest,
    kind: Kind,
    source: u64,
    target: u64,
    from: ContentDigest,
    to: ContentDigest,
}

impl Selection<'_> {
    /// Count a parent-to-child acceptance only when the host joins both
    /// task pins to the issued attempt pair. Recovery may emit Admitted
    /// again with a different event ID, so that ID cannot be the edge key.
    /// Later lease epochs require the original, separately preserved binding.
    pub fn accepted_handoff(
        &self, read: &HandoffRead<'_>,
        current: impl Fn(&ContentDigest, &HandoffRead<'_>) -> bool,
    ) -> Option<Edge> {
        let parent = self.exact(read.parent.alias, read.parent.pin)?.node;
        let child = self.exact(read.child.alias, read.child.pin)?.node;
        let row = read.job;
        let event = read.event;
        let lease = read.lease;
        if parent.id == child.id || read.parent.attempt == read.child.attempt
            || read.parent.session == read.child.session || read.scope.tenant() != self.tenant
            || &row.scope != read.scope || &row.job.id != read.work || row.lease_epoch != 1
            || matches!(row.job.state, JobState::Pending | JobState::Ready)
            || !matches!(&row.job.kind, JobKind::Custom(k) if k == "agent")
            || row.input.get("kind")?.as_str()? != "agent"
            || row.input.get("root_session_id")?.as_str()? != read.root.as_str()
            || row.input.get("child_id")?.as_str()? != read.child.session.as_str()
            || row.input.pointer("/recovery/schema")?.as_str()? != "harw.agent-job.recovery/v1"
            || event.schema_version != AgentOrchestrationEvent::CURRENT_SCHEMA_VERSION
            || event.status != AgentOrchestrationStatus::Admitted || event.event_id.trim().is_empty()
            || &event.root_session_id != read.root || &event.child_session_id != read.child.session
            || &event.parent_session_id != read.parent.session
            || lease.owner_work_id.as_ref() != Some(read.work)
            || &lease.child != read.child.session || &lease.parent != read.parent.session
            || &lease.handoff_call_id != read.call || lease.role != event.role
            || lease.depth != event.depth || !current(&self.binding, read)
        {
            return None;
        }
        let snapshot: ChildRecoveryView = serde_json::from_value(
            row.input.pointer("/recovery/snapshot")?.clone(),
        ).ok()?;
        if snapshot.child != lease.child || snapshot.parent != lease.parent
            || snapshot.handoff_call_id != lease.handoff_call_id
            || snapshot.role != lease.role || snapshot.depth != lease.depth
        {
            return None;
        }
        let key = serde_json::to_vec(&(
            "harw.task.handoff/v1", read.scope, read.root, read.parent.session,
            read.child.session, read.call, read.work,
        )).ok()?;
        current(&self.binding, read).then_some(Edge {
            binding: self.binding, key: ContentDigest::of(&key), kind: Kind::AcceptedHandoff,
            from: ContentDigest::of(read.parent.alias.as_bytes()),
            to: ContentDigest::of(read.child.alias.as_bytes()),
            source: read.parent.attempt,
            target: read.child.attempt,
        })
    }

    /// Child-to-parent message already committed in the authorized parent
    /// transcript. The host witness binds the exact item and both attempts.
    /// A ChildCompletion is a delivery, not a second handoff or a message.
    pub fn delivered_message(
        &self, child: Endpoint<'_>, parent: Endpoint<'_>, result: &BackgroundResult,
        committed: impl FnOnce(&ContentDigest, &Endpoint<'_>, &Endpoint<'_>, &BackgroundResult) -> bool,
    ) -> Option<Edge> {
        self.exact(child.alias, child.pin)?;
        self.exact(parent.alias, parent.pin)?;
        if child.alias == parent.alias || child.attempt == parent.attempt
            || child.session == parent.session || !result.valid_for(parent.session)
            || !matches!(result.source(), BackgroundSource::ChildMessage { child: id, .. } if id == child.session)
            || !committed(&self.binding, &child, &parent, result)
        {
            return None;
        }
        let key = serde_json::to_vec(&(
            "harw.task.message/v1", parent.session, result.id(),
        )).ok()?;
        Some(Edge {
            binding: self.binding, key: ContentDigest::of(&key), kind: Kind::Interaction,
            from: ContentDigest::of(child.alias.as_bytes()),
            to: ContentDigest::of(parent.alias.as_bytes()),
            source: child.attempt, target: parent.attempt,
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    AcceptedHandoff,
    Interaction,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Receipt {
    pub id: u64,
    pub source: u64,
    pub target: u64,
    pub kind: Kind,
}

/// Disposable host state for one anchor and one plan. The binding includes
/// visit, audience, issuer, scope, definition and grant generation. Retire
/// this entire map on any gap, revocation, conflict, or exhausted capacity.
/// No reassignment or truncation of identifiers within a visit.
pub struct VisitIds {
    binding: ContentDigest,
    plan: harw_plan::PlanId,
    tasks: BTreeMap<harw_plan::TaskId, (ContentDigest, u64)>,
    attempts: BTreeMap<ContentDigest, (ContentDigest, u64)>,
    receipts: BTreeMap<ContentDigest, (Edge, u64)>,
}

impl VisitIds {
    pub fn new(view: &Selection<'_>) -> Self {
        Self {
            binding: view.binding,
            plan: view.plan.id.clone(),
            tasks: BTreeMap::new(),
            attempts: BTreeMap::new(),
            receipts: BTreeMap::new(),
        }
    }

    /// The optional attempt commitment is issued by the execution owner
    /// and includes the actual agent attempt identity, independently of task.
    pub fn issue(
        &mut self, view: &Selection<'_>, alias: &str, pin: &TaskPin,
        attempt: Option<ContentDigest>,
    ) -> Option<(u64, Option<u64>)> {
        if view.binding != self.binding || view.plan.id != self.plan {
            return None;
        }
        let task = &view.exact(alias, pin)?.node.id;
        let name = ContentDigest::of(alias.as_bytes());
        let id = match self.tasks.get(task) {
            Some(&(seen, id)) if seen == name => id,
            Some(_) => return None,
            None => {
                if self.tasks.len() >= 200 || self.tasks.values().any(|(old, _)| old == &name) {
                    return None;
                }
                self.tasks.len() as u64 + 1
            }
        };
        let number = match attempt {
            None => None,
            Some(key) => match self.attempts.get(&key) {
                Some(&(seen, n)) if seen == name => Some(n),
                Some(_) => return None,
                None if self.attempts.len() < 200 => Some(self.attempts.len() as u64 + 1),
                None => return None,
            },
        };
        self.tasks.entry(task.clone()).or_insert((name, id));
        if let (Some(key), Some(number)) = (attempt, number) {
            self.attempts.entry(key).or_insert((name, number));
        }
        Some((id, number))
    }

    /// Supply the complete current set of visible attempts and proven edges.
    /// Missing coverage is unknown. A duplicate stable key must agree exactly.
    /// After None discard the map. The caller also runs the card's tracker.
    pub fn receipts(
        &mut self, view: &Selection<'_>, visible: &[u64], complete: Option<&[Edge]>,
    ) -> Option<Vec<Receipt>> {
        let edges = complete?;
        if view.binding != self.binding || view.plan.id != self.plan
            || visible.len() > 200 || edges.len() > 4096
        {
            return None;
        }
        let released: BTreeSet<_> = view.by_alias.iter().filter_map(|(name, entry)| {
            let (alias, _) = self.tasks.get(&entry.node.id)?;
            (ContentDigest::of(name.as_bytes()) == *alias).then_some(*alias)
        }).collect();
        let mut live = BTreeMap::new();
        let mut assigned = BTreeSet::new();
        for n in visible {
            let (alias, _) = self.attempts.values().find(|(_, id)| id == n)?;
            if !assigned.insert(*alias) || !released.contains(alias) {
                return None;
            }
            live.insert(*n, *alias);
        }
        let mut rows = BTreeMap::new();
        let mut new_receipts = BTreeMap::new();
        for edge in edges {
            if edge.binding != self.binding || edge.source == edge.target
                || live.get(&edge.source) != Some(&edge.from)
                || live.get(&edge.target) != Some(&edge.to)
            {
                return None;
            }
            let known = self.receipts.get(&edge.key).or_else(|| new_receipts.get(&edge.key));
            let id = match known {
                Some(&(seen, id)) if seen == *edge => id,
                Some(_) => return None,
                None => {
                    let count = self.receipts.len() + new_receipts.len();
                    if count >= 4096 { return None; }
                    let id = count as u64 + 1;
                    new_receipts.insert(edge.key, (*edge, id));
                    id
                }
            };
            rows.insert(id, Receipt {
                id, source: edge.source, target: edge.target, kind: edge.kind,
            });
        }
        self.receipts.extend(new_receipts);
        Some(rows.into_values().collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use harw_plan::testing::{base_node, base_plan};
    use harw_plan::PlanMeta;
    use harw_protocol::uia::AssistantTaskRow;
    use harw_types::TenantId;

    #[test]
    fn visit_rejects_reuse_and_unknown_coverage() -> Result<(), &'static str> {
        let t = TenantId::from_str("owner");
        let mut p = base_plan();
        let a = "0000000000000001";
        let b = "0000000000000002";
        p.nodes = vec![base_node(a), base_node(b)];
        p.tenant = Some(t.clone());
        let row = |n: &harw_plan::PlanNode| Some(AssistantTaskRow {
            id: n.id.as_str().into(), status: "draft".into(), objective: "step".into(),
            can_edit: false, can_block: false,
        });
        let v = Selection::new(ContentDigest::of(b"one"), &t, &p, PlanMeta::default(), row)
            .ok_or("selection")?;
        let w = Selection::new(ContentDigest::of(b"two"), &t, &p, PlanMeta::default(), row)
            .ok_or("other")?;
        let mut ids = VisitIds::new(&v);
        let attempt = Some(ContentDigest::of(b"attempt"));
        assert!(ids.issue(&v, a, &v.pin(a).ok_or("a")?, attempt).is_some());
        assert!(ids.issue(&v, b, &v.pin(b).ok_or("b")?, attempt).is_none());
        assert_eq!(ids.tasks.len(), 1);
        assert!(VisitIds::new(&v).receipts(&w, &[], Some(&[])).is_none());
        assert!(VisitIds::new(&v).receipts(&v, &[], None).is_none());
        assert!(VisitIds::new(&v).receipts(&v, &[], Some(&[])).is_some());
        Ok(())
    }

    #[test]
    fn only_a_proven_message_yields_one_reverse_edge() -> Result<(), &'static str> {
        let t = TenantId::from_str("owner");
        let mut p = base_plan();
        let a = "0000000000000001";
        let b = "0000000000000002";
        p.nodes = vec![base_node(a), base_node(b)];
        p.tenant = Some(t.clone());
        let view = Selection::new(ContentDigest::of(b"view"), &t, &p, PlanMeta::default(), |n| {
            Some(AssistantTaskRow {
                id: n.id.as_str().into(), status: "draft".into(), objective: "step".into(),
                can_edit: false, can_block: false,
            })
        }).ok_or("selection")?;
        let pa = view.pin(a).ok_or("parent")?;
        let pb = view.pin(b).ok_or("child")?;
        let root = SessionId::from_str("root");
        let next = SessionId::from_str("child");
        let parent = || Endpoint { alias: a, pin: &pa, session: &root, attempt: 1 };
        let child = || Endpoint { alias: b, pin: &pb, session: &next, attempt: 2 };
        let result = BackgroundResult::capture(root.clone(), BackgroundSource::ChildMessage {
            child: next.clone(), question: false,
        }, "message".into()).ok_or("message")?;
        assert!(view.delivered_message(child(), parent(), &result, |_, _, _, _| false).is_none());
        let edge = || view.delivered_message(child(), parent(), &result, |_, _, _, _| true);
        let first = edge().ok_or("edge")?;
        assert_eq!((first.source, first.target), (2, 1));
        assert!(edge() == Some(first));
        let mut ids = VisitIds::new(&view);
        let one = Some(ContentDigest::of(b"owner attempt one"));
        let two = Some(ContentDigest::of(b"owner attempt two"));
        assert_eq!(ids.issue(&view, a, &pa, one), Some((1, Some(1))));
        assert_eq!(ids.issue(&view, b, &pb, two), Some((2, Some(2))));
        assert_eq!(ids.issue(&view, b, &pb, two), Some((2, Some(2))));
        let wrong = Edge { target: 3, ..first };
        assert!(ids.receipts(&view, &[1, 2], Some(&[first, wrong])).is_none());
        assert!(ids.receipts.is_empty());
        let rows = ids.receipts(&view, &[1, 2], Some(&[first, first])).ok_or("receipts")?;
        assert_eq!(rows.len(), 1);
        assert!(rows.first().is_some_and(|r| r.id == 1 && r.kind == Kind::Interaction));
        assert!(ids.receipts(&view, &[1], Some(&[first])).is_none());
        let done = BackgroundResult::capture(root.clone(), BackgroundSource::ChildCompletion {
            child: next.clone(), handoff: None,
        }, "done".into()).ok_or("completion")?;
        assert!(view.delivered_message(child(), parent(), &done, |_, _, _, _| true).is_none());
        Ok(())
    }
}
