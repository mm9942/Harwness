//! Starts one approved local WorkDriver job in a separate process. The
//! private entry point neither listens on a socket nor polls unrelated jobs.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use harw_core::ModelProvider;
use harw_job_runtime::detached::spawn_local_work_driver;
use harw_job_runtime::{JobState, StoredJob};
use harw_job_store::{RecordLock, RecordStore, StoreError};
use harw_runtime::EntryKind;
use harw_session_store::job_store::{
    WORK_DRIVER_LAUNCHES as LAUNCHES, WORK_DRIVER_PERSONAL_ROUTES as PERSONAL_ROUTES,
};
use harw_session_store::{JobStore, SessionStoreError};
use harw_tui::WorkDriverLaunchPhase;
use harw_types::{ApprovalActor, ContentDigest, IngressSurface, WorkId};

use crate::job_worker::{
    JobRuntimeRoot, JobWorkerContext, JobWorkerOptions, WorkDriverModelRoute,
    run_admitted_work_driver,
};

const STARTUP_PROBE: Duration = Duration::from_millis(150);
const OWNER_CHECK: Duration = Duration::from_millis(250);
const WORKER_OWNER: &str = "durable-job-worker-owner-v1";

pub(crate) fn launcher(home: &Path, profile: String, cwd: &Path) -> harw_tui::WorkDriverLauncher {
    let recover_home = home.to_path_buf();
    let recover_profile = profile.clone();
    let recover_cwd = cwd.to_path_buf();
    if let Err(error) = std::thread::Builder::new()
        .name("harw-workdriver-recovery".to_owned())
        .spawn(move || {
            let result = harw_home::profile_dir(&recover_home, &recover_profile)
                .map_err(|error| error.to_string())
                .and_then(|root| {
                    let jobs = JobStore::new(&root);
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
        let root = harw_home::profile_dir(&home, &profile).map_err(|error| error.to_string())?;
        let jobs = JobStore::new(&root);
        match phase {
            WorkDriverLaunchPhase::Prepare => prepare(&jobs, &cwd, work_id, personal),
            WorkDriverLaunchPhase::Launch => {
                launch(&jobs, &home, &profile, &cwd, work_id, personal)
            }
        }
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
    let root = harw_home::profile_dir(home, profile).map_err(|error| error.to_string())?;
    let jobs = JobStore::new(&root);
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
            record.job.state == JobState::Ready
                && harw_ops::work_driver::is_work_driver_job(record)
                && validate_proposal_id(record.job.id.as_str()).is_ok()
        })
        .map_err(|error| error.to_string())?;
    for record in records {
        let id = &record.job.id;
        if check_local_record(&record, cwd).is_ok()
            && require_launch_binding(&metadata, cwd, id)
                .is_ok_and(|bytes| eligible(id, bytes.as_deref()))
            && let Err(error) = start(id)
        {
            tracing::warn!(%id, %error, "could not recover a local WorkDriver launch");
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
        .write_sidecar_checked::<StoreError>(LAUNCHES, work_id.as_str(), &binding, || {
            Ok(())
        })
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
    if require_launch_binding(&metadata, cwd, work_id)?.is_some() != personal {
        return Err("WorkDriver approval belongs to a different launch authority.".into());
    }
    let record = jobs.get(work_id).map_err(|error| error.to_string())?;
    check_local_record(&record, cwd)?;
    if record.job.state != JobState::Ready {
        return Ok(());
    }
    // The child acquires the same lock for its lifetime. Skip an existing
    // worker on TUI reopen, even while it waits on profile lane ownership.
    match metadata.lock(&launch_lock_id(work_id)) {
        Ok(probe) => drop(probe),
        Err(StoreError::Contended { .. }) => return Ok(()),
        Err(error) => return Err(error.to_string()),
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
    let profile_root =
        harw_home::profile_dir(&home, &profile).map_err(|error| error.to_string())?;
    let jobs = Arc::new(JobStore::new(&profile_root));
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
    let (record, profile_owner) = loop {
        let record = jobs.get(&work_id).map_err(|error| error.to_string())?;
        check_local_record(&record, &cwd)?;
        if record.job.state != JobState::Ready {
            return Ok(());
        }
        if record.not_before <= jiff::Timestamp::now()
            && let Some(owner) = try_worker_owner(&jobs)?
        {
            break (record, owner);
        }
        // Wait for this exact job without reserving or claiming anything else.
        std::thread::sleep(OWNER_CHECK);
    };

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
    let plans = crate::build_plan_worker_services(&plan_config, &project, &cwd)?;
    let route = if personal_route.is_some() {
        WorkDriverModelRoute::PersonalCatalog
    } else {
        WorkDriverModelRoute::Configured
    };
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
            &bytes,
        )?,
        #[cfg(not(all(target_os = "linux", feature = "onion")))]
        Some(_) => return Err("This build cannot verify the WorkDriver personal origin.".into()),
    };
    let transcript_root = jobs.root().join("transcripts");
    std::fs::create_dir_all(&transcript_root).map_err(|error| error.to_string())?;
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
    let options = JobWorkerOptions::from_config(&config);
    runtime.block_on(run_admitted_work_driver(
        jobs,
        provider,
        plans,
        context,
        record,
        options,
        profile_owner,
        route,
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

/// Shared by `serve` and the local one-job worker while either is using the
/// WorkDriver lane. This cap-relative lock releases on normal exit or crash.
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

/// The profile-wide poll honors exact roots for new local launches. WorkDriver
/// records without local launch metadata keep their existing serve path.
pub(crate) fn serve_can_claim(jobs: &JobStore, cwd: Option<&Path>, work_id: &WorkId) -> bool {
    if validate_proposal_id(work_id.as_str()).is_err() {
        return true;
    }
    let result = launch_store(jobs).and_then(|store| {
        if store
            .read_sidecar(PERSONAL_ROUTES, work_id.as_str())
            .map_err(|error| error.to_string())?
            .is_some()
        {
            return Err("catalog-bound work requires its exact detached personal launcher".into());
        }
        store
            .read_sidecar(LAUNCHES, work_id.as_str())
            .map_err(|error| error.to_string())
    });
    match result {
        Ok(None) => true,
        Ok(Some(binding)) => cwd
            .and_then(|path| std::fs::canonicalize(path).ok())
            .is_some_and(|canonical| {
                binding.as_slice() == workspace_digest(&canonical).as_bytes().as_slice()
            }),
        Err(error) => {
            tracing::debug!(%work_id, %error, "could not validate the WorkDriver workspace binding");
            false
        }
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
    jobs: &JobStore, work_id: &WorkId,
) -> Result<(Vec<u8>, Vec<u8>), String> {
    validate_proposal_id(work_id.as_str())?;
    let store = launch_store(jobs)?;
    let read = |name| store.read_sidecar(name, work_id.as_str())
        .map_err(|error| error.to_string())?.ok_or_else(|| "No approved personal WorkDriver launch.".to_owned());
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

fn launch_lock_id(work_id: &WorkId) -> String {
    format!("local-launch-{}", work_id.as_str())
}

fn workspace_digest(cwd: &Path) -> ContentDigest {
    let mut bytes = b"harw/work-driver/local-launch-workspace/v1\0".to_vec();
    bytes.extend_from_slice(cwd.as_os_str().as_encoded_bytes());
    ContentDigest::of(&bytes)
}

pub(crate) fn check_local_record(record: &StoredJob, cwd: &Path) -> Result<(), String> {
    let sandbox =
        harw_runtime::root_sandbox(EntryKind::Tui, cwd).map_err(|error| error.to_string())?;
    let workspace = sandbox.workspace();
    let local = crate::runtime_entry::local_principal(IngressSurface::Tui);
    if !harw_ops::work_driver::is_work_driver_job(record)
        || record.scope.tenant() != workspace.tenant()
        || record.scope.workspace() != workspace.workspace()
        || !matches!(record.scope.submitter(), ApprovalActor::Operator { id } if id == local.id())
    {
        return Err("the approved WorkDriver job is outside the local operator scope".to_owned());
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
mod tests {
    use std::process::Command;

    use super::{
        JobStore, Path, PathBuf, ordinary_activity_matches, prepare, recover_ready,
        try_worker_owner,
    };
    #[cfg(all(target_os = "linux", feature = "onion"))]
    use super::{
        PERSONAL_ROUTES, bind_personal_route_in_profile, launch_store,
        personal_activity_route, require_launch_binding, serve_can_claim,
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

    #[test]
    fn recovers_only_ready_work_driver_jobs_prepared_in_this_workspace() -> TestResult {
        let temp = tempfile::tempdir().map_err(ctx("recovery profile"))?;
        let cwd = temp.path().canonicalize().map_err(ctx("workspace root"))?;
        let foreign = cwd.join("foreign");
        std::fs::create_dir(&foreign).map_err(ctx("foreign workspace"))?;
        let jobs = JobStore::new(&cwd.join("profile"));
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
        assert_eq!(personal_started, vec![personal_ready]);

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
}
