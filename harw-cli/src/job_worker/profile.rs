//! Shared execution capacity for the profile. A local task permit is only
//! backpressure for the poller. Every lease passes this same transaction.

use std::{
    io,
    time::{Duration, Instant},
};

use harw_job_runtime::{
    LaneStatus, StoredJob,
    lanes::{
        LANE_MEMORY, LANE_WORK_DRIVER,
        profile::{ProfileAdmission, read_limits_checked, refresh_profile},
    },
};
use harw_ops::memory_job::JobMemoryError;
use harw_session_store::SessionStoreError;

use super::*;
use crate::runtime_jobs::open_job_memory;

impl JobWorkerOptions {
    /// Detached jobs do not inherit lane policy from their workspace,
    /// project configuration or model. Use the same profile layers as serve.
    /// The ledger of an isolated project below the profile gets the same
    /// options, including the operator's limits from the profile ledger.
    pub(crate) fn for_profile(home: &Path, jobs: &JobStore) -> Result<Self, String> {
        let profile = harw_home::profile_dir(home, &harw_home::active_profile_name(home))
            .map_err(|_| "Invalid active job profile.")?;
        let own = jobs.root() == profile.join("jobs");
        if !own && !is_ledger_of_a_part(&profile, jobs.root()) {
            return Err("The job belongs to another profile.".into());
        }
        // config_layers() also includes the current trusted repository.
        // Capacity belongs to the entire profile across all repositories.
        let config = harw_config::discover_config(&[home.to_path_buf(), profile.clone()])
            .map_err(|_| "Profile job configuration is invalid.")?;
        config
            .validate()
            .map_err(|_| "Profile job configuration is invalid.")?;
        let mut options = Self::from_config(&config);
        if !own {
            // Admission reads overrides beside the ledger, and `/lanes`
            // writes them only to the profile.
            let limits = read_limits_checked(&profile.join("jobs"))
                .map_err(|_| "Profile job lane limits are invalid.")?;
            if let Some(limit) = limits.get(LANE_WORK_DRIVER) {
                options.max_work_driver_runs = *limit;
            }
            if let Some(limit) = limits.get(LANE_MEMORY) {
                options.max_memory_runs = *limit;
            }
        }
        Ok(options)
    }

    pub(crate) fn for_serve(
        home: Option<&Path>,
        store: &JobStore,
        config: &harw_config::ResolvedConfig,
    ) -> Result<Self, String> {
        harw_job_runtime::lanes::profile::read_limits_checked(store.root())
            .map_err(|error| error.to_string())?;
        if let Some(home) = home
            && store
                .root()
                .parent()
                .and_then(Path::parent)
                .is_some_and(|p| p == home.join("profiles"))
        {
            return Self::for_profile(home, store);
        }
        // Explicit --config-dir uses its own store and config root.
        Ok(Self::from_config(config))
    }

    /// Enter the profile's existing WorkDriver lane. The private handle
    /// supplies only the job row. Limits, locks and expiry for ordinary
    /// jobs continue to come from the active profile.
    #[cfg(all(target_os = "linux", feature = "onion"))]
    pub(crate) fn reserve_paired(
        home: &Path,
        profile: &str,
        private: &harw_job_store::FsJobRecordStore,
        job: &StoredJob,
        holder: &str,
    ) -> io::Result<Option<ProfileAdmission>> {
        if harw_home::active_profile_name(home) != profile {
            return Err(io::Error::other("Paired job profile changed."));
        }
        let dir = harw_home::profile_dir(home, profile).map_err(io::Error::other)?;
        let jobs = JobStore::new(&dir);
        let limits = Self::for_profile(home, &jobs).map_err(io::Error::other)?.limits();
        ProfileAdmission::reserve_paired(
            jobs.root(), limits, private.records(), job, holder, |row| expire(&jobs, row),
        )
    }

    fn limits(self) -> [usize; 2] {
        [self.lane_limit(), self.memory_limit()]
    }
}

// Whether `root` is exactly `<profile>/project-parts/<part>/jobs`. Whether the
// part may be used is decided by `ledger_memory`.
fn is_ledger_of_a_part(profile: &Path, root: &Path) -> bool {
    let parts = project_parts_dir(profile);
    root.parent().is_some_and(|part| {
        root == part.join("jobs")
            && part.parent() == Some(parts.as_path())
            && part
                .file_name()
                .and_then(std::ffi::OsStr::to_str)
                .is_some_and(|name| harw_session_store::PartId::parse(name).is_ok())
    })
}

fn scope_in_root(row: &StoredJob, cwd: &Path) -> bool {
    let harw_types::ApprovalActor::Operator { id } = row.scope.submitter() else {
        return false;
    };
    if !is_scope_identifier(id)
        || row
            .input
            .get("requested_by")
            .is_some_and(|owner| owner.as_str() != Some(id.as_str()))
        || check_input_declared_scope(&row.scope, &row.input).is_err()
    {
        return false;
    }
    // The operator may have submitted from any supported local entry.
    // Reconstruct its trusted workspace binding, not the job sandbox alias.
    use harw_runtime::EntryKind;
    [
        EntryKind::Tui,
        EntryKind::OneShot,
        EntryKind::McpServe,
        EntryKind::SessionHost,
    ]
    .into_iter()
    .any(|entry| {
        harw_runtime::root_sandbox(entry, cwd).is_ok_and(|sandbox| {
            row.scope.tenant() == sandbox.workspace().tenant()
                && row.scope.workspace() == sandbox.workspace().workspace()
        })
    })
}

fn approved_cycle(jobs: &JobStore, row: &StoredJob, cwd: Option<&Path>) -> bool {
    let Some(cwd) = cwd.and_then(|path| path.canonicalize().ok()) else {
        return false;
    };
    if !scope_in_root(row, &cwd) || !jobs.is_ordinary_profile_job(row).unwrap_or(false) {
        return false;
    }
    let Ok(input) = harw_plan_bridge::cycle_job::IntentCycleJobInput::from_job(row) else {
        // Preserve a failure receipt for malformed local direct jobs only.
        // Never reinterpret a claimed binding that failed to decode.
        return row.input.get("workspace_root").is_none() && row.input.get("tenant").is_none();
    };
    input.workspace_root.as_deref() == Some(cwd.as_path())
}

// The memory of a cycle, and of a run with released sources, checks the owner
// of the part again and does not know every assistant. A claim would only fail
// the job, so it stays `Ready`.
fn job_finds_its_part(jobs: &JobStore, root: Option<&JobRuntimeRoot>, stored: &StoredJob) -> bool {
    !is_part_ledger(jobs)
        || root.is_some_and(|root| {
            !matches!(
                open_job_memory(&root.home, &root.cwd, jobs, stored),
                Err(JobMemoryError::WrongLedger)
            )
        })
}

/// Whether this worker may claim the row. Work with released sources follows
/// the rule of the work it contains; a malformed envelope is never claimed.
pub(super) fn may_serve(
    jobs: &JobStore,
    root: Option<&JobRuntimeRoot>,
    stored: &StoredJob,
) -> bool {
    let cwd = root.map(|root| root.cwd.as_path());
    let Ok((effective, released)) = effective_job(stored) else {
        return false;
    };
    let row = effective.as_ref();
    if intent_cycle_job::is_intent_cycle_kind(&row.job.kind) {
        return approved_cycle(jobs, row, cwd) && job_finds_its_part(jobs, root, stored);
    }
    if !work_driver_job::is_work_driver_kind(&row.job.kind) {
        return true;
    }
    if crate::chat_work_driver::require_start_budget(row).is_err()
        || !crate::chat_work_driver::serve_can_claim(jobs, cwd, &row.job.id)
        || (released.is_some() && !job_finds_its_part(jobs, root, stored))
    {
        return false;
    }
    match jobs.work_driver_launch_digest(&row.job.id) {
        Ok(Some(_)) => cwd
            .and_then(|path| path.canonicalize().ok())
            .is_some_and(|path| {
                crate::chat_work_driver::check_local_record(row, &path, None).is_ok()
            }),
        // Established direct jobs have no detached launch sidecars.
        Ok(None) => cwd.is_some_and(|path| scope_in_root(row, path)),
        Err(_) => false,
    }
}

fn expire(jobs: &JobStore, row: &StoredJob) -> io::Result<bool> {
    if !row
        .lease
        .as_ref()
        .is_some_and(|lease| matches!(lease.holder.as_str(), WORKER_ID | PERSONAL_CYCLE_WORKER_ID))
    {
        return Ok(false);
    }
    jobs.reconcile_expired_exact(row).map_err(io::Error::other)
}

pub(super) async fn refresh(
    jobs: Arc<JobStore>,
    defaults: JobWorkerOptions,
) -> Result<Option<Vec<LaneStatus>>, String> {
    tokio::task::spawn_blocking(move || {
        refresh_profile(jobs.root(), defaults.limits(), |row| expire(&jobs, row))
    })
    .await
    .map_err(|_| "Profile capacity worker stopped.")?
    .map_err(|error| error.to_string())
}

/// Admission for the one-use Personal UIA cycle entry. This function owns
/// no launch, membership, job or grant lock while waiting for capacity.
#[cfg(all(target_os = "linux", feature = "onion"))]
pub(crate) fn personal_admission(
    home: &Path,
    jobs: &JobStore,
    row: &StoredJob,
    mut current: impl FnMut() -> Result<(), String>,
) -> Result<ProfileAdmission, String> {
    if is_part_ledger(jobs) {
        return Err("Personal UIA jobs do not run in an isolated project.".into());
    }
    let defaults = JobWorkerOptions::for_profile(home, jobs)?;
    if !harw_plan_bridge::cycle_job::needs_personal_launcher(row) {
        return Err("The exact Personal UIA job is required.".into());
    }
    wait_for_capacity(jobs, row, defaults, PERSONAL_CYCLE_WORKER_ID, true, || {
        current()
    })?
    .ok_or_else(|| "No profile capacity for this Personal UIA job.".into())
}

fn wait_for_capacity(
    jobs: &JobStore,
    row: &StoredJob,
    defaults: JobWorkerOptions,
    worker: &str,
    wait: bool,
    mut current: impl FnMut() -> Result<(), String>,
) -> Result<Option<ProfileAdmission>, String> {
    let start = Instant::now();
    let remaining = crate::chat_work_driver::remaining_wall(row);
    loop {
        if wait
            && (start.elapsed() >= remaining
                || crate::chat_work_driver::remaining_wall(row).is_zero())
        {
            return Err("The approved job budget elapsed before the claim.".into());
        }
        current()?;
        match ProfileAdmission::reserve(jobs.root(), defaults.limits(), row, worker, |prior| {
            expire(jobs, prior)
        }) {
            Ok(Some(guard)) => return Ok(Some(guard)),
            Ok(None) => {}
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
            Err(error) => return Err(error.to_string()),
        }
        if !wait {
            return Ok(None);
        }
        if jobs.get(&row.job.id).map_err(|error| error.to_string())? != *row {
            return Err("Job changed while awaiting profile capacity.".into());
        }
        std::thread::sleep(
            Duration::from_millis(200).min(remaining.saturating_sub(start.elapsed())),
        );
    }
}

impl WorkerServices {
    pub(super) async fn run_ready_lane(
        &self,
        record: StoredJob,
        detached: Option<crate::chat_work_driver::DetachedLaunch>,
        defaults: JobWorkerOptions,
    ) -> Result<bool, String> {
        let store = Arc::clone(&self.store);
        let context = Arc::clone(&self.context);
        let ttl = SignedDuration::from_secs(LEASE_TTL_SECONDS);
        // Tokio cannot abort a blocking task that already started. Dropping
        // the lane future instead withdraws authority to publish its claim.
        let (admitting, live) = tokio::sync::oneshot::channel::<()>();
        let claimed = tokio::task::spawn_blocking(move || {
            let current = || -> Result<(), String> {
                if admitting.is_closed() {
                    return Err("The job worker stopped during admission.".into());
                }
                if let Some(launch) = detached.as_ref() {
                    let root = context
                        .runtime_root
                        .as_ref()
                        .ok_or("WorkDriver workspace unavailable")?;
                    launch.check(&store, &root.cwd, &record)?;
                } else if !may_serve(&store, context.runtime_root.as_ref(), &record) {
                    return Err("This job is outside the profile worker's launch scope.".into());
                }
                Ok(())
            };
            let seat = match wait_for_capacity(
                &store,
                &record,
                defaults,
                WORKER_ID,
                detached.is_some(),
                current,
            ) {
                Ok(Some(seat)) => seat,
                Ok(None) => return Ok::<_, String>(None),
                Err(_)
                    if detached.is_some()
                        && store
                            .get(&record.job.id)
                            .is_ok_and(|row| row.job.state != JobState::Ready) =>
                {
                    // A concurrent daemon claimed or cancelled the exact job.
                    return Ok(None);
                }
                Err(error) => return Err(error),
            };
            current()?;
            let request = ClaimRequest {
                worker_id: WORKER_ID.to_owned(),
                lease_ttl: ttl,
                now: Timestamp::now(),
            };
            let acquired = store.claim_worker_exact_issued(&record, &request, || {
                current().is_ok() && !admitting.is_closed()
            });
            let issued = match acquired {
                Ok(issued) => issued,
                Err(
                    SessionStoreError::JobClaimChanged { .. }
                    | SessionStoreError::JobLockContended { .. },
                ) => return Ok(None),
                Err(error) => return Err(error.to_string()),
            };
            let claim=issued.claim_for(&store).ok_or("Original claim store unavailable.")?;
            let permit = seat.activate(claim).map_err(|error| error.to_string())?;
            Ok(Some((claim.token.clone(), record.input, permit,issued)))
        })
        .await
        .map_err(|_| "Profile lane admission task failed.")??;
        drop(live);
        let Some((token, input, _permit,issued)) = claimed else {
            return Ok(false);
        };
        let runner = DurableJobRunner::new(Arc::clone(&self.store), Arc::clone(&self.executions));
        let services = self.clone();
        runner
            .run_existing_claim(token, ttl, move |claim, _| {
                // Preserve the actual publication provenance on this worker
                // execution, not a reconstruction from run_existing_claim's
                // revalidated row. No native consumer or model is installed.
                let (control,future)=services.execution(claim,input,None);
                (control,async move {
                    let _issued=issued;
                    future.await
                })
            })
            .await
            .map_err(|error| error.to_string())?;
        Ok(true)
    }
}
