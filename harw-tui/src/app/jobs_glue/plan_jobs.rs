//! Read-only durable work beside the local managed-jobs window. No process
//! actions, transcript entries, model fragments or inferred child identity.
use super::{Arc, ChatApp, Instant, JOBS_REFRESH_INTERVAL, oneshot};
use harw_job_core::{JobState, StoredJob};
use harw_plan::PlanNodeStatus;
use harw_plan_bridge::{PlanJobBridge, assigned_read};
use harw_protocol::session_wire::JobLeaseObservation;
use harw_runtime::{RuntimeAssembly, task_selection::AssignedChildReceipt};
use harw_types::{ApprovalActor, PermissionTier, PrincipalKind};
use jiff::Timestamp;
use std::sync::Weak;

#[derive(Debug, PartialEq, Eq)]
struct Line {
    text: String,
    expires_ms: Option<u64>,
    child: Option<AssignedChildReceipt>,
}

#[derive(Default, Debug)]
pub(super) struct Samples {
    owner: Weak<RuntimeAssembly>,
    requested: Option<Instant>,
    sampled: Option<Instant>,
    read: Option<oneshot::Receiver<Vec<Line>>>,
    rows: Vec<Line>,
}

fn source(app: &ChatApp) -> Option<&Arc<RuntimeAssembly>> {
    let runtime = app.runtime()?;
    let principal = runtime.principal();
    (principal.kind() == PrincipalKind::Human
        && principal.tier() >= PermissionTier::Operator
        && runtime.root_session_id() == app.session_id()
        && runtime.operations().find_by_name("jobs").is_some()
        && runtime.job_store().is_some()
        && Arc::ptr_eq(&app.plan_services()?.plan_store, &runtime.plan_services()?.plan))
        .then_some(runtime)
}

pub(super) fn enabled(app: &ChatApp) -> bool {
    source(app).is_some()
}

fn live_claim(record: &StoredJob, now: Timestamp) -> Option<JobLeaseObservation> {
    let lease = record.lease.as_ref()?;
    if record.job.state != JobState::Running || record.cancellation.is_some()
        || record.completion.is_some() || lease.work_id != record.job.id
        || lease.epoch != record.lease_epoch || lease.nonce.trim().is_empty()
        || lease.acquired_at > lease.heartbeat_at || lease.heartbeat_at > now
        || lease.is_expired(now)
    {
        return None;
    }
    let sample = JobLeaseObservation {
        work_id: record.job.id.to_string(),
        worker_id: lease.holder.clone(),
        record_revision: record.revision,
        lease_epoch: lease.epoch,
        job_attempt: record.job.attempts.checked_add(1)?,
        heartbeat_ms: u64::try_from(lease.heartbeat_at.as_millisecond()).ok()?,
        expires_ms: u64::try_from(lease.expires_at.as_millisecond()).ok()?,
    };
    let checked = u64::try_from(now.as_millisecond()).ok()?;
    sample.current_at(record.job.id.as_str(), record.job.attempts,
        u64::try_from(lease.acquired_at.as_millisecond()).ok()?, checked, checked)
        .then_some(sample)
}

fn snapshot(runtime: &RuntimeAssembly) -> Option<Vec<Line>> {
    let plans = &runtime.plan_services()?.plan;
    let jobs = runtime.job_store()?;
    let workspace = runtime.sandbox().workspace();
    let plan = plans.current().ok()?;
    if plan.tenant.as_ref() != Some(workspace.tenant()) {
        return None;
    }
    let mut rows = Vec::new();
    let mut observed = Vec::new();
    // Bound ledger I/O, prefer live work, and show at most one sample of
    // each kind. Missing observations say nothing about other jobs.
    for phase in [PlanNodeStatus::InProgress, PlanNodeStatus::Completed] {
        for node in plan.nodes.iter().filter(|n| n.status == phase)
            .filter(|n| n.assignment.is_some()).take(4)
        {
            let assigned = assigned_read::assigned_job(node);
            let Some(work) = assigned.clone().or_else(|| PlanJobBridge::assigned_admission_id(node))
                else { continue };
            if plan.nodes.iter().filter(|n| n.id == node.id ||
                n.assignment.as_ref().and_then(|a| a.job.as_deref()) == Some(work.as_str()))
                .count() != 1
            {
                continue;
            }
            let loaded = if assigned.is_some() {
                jobs.verified_assigned_read(&work)
            } else {
                jobs.get(&work)
            };
            let Ok(record) = loaded else { continue };
            if record.job.id != work || record.scope.tenant() != workspace.tenant()
                || record.scope.workspace() != workspace.workspace()
                || !matches!(record.scope.submitter(), ApprovalActor::Operator { id }
                    if id == runtime.principal().id())
                || !matches!(jobs.is_ordinary_profile_job(&record), Ok(true))
            {
                continue;
            }
            let task = crate::sanitize::sanitize_inline(node.id.as_str());
            let row = if assigned.is_some() {
                if phase != PlanNodeStatus::Completed { continue; }
                let Some(proof) = assigned_read::observation(&plan, &record) else { continue };
                Line {
                    child: None, expires_ms: None,
                    text: format!("Verified read · job {} · child {} · lease #{} · call {} · task {} · {} B · {}",
                        crate::sanitize::sanitize_inline(work.as_str()),
                        crate::sanitize::sanitize_inline(proof.child.as_str()), proof.lease_epoch,
                        crate::sanitize::sanitize_inline(proof.call.as_str()), task, proof.bytes, proof.digest),
                }
            } else if phase == PlanNodeStatus::InProgress {
                if !PlanJobBridge::matches_admission(&plan, node, &record) {
                    continue;
                }
                let Some(claim) = live_claim(&record, Timestamp::now()) else { continue };
                Line {
                    child: None,
                    text: format!("Lease #{} · worker {} · task {} · plan r{}",
                        claim.job_attempt, claim.worker_id, task, plan.revision.value()),
                    expires_ms: Some(claim.expires_ms),
                }
            } else {
                let Some(receipt) = PlanJobBridge::artifact_receipt(&plan, node, &record) else {
                    continue;
                };
                Line {
                    child: None,
                    text: format!("Artifact r{} · job #{} · {} B · task {} · criterion {}",
                        receipt.verified_revision, receipt.job_attempt, receipt.bytes,
                        task, receipt.criterion_digest),
                    expires_ms: None,
                }
            };
            rows.push(row);
            observed.push(record);
            break;
        }
    }
    for record in observed {
        if jobs.get(&record.job.id).ok()? != record
            || !matches!(jobs.is_ordinary_profile_job(&record), Ok(true))
        {
            return None;
        }
    }
    // A separate local child identity. Its attempt is the plan assignment
    // attempt, its lease is the actual controller lease, and its grant can
    // end earlier. No lookup by role, job id or model-provided text.
    if let Some(child) = runtime.assigned_child_for_plan(&plan)
        && let Ok(expiry) = u64::try_from(child.lease_expires_at().as_millisecond())
    {
        let pin = child.assignment();
        let task = crate::sanitize::sanitize_inline(&pin.task);
        let role = crate::sanitize::sanitize_inline(&child.route().worker);
        rows.insert(0, Line {
            text: format!("Child {} · {} · admitted #{} · task {} · plan r{} · parent {} · {}/{}/{} · goal r{} · epoch {} · lease until {}",
                crate::sanitize::sanitize_inline(child.child().as_str()), role, pin.attempt, task, pin.revision,
                crate::sanitize::sanitize_inline(child.route().supervisor.session.as_str()),
                crate::sanitize::sanitize_inline(&pin.family), crate::sanitize::sanitize_inline(&pin.clan),
                crate::sanitize::sanitize_inline(&pin.cell), pin.goal_revision,
                pin.authority_epoch, child.lease_expires_at()),
            expires_ms: Some(expiry),
            child: Some(child),
        });
    }
    let current = plans.current().ok()?;
    (current.id == plan.id && current.revision == plan.revision && current.tenant == plan.tenant)
        .then_some(rows)
}

fn visible(line: &Line, sampled: Instant, now: Instant, wall: Timestamp) -> bool {
    now.checked_duration_since(sampled).is_some_and(|age| age < 2 * JOBS_REFRESH_INTERVAL)
        && line.expires_ms.is_none_or(|expires|
            u64::try_from(wall.as_millisecond()).is_ok_and(|at| at < expires))
}

pub(in crate::app) fn lines(app: &ChatApp) -> impl Iterator<Item = &str> {
    let samples = &app.monitoring.jobs_ui.plan_jobs;
    let owner = source(app).filter(|r| samples.owner.ptr_eq(&Arc::downgrade(r)));
    let now = Instant::now();
    let wall = Timestamp::now();
    samples.rows.iter().filter(move |line| owner.is_some_and(|runtime|
        samples.sampled.is_some_and(|at| visible(line, at, now, wall))
            && line.child.as_ref().is_none_or(|child| runtime.assigned_child_live(child))))
        .map(|line| line.text.as_str())
}

pub(super) fn refresh(app: &mut ChatApp) -> bool {
    let runtime = source(app).cloned();
    let samples = &mut app.monitoring.jobs_ui.plan_jobs;
    let mut changed = false;
    if !runtime.as_ref().is_some_and(|r| samples.owner.ptr_eq(&Arc::downgrade(r))) {
        changed = !samples.rows.is_empty();
        *samples = Samples::default();
    }
    let Some(runtime) = runtime else { return changed };
    let now = Instant::now();
    if let Some(read) = &mut samples.read {
        match read.try_recv() {
            Ok(rows) => {
                changed |= samples.rows != rows;
                samples.rows = rows;
                samples.sampled = samples.requested;
                samples.read = None;
            }
            Err(oneshot::error::TryRecvError::Closed) => {
                changed |= !samples.rows.is_empty();
                samples.rows.clear();
                samples.read = None;
            }
            Err(oneshot::error::TryRecvError::Empty) => {}
        }
    }
    let before = samples.rows.len();
    let wall = Timestamp::now();
    let sampled = samples.sampled;
    samples.rows.retain(|line| sampled.is_some_and(|at| visible(line, at, now, wall))
        && line.child.as_ref().is_none_or(|child| runtime.assigned_child_live(child)));
    changed |= before != samples.rows.len();
    if samples.read.is_none() && samples.requested.is_none_or(|at| at.elapsed() >= JOBS_REFRESH_INTERVAL)
        && let Ok(handle) = tokio::runtime::Handle::try_current()
    {
        let (send, receive) = oneshot::channel();
        samples.owner = Arc::downgrade(&runtime);
        samples.requested = Some(now);
        samples.read = Some(receive);
        handle.spawn_blocking(move || {
            let _ = send.send(snapshot(&runtime).unwrap_or_default());
        });
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_sample_never_outlives_the_claim_or_read_window() {
        let now = Instant::now();
        let mut row = Line { text: "lease".into(), expires_ms: Some(1), child: None };
        let wall = Timestamp::UNIX_EPOCH;
        assert!(visible(&row, now, now, wall));
        row.expires_ms = Some(0);
        assert!(!visible(&row, now, now, wall));
        row.expires_ms = None;
        assert!(!visible(&row, now, now + 2 * JOBS_REFRESH_INTERVAL, wall));
    }
}
