//! Optional same-process composition for one independent job-owned review
//! scope. This is not a generic MCP endpoint and does not connect the
//! separate session daemon to the worker. No model or approval is mounted.
use harw_runtime::EntryKind;
use harw_session_host::{LocalJobOperatorVisit, SessionHost};
use harw_session_store::JobStore;
use harw_session_store::job_store::job_owned_policy::{
    JobOwnedPolicyRefusal, PendingJobOwnedPolicy,
    broker::{JobOwnedPolicyBroker, JobOwnedPolicyNotice, JobOwnedPolicyTicket},
};
use harw_types::{TenantId, WorkspaceId};
use std::fs::File;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock, Weak, atomic::{AtomicBool, Ordering}};
use tokio::sync::watch;

const CHANGED: &str = "Job policy review owner unavailable or superseded";

/// Trusted composition chooses one of the ordinary local entry scopes, not
/// an arbitrary tenant/workspace from a request. None is the default.
pub struct JobPolicyReviewBootstrap {
    host: Weak<SessionHost>,
    entry: EntryKind,
    capacity: usize,
    attach: Box<dyn FnOnce(JobPolicyReviews) -> Result<(), String> + Send>,
}
impl JobPolicyReviewBootstrap {
    pub fn new(
        host: &Arc<SessionHost>, entry: EntryKind, capacity: usize,
        attach: impl FnOnce(JobPolicyReviews) -> Result<(), String> + Send + 'static,
    ) -> Self {
        Self { host: Arc::downgrade(host), entry, capacity, attach: Box::new(attach) }
    }
}

/// A weak, scope-bound local operator inbox. It cannot publish a request,
/// answer on behalf of a human, or keep the worker alive.
#[derive(Clone)]
pub struct JobPolicyReviews(Weak<Review>);

struct DirectoryPin {
    path: PathBuf,
    opened: File,
}
impl DirectoryPin {
    fn open(path: &Path) -> Option<Self> {
        if !path.is_absolute() || path.canonicalize().ok().as_deref() != Some(path) {
            return None;
        }
        let opened = File::from(harw_fsutil::open_dir_nofollow(path).ok()?);
        Some(Self { path: path.to_owned(), opened })
    }
    fn current(&self) -> bool {
        Self::open(&self.path).is_some_and(|new|
            match (self.opened.metadata(), new.opened.metadata()) {
                (Ok(old), Ok(now)) => old.dev() == now.dev() && old.ino() == now.ino(),
                _ => false,
            })
    }
}

pub(crate) struct Review {
    host: Weak<SessionHost>,
    store: Arc<JobStore>,
    broker: JobOwnedPolicyBroker,
    home: PathBuf,
    profile: DirectoryPin,
    jobs: DirectoryPin,
    workspace_root: DirectoryPin,
    tenant: TenantId,
    workspace: WorkspaceId,
    shutdown: OnceLock<watch::Receiver<bool>>,
    retired: AtomicBool,
}

pub(crate) fn bind(
    store: Arc<JobStore>, home: &Path, cwd: &Path, bootstrap: JobPolicyReviewBootstrap,
) -> Result<Arc<Review>, String> {
    if !matches!(bootstrap.entry, EntryKind::Tui | EntryKind::OneShot | EntryKind::McpServe | EntryKind::SessionHost) {
        return Err(CHANGED.into());
    }
    if bootstrap.host.upgrade().is_none_or(|host| host.is_draining()) { return Err(CHANGED.into()); }
    let profile = crate::verify_sandbox::profile_verify_storage_home(home, &store)?
        .ok_or(CHANGED)?;
    let profile = DirectoryPin::open(&profile).ok_or(CHANGED)?;
    let jobs = DirectoryPin::open(store.root()).ok_or(CHANGED)?;
    let workspace_root = DirectoryPin::open(cwd).ok_or(CHANGED)?;
    let spec = harw_runtime::root_sandbox(bootstrap.entry, cwd).map_err(|e| e.to_string())?;
    if spec.workspace().canonical_root() != cwd ||
        !spec.permissions().contains(harw_authority::Permission::ReadWorkspace) {
        return Err(CHANGED.into());
    }
    let broker = JobOwnedPolicyBroker::new(&store, bootstrap.capacity).ok_or(CHANGED)?;
    let owner = Arc::new(Review {
        host: bootstrap.host, store, broker, home: home.to_owned(), profile, jobs, workspace_root,
        tenant: spec.workspace().tenant().clone(), workspace: spec.workspace().workspace().clone(),
        shutdown: OnceLock::new(), retired: AtomicBool::new(false),
    });
    (bootstrap.attach)(JobPolicyReviews(Arc::downgrade(&owner)))?;
    Ok(owner)
}

impl Review {
    pub(super) fn start(&self, store: &Arc<JobStore>, shutdown: watch::Receiver<bool>) -> bool {
        if !Arc::ptr_eq(&self.store, store) || self.shutdown.set(shutdown).is_err() {
            return false;
        }
        self.running()
    }

    fn running(&self) -> bool {
        if self.retired.load(Ordering::Acquire) { return false; }
        // An ingress attaching before the worker starts has no scope yet,
        // but must not accidentally retire an otherwise valid bootstrap.
        let Some(stop) = self.shutdown.get() else { return false; };
        let live = !*stop.borrow() && stop.has_changed().is_ok()
            && self.host.upgrade().is_some_and(|host| !host.is_draining())
            && crate::verify_sandbox::profile_verify_storage_home(&self.home, &self.store)
                .is_ok_and(|root| root.as_ref() == Some(&self.profile.path))
            && self.profile.current() && self.jobs.current() && self.workspace_root.current();
        if !live { self.retired.store(true, Ordering::Release); }
        live && !self.retired.load(Ordering::Acquire)
    }

    /// The pending object must be the genuine one issued in this exact
    /// worker scope. The broker checks the physical store and original
    /// claim again. This is not callable by the operator inbox.
    #[allow(dead_code)] // the deterministic product declaration will own this call
    pub(crate) fn publish(&self, pending: PendingJobOwnedPolicy)
        -> Result<JobOwnedPolicyTicket, JobOwnedPolicyRefusal> {
        if !self.running() || !pending.matches_scope(&self.tenant, &self.workspace) {
            return Err(JobOwnedPolicyRefusal::Denied);
        }
        self.broker.publish(pending)
    }
}

impl JobPolicyReviews {
    /// Read only the currently authenticated operator's pending notices.
    /// No tenant/workspace is accepted from a wire payload. An explicit
    /// connection tenant must agree with the trusted mount; None does not
    /// widen the mount. Run on a blocking host lane.
    pub fn pending_for(&self, visit: &LocalJobOperatorVisit)
        -> Result<Vec<JobOwnedPolicyNotice>, JobOwnedPolicyRefusal> {
        let owner = self.0.upgrade().ok_or(JobOwnedPolicyRefusal::Revoked)?;
        if !owner.running() { return Err(JobOwnedPolicyRefusal::Revoked); }
        let host = owner.host.upgrade().ok_or(JobOwnedPolicyRefusal::Revoked)?;
        if !visit.belongs_to(&host) { return Err(JobOwnedPolicyRefusal::Denied); }
        let identity = visit.current_identity().ok_or(JobOwnedPolicyRefusal::Revoked)?;
        if identity.tenant.as_ref().is_some_and(|tenant| tenant != &owner.tenant) {
            return Err(JobOwnedPolicyRefusal::Denied);
        }
        let notices = owner.broker.pending_for(&identity.principal, &owner.tenant, &owner.workspace)?;
        if !owner.running() || !visit.belongs_to(&host) {
            return Err(JobOwnedPolicyRefusal::Revoked);
        }
        Ok(notices)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use harw_session_host::driver::{CancelSignal, DriverFuture, EventSink, ExecutionAdmission,
        Setting, TurnDriver, TurnInput, TurnOutcome};
    use harw_types::SessionId;

    struct IdleDriver;
    impl TurnDriver for IdleDriver {
        fn prepare_execution(&self, _: &SessionId, _: ExecutionAdmission) -> DriverFuture<'_, ()> {
            Box::pin(async { Ok(()) })
        }
        fn create_session(&self, _: &SessionId, _: Option<&str>) -> DriverFuture<'_, ()> {
            Box::pin(async { Ok(()) })
        }
        fn run_turn(&self, _: TurnInput, _: CancelSignal, _: Arc<dyn EventSink>) -> DriverFuture<'_, TurnOutcome> {
            Box::pin(async { Ok(TurnOutcome::Completed) })
        }
        fn resume_after_approval(&self, _: &SessionId, _: CancelSignal, _: Arc<dyn EventSink>) -> DriverFuture<'_, TurnOutcome> {
            Box::pin(async { Ok(TurnOutcome::Completed) })
        }
        fn apply_setting(&self, _: &SessionId, _: Setting) -> DriverFuture<'_, ()> {
            Box::pin(async { Ok(()) })
        }
        fn model_name(&self, _: &SessionId) -> Option<String> { None }
    }

    #[tokio::test]
    async fn mount_requires_exact_active_profile_and_worker_lifetime() -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let home = temp.path();
        let host = Arc::new(SessionHost::open(
            harw_session_host::HostConfig::new(home.join("fixture-host")),
            Arc::new(IdleDriver),
            Arc::new(harw_session_host::replay::MemoryTranscripts::new()),
            Arc::new(harw_session_host::approvals::MemoryApprovals::new()),
        )?);
        let profile = harw_home::profile_dir(home, &harw_home::active_profile_name(home))?;
        let jobs = Arc::new(JobStore::new(&profile));
        std::fs::create_dir_all(jobs.root())?;
        let workspace = tempfile::tempdir()?;
        let cwd = workspace.path().canonicalize()?;
        let bootstrap = |entry, capacity| JobPolicyReviewBootstrap::new(&host, entry, capacity, |_| Ok(()));
        assert!(bind(Arc::clone(&jobs), home, &cwd, bootstrap(EntryKind::JobPlanNode, 1)).is_err());
        assert!(bind(Arc::clone(&jobs), home, &cwd, bootstrap(EntryKind::Tui, 0)).is_err());
        let global = Arc::new(JobStore::new(home));
        assert!(bind(global, home, &cwd, bootstrap(EntryKind::Tui, 1)).is_err());
        let received = Arc::new(Mutex::new(None));
        let inbox = Arc::clone(&received);
        let owner = bind(Arc::clone(&jobs), home, &cwd,
            JobPolicyReviewBootstrap::new(&host, EntryKind::Tui, 2, move |reviews| {
                *inbox.lock().map_err(|_| CHANGED)? = Some(reviews);
                Ok(())
            }))?;
        assert!(!owner.running());
        let (stop, watch) = watch::channel(false);
        let reopened = Arc::new(JobStore::new(&profile));
        assert!(!owner.start(&reopened, watch.clone()));
        assert!(owner.start(&jobs, watch));
        assert!(owner.running());
        let expected = harw_runtime::root_sandbox(EntryKind::Tui, &cwd)?;
        assert_eq!(&owner.tenant, expected.workspace().tenant());
        assert_eq!(&owner.workspace, expected.workspace().workspace());
        stop.send_replace(true);
        assert!(!owner.running());
        stop.send_replace(false);
        assert!(!owner.running());
        let reviews = received.lock().map_err(|_| CHANGED)?.take().ok_or(CHANGED)?;
        drop(owner);
        assert!(reviews.0.upgrade().is_none());

        // Replacing and restoring the exact spelling of the jobs path
        // does not revive an already observed mount loss.
        let next = bind(Arc::clone(&jobs), home, &cwd, bootstrap(EntryKind::Tui, 1))?;
        let (_next_stop, next_watch) = watch::channel(false);
        assert!(next.start(&jobs, next_watch));
        let moved = profile.join("old-jobs");
        std::fs::rename(jobs.root(), &moved)?;
        std::fs::create_dir(jobs.root())?;
        assert!(!next.running());
        std::fs::remove_dir(jobs.root())?;
        std::fs::rename(&moved, jobs.root())?;
        assert!(!next.running());
        Ok(())
    }
}
