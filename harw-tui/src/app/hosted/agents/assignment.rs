//! Join a fresh, validated assignment observation to a hosted graph.
//! The legacy wire has no receipt. Never infer one from the displayed role.
use crate::hosted::AttachmentRef;
use harw_protocol::agent_tree::{AgentGraph, AgentGraphParams, AgentTreeNode};
use harw_protocol::session_wire::JobRow;
use harw_runtime::task_selection::Receipt;
use jiff::Timestamp;

/// Private to the hosted surface. The driver owns the latest read ticket.
/// Only locally supplied typed observations may enter this adapter.
pub(crate) struct Issued<'a> {
    pub attachment: &'a AttachmentRef,
    pub ticket: &'a std::sync::Weak<()>,
    pub revision: &'a str,
    pub receipt: &'a Receipt,
}

pub(crate) struct AssignedRows<'a> {
    pub leader: &'a AgentTreeNode,
    pub worker: &'a AgentTreeNode,
    pub job: &'a JobRow,
    pub expires: Timestamp,
}

fn same_read(
    issued: &AttachmentRef,
    active: &AttachmentRef,
    ticket: &std::sync::Weak<()>,
    latest: &std::sync::Arc<()>,
) -> bool {
    issued.same(active) && ticket.ptr_eq(&std::sync::Arc::downgrade(latest))
}

fn same_job(job: &JobRow, work: &str, attempt: u32, root: &str, epoch: u64,
    checked: Timestamp, now: Timestamp) -> Option<Timestamp> {
    let sample = super::current_lease(job, root, checked, now)?;
    if job.work_id != work || job.attempts != attempt || sample.lease_epoch != epoch {
        return None;
    }
    let expires = Timestamp::from_millisecond(i64::try_from(sample.expires_ms).ok()?).ok()?;
    Some(expires.min(checked.checked_add(jiff::SignedDuration::from_secs(
        i64::try_from(2 * super::POLL.as_secs()).ok()?,
    )).ok()?))
}

/// Pass a fresh observation from the active claim, never the cached answer
/// as its own confirmation. An absent sidecar leaves both rows independent.
pub(crate) fn project<'a>(
    issued: &Issued<'_>,
    active: &AttachmentRef,
    latest: &std::sync::Arc<()>,
    fresh: Option<&Receipt>,
    graph: &'a AgentGraph,
    now: Timestamp,
) -> Option<AssignedRows<'a>> {
    let fresh = fresh?;
    let route = fresh.route();
    if !same_read(issued.attachment, active, issued.ticket, latest)
        || fresh != issued.receipt || now >= fresh.expires()
        || active.session.id != route.root || graph.revision != issued.revision
        || graph.unchanged || graph.jobs_truncated
    {
        return None;
    }
    graph.validate(&AgentGraphParams { session_id: route.root.clone(), after: None }).ok()?;
    let nodes = &graph.tree.as_ref()?.nodes;
    let leader = nodes.iter().find(|n| n.id == route.leader.session.as_str())?;
    let worker = nodes.iter().find(|n| n.id == route.worker.session.as_str())?;
    if leader.parent.as_deref() != Some(route.root.as_str())
        || worker.parent.as_deref() != Some(route.leader.session.as_str())
        || leader.role != route.leader.name || worker.role != route.worker.name
        || leader.activity.is_terminal() || worker.activity.is_terminal()
        || worker.job_work_id.as_deref() != Some(route.work.as_str())
    {
        return None;
    }
    let mut jobs = graph.jobs.as_ref()?.iter().filter(|j| j.work_id == route.work.as_str());
    let job = jobs.next()?;
    if jobs.next().is_some() {
        return None;
    }
    let expires = same_job(job, route.work.as_str(), route.job_attempt,
        route.root.as_str(), route.epoch, graph.checked_at, now)?;
    Some(AssignedRows { leader, worker, job, expires })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hosted::Visit;
    use harw_types::SessionId;
    use std::sync::Arc;

    #[test]
    fn same_chat_different_attachment_or_request_is_stale() {
        let visit = Visit::new();
        let id = SessionId::new();
        let first = AttachmentRef::for_test(visit.clone(), id.clone());
        let next = AttachmentRef::for_test(visit, id);
        let current = Arc::new(());
        let ticket = Arc::downgrade(&current);
        assert!(same_read(&first, &first, &ticket, &current));
        assert!(!same_read(&first, &next, &ticket, &current));
        assert!(!same_read(&first, &first, &ticket, &Arc::new(())));
    }

    #[test]
    fn a_reused_worker_session_does_not_identify_an_attempt() {
        let mut job = JobRow {
            work_id: "work".into(), kind: "worker".into(), state: "running".into(),
            title: "fixture".into(), summary: None, session_id: Some("root".into()),
            submitted_ms: 0, started_ms: Some(0), finished_ms: None, duration_ms: None,
            attempts: 4, can_cancel: false, can_retry: false,
            lease: Some(harw_protocol::session_wire::JobLeaseObservation {
                work_id: "work".into(), worker_id: "executor".into(), job_attempt: 5,
                lease_epoch: 7, record_revision: 9, heartbeat_ms: 0, expires_ms: 100,
            }),
        };
        let now = Timestamp::UNIX_EPOCH;
        assert!(same_job(&job, "work", 4, "root", 7, now, now).is_some());
        assert!(same_job(&job, "work", 3, "root", 7, now, now).is_none());
        assert!(same_job(&job, "other", 4, "root", 7, now, now).is_none());
        assert!(same_job(&job, "work", 4, "worker", 7, now, now).is_none());
        assert!(same_job(&job, "work", 4, "root", 6, now, now).is_none());
        job.lease = None;
        assert!(same_job(&job, "work", 4, "root", 7, now, now).is_none());
    }
}
