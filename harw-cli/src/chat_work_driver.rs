//! Starts one approved local WorkDriver job in a separate process. The
//! private entry point neither listens on a socket nor polls unrelated jobs.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use harw_core::ModelProvider;
use harw_job_runtime::{JobState, StoredJob};
use harw_job_store::{RecordLock, RecordStore, StoreError};
use harw_runtime::EntryKind;
use harw_session_store::{JobStore, SessionStoreError};
use harw_tui::WorkDriverLaunchPhase;
use harw_types::{ApprovalActor, ContentDigest, IngressSurface, WorkId};

use crate::job_worker::{
    JobRuntimeRoot, JobWorkerContext, JobWorkerOptions, run_admitted_work_driver,
};

const COMMAND: &str = "__local-work-driver";
const LAUNCHES: &str = "work-driver-launches";
const STARTUP_PROBE: Duration = Duration::from_millis(150);
const OWNER_CHECK: Duration = Duration::from_millis(250);
const WORKER_OWNER: &str = "durable-job-worker-owner-v1";

pub(crate) fn launcher(home: &Path, profile: String, cwd: &Path) -> harw_tui::WorkDriverLauncher {
    let home = home.to_path_buf();
    let cwd = cwd.to_path_buf();
    let recover_home = home.clone();
    let recover_profile = profile.clone();
    let recover_cwd = cwd.clone();
    if let Err(error) = std::thread::Builder::new()
        .name("harw-workdriver-recovery".to_owned())
        .spawn(move || {
            let result = harw_home::profile_dir(&recover_home, &recover_profile)
                .map_err(|error| error.to_string())
                .and_then(|root| {
                    let jobs = JobStore::new(&root);
                    recover_ready(&jobs, &recover_cwd, |id| {
                        launch(&jobs, &recover_home, &recover_profile, &recover_cwd, id)
                    })
                });
            if let Err(error) = result {
                tracing::warn!(%error, "could not recover local WorkDriver launches");
            }
        })
    {
        tracing::warn!(%error, "could not start local WorkDriver recovery");
    }
    Arc::new(move |work_id, phase| {
        validate_proposal_id(work_id.as_str())?;
        let root = harw_home::profile_dir(&home, &profile).map_err(|error| error.to_string())?;
        let jobs = JobStore::new(&root);
        match phase {
            WorkDriverLaunchPhase::Prepare => prepare(&jobs, &cwd, work_id),
            WorkDriverLaunchPhase::Launch => launch(&jobs, &home, &profile, &cwd, work_id),
        }
    })
}

// Approval binds the workspace before admission. Only a Ready record with
// that binding can be recovered after interruption between admit and spawn.
fn recover_ready(
    jobs: &JobStore,
    cwd: &Path,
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
        if require_launch_binding(&metadata, cwd, id).is_ok()
            && check_local_record(&record, cwd).is_ok()
            && let Err(error) = start(id)
        {
            tracing::warn!(%id, %error, "could not recover a local WorkDriver launch");
        }
    }
    Ok(())
}

fn prepare(jobs: &JobStore, cwd: &Path, work_id: &WorkId) -> Result<(), String> {
    let metadata =
        RecordStore::<StoredJob>::create_ambient(jobs.root()).map_err(|error| error.to_string())?;
    let _lock = metadata
        .lock(&launch_lock_id(work_id))
        .map_err(|error| error.to_string())?;
    let binding = workspace_digest(cwd);
    if let Some(existing) = metadata
        .read_sidecar(LAUNCHES, work_id.as_str())
        .map_err(|error| error.to_string())?
    {
        return if existing.as_slice() == binding.as_bytes().as_slice() {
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
        .write_sidecar_checked::<StoreError>(LAUNCHES, work_id.as_str(), binding.as_bytes(), || {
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
) -> Result<(), String> {
    let metadata = launch_store(jobs)?;
    require_launch_binding(&metadata, cwd, work_id)?;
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
    let mut command = Command::new(std::env::current_exe().map_err(|error| error.to_string())?);
    command
        .arg("--home")
        .arg(home)
        .arg("--profile")
        .arg(profile)
        .arg(COMMAND)
        .arg(work_id.as_str())
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(log));
    crate::lifecycle::detach_command(&mut command);
    let mut child = command
        .spawn()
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
    std::thread::Builder::new()
        .name("harw-workdriver-reaper".to_owned())
        .spawn(move || {
            if let Err(error) = child.wait() {
                tracing::debug!(%error, "could not reap local WorkDriver process");
            }
        })
        .map_err(|error| format!("could not register WorkDriver process reaper: {error}"))?;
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
    require_launch_binding(&metadata, &cwd, &work_id)?;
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
    let resolver = crate::runtime_entry::configured_secret_resolver(&home, &config)?;
    let provider: Arc<dyn ModelProvider> = harw_provider_http::build_provider_with_home(
        &config,
        &home,
        resolver
            .as_deref()
            .map(|resolver| resolver as &dyn harw_provider_http::SecretResolver),
    )
    .map_err(|error| format!("could not construct configured model provider: {error}"))?
    .into();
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

fn require_launch_binding(
    metadata: &RecordStore<StoredJob>,
    cwd: &Path,
    work_id: &WorkId,
) -> Result<(), String> {
    let binding = metadata
        .read_sidecar(LAUNCHES, work_id.as_str())
        .map_err(|error| error.to_string())?;
    if binding.as_deref() != Some(workspace_digest(cwd).as_bytes().as_slice()) {
        return Err("no approved local launch in this workspace".to_owned());
    }
    Ok(())
}

fn launch_lock_id(work_id: &WorkId) -> String {
    format!("local-launch-{}", work_id.as_str())
}

fn workspace_digest(cwd: &Path) -> ContentDigest {
    let mut bytes = b"harw/work-driver/local-launch-workspace/v1\0".to_vec();
    bytes.extend_from_slice(cwd.as_os_str().as_encoded_bytes());
    ContentDigest::of(&bytes)
}

fn check_local_record(record: &StoredJob, cwd: &Path) -> Result<(), String> {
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

#[cfg(test)]
mod tests {
    use super::{Command, JobStore, Path, PathBuf, prepare, recover_ready, try_worker_owner};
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
        for (work_id, bound_to, submitter, ready, kind) in [
            (&expected, Some(cwd.as_path()), actor.id(), true, true),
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
                prepare(&jobs, root, work_id).map_err(TestError::Unexpected)?;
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

        let mut started = Vec::new();
        recover_ready(&jobs, &cwd, |work_id| {
            started.push(work_id.clone());
            Ok(())
        })
        .map_err(TestError::Unexpected)?;
        assert_eq!(started, vec![expected]);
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
