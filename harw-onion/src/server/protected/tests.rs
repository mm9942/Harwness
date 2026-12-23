use std::{
    io,
    os::fd::BorrowedFd,
    sync::atomic::{AtomicUsize, Ordering},
    task::Poll,
};

use super::*;

type TestResult = Result<(), Box<dyn std::error::Error>>;

#[derive(Default)]
struct CountProtection(AtomicUsize);

impl RelaySocketProtector for CountProtection {
    fn protect(&self, _: BorrowedFd<'_>) -> io::Result<()> {
        self.0.fetch_add(1, Ordering::Relaxed);
        Err(io::ErrorKind::PermissionDenied.into())
    }
}

#[test]
fn withdrawing_one_role_lease_preserves_its_physical_generation_and_siblings() {
    let (physical_owner, physical) =
        ProtectedOnionNetworkOwner::new(NonZeroU64::MIN, Arc::new(CountProtection::default()));
    let (first_owner, first) = physical.role_lease();
    let (_second_owner, second) = physical.role_lease();
    assert_eq!(first.generation(), second.generation());
    first_owner.retire();
    assert!(!first.is_current());
    assert!(physical.is_current());
    assert!(second.is_current());
    physical_owner.retire();
    assert!(!second.is_current());
}

#[tokio::test]
async fn protected_stop_reports_the_native_join_verdict() -> TestResult {
    let dir = tempfile::tempdir()?;
    let config = OnionServerConfig::new(dir.path().join("state"), dir.path().join("cache"));
    let locator = OnionServer::provision_identity(&config)?;
    for confirmed in [false, true] {
        let scope = CancellationToken::new();
        let (_publication_owner, publication) = crate::publication::PublicationOwner::new_scoped(
            OnionServiceId::new("test-role")?,
            OnionPlane::Client,
            locator.clone(),
            LocatorGeneration::FIRST,
            None,
            Some(scope.clone()),
        )?;
        let (_send, status) = watch::channel(ProtectedPublisherStatus::Publishing);
        let publisher = ProtectedOnionPublisher {
            publication,
            network_generation: NonZeroU64::MIN,
            status,
            scope: scope.clone(),
            task: Some(tokio::spawn(async move { confirmed })),
        };
        let outcome = publisher.stop_and_join().await;
        if confirmed {
            outcome?;
        } else {
            assert!(matches!(outcome, Err(OnionError::TeardownUnconfirmed)));
        }
        assert!(scope.is_cancelled());
    }
    Ok(())
}

#[tokio::test]
async fn wrong_saved_identity_fails_before_protected_relay_bootstrap() -> TestResult {
    let dir = tempfile::tempdir()?;
    let mut config = OnionServerConfig::new(dir.path().join("state"), dir.path().join("cache"));
    let stored = OnionServer::provision_identity(&config)?;
    config.expected_locator = Some(crate::OnionLocator::new(stored.host(), stored.port() + 1)?);
    let protector = Arc::new(CountProtection::default());
    let (_owner, network) = ProtectedOnionNetworkOwner::new(NonZeroU64::MIN, protector.clone());
    let outcome = ProtectedOnionPublisher::launch(
        config,
        OnionServiceId::new("test-role")?,
        LocatorGeneration::FIRST,
        network,
        |_| {},
        |_| async {},
    )
    .await;
    assert!(matches!(outcome, Err(OnionError::Identity(_))));
    assert_eq!(protector.0.load(Ordering::Relaxed), 0);
    Ok(())
}

#[tokio::test]
async fn unpinned_or_retired_launch_has_no_plain_fallback() -> TestResult {
    let dir = tempfile::tempdir()?;
    let mut config = OnionServerConfig::new(dir.path().join("state"), dir.path().join("cache"));
    let protector = Arc::new(CountProtection::default());
    let (owner, network) = ProtectedOnionNetworkOwner::new(NonZeroU64::MIN, protector.clone());
    assert!(matches!(
        ProtectedOnionPublisher::launch(
            config.clone(),
            OnionServiceId::new("test-role")?,
            LocatorGeneration::FIRST,
            network.clone(),
            |_| {},
            |_| async {},
        )
        .await,
        Err(OnionError::Identity(_))
    ));
    owner.retire();
    config.expected_locator =
        Some("2gzyxa5ihm7nsggfxnu52rck2vv4rvmdlkiu3zzui5du4xyclen53wid.onion:443".parse()?);
    assert!(matches!(
        ProtectedOnionPublisher::launch(
            config.clone(),
            OnionServiceId::new("test-role")?,
            LocatorGeneration::FIRST,
            network,
            |_| {},
            |_| async {},
        )
        .await,
        Err(OnionError::RelayNetworkRetired)
    ));
    assert!(!config.state_dir.exists());
    assert_eq!(protector.0.load(Ordering::Relaxed), 0);
    Ok(())
}

#[tokio::test]
async fn role_view_starts_closed_and_cannot_rebind_after_owner_drop() -> TestResult {
    let dir = tempfile::tempdir()?;
    let mut config = OnionServerConfig::new(dir.path().join("state"), dir.path().join("cache"));
    let target = OnionServer::provision_identity(&config)?;
    config.expected_locator = Some(target.clone());
    let protector = Arc::new(CountProtection::default());
    let (owner, network) = ProtectedOnionNetworkOwner::new(NonZeroU64::MIN, protector.clone());
    let role = ProtectedOnionRole::new(config.clone(), network.clone())?;
    let old = role.outbound();

    assert!(!old.is_live());
    assert!(matches!(
        old.dial_peer(&target, Duration::from_secs(1)).await,
        Err(OnionError::RelayNetworkUnavailable)
    ));
    drop(role);
    old.retired().await;
    assert!(
        network.is_current(),
        "closing a role must not retire the physical owner"
    );

    // A replacement may reuse the configured identity and physical network,
    // but old observers must remain retired.
    let replacement = ProtectedOnionRole::new(config, network.clone())?;
    let new = replacement.outbound();
    assert!(matches!(
        old.dial_peer(&target, Duration::from_secs(1)).await,
        Err(OnionError::RelayNetworkRetired)
    ));
    assert!(matches!(
        new.dial_peer(&target, Duration::from_secs(1)).await,
        Err(OnionError::RelayNetworkUnavailable)
    ));
    owner.retire();
    tokio::time::timeout(Duration::from_secs(1), new.retired()).await?;
    assert_eq!(protector.0.load(Ordering::Relaxed), 0);
    Ok(())
}

#[tokio::test]
async fn roles_on_one_physical_generation_keep_independent_lifetimes() -> TestResult {
    let dir = tempfile::tempdir()?;
    let mut config = OnionServerConfig::new(dir.path().join("state"), dir.path().join("cache"));
    config.expected_locator = Some(OnionServer::provision_identity(&config)?);
    let (_owner, network) =
        ProtectedOnionNetworkOwner::new(NonZeroU64::MIN, Arc::new(CountProtection::default()));
    let first = ProtectedOnionRole::new(config.clone(), network.clone())?;
    let sibling = ProtectedOnionRole::new(config.clone(), network.clone())?;
    let sibling_view = sibling.outbound();
    drop(first);
    let target = config.expected_locator.unwrap();
    assert!(matches!(
        sibling_view
            .dial_peer(&target, Duration::from_secs(1))
            .await,
        Err(OnionError::RelayNetworkUnavailable)
    ));
    assert!(network.is_current());
    Ok(())
}

#[tokio::test]
async fn retirement_wakes_both_existing_read_and_write_without_relay_activity() -> TestResult {
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        sync::oneshot,
    };

    let physical = CancellationToken::new();
    let lifetime = physical.child_token();
    let independent = physical.child_token();
    let (io, _peer) = tokio::io::duplex(1);
    let (mut reader, mut writer) = tokio::io::split(scope_onion_stream(Box::pin(io), &lifetime));
    // Saturate the write direction and leave the remote side entirely idle.
    writer.write_all(b"x").await?;

    let (read_entered, read_started) = oneshot::channel();
    let read = tokio::spawn(async move {
        let mut bytes = [0; 1];
        let pending = reader.read(&mut bytes);
        tokio::pin!(pending);
        std::future::poll_fn(|cx| {
            assert!(pending.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;
        read_entered.send(()).unwrap();
        pending.await
    });
    let (write_entered, write_started) = oneshot::channel();
    let write = tokio::spawn(async move {
        let pending = writer.write(b"y");
        tokio::pin!(pending);
        std::future::poll_fn(|cx| {
            assert!(pending.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;
        write_entered.send(()).unwrap();
        pending.await
    });

    read_started.await?;
    write_started.await?;
    lifetime.cancel();
    for operation in [read, write] {
        let result = tokio::time::timeout(Duration::from_secs(1), operation).await??;
        assert!(matches!(result, Err(error) if error.kind() == io::ErrorKind::NotConnected));
    }
    let (sibling, mut peer) = tokio::io::duplex(1);
    let mut sibling = scope_onion_stream(Box::pin(sibling), &independent);
    sibling.write_all(b"y").await?;
    assert_eq!(peer.read_u8().await?, b'y');
    assert!(!physical.is_cancelled());
    Ok(())
}

#[tokio::test]
async fn mounted_role_keeps_only_weak_client_and_never_switches_publications() -> TestResult {
    use crate::{OnionClientConfig, client::vpn::protected_publisher_client};

    let dir = tempfile::tempdir()?;
    let mut config = OnionServerConfig::new(dir.path().join("state"), dir.path().join("cache"));
    let target = OnionServer::provision_identity(&config)?;
    config.expected_locator = Some(target.clone());
    let protector = Arc::new(CountProtection::default());
    let (network_owner, network) =
        ProtectedOnionNetworkOwner::new(NonZeroU64::MIN, protector.clone());
    let role = ProtectedOnionRole::new(config.clone(), network)?;
    let old = role.outbound();
    let client = protected_publisher_client(
        &OnionClientConfig::new(config.state_dir.clone(), config.cache_dir.clone()),
        protector.clone(),
        old.lifetime().clone(),
    )?;
    let count = Arc::strong_count(&client);
    let (_publisher_owner, publication) = crate::publication::PublicationOwner::new_scoped(
        OnionServiceId::new("test-role")?,
        OnionPlane::Client,
        target.clone(),
        LocatorGeneration::FIRST,
        None,
        Some(old.lifetime().clone()),
    )?;
    old.attach(&client, &publication)?;
    assert!(old.is_live());
    assert_eq!(Arc::strong_count(&client), count);
    assert!(old.attach(&client, &publication).is_err());

    network_owner.retire();
    old.retired().await;
    assert!(!publication.is_live());
    let generation = NonZeroU64::MIN.checked_add(1).unwrap();
    let (_next_owner, next) = ProtectedOnionNetworkOwner::new(generation, protector);
    let next_role = ProtectedOnionRole::new(config, next)?;
    assert!(!next_role.outbound().is_live());
    assert!(old.attach(&client, &publication).is_err());
    assert!(matches!(
        old.dial_peer(&target, Duration::from_secs(1)).await,
        Err(OnionError::RelayNetworkRetired)
    ));
    Ok(())
}
