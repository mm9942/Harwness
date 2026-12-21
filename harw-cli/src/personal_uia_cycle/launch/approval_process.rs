//! Local subprocess proof for the personal WorkDriver approval wait.

use std::{os::unix::process::ExitStatusExt as _, process::Child};

use harw_ops::work_driver::read_state_sidecar;

use super::*;

const ANSWER: &str = "Verify-fixture-approval-4711";

/// Never leave a paused worker behind if an assertion fails before release.
struct Worker(Option<Child>);

enum Gateway {
    Local(Box<onion_overlap::FixtureHost>),
    Published(Box<onion_overlap::LiveHost>),
}

impl Drop for Worker {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// Run the actual Owner CLI against the mounted temporary gateway while the
/// worker is parked. Preview and commit have separate processes and reload all state.
pub(super) async fn review_chat_access(
    binary: &Path,
    home: &Path,
    instance: &str,
    action: &str,
    options: &[&str],
) -> TestResult<Value> {
    let invoke = |token: Option<&str>| {
        let mut command = isolated_process(binary, home);
        command.args([
            "--json",
            "uia",
            action,
            "--device",
            ORIGIN,
            "--instance",
            instance,
        ]);
        command.args(options);
        if let Some(token) = token {
            command.args(["--confirm", token]);
        }
        async move {
            let output = tokio::process::Command::from(command)
                .kill_on_drop(true)
                .output()
                .await?;
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            serde_json::from_slice::<Value>(&output.stdout).map_err(std::io::Error::from)
        }
    };
    let review = invoke(None).await?;
    assert_eq!(review["state"], "preview");
    assert_eq!(review["device"], ORIGIN);
    assert_eq!(review["instance_id"], instance);
    let token = review["confirmation"]
        .as_str()
        .ok_or("missing Owner review")?;
    let result = invoke(Some(token)).await?;
    assert_eq!(result["state"], "applied");
    assert_eq!(result["capabilities"], review["capabilities"]);
    assert_eq!(result["until_revoked"], review["until_revoked"]);
    Ok(result)
}

pub(super) fn run(
    runtime: &tokio::runtime::Runtime,
    binary: &Path,
    ending: WorkerEnding,
    home: &Path,
    workspace: &Path,
    admission: goal_fixture::Admission,
    model: goal_worker::ModelBarrier,
) -> TestResult {
    let profile = &harw_home::profile_dir(home, PROCESS_PROFILE)?;
    let restart_worker = matches!(ending, WorkerEnding::Kill | WorkerEnding::KillAfterChat);
    let chat = matches!(ending, WorkerEnding::KillAfterChat);
    let remote = profile.join(STATE_DIR_NAME).join("remote");
    let records = HostRecords::new(&remote.join("host"));
    let open = || -> TestResult<Gateway> {
        let host = runtime.block_on(async {
            tokio::time::timeout(
                PROCESS_TIMEOUT,
                onion_overlap::FixtureHost::open(home, profile, &remote, chat.then_some(UNGRANTED)),
            )
            .await
        })??;
        Ok(Gateway::Local(Box::new(host)))
    };
    let close = |host: Gateway| -> TestResult {
        match host {
            Gateway::Local(local) => runtime.block_on(async {
                tokio::time::timeout(PROCESS_TIMEOUT, local.ingress.shutdown()).await
            })?,
            Gateway::Published(live) => runtime.block_on(live.shutdown()),
        }
        Ok(())
    };
    // Finish Tor bootstrap before starting the subprocess or its approval wait.
    let mut gateway = Some(if chat {
        let root = home.parent().ok_or("missing fixture root")?;
        let live =
            runtime.block_on(onion_overlap::LiveHost::start(root, home, profile, &remote))?;
        Gateway::Published(Box::new(live))
    } else {
        open()?
    });
    let result = (|| -> TestResult {
        let epoch = records.durable_epoch()?;
        let work = &admission.work;
        let jobs = JobStore::new(profile);
        let admitted = jobs.get(work)?;
        assert_eq!(admitted.job.state, JobState::Ready);
        assert_eq!(admitted.lease_epoch, 0);
        // The script may accept the second report only after the actual
        // persisted release of this parked claim, on the same worker's next lease.
        let release_jobs = JobStore::new(profile);
        let release_work = admission.work.clone();
        model
            .probe
            .approval_note
            .set(Box::new(move || {
                let row = release_jobs.get(&release_work).ok()?;
                if row.job.state != JobState::Running || row.lease_epoch != 2 {
                    return None;
                }
                let checkpoint = read_state_sidecar(&release_jobs, &release_work).ok()??;
                let release =
                    crate::chat_work_driver::released_pause(&release_jobs, &row, &checkpoint)?;
                (release.note.as_deref() == Some(ANSWER)).then_some(ANSWER)
            }))
            .map_err(|_| "duplicate approval script")?;
        let spawn_worker = || {
            let mut command = isolated_process(binary, home);
            command
                .current_dir(workspace)
                .args(["__local-work-driver", work.as_str()])
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            detach_command(&mut command);
            command.spawn()
        };
        let mut worker = Worker(Some(spawn_worker()?));
        model.entered.recv_timeout(PROCESS_TIMEOUT)?;
        assert_eq!(jobs.get(work)?.lease_epoch, 1);
        model
            .release
            .send(())
            .map_err(|_| "worker model gate closed")?;

        let deadline = Instant::now() + PROCESS_TIMEOUT;
        let blocked = loop {
            let row = jobs.get(work)?;
            if row.job.state == JobState::Blocked
                && crate::chat_work_driver::try_worker_owner(&jobs)?.is_some()
            {
                break row;
            }
            if !matches!(row.job.state, JobState::Running | JobState::Blocked)
                || Instant::now() >= deadline
            {
                return Err(format!(
                    "expected parked worker and free profile lane, got {:?}, lease {}, model requests {}, worker turns {}",
                    row.job.state,
                    row.lease_epoch,
                    model.probe.requests.load(Ordering::SeqCst),
                    model.probe.first_requests.load(Ordering::SeqCst),
                ).into());
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        assert_eq!(blocked.lease_epoch, 1);
        assert!(blocked.lease.is_none());
        assert!(matches!(
            blocked.completion.as_ref().map(|completion| &completion.outcome),
            Some(JobOutcome::Blocked { reason }) if reason.contains(goal_worker::APPROVAL_QUESTION)
        ));
        let checkpoint = read_state_sidecar(&jobs, work)?.ok_or("missing parked checkpoint")?;
        assert_eq!(checkpoint.paused_lease_epoch, Some(1));
        let [paused] = checkpoint.workers.as_slice() else {
            return Err("expected one parked worker".into());
        };
        assert!(jobs.get_approval(work)?.is_none());
        let mut requests = model.probe.requests.load(Ordering::SeqCst);
        assert_eq!(model.probe.first_requests.load(Ordering::SeqCst), 1);

        let pause = jobs
            .work_driver_pause(&blocked)?
            .ok_or("missing parked approval")?;
        let conversation = if chat {
            let Some(Gateway::Published(live)) = &gateway else {
                return Err("missing Client Onion for approval chat".into());
            };
            let goal = || -> TestResult<Value> {
                let current = FileGoalStore::new(&admission.goals)?.current()?;
                Ok(serde_json::to_value(current)?)
            };
            let before = goal()?;
            assert!((admission.filter)(&jobs, work));
            let export = isolated_process(binary, home)
                .current_dir(workspace)
                .args([
                    "--json",
                    "uia",
                    "work",
                    "--device",
                    ORIGIN,
                    "--export-activity",
                    work.as_str(),
                ])
                .output()?;
            assert!(export.status.success());
            let selector = AssistantWorkDriverStatusRequest::decode_document(&export.stdout)?;
            assert_eq!(selector.work_id, *work);
            assert_eq!(selector.instance.coordinator.epoch, epoch);
            let transcript =
                runtime.block_on(live.chat_during_approval(binary, home, &selector))?;
            requests += 1;
            assert_eq!(model.probe.requests.load(Ordering::SeqCst), requests);
            assert_eq!(model.probe.first_requests.load(Ordering::SeqCst), 1);

            let current = JobStore::new(profile);
            assert_eq!(current.get(work)?, blocked);
            assert_eq!(current.list(&JobListQuery::default())?.jobs.len(), 1);
            assert_eq!(
                read_state_sidecar(&current, work)?.as_ref(),
                Some(&checkpoint)
            );
            assert!(current.get_approval(work)?.is_none());
            assert!((admission.filter)(&current, work));
            assert_eq!(goal()?, before);
            let still_waiting = current
                .work_driver_pause(&blocked)?
                .ok_or("lost approval")?;
            assert_eq!(still_waiting.approval_id, pause.approval_id);
            assert_eq!(still_waiting.checkpoint, pause.checkpoint);
            Some(transcript)
        } else {
            None
        };

        if restart_worker {
            // This child already surrendered its lease and the profile lane.
            // Kill only our own handle and reap it before starting recovery.
            let child = worker.0.as_mut().ok_or("missing parked worker")?;
            assert!(child.try_wait()?.is_none());
            child.kill()?;
            assert!(child.wait()?.signal().is_some());
            worker.0 = None;
        }
        close(gateway.take().ok_or("missing first gateway")?)?;
        gateway = Some(open()?);
        assert!(records.durable_epoch()? > epoch);
        let reopened = JobStore::new(profile);
        assert_eq!(reopened.get(work)?, blocked);
        assert_eq!(
            read_state_sidecar(&reopened, work)?.as_ref(),
            Some(&checkpoint)
        );
        assert_eq!(model.probe.requests.load(Ordering::SeqCst), requests);

        let recoverable = || {
            goal_worker::recoverable_goals(&JobStore::new(profile), workspace, &admission.filter)
        };
        assert!(recoverable()?.is_empty());
        let show = isolated_process(binary, home)
            .current_dir(workspace)
            .args(["--json", "jobs", "show", work.as_str()])
            .output()?;
        assert!(show.status.success());
        let review: Value = serde_json::from_slice(&show.stdout)?;
        assert!(
            review["text"]
                .as_str()
                .is_some_and(|text| text.contains(goal_worker::APPROVAL_QUESTION))
        );
        let selected = review["approval_id"].as_str().ok_or("missing ApprovalId")?;
        assert_eq!(selected, pause.approval_id.as_str());
        let approve = |selector: &str, note: &str| -> TestResult<bool> {
            // Discard the response text. Recovery must use the durable release.
            let child = isolated_process(binary, home)
                .current_dir(workspace)
                .args(["jobs", "approve", selector, "--note", note])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()?;
            Ok(goal_worker::wait_child(child)
                .map_err(|error| error.to_string())?
                .success())
        };
        assert!(!approve(work.as_str(), ANSWER)?);
        assert_eq!(reopened.get(work)?, blocked);
        assert!(reopened.get_approval(work)?.is_none());
        assert!(approve(selected, ANSWER)?);
        let approval = reopened
            .get_approval(work)?
            .ok_or("missing durable approval")?;
        assert_eq!(approval.work_id, *work);
        assert_eq!(approval.unblocked_lease_epoch, Some(1));
        assert_eq!(approval.note.as_deref(), Some(ANSWER));
        if restart_worker {
            let ready = reopened.get(work)?;
            assert_eq!(ready.job.state, JobState::Ready);
            assert_eq!(ready.lease_epoch, 1);
            assert_eq!(ready.revision, approval.revision);
            assert_eq!(
                crate::chat_work_driver::released_pause(&reopened, &ready, &checkpoint).as_ref(),
                Some(&approval)
            );
            let approved_epoch = records.durable_epoch()?;
            close(gateway.take().ok_or("missing approving gateway")?)?;
            gateway = Some(open()?);
            assert!(records.durable_epoch()? > approved_epoch);
            let restored = JobStore::new(profile);
            assert!(!approve(selected, ANSWER)?);
            assert_eq!(restored.get(work)?, ready);
            assert_eq!(restored.get_approval(work)?.as_ref(), Some(&approval));
            assert_eq!(
                read_state_sidecar(&restored, work)?.as_ref(),
                Some(&checkpoint)
            );
            assert_eq!(model.probe.requests.load(Ordering::SeqCst), requests);

            // Two reopeners can both have observed the same Ready revision.
            // Exercise the child's real launch lock and exact claim in both.
            for _ in 0..2 {
                assert_eq!(recoverable()?, vec![work.clone()]);
            }
            let (entered, resumed) = mpsc::sync_channel(1);
            let (_, release) = model
                .probe
                .resume_gate
                .get_or_init(|| (entered, tokio::sync::Notify::new()));
            worker.0 = Some(spawn_worker()?);
            resumed.recv_timeout(PROCESS_TIMEOUT)?;
            let active = restored.get(work)?;
            assert_eq!(active.job.state, JobState::Running);
            assert_eq!(active.lease_epoch, 2);
            let nonce = active.lease.ok_or("missing resumed lease")?.nonce;
            let duplicate = spawn_worker()?;
            assert!(
                goal_worker::wait_child(duplicate)
                    .map_err(|error| error.to_string())?
                    .success()
            );
            let after = restored.get(work)?;
            assert_eq!(after.lease_epoch, 2);
            assert_eq!(after.lease.ok_or("lost resumed lease")?.nonce, nonce);
            assert_eq!(model.probe.first_requests.load(Ordering::SeqCst), 2);
            release.notify_one();
        }
        let child = worker.0.take().ok_or("missing Goal worker")?;
        assert!(
            goal_worker::wait_child(child)
                .map_err(|error| error.to_string())?
                .success()
        );

        let finished = reopened.get(work)?;
        if let Some(transcript) = conversation {
            transcript.confirm_unchanged()?;
        }
        assert_eq!(reopened.list(&JobListQuery::default())?.jobs.len(), 1);
        assert_eq!(finished.job.id, admitted.job.id);
        assert_eq!(finished.input, admitted.input);
        assert_eq!(finished.scope, admitted.scope);
        assert_eq!(finished.job.attempts, 0);
        assert_eq!(finished.lease_epoch, 2);
        assert_eq!(finished.job.state, JobState::Completed);
        assert!(matches!(
            finished
                .completion
                .as_ref()
                .map(|completion| &completion.outcome),
            Some(JobOutcome::Succeeded { .. })
        ));
        assert!((admission.filter)(&reopened, work));
        let end = read_state_sidecar(&reopened, work)?.ok_or("missing final checkpoint")?;
        assert!(end.paused_lease_epoch.is_none());
        let [done] = end.workers.as_slice() else {
            return Err("expected exactly one continued worker".into());
        };
        assert_eq!(done.worker_id, paused.worker_id);
        assert_eq!(model.probe.first_requests.load(Ordering::SeqCst), 2);
        if restart_worker {
            let completed_requests = model.probe.requests.load(Ordering::SeqCst);
            assert!(!approve(selected, "late answer")?);
            assert!(recoverable()?.is_empty());
            let final_store = JobStore::new(profile);
            assert_eq!(final_store.get(work)?, finished);
            assert_eq!(final_store.get_approval(work)?.as_ref(), Some(&approval));
            assert_eq!(read_state_sidecar(&final_store, work)?.as_ref(), Some(&end));
            assert_eq!(
                model.probe.requests.load(Ordering::SeqCst),
                completed_requests
            );
        }
        assert!(
            FileGoalStore::new(&admission.goals)?
                .current()?
                .evidence
                .iter()
                .any(|evidence| evidence.locator == "proof.txt")
        );
        Ok(())
    })();
    if let Some(host) = gateway {
        close(host)?;
    }
    result
}

/// Exercise the ledger without a subprocess. Keep the abandoned lease and
/// delayed writes so the test can replay them at exact recovery boundaries.
pub(super) fn check_release(
    profile: &Path,
    workspace: &Path,
    admission: &goal_fixture::Admission,
) -> TestResult {
    use harw_ops::work_driver::{
        WORK_DRIVER_STATE_SCHEMA_VERSION, WorkDriverState, write_state_sidecar,
    };
    use harw_session_store::{ClaimRequest, CompleteRequest, JobEventSink, JobLifecycleEvent};
    use harw_types::ApprovalActor;

    struct Events(mpsc::Sender<JobLifecycleEvent>);
    impl JobEventSink for Events {
        fn publish(&self, event: JobLifecycleEvent) {
            let _ = self.0.send(event);
        }
    }

    let work = &admission.work;
    let (sender, events) = mpsc::channel();
    let reopen = || JobStore::new_with_event_sink(profile, Arc::new(Events(sender.clone())));
    let recoverable = || goal_worker::recoverable_goals(&reopen(), workspace, &admission.filter);
    let request = || ClaimRequest {
        worker_id: "fixture-goal".into(),
        lease_ttl: SignedDuration::from_secs(60),
        now: Timestamp::now(),
    };
    let original = reopen();
    let first_ready = original.get(work)?;
    let first = original.claim_exact(&first_ready, &request())?;
    let mut state: WorkDriverState = serde_json::from_value(json!({
        "schema_version": WORK_DRIVER_STATE_SCHEMA_VERSION,
        "work_id": work,
        "iteration": 1,
        "updated_at": Timestamp::now(),
        "paused_lease_epoch": first.token.epoch,
    }))?;
    write_state_sidecar(&original, &first.token, &state)?;
    let pause = CompleteRequest {
        token: first.token.clone(),
        completed_at: Timestamp::now(),
        outcome: JobOutcome::Blocked {
            reason: goal_worker::APPROVAL_QUESTION.into(),
        },
    };
    original.complete(work, &pause)?;
    drop(original);
    assert!(recoverable()?.is_empty());

    let reviewing = reopen();
    let selected = reviewing
        .work_driver_pause(&reviewing.get(work)?)?
        .ok_or("missing personal pause")?;
    let approve = |jobs: &JobStore| {
        jobs.unblock_reviewed(
            work,
            Some(&selected.approval_id),
            Timestamp::now(),
            ApprovalActor::Operator {
                id: "fixture-owner".into(),
            },
            Some(ANSWER.into()),
        )
    };
    // Discard the first response and read the actual commitment on reopen.
    approve(&reopen())?;
    let current = reopen();
    let ready = current.get(work)?;
    let release = current.get_approval(work)?.ok_or("missing release")?;
    assert_eq!(release.unblocked_lease_epoch, Some(first.token.epoch));
    assert_eq!(release.revision, ready.revision);
    assert!(approve(&current).is_err());
    assert!(current.claim_exact(&first_ready, &request()).is_err());
    assert_eq!(recoverable()?, vec![work.clone()]);
    let second = current.claim_exact(&ready, &request())?;
    let running = current.get(work)?;
    assert_eq!(running.lease_epoch, 2);
    assert_eq!(running.job.attempts, 0);
    assert_eq!(
        crate::chat_work_driver::released_pause(&current, &running, &state).as_ref(),
        Some(&release)
    );
    let late = reopen();
    assert!(late.claim_exact(&ready, &request()).is_err());
    assert!(late.complete(work, &pause).is_err());
    let stale_success = CompleteRequest {
        token: first.token.clone(),
        completed_at: Timestamp::now(),
        outcome: JobOutcome::Succeeded { result: json!({}) },
    };
    assert!(late.complete(work, &stale_success).is_err());
    assert_eq!(current.get(work)?, running);

    let abandoned = state.clone();
    state.paused_lease_epoch = None;
    state.updated_at = Timestamp::now();
    write_state_sidecar(&current, &second.token, &state)?;
    assert!(write_state_sidecar(&late, &first.token, &abandoned).is_err());
    assert_eq!(read_state_sidecar(&current, work)?.as_ref(), Some(&state));
    let done = CompleteRequest {
        token: second.token,
        completed_at: Timestamp::now(),
        outcome: JobOutcome::Succeeded { result: json!({}) },
    };
    current.complete(work, &done)?;
    let finished = current.get(work)?;
    assert_eq!(finished.job.state, JobState::Completed);
    assert!(late.complete(work, &done).is_err());
    assert!(late.complete(work, &pause).is_err());
    assert!(approve(&late).is_err());
    assert!(recoverable()?.is_empty());
    assert_eq!(late.get(work)?, finished);
    assert_eq!(late.get_approval(work)?.as_ref(), Some(&release));
    assert_eq!(read_state_sidecar(&late, work)?.as_ref(), Some(&state));

    let events = events.try_iter().collect::<Vec<_>>();
    assert_eq!(
        events.iter().map(|event| event.state).collect::<Vec<_>>(),
        [
            JobState::Running,
            JobState::Blocked,
            JobState::Ready,
            JobState::Running,
            JobState::Completed,
        ]
    );
    assert!(events.iter().all(|event| &event.work_id == work));
    assert!(
        events
            .windows(2)
            .all(|pair| pair[0].revision < pair[1].revision)
    );
    assert_eq!(events[2].revision, release.revision);
    assert_eq!(events[4].revision, finished.revision);
    Ok(())
}
