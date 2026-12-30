//! Live local observation of an admitted reader. A requested job pin is
//! never a claim, proof of execution or capability to start a second worker.
use super::{ChildRecord, ManagedAgentSpawner, assigned_read::{Assignment, Release, Route}};
use harw_types::SessionId;
use jiff::Timestamp;
use std::{collections::BTreeMap, sync::Arc, time::Instant};

type Leases = [(Timestamp, Timestamp); 3];

struct Registration {
    release: Release,
    child: SessionId,
    leases: Leases,
    // Captured from the registered child, already descended from both
    // parents. A cloned receipt can observe cancellation, never initiate it.
    cancel: std::sync::OnceLock<crate::cancel::CancelToken>,
}

/// Opaque handle to one actual registration. Neither its contents nor a
/// serialized claim are accepted back as authority.
#[derive(Clone)]
pub struct AssignedChildReceipt(Arc<Registration>);

impl PartialEq for AssignedChildReceipt {
    fn eq(&self, other: &Self) -> bool { Arc::ptr_eq(&self.0, &other.0) }
}
impl Eq for AssignedChildReceipt {}
impl std::fmt::Debug for AssignedChildReceipt {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AssignedChildReceipt").finish_non_exhaustive()
    }
}

pub(super) fn live_parents(
    release: &Release, active: &BTreeMap<String, ChildRecord>, now: Timestamp,
) -> bool {
    let a = &release.assignment;
    let r = &release.route;
    let (Some(top), Some(sub)) = (
        active.get(r.issuer.session.as_str()), active.get(r.supervisor.session.as_str()),
    ) else { return false };
    a.attempt.parse::<u32>().is_ok_and(|n| n > 0 && n.to_string() == a.attempt)
        && release.covers(r, Instant::now()) && release.live_in(active)
        && top.child != sub.child && top.child != r.root && sub.child != r.root
        && top.admitted_at <= sub.admitted_at && sub.admitted_at <= now
        && now < top.lease_expires_at && now < sub.lease_expires_at
}

fn chain(
    release: &Release, child: &SessionId, active: &BTreeMap<String, ChildRecord>, now: Timestamp,
) -> Option<Leases> {
    let r = &release.route;
    let issuer = &r.issuer.session;
    let supervisor = &r.supervisor.session;
    let worker = active.get(child.as_str())?;
    if !live_parents(release, active, now)
        || child == issuer || child == supervisor || child == &r.root
        || &worker.child != child || worker.parent != *supervisor || worker.role != r.worker
        || worker.handoff_call_id != r.handoff || worker.status.is_terminal()
    {
        return None;
    }
    let lease = |id: &SessionId| {
        let rec = active.get(id.as_str())?;
        (rec.admitted_at <= now && now < rec.lease_expires_at)
            .then_some((rec.admitted_at, rec.lease_expires_at))
    };
    let leases = [lease(issuer)?, lease(supervisor)?, lease(child)?];
    (leases[0].0 <= leases[1].0 && leases[1].0 <= leases[2].0).then_some(leases)
}

impl AssignedChildReceipt {
    pub(super) fn registered(
        release: Release, child: &SessionId, active: &BTreeMap<String, ChildRecord>,
    ) -> Option<Self> {
        let leases = chain(&release, child, active, Timestamp::now())?;
        Some(Self(Arc::new(Registration {
            release, child: child.clone(), leases, cancel: std::sync::OnceLock::new(),
        })))
    }

    pub fn route(&self) -> &Route { &self.0.release.route }
    pub fn assignment(&self) -> &Assignment { &self.0.release.assignment }
    pub fn child(&self) -> &SessionId { &self.0.child }
    /// Public correlation only. Does not expose a revocation handle.
    pub fn grant_id(&self) -> String { self.0.release.id.to_string() }
    /// Nonblocking final fence for use under a durable record lock.
    pub fn grant_current(&self) -> bool {
        let now = Timestamp::now();
        self.0.release.covers(self.route(), Instant::now())
            && self.0.cancel.get().is_some_and(|token| !token.is_cancelled())
            && self.0.leases.iter().all(|(start, end)| *start <= now && now < *end)
    }
    /// Available only during the real registered start. The commitments
    /// identify approved prompts, but cannot be exchanged for a new grant.
    pub fn decision_receipts(&self) -> Option<[harw_types::ContentDigest; 2]> {
        self.grant_current().then_some(self.0.release.decisions)
    }
    pub fn admitted_at(&self) -> Timestamp { self.0.leases[2].0 }
    pub fn lease_expires_at(&self) -> Timestamp { self.0.leases[2].1 }

    pub(super) fn current_chain(&self, active: &BTreeMap<String, ChildRecord>) -> bool {
        chain(&self.0.release, self.child(), active, Timestamp::now()) == Some(self.0.leases)
    }
}

impl ManagedAgentSpawner {
    /// Resolve on this controller only. Busy or poisoned registries abstain.
    pub fn assigned_child_current(&self, receipt: &AssignedChildReceipt) -> bool {
        let route = receipt.route();
        let child = receipt.child();
        if !self.matches_reader(route) {
            return false;
        }
        let Ok(active) = self.active.try_lock() else { return false };
        let Ok(cancels) = self.cancellations.try_lock() else { return false };
        let Ok(tasks) = self.child_tasks.try_lock() else { return false };
        let Some(token) = cancels.get(child.as_str()) else { return false };
        tasks.get(child.as_str()).and_then(|task| task.assigned_receipt.as_ref()) == Some(receipt)
            && [&route.issuer.session, &route.supervisor.session, child].iter().all(|id|
                cancels.get(id.as_str()).is_some_and(|token| !token.is_cancelled()))
            && receipt.current_chain(&active)
            && self.grants.assigned_worker_live(child, &receipt.0.release, Instant::now())
            && !receipt.0.cancel.get_or_init(|| token.clone()).is_cancelled()
    }

    /// The caller must additionally re-resolve the current plan and goal.
    pub fn assigned_children(&self, root: &SessionId) -> Vec<AssignedChildReceipt> {
        let rows: Vec<_> = match self.child_tasks.try_lock() {
            Ok(tasks) => tasks.values().filter_map(|task| task.assigned_receipt.as_ref())
                .filter(|r| &r.route().root == root).cloned().collect(),
            Err(_) => return Vec::new(),
        };
        rows.into_iter().filter(|r| self.assigned_child_current(r)).collect()
    }
}
