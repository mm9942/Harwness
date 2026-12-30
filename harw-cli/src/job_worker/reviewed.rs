//! Profile and filesystem identity shared by both reviewed job routes.
mod admission;
use super::{JobWorkerContext, is_scope_identifier, part_refusal, profile};
#[cfg(feature = "frontend-projection-worker")]
pub use super::projection::Consume;
use harw_job_runtime::StoredJob;
use harw_job_store::FsJobRecordStore;
use harw_session_host::{HostConnection, PatchIssuer};
use harw_session_store::JobStore;
use harw_types::{ApprovalActor, PermissionTier, Principal, PrincipalKind};
use harw_knowledge::KnowledgeStore;
use harw_job_runtime::{JobState, job::ReviewRoute};
use jiff::{SignedDuration, Timestamp};
use std::sync::{Arc, Mutex, Weak};
use tokio::sync::watch;

/// A trusted in-process host receives the service's own store handles once.
/// No command-line option, environment variable or RPC supplies this callback.
pub type OwnerBootstrap = Box<
    dyn FnOnce(Arc<JobStore>, Arc<KnowledgeStore>) -> Result<ReviewedOwners, String> + Send
>;

/// The worker holds the sole strong reference. No service-global registry,
/// implicit part inheritance, arbitrary work queue or credential recovery.
pub struct ReviewedOwners(Arc<Bound>);

/// Retained by the trusted host. Offers become invalid on service shutdown.
/// The bearer can offer an existing approved turn but cannot claim a job.
#[derive(Clone)]
pub struct ReviewedOffers(Weak<Bound>);

struct Bound {
    store: Arc<JobStore>,
    knowledge: Arc<KnowledgeStore>,
    ledger: (u64, u64),
    #[cfg(feature = "reviewed-python-worker")]
    python: Arc<Mutex<Option<super::python::Registration>>>,
    #[cfg(feature = "frontend-projection-worker")]
    projection: Arc<Mutex<Option<super::projection::Registration>>>,
}

impl ReviewedOwners {
    /// Bind one service and give its local domain owners a revocable handle.
    /// Fails if the existing ledger cannot be pinned or roots disagree.
    pub fn bind(store: Arc<JobStore>, knowledge: Arc<KnowledgeStore>)
        -> Result<(Self, ReviewedOffers), String>
    {
        let ledger = directory(&store).ok_or("reviewed worker requires an existing owned ledger")?;
        if !store.root().parent().is_some_and(|p| harw_home::knowledge_dir(p) == knowledge.root()) {
            return Err("reviewed worker requires a single profile".into());
        }
        let bound = Arc::new(Bound {
            store, knowledge, ledger,
            #[cfg(feature = "reviewed-python-worker")]
            python: Arc::default(),
            #[cfg(feature = "frontend-projection-worker")]
            projection: Arc::default(),
        });
        let offers = ReviewedOffers(Arc::downgrade(&bound));
        Ok((Self(bound), offers))
    }

    pub(crate) fn matches_profile(
        &self, store: &Arc<JobStore>, knowledge: &Arc<KnowledgeStore>,
    ) -> bool {
        Arc::ptr_eq(&self.0.store, store)
            && Arc::ptr_eq(&self.0.knowledge, knowledge)
            && directory(store) == Some(self.0.ledger)
    }

    pub(super) fn bound_to(&self, services: &super::WorkerServices) -> bool {
        services.context.knowledge.as_ref().is_some_and(|knowledge|
            self.matches_profile(&services.store, knowledge))
    }

    #[cfg(feature = "reviewed-python-worker")]
    pub(super) fn python_slot(&self, shutdown: watch::Receiver<bool>) -> super::python::Slot {
        super::python::Slot::mounted(Arc::clone(&self.0.python), shutdown)
    }

    #[cfg(feature = "frontend-projection-worker")]
    pub(super) fn projection_slot(&self, shutdown: watch::Receiver<bool>) -> super::projection::Slot {
        super::projection::Slot::mounted(Arc::clone(&self.0.projection), shutdown)
    }
}

fn eligible(row: &StoredJob, reviewer: &Principal, route: ReviewRoute, now: Timestamp) -> bool {
    reviewer.kind() == PrincipalKind::Human && reviewer.tier() >= PermissionTier::Operator
        && (reviewer.approval_actor().as_ref() == Some(row.scope.submitter())
            || (reviewer.surface() == harw_types::IngressSurface::Gateway
                && reviewer.tier() == PermissionTier::Owner)
            || (reviewer.surface() == harw_types::IngressSurface::Tui
                && reviewer.id().strip_prefix("uid:").is_some_and(|s|
                    s.parse::<u32>().is_ok_and(|uid| uid.to_string() == s))))
        && matches!(row.scope.submitter(), ApprovalActor::Operator { id }
            if is_scope_identifier(id) && id == reviewer.id())
        && row.job.kind.review_route() == route && row.job.state == JobState::Ready
        && row.job.retry.max_attempts == 1 && row.job.attempts == 0
        && row.job.usage == Default::default() && row.lease_epoch == 0 && row.lease.is_none()
        && row.completion.is_none() && row.cancellation.is_none()
        && row.job.budget.max_tokens == Some(0) && row.job.budget.max_tool_calls == Some(0)
        && row.job.budget.max_wall.is_some_and(|wall| wall > SignedDuration::ZERO)
        && row.submitted_at <= now && row.not_before <= now
}

fn insert<T>(slot: &Mutex<Option<T>>, registration: T) -> bool {
    let Ok(mut pending) = slot.lock() else { return false };
    if pending.is_some() { return false; }
    *pending = Some(registration);
    true
}

fn withdraw_matching<T>(slot: &Mutex<Option<T>>, matches: impl FnOnce(&T) -> bool) -> bool {
    let Ok(mut pending) = slot.lock() else { return false };
    if !pending.as_ref().is_some_and(matches) { return false; }
    let removed = pending.take();
    drop(pending);
    // Drop host-owned callbacks and reply senders outside the registry lock.
    removed.is_some()
}

// An authenticated connection is necessary but never sufficient. Join its
// negotiated live visit to this exact execution turn and approval ledger.
// The domain then checks the saved human decision over its own wire payload.
fn same_turn(
    issuer: &PatchIssuer, scope: &harw_job_runtime::JobScope, reviewer: &Principal,
    session: &harw_types::SessionId, turn: &harw_types::TurnId, approvals: &std::path::Path,
) -> bool {
    issuer.current() && issuer.session() == session && issuer.turn() == turn
        && issuer.tenant() == scope.tenant() && issuer.actor() == scope.submitter()
        && issuer.reviewer() == reviewer && issuer.approvals_root() == approvals
        && matches!(issuer.actor(), ApprovalActor::Operator { id }
            if is_scope_identifier(id) && id == reviewer.id())
}

impl ReviewedOffers {
    /// Retract only an unclaimed offer for this exact old snapshot. This lets
    /// the host release a slot even after a durable cancellation or deletion.
    /// Once the worker takes it, cancellation belongs to the live turn guard.
    pub fn withdraw(&self, expected: &StoredJob) -> bool {
        let Some(bound) = self.0.upgrade() else { return false };
        match expected.job.kind.review_route() {
            #[cfg(feature = "reviewed-python-worker")]
            ReviewRoute::PythonReviewed => withdraw_matching(&bound.python, |r| &r.expected == expected),
            #[cfg(feature = "frontend-projection-worker")]
            ReviewRoute::FrontendProjection => withdraw_matching(&bound.projection, |r| &r.expected == expected),
            _ => false,
        }
    }

    fn current(&self, row: &StoredJob, reviewer: &Principal, route: ReviewRoute) -> Option<Arc<Bound>> {
        let bound = self.0.upgrade()?;
        (eligible(row, reviewer, route, Timestamp::now())
            && directory(&bound.store) == Some(bound.ledger)
            && bound.store.get(&row.job.id).ok().as_ref() == Some(row)).then_some(bound)
    }

    /// The authenticated host supplies the original frozen review, its current
    /// bindings, and the measured owner. The worker constructs the only
    /// permitted row. A Ready record never substitutes for the locked review.
    #[cfg(feature = "reviewed-python-worker")]
    #[allow(clippy::too_many_arguments, reason = "independent domain and approval owners")]
    pub fn register_python<O: harw_tool_python::supervised::Owner>(
        &self, connection: &HostConnection, jobs: FsJobRecordStore,
        config: harw_job_runtime::coordinator::CoordinatorConfig,
        job: harw_types::WorkId, review: harw_tool_python::Review,
        live: harw_tool_python::supervised::LiveReview<'_>,
        record: &harw_session_store::ApprovalRecord, owner: Arc<O>,
    ) -> Result<tokio::sync::oneshot::Receiver<Result<harw_tool_python::supervised::Stage,
        harw_tool_python::supervised::Reject>>, harw_tool_python::supervised::Reject>
    {
        use harw_tool_python::supervised::{Payload, Reject};
        let host = &live.host;
        let issuer = connection.reviewed_job_issuer(host.context.session_id())
            .map_err(|_| Reject::Review)?;
        let bound = self.0.upgrade().ok_or(Reject::Supervisor)?;
        if !same_turn(&issuer, host.job, host.reviewer, host.context.session_id(),
            host.context.turn_id(), host.approvals.root())
            || !std::ptr::eq(host.store, bound.knowledge.as_ref())
            || ledger(&bound.store, &jobs) != Some(bound.ledger)
            || host.context.lifetime_guard().is_none()
            || &config.scope != host.job || config.retry.max_attempts != 1
            || config.workspace_root != host.context.sandbox().workspace().canonical_root()
        {
            return Err(Reject::Mismatch);
        }
        let payload = Payload::reviewed(review, host, live.current, job, live.process, record)?;
        let resolved = host.approvals.resolution(issuer.session(), &record.request)
            .map_err(|_| Reject::Review)?.ok_or(Reject::Review)?;
        let ready = admission::ready(
            payload.job().clone(), harw_job_runtime::JobKind::PYTHON_REVIEWED,
            config.scope.clone(), payload.budget(), config.retry.clone(),
            serde_json::to_value(payload.spec()).map_err(|_| Reject::Mismatch)?,
        ).ok_or(Reject::Mismatch)?;
        if !payload.admits_registration(issuer.reviewer(), &ready, &config) {
            return Err(Reject::Mismatch);
        }
        let expected = admission::persist(&bound, &jobs, ready, resolved.resolved_at, &issuer,
            || payload.verify_live(host, live.current).is_ok()).ok_or(Reject::Review)?;
        self.offer_python(issuer, jobs, expected, config, payload, owner)
    }

    /// The non-serializable payload has already passed the hosted human
    /// decision check. The coordinator repeats it under lock and at release.
    /// Only a sealed stage can be returned. Publication is a separate effect.
    #[cfg(feature = "reviewed-python-worker")]
    fn offer_python<O: harw_tool_python::supervised::Owner>(
        &self, issuer: PatchIssuer, jobs: FsJobRecordStore, expected: StoredJob,
        config: harw_job_runtime::coordinator::CoordinatorConfig,
        payload: harw_tool_python::supervised::Payload, owner: Arc<O>,
    ) -> Result<tokio::sync::oneshot::Receiver<Result<harw_tool_python::supervised::Stage,
        harw_tool_python::supervised::Reject>>, harw_tool_python::supervised::Reject>
    {
        use harw_tool_python::supervised::Reject;
        let reviewer = issuer.reviewer();
        if !issuer.current() || issuer.actor() != expected.scope.submitter() {
            return Err(Reject::Review);
        }
        let bound = self.current(&expected, reviewer, ReviewRoute::PythonReviewed)
            .ok_or(Reject::Mismatch)?;
        if !payload.admits_registration(reviewer, &expected, &config)
            || ledger(&bound.store, &jobs) != Some(bound.ledger)
        {
            return Err(Reject::Mismatch);
        }
        let (reply, result) = tokio::sync::oneshot::channel();
        let host = super::python::Registration::for_owner(
            Arc::clone(&bound.store), jobs, expected, config, payload, owner, reply, issuer,
        )?;
        if !insert(&bound.python, host) { return Err(Reject::Supervisor); }
        Ok(result)
    }

    /// Only the original reviewed render may enter the worker. The callback
    /// borrows the live compiler owner and authenticated peer at consumption.
    #[cfg(feature = "frontend-projection-worker")]
    #[allow(clippy::too_many_arguments, reason = "independently reviewed renderer and lease")]
    pub fn register_projection<F>(
        &self, connection: &HostConnection, runner: harw_job_runtime::RunnerId,
        lease_ttl: SignedDuration, ctx: harw_tool_frontend::compiler_owner::renderer::Context<'_>,
        job: &harw_tool_frontend::compiler_owner::BoundJob, offer: F,
    ) -> Result<(), harw_tool_frontend::Diagnostic>
    where F: for<'a> FnOnce(Consume<'a>) + Send + 'static {
        use harw_tool_frontend::{Diagnostic, compiler_owner::renderer::{Context, worker::Assignment}};
        let denied = Diagnostic::Unavailable;
        let issuer = connection.reviewed_job_issuer(ctx.ctx.session_id()).map_err(|_| denied)?;
        let bound = self.0.upgrade().ok_or(denied)?;
        if !same_turn(&issuer, &ctx.route.scope, &ctx.route.reviewer_principal,
            ctx.ctx.session_id(), ctx.ctx.turn_id(), ctx.approvals.root())
            || ctx.reviewer != issuer.actor() || !std::ptr::eq(ctx.knowledge, bound.knowledge.as_ref())
            || ledger(&bound.store, ctx.jobs) != Some(bound.ledger)
            || ctx.ctx.lifetime_guard().is_none()
        {
            return Err(denied);
        }
        let harw_tool_frontend::compiler_owner::BoundJob::Render(step, _) = job
            else { return Err(Diagnostic::UnsupportedFeature) };
        let binding = harw_tool_frontend::handoff::Binding::new(ctx.ctx, ctx.call, step, ctx.route)?;
        let id = harw_types::ItemId::try_from_str(ctx.wire.id.as_str()).map_err(|_| denied)?;
        let resolved = ctx.approvals.resolution(issuer.session(), &id)
            .map_err(|_| denied)?.ok_or(denied)?;
        let ready = admission::ready(
            ctx.route.work.clone(), harw_job_runtime::JobKind::FRONTEND_PROJECTION,
            ctx.route.scope.clone(), ctx.route.budget.clone(),
            harw_job_runtime::RetryPolicy::try_new(1, SignedDuration::ZERO, 1.0, SignedDuration::ZERO)
                .map_err(|_| denied)?,
            binding.job_input(ctx.wire)?,
        ).ok_or(denied)?;
        let checked = Context { clock: &harw_types::SystemClock, ..ctx };
        checked.check_registration(job, &ready, lease_ttl)?;
        let expected = admission::persist(&bound, ctx.jobs, ready, resolved.resolved_at, &issuer,
            || binding.check_review(ctx.approvals, ctx.wire, ctx.reviewer, &harw_types::SystemClock)
                .is_ok() && (ctx.reviewer_live)()).ok_or(denied)?;
        checked.check_registration(job, &expected, lease_ttl)?;
        let call = ctx.call.clone();
        let request = ctx.wire.id.clone();
        let reviewer = issuer.reviewer().clone();
        if !issuer.current() { return Err(denied); }
        self.offer_projection(&reviewer, expected, runner, lease_ttl, move |consume| {
            if !issuer.current() { return; }
            offer(Box::new(move |assignment| {
                let context = assignment.context;
                if !same_turn(&issuer, &context.route.scope, &context.route.reviewer_principal,
                    context.ctx.session_id(), context.ctx.turn_id(), context.approvals.root())
                    || context.call != &call || context.wire.id != request
                    || context.reviewer != issuer.actor()
                {
                    return Err(Diagnostic::Unavailable);
                }
                let current = || issuer.current() && (context.reviewer_live)();
                consume(Assignment {
                    context: Context { reviewer_live: &current, ..context }, ..assignment
                })
            }));
        })
    }

    /// The owner resolves the original plan under its live turn guard and
    /// calls the supplied consumer once. Only that consumer can claim, render
    /// and return data following the independently verified peer exchange.
    #[cfg(feature = "frontend-projection-worker")]
    pub(super) fn offer_projection<F>(
        &self, reviewer: &Principal, expected: StoredJob, runner: harw_job_runtime::RunnerId,
        lease_ttl: SignedDuration, offer: F,
    ) -> Result<(), harw_tool_frontend::Diagnostic>
    where F: for<'a> FnOnce(Consume<'a>) + Send + 'static {
        use harw_tool_frontend::Diagnostic;
        let bound = self.current(&expected, reviewer, ReviewRoute::FrontendProjection)
            .ok_or(Diagnostic::Unavailable)?;
        let digest = expected.input.get("frontend_review_v1")
            .and_then(serde_json::Value::as_str)
            .and_then(|value| value.parse::<harw_types::ContentDigest>().ok())
            .ok_or(Diagnostic::Unavailable)?;
        if expected.input != serde_json::json!({ "frontend_review_v1": digest }) {
            return Err(Diagnostic::Unavailable);
        }
        if lease_ttl <= SignedDuration::ZERO
            || expected.job.budget.max_wall.is_none_or(|wall|
                wall > SignedDuration::from_secs(30) || lease_ttl > wall)
        {
            return Err(Diagnostic::BudgetExceeded);
        }
        let reviewer = reviewer.clone();
        let identity = bound.ledger;
        let host = super::projection::Registration {
            store: Arc::clone(&bound.store), expected, runner, lease_ttl,
            offer: Box::new(move |consume| {
                offer(Box::new(move |assignment| {
                    let ctx = &assignment.context;
                    if ctx.route.reviewer_principal != reviewer || ctx.reviewer != ctx.route.scope.submitter()
                        || pinned_directory(ctx.jobs) != Some(identity)
                    {
                        return Err(Diagnostic::Unavailable);
                    }
                    consume(assignment)
                }));
            }),
        };
        if !insert(&bound.projection, host) { return Err(Diagnostic::Unavailable); }
        Ok(())
    }
}

// Compare the capability held by the host, not just a path or two identical
// JSON records. Opening the directory for identity checks creates no ledger.
#[cfg(unix)]
pub(super) fn directory(store: &JobStore) -> Option<(u64, u64)> {
    use std::{fs::File, os::{fd::AsFd, unix::fs::MetadataExt}, path::{Component, Path}};
    if !store.root().is_absolute() { return None; }
    let mut dir: File = harw_fsutil::open_dir_nofollow(Path::new("/")).ok()?.into();
    for component in store.root().components().skip(1) {
        let Component::Normal(name) = component else { return None };
        dir = harw_fsutil::open_dir_at(dir.as_fd(), Path::new(name)).ok()?;
    }
    harw_fsutil::ensure_owned_directory(&dir).ok()?;
    let actual = dir.metadata().ok()?;
    Some((actual.dev(), actual.ino()))
}

#[cfg(not(unix))]
pub(super) fn directory(_: &JobStore) -> Option<(u64, u64)> { None }

#[cfg(unix)]
fn pinned_directory(supplied: &FsJobRecordStore) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let pinned = supplied.records().root_dir().try_clone().ok()?.into_std_file().metadata().ok()?;
    Some((pinned.dev(), pinned.ino()))
}

#[cfg(not(unix))]
fn pinned_directory(_: &FsJobRecordStore) -> Option<(u64, u64)> { None }

pub(super) fn ledger(store: &JobStore, supplied: &FsJobRecordStore) -> Option<(u64, u64)> {
    let pinned = pinned_directory(supplied)?;
    directory(store).filter(|id| *id == pinned)
}

pub(super) fn local(store: &JobStore, context: &JobWorkerContext, row: &StoredJob) -> bool {
    let Some(root) = &context.runtime_root else { return false };
    let Ok(profile) = harw_home::profile_dir(
        &root.home, &harw_home::active_profile_name(&root.home),
    ) else { return false };
    // This service's injection point is local to the active profile. It is
    // deliberately absent from the automatically opened project parts.
    store.root() == profile.join("jobs")
        && part_refusal(store, context).is_none()
        && profile::may_serve(store, Some(root), row)
        && harw_runtime::root_sandbox(harw_runtime::EntryKind::SessionHost, &root.cwd)
            .is_ok_and(|base| base.workspace().tenant() == row.scope.tenant()
                && base.workspace().workspace() == row.scope.workspace())
        && context.knowledge.as_ref().is_some_and(|knowledge|
            knowledge.root() == harw_home::knowledge_dir(&profile))
        && matches!(row.scope.submitter(), ApprovalActor::Operator { id }
            if is_scope_identifier(id))
}
