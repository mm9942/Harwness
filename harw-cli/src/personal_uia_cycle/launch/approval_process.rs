//! Local subprocess proof for the personal WorkDriver approval wait.

use std::process::Child;

use harw_ops::work_driver::read_state_sidecar;

use super::*;

const ANSWER: &str = "Verify-fixture-approval-4711";

/// Never leave a paused worker behind if an assertion fails before release.
struct Worker(Option<Child>);

impl Drop for Worker {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

pub(super) fn run(
    runtime: &tokio::runtime::Runtime,
    binary: &Path,
    home: &Path,
    profile: &Path,
    workspace: &Path,
    admission: goal_fixture::Admission,
    model: goal_worker::ModelBarrier,
) -> TestResult {
    let remote = profile.join(STATE_DIR_NAME).join("remote");
    let records = HostRecords::new(&remote.join("host"));
    let open = || -> TestResult<onion_overlap::FixtureHost> {
        runtime.block_on(async {
            tokio::time::timeout(
                PROCESS_TIMEOUT,
                onion_overlap::FixtureHost::open(home, profile, &remote, None),
            )
            .await
        })?
    };
    let close = |host: onion_overlap::FixtureHost| -> TestResult {
        runtime.block_on(async {
            tokio::time::timeout(PROCESS_TIMEOUT, host.ingress.shutdown()).await
        })?;
        Ok(())
    };
    let mut gateway = Some(open()?);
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
        let mut command = isolated_process(binary, home);
        command
            .current_dir(workspace)
            .args(["__local-work-driver", work.as_str()])
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        detach_command(&mut command);
        let mut worker = Worker(Some(command.spawn()?));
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
        let requests = model.probe.requests.load(Ordering::SeqCst);
        assert_eq!(model.probe.first_requests.load(Ordering::SeqCst), 1);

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

        let approve = isolated_process(binary, home)
            .current_dir(workspace)
            .args(["jobs", "approve", work.as_str(), "--note", ANSWER])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        assert!(
            goal_worker::wait_child(approve)
                .map_err(|e| e.to_string())?
                .success()
        );
        let child = worker.0.take().ok_or("missing original worker")?;
        assert!(
            goal_worker::wait_child(child)
                .map_err(|e| e.to_string())?
                .success()
        );

        let approval = reopened
            .get_approval(work)?
            .ok_or("missing durable approval")?;
        assert_eq!(approval.work_id, *work);
        assert_eq!(approval.unblocked_lease_epoch, Some(1));
        assert_eq!(approval.note.as_deref(), Some(ANSWER));
        let finished = reopened.get(work)?;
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
