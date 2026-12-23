//! Kill the writer, including its in-process lock guards, at each durable
//! boundary. The parent reopens the store without any shared memory.
use std::{
    fs,
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use super::*;

const PREFIX: &str = "harw-test-approval-interruption-";
const PHASE: &str = "HARW_APPROVAL_FIXTURE_PHASE";
const TEST: &str = "job_store::tests::interruption::release_survives_only_its_committed_checkpoint_across_writer_death";
const TIMEOUT: Duration = Duration::from_secs(20);

fn request() -> ClaimRequest {
    ClaimRequest {
        worker_id: "fixture-resume".into(),
        lease_ttl: SignedDuration::from_secs(60),
        now: Timestamp::now(),
    }
}

fn hold_for_interruption(root: &Path) -> SessionStoreResult<()> {
    fs::File::create_new(root.join("at-transition"))?.sync_all()?;
    thread::sleep(TIMEOUT);
    Err(SessionStoreError::Io(std::io::Error::other(
        "writer was not interrupted",
    )))
}

fn child(phase: &str) -> TestResult {
    let root = std::env::current_dir()?;
    if root != root.canonicalize()?
        || !root
            .file_name()
            .and_then(|s| s.to_str())
            .is_some_and(|s| s.starts_with(PREFIX))
    {
        return Err(TestError::Unexpected(
            "isolated approval fixture required".into(),
        ));
    }
    let jobs = JobStore::new(&root);
    let id = WorkId::from_str("personal-approval");
    if let Some(name) = phase.strip_prefix("contender-") {
        assert!(matches!(name, "a" | "b"));
        let ready = jobs.get(&id)?;
        assert_eq!(ready.job.state, JobState::Ready);
        fs::File::create_new(root.join(format!("waiting-{name}")))?;
        wait_for(&root.join("race"))?;
        match jobs.claim_exact(&ready, &request()) {
            Ok(claim) => {
                assert_eq!(claim.token.epoch, 2);
                fs::File::create_new(root.join(format!("winner-{name}")))?;
            }
            Err(
                SessionStoreError::JobClaimChanged { .. }
                | SessionStoreError::JobLockContended { .. },
            ) => {}
            Err(error) => return Err(error.into()),
        }
        return Ok(());
    }
    let blocked = jobs.get(&id)?;
    let pause = jobs
        .work_driver_pause(&blocked)?
        .ok_or(TestError::Missing("pause"))?;
    jobs.unblock_reviewed_checked(
        &id,
        Some(&pause.approval_id),
        Timestamp::now(),
        operator(),
        Some("authorized".into()),
        || {
            if phase == "before-ready" {
                hold_for_interruption(&root)
            } else {
                Ok(())
            }
        },
    )?;
    match phase {
        "after-ready" => hold_for_interruption(&root)?,
        "before-running" => {
            let ready = jobs.get(&id)?;
            jobs.claim_select(&id, &request(), Some(&ready), || {
                hold_for_interruption(&root)
            })?;
        }
        _ => return Err(TestError::Unexpected("unexpected transition".into())),
    }
    Err(TestError::Unexpected("writer escaped interruption".into()))
}

fn wait_for(marker: &Path) -> TestResult {
    let start = Instant::now();
    while !marker.try_exists()? {
        if start.elapsed() >= TIMEOUT {
            return Err(TestError::Unexpected("transition timed out".into()));
        }
        thread::sleep(Duration::from_millis(10));
    }
    Ok(())
}

struct Process(Child);
impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn spawn(root: &Path, phase: &str) -> TestResult<Process> {
    Ok(Process(
        Command::new(std::env::current_exe()?)
            .env_clear()
            .current_dir(root)
            .env(PHASE, phase)
            .args(["--exact", TEST])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn()?,
    ))
}

fn race(root: &Path, jobs: &JobStore, ready: &StoredJob) -> TestResult {
    let mut a = spawn(root, "contender-a")?;
    let mut b = spawn(root, "contender-b")?;
    wait_for(&root.join("waiting-a"))?;
    wait_for(&root.join("waiting-b"))?;
    fs::File::create_new(root.join("race"))?;
    assert!(a.0.wait()?.success());
    assert!(b.0.wait()?.success());
    assert_ne!(
        root.join("winner-a").try_exists()?,
        root.join("winner-b").try_exists()?
    );
    let running = jobs.get(&ready.job.id)?;
    assert_eq!(running.lease_epoch, 2);
    assert_eq!(running.job.state, JobState::Running);
    assert!(jobs.claim_exact(ready, &request()).is_err());
    assert!(jobs.claim(&ready.job.id, &request()).is_err());
    Ok(())
}

#[test]
fn release_survives_only_its_committed_checkpoint_across_writer_death() -> TestResult {
    if let Ok(phase) = std::env::var(PHASE) {
        return child(&phase);
    }
    for phase in ["before-ready", "after-ready", "before-running"] {
        for cancel in [false, true] {
            let temp = tempfile::Builder::new().prefix(PREFIX).tempdir()?;
            let root = temp.path();
            let jobs = JobStore::new(root);
            let id = admit_personal_driver(&jobs, root)?.job.id;
            let blocked = park_personal_driver(&jobs, &id, "Continue this checkpoint?")?;
            let pause = jobs
                .work_driver_pause(&blocked)?
                .ok_or(TestError::Missing("pause"))?;
            let mut writer = spawn(root, phase)?;
            wait_for(&root.join("at-transition"))?;
            writer.0.kill()?;
            assert!(!writer.0.wait()?.success());
            let reopened = JobStore::new(root);
            let observed = reopened.get(&id)?;
            let committed = phase != "before-ready";
            assert_eq!(reopened.get_approval(&id)?.is_some(), committed);
            if committed {
                assert_eq!(observed.job.state, JobState::Ready);
            } else {
                assert_eq!(observed, blocked);
                assert!(reopened.claim(&id, &request()).is_err());
            }
            if cancel {
                reopened.cancel_or_deny_blocked(
                    &id,
                    &CancelRequest {
                        cancelled_at: Timestamp::now(),
                        cancelled_by: operator(),
                        reason: "stop".into(),
                    },
                )?;
                let stopped = JobStore::new(root);
                assert_eq!(stopped.get(&id)?.job.state, JobState::Cancelled);
                assert!(stopped.claim_exact(&observed, &request()).is_err());
                assert!(stopped.claim(&id, &request()).is_err());
                assert!(
                    stopped
                        .unblock_reviewed(
                            &id,
                            Some(&pause.approval_id),
                            Timestamp::now(),
                            operator(),
                            Some("late".into())
                        )
                        .is_err()
                );
                continue;
            }
            let metadata = reopened.store()?;
            let write = |bytes: &[u8]| {
                metadata
                    .write_sidecar("work_driver", id.as_str(), bytes)
                    .map_err(ctx("checkpoint"))
            };
            let mut changed: serde_json::Value = serde_json::from_slice(&pause.checkpoint)?;
            changed["paused_question"] = serde_json::json!("Different question");
            write(&serde_json::to_vec(&changed)?)?;
            assert!(reopened.claim_exact(&observed, &request()).is_err());
            assert!(reopened.claim(&id, &request()).is_err());
            assert!(
                reopened
                    .unblock_reviewed(
                        &id,
                        Some(&pause.approval_id),
                        Timestamp::now(),
                        operator(),
                        Some("changed".into())
                    )
                    .is_err()
            );
            assert_eq!(reopened.get(&id)?, observed);
            write(&pause.checkpoint)?;
            if !committed {
                reopened.unblock_reviewed(
                    &id,
                    Some(&pause.approval_id),
                    Timestamp::now(),
                    operator(),
                    Some("reapproved".into()),
                )?;
            }
            let approval = reopened
                .get_approval(&id)?
                .ok_or(TestError::Missing("committed release"))?;
            assert_eq!(
                approval.note.as_deref(),
                Some(if committed {
                    "authorized"
                } else {
                    "reapproved"
                })
            );
            let ready = reopened.get(&id)?;
            race(root, &reopened, &ready)?;
            assert_eq!(JobStore::new(root).get_approval(&id)?, Some(approval));
        }
    }
    Ok(())
}

#[test]
fn legacy_flat_decision_retains_its_epoch_and_never_grants_a_direct_claim() -> TestResult {
    let temp = tempfile::tempdir()?;
    let jobs = JobStore::new(temp.path());
    let id = admit_personal_driver(&jobs, temp.path())?.job.id;
    let blocked = park_personal_driver(&jobs, &id, "Continue?")?;
    let pause = jobs
        .work_driver_pause(&blocked)?
        .ok_or(TestError::Missing("pause"))?;
    jobs.unblock_reviewed(
        &id,
        Some(&pause.approval_id),
        Timestamp::now(),
        operator(),
        Some("yes".into()),
    )?;
    let ready = jobs.get(&id)?;
    let mut flat = jobs
        .get_approval(&id)?
        .ok_or(TestError::Missing("approval"))?;
    let metadata = jobs.store()?;
    let write = |approval: &JobApproval| -> TestResult {
        metadata
            .write_sidecar(APPROVALS_KIND, id.as_str(), &serde_json::to_vec(approval)?)
            .map_err(ctx("legacy approval"))?;
        Ok(())
    };
    flat.unblocked_lease_epoch = None;
    write(&flat)?;
    assert!(jobs.claim_exact(&ready, &request()).is_err());
    flat.unblocked_lease_epoch = Some(ready.lease_epoch);
    write(&flat)?;
    let mut ordinary = work_driver_workspace_digest(temp.path())
        .as_bytes()
        .to_vec();
    metadata
        .write_sidecar(WORK_DRIVER_LAUNCHES, id.as_str(), &ordinary)
        .map_err(ctx("replace launch"))?;
    assert!(jobs.claim_exact(&ready, &request()).is_err());
    assert!(jobs.claim(&id, &request()).is_err());
    assert!(
        !jobs
            .work_driver_ready_for_serve(&id, Some(temp.path()))
            .unwrap_or(false)
    );
    assert_eq!(jobs.get(&id)?, ready);
    ordinary.extend_from_slice(ContentDigest::of(DRIVER_ROUTE).as_bytes());
    metadata
        .write_sidecar(WORK_DRIVER_LAUNCHES, id.as_str(), &ordinary)
        .map_err(ctx("restore launch"))?;
    let reopened = JobStore::new(temp.path());
    assert_eq!(reopened.claim_exact(&ready, &request())?.token.epoch, 2);
    assert!(reopened.claim_exact(&ready, &request()).is_err());
    Ok(())
}
