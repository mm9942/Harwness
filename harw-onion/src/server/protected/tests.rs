use std::{
    io,
    os::fd::BorrowedFd,
    sync::atomic::{AtomicUsize, Ordering},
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
