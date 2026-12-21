//! Actual Linux CLI consumers with independent runtimes and no production
//! endpoint. End-to-end process tests opt in to a separately built CLI.

use super::*;
use harw_job_runtime::lanes::{LANE_WORK_DRIVER, profile::read_status_checked};
use harw_types::{TenantId, WorkspaceId};
use std::io::Write as _;

const CAP_TIMEOUT: Duration = Duration::from_secs(75);
const NO_ARRIVAL: Duration = Duration::from_millis(650);
type Gate = tokio::sync::oneshot::Sender<()>;

/// Always reap the daemon and workers, even on assertion or model failure.
struct Process(Child);

impl Process {
    fn wait(&mut self) -> TestResult<ExitStatus> {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            if let Some(status) = self.0.try_wait()? {
                return Ok(status);
            }
            if Instant::now() >= deadline {
                return Err("WorkDriver fixture did not exit".into());
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn binary() -> TestResult<PathBuf> {
    Ok(PathBuf::from(std::env::var_os(BIN).ok_or("set HARW_DETACHED_TEST_BIN")?).canonicalize()?)
}

fn isolated() -> TestResult<tempfile::TempDir> {
    let dir = tempfile::Builder::new().prefix(HOME_PREFIX).tempdir()?;
    fs::set_permissions(
        dir.path(),
        std::os::unix::fs::PermissionsExt::from_mode(0o700),
    )?;
    Ok(dir)
}

fn project(home: &Path, jobs: &JobStore, name: &str) -> TestResult<(PathBuf, WorkId)> {
    let root = home.join(name);
    fs::create_dir(&root)?;
    fs::write(root.join("Cargo.toml"), "[workspace]\n")?;
    fs::write(root.join(ARTIFACT), "verified fixture artifact\n")?;
    let project = harw_home::project::discover_project(&root, &[])?;
    let goals = harw_home::project::ProjectHome::at(&project)
        .goals_dir()
        .join(crate::DEFAULT_GOAL_SPACE);
    let goal_store = FileGoalStore::new(&goals)?;
    let sandbox = harw_runtime::root_sandbox(EntryKind::Tui, &root)?;
    let owner = crate::runtime_entry::local_principal(IngressSurface::Tui);
    let work = admit_with_name(jobs, &goal_store, sandbox.workspace(), &owner, name)?;
    Ok((root, work))
}

fn serve_config(profile: &Path) -> TestResult {
    let file = profile.join("config.toml");
    let mut config = fs::OpenOptions::new().append(true).open(file)?;
    writeln!(
        config,
        r#"
[jobs]
max_running = 1

[mcp_listener]
enabled = true
listen_addr = "127.0.0.1:0"
path = "/mcp"

[[mcp_listener.principals]]
id = "test-local"
credential_ref = "env:HARW_FIXTURE_MCP_KEY"
tenant = "fixture"
workspace = "fixture"
job_capabilities = ["read_own"]
"#
    )?;
    Ok(())
}

fn serve(binary: &Path, home: &Path) -> TestResult<Process> {
    let child = fixture_command(binary, home)
        .arg("serve")
        .env("HARW_FIXTURE_MCP_KEY", WorkId::new().as_str())
        .stderr(fs::File::create(home.join("serve.stderr"))?)
        .spawn()?;
    Ok(Process(child))
}

fn permits(binary: &Path, home: &Path, change: Option<usize>) -> TestResult<String> {
    let path = home.join("operator.txt");
    let mut command = fixture_command(binary, home);
    command.args(["jobs", "permits"]);
    if let Some(value) = change {
        command.arg(LANE_WORK_DRIVER).arg(value.to_string());
    }
    let child = command
        .stdout(fs::File::create(&path)?)
        .stderr(Stdio::inherit())
        .spawn()?;
    assert!(wait_child(child)?.success());
    Ok(fs::read_to_string(path)?)
}

/// Fill over two Ready pages, interleaving foreign bindings, scopes and
/// job kinds. Even an expired unrelated lease cannot be reclaimed.
fn foreign_rows(
    jobs: &JobStore,
    workspace: &Path,
    template: &StoredJob,
) -> TestResult<Vec<StoredJob>> {
    let foreign = workspace.with_file_name("unrelated-workspace");
    fs::create_dir(&foreign)?;
    let mut rows = Vec::new();
    for index in 0..107u32 {
        let mut row = template.clone();
        let id = WorkId::from_str(format!("a-foreign-{index:04}"));
        row.job.id = id.clone();
        if index % 4 == 0 {
            row.job.kind = JobKind::Custom("other-consumer".into());
        } else {
            let path = if index % 4 == 1 {
                foreign.as_path()
            } else {
                workspace
            };
            prepare(jobs, path, &id, false)?;
            row.input["admitted_launch_digest"] =
                json!(jobs.work_driver_launch_digest(&id)?.ok_or("no binding")?);
            if index % 4 == 2 {
                row.scope = JobScope::new(
                    TenantId::from_str("foreign"),
                    row.scope.workspace().clone(),
                    row.scope.submitter().clone(),
                );
            } else if index % 4 == 3 {
                row.scope = JobScope::new(
                    row.scope.tenant().clone(),
                    WorkspaceId::from_str("foreign"),
                    row.scope.submitter().clone(),
                );
            }
        }
        if index == 2 {
            let start = Timestamp::now().checked_sub(SignedDuration::from_secs(180))?;
            row.job.created_at = start;
            row.job.updated_at = start;
            row.not_before = start;
            row.submitted_at = start;
            jobs.admit(&row)?;
            jobs.claim(
                &id,
                &harw_session_store::ClaimRequest {
                    worker_id: "harw-serve-job-worker".into(),
                    lease_ttl: SignedDuration::from_secs(10),
                    now: start,
                },
            )?;
        } else {
            jobs.admit(&row)?;
        }
        rows.push(jobs.get(&id)?);
    }
    Ok(rows)
}

fn check_foreign(jobs: &JobStore, rows: &[StoredJob]) -> TestResult {
    for row in rows {
        assert_eq!(jobs.get(&row.job.id)?, *row);
    }
    Ok(())
}

fn assert_capacity(
    jobs: &JobStore,
    ids: &[(PathBuf, WorkId)],
    limit: usize,
    expected_running: usize,
) -> TestResult {
    let mut actual = 0;
    for (_, id) in ids {
        let row = jobs.get(id)?;
        match row.job.state {
            JobState::Running => {
                let lease = row.lease.as_ref().ok_or("missing running lease")?;
                assert!(!lease.is_expired(Timestamp::now()));
                assert_eq!(lease.epoch, 1);
                actual += 1;
            }
            JobState::Ready => assert_eq!(row.lease_epoch, 0),
            JobState::Completed => assert_eq!(row.lease_epoch, 1),
            state => return Err(format!("unexpected {state:?} for {id}").into()),
        }
    }
    assert_eq!(actual, expected_running);
    let status = read_status_checked(jobs.root())?
        .into_iter()
        .find(|s| s.lane == LANE_WORK_DRIVER)
        .ok_or("missing profile status")?;
    assert_eq!(
        (status.limit, status.in_use, status.available),
        (limit, actual, limit.saturating_sub(actual))
    );
    Ok(())
}

fn wait_for_state(jobs: &JobStore, id: &WorkId, wanted: JobState) -> TestResult {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let row = jobs.get(id)?;
        if row.job.state == wanted {
            return Ok(());
        }
        if Instant::now() >= deadline
            || matches!(
                row.job.state,
                JobState::Failed | JobState::Cancelled | JobState::Blocked
            )
        {
            return Err(format!("job {id} was {:?}, wanted {wanted:?}", row.job.state).into());
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn receive(entries: &mpsc::Receiver<Gate>) -> TestResult<Gate> {
    Ok(entries.recv_timeout(TIMEOUT)?)
}

fn no_start(entries: &mpsc::Receiver<Gate>) {
    assert!(matches!(
        entries.recv_timeout(NO_ARRIVAL),
        Err(mpsc::RecvTimeoutError::Timeout)
    ));
}

#[test]
#[ignore = "requires HARW_DETACHED_TEST_BIN pointing to a separately built Linux harw CLI"]
fn serve_and_detached_workers_obey_one_live_profile_limit_across_projects() -> TestResult {
    let binary = binary()?;
    let temp = isolated()?;
    let home = temp.path().canonicalize()?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let model = serve_model(&runtime, MODEL, FOREGROUND, FOREGROUND_REPLY, CAP_TIMEOUT)?;
    let (arrivals, entries) = mpsc::sync_channel(8);
    model
        .probe
        .process_gates
        .set(arrivals)
        .map_err(|_| "gate already installed")?;
    let profile = harw_home::profile_dir(&home, PROFILE)?;
    configure_profile(&profile, model.endpoint)?;
    serve_config(&profile)?;
    let jobs = JobStore::new(&profile);
    let first = project(&home, &jobs, "workspace")?;
    let unrelated = foreign_rows(&jobs, &first.0, &jobs.get(&first.1)?)?;
    let ids = [
        first,
        project(&home, &jobs, "detached-b")?,
        project(&home, &jobs, "detached-c")?,
        project(&home, &jobs, "detached-d")?,
    ];
    let mut daemon = serve(&binary, &home)?;
    let first = receive(&entries)?;
    assert_eq!(jobs.get(&ids[0].1)?.job.state, JobState::Running);
    let mut workers = Vec::new();
    for (root, id) in &ids[1..] {
        let mut command = worker(&binary, &home, id.as_str());
        command
            .current_dir(root)
            .stderr(fs::File::create(home.join(format!("{id}.stderr")))?);
        detach_command(&mut command);
        workers.push(Process(command.spawn()?));
    }
    no_start(&entries);
    assert_capacity(&jobs, &ids, 1, 1)?;
    assert!(permits(&binary, &home, None)?.contains("work_driver: Limit 1, belegt 1, frei 0"));
    permits(&binary, &home, Some(2))?;
    let second = receive(&entries)?;
    no_start(&entries);
    assert_capacity(&jobs, &ids, 2, 2)?;
    permits(&binary, &home, Some(1))?;
    no_start(&entries);
    assert_capacity(&jobs, &ids, 1, 2)?;
    assert!(permits(&binary, &home, None)?.contains("work_driver: Limit 1, belegt 2, frei 0"));
    first.send(()).map_err(|_| "serve gate dropped")?;
    wait_for_state(&jobs, &ids[0].1, JobState::Completed)?;
    no_start(&entries);
    assert_capacity(&jobs, &ids, 1, 1)?;
    permits(&binary, &home, Some(2))?;
    let third = receive(&entries)?;
    no_start(&entries);
    assert_capacity(&jobs, &ids, 2, 2)?;
    second.send(()).map_err(|_| "worker gate dropped")?;
    let fourth = receive(&entries)?;
    assert_capacity(&jobs, &ids, 2, 2)?;
    third.send(()).map_err(|_| "worker gate dropped")?;
    fourth.send(()).map_err(|_| "worker gate dropped")?;
    for (_, id) in &ids {
        wait_for_state(&jobs, id, JobState::Completed)?;
    }
    for process in &mut workers {
        assert!(process.wait()?.success());
    }
    assert!(daemon.0.try_wait()?.is_none());
    assert_capacity(&jobs, &ids, 2, 0)?;
    assert_eq!(model.probe.first_requests.load(Ordering::SeqCst), 4);
    check_foreign(&jobs, &unrelated)?;
    Ok(())
}

#[test]
#[ignore = "requires HARW_DETACHED_TEST_BIN, deliberately crosses a production lease deadline"]
fn killed_worker_remains_charged_until_fenced_expiry_and_is_never_replayed() -> TestResult {
    let binary = binary()?;
    let temp = isolated()?;
    let home = temp.path().canonicalize()?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let model = serve_model(&runtime, MODEL, FOREGROUND, FOREGROUND_REPLY, CAP_TIMEOUT)?;
    let (arrivals, entries) = mpsc::sync_channel(4);
    model
        .probe
        .process_gates
        .set(arrivals)
        .map_err(|_| "gate already installed")?;
    let profile = harw_home::profile_dir(&home, PROFILE)?;
    configure_profile(&profile, model.endpoint)?;
    serve_config(&profile)?;
    let jobs = JobStore::new(&profile);
    let (root, id) = project(&home, &jobs, "workspace")?;
    let mut process = Process(
        worker(&binary, &home, id.as_str())
            .current_dir(&root)
            .spawn()?,
    );
    let gate = receive(&entries)?;
    process.0.kill()?;
    process.0.wait()?;
    drop(gate);
    let interrupted = JobStore::new(&profile).get(&id)?;
    let lease = interrupted
        .lease
        .as_ref()
        .ok_or("missing interrupted lease")?;
    assert_eq!(interrupted.job.state, JobState::Running);
    let mut daemon = serve(&binary, &home)?;
    no_start(&entries);
    assert_eq!(jobs.get(&id)?, interrupted);
    assert_capacity(&jobs, &[(root, id.clone())], 1, 1)?;
    // No shortened TTL or synthetic clock: use the installed worker's
    // exact persisted deadline. Reopening must not restart this attempt.
    let wait = Duration::try_from(lease.expires_at.duration_since(Timestamp::now()))?;
    std::thread::sleep(wait);
    wait_for_state(&jobs, &id, JobState::Failed)?;
    let terminal = jobs.get(&id)?;
    assert!(terminal.lease.is_none());
    assert_eq!(terminal.lease_epoch, lease.epoch + 1);
    let (next_root, next) = project(&home, &jobs, "next-project")?;
    let mut resumed = Process(
        worker(&binary, &home, next.as_str())
            .current_dir(&next_root)
            .spawn()?,
    );
    let gate = receive(&entries)?;
    no_start(&entries);
    assert_capacity(&jobs, &[(next_root, next.clone())], 1, 1)?;
    assert_eq!(jobs.get(&id)?, terminal);
    gate.send(()).map_err(|_| "gate lost")?;
    assert!(resumed.wait()?.success());
    wait_for_state(&jobs, &next, JobState::Completed)?;
    assert_eq!(model.probe.first_requests.load(Ordering::SeqCst), 2);
    assert!(daemon.0.try_wait()?.is_none());
    Ok(())
}

#[test]
#[ignore = "requires HARW_DETACHED_TEST_BIN pointing to a separately built Linux harw CLI"]
fn invalid_lane_policy_disabled_planning_and_missing_provider_do_not_claim_or_mutate_configuration()
-> TestResult {
    let binary = binary()?;
    for case in ["lane", "planning", "provider"] {
        let temp = isolated()?;
        let home = temp.path().canonicalize()?;
        let profile = harw_home::profile_dir(&home, PROFILE)?;
        configure_profile(&profile, "127.0.0.1:1".parse()?)?;
        let jobs = JobStore::new(&profile);
        let (_, id) = project(&home, &jobs, "workspace")?;
        let ready = jobs.get(&id)?;
        let config_path = profile.join("config.toml");
        match case {
            "lane" => fs::write(
                jobs.root().join("lane-limits.json"),
                br#"{"work_driver":0}"#,
            )?,
            "planning" => {
                let text =
                    fs::read_to_string(&config_path)?.replace("persist = true", "persist = false");
                fs::write(&config_path, text)?;
            }
            "provider" => {
                let text =
                    fs::read_to_string(&config_path)?.replace(MODEL, "missing-local-provider");
                fs::write(&config_path, text)?;
            }
            _ => return Err("unknown scenario".into()),
        }
        let config = fs::read(&config_path)?;
        let stderr = home.join("startup.stderr");
        let child = worker(&binary, &home, id.as_str())
            .stderr(fs::File::create(&stderr)?)
            .spawn()?;
        assert!(
            !wait_child(child)?.success(),
            "startup should fail for {case}"
        );
        assert!(
            !fs::read(&stderr)?.is_empty(),
            "missing diagnostic for {case}"
        );
        assert_eq!(jobs.get(&id)?, ready);
        assert!(
            read_status_checked(jobs.root()).is_err()
                || read_status_checked(jobs.root())?.is_empty()
        );
        assert_eq!(fs::read(config_path)?, config);
    }
    Ok(())
}

#[test]
#[ignore = "requires HARW_DETACHED_TEST_BIN pointing to a separately built Linux harw CLI"]
fn editing_the_active_goal_during_a_model_reply_invalidates_the_approved_turn() -> TestResult {
    let binary = binary()?;
    let temp = isolated()?;
    let home = temp.path().canonicalize()?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let model = serve_model(&runtime, MODEL, FOREGROUND, FOREGROUND_REPLY, TIMEOUT)?;
    let profile = harw_home::profile_dir(&home, PROFILE)?;
    configure_profile(&profile, model.endpoint)?;
    let jobs = JobStore::new(&profile);
    let (root, id) = project(&home, &jobs, "workspace")?;
    let mut process = Process(worker(&binary, &home, id.as_str()).spawn()?);
    model.entered.recv_timeout(TIMEOUT)?;
    let project = harw_home::project::discover_project(&root, &[])?;
    let goals = harw_home::project::ProjectHome::at(&project)
        .goals_dir()
        .join(crate::DEFAULT_GOAL_SPACE);
    let edit = FileGoalStore::new(&goals)?;
    let before = edit.current()?;
    let changed = edit.apply_at_revision(
        Some(before.revision),
        GoalAction::Refine {
            patch: harw_plan::goal::GoalPatch {
                statement: Some("A new objective requiring a new approval.".into()),
                ..Default::default()
            },
        },
        "human:fixture-operator",
    )?;
    model.release.send(()).map_err(|_| "reply gate lost")?;
    let _ = process.wait()?;
    let row = JobStore::new(&profile).get(&id)?;
    assert!(matches!(
        row.job.state,
        JobState::Failed | JobState::Blocked
    ));
    assert_eq!(row.lease_epoch, 1);
    let current = FileGoalStore::new(&goals)?.current()?;
    assert_eq!(current.revision, changed.revision);
    assert!(current.evidence.is_empty());
    assert_eq!(model.probe.requests.load(Ordering::SeqCst), 1);
    Ok(())
}

#[test]
fn tui_reopen_without_a_daemon_reclaims_only_abandoned_local_attempts() -> TestResult {
    use harw_job_runtime::lanes::profile::ProfileAdmission;
    use harw_session_store::ClaimRequest;

    let temp = isolated()?;
    let home = temp.path().canonicalize()?;
    let profile = harw_home::profile_dir(&home, PROFILE)?;
    let jobs = JobStore::new(&profile);
    let (own, id) = project(&home, &jobs, "workspace")?;
    let (foreign, other) = project(&home, &jobs, "other")?;
    let claim = |work: &WorkId| -> TestResult<_> {
        let row = jobs.get(work)?;
        let worker = "harw-serve-job-worker";
        let seat = ProfileAdmission::reserve(jobs.root(), [2, 1], &row, worker, |_| Ok(false))?
            .ok_or("no available reservation")?;
        let lease = jobs.claim_exact(
            &row,
            &ClaimRequest {
                worker_id: worker.into(),
                now: Timestamp::now(),
                lease_ttl: SignedDuration::from_secs(2),
            },
        )?;
        Ok(seat.activate(&lease)?)
    };
    let ours = claim(&id)?;
    let theirs = claim(&other)?;
    let before = jobs.get(&id)?;
    let untouched = jobs.get(&other)?;
    let reopened = JobStore::new(&profile);
    let starts = std::cell::Cell::new(0);
    let recover = |root: &Path| {
        super::super::recover_ready(&reopened, root, |_| {
            starts.set(starts.get() + 1);
            Err("an exhausted or foreign attempt must not restart".into())
        })
    };
    // Reopening an active session leaves the live process untouched.
    recover(&own)?;
    assert_eq!(jobs.get(&id)?, before);
    drop(theirs);
    drop(ours);
    // The launcher has no general queue authority. Only the matching
    // canonical project can recover its own interrupted reservation.
    recover(&own)?;
    let failed = jobs.get(&id)?;
    assert_eq!(failed.job.state, JobState::Failed);
    assert_eq!(failed.lease_epoch, before.lease_epoch + 1);
    assert_eq!(jobs.get(&other)?, untouched);
    recover(&own)?;
    assert_eq!(jobs.get(&id)?, failed);
    recover(&foreign)?;
    assert_eq!(jobs.get(&other)?.job.state, JobState::Failed);
    assert_eq!(starts.get(), 0);
    assert_capacity(&jobs, &[], 2, 0)?;
    Ok(())
}

#[test]
#[ignore = "requires HARW_DETACHED_TEST_BIN pointing to a separately built Linux harw CLI"]
fn race_with_serve_claims_once_without_blocking_the_same_id_in_another_profile() -> TestResult {
    let binary = binary()?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let first = isolated()?;
    let second = isolated()?;
    let setup = |temp: &tempfile::TempDir| -> TestResult<_> {
        let home = temp.path().canonicalize()?;
        let model = serve_model(&runtime, MODEL, FOREGROUND, FOREGROUND_REPLY, CAP_TIMEOUT)?;
        let (arrivals, entries) = mpsc::sync_channel(3);
        model
            .probe
            .process_gates
            .set(arrivals)
            .map_err(|_| "duplicate gate")?;
        let profile = harw_home::profile_dir(&home, PROFILE)?;
        configure_profile(&profile, model.endpoint)?;
        serve_config(&profile)?;
        let store = JobStore::new(&profile);
        let work = project(&home, &store, "workspace")?;
        Ok((home, store, work, model, entries))
    };
    let (a, store_a, work_a, model_a, entries_a) = setup(&first)?;
    let (b, store_b, work_b, model_b, entries_b) = setup(&second)?;
    assert_eq!(work_a.1, work_b.1, "same proposal in distinct profiles");
    let mut daemon = serve(&binary, &a)?;
    let spawn = |home: &Path, work: &WorkId| -> TestResult<Process> {
        let mut command = worker(&binary, home, work.as_str());
        detach_command(&mut command);
        Ok(Process(command.spawn()?))
    };
    let mut one = spawn(&a, &work_a.1)?;
    let mut duplicate = spawn(&a, &work_a.1)?;
    let gate_a = receive(&entries_a)?;
    no_start(&entries_a);
    let primary = store_a.get(&work_a.1)?;
    assert_capacity(&store_a, std::slice::from_ref(&work_a), 1, 1)?;
    let mut other = spawn(&b, &work_b.1)?;
    let gate_b = receive(&entries_b)?;
    no_start(&entries_b);
    assert_capacity(&store_b, std::slice::from_ref(&work_b), 1, 1)?;
    permits(&binary, &b, Some(2))?;
    assert_capacity(&store_b, std::slice::from_ref(&work_b), 2, 1)?;
    assert_capacity(&store_a, std::slice::from_ref(&work_a), 1, 1)?;
    gate_b.send(()).map_err(|_| "second profile gate lost")?;
    assert!(other.wait()?.success());
    wait_for_state(&store_b, &work_b.1, JobState::Completed)?;
    assert_eq!(
        store_a.get(&work_a.1)?.lease.map(|lease| lease.token()),
        primary.lease.map(|lease| lease.token())
    );
    no_start(&entries_a);
    gate_a.send(()).map_err(|_| "first profile gate lost")?;
    assert!(one.wait()?.success());
    assert!(duplicate.wait()?.success());
    wait_for_state(&store_a, &work_a.1, JobState::Completed)?;
    assert!(daemon.0.try_wait()?.is_none());
    for (store, work, model) in [(&store_a, &work_a, &model_a), (&store_b, &work_b, &model_b)] {
        assert_eq!(store.get(&work.1)?.lease_epoch, 1);
        assert_eq!(model.probe.first_requests.load(Ordering::SeqCst), 1);
    }
    Ok(())
}
