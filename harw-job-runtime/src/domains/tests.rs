use super::*;
use harw_job_core::NamespaceSegment;
use std::num::NonZeroU32;
use std::time::Duration;
use tokio::sync::oneshot;

fn count(value: u32) -> Result<NonZeroU32, Box<dyn std::error::Error>> {
    NonZeroU32::new(value).ok_or_else(|| "invalid count".into())
}

#[tokio::test]
async fn separate_thread_and_bounded_admission() -> Result<(), Box<dyn std::error::Error>> {
    let mut owner = RuntimeDomain::start(NamespaceSegment::new("tools")?, count(1)?, count(2)?)?;
    let handle = owner.handle();
    let caller = std::thread::current().id();
    let (release, blocker) = oneshot::channel();
    let work = handle.try_spawn(async move {
        let _ = blocker.await;
        std::thread::current().id()
    })?;
    assert!(matches!(
        handle.try_spawn(async {}),
        Err(DomainError::Saturated)
    ));
    release.send(()).map_err(|_| "worker ended early")?;
    let worker = tokio::time::timeout(Duration::from_secs(2), work).await??;
    assert_ne!(worker, caller);
    owner.shutdown().await?;
    owner.shutdown().await?;
    assert!(matches!(
        handle.try_spawn(async {}),
        Err(DomainError::Closed)
    ));
    Ok(())
}

#[tokio::test]
async fn drain_preserves_accepted_work_and_closes_admission()
-> Result<(), Box<dyn std::error::Error>> {
    let mut owner =
        RuntimeDomain::start(NamespaceSegment::new("workdriver")?, count(2)?, count(1)?)?;
    let handle = owner.handle();
    let (release, blocker) = oneshot::channel();
    let task = handle.try_spawn(async move { blocker.await.map(|()| 42) })?;
    let drain = tokio::spawn(async move { owner.shutdown().await });
    tokio::time::timeout(Duration::from_secs(2), async {
        while handle.is_accepting() {
            tokio::task::yield_now().await;
        }
    })
    .await?;
    assert!(matches!(
        handle.try_spawn(async {}),
        Err(DomainError::Closed)
    ));
    assert!(!drain.is_finished());
    release.send(()).map_err(|_| "worker ended early")?;
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), task).await???,
        42
    );
    tokio::time::timeout(Duration::from_secs(2), drain).await???;
    Ok(())
}

#[tokio::test]
async fn drop_is_nonblocking_and_fences_cloned_handle() -> Result<(), Box<dyn std::error::Error>> {
    let owner = RuntimeDomain::start(NamespaceSegment::new("memory")?, count(1)?, count(1)?)?;
    let handle = owner.handle();
    let task = handle.try_spawn(std::future::pending::<()>())?;
    drop(owner);
    assert!(matches!(
        handle.try_spawn(async {}),
        Err(DomainError::Closed)
    ));
    let cancelled = tokio::time::timeout(Duration::from_secs(2), task).await?;
    assert!(cancelled.is_err_and(|e| e.is_cancelled()));
    Ok(())
}

#[tokio::test]
async fn cancelled_drain_can_be_retried_or_explicitly_aborted()
-> Result<(), Box<dyn std::error::Error>> {
    let mut owner = RuntimeDomain::start(NamespaceSegment::new("gateway")?, count(1)?, count(1)?)?;
    let handle = owner.handle();
    let task = handle.try_spawn(std::future::pending::<()>())?;
    assert!(
        tokio::time::timeout(Duration::from_millis(20), owner.shutdown())
            .await
            .is_err()
    );
    assert!(!handle.is_accepting());
    assert!(!task.is_finished());
    drop(owner);
    let cancelled = tokio::time::timeout(Duration::from_secs(2), task).await?;
    assert!(cancelled.is_err_and(|e| e.is_cancelled()));
    Ok(())
}

#[test]
fn rejects_impossible_capacity_before_starting_worker() -> Result<(), Box<dyn std::error::Error>> {
    assert!(matches!(
        RuntimeDomain::start(
            NamespaceSegment::new("tools")?,
            count(MAX_IN_FLIGHT + 1)?,
            count(1)?
        ),
        Err(DomainError::InvalidLimits)
    ));
    assert!(matches!(
        RuntimeDomain::start(
            NamespaceSegment::new("tools")?,
            count(1)?,
            count(MAX_BLOCKING_THREADS + 1)?
        ),
        Err(DomainError::InvalidLimits)
    ));
    Ok(())
}
