//! Starts one approved local WorkDriver job in a separate process. The
//! private entry point neither listens on a socket nor polls unrelated jobs.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use harw_core::ModelProvider;
use harw_home::ProjectMemoryState;
use harw_job_runtime::detached::spawn_local_work_driver;
use harw_job_runtime::{JobState, StoredJob};
use harw_job_store::{RecordLock, RecordStore, StoreError};
use harw_ops::memory_job::effective_job;
use harw_ops::work_driver::{
    remaining_wall_at, WORK_DRIVER_STATE_SCHEMA_VERSION, WorkDriverState,
    admitted_launch_matches, has_admitted_launch, read_state_sidecar,
};
use harw_runtime::EntryKind;
use harw_session_store::job_store::{
    WORK_DRIVER_LAUNCHES as LAUNCHES, WORK_DRIVER_PERSONAL_ROUTES as PERSONAL_ROUTES,
    work_driver_workspace_digest as workspace_digest,
};
use harw_session_store::{JobApproval, JobStore, SessionStoreError};
use harw_tui::WorkDriverLaunchPhase;
use harw_types::{ApprovalActor, ContentDigest, IngressSurface, WorkId};

use crate::job_worker::{
    JobRuntimeRoot, JobWorkerContext, JobWorkerOptions, WorkDriverModelRoute,
    run_admitted_work_driver,
};
use crate::runtime_jobs::{
    LedgerMemory, PART_UNAVAILABLE, is_part_ledger, ledger_memory, withhold_part,
};

const STARTUP_PROBE: Duration = Duration::from_millis(150);
const OWNER_CHECK: Duration = Duration::from_millis(250);
const WORKER_OWNER: &str = harw_job_runtime::lanes::profile::COMPATIBILITY_LOCK;
/// Directory beside the job records with one private goal store per message.
pub(crate) const MESSAGE_GOALS: &str = "personal-goals";

pub(crate) fn launcher(home: &Path, profile: String, cwd: &Path) -> harw_tui::WorkDriverLauncher {
    let recover_home = home.to_path_buf();
    let recover_profile = profile.clone();
    let recover_cwd = cwd.to_path_buf();
    if let Err(error) = std::thread::Builder::new()
        .name("harw-workdriver-recovery".to_owned())
        .spawn(move || {
            let result = work_ledger(&recover_home, &recover_profile, &recover_cwd, false, false)
                .and_then(|jobs| {
                    recover_ready(&jobs, &recover_cwd, |id| {
                        launch(
                            &jobs,
                            &recover_home,
                            &recover_profile,
                            &recover_cwd,
                            id,
                            false,
                        )
                    })
                    .map_err(|error| withhold_part(&jobs, error))
                });
            if let Err(error) = result {
                tracing::warn!(%error, "could not recover local WorkDriver launches");
            }
        })
    {
        tracing::warn!(%error, "could not start local WorkDriver recovery");
    }
    scoped_launcher(home, profile, cwd, false)
}

/// Returns the approved launch adapter without starting unrelated recovery
/// scans. This adapter can only prepare catalog-bound work.
#[cfg(all(target_os = "linux", feature = "onion"))]
pub(crate) fn personal_launcher(
    home: &Path,
    profile: String,
    cwd: &Path,
) -> harw_tui::WorkDriverLauncher {
    scoped_launcher(home, profile, cwd, true)
}

/// The ledger the chat in `cwd` admits its jobs to: the profile's, or the one
/// in the chat's own part of an isolated project. `personal` work runs in no
/// isolated project. With `create` the part is prepared before anything else
/// is written to it; otherwise this creates no ledger and no part.
fn work_ledger(
    home: &Path,
    profile: &str,
    cwd: &Path,
    personal: bool,
    create: bool,
) -> Result<JobStore, String> {
    let project = crate::runtime_entry::profile_memory_context(home, cwd)?;
    if project.memory.state() != ProjectMemoryState::Isolated {
        let root = harw_home::profile_dir(home, profile).map_err(|error| error.to_string())?;
        return Ok(JobStore::new(&root));
    }
    if personal {
        crate::runtime_entry::refuse_isolated(home, cwd, "Der lokale Work-Driver")?;
        return Err(PART_UNAVAILABLE.to_owned());
    }
    part_ledger(home, profile, cwd, create).ok_or_else(|| PART_UNAVAILABLE.to_owned())
}

// Resolves the part like the chat does. The part belongs to the assistant, so
// another one in the configuration means another ledger.
fn part_ledger(home: &Path, profile: &str, cwd: &Path, create: bool) -> Option<JobStore> {
    if harw_home::active_profile_name(home) != profile {
        return None;
    }
    let mut spec = crate::runtime_entry::runtime_spec(
        EntryKind::Tui,
        home,
        cwd,
        crate::runtime_entry::local_principal(IngressSurface::Tui),
    );
    let (config, agents, _) = harw_runtime::load_config_with_agents(&spec).ok()?;
    spec.active_agent
        .clone_from(&config.harness.active_agent_definition);
    let sessions = crate::runtime_entry::profile_sessions_root(home).ok()?;
    let memory =
        crate::runtime_entry::LocalMemory::resolve(&spec, &config, &agents, &sessions).ok()?;
    if !memory.is_isolated() {
        return None;
    }
    let context = memory.context();
    if create {
        harw_runtime::prepare_project_home(context).ok()?;
    }
    let jobs = JobStore::new(&harw_runtime::job_store_root(context)?);
    matches!(ledger_memory(home, cwd, &jobs), Ok(LedgerMemory::Part(_))).then_some(jobs)
}

/// The private goal store of work from one chat message. A goal store holds one
/// current goal, so such work never uses the goal space of its project. `None`
/// for every other goal ID. Creates nothing.
pub(crate) fn message_goal_root(jobs: &JobStore, goal_id: &str) -> Option<PathBuf> {
    let digest = goal_id.strip_prefix("message-")?;
    digest
        .parse::<ContentDigest>()
        .is_ok_and(|parsed| parsed.to_string() == digest)
        .then(|| jobs.root().join(MESSAGE_GOALS).join(goal_id))
}

fn scoped_launcher(
    home: &Path,
    profile: String,
    cwd: &Path,
    personal: bool,
) -> harw_tui::WorkDriverLauncher {
    let home = home.to_path_buf();
    let cwd = cwd.to_path_buf();
    Arc::new(move |work_id, phase| {
        validate_proposal_id(work_id.as_str())?;
        let create = phase == WorkDriverLaunchPhase::Prepare;
        let jobs = work_ledger(&home, &profile, &cwd, personal, create)?;
        match phase {
            WorkDriverLaunchPhase::Prepare => prepare(&jobs, &cwd, work_id, personal),
            WorkDriverLaunchPhase::Launch => {
                launch(&jobs, &home, &profile, &cwd, work_id, personal)
            }
        }
        .map_err(|error| withhold_part(&jobs, error))
    })
}

#[cfg(all(target_os = "linux", feature = "onion"))]
pub(crate) fn bind_personal_route(
    home: &Path,
    profile: &str,
    job: &WorkId,
    route: &crate::personal_uia_capabilities::DetachedOrigin,
) -> Result<(), String> {
    let root = harw_home::profile_dir(home, profile).map_err(|error| error.to_string())?;
    bind_personal_route_in_profile(&root, job, route)
}

#[cfg(all(target_os = "linux", feature = "onion"))]
fn bind_personal_route_in_profile(
    profile_root: &Path,
    job: &WorkId,
    route: &impl serde::Serialize,
) -> Result<(), String> {
    validate_proposal_id(job.as_str())?;
    let jobs = JobStore::new(profile_root);
    let store =
        RecordStore::<StoredJob>::create_ambient(jobs.root()).map_err(|error| error.to_string())?;
    let _lock = store
        .lock(&launch_lock_id(job))
        .map_err(|error| error.to_string())?;
    let bytes = serde_json::to_vec(route).map_err(|error| error.to_string())?;
    let prior = store
        .read_sidecar(PERSONAL_ROUTES, job.as_str())
        .map_err(|error| error.to_string())?;
    if let Some(prior) = prior {
        if prior == bytes {
            return Ok(());
        }
        return Err("WorkDriver personal origin cannot be rebound.".into());
    }
    if store
        .read_sidecar(LAUNCHES, job.as_str())
        .map_err(|error| error.to_string())?
        .is_some()
    {
        return Err("WorkDriver approval already belongs to a non-personal launch.".into());
    }
    match jobs.get(job) {
        Err(SessionStoreError::JobNotFound { .. }) => {}
        Err(error) => return Err(error.to_string()),
        Ok(_) => {
            return Err("Existing WorkDriver job cannot receive a new personal origin.".into());
        }
    }
    store
        .write_sidecar_checked::<StoreError>(PERSONAL_ROUTES, job.as_str(), &bytes, || Ok(()))
        .map_err(|error| error.to_string())
}

// Approval binds the workspace before admission. Only a Ready record with
// that binding can be recovered after interruption between admit and spawn.
fn recover_ready(
    jobs: &JobStore,
    cwd: &Path,
    start: impl FnMut(&WorkId) -> Result<(), String>,
) -> Result<(), String> {
    recover_ready_matching(jobs, cwd, |_, personal| personal.is_none(), start)
}

#[cfg(all(target_os = "linux", feature = "onion"))]
pub(crate) fn recover_personal_ready(
    home: &Path,
    profile: &str,
    cwd: &Path,
    eligible: impl Fn(&WorkId, &[u8]) -> bool,
) -> Result<(), String> {
    let jobs = work_ledger(home, profile, cwd, true, false)?;
    // This path starts workers without the capped launcher.
    if let Err(error) = crate::lifecycle::cap_home_logs(home) {
        tracing::warn!(error = ?error.kind(), "work_driver.log_cap_failed");
    }
    recover_ready_matching(
        &jobs,
        cwd,
        |id, personal| personal.is_some_and(|bytes| eligible(id, bytes)),
        |id| launch(&jobs, home, profile, cwd, id, true),
    )
}

fn recover_ready_matching(
    jobs: &JobStore,
    cwd: &Path,
    eligible: impl Fn(&WorkId, Option<&[u8]>) -> bool,
    mut start: impl FnMut(&WorkId) -> Result<(), String>,
) -> Result<(), String> {
    let Some(metadata) = RecordStore::<StoredJob>::open_existing_ambient(jobs.root())
        .map_err(|error| error.to_string())?
    else {
        return Ok(());
    };
    let records = metadata
        .list_all(|record| {
            matches!(record.job.state, JobState::Ready | JobState::Running)
                && harw_ops::work_driver::is_work_driver_job(record)
                && validate_proposal_id(record.job.id.as_str()).is_ok()
        })
        .map_err(|error| error.to_string())?;
    let mut interrupted = Vec::new();
    for record in records {
        let id = &record.job.id;
        let Ok(route) = require_launch_binding(&metadata, cwd, id) else {
            continue;
        };
        if check_local_record(&record, cwd, route.as_deref()).is_err()
            || !eligible(id, route.as_deref())
        {
            continue;
        }
        if record.job.state == JobState::Running {
            if let Some(lease) = record.lease.as_ref()
                && harw_job_runtime::lanes::profile::abandoned_charge(jobs.root(), &record)
                    .map_err(|error| error.to_string())?
            {
                interrupted.push((lease.expires_at, record, route));
            }
            continue;
        }
        if require_start_budget(&record).is_ok()
            && (route.is_none() || personal_ready(jobs, &record))
            && let Err(error) = start(id)
        {
            let error = withhold_part(jobs, error);
            tracing::warn!(%id, %error, "could not recover a local WorkDriver launch");
        }
    }
    // This one-shot recovery thread is separate from the TUI and its
    // resume factory. Start Ready candidates first, then wait at most one
    // lease window for abandoned attempts. No lock is held during sleep.
    interrupted.sort_by_key(|(expiry, _, _)| *expiry);
    let began = Instant::now();
    let window = Duration::from_secs(crate::job_worker::LEASE_TTL_SECONDS.unsigned_abs());
    for (expiry, observed, route) in interrupted {
        let wait =
            Duration::try_from(expiry.duration_since(jiff::Timestamp::now())).unwrap_or_default();
        if wait > window.saturating_sub(began.elapsed()) {
            continue;
        }
        std::thread::sleep(wait);
        let id = &observed.job.id;
        if !harw_job_runtime::lanes::profile::abandoned_charge(jobs.root(), &observed)
            .map_err(|error| error.to_string())?
            || require_launch_binding(&metadata, cwd, id).ok().as_ref() != Some(&route)
            || !eligible(id, route.as_deref())
            || !jobs
                .reconcile_expired_exact(&observed)
                .map_err(|error| error.to_string())?
        {
            continue;
        }
        let recovered = jobs.get(id).map_err(|error| error.to_string())?;
        if recovered.job.state == JobState::Ready
            && route.is_none()
            && check_local_record(&recovered, cwd, None).is_ok()
            && require_start_budget(&recovered).is_ok()
            && let Err(error) = start(id)
        {
            let error = withhold_part(jobs, error);
            tracing::warn!(%id, %error, "could not retry an interrupted WorkDriver");
        }
    }
    Ok(())
}

fn prepare(jobs: &JobStore, cwd: &Path, work_id: &WorkId, personal: bool) -> Result<(), String> {
    let metadata =
        RecordStore::<StoredJob>::create_ambient(jobs.root()).map_err(|error| error.to_string())?;
    let _lock = metadata
        .lock(&launch_lock_id(work_id))
        .map_err(|error| error.to_string())?;
    let route = metadata
        .read_sidecar(PERSONAL_ROUTES, work_id.as_str())
        .map_err(|error| error.to_string())?;
    if route.is_some() != personal {
        return Err("WorkDriver approval belongs to a different launch authority.".into());
    }
    let binding = launch_binding(cwd, route.as_deref());
    if let Some(existing) = metadata
        .read_sidecar(LAUNCHES, work_id.as_str())
        .map_err(|error| error.to_string())?
    {
        return if existing == binding {
            Ok(())
        } else {
            Err("the approved WorkDriver launch belongs to another workspace".to_owned())
        };
    }
    match jobs.get(work_id) {
        Err(SessionStoreError::JobNotFound { .. }) => {}
        Err(error) => return Err(error.to_string()),
        Ok(_) => {
            return Err("an existing WorkDriver job cannot be rebound to a workspace".to_owned());
        }
    }
    metadata
        .write_sidecar_checked::<StoreError>(LAUNCHES, work_id.as_str(), &binding, || Ok(()))
        .map_err(|error| error.to_string())
}

fn launch(
    jobs: &JobStore,
    home: &Path,
    profile: &str,
    cwd: &Path,
    work_id: &WorkId,
    personal: bool,
) -> Result<(), String> {
    let metadata = launch_store(jobs)?;
    let route = require_launch_binding(&metadata, cwd, work_id)?;
    if route.is_some() != personal {
        return Err("WorkDriver approval belongs to a different launch authority.".into());
    }
    let record = jobs.get(work_id).map_err(|error| error.to_string())?;
    check_local_record(&record, cwd, route.as_deref())?;
    if record.job.state != JobState::Ready {
        return Ok(());
    }
    require_start_budget(&record)?;
    if personal && !personal_ready(jobs, &record) {
        return Err("Personal WorkDriver launch is no longer ready.".into());
    }
    // The child acquires the same lock for its lifetime. Skip an existing
    // worker on TUI reopen, even while it waits on profile lane ownership.
    match metadata.lock(&launch_lock_id(work_id)) {
        Ok(probe) => drop(probe),
        Err(StoreError::Contended { .. }) => return Ok(()),
        Err(error) => return Err(error.to_string()),
    }
    // Report a job which can never fit before starting a process for it.
    #[cfg(all(target_os = "linux", feature = "onion"))]
    if let Some(owner) = budget_owner(jobs, route.as_deref())? {
        owner.preflight(&record)?;
    }

    let log_path = harw_home::paths::logs_dir(home).join("work-driver.log");
    let log = open_worker_log(&log_path)?;
    let mut child = spawn_local_work_driver(home, profile, cwd, work_id, log)
        .map_err(|error| format!("could not start WorkDriver: {error}"))?;
    std::thread::sleep(STARTUP_PROBE);
    match child.try_wait() {
        Ok(Some(status)) if status.success() => return Ok(()),
        Ok(Some(status)) => {
            return Err(format!(
                "WorkDriver exited during startup ({status}). Log: {}",
                log_path.display(),
            ));
        }
        _ => {}
    }
    // Reap while the TUI is alive. Dropping the handle does not stop the child;
    // on TUI exit the detached process is reparented and continues normally.
    if let Err(error) = std::thread::Builder::new()
        .name("harw-workdriver-reaper".to_owned())
        .spawn(move || {
            if let Err(error) = child.wait() {
                tracing::debug!(%error, "could not reap local WorkDriver process");
            }
        })
    {
        tracing::warn!(%error, "WorkDriver started but its local reaper could not be registered");
    }
    Ok(())
}

pub(crate) fn run_detached(home: Option<PathBuf>, raw_work_id: &str) -> Result<(), String> {
    let work_id = validate_proposal_id(raw_work_id)?;
    let home = crate::home::resolve_home(home)?;
    let cwd = std::env::current_dir()
        .and_then(std::fs::canonicalize)
        .map_err(|error| error.to_string())?;
    let profile = harw_home::active_profile_name(&home);
    let jobs = Arc::new(work_ledger(&home, &profile, &cwd, false, false)?);
    run_detached_in(home, cwd, Arc::clone(&jobs), work_id)
        .map_err(|error| withhold_part(&jobs, error))
}

fn run_detached_in(
    home: PathBuf,
    cwd: PathBuf,
    jobs: Arc<JobStore>,
    work_id: WorkId,
) -> Result<(), String> {
    let metadata = launch_store(&jobs)?;
    // The local owner lock suppresses duplicate subprocesses for this ID.
    // The actual job claim remains fenced even against another worker that
    // doesn't use this launcher (for example one attached to `harw serve`).
    let _owner = match metadata.lock(&launch_lock_id(&work_id)) {
        Ok(lock) => lock,
        Err(StoreError::Contended { .. }) => return Ok(()),
        Err(error) => return Err(error.to_string()),
    };
    let personal_route = require_launch_binding(&metadata, &cwd, &work_id)?;
    if personal_route.is_some() && is_part_ledger(&jobs) {
        return Err("Personal WorkDriver jobs do not run in an isolated project.".to_owned());
    }
    drive_detached(
        &jobs,
        &cwd,
        &work_id,
        personal_route.as_deref(),
        |record, owner, launch| {
            run_detached_claim(
                home.clone(),
                cwd.clone(),
                Arc::clone(&jobs),
                record,
                owner,
                launch,
                personal_route.as_deref(),
            )
        },
        std::thread::sleep,
    )
}

pub(crate) fn remaining_wall(record: &StoredJob) -> Duration {
    remaining_wall_at(record, jiff::Timestamp::now())
}

pub(crate) fn require_start_budget(record: &StoredJob) -> Result<(), String> {
    harw_ops::work_driver::start_budget_at(record, jiff::Timestamp::now()).map_err(str::to_owned)
}

/// The private child keeps only its per-job launch lock while paused. The
/// profile permit, provider, runtime and worker resources all belong to one
/// invocation of `run`. A separate gateway can release the same durable row.
fn drive_detached(
    jobs: &JobStore,
    cwd: &Path,
    work_id: &WorkId,
    route: Option<&[u8]>,
    mut run: impl FnMut(StoredJob, RecordLock, DetachedLaunch) -> Result<(), String>,
    mut wait: impl FnMut(Duration),
) -> Result<(), String> {
    let mut parked = None;
    let mut deadline = None;
    let mut waiting: Option<StoredJob> = None;
    loop {
        let record = jobs.get(work_id).map_err(|error| error.to_string())?;
        // A stop or another worker winning the claim ends this local wait.
        // A stop followed immediately by /retry must not silently replace
        // this process's admission with the next Ready generation.
        if record.job.state != JobState::Ready
            && !(route.is_some() && parked.is_some() && record.job.state == JobState::Blocked)
        {
            return Ok(());
        }
        if waiting.take().is_some_and(|prior| prior != record) {
            return Err("WorkDriver Ready record changed during backoff.".into());
        }
        if require_launch_binding(&launch_store(jobs)?, cwd, work_id)?.as_deref() != route {
            return Err("WorkDriver launch changed during backoff.".into());
        }
        check_local_record(&record, cwd, route)?;
        require_start_budget(&record)?;
        // Waiting for an older profile owner or a future not_before is
        // part of the original wall budget, including every continuation.
        let now = Instant::now();
        let wall = remaining_wall(&record);
        let until = deadline.get_or_insert_with(|| now.checked_add(wall).unwrap_or(now));
        let left = until.saturating_duration_since(now).min(wall);
        if left.is_zero() {
            return Err("WorkDriver wait exceeded the original wall budget.".into());
        }
        let delay = OWNER_CHECK.min(left);
        if route.is_some() {
            if let Some(fence) = parked {
                if record.lease_epoch != fence || record.job.attempts != 0 {
                    return Ok(());
                }
                // A legacy writer could publish Ready before its approval.
                // Waiting never authorizes a missing or stale decision.
                let publishing = record.job.state == JobState::Ready
                    && jobs
                        .get_approval(work_id)
                        .map_err(|error| error.to_string())?
                        .is_none_or(|approval| approval.revision < record.revision);
                if record.job.state == JobState::Blocked {
                    jobs.work_driver_pause(&record)
                        .map_err(|error| error.to_string())?
                        .ok_or("WorkDriver has no current pause checkpoint.")?;
                    wait(left.min(Duration::from_secs(1)));
                    continue;
                }
                if publishing {
                    waiting = Some(record);
                    wait(left.min(Duration::from_secs(1)));
                    continue;
                }
            }
        }
        if record.not_before <= jiff::Timestamp::now()
            && let Some(owner) = try_worker_share(jobs)?
        {
            let launch = DetachedLaunch::capture(work_id, cwd, route);
            launch.check(jobs, cwd, &record)?;
            parked = record.lease_epoch.checked_add(1);
            run(record, owner, launch)?;
            if route.is_none() || parked.is_none() {
                return Ok(());
            }
            // Only a durably parked round can wait. A setup failure before
            // the first round has no continuation to release.
            let state = read_state_sidecar(jobs, work_id).map_err(|error| error.to_string())?;
            if !state.is_some_and(|s| s.work_id == *work_id && s.paused_lease_epoch == parked) {
                return Ok(());
            }
        } else {
            waiting = Some(record);
            wait(delay);
        }
    }
}

/// Owner of the shared budget for a personal job. `None` for ordinary jobs
/// and without any budget directory. The route is bound to the launch.
#[cfg(all(target_os = "linux", feature = "onion"))]
fn budget_owner(
    jobs: &JobStore,
    route: Option<&[u8]>,
) -> Result<Option<crate::personal_uia_budget::WorkOwner>, String> {
    let Some(route) = route else {
        return Ok(None);
    };
    let profile = jobs.root().parent().ok_or("Invalid active job profile.")?;
    crate::personal_uia_budget::WorkOwner::from_route(profile, route)
}

/// A personal job first waits for the owner's shared budget, before any
/// configuration, secret or lane. A paused round settles its measured part,
/// and the next round reserves only what is left.
fn run_detached_claim(
    home: PathBuf,
    cwd: PathBuf,
    jobs: Arc<JobStore>,
    record: StoredJob,
    profile_owner: RecordLock,
    launch: DetachedLaunch,
    personal_route: Option<&[u8]>,
) -> Result<(), String> {
    #[cfg(all(target_os = "linux", feature = "onion"))]
    if let Some(owner) = budget_owner(&jobs, personal_route)? {
        let current = || launch.check(&jobs, &cwd, &record);
        let budget = match owner.admit(&jobs, &record, current) {
            Ok(budget) => budget,
            // The exact job was cancelled or claimed in the meantime.
            Err(_)
                if jobs
                    .get(&record.job.id)
                    .is_ok_and(|row| row.job.state != JobState::Ready) =>
            {
                return Ok(());
            }
            Err(error) => return Err(error),
        };
        let result = run_admitted_claim(
            home,
            cwd,
            Arc::clone(&jobs),
            record,
            profile_owner,
            launch,
            personal_route,
        );
        if let Some(permit) = budget {
            permit.settle(&jobs);
        }
        return result;
    }
    run_admitted_claim(
        home,
        cwd,
        jobs,
        record,
        profile_owner,
        launch,
        personal_route,
    )
}

fn run_admitted_claim(
    home: PathBuf,
    cwd: PathBuf,
    jobs: Arc<JobStore>,
    record: StoredJob,
    profile_owner: RecordLock,
    launch: DetachedLaunch,
    personal_route: Option<&[u8]>,
) -> Result<(), String> {
    // The ledger alone decides whether the job works in a part.
    let part = match ledger_memory(&home, &cwd, &jobs)? {
        LedgerMemory::Part(part) => Some(part),
        LedgerMemory::Profile => None,
    };
    let options = JobWorkerOptions::for_profile(&home, &jobs)?;
    harw_job_runtime::lanes::profile::read_limits_checked(jobs.root())
        .map_err(|error| error.to_string())?;
    let spec = crate::runtime_entry::runtime_spec(
        EntryKind::Tui,
        &home,
        &cwd,
        crate::runtime_entry::local_principal(IngressSurface::Tui),
    );
    let (config, _) = harw_runtime::load_config(&spec).map_err(|error| error.to_string())?;
    let plan_config = crate::plan_tool_config_from_section(&config.harness.tools.plan)?;
    if !plan_config.enabled || !plan_config.persist {
        return Err("detached WorkDriver requires persisted plan and goal stores".to_owned());
    }
    let markers = config
        .harness
        .project_root_markers
        .as_deref()
        .unwrap_or(&[]);
    let project =
        harw_home::project::discover_project(&cwd, markers).map_err(|error| error.to_string())?;
    if project.root != cwd {
        return Err("the configured project root changed since the WorkDriver approval".to_owned());
    }
    let plans = match &part {
        Some(part) => {
            crate::build_plan_home_services(&plan_config, &part.context.project_home, &cwd)?
        }
        None => crate::build_plan_worker_services(&plan_config, &project, &cwd)?,
    };
    // Owner admission and configuration can outlive a stop or a remaining
    // budget. Check again before opening either credential/provider route.
    launch.check(&jobs, &cwd, &record)?;
    let provider: Arc<dyn ModelProvider> = match personal_route {
        None => {
            let resolver = crate::runtime_entry::configured_secret_resolver(&home, &config)?;
            harw_provider_http::build_provider_with_home(
                &config,
                &home,
                resolver
                    .as_deref()
                    .map(|resolver| resolver as &dyn harw_runtime::SecretResolver),
            )
            .map_err(|error| format!("could not construct configured model provider: {error}"))?
            .into()
        }
        #[cfg(all(target_os = "linux", feature = "onion"))]
        Some(bytes) => crate::personal_uia_capabilities::build_detached_provider(
            &home,
            &cwd,
            &record.job.id,
            &config,
            bytes,
        )?,
        #[cfg(not(all(target_os = "linux", feature = "onion")))]
        Some(_) => return Err("This build cannot verify the WorkDriver personal origin.".into()),
    };
    let transcript_root = if part.is_some() {
        // The transcript store finds the part through the session's binding.
        crate::runtime_entry::profile_sessions_root(&home)?
    } else {
        let root = jobs.root().join("transcripts");
        std::fs::create_dir_all(&root).map_err(|error| error.to_string())?;
        root
    };
    let verify_runner = crate::verify_sandbox::build(&home, &cwd);
    let context = Arc::new(JobWorkerContext {
        transcript_root,
        configured_submitters: Arc::new(BTreeSet::new()),
        runtime_root: Some(JobRuntimeRoot { home, cwd }),
        knowledge: None,
        verify_runner,
    });
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| error.to_string())?;
    runtime.block_on(run_admitted_work_driver(
        jobs,
        provider,
        plans,
        context,
        record,
        options,
        profile_owner,
        launch,
    ))
}

fn validate_proposal_id(raw: &str) -> Result<WorkId, String> {
    raw.strip_prefix("work-driver-")
        .and_then(|digest| digest.parse::<ContentDigest>().ok())
        .map(|digest| WorkId::from_str(format!("work-driver-{digest}")))
        .filter(|id| id.as_str() == raw)
        .ok_or_else(|| "invalid local WorkDriver proposal ID".to_owned())
}

fn launch_store(jobs: &JobStore) -> Result<RecordStore<StoredJob>, String> {
    RecordStore::open_existing_ambient(jobs.root())
        .map_err(|error| error.to_string())?
        .ok_or_else(|| "approved WorkDriver job store is unavailable".to_owned())
}

/// Old consumers hold the barrier exclusively. Modern consumers coordinate
/// through profile admission while excluding that obsolete protocol.
fn try_worker_share(jobs: &JobStore) -> Result<Option<RecordLock>, String> {
    let store = launch_store(jobs)?;
    match store.lock_shared(WORKER_OWNER) {
        Ok(lock) => Ok(Some(lock)),
        Err(StoreError::Contended { .. }) => Ok(None),
        Err(error) => Err(format!("could not enter profile worker barrier: {error}")),
    }
}

/// Simulate a v1 worker for the mixed-version process fixtures.
#[cfg(test)]
pub(crate) fn try_worker_owner(jobs: &JobStore) -> Result<Option<RecordLock>, String> {
    let store =
        RecordStore::<StoredJob>::create_ambient(jobs.root()).map_err(|error| error.to_string())?;
    match store.lock(WORKER_OWNER) {
        Ok(lock) => Ok(Some(lock)),
        Err(StoreError::Contended { .. }) => Ok(None),
        Err(error) => Err(format!(
            "could not reserve the profile worker owner: {error}"
        )),
    }
}

/// Keep the profile poll and the final locked claim on the same rules
/// for distinguishing direct jobs from interrupted personal launches.
pub(crate) fn serve_can_claim(jobs: &JobStore, cwd: Option<&Path>, work_id: &WorkId) -> bool {
    let canonical = cwd.and_then(|path| std::fs::canonicalize(path).ok());
    match jobs.work_driver_ready_for_serve(work_id, canonical.as_deref()) {
        Ok(true) => true,
        Ok(false) => wrapped_run_ready_for_serve(jobs, canonical.as_deref(), work_id),
        Err(error) => {
            let error = withhold_part(jobs, error);
            tracing::debug!(%work_id, %error, "could not validate the WorkDriver workspace binding");
            false
        }
    }
}

// The store knows only the plain kind. A run with released sources follows the
// same rules on the run it contains: ordinary, and either prepared for exactly
// this workspace or never prepared at all.
fn wrapped_run_ready_for_serve(jobs: &JobStore, cwd: Option<&Path>, work_id: &WorkId) -> bool {
    let Ok(row) = jobs.get(work_id) else {
        return false;
    };
    let Ok((run, Some(_))) = effective_job(&row) else {
        return false;
    };
    if run.job.state != JobState::Ready
        || !harw_ops::work_driver::is_work_driver_job(&run)
        || !jobs.is_ordinary_profile_job(&run).unwrap_or(false)
    {
        return false;
    }
    match jobs.work_driver_launch_digest(work_id) {
        Ok(Some(_)) => {
            has_admitted_launch(&run)
                && cwd.is_some_and(|cwd| {
                    jobs.prepared_local_work_driver(work_id, cwd)
                        .unwrap_or(false)
                })
        }
        Ok(None) => !has_admitted_launch(&run),
        Err(_) => false,
    }
}

/// LIVE reads share the launcher's immutable scope check. A missing or
/// damaged workspace binding conveys no visibility, even for an ordinary
/// job with no Personal UIA sidecar.
pub(crate) fn ordinary_activity_matches(jobs: &JobStore, cwd: &Path, work_id: &WorkId) -> bool {
    if validate_proposal_id(work_id.as_str()).is_err() {
        return false;
    }
    launch_store(jobs)
        .and_then(|store| require_launch_binding(&store, cwd, work_id))
        .is_ok_and(|route| route.is_none())
}

#[cfg(all(target_os = "linux", feature = "onion"))]
pub(crate) fn personal_activity_route(
    jobs: &JobStore,
    cwd: &Path,
    work_id: &WorkId,
) -> Option<Vec<u8>> {
    let store = launch_store(jobs).ok()?;
    require_launch_binding(&store, cwd, work_id).ok().flatten()
}

/// Read the two immutable personal launch records without taking the launcher
/// lock, which the detached worker may hold throughout the run.
#[cfg(all(target_os = "linux", feature = "onion"))]
pub(crate) fn personal_activity_binding(
    jobs: &JobStore,
    work_id: &WorkId,
) -> Result<(Vec<u8>, Vec<u8>), String> {
    validate_proposal_id(work_id.as_str())?;
    let store = launch_store(jobs)?;
    let read = |name| {
        store
            .read_sidecar(name, work_id.as_str())
            .map_err(|error| error.to_string())?
            .ok_or_else(|| "No approved personal WorkDriver launch.".to_owned())
    };
    let origin = read(PERSONAL_ROUTES)?;
    let binding = read(LAUNCHES)?;
    if binding.len() != 64 || binding[32..] != ContentDigest::of(&origin).as_bytes()[..] {
        return Err("The personal WorkDriver origin does not match the launch.".into());
    }
    Ok((origin, binding))
}

fn require_launch_binding(
    metadata: &RecordStore<StoredJob>,
    cwd: &Path,
    work_id: &WorkId,
) -> Result<Option<Vec<u8>>, String> {
    let route = metadata
        .read_sidecar(PERSONAL_ROUTES, work_id.as_str())
        .map_err(|error| error.to_string())?;
    let binding = metadata
        .read_sidecar(LAUNCHES, work_id.as_str())
        .map_err(|error| error.to_string())?;
    if binding.as_deref() != Some(launch_binding(cwd, route.as_deref()).as_slice()) {
        return Err("no approved local launch in this workspace".to_owned());
    }
    Ok(route)
}

fn launch_binding(cwd: &Path, route: Option<&[u8]>) -> Vec<u8> {
    let mut binding = workspace_digest(cwd).as_bytes().to_vec();
    if let Some(route) = route {
        binding.extend_from_slice(ContentDigest::of(route).as_bytes());
    }
    binding
}

/// Recheck the approved workspace and origin during a live model turn.
/// A lost sidecar cannot turn a prepared job into a direct launch.
pub(crate) fn require_active_binding(
    jobs: &JobStore,
    cwd: &Path,
    row: &StoredJob,
    personal: bool,
) -> Result<(), String> {
    let metadata = launch_store(jobs)?;
    let route = require_launch_binding(&metadata, cwd, &row.job.id)?;
    if route.is_some() != personal {
        return Err("WorkDriver launch authority changed.".into());
    }
    check_local_record(row, cwd, route.as_deref())
}

/// Binds the provider selected before lane setup to the launch that must
/// still be present immediately before the exact job claim.
pub(crate) struct DetachedLaunch {
    work: WorkId,
    binding: ContentDigest,
    pub(crate) model_route: WorkDriverModelRoute,
}

impl DetachedLaunch {
    fn capture(work: &WorkId, cwd: &Path, route: Option<&[u8]>) -> Self {
        Self {
            work: work.clone(),
            binding: ContentDigest::of(&launch_binding(cwd, route)),
            model_route: if route.is_some() {
                WorkDriverModelRoute::PersonalCatalog
            } else {
                WorkDriverModelRoute::Configured
            },
        }
    }

    pub(crate) fn check(
        &self,
        jobs: &JobStore,
        cwd: &Path,
        expected: &StoredJob,
    ) -> Result<(), String> {
        let metadata = launch_store(jobs)?;
        let route = require_launch_binding(&metadata, cwd, &self.work)?;
        if self.work != expected.job.id
            || self.binding != ContentDigest::of(&launch_binding(cwd, route.as_deref()))
        {
            return Err("WorkDriver launch changed while waiting".into());
        }
        check_local_record(expected, cwd, route.as_deref())?;
        if expected.job.state != JobState::Ready
            || expected.lease.is_some()
            || expected.cancellation.is_some()
            || expected.completion.is_some()
            || expected.not_before > jiff::Timestamp::now()
            || jobs.get(&self.work).map_err(|error| error.to_string())? != *expected
        {
            return Err("WorkDriver claim no longer matches the admitted Ready record.".into());
        }
        require_start_budget(expected)?;
        if route.is_some() && !personal_ready(jobs, expected) {
            return Err("Personal WorkDriver launch is no longer ready.".into());
        }
        Ok(())
    }
}

fn personal_ready(jobs: &JobStore, row: &StoredJob) -> bool {
    if row.job.state != JobState::Ready
        || row.lease.is_some()
        || row.job.attempts != 0
        || row.job.retry.max_attempts != 1
        || row.completion.is_some()
        || row.cancellation.is_some()
        || remaining_wall(row).is_zero()
    {
        return false;
    }
    match read_state_sidecar(jobs, &row.job.id) {
        Ok(None) => row.lease_epoch == 0,
        Ok(Some(state)) => released_pause(jobs, row, &state).is_some(),
        Err(_) => false,
    }
}

/// Check the same release before mounting a provider and under the new
/// live claim. Heartbeats may have advanced the revision after that claim.
pub(crate) fn released_pause(
    jobs: &JobStore,
    row: &StoredJob,
    state: &WorkDriverState,
) -> Option<JobApproval> {
    let fence = state.paused_lease_epoch?;
    if fence == 0
        || row.job.attempts != 0
        || row.cancellation.is_some()
        || row.completion.is_some()
        || remaining_wall(row).is_zero()
        || state.schema_version != WORK_DRIVER_STATE_SCHEMA_VERSION
        || state.work_id != row.job.id
        || state.updated_at < row.submitted_at
    {
        return None;
    }
    let release = jobs.get_approval(&row.job.id).ok()??;
    if release.work_id != row.job.id
        || release.unblocked_lease_epoch != Some(fence)
        || !matches!(&release.approved_by, ApprovalActor::Operator { .. })
        || release.approved_at < state.updated_at
        || release.revision < fence.checked_mul(3)?
    {
        return None;
    }
    match row.job.state {
        JobState::Ready
            if row.lease_epoch == fence
                && row.revision == release.revision
                && row.job.updated_at == release.approved_at =>
        {
            Some(release)
        }
        JobState::Running
            if row.lease_epoch == fence.checked_add(1)?
                && row.revision > release.revision
                && row.lease.as_ref()?.acquired_at >= release.approved_at =>
        {
            Some(release)
        }
        _ => None,
    }
}

fn launch_lock_id(work_id: &WorkId) -> String {
    format!("local-launch-{}", work_id.as_str())
}

/// Whether the locally launched worker of a finished job has ended. Call this
/// only for a terminal job: the probe would make a starting worker give up.
/// A job that was never launched here has no proof and answers false.
#[cfg(all(target_os = "linux", feature = "onion"))]
pub(crate) fn worker_gone(jobs: &JobStore, work_id: &WorkId) -> Result<bool, String> {
    let metadata = launch_store(jobs)?;
    if metadata
        .read_sidecar(LAUNCHES, work_id.as_str())
        .map_err(|error| error.to_string())?
        .is_none()
    {
        return Ok(false);
    }
    match metadata.lock(&launch_lock_id(work_id)) {
        Ok(probe) => {
            drop(probe);
            Ok(true)
        }
        Err(StoreError::Contended { .. }) => Ok(false),
        Err(error) => Err(error.to_string()),
    }
}

pub(crate) fn check_local_record(
    record: &StoredJob,
    cwd: &Path,
    route: Option<&[u8]>,
) -> Result<(), String> {
    let sandbox =
        harw_runtime::root_sandbox(EntryKind::Tui, cwd).map_err(|error| error.to_string())?;
    let workspace = sandbox.workspace();
    let local = crate::runtime_entry::local_principal(IngressSurface::Tui);
    if !harw_ops::work_driver::is_work_driver_job(record)
        || !admitted_launch_matches(record, Some(ContentDigest::of(&launch_binding(cwd, route))))
        || record.scope.tenant() != workspace.tenant()
        || record.scope.workspace() != workspace.workspace()
        || !matches!(record.scope.submitter(), ApprovalActor::Operator { id } if id == local.id())
    {
        return Err("the approved WorkDriver job is outside the local operator scope".to_owned());
    }
    // Personal launch approval covers one attempt. Reclaiming after
    // /approve advances the lease fence with attempts still at zero.
    // /retry requeues the job for a separate attempt.
    if route.is_some() && record.job.state == JobState::Ready && record.job.attempts != 0 {
        return Err("Personal WorkDriver approval covers only the original attempt.".into());
    }
    Ok(())
}

fn open_worker_log(path: &Path) -> Result<std::fs::File, String> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|error| error.to_string())?;
    }
    #[cfg(unix)]
    let file = harw_fsutil::open_nofollow(path, harw_fsutil::OpenMode::append_create(0o600));
    #[cfg(not(unix))]
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path);
    file.map_err(|error| format!("could not open WorkDriver log {}: {error}", path.display()))
}

#[cfg(all(test, target_os = "linux"))]
pub(crate) mod real_worker_tests;

#[cfg(test)]
mod wait_tests;

#[cfg(test)]
mod tests {
    use std::process::Command;

    use super::{
        JobStore, Path, PathBuf, ordinary_activity_matches, prepare, recover_ready,
        try_worker_owner,
    };
    #[cfg(all(target_os = "linux", feature = "onion"))]
    use super::{
        PERSONAL_ROUTES, bind_personal_route_in_profile, launch_store, personal_activity_route,
        require_launch_binding, serve_can_claim,
    };
    use crate::test_support::{TestError, TestResult, ctx, some_or};
    use harw_job_runtime::{Budget, Job, JobKind, JobScope, RetryPolicy, StoredJob};
    use harw_runtime::EntryKind;
    use harw_types::{ApprovalActor, ContentDigest, IngressSurface, WorkId};
    use jiff::{SignedDuration, Timestamp};

    const CHILD_PROFILE: &str = "HARW_TEST_WORKDRIVER_OWNER_CHILD_PROFILE";
    const CHILD_EXPECTS_LOCK: &str = "HARW_TEST_WORKDRIVER_OWNER_CHILD_EXPECTS_LOCK";
    const CHILD_CHECKED: &str = "workdriver owner child checked the profile lock";
    const TEST_NAME: &str =
        "chat_work_driver::tests::profile_worker_owner_is_exclusive_across_processes";

    #[cfg(all(target_os = "linux", feature = "onion"))]
    #[test]
    fn personal_origin_is_prepared_and_recovered_in_the_exact_job_store() -> TestResult {
        let temp = tempfile::tempdir().map_err(ctx("fixture profile"))?;
        let root = temp
            .path()
            .canonicalize()
            .map_err(ctx("canonical profile"))?;
        let jobs = JobStore::new(&root);
        let id = WorkId::from_str(format!(
            "work-driver-{}",
            ContentDigest::of(b"personal approved job")
        ));
        let route = serde_json::json!({"origin": "exact Personal UIA fixture"});
        let ordinary = WorkId::from_str("ordinary-workdriver-fixture");
        bind_personal_route_in_profile(&root, &id, &route).map_err(TestError::Unexpected)?;
        assert!(!root.join(PERSONAL_ROUTES).exists());
        assert!(prepare(&jobs, &root, &id, false).is_err());
        prepare(&jobs, &root, &id, true).map_err(TestError::Unexpected)?;
        let metadata = launch_store(&jobs).map_err(TestError::Unexpected)?;
        let encoded = serde_json::to_vec(&route).map_err(ctx("route encoding"))?;
        assert_eq!(
            require_launch_binding(&metadata, &root, &id).map_err(TestError::Unexpected)?,
            Some(encoded.clone()),
        );
        assert!(!ordinary_activity_matches(&jobs, &root, &id));
        assert!(!ordinary_activity_matches(&jobs, &root, &ordinary));
        assert_eq!(personal_activity_route(&jobs, &root, &id), Some(encoded));
        assert!(personal_activity_route(&jobs, &root, &ordinary).is_none());
        assert!(personal_activity_route(&jobs, &root.join("other-workspace"), &id).is_none());
        assert!(!serve_can_claim(&jobs, Some(&root), &id));
        assert!(
            bind_personal_route_in_profile(&root, &id, &serde_json::json!({"origin": "changed"}))
                .is_err()
        );
        Ok(())
    }

    #[cfg(all(target_os = "linux", feature = "onion"))]
    #[test]
    fn personal_recovery_shortens_an_oversized_log() -> TestResult {
        use crate::runtime_entry::memory_fixture::World;

        let world = World::new()?;
        let shop = world.folder("shop")?;
        let logs = harw_home::paths::logs_dir(&world.home);
        std::fs::create_dir_all(&logs).map_err(ctx("create logs"))?;
        let log = logs.join("work-driver.log");
        let oversized = 8 * 1024 * 1024 + 1;
        std::fs::File::create(&log)
            .and_then(|file| file.set_len(oversized))
            .map_err(ctx("write log"))?;
        super::recover_personal_ready(&world.home, "default", &shop, |_, _| false)
            .map_err(TestError::Unexpected)?;
        let size = std::fs::metadata(&log).map_err(ctx("log size"))?.len();
        assert!(size < oversized);
        Ok(())
    }

    #[test]
    fn only_an_exact_message_goal_has_a_private_store() {
        let jobs = JobStore::new(Path::new("/fixture-profile"));
        let digest = ContentDigest::of(b"message request").to_string();
        let goal = format!("message-{digest}");
        assert_eq!(
            super::message_goal_root(&jobs, &goal),
            Some(jobs.root().join("personal-goals").join(&goal))
        );
        for other in [
            "default".to_owned(),
            digest.clone(),
            "message-".to_owned(),
            "message-../x".to_owned(),
            format!("message-{}", "A".repeat(64)),
            format!("message-{}", &digest[1..]),
            format!("message-{digest}0"),
            format!("message-{digest}/x"),
        ] {
            assert_eq!(super::message_goal_root(&jobs, &other), None, "{other}");
        }
    }

    #[test]
    fn ordinary_live_activity_needs_the_approved_workspace_in_a_shared_profile() -> TestResult {
        let temp = tempfile::tempdir().map_err(ctx("shared profile"))?;
        let root = temp.path().canonicalize().map_err(ctx("canonical root"))?;
        let first = root.join("first");
        let second = root.join("second");
        std::fs::create_dir(&first).map_err(ctx("first project"))?;
        std::fs::create_dir(&second).map_err(ctx("second project"))?;
        let jobs = JobStore::new(&root);
        let work = WorkId::from_str(format!(
            "work-driver-{}",
            ContentDigest::of(b"ordinary project work")
        ));

        assert!(!ordinary_activity_matches(&jobs, &first, &work));
        prepare(&jobs, &first, &work, false).map_err(TestError::Unexpected)?;
        assert!(ordinary_activity_matches(&jobs, &first, &work));
        assert!(!ordinary_activity_matches(&jobs, &second, &work));
        assert!(prepare(&jobs, &second, &work, false).is_err());
        let reopened = JobStore::new(&root);
        assert!(ordinary_activity_matches(&reopened, &first, &work));
        assert!(!ordinary_activity_matches(&reopened, &second, &work));
        assert!(
            reopened
                .prepared_local_work_driver(&work, &first)
                .map_err(ctx("first"))?
        );
        assert!(
            !reopened
                .prepared_local_work_driver(&work, &second)
                .map_err(ctx("second"))?
        );
        Ok(())
    }

    #[tokio::test]
    async fn prepared_status_and_stop_require_the_same_project_and_launch_route() -> TestResult {
        use harw_operations::{OpContext, OpError, OpInput, Operation, ServiceMap};
        use harw_ops::work_driver::{
            WORK_DRIVER_JOB_KIND, WorkDriverLaunchScope, WorkDriverStatusOperation,
            WorkDriverStopOperation,
        };
        use harw_types::{SessionId, TurnId};
        use std::sync::Arc;

        let temp = tempfile::tempdir().map_err(ctx("shared profile"))?;
        let root = temp.path().canonicalize().map_err(ctx("profile"))?;
        let first = root.join("first");
        let second = root.join("second");
        std::fs::create_dir(&first).map_err(ctx("first project"))?;
        std::fs::create_dir(&second).map_err(ctx("second project"))?;
        let jobs = Arc::new(JobStore::new(&root));
        let sandbox = |path: &Path| harw_runtime::root_sandbox(EntryKind::Tui, path);
        let one = sandbox(&first).map_err(ctx("first sandbox"))?;
        let two = sandbox(&second).map_err(ctx("second sandbox"))?;
        assert_eq!(one.workspace().reference(), two.workspace().reference());
        assert_ne!(
            one.workspace().canonical_root(),
            two.workspace().canonical_root()
        );
        let actor = crate::runtime_entry::local_principal(IngressSurface::Tui);
        let id = |seed: &[u8]| WorkId::from_str(format!("work-driver-{}", ContentDigest::of(seed)));
        let ordinary = id(b"ordinary");
        let personal = id(b"personal");
        let partial = id(b"partial");
        let other_owner = id(b"other-owner");
        let direct = id(b"manual");
        prepare(&jobs, &first, &ordinary, false).map_err(TestError::Unexpected)?;
        prepare(&jobs, &first, &other_owner, false).map_err(TestError::Unexpected)?;
        let metadata = super::launch_store(&jobs).map_err(TestError::Unexpected)?;
        for work in [&personal, &partial] {
            metadata
                .write_sidecar(super::PERSONAL_ROUTES, work.as_str(), b"fixture origin")
                .map_err(ctx("origin"))?;
        }
        prepare(&jobs, &first, &personal, true).map_err(TestError::Unexpected)?;
        for work in [&ordinary, &personal, &partial, &other_owner, &direct] {
            let now = Timestamp::now();
            let delay = SignedDuration::from_secs(1);
            let mut job = Job::new(
                work.clone(),
                JobKind::Custom(WORK_DRIVER_JOB_KIND.to_owned()),
                Budget::unbounded(),
                RetryPolicy::try_new(1, delay, 1.0, delay).map_err(ctx("retry"))?,
                now,
            );
            job.mark_ready(now).map_err(ctx("ready"))?;
            let owner = if work == &other_owner {
                "other"
            } else {
                actor.id()
            };
            jobs.admit(&StoredJob {
                job,
                scope: JobScope::new(
                    one.workspace().tenant().clone(),
                    one.workspace().workspace().clone(),
                    ApprovalActor::Operator {
                        id: owner.to_owned(),
                    },
                ),
                input: serde_json::json!({}),
                submitted_at: now,
                not_before: now,
                lease: None,
                lease_epoch: 0,
                completion: None,
                cancellation: None,
                revision: 0,
                trace: None,
            })
            .map_err(ctx("admit"))?;
        }

        let host =
            |root: &Path, route: Option<&'static [u8]>| -> TestResult<Arc<WorkDriverLaunchScope>> {
                let workspace = sandbox(root).map_err(ctx("host"))?.workspace().clone();
                let path = workspace.canonical_root().to_owned();
                Ok(Arc::new(WorkDriverLaunchScope::new(
                    workspace,
                    Arc::new(move |jobs, id| match route {
                        None => ordinary_activity_matches(jobs, &path, id),
                        Some(expected) => super::launch_store(jobs)
                            .and_then(|store| super::require_launch_binding(&store, &path, id))
                            .is_ok_and(|route| route.as_deref() == Some(expected)),
                    }),
                )))
            };
        let view =
            |root: &Path, scope: Option<Arc<WorkDriverLaunchScope>>| -> TestResult<OpContext> {
                let mut services = ServiceMap::new();
                services.insert(Arc::clone(&jobs));
                services.insert(actor.clone());
                if let Some(scope) = scope {
                    services.insert(scope);
                }
                Ok(OpContext::new(
                    SessionId::new(),
                    TurnId::new(),
                    sandbox(root).map_err(ctx("viewer"))?,
                    services,
                ))
            };
        let local = view(&first, Some(host(&first, None)?))?;
        let foreign = view(&second, Some(host(&second, None)?))?;
        let stale = view(&second, Some(host(&first, None)?))?;
        let catalog = view(&first, Some(host(&first, Some(b"fixture origin"))?))?;
        let other_catalog = view(&first, Some(host(&first, Some(b"different origin"))?))?;
        let unbound = view(&first, None)?;
        let args = |id: &WorkId| OpInput::model_tool(serde_json::json!({"job_id":id.as_str()}));
        let operations: [&dyn Operation; 2] =
            [&WorkDriverStatusOperation, &WorkDriverStopOperation];
        for (viewer, work) in [
            (&foreign, &ordinary),
            (&stale, &ordinary),
            (&unbound, &ordinary),
            (&local, &other_owner),
            (&local, &personal),
            (&catalog, &ordinary),
            (&other_catalog, &personal),
            (&local, &partial),
            (&catalog, &partial),
        ] {
            let before = jobs.get(work).map_err(ctx("before denial"))?;
            for operation in operations {
                let result = operation.run(viewer, args(work)).await;
                assert!(matches!(result, Err(OpError::InvalidArguments(message))
                    if message == format!("unknown work_driver job `{work}`")));
            }
            assert_eq!(jobs.get(work).map_err(ctx("after denial"))?, before);
        }
        WorkDriverStatusOperation
            .run(&unbound, args(&direct))
            .await
            .map_err(ctx("direct status without host"))?;
        for (viewer, work) in [
            (&local, &ordinary),
            (&catalog, &personal),
            (&local, &direct),
        ] {
            for operation in operations {
                operation
                    .run(viewer, args(work))
                    .await
                    .map_err(ctx("approved operation"))?;
            }
            assert_eq!(
                jobs.get(work).map_err(ctx("stopped"))?.job.state,
                super::JobState::Cancelled
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn approved_goal_and_plan_keep_their_launch_after_sidecar_loss() -> TestResult {
        use harw_operations::{OpContext, OpError, OpInput, Operation, ServiceMap};
        use harw_ops::work_driver::{
            WorkDriverCaller, WorkDriverEnqueueOperation, WorkDriverLaunchScope,
            WorkDriverRunInput, WorkDriverStatusOperation, WorkDriverStopOperation,
            proposed_starts, require_prepared_launch,
        };
        use harw_plan::{
            Criterion, FilePlanStore, Goal, GoalAction, GoalId, GoalStatus, GoalStore,
            InMemoryGoalStore, PlanAction, PlanId, PlanNodeStatus, PlanStore, PlanToolConfig,
            TaskId, VerificationStep,
        };
        use harw_types::{SessionId, TurnId};
        use std::sync::Arc;

        let temp = tempfile::tempdir().map_err(ctx("profile"))?;
        let root = temp.path().canonicalize().map_err(ctx("workspace"))?;
        let jobs = JobStore::new(&root);
        let goals: Arc<dyn GoalStore> = Arc::new(InMemoryGoalStore::default());
        let goal = Goal {
            id: GoalId::new("approved-goal"),
            revision: 0,
            statement: "Produce the fixture".into(),
            non_goals: vec![],
            invariants: vec![],
            acceptance_criteria: vec![Criterion {
                description: "The fixture exists".into(),
                verification: vec![VerificationStep::Artifact {
                    path: "proof".into(),
                }],
            }],
            constraints: vec![],
            open_questions: vec![],
            status: GoalStatus::Active,
            plan_id: None,
            plan_revision: None,
            evidence: vec![],
            created_at: harw_plan::testing::fixture_time(),
            updated_at: harw_plan::testing::fixture_time(),
            tenant: None,
        };
        goals
            .apply(GoalAction::Set { goal }, "test")
            .map_err(ctx("goal"))?;
        let plans: Arc<dyn PlanStore> = Arc::new(FilePlanStore::new(&root).map_err(ctx("plans"))?);
        for action in [
            PlanAction::Create {
                plan_id: PlanId::new("approved-plan"),
                goal: "Independent fixture".into(),
            },
            PlanAction::AddNode {
                node: harw_plan::testing::base_node("writer"),
            },
            PlanAction::SetStatus {
                id: TaskId::new("writer"),
                status: PlanNodeStatus::Ready,
                reason: None,
            },
        ] {
            plans.apply(action, "test").map_err(ctx("plan"))?;
        }
        let viewer = |personal: Option<bool>| -> TestResult<OpContext> {
            let sandbox = harw_runtime::root_sandbox(EntryKind::Tui, &root).map_err(ctx("root"))?;
            let mut services = ServiceMap::new();
            services.insert(Arc::new(JobStore::new(&root)));
            services.insert(crate::runtime_entry::local_principal(IngressSurface::Tui));
            services.insert(Arc::clone(&goals));
            services.insert(Arc::clone(&plans));
            services.insert(PlanToolConfig::enabled_defaults());
            services.insert(Arc::new(WorkDriverCaller::for_uia(None)));
            if let Some(personal) = personal {
                let path = root.clone();
                services.insert(Arc::new(WorkDriverLaunchScope::new(
                    sandbox.workspace().clone(),
                    Arc::new(move |jobs, id| {
                        super::launch_store(jobs)
                            .and_then(|store| super::require_launch_binding(&store, &path, id))
                            .is_ok_and(|route| route.is_some() == personal)
                    }),
                )));
            }
            Ok(OpContext::new(
                SessionId::new(),
                TurnId::new(),
                sandbox,
                services,
            ))
        };
        let proposals = proposed_starts(&viewer(Some(false))?).map_err(ctx("proposals"))?;
        assert_eq!(proposals.len(), 2);
        // Provision the sidecar store independently of proposal discovery order.
        super::RecordStore::<StoredJob>::create_ambient(jobs.root()).map_err(ctx("store"))?;
        for proposal in proposals {
            let id = &proposal.id;
            let personal = proposal.arguments.get("plan_target").is_some();
            let submit = || OpInput::model_tool(proposal.arguments.clone());
            let owner = viewer(Some(personal))?;
            let result = require_prepared_launch(
                id.clone(),
                WorkDriverEnqueueOperation.run(&owner, submit()),
            )
            .await;
            assert!(matches!(result, Err(OpError::NotAvailable(_))));
            if personal {
                super::launch_store(&jobs)
                    .map_err(TestError::Unexpected)?
                    .write_sidecar(super::PERSONAL_ROUTES, id.as_str(), b"fixture origin")
                    .map_err(ctx("origin"))?;
            }
            prepare(&jobs, &root, id, personal).map_err(TestError::Unexpected)?;
            let unbound = viewer(None)?;
            assert!(
                WorkDriverEnqueueOperation
                    .run(&unbound, submit())
                    .await
                    .is_err()
            );
            let mut forged = proposal.arguments.clone();
            forged["admitted_launch_digest"] = serde_json::json!(ContentDigest::of(b"forged"));
            assert!(
                WorkDriverEnqueueOperation
                    .run(&owner, OpInput::model_tool(forged))
                    .await
                    .is_err()
            );
            let result = require_prepared_launch(
                id.clone(),
                WorkDriverEnqueueOperation.run(&owner, submit()),
            )
            .await
            .map_err(ctx("admission"))?;
            let before = jobs.get(id).map_err(ctx("admitted"))?;
            assert!(WorkDriverRunInput::from_job(&before).is_ok());
            let pin = jobs.work_driver_launch_digest(id).map_err(ctx("pin"))?;
            assert!(pin.is_some());
            assert_eq!(
                before.input["admitted_launch_digest"],
                serde_json::json!(pin)
            );
            let query = || OpInput::model_tool(serde_json::json!({"job_id":id.as_str()}));
            let status = WorkDriverStatusOperation
                .run(&owner, query())
                .await
                .map_err(ctx("status"))?;
            for reply in [result, status] {
                let data = some_or(reply.data, "reply data")?;
                assert!(data["input"].get("admitted_launch_digest").is_none());
            }
            assert_eq!(super::serve_can_claim(&jobs, Some(&root), id), !personal);
            let waiting = super::DetachedLaunch::capture(
                id,
                &root,
                personal.then_some(b"fixture origin".as_slice()),
            );
            waiting
                .check(&jobs, &root, &before)
                .map_err(TestError::Unexpected)?;
            for kind in [super::LAUNCHES, super::PERSONAL_ROUTES] {
                if kind == super::LAUNCHES || personal {
                    std::fs::remove_file(jobs.root().join(kind).join(format!("{id}.json")))
                        .map_err(ctx("lose sidecar"))?;
                }
            }
            let operations: [&dyn Operation; 2] =
                [&WorkDriverStatusOperation, &WorkDriverStopOperation];
            for replaced in [false, true] {
                if replaced {
                    // A valid binding for the other lane must also be refused.
                    let metadata = super::launch_store(&jobs).map_err(TestError::Unexpected)?;
                    let route = (!personal).then_some(b"other origin".as_slice());
                    if let Some(origin) = route {
                        metadata
                            .write_sidecar(super::PERSONAL_ROUTES, id.as_str(), origin)
                            .map_err(ctx("replacement origin"))?;
                    }
                    metadata
                        .write_sidecar(
                            super::LAUNCHES,
                            id.as_str(),
                            &super::launch_binding(&root, route),
                        )
                        .map_err(ctx("replacement binding"))?;
                    assert!(super::require_launch_binding(&metadata, &root, id).is_ok());
                }
                for scope in [None, Some(false), Some(true)] {
                    let reopened = viewer(scope)?;
                    for operation in operations {
                        let outcome = operation.run(&reopened, query()).await;
                        assert!(matches!(outcome, Err(OpError::InvalidArguments(message))
                            if message == format!("unknown work_driver job `{id}`")));
                    }
                }
                assert!(!super::serve_can_claim(&jobs, Some(&root), id));
                assert!(waiting.check(&jobs, &root, &before).is_err());
                assert_eq!(jobs.get(id).map_err(ctx("preserved"))?, before);
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn recovers_only_ready_work_driver_jobs_prepared_in_this_workspace() -> TestResult {
        let temp = tempfile::tempdir().map_err(ctx("recovery profile"))?;
        let cwd = temp.path().canonicalize().map_err(ctx("workspace root"))?;
        let foreign = cwd.join("foreign");
        std::fs::create_dir(&foreign).map_err(ctx("foreign workspace"))?;
        let profile = cwd.join("profile");
        let jobs = JobStore::new(&profile);
        let sandbox = harw_runtime::root_sandbox(EntryKind::Tui, &cwd).map_err(ctx("sandbox"))?;
        let workspace = sandbox.workspace();
        let actor = crate::runtime_entry::local_principal(IngressSurface::Tui);
        let now = Timestamp::now();
        let id = |seed: &[u8]| WorkId::from_str(format!("work-driver-{}", ContentDigest::of(seed)));
        let expected = id(b"expected");
        let unprepared = id(b"manual");
        let wrong_workspace = id(b"other-root");
        let wrong_actor = id(b"other-actor");
        let not_ready = id(b"blocked");
        let other_kind = id(b"other-kind");
        let personal_ready = id(b"personal-ready");
        let personal_running = id(b"personal-running");
        let other_personal = id(b"other-personal");
        for (work_id, bound_to, submitter, ready, kind) in [
            (&expected, Some(cwd.as_path()), actor.id(), true, true),
            (&personal_ready, Some(cwd.as_path()), actor.id(), true, true),
            (
                &personal_running,
                Some(cwd.as_path()),
                actor.id(),
                true,
                true,
            ),
            (&other_personal, Some(cwd.as_path()), actor.id(), true, true),
            (&unprepared, None, actor.id(), true, true),
            (
                &wrong_workspace,
                Some(foreign.as_path()),
                actor.id(),
                true,
                true,
            ),
            (
                &wrong_actor,
                Some(cwd.as_path()),
                "someone-else",
                true,
                true,
            ),
            (&not_ready, Some(cwd.as_path()), actor.id(), false, true),
            (&other_kind, Some(cwd.as_path()), actor.id(), true, false),
        ] {
            if let Some(root) = bound_to {
                prepare(&jobs, root, work_id, false).map_err(TestError::Unexpected)?;
            }
            let mut job = Job::new(
                work_id.clone(),
                if kind {
                    JobKind::Custom(harw_ops::work_driver::WORK_DRIVER_JOB_KIND.to_owned())
                } else {
                    JobKind::Worker
                },
                Budget::unbounded(),
                RetryPolicy {
                    max_attempts: 1,
                    base_delay: SignedDuration::from_secs(1),
                    factor: 1.0,
                    max_delay: SignedDuration::from_secs(1),
                    jitter: 0.0,
                },
                now,
            );
            if ready {
                job.mark_ready(now).map_err(ctx("ready job"))?;
            }
            jobs.admit(&StoredJob {
                job,
                scope: JobScope::new(
                    workspace.tenant().clone(),
                    workspace.workspace().clone(),
                    ApprovalActor::Operator {
                        id: submitter.to_owned(),
                    },
                ),
                input: serde_json::json!({}),
                submitted_at: now,
                not_before: now,
                lease: None,
                lease_epoch: 0,
                completion: None,
                cancellation: None,
                revision: 0,
                trace: None,
            })
            .map_err(ctx("admitted recovery fixture"))?;
        }

        let metadata = super::launch_store(&jobs).map_err(TestError::Unexpected)?;
        for (id, tag) in [
            (&personal_ready, b"matching".as_slice()),
            (&personal_running, b"matching".as_slice()),
            (&other_personal, b"other".as_slice()),
        ] {
            metadata
                .write_sidecar(super::PERSONAL_ROUTES, id.as_str(), tag)
                .map_err(ctx("store fixture personal origin"))?;
            metadata
                .write_sidecar(
                    super::LAUNCHES,
                    id.as_str(),
                    &super::launch_binding(&cwd, Some(tag)),
                )
                .map_err(ctx("store fixture personal launch binding"))?;
            assert!(!super::serve_can_claim(&jobs, Some(&cwd), id));
            assert!(prepare(&jobs, &cwd, id, false).is_err());
        }
        let claim = harw_session_store::job_store::ClaimRequest {
            worker_id: "fixture-worker".into(),
            lease_ttl: SignedDuration::from_secs(60),
            now,
        };
        jobs.claim(&personal_running, &claim)
            .map_err(ctx("claim once before reopening"))?;
        assert!(jobs.claim(&personal_running, &claim).is_err());

        let mut started = Vec::new();
        recover_ready(&jobs, &cwd, |work_id| {
            started.push(work_id.clone());
            Ok(())
        })
        .map_err(TestError::Unexpected)?;
        assert_eq!(started, vec![expected]);
        let mut personal_started = Vec::new();
        super::recover_ready_matching(
            &jobs,
            &cwd,
            |_, origin| origin == Some(b"matching".as_slice()),
            |id| {
                personal_started.push(id.clone());
                Ok(())
            },
        )
        .map_err(TestError::Unexpected)?;
        assert_eq!(personal_started, vec![personal_ready.clone()]);
        check_personal_recovery_after_approval_and_retry(&profile, &cwd, &personal_ready).await?;

        // A missing personal sidecar must not turn a named launch into a
        // generic one. A replacement must match the bytes approved at Prepare.
        let missing_route = WorkId::from_str(format!(
            "work-driver-{}",
            ContentDigest::of(b"missing route")
        ));
        metadata
            .write_sidecar(
                super::LAUNCHES,
                missing_route.as_str(),
                &super::launch_binding(&cwd, Some(b"expected route")),
            )
            .map_err(ctx("store missing-route fixture"))?;
        assert!(super::require_launch_binding(&metadata, &cwd, &missing_route).is_err());
        assert!(!super::serve_can_claim(&jobs, Some(&cwd), &missing_route));
        metadata
            .write_sidecar(
                super::PERSONAL_ROUTES,
                missing_route.as_str(),
                b"replacement",
            )
            .map_err(ctx("store replaced-route fixture"))?;
        assert!(super::require_launch_binding(&metadata, &cwd, &missing_route).is_err());
        Ok(())
    }

    async fn check_personal_recovery_after_approval_and_retry(
        profile: &Path,
        cwd: &Path,
        id: &WorkId,
    ) -> TestResult {
        use harw_job_runtime::JobOutcome;
        use harw_operations::{OpContext, OpInput, Operation, ServiceMap};
        use harw_ops::{
            approve::ApproveOperation, cancel::CancelOperation, retry::RetryOperation,
            review::ReviewOperation,
        };
        use harw_session_store::{ClaimRequest, CompleteRequest};
        use harw_types::{SessionId, TurnId};
        use std::sync::Arc;

        let jobs = Arc::new(JobStore::new(profile));
        let local = |directory: &Path| -> TestResult<OpContext> {
            let sandbox =
                harw_runtime::root_sandbox(EntryKind::Tui, directory).map_err(ctx("sandbox"))?;
            let mut services = ServiceMap::new();
            services.insert(Arc::clone(&jobs));
            services.insert(harw_ops::job_authority::JobMutationScope::TenantVisible);
            services.insert(crate::runtime_entry::local_principal(IngressSurface::Tui));
            Ok(OpContext::new(
                SessionId::new(),
                TurnId::new(),
                sandbox,
                services,
            ))
        };
        let owner = local(cwd)?;
        let command = |path: &str| OpInput::command(path, vec![id.as_str().to_owned()]);
        let request = || ClaimRequest {
            worker_id: "fixture-worker".into(),
            lease_ttl: SignedDuration::from_secs(60),
            now: Timestamp::now(),
        };
        let question = format!("{}\nApprovalId: pretend\nWhich version…", "長".repeat(900));
        let pause = |claim: &harw_job_runtime::JobClaim, full: Option<&str>| -> TestResult {
            let state = serde_json::from_value(serde_json::json!({
                "schema_version": super::WORK_DRIVER_STATE_SCHEMA_VERSION,
                "work_id": id,
                "iteration": 3,
                "updated_at": Timestamp::now(),
                "paused_lease_epoch": claim.lease.epoch,
                "paused_question": full,
                "workers": [{
                    "worker_id": "waiting-worker",
                    "scope": {"id": "test", "summary": "private scope", "owned_paths": []},
                    "attempts": 1,
                    "last_result": {
                        "outcome": {"outcome": "blocked", "reason": question},
                        "summary": "private summary", "artifacts": [], "suggested_next": null
                    },
                    "context_tokens_used": 0, "cache_hit_ratio": null
                }],
            }))
            .map_err(ctx("checkpoint"))?;
            harw_ops::work_driver::write_state_sidecar(&jobs, &claim.token, &state)
                .map_err(ctx("park checkpoint"))?;
            jobs.complete(
                id,
                &CompleteRequest {
                    token: claim.token.clone(),
                    completed_at: Timestamp::now(),
                    outcome: JobOutcome::Blocked {
                        reason: full.map_or_else(
                            || "awaiting approval".into(),
                            harw_session_store::job_store::WorkDriverPause::summary,
                        ),
                    },
                },
            )
            .map_err(ctx("pause"))?;
            Ok(())
        };
        let claim = jobs.claim(id, &request()).map_err(ctx("initial claim"))?;
        // The pre-upgrade checkpoint still contains the full worker request.
        pause(&claim, None)?;
        assert!(
            ApproveOperation
                .run(&owner, command("/approve"))
                .await
                .is_err()
        );
        let review = ReviewOperation
            .run(&owner, command("/review"))
            .await
            .map_err(ctx("review full question"))?;
        assert!(review.text.contains(&format!("{question:?}")));
        assert!(!review.text.contains("private summary"));
        assert!(!review.text.contains("private scope"));
        assert_eq!(
            review
                .text
                .lines()
                .filter(|line| line.starts_with("ApprovalId: "))
                .count(),
            1
        );
        let data = some_or(review.data, "review data")?;
        let first_id = some_or(data["approval_id"].as_str(), "approval ID")?;
        assert!(review.text.ends_with(first_id));
        let approve = |selector: &str| OpInput::command("/approve", vec![selector.into()]);
        let elsewhere = local(&cwd.join("foreign"))?;
        let hidden = ReviewOperation
            .run(&elsewhere, command("/review"))
            .await
            .map_err(ctx("foreign summary"))?;
        assert!(hidden.data.is_none());
        assert!(!hidden.text.contains("Which version"));
        assert!(!hidden.text.contains(first_id));
        assert!(
            ApproveOperation
                .run(&elsewhere, approve(first_id))
                .await
                .is_err()
        );
        ApproveOperation
            .run(&owner, approve(first_id))
            .await
            .map_err(ctx("approve continuation"))?;

        let route = b"matching".as_slice();
        let waiting = super::DetachedLaunch::capture(id, cwd, Some(route));
        let reopen = |allowed: bool| -> TestResult<StoredJob> {
            let reopened = JobStore::new(profile);
            let row = reopened.get(id).map_err(ctx("reopen"))?;
            assert_eq!(row.job.state, super::JobState::Ready);
            let mut starts = 0_usize;
            super::recover_ready_matching(
                &reopened,
                cwd,
                |work, origin| work == id && origin == Some(route),
                |_| {
                    starts += 1;
                    Ok(())
                },
            )
            .map_err(TestError::Unexpected)?;
            assert_eq!(starts, usize::from(allowed));
            // A child that was already waiting must make the same decision.
            assert_eq!(waiting.check(&reopened, cwd, &row).is_ok(), allowed);
            assert_eq!(reopened.get(id).map_err(ctx("unchanged job"))?, row);
            Ok(row)
        };
        let released = reopen(true)?;
        assert_eq!(released.job.attempts, 0);
        assert_eq!(released.lease_epoch, claim.lease.epoch);
        // A withdrawal of the current membership or route still gates the
        // recovery scan, even with a fully durable personal decision.
        let mut unauthorized_starts = 0;
        super::recover_ready_matching(
            &jobs,
            cwd,
            |_, _| false,
            |_| {
                unauthorized_starts += 1;
                Ok(())
            },
        )
        .map_err(TestError::Unexpected)?;
        assert_eq!(unauthorized_starts, 0);
        assert_eq!(jobs.get(id).map_err(ctx("withheld start"))?, released);
        // A delayed command must not answer the next question of this same job.
        let prior = jobs.get_approval(id).map_err(ctx("prior approval"))?;
        let resumed = jobs
            .claim_exact(&released, &request())
            .map_err(ctx("resume"))?;
        let follow_up = format!("{question} And which platform?");
        pause(&resumed, Some(&follow_up))?;
        let parked = jobs.get(id).map_err(ctx("follow-up pause"))?;
        assert!(
            ApproveOperation
                .run(&owner, approve(first_id))
                .await
                .is_err()
        );
        assert_eq!(jobs.get(id).map_err(ctx("still blocked"))?, parked);
        assert_eq!(jobs.get_approval(id).map_err(ctx("prior approval"))?, prior);
        let fresh = ReviewOperation
            .run(&owner, command("/review"))
            .await
            .map_err(ctx("review follow-up"))?;
        assert!(fresh.text.contains(&format!("{follow_up:?}")));
        let data = some_or(fresh.data, "follow-up data")?;
        let next_id = some_or(data["approval_id"].as_str(), "follow-up approval ID")?;
        assert_ne!(first_id, next_id);
        ApproveOperation
            .run(&owner, approve(next_id))
            .await
            .map_err(ctx("approve follow-up"))?;
        let released = reopen(true)?;
        let approval = some_or(jobs.get_approval(id).map_err(ctx("approval"))?, "approval")?;
        let metadata = super::launch_store(&jobs).map_err(TestError::Unexpected)?;
        // A pre-pin release must never fall back to serve if its launch
        // metadata is lost. Reproduce the legacy flat sidecar as well.
        assert!(released.input.get("admitted_launch_digest").is_none());
        let replace = |release: &super::JobApproval| -> TestResult {
            let bytes = serde_json::to_vec(release).map_err(ctx("encode approval"))?;
            metadata
                .write_sidecar("approvals", id.as_str(), &bytes)
                .map_err(ctx("replace approval"))
        };
        replace(&approval)?;
        for kind in [super::LAUNCHES, super::PERSONAL_ROUTES] {
            std::fs::remove_file(jobs.root().join(kind).join(format!("{id}.json")))
                .map_err(ctx("lose legacy launch metadata"))?;
            assert!(!super::serve_can_claim(&jobs, Some(cwd), id));
            assert!(jobs.claim_exact(&released, &request()).is_err());
            assert!(jobs.claim(id, &request()).is_err());
            assert_eq!(jobs.get(id).map_err(ctx("keep legacy release"))?, released);
        }
        metadata
            .write_sidecar(super::PERSONAL_ROUTES, id.as_str(), route)
            .map_err(ctx("restore fixture route"))?;
        metadata
            .write_sidecar(
                super::LAUNCHES,
                id.as_str(),
                &super::launch_binding(cwd, Some(route)),
            )
            .map_err(ctx("restore fixture binding"))?;
        let mut stale = approval.clone();
        stale.unblocked_lease_epoch = Some(released.lease_epoch + 1);
        replace(&stale)?;
        reopen(false)?;
        replace(&approval)?;
        let mut expired = released.clone();
        expired.job.budget.max_wall = Some(SignedDuration::ZERO);
        assert!(waiting.check(&jobs, cwd, &expired).is_err());

        // The same detached child can receive another approval from
        // another gateway without a TUI reopen or a profile-wide lock.
        let gateway = JobStore::new(profile);
        let mut launches = 0;
        let mut waits = 0;
        let mut publishing = None;
        super::drive_detached(
            &jobs,
            cwd,
            id,
            Some(route),
            |row, _owner, launch| {
                launches += 1;
                assert!(launches <= 2);
                launch.check(&jobs, cwd, &row)?;
                let claim = jobs
                    .claim_exact(&row, &request())
                    .map_err(|e| e.to_string())?;
                assert_eq!(claim.lease.epoch, row.lease_epoch + 1);
                if launches == 1 {
                    pause(&claim, Some(&follow_up)).map_err(|e| e.to_string())?;
                }
                Ok(())
            },
            |delay| {
                waits += 1;
                assert!(waits <= 2);
                assert!(delay <= std::time::Duration::from_secs(1));
                assert!(matches!(try_worker_owner(&gateway), Ok(Some(_))));
                if let Some(release) = publishing.take() {
                    assert!(replace(&release).is_ok());
                } else {
                    let actor = ApprovalActor::Operator {
                        id: "gateway".into(),
                    };
                    let current = gateway
                        .get(id)
                        .and_then(|row| gateway.work_driver_pause(&row));
                    let Ok(Some(current)) = current else {
                        return;
                    };
                    assert_ne!(next_id, current.approval_id);
                    let answer = |selector: &str| {
                        gateway.unblock_reviewed(
                            id,
                            Some(selector),
                            Timestamp::now(),
                            actor.clone(),
                            None,
                        )
                    };
                    // Identical question text, different parked lease.
                    assert!(answer(next_id).is_err());
                    assert!(answer(&current.approval_id).is_ok());
                    // Reproduce the old publication order for compatibility.
                    publishing = gateway.get_approval(id).ok().flatten();
                    assert!(publishing.is_some());
                    assert!(replace(&approval).is_ok());
                }
            },
        )
        .map_err(TestError::Unexpected)?;
        assert_eq!((launches, waits), (2, 2));
        CancelOperation
            .run(&owner, command("/cancel"))
            .await
            .map_err(ctx("cancel resumed work"))?;
        let cancelled = gateway.get(id).map_err(ctx("observe cancellation"))?;
        assert_eq!(cancelled.job.state, super::JobState::Cancelled);
        assert!(waiting.check(&jobs, cwd, &cancelled).is_err());
        RetryOperation
            .run(&owner, command("/retry"))
            .await
            .map_err(ctx("operator retry remains available"))?;
        let retry = reopen(false)?;
        assert_eq!(retry.job.attempts, 1);
        assert_eq!(retry.job.retry.max_attempts, 1);
        // A child holding the earlier approved row also loses its claim.
        assert!(jobs.claim_exact(&released, &request()).is_err());
        assert_eq!(jobs.get(id).map_err(ctx("unchanged retry"))?, retry);
        Ok(())
    }

    #[test]
    fn profile_worker_owner_is_exclusive_across_processes() -> TestResult {
        if let Some(profile) = std::env::var_os(CHILD_PROFILE) {
            let expected =
                std::env::var(CHILD_EXPECTS_LOCK).map_err(ctx("child lock expectation"))?;
            let jobs = JobStore::new(&PathBuf::from(profile));
            let owner = try_worker_owner(&jobs).map_err(ctx("child worker owner"))?;
            assert_eq!(if owner.is_some() { "yes" } else { "no" }, expected);
            println!("{CHILD_CHECKED}");
            return Ok(());
        }

        let temp = tempfile::tempdir().map_err(ctx("worker profiles"))?;
        let profile = temp.path().join("profile");
        let jobs = JobStore::new(&profile);
        let owner = some_or(
            try_worker_owner(&jobs).map_err(ctx("parent worker owner"))?,
            "parent worker owner",
        )?;
        check_child(&profile, "no")?;
        check_child(&temp.path().join("other-profile"), "yes")?;
        drop(owner);
        check_child(&profile, "yes")
    }

    fn check_child(profile: &Path, expected: &str) -> TestResult {
        let output = Command::new(std::env::current_exe().map_err(ctx("test executable"))?)
            .args(["--exact", TEST_NAME, "--nocapture"])
            .env(CHILD_PROFILE, profile)
            .env(CHILD_EXPECTS_LOCK, expected)
            .output()
            .map_err(ctx("run worker owner child"))?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        if !output.status.success() || !stdout.contains(CHILD_CHECKED) {
            return Err(TestError::Unexpected(format!(
                "worker owner child expected lock {expected}, exited {}: {stdout}{}",
                output.status,
                String::from_utf8_lossy(&output.stderr),
            )));
        }
        Ok(())
    }

    #[test]
    fn ordinary_work_of_an_isolated_project_uses_only_the_part_of_its_chat() -> TestResult {
        use crate::runtime_entry::memory_fixture::{World, tree};
        use harw_tui::WorkDriverLaunchPhase::{Launch, Prepare};

        let world = World::new()?;
        let garden = world.isolated("garden")?;
        let shop = world.folder("shop")?;
        world.sessions()?;
        let before = (tree(&world.home)?, tree(&garden)?);
        let work = WorkId::from_str(format!(
            "work-driver-{}",
            ContentDigest::of(b"isolated project work")
        ));
        let launcher =
            |personal| super::scoped_launcher(&world.home, "default".to_owned(), &garden, personal);
        for phase in [Prepare, Launch] {
            let error = some_or(launcher(true)(&work, phase).err(), "personal refusal")?;
            assert!(error.starts_with("Der lokale Work-Driver ist"), "{error}");
        }
        // Without a preparation there is no part to start from.
        let error = some_or(launcher(false)(&work, Launch).err(), "unprepared launch")?;
        assert_eq!(error, super::PART_UNAVAILABLE);
        assert!(super::work_ledger(&world.home, "other", &garden, false, true).is_err());
        assert_eq!((tree(&world.home)?, tree(&garden)?), before);

        launcher(false)(&work, Prepare).map_err(TestError::Unexpected)?;
        let binding = format!("{}/{work}.json", super::LAUNCHES);
        assert!(!world.profile_dir().join("jobs").join(&binding).exists());
        let chat = world.memory(&garden)?;
        let layout = some_or(chat.context().memory.part_layout(), "part of the chat")?;
        assert!(layout.state_file.is_file());
        assert!(layout.root.join("jobs").join(&binding).is_file());
        let jobs = super::work_ledger(&world.home, "default", &garden, false, false)
            .map_err(TestError::Unexpected)?;
        assert_eq!(jobs.root(), layout.root.join("jobs"));
        let part = some_or(
            layout.root.file_name().and_then(|name| name.to_str()),
            "part name",
        )?;
        let error = some_or(launcher(false)(&work, Launch).err(), "launch without a job")?;
        assert!(!error.contains(part), "{error}");
        assert_eq!(tree(&garden)?, before.1);

        let jobs = super::work_ledger(&world.home, "default", &shop, false, true)
            .map_err(TestError::Unexpected)?;
        assert_eq!(jobs.root(), world.profile_dir().join("jobs"));
        assert!(!jobs.root().join(&binding).exists());
        Ok(())
    }

    #[test]
    fn serve_claims_a_wrapped_run_by_the_rules_of_the_contained_one() -> TestResult {
        use harw_ops::memory_job::{ReleasedSourceRef, wrap_released_source};

        let temp = tempfile::tempdir().map_err(ctx("fixture profile"))?;
        let root = temp.path().canonicalize().map_err(ctx("profile"))?;
        let other = root.join("other");
        std::fs::create_dir(&other).map_err(ctx("other workspace"))?;
        let jobs = JobStore::new(&root);
        let project =
            |digit: &str| harw_memory::ProjectId::parse(&digit.repeat(32)).map_err(ctx("project"));
        let source = ReleasedSourceRef {
            project: project("a")?,
            part: harw_memory::PartId::parse(&"b".repeat(64)).map_err(ctx("part"))?,
            epoch: 1,
        };
        let proposal = |name: &str| {
            WorkId::from_str(format!(
                "work-driver-{}",
                ContentDigest::of(name.as_bytes())
            ))
        };
        let admit = |id: &WorkId, input: serde_json::Value| -> TestResult {
            let now = Timestamp::now();
            let mut job = Job::new(
                id.clone(),
                JobKind::Custom(harw_ops::work_driver::WORK_DRIVER_JOB_KIND.to_owned()),
                Budget::unbounded(),
                RetryPolicy {
                    max_attempts: 1,
                    base_delay: SignedDuration::from_secs(1),
                    factor: 1.0,
                    max_delay: SignedDuration::from_secs(1),
                    jitter: 0.0,
                },
                now,
            );
            job.mark_ready(now).map_err(ctx("ready"))?;
            let run = StoredJob {
                job,
                scope: JobScope::new(
                    harw_types::TenantId::from_str("tui"),
                    harw_types::WorkspaceId::from_str("project"),
                    ApprovalActor::Operator {
                        id: "operator".to_owned(),
                    },
                ),
                input,
                submitted_at: now,
                not_before: now,
                lease: None,
                lease_epoch: 0,
                completion: None,
                cancellation: None,
                revision: 0,
                trace: None,
            };
            let wrapped = wrap_released_source(run, project("c")?, vec![source.clone()])
                .map_err(ctx("wrap"))?;
            jobs.admit(&wrapped).map_err(ctx("admit"))
        };
        let served = |id: &WorkId, cwd: &Path| super::serve_can_claim(&jobs, Some(cwd), id);

        let direct = WorkId::from_str("direct-run");
        admit(&direct, serde_json::json!({"goal_id": "g-1"}))?;
        assert!(served(&direct, &root));

        let pinned = proposal("pinned");
        prepare(&jobs, &root, &pinned, false).map_err(TestError::Unexpected)?;
        let pin = jobs
            .work_driver_launch_digest(&pinned)
            .map_err(ctx("launch digest"))?;
        admit(
            &pinned,
            serde_json::json!({"goal_id": "g-1", "admitted_launch_digest": pin}),
        )?;
        assert!(served(&pinned, &root));
        assert!(!served(&pinned, &other));
        assert!(!super::serve_can_claim(&jobs, None, &pinned));

        // A prepared launch must name its pin, and a proposal its preparation.
        let unpinned = proposal("unpinned");
        prepare(&jobs, &root, &unpinned, false).map_err(TestError::Unexpected)?;
        admit(&unpinned, serde_json::json!({"goal_id": "g-1"}))?;
        assert!(!served(&unpinned, &root));
        let unprepared = proposal("unprepared");
        admit(&unprepared, serde_json::json!({"goal_id": "g-1"}))?;
        assert!(!served(&unprepared, &root));
        Ok(())
    }
}
