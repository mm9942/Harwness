//! Optional, one-shot mounting point for a host with a measured Python backend.
//! The dispatcher cannot reconstruct a payload, principal or grant from disk.
use super::{WorkerServices, reviewed::{directory, ledger, local}};
use harw_job_runtime::{StoredJob, JobState, coordinator::CoordinatorConfig, job::ReviewRoute};
use harw_job_store::FsJobRecordStore;
use harw_session_store::JobStore;
use harw_tool_python::supervised::{self, Owner, Payload, Reject, Stage};
use harw_types::cancel::{CancelReason, CancelToken};
use std::{future::Future, pin::Pin, sync::{Arc, Mutex}};
use tokio::sync::{oneshot, watch};

type Dispatch = Box<dyn FnOnce(WorkerServices, watch::Receiver<bool>)
    -> Pin<Box<dyn Future<Output = ()> + Send>> + Send>;

pub(crate) struct Registration {
    store: Arc<JobStore>,
    pub(super) expected: StoredJob,
    dispatch: Dispatch,
}

struct Stop(CancelToken);
impl Drop for Stop {
    fn drop(&mut self) { self.0.cancel(CancelReason::Shutdown); }
}

impl Registration {
    /// The caller retains the staging receiver. No success bit supplied by
    /// that caller can move the job, approve publication or complete a goal.
    pub(crate) fn for_owner<O: Owner>(
        store: Arc<JobStore>, jobs: FsJobRecordStore, expected: StoredJob,
        config: CoordinatorConfig, payload: Payload, owner: Arc<O>,
        reply: oneshot::Sender<Result<Stage, Reject>>, issuer: harw_session_host::PatchIssuer,
    ) -> Result<Self, Reject> {
        if expected.job.kind.review_route() != ReviewRoute::PythonReviewed
            || expected.job.state != JobState::Ready || &expected.job.id != payload.job()
            || expected.job.budget != payload.budget() || expected.scope != config.scope
            || jobs.load(payload.job()).ok().as_ref() != Some(&expected)
        {
            return Err(Reject::Mismatch);
        }
        let identity = ledger(&store, &jobs).ok_or(Reject::Isolation)?;
        let row = expected.clone();
        let dispatch: Dispatch = Box::new(move |services, mut shutdown| Box::pin(async move {
            let Some(root) = services.context.runtime_root.as_ref() else { return };
            let Some(knowledge) = services.context.knowledge.as_ref() else { return };
            let Ok(sessions) = crate::runtime_entry::profile_sessions_root(&root.home) else { return };
            if !payload.matches_roots(knowledge.root(), &sessions.join("approvals"))
                || !local(&services.store, &services.context, &row)
                || ledger(&services.store, &jobs) != Some(identity)
                || root.cwd.canonicalize().ok().as_ref() != Some(&config.workspace_root)
                || reply.is_closed()
            {
                let _ = reply.send(Err(Reject::Mismatch));
                return;
            }
            let stop = Stop(CancelToken::new());
            let token = stop.0.clone();
            let checked = row.clone();
            let workspace = config.workspace_root.clone();
            let live = shutdown.clone();
            let visit = issuer.clone();
            let active = Arc::new(move || {
                issuer.current() && !token.is_cancelled() && !*live.borrow() && live.has_changed().is_ok()
                    && directory(&services.store) == Some(identity)
                    && local(&services.store, &services.context, &checked)
                    && services.context.runtime_root.as_ref().is_some_and(|root|
                        root.cwd.canonicalize().ok().as_ref() == Some(&workspace)
                        && crate::runtime_entry::profile_sessions_root(&root.home).ok().as_ref() == Some(&sessions))
            });
            if !active() { let _ = reply.send(Err(Reject::Cancelled)); return; }
            let mut reply = reply;
            let run = supervised::start(jobs, config, row, payload, Some(owner), active).await;
            let result = match run {
                Err(reason) => Err(reason),
                Ok(run) => {
                    // A dropped wait requests coordinator cancellation. It is
                    // never evidence of a stop or a completed attempt.
                    tokio::select! {
                        biased;
                        _ = shutdown.changed() => Err(Reject::Cancelled),
                        _ = reply.closed() => Err(Reject::Cancelled),
                        _ = async {
                            while visit.current() {
                                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                            }
                        } => Err(Reject::Cancelled),
                        observed = run.wait() => observed,
                    }
                }
            };
            let _ = reply.send(result);
        }));
        Ok(Self { store, expected, dispatch })
    }
}

#[derive(Clone)]
pub(super) struct Slot {
    pending: Arc<Mutex<Option<Registration>>>,
    shutdown: watch::Receiver<bool>,
}

impl Slot {
    pub(super) fn mounted(
        pending: Arc<Mutex<Option<Registration>>>, shutdown: watch::Receiver<bool>,
    ) -> Self {
        Self { pending, shutdown }
    }

    fn take(&self, store: &Arc<JobStore>, row: &StoredJob) -> Option<Registration> {
        if row.job.kind.review_route() != ReviewRoute::PythonReviewed
            || row.job.state != JobState::Ready || *self.shutdown.borrow()
            || self.shutdown.has_changed().is_err()
        {
            return None;
        }
        let mut pending = self.pending.lock().ok()?;
        let offered = pending.as_ref()?;
        if !Arc::ptr_eq(&offered.store, store) || offered.expected.job.id != row.job.id {
            return None;
        }
        let taken = pending.take();
        // An invalidated callback may drop a host resource that re-enters
        // the registry. Never run its destructor under the slot lock.
        drop(pending);
        taken.filter(|offer| offer.expected == *row)
    }

    pub(super) async fn dispatch(&self, services: &WorkerServices, row: StoredJob) {
        if let Some(offer) = self.take(&services.store, &row) {
            (offer.dispatch)(services.clone(), self.shutdown.clone()).await;
        }
    }
}
