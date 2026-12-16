//! Force the real epoch mutex to be unavailable during a status read.
//! No scheduler race or network timing determines the outcome.

use std::{
    sync::{Mutex, mpsc},
    time::Duration,
};

use tokio::sync::{Notify, oneshot};

use super::*;

async fn setup(
    host: &SessionHost,
    root: &Path,
) -> TestResult<(Jobs, Arc<PersonalUiaGrantStore>, NonZeroU64)> {
    let record = create_record(root)?;
    let viewer = member("tablet", "owner", "tenant", 41)?;
    let (author, instance, grants) = mount(
        host,
        root,
        &record,
        Arc::new(|effect| effect()),
        std::slice::from_ref(&viewer),
    )
    .await?;
    let origin = author
        .admit_persistent_uia(instance.key.instance_id.clone(), SendMessage)
        .await?;
    let revision = grants.grant(&viewer, None, Timestamp::MAX, &[ObserveActivity])?;
    let jobs = Jobs::new(
        instance,
        record.config_revision,
        origin.member().clone(),
        viewer,
    )?;
    jobs.install(host)?;
    Ok((jobs, grants, revision))
}

fn contended(
    host: &SessionHost,
    attempts: &Arc<AtomicUsize>,
    always: bool,
    after_pending: impl Fn() -> Result<(), HostError> + Send + Sync + 'static,
) -> AssistantSendGate {
    let host = Arc::downgrade(&host.inner);
    let attempts = Arc::clone(attempts);
    Arc::new(move |effect| {
        if attempts.fetch_add(1, Ordering::SeqCst) != 0 && !always {
            return effect();
        }
        let host = host.upgrade().ok_or(HostError::Revoked)?;
        {
            // Enter the exact carrier and grant gates. Only the inner
            // owner fence is unavailable on this attempt.
            let _held = host
                .owner_epoch_effect
                .try_lock()
                .map_err(|_| HostError::Revoked)?;
            effect()?;
        }
        after_pending()
    })
}

#[tokio::test]
async fn separate_status_visits_retry_contention_without_repeating_the_provider() -> TestResult {
    let fx = fixture()?;
    let root = tempfile::tempdir()?;
    let (jobs, grants, revision) = setup(&fx.host, root.path()).await?;
    let attempts = Arc::new(AtomicUsize::new(0));
    let gate = contended(&fx.host, &attempts, false, || Ok(()));
    let cycle = visit(&fx.host, &jobs.viewer, 835, gate.clone()).await?;
    let driver = visit(&fx.host, &jobs.viewer, 836, gate).await?;

    let (status, guard) = cycle
        .read_persistent_uia_job_status(jobs.cycle.clone())
        .await?;
    assert_eq!(status.state, AssistantJobState::Completed);
    assert_eq!(attempts.load(Ordering::SeqCst), 2);
    assert_eq!(jobs.reads.load(Ordering::SeqCst), 1);
    guard.release(&mut || Ok(()))?;

    attempts.store(0, Ordering::SeqCst);
    let (status, guard) = driver
        .read_persistent_uia_work_driver_status(jobs.driver.clone())
        .await?;
    assert_eq!(status.state, AssistantJobState::Running);
    assert_eq!(attempts.load(Ordering::SeqCst), 2);
    assert_eq!(jobs.reads.load(Ordering::SeqCst), 2);
    guard.release(&mut || Ok(()))?;

    // A replacement with identical capabilities must not silently renew
    // either the pending request or a sampled reply.
    attempts.store(0, Ordering::SeqCst);
    let member = jobs.viewer.clone();
    let gate = contended(&fx.host, &attempts, false, move || {
        grants.grant(&member, Some(revision), Timestamp::MAX, &[ObserveActivity])?;
        Ok(())
    });
    let stale = visit(&fx.host, &jobs.viewer, 837, gate).await?;
    assert!(matches!(
        stale
            .read_persistent_uia_job_status(jobs.cycle.clone())
            .await,
        Err(HostError::Revoked)
    ));
    assert_eq!(attempts.load(Ordering::SeqCst), 2);
    assert_eq!(jobs.reads.load(Ordering::SeqCst), 2);
    assert!(matches!(
        guard.release(&mut || Ok(())),
        Err(PortError::Revoked)
    ));
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn cancelled_or_expired_status_wait_never_calls_the_provider() -> TestResult {
    let fx = fixture()?;
    let root = tempfile::tempdir()?;
    let (jobs, _grants, _) = setup(&fx.host, root.path()).await?;
    let attempts = Arc::new(AtomicUsize::new(0));
    let pending = Arc::new(Notify::new());
    let signal = Arc::clone(&pending);
    let gate = contended(&fx.host, &attempts, true, move || {
        signal.notify_one();
        Ok(())
    });
    let reader = visit(&fx.host, &jobs.viewer, 835, gate).await?;
    let mut cancelled = Box::pin(reader.read_persistent_uia_job_status(jobs.cycle.clone()));
    tokio::select! {
        () = pending.notified() => {}
        _ = &mut cancelled => return Err("status did not wait for the busy gate".into()),
    }
    drop(cancelled);
    tokio::time::advance(Duration::from_secs(2)).await;
    assert_eq!(attempts.load(Ordering::SeqCst), 1);

    let mut expired = Box::pin(reader.read_persistent_uia_work_driver_status(jobs.driver.clone()));
    tokio::select! {
        () = pending.notified() => {}
        _ = &mut expired => return Err("busy gate failed before its deadline".into()),
    }
    tokio::time::advance(Duration::from_secs(2)).await;
    assert!(matches!(expired.await, Err(HostError::Busy(_))));
    assert_eq!(attempts.load(Ordering::SeqCst), 2);
    assert_eq!(jobs.reads.load(Ordering::SeqCst), 0);
    Ok(())
}

#[tokio::test]
async fn first_status_attempt_checks_drop_and_expiry_inside_the_carrier() -> TestResult {
    const LIMIT: Duration = Duration::from_secs(5);
    let fx = fixture()?;
    let root = tempfile::tempdir()?;
    let (jobs, _grants, _) = setup(&fx.host, root.path()).await?;
    for (number, cancel) in [(835, true), (836, false)] {
        let (entered, inside) = oneshot::channel();
        let (resume, release) = mpsc::channel();
        let (returned, finished) = oneshot::channel();
        let once = Mutex::new(Some((entered, release, returned)));
        let gate: AssistantSendGate = Arc::new(move |effect| {
            let (entered, release, returned) = once
                .lock()
                .map_err(|_| HostError::Revoked)?
                .take()
                .ok_or(HostError::Revoked)?;
            // This runs on the blocking pool. Pause before the first
            // effect, when all policy guards are otherwise available.
            entered.send(()).map_err(|_| HostError::Revoked)?;
            release
                .recv_timeout(LIMIT)
                .map_err(|_| HostError::Revoked)?;
            let result = effect();
            returned.send(()).map_err(|_| HostError::Revoked)?;
            result
        });
        let reader = visit(&fx.host, &jobs.viewer, number, gate).await?;
        let mut read = Box::pin(reader.read_persistent_uia_job_status(jobs.cycle.clone()));
        tokio::select! {
            entered = inside => entered?,
            _ = &mut read => return Err("first status attempt bypassed the carrier".into()),
            () = tokio::time::sleep(LIMIT) => return Err("carrier did not enter".into()),
        }
        if cancel {
            drop(read);
            resume.send(())?;
        } else {
            // The gate has already entered. Let its one-second admission
            // budget expire before permitting the synchronous callback.
            tokio::time::sleep(Duration::from_millis(1_100)).await;
            resume.send(())?;
            assert!(matches!(
                tokio::time::timeout(LIMIT, read).await?,
                Err(HostError::Busy(_))
            ));
        }
        // Even a detached blocking task must have exited the callback
        // before we assert that it did not enter the provider.
        tokio::time::timeout(LIMIT, finished).await??;
        assert_eq!(jobs.reads.load(Ordering::SeqCst), 0);
    }
    Ok(())
}
