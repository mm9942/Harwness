use std::{io, os::fd::BorrowedFd};

use super::*;

struct Refuse;

impl RelaySocketProtector for Refuse {
    fn protect(&self, _: BorrowedFd<'_>) -> io::Result<()> {
        Err(io::ErrorKind::PermissionDenied.into())
    }
}

#[test]
fn vpn_claim_and_loss_never_fall_back_to_the_previous_plain_generation() -> Result<(), OnionError> {
    let protection: Arc<dyn RelaySocketProtector> = Arc::new(Refuse);
    let mut routes = RelayRoutes::new();
    assert!(routes.claim_ordinary(1));
    routes.set_ordinary(1, Some((19, protection.clone())));
    let plain = routes.snapshot()?;
    assert!(plain.is_current());

    routes.claim_vpn(20);
    assert!(!plain.is_current());
    routes.set_ordinary(1, Some((19, protection.clone())));
    assert!(matches!(
        routes.snapshot(),
        Err(OnionError::RelayNetworkUnavailable)
    ));
    routes.set_vpn(20, 1, protection.clone());
    let first = routes.snapshot()?;
    assert!(first.is_current());
    routes.claim_vpn(20);
    assert!(
        first.is_current(),
        "a duplicate owner claim is not a network change"
    );

    routes.stop_vpn(20, 1);
    assert!(!first.is_current());
    assert!(matches!(
        routes.snapshot(),
        Err(OnionError::RelayNetworkUnavailable)
    ));
    routes.set_vpn(20, 2, protection.clone());
    let replacement = routes.snapshot()?;
    assert!(replacement.generation() > first.generation());
    routes.stop_vpn(20, 1);
    routes.release_vpn(19);
    assert!(replacement.is_current());
    routes.release_vpn(20);
    assert!(!replacement.is_current());
    assert!(matches!(
        routes.snapshot(),
        Err(OnionError::RelayNetworkUnavailable)
    ));

    routes.set_ordinary(1, Some((19, protection)));
    assert!(routes.snapshot()?.generation() > replacement.generation());
    Ok(())
}

#[test]
fn ordinary_handover_retires_old_lease_and_ignores_a_stale_observer() -> Result<(), OnionError> {
    let protection: Arc<dyn RelaySocketProtector> = Arc::new(Refuse);
    let mut routes = RelayRoutes::new();
    assert!(routes.claim_ordinary(1));
    assert!(!routes.claim_ordinary(2));
    routes.set_ordinary(1, Some((19, protection.clone())));
    let first = routes.snapshot()?;
    routes.set_ordinary(1, Some((19, protection.clone())));
    assert!(first.is_current());
    routes.set_ordinary(1, Some((20, protection.clone())));
    let replacement = routes.snapshot()?;
    assert!(!first.is_current());
    assert!(replacement.generation() > first.generation());

    routes.release_ordinary(1);
    assert!(!replacement.is_current());
    assert!(routes.claim_ordinary(2));
    routes.set_ordinary(2, Some((19, protection.clone())));
    let current = routes.snapshot()?;
    routes.set_ordinary(1, None);
    routes.release_ordinary(1);
    assert!(current.is_current());
    assert!(current.generation() > replacement.generation());
    Ok(())
}
