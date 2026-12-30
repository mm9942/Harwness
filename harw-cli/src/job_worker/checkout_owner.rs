//! Bridge from the *live* approving connection to one blocked WorkDriver job.
//! The caller may nominate a staged edition. Only the worker recovers its
//! contents under the renewed job lock. No tool or RPC can supply a writer.
use super::checkout::{Patch, ReviewContext};
use harw_job_runtime::{JobState, StoredJob};
use harw_session_host::{HostConnection, PatchIssuer};
use harw_session_store::{JobStore, approval::HostedJobReview};
use harw_tools::ToolExecutionContext;
use harw_types::{ContentDigest, ItemId, Principal, PrincipalKind, ToolCallId, WorkId};
use jiff::Timestamp;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use tokio::sync::watch;

/// A local application can retain the weak handle and use it after startup.
/// No host decision is requested from a listener or from the CLI arguments.
pub type PatchReviewBootstrap = Box<dyn FnOnce(PatchReviews) -> Result<(), String> + Send>;

/// An inbox for a single outstanding proposal. Losing the worker invalidates it.
#[derive(Clone)]
pub struct PatchReviews(Weak<Review>);

pub(crate) struct Review {
    store: Arc<JobStore>,
    home: PathBuf,
    cwd: PathBuf,
    approvals: PathBuf,
    shutdown: OnceLock<watch::Receiver<bool>>,
    pending: Mutex<Option<Pending>>,
}

/// Correlates the issued request with the original authenticated connection.
/// It cannot be deserialized, used as an approval, or moved to another host.
pub struct PatchTicket {
    owner: Weak<Review>,
    issuer: PatchIssuer,
    context: ToolExecutionContext,
    request: ItemId,
    call: ToolCallId,
    issued: Arc<OnceLock<ContentDigest>>,
}

impl PatchTicket {
    pub fn request(&self) -> &ItemId { &self.request }

    pub(crate) fn approvals_root(&self) -> &Path { self.issuer.approvals_root() }

    pub(crate) fn approved(&self, review: &HostedJobReview<'_>) -> bool {
        let Some(owner) = self.owner.upgrade() else { return false };
        let Some(digest) = self.issued.get() else { return false };
        review.request == &self.request && review.call == &self.call
            && self.context.session_id() == review.session
            && self.context.cancel().is_some_and(|stop| !stop.is_cancelled())
            && self.context.lifetime_guard().is_some()
            && self.approvals_root() == owner.approvals
            && owner.running()
            && serde_json::to_vec(review.payload).is_ok_and(|bytes| ContentDigest::of(&bytes) == *digest)
            && self.issuer.approved_patch(review)
    }
}

struct Pending {
    issued: Arc<OnceLock<ContentDigest>>,
    issuer: PatchIssuer,
    actor: Principal,
    context: ToolExecutionContext,
    call: ToolCallId,
    request: ItemId,
    proposed: StoredJob,
    launch: ContentDigest,
    checkpoint: ContentDigest,
    receipt: ContentDigest,
    policy: ContentDigest,
    grant_revision: u64,
}

const CHANGED: &str = "Patch review unavailable or superseded";

/// Read only trusted home/profile layers. Configuration failure must not
/// switch the request to a fallback session directory or create a store.
fn approvals(home: &Path, jobs: &JobStore) -> Option<PathBuf> {
    let dir = harw_home::profile_dir(home, &harw_home::active_profile_name(home)).ok()?;
    if jobs.root() != dir.join("jobs") { return None; }
    let config = harw_config::discover_config(&[home.to_owned(), dir.clone()]).ok()?;
    config.validate().ok()?;
    let path = config.harness.session.store_dir.trim();
    if path.is_empty() { return None; }
    let root = dir.join(path);
    if !root.is_absolute() || root.canonicalize().ok()? != root { return None; }
    Some(root.join("approvals"))
}

pub(crate) fn bind(
    store: Arc<JobStore>, home: &Path, cwd: &Path, attach: PatchReviewBootstrap,
) -> Result<Arc<Review>, String> {
    let approvals = approvals(home, &store).ok_or(CHANGED)?;
    if !cwd.is_absolute() || cwd.canonicalize().ok().as_deref() != Some(cwd) {
        return Err(CHANGED.into());
    }
    let owner = Arc::new(Review {
        store, home: home.to_owned(), cwd: cwd.to_owned(), approvals,
        shutdown: OnceLock::new(), pending: Mutex::new(None),
    });
    attach(PatchReviews(Arc::downgrade(&owner)))?;
    Ok(owner)
}

impl Review {
    pub(super) fn start(&self, store: &Arc<JobStore>, shutdown: watch::Receiver<bool>) -> bool {
        Arc::ptr_eq(&self.store, store) && self.shutdown.set(shutdown).is_ok()
    }

    pub(super) fn targets(&self, work: &WorkId) -> bool {
        self.pending.lock().is_ok_and(|slot|
            slot.as_ref().is_some_and(|p| &p.proposed.job.id == work))
    }

    fn running(&self) -> bool {
        self.shutdown.get().is_some_and(|stop| !*stop.borrow() && stop.has_changed().is_ok())
            && approvals(&self.home, &self.store).as_ref() == Some(&self.approvals)
    }

    fn live(&self, p: &Pending) -> bool {
        let sandbox = p.context.sandbox().workspace();
        self.running() && p.issuer.current() && p.issuer.approvals_root() == self.approvals
            && p.issuer.session() == p.context.session_id() && p.issuer.turn() == p.context.turn_id()
            && p.issuer.tenant() == p.proposed.scope.tenant()
            && p.issuer.actor() == p.proposed.scope.submitter()
            && p.issuer.reviewer().kind() == PrincipalKind::Human
            && p.actor.kind() == PrincipalKind::Model && p.actor.approval_actor().is_none()
            && p.actor.id() != p.issuer.reviewer().id() && super::is_scope_identifier(p.actor.id())
            && sandbox.tenant() == p.proposed.scope.tenant()
            && sandbox.workspace() == p.proposed.scope.workspace()
            && sandbox.canonical_root() == self.cwd && p.grant_revision != 0
            && p.context.lifetime_guard().is_some() && p.context.assigned_read().is_none()
            && p.context.cancel().is_some_and(|stop| !stop.is_cancelled())
    }
}

impl PatchReviews {
    /// Register before releasing the blocked WorkDriver pause. The pause
    /// release itself cannot answer the independent patch question. The
    /// returned id is a correlation key, never an execution grant.
    #[allow(clippy::too_many_arguments)]
    pub fn register(
        &self, connection: &HostConnection, context: &ToolExecutionContext,
        actor: &Principal, call: &ToolCallId, work: &WorkId, receipt: ContentDigest,
        policy: ContentDigest, grant_revision: u64,
    ) -> Result<PatchTicket, String> {
        let owner = self.0.upgrade().ok_or(CHANGED)?;
        let issuer = connection.patch_issuer(context.session_id()).map_err(|_| CHANGED)?;
        let store = &owner.store;
        let row = store.get(work).map_err(|_| CHANGED)?;
        if row.job.id != *work || row.job.state != JobState::Blocked
            || !harw_ops::work_driver::is_work_driver_job(&row) || row.lease.is_some()
            || row.cancellation.is_some() || row.lease_epoch == 0
            || row.scope.submitter() != issuer.actor() || row.scope.tenant() != issuer.tenant()
            || row.lease_epoch.checked_add(2).is_none() || row.revision.checked_add(2).is_none()
        { return Err(CHANGED.into()); }
        let launch = store.work_driver_launch_digest(work).map_err(|_| CHANGED)?.ok_or(CHANGED)?;
        let bytes = store.read_work_driver_state(work).map_err(|_| CHANGED)?.ok_or(CHANGED)?;
        let checkpoint = ContentDigest::of(&bytes);
        if let Some(pause) = store.work_driver_pause(&row).map_err(|_| CHANGED)? {
            if !pause.in_workspace(&owner.cwd) || pause.checkpoint != bytes {
                return Err(CHANGED.into());
            }
        }
        let request = ItemId::new();
        let ticket = PatchTicket {
            owner: self.0.clone(), issuer: issuer.clone(), context: context.clone(),
            request: request.clone(),
            call: call.clone(), issued: Arc::new(OnceLock::new()),
        };
        let pending = Pending {
            issued: Arc::clone(&ticket.issued), issuer, actor: actor.clone(), context: context.clone(), call: call.clone(),
            request: request.clone(), proposed: row, launch, checkpoint, receipt, policy, grant_revision,
        };
        if !owner.live(&pending) || store.get(work).ok().as_ref() != Some(&pending.proposed) {
            return Err(CHANGED.into());
        }
        let mut slot = owner.pending.lock().map_err(|_| CHANGED)?;
        if slot.is_some() { return Err("A patch review is already pending".into()); }
        *slot = Some(pending);
        Ok(ticket)
    }

    /// Withdraw only a nomination which has not yet reached the worker.
    pub fn withdraw(&self, request: &ItemId) -> bool {
        let Some(owner) = self.0.upgrade() else { return false };
        let Ok(mut slot) = owner.pending.lock() else { return false };
        if slot.as_ref().is_none_or(|p| &p.request != request) { return false; }
        let removed = slot.take();
        drop(slot);
        removed.is_some()
    }
}

fn next_review(blocked: u64, release: u64, held: u64, publication: u64) -> bool {
    blocked > 0 && release == blocked && blocked.checked_add(1) == Some(held)
        && held.checked_add(1) == Some(publication)
}

/// Called only by private-edition recovery while holding the current lease.
/// Do not wait for an operator under the ledger lock. An ambiguous issue is
/// reconciled by request id and never treated as approval.
pub(crate) fn offer(review: &Review, patch: &Patch<'_>, store: &Arc<JobStore>) -> Result<String, String> {
    let row = patch.row();
    if !Arc::ptr_eq(&review.store, store) || review.cwd != patch.root() {
        return Err(CHANGED.into());
    }
    let p = {
        let mut slot = review.pending.lock().map_err(|_| CHANGED)?;
        if !slot.as_ref().is_some_and(|p| p.proposed.job.id == row.job.id) {
            return Err(CHANGED.into());
        }
        slot.take().ok_or(CHANGED)?
    };
    let work = &row.job.id;
    let release = store.get_approval(work).map_err(|_| CHANGED)?.ok_or(CHANGED)?;
    let checkpoint = store.read_work_driver_state(work).map_err(|_| CHANGED)?.ok_or(CHANGED)?;
    let before = &p.proposed;
    if !review.live(&p) || row.job.state != JobState::Running || patch.receipt() != p.receipt
        || row.scope != before.scope || row.input != before.input || row.job.kind != before.job.kind
        || row.job.created_at != before.job.created_at || row.submitted_at != before.submitted_at
        || row.job.budget != before.job.budget || row.job.retry != before.job.retry
        || release.work_id != *work || &release.approved_by != p.issuer.actor()
        || before.revision.checked_add(1) != Some(release.revision) || release.revision >= row.revision
        || release.approved_at < before.job.updated_at
        || !next_review(before.lease_epoch, release.unblocked_lease_epoch.ok_or(CHANGED)?,
            row.lease_epoch, patch.publication_epoch()?)
        || patch.source_epoch() > before.lease_epoch || ContentDigest::of(&checkpoint) != p.checkpoint
        || store.work_driver_launch_digest(work).map_err(|_| CHANGED)? != Some(p.launch)
        || store.get(work).ok().as_ref() != Some(row)
    { return Err(CHANGED.into()); }
    let context = ReviewContext {
        grant_revision: p.grant_revision, policy: p.policy, context: &p.context,
        call: &p.call, request: &p.request, actor: &p.actor, reviewer: p.issuer.reviewer(),
    };
    let wire = patch.review_request(&context, Timestamp::now())?;
    let payload = serde_json::to_value(&wire).map_err(|_| CHANGED)?;
    let proof = HostedJobReview {
        session: p.context.session_id(), call: &p.call, request: &p.request, payload: &payload,
        scope: &row.scope, actor: &p.actor, reviewer: p.issuer.actor(),
        reviewer_principal: p.issuer.reviewer(),
    };
    if !review.live(&p) || row.lease.as_ref().is_none_or(|l| l.is_expired(Timestamp::now())) {
        return Err(CHANGED.into());
    }
    let digest = ContentDigest::of(&serde_json::to_vec(&payload).map_err(|_| CHANGED)?);
    p.issuer.issue_patch(&wire, &proof).map_err(|_| "Patch request not confirmed. Inspect the original request.")?;
    if !review.live(&p) || row.lease.as_ref().is_none_or(|l| l.is_expired(Timestamp::now())) {
        return Err(CHANGED.into());
    }
    p.issued.set(digest).map_err(|_| CHANGED)?;
    Ok(format!("Patch request {} issued. No checkout change. A separate approved publication requires the exact next lease.",
        p.request.as_str()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_two_adjacent_resumes_can_review_then_publish() {
        assert!(next_review(4, 4, 5, 6));
        for wrong in [(0, 0, 1, 2), (4, 3, 5, 6), (4, 4, 4, 5), (4, 4, 6, 7),
            (4, 4, 5, 5), (4, 4, 5, 7), (u64::MAX - 1, u64::MAX - 1, u64::MAX, 0)] {
            assert!(!next_review(wrong.0, wrong.1, wrong.2, wrong.3));
        }
    }

    #[test]
    fn detached_patch_inbox_cannot_withdraw_or_revive_a_request() {
        let inbox = PatchReviews(Weak::new());
        assert!(!inbox.withdraw(&ItemId::new()));
    }
}
