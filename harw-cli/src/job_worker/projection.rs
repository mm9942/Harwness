//! A single hosted frontend projection on the existing durable worker.
//! The service may carry a one-use offer from an authenticated local host.
//! No host, route, interpreter, reviewer or credentials come from the row.

use super::{WorkerServices, reviewed::{directory, ledger, local}};
use harw_core::ExecutionControl;
use harw_job_runtime::{JobState, RunnerId, StoredJob, job::ReviewRoute};
use harw_job_store::{Conflict, StoreError};
#[cfg(test)]
use harw_job_store::FsJobRecordStore;
use harw_session_store::JobStore;
use harw_tool_frontend::{
    Diagnostic,
    compiler_owner::renderer::{
        Recovery, accepts_job_kind,
        worker::{self, Assignment, Outcome},
    },
};
use harw_types::cancel::{CancelReason, CancelToken};
use jiff::{SignedDuration, Timestamp};
use std::sync::{Arc, Mutex};
use tokio::sync::watch;

/// The callback holds the host's scope guard, supplies the assignment once
/// and receives the worker's result directly for reconciliation.
pub type Consume<'a> =
    Box<dyn for<'ctx> FnOnce(Assignment<'ctx>) -> Result<Outcome, Diagnostic> + 'a>;

/// Created by the local supervisor with the already selected ledger, Ready
/// snapshot and lease terms.
/// A callback cannot report success to the poller by returning its own result.
pub(crate) struct Registration {
    pub(crate) store: Arc<JobStore>,
    pub(crate) expected: StoredJob,
    pub(crate) runner: RunnerId,
    pub(crate) lease_ttl: SignedDuration,
    pub(crate) offer: Box<dyn for<'a> FnOnce(Consume<'a>) + Send>,
}

#[derive(Clone)]
pub(super) struct Slot {
    pending: Arc<Mutex<Option<Registration>>>,
    shutdown: watch::Receiver<bool>,
}

impl Slot {
    #[cfg(test)]
    pub(super) fn new(host: Registration, shutdown: watch::Receiver<bool>) -> Self {
        Self::mounted(Arc::new(Mutex::new(Some(host))), shutdown)
    }

    pub(super) fn mounted(
        pending: Arc<Mutex<Option<Registration>>>, shutdown: watch::Receiver<bool>,
    ) -> Self {
        Self { pending, shutdown }
    }

    fn take(&self, store: &Arc<JobStore>, row: &StoredJob) -> Option<Registration> {
        if row.job.kind.review_route() != ReviewRoute::FrontendProjection
            || !accepts_job_kind(&row.job.kind) || row.job.state != JobState::Ready
            || row.not_before > Timestamp::now() || *self.shutdown.borrow()
            || self.shutdown.has_changed().is_err()
        {
            return None;
        }
        let mut pending = self.pending.lock().ok()?;
        let host = pending.as_ref()?;
        if !Arc::ptr_eq(&host.store, store) || host.expected.job.id != row.job.id {
            return None;
        }
        // A changed revision invalidates this exact offer. Never rematch it on
        // a future poll, including after an uncertain claim or peer exchange.
        let taken = pending.take();
        // An invalidated callback may drop a host resource that re-enters
        // the registry. Never run its destructor under the slot lock.
        drop(pending);
        taken.filter(|host| host.expected == *row)
    }

    pub(super) async fn dispatch(&self, services: &WorkerServices, row: StoredJob) -> bool {
        let Some(host) = self.take(&services.store, &row) else { return false };
        let mut shutdown = self.shutdown.clone();
        let stop = Stop::default();
        let worker = stop.0.clone();
        let services = services.clone();
        let mut task = tokio::task::spawn_blocking(move || {
            let mut committed = false;
            let attempt = Attempt {
                services: &services,
                expected: host.expected,
                runner: host.runner,
                ttl: host.lease_ttl,
                stop: worker,
                committed: &mut committed,
            };
            (host.offer)(Box::new(move |assignment| attempt.consume(assignment)));
            committed
        });
        tokio::select! {
            result = &mut task => result.unwrap_or(false),
            _ = shutdown.changed() => {
                drop(stop);
                task.await.unwrap_or(false)
            }
        }
    }
}

// A detached blocking task must not retain permission to start after the
// poller is dropped. Cancel only the child exchange, never its parent turn.
#[derive(Default)]
enum State {
    #[default]
    Pending,
    Live(CancelToken),
    Stopped,
}

#[derive(Default)]
struct Stop(Arc<Mutex<State>>);

impl Drop for Stop {
    fn drop(&mut self) {
        if let Ok(mut state) = self.0.lock()
            && let State::Live(token) = std::mem::replace(&mut *state, State::Stopped)
        {
            token.cancel(CancelReason::Shutdown);
        }
    }
}

struct Control {
    cancel: CancelToken,
    done: watch::Receiver<bool>,
}

impl ExecutionControl for Control {
    fn request_graceful_cancel(&self) { self.cancel.cancel(CancelReason::User); }
    fn force_abort(&self) { self.cancel.cancel(CancelReason::Shutdown); }
    fn completion(&self) -> watch::Receiver<bool> { self.done.clone() }
}

struct Attempt<'a> {
    services: &'a WorkerServices,
    expected: StoredJob,
    runner: RunnerId,
    ttl: SignedDuration,
    stop: Arc<Mutex<State>>,
    committed: &'a mut bool,
}

impl Attempt<'_> {
    /// This boundary is synchronous: neither the borrowed assignment nor
    /// the authenticated host's guard escapes to a detached future.
    fn consume(self, assignment: Assignment<'_>) -> Result<Outcome, Diagnostic> {
        let Assignment { context, job, plan, review, verify } = assignment;
        let unavailable = Diagnostic::Unavailable;
        let services = self.services;
        let store = &services.store;
        let runtime = &services.context;
        let root = runtime.runtime_root.as_ref().ok_or(unavailable)?;
        let sessions = crate::runtime_entry::profile_sessions_root(&root.home)
            .map_err(|_| unavailable)?;
        let workspace = context.ctx.sandbox().workspace();
        let row = &self.expected;
        if !local(store, runtime, row) || !accepts_job_kind(&row.job.kind)
            || context.route.work != row.job.id || context.route.scope != row.scope
            || context.reviewer != row.scope.submitter()
            || context.approvals.root() != sessions.join("approvals")
            || context.ctx.lifetime_guard().is_none()
            || workspace.tenant() != row.scope.tenant()
            || workspace.workspace() != row.scope.workspace()
            || root.cwd.canonicalize().ok().as_deref() != Some(workspace.canonical_root())
            || runtime.knowledge.as_deref().is_none_or(|k| !std::ptr::eq(k, context.knowledge))
            || store.get(&row.job.id).as_ref().ok() != Some(row)
        {
            return Err(unavailable);
        }
        let identity = ledger(store, context.jobs).ok_or(unavailable)?;
        let cancel = context.ctx.cancel().ok_or(unavailable)?.child();
        {
            let mut state = self.stop.lock().map_err(|_| unavailable)?;
            if !matches!(*state, State::Pending) || cancel.is_cancelled() {
                return Err(unavailable);
            }
            *state = State::Live(cancel.clone());
        }
        let tool = context.ctx.clone().with_cancel(cancel.clone());
        let context = harw_tool_frontend::compiler_owner::renderer::Context {
            // The profile worker owns wall time for approval and lease expiry.
            // A supplied owner clock cannot revive an expired decision.
            ctx: &tool, clock: &harw_types::SystemClock, ..context
        };
        let jobs = Arc::clone(store);
        let scope = Arc::clone(runtime);
        let gate = cancel.clone();
        let home = root.home.clone();
        let bound_sessions = sessions.clone();
        let review = Box::new(move |locked: &StoredJob| {
            review(locked)?;
            if gate.is_cancelled() || !local(&jobs, &scope, locked)
                || directory(&jobs) != Some(identity)
                || crate::runtime_entry::profile_sessions_root(&home).ok().as_ref() != Some(&bound_sessions)
            {
                return Err(StoreError::Conflict {
                    id: locked.job.id.as_str().to_owned(),
                    conflict: Conflict::Rejected { detail: "projection scope changed".to_owned() },
                });
            }
            Ok(())
        });
        let live = || local(store, runtime, row) && ledger(store, context.jobs) == Some(identity)
            && crate::runtime_entry::profile_sessions_root(&root.home).ok().as_ref() == Some(&sessions)
            && !cancel.is_cancelled();
        let verify = Box::new(|manifest: &[u8], deadline| {
            if !live() { return Err(unavailable); }
            let peer = verify(manifest, deadline)?;
            if !live() { return Err(unavailable); }
            Ok(peer)
        });
        let assignment = Assignment { context, job, plan, review, verify };
        let mut claimed = worker::claim_one(Some(assignment), row.clone(), &self.runner, self.ttl)?;
        let (done, completion) = watch::channel(false);
        let control = Arc::new(Control { cancel: cancel.clone(), done: completion });
        let _registration = services.executions.register_guarded(claimed.token().clone(), control)
            .map_err(|_| Diagnostic::Reconcile)?;
        let outcome = if live() {
            // A failed exchange can coexist with a durable commit. Read at
            // most once, without re-running the producer or replaying bytes.
            claimed.consume().or_else(|_| match live().then(|| claimed.recover()) {
                Some(Ok(Recovery::Committed(digest))) => Ok(Outcome::AlreadyCommitted(digest)),
                Some(Ok(Recovery::Cancelled)) => Ok(Outcome::Cancelled),
                _ => Err(Diagnostic::Reconcile),
            })
        } else {
            Err(Diagnostic::Reconcile)
        };
        done.send_replace(true);
        *self.committed = matches!(&outcome, Ok(Outcome::Delivered { .. } | Outcome::AlreadyCommitted(_)));
        outcome
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{TestResult, ctx};

    #[cfg(unix)]
    #[test]
    fn projection_rejects_replaced_ledger_at_the_same_path() -> TestResult {
        let root = tempfile::tempdir().map_err(ctx("profile"))?;
        let store = JobStore::new(&root.path().canonicalize().map_err(ctx("root"))?);
        let supplied = FsJobRecordStore::create_ambient(store.root()).map_err(ctx("original"))?;
        assert!(ledger(&store, &supplied).is_some());
        std::fs::rename(store.root(), root.path().join("old")).map_err(ctx("replace"))?;
        let _other = FsJobRecordStore::create_ambient(store.root()).map_err(ctx("other"))?;
        assert!(ledger(&store, &supplied).is_none());
        Ok(())
    }

    #[test]
    fn dropped_poller_cancels_only_its_projection() {
        let parent = CancelToken::new();
        let child = parent.child();
        let stop = Stop(Arc::new(Mutex::new(State::Live(child.clone()))));
        drop(stop);
        assert!(child.is_cancelled());
        assert!(!parent.is_cancelled());
    }
}
