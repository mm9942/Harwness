//! Kill the first mounted gateway at each durable admission write before acknowledgment.
//! Reopen the gateway on the same profile. Only a reconciled job may run
//! after a fresh explicit launch. No restart or receipt read starts a worker.

use std::{
    io::{Read as _, Write as _},
    os::{
        fd::{AsFd as _, OwnedFd},
        unix::{fs::PermissionsExt as _, net::UnixStream, process::ExitStatusExt as _},
    },
};

use harw_job_runtime::StoredJob;
use harw_plan_bridge::cycle_job::IntentCycleJobInput;
use harw_protocol::uia::AssistantCapability::{
    Discover, ObserveActivity, ReadConversation, SendMessage,
};
use harw_session_store::{
    TriggerAdmissionStore, TriggerOccurrence, TriggerSchedule, TriggerStoreError,
};

use super::*;
use crate::personal_uia_cycle::{
    integration_tests::{cycle_spec, owner_fixture},
    selector,
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Boundary {
    Handoff,
    JobWrite,
}

#[test]
fn restarted_gateway_reports_only_the_pending_personal_cycle_after_handoff() -> TestResult {
    interrupt(Boundary::Handoff, false)
}

#[test]
fn restarted_gateway_finds_the_original_personal_cycle_before_acknowledgment() -> TestResult {
    interrupt(Boundary::JobWrite, false)
}

#[test]
#[ignore = "requires live Tor for a second enrolled reader after both admission interruptions"]
fn live_onion_reader_distinguishes_pending_handoff_from_unacknowledged_job() -> TestResult {
    interrupt(Boundary::Handoff, true)?;
    interrupt(Boundary::JobWrite, true)
}

const CHILD_ROOT: &str = "HARW_TEST_CYCLE_GATEWAY_ROOT";
const CHILD_INSTANCE: &str = "HARW_TEST_CYCLE_GATEWAY_INSTANCE";
const PREFIX: &str = "harw-cycle-crash-";

type Handoff = (Value, TriggerSchedule, TriggerOccurrence, StoredJob);

fn invoke_without_launch(home: &Path, args: &[&str]) -> Result<Value, String> {
    let launched = Cell::new(false);
    let response = invoke(home, args, |_, _, _, _, _, _| {
        launched.set(true);
        Ok(LaunchOutcome::NotRequested)
    });
    assert!(!launched.get());
    response
}

// The parent owns the temporary profile and the separate synthetic AuthHub.
// Only the child mounts the first gateway. Park it with any claim still held.
fn first_gateway(root: &Path, boundary: Boundary) -> TestResult {
    if root != std::env::current_dir()?
        || root != root.canonicalize()?
        || !root
            .file_name()
            .and_then(std::ffi::OsStr::to_str)
            .is_some_and(|name| name.starts_with(PREFIX))
    {
        return Err("expected the private cycle test directory".into());
    }
    let directory = fs::File::from(harw_fsutil::open_dir_nofollow(root)?);
    harw_fsutil::ensure_owned_directory(&directory)?;
    assert_eq!(directory.metadata()?.permissions().mode() & 0o777, 0o700);
    let mut barrier = UnixStream::from(io::stdin().as_fd().try_clone_to_owned()?);
    barrier.set_read_timeout(Some(PROCESS_TIMEOUT))?;
    let mut observer = [0];
    barrier.read_exact(&mut observer)?;

    let home = &root.join("home");
    let profile = harw_home::profile_dir(home, &harw_home::active_profile_name(home))?;
    let remote = profile.join(STATE_DIR_NAME).join("remote");
    let state = remote.join(STORE);
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()?;
    let first = runtime.block_on(FixtureHost::open(home, &profile, &remote, None))?;
    assert!(first.ingress.host.persistent_uia_job_status_available());
    let epoch = HostRecords::new(&remote.join("host")).durable_epoch()?;
    let now = Timestamp::now();
    let expiry = now.checked_add(SignedDuration::from_secs(3600))?;
    let selected = std::env::var(CHILD_INSTANCE)?;
    let target = |name: &str| -> TestResult<Target> {
        Ok(runtime.block_on(Target::open(
            home,
            &DeviceId::try_from_str(name)?,
            Some(&selected),
        ))?)
    };
    let origin = target(ORIGIN)?;
    let record = origin.record();
    origin.apply_fixture_grant(expiry, &[Discover, ReadConversation, SendMessage])?;
    if observer == [1] {
        target(OTHER_DEVICE)?.apply_fixture_grant(expiry, &[Discover, ObserveActivity])?;
    }

    let workspace = root.join("workspace");
    fs::create_dir(&workspace)?;
    fs::write(workspace.join("README.md"), README)?;
    harw_home::trust::trust_project(home, &workspace)?;
    let source = write_completed_turn(&state, record, instance(record, epoch), origin.member())?;
    let document = root.join("source.json");
    let spec = root.join("cycle.json");
    fs::write(&document, source.encode_document()?)?;
    fs::write(
        &spec,
        serde_json::to_vec(&cycle_spec(&workspace, now, expiry)?)?,
    )?;
    let document = document.to_str().ok_or("source")?;
    let spec = spec.to_str().ok_or("spec")?;
    let preview = invoke_without_launch(home, &["submit", "--source", document, "--spec", spec])?;
    let token = preview["confirmation"]
        .as_str()
        .ok_or("missing Owner review")?
        .to_owned();
    use harw_session_store::trigger::test_barrier::{Point, on_next};
    let point = match boundary {
        Boundary::Handoff => Point::Outbox,
        Boundary::JobWrite => Point::Job,
    };
    on_next(point, move |schedule, occurrence, job| {
        // The parent receives the real durable handoff with its lock held.
        // On any I/O failure unwind this child instead of continuing to launch.
        let parked = || -> TestResult {
            serde_json::to_writer(&barrier, &(&preview, schedule, occurrence, job))?;
            barrier.shutdown(std::net::Shutdown::Write)?;
            (&barrier).read_exact(&mut [0])?;
            Err("the admission child must be terminated at the barrier".into())
        };
        assert!(
            parked().is_ok(),
            "admission barrier closed without termination"
        );
    });
    let _unexpected = invoke_without_launch(
        home,
        &[
            "submit",
            "--source",
            document,
            "--spec",
            spec,
            "--confirm",
            &token,
        ],
    )?;
    Err("confirmed production admission skipped its write boundary".into())
}

fn kill_at_boundary(
    root: &Path,
    state: &Path,
    selected: &str,
    boundary: Boundary,
    publish: bool,
) -> TestResult<Handoff> {
    let (_, module) = module_path!()
        .split_once("::")
        .ok_or("missing test module")?;
    let case = match boundary {
        Boundary::Handoff => {
            "restarted_gateway_reports_only_the_pending_personal_cycle_after_handoff"
        }
        Boundary::JobWrite => {
            "restarted_gateway_finds_the_original_personal_cycle_before_acknowledgment"
        }
    };
    let (mut barrier, child_end) = UnixStream::pair()?;
    barrier.set_read_timeout(Some(PROCESS_TIMEOUT))?;
    barrier.write_all(&[u8::from(publish)])?;
    let mut child = Command::new(std::env::current_exe()?)
        .args(["--exact", &format!("{module}::{case}"), "--nocapture"])
        .env_clear()
        .current_dir(root)
        .env("HOME", root)
        .env(CHILD_ROOT, root)
        .env(CHILD_INSTANCE, selected)
        .stdin(Stdio::from(OwnedFd::from(child_end)))
        .stdout(Stdio::null())
        .spawn()?;

    // Reap the child even on timeout, malformed evidence or a failed lock check.
    let observed = (|| -> TestResult<Handoff> {
        let evidence: Handoff = serde_json::from_reader(io::BufReader::new(&barrier))?;
        let (_, schedule, occurrence, _) = &evidence;
        if !matches!(
            TriggerAdmissionStore::new(state).claim(schedule, occurrence),
            Err(TriggerStoreError::Storage(
                harw_job_store::StoreError::Contended { .. }
            ))
        ) {
            return Err("the first gateway lost its admission lock before termination".into());
        }
        Ok(evidence)
    })();
    let killed = child.kill();
    let status = child.wait()?;
    let evidence = observed.map_err(|error| format!("gateway child exited {status} ({error})"))?;
    killed?;
    assert_eq!(
        status.signal(),
        Some(rustix::process::Signal::KILL.as_raw())
    );
    Ok(evidence)
}

fn interrupt(boundary: Boundary, publish: bool) -> TestResult {
    if let Some(root) = std::env::var_os(CHILD_ROOT) {
        return first_gateway(Path::new(&root), boundary);
    }
    let temp = tempfile::Builder::new().prefix(PREFIX).tempdir()?;
    fs::set_permissions(temp.path(), fs::Permissions::from_mode(0o700))?;
    let root = temp.path().canonicalize()?;
    let mut fixture = owner_fixture(&root)?;
    let home = &fixture.home;
    let profile = &fixture.profile;
    let remote = &fixture.remote;
    let runtime = &fixture.authhub;
    let state = remote.join(STORE);
    let record = &mut fixture.record;
    let profile_name = harw_home::active_profile_name(home);
    let running = Arc::new(OnceLock::new());
    let (address, requests) = serve_script(
        runtime,
        Arc::clone(&running),
        remote.join("host"),
        profile.clone(),
        None,
        Some(LiveWork::CycleCutover),
        Arc::new(ForegroundBarrier::default()),
    )?;
    write_provider(
        &profile
            .join("providers")
            .join(format!("{PERSONAL_PROVIDER}.toml")),
        PERSONAL_PROVIDER,
        &format!("http://{address}/v1"),
    )?;
    install_definition(home, profile, &profile_name, &state, record)?;
    let (preview, schedule, occurrence, job) = kill_at_boundary(
        &root,
        &state,
        record.instance.instance_id.as_str(),
        boundary,
        publish,
    )?;
    let epoch = HostRecords::new(&remote.join("host")).durable_epoch()?;
    assert_eq!(epoch.get(), schedule.fence.owner_epoch);
    let document = root.join("source.json");
    let spec = root.join("cycle.json");
    let document = document.to_str().ok_or("source")?;
    let spec = spec.to_str().ok_or("spec")?;
    let cli = |args: &[&str]| invoke_without_launch(home, args);
    let submit = ["submit", "--source", document, "--spec", spec];

    let work = occurrence.work_id();
    running.set(work.clone()).map_err(|_| "duplicate Work ID")?;
    assert!(!occurrence.admitted());
    assert_eq!(preview["work_id"], work.as_str());
    assert_eq!(&job.job.id, work);
    assert_eq!(job.job.retry.max_attempts, 1);
    assert_eq!((job.lease_epoch, job.job.attempts), (0, 0));
    assert!(job.lease.is_none());
    let input = IntentCycleJobInput::from_job(&job)?;
    assert_eq!(input.intent_id, format!("intent-{work}"));
    assert_eq!(input.personal_execution, Some(schedule.source));
    let trigger = &schedule.key.trigger;
    let token = preview["confirmation"]
        .as_str()
        .ok_or("missing confirmation")?;
    let approval = preview["review"]["request"]["approval"]["request"]
        .as_str()
        .ok_or("missing approval")?;
    let pending = [
        "recover-pending",
        "--trigger",
        trigger.as_str(),
        "--work",
        work.as_str(),
        "--approval-id",
        approval,
        "--source",
        document,
    ];
    let recover = [
        "recover",
        "--trigger",
        trigger.as_str(),
        "--work",
        work.as_str(),
    ];

    let verify = |live: Option<&LiveHost>| -> TestResult {
        let fresh = HostRecords::new(&remote.join("host")).durable_epoch()?;
        assert!(fresh > epoch);
        let request = selector(record, fresh, trigger.clone(), work.clone())?;
        let jobs = JobStore::new(profile);
        let triggers = TriggerAdmissionStore::new(&state);
        assert_eq!(triggers.get(&schedule.key)?.as_ref(), Some(&schedule));
        assert!(triggers.matches_existing_job_commitment(&schedule, &job)?);
        assert!(cli(&[&submit[..], &["--confirm", token]].concat()).is_err());
        if let Some(live) = live {
            runtime.block_on(read_from_second_device(
                live,
                &request,
                boundary,
                job.revision,
            ))?;
        }
        let status = || -> TestResult {
            if boundary == Boundary::Handoff {
                assert!(cli(&recover).is_err());
                let found = cli(&pending)?;
                assert_eq!(found["state"], "pending_admission");
                assert_eq!(
                    found["pending"],
                    json!({
                        "work_id": work,
                        "original_fence": schedule.fence,
                        "due_at": schedule.due_at,
                    })
                );
                assert!(jobs.list(&JobListQuery::default())?.jobs.is_empty());
            } else {
                assert!(cli(&pending).is_err());
                let found = cli(&recover)?;
                assert_eq!(found["activity"], serde_json::to_value(&request)?);
                assert_eq!(found["status"]["state"], "ready");
                assert_eq!(found["status"]["revision"], job.revision);
                assert!(found["result"].is_null());
                assert_eq!(jobs.list(&JobListQuery::default())?.jobs, vec![job.clone()]);
            }
            Ok(())
        };
        status()?;
        // Neither the remote reader nor the local Owner may acknowledge by observing.
        let acknowledged =
            || triggers.read_admitted_job(&schedule, &job.scope, &job.job.kind, work, &jobs);
        assert!(acknowledged()?.is_none());
        let mut changed = job.clone();
        changed.input["spec"]["objective"] = json!("different work");
        assert!(matches!(
            triggers.commit_due(&schedule, &changed, Timestamp::now()),
            Err(TriggerStoreError::PayloadConflict)
        ));
        let reconciled = triggers
            .reconcile(&schedule.key, &jobs)?
            .ok_or("lost handoff")?;
        assert_eq!(reconciled.work_id(), work);
        assert_eq!(reconciled.admitted(), boundary == Boundary::JobWrite);
        assert_eq!(acknowledged()?.is_some(), reconciled.admitted());
        if reconciled.admitted() {
            assert!(triggers.claim(&schedule, &occurrence)?.is_none());
        } else {
            assert_eq!(reconciled, occurrence);
        }
        assert_eq!(triggers.reconcile(&schedule.key, &jobs)?, Some(reconciled));
        status()?;
        let store = harw_job_store::RecordStore::<()>::open_existing_ambient(jobs.root())?
            .ok_or("missing execution binding")?;
        assert!(
            store
                .read_sidecar("personal-cycle-launches", work.as_str())?
                .is_none()
        );
        assert!(requests.try_recv().is_err());
        let workspace = root.join("workspace");
        let launch = [
            "launch",
            "--trigger",
            trigger.as_str(),
            "--work",
            work.as_str(),
        ];
        let ticket = Cell::new(None);
        let issue = || {
            invoke(
                home,
                &launch,
                |home, target, jobs, trigger, work, explicit| {
                    assert!(explicit);
                    start_with_spawner(
                        home,
                        target,
                        jobs,
                        trigger,
                        work,
                        explicit,
                        |_, _, _, _, value| {
                            assert!(ticket.replace(Some(value)).is_none());
                            Ok(())
                        },
                    )
                },
            )
        };
        if boundary == Boundary::Handoff {
            assert!(issue().is_err());
            assert!(ticket.take().is_none());
            assert!(requests.try_recv().is_err());
            assert!(jobs.list(&JobListQuery::default())?.jobs.is_empty());
            return Ok(());
        }
        // Lose the first launch reply and hold its worker until a replacement
        // has been explicitly armed. A stale child must never reach the model.
        assert_eq!(issue()?["launch"], "requested");
        let stale = ticket.take().ok_or("no first ticket")?;
        assert_eq!(issue()?["launch"], "requested");
        let current = ticket.take().ok_or("no replacement ticket")?;
        assert_ne!(stale, current);
        let run =
            |value| run_detached_in_scope(home.clone(), workspace.clone(), work.clone(), value);
        assert!(run(stale).is_err());
        assert_eq!(jobs.get(work)?, job);
        assert!(requests.try_recv().is_err());
        run(current)?;
        assert!(run(current).is_err());
        let completed = jobs.get(work)?;
        assert_eq!(completed.lease_epoch, 1);
        assert_eq!(completed.job.attempts, 0);
        assert!(completed.lease.is_none());
        assert!(matches!(
            completed.completion.as_ref().map(|c| &c.outcome),
            Some(JobOutcome::Succeeded { .. })
        ));
        assert_eq!(jobs.list(&JobListQuery::default())?.jobs, vec![completed]);
        assert_eq!(requests.try_iter().count(), 3);
        assert!(issue().is_err());
        assert!(ticket.take().is_none());
        assert_eq!(cli(&recover)?["activity"]["work_id"], work.as_str());
        Ok(())
    };
    if publish {
        let second = runtime.block_on(LiveHost::start(&root, home, profile, remote))?;
        let result = verify(Some(&second));
        runtime.block_on(second.shutdown());
        result
    } else {
        let second = runtime.block_on(FixtureHost::open(home, profile, remote, None))?;
        assert!(second.ingress.host.persistent_uia_job_status_available());
        let result = verify(None);
        runtime.block_on(second.ingress.shutdown());
        result
    }
}

async fn read_from_second_device(
    host: &LiveHost,
    request: &AssistantJobStatusRequest,
    boundary: Boundary,
    revision: u64,
) -> TestResult {
    let reader = host.observer()?;
    let cancel = ConnectCancellation::new();
    let selection = reader
        .connect_assistant_presentation(&host.profile, &cancel)
        .await?;
    let selected = selection.presentation(&request.instance, &cancel).await?;
    assert!(selected.instance == request.instance);
    assert_eq!(selected.config_revision, request.config_revision);
    drop(selection);
    let activity = reader
        .connect_assistant_activity(&host.profile, &cancel)
        .await?;
    assert_eq!(
        activity.coordinator_epoch(),
        request.instance.coordinator.epoch.get()
    );
    let observed = activity.job_status(request.clone(), &cancel).await;
    if boundary == Boundary::Handoff {
        assert!(matches!(observed, Err(PortError::NotFound)));
    } else {
        let ready = observed?;
        assert_eq!(ready.work_id, request.work_id);
        assert_eq!(ready.state, AssistantJobState::Ready);
        assert_eq!(ready.job_revision, revision);
        assert!(ready.result.is_none());
    }
    Ok(())
}
