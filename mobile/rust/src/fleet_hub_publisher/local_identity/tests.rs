use super::*;

#[test]
fn fleet_onion_provisioning_never_regenerates_after_a_reserved_key_is_lost() {
    assert_eq!(identity_step(false, false, false), IdentityStep::Provision);
    assert_eq!(identity_step(true, false, true), IdentityStep::Finish);
    assert_eq!(identity_step(true, true, true), IdentityStep::Current);
    assert_eq!(identity_step(true, false, false), IdentityStep::Unavailable);
    assert_eq!(identity_step(true, true, false), IdentityStep::Unavailable);
    assert_eq!(identity_step(false, false, true), IdentityStep::Unavailable);
    assert_eq!(identity_step(false, true, true), IdentityStep::Unavailable);
}

#[test]
fn fleet_onion_provisioning_preserves_the_original_device_and_locator_after_restart() -> Result<()>
{
    let home = tempfile::tempdir().map_err(|_| Error::Storage)?;
    let root = home.path().join("no-backup");
    std::fs::create_dir(&root).map_err(|_| Error::Storage)?;
    let pin = MobileFleetHubKeyPin {
        device_node_id: "enrolled-phone".into(),
        device_key_blake3: "11".repeat(32),
        hub_node_id: "independent-fleet-role".into(),
        transport_key_blake3: "22".repeat(32),
        surrender_key_version: 1,
        surrender_key_blake3: "33".repeat(32),
    };
    assert_eq!(resolve(&root, &pin, false), Err(Error::Unprepared));
    let original = resolve(&root, &pin, true)?;
    assert_eq!(resolve(&root, &pin, false)?, original);
    assert_eq!(resolve(&root, &pin, true)?, original);
    let mut different = pin.clone();
    different.device_key_blake3 = "44".repeat(32);
    assert_eq!(resolve(&root, &different, true), Err(Error::Invalid));

    let state = root.join("fleet-hub-role-v1/onion/state");
    std::fs::remove_dir_all(&state).map_err(|_| Error::Storage)?;
    assert_eq!(resolve(&root, &pin, true), Err(Error::Unavailable));
    assert_eq!(resolve(&root, &pin, true), Err(Error::Unavailable));
    Ok(())
}
