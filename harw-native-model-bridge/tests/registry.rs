use harw_digest::ContentDigest;
use harw_native_model_bridge::registry::{FeatureAbi, PackId, Registry, RegistryError};

const INTERFACE: &[u8] = b"synthetic/recall-metadata/v1";

fn release(version: &[u8]) -> PackId {
    PackId(ContentDigest::of(version))
}

#[test]
fn exact_release_and_interface_select_the_original_factory() {
    let mut registry = Registry::<u8, u8>::default();
    let abi = FeatureAbi::RecallMetadataV1;
    let first = release(b"fixture.model.review@1/1.0.0");
    let second = release(b"fixture.model.review@1/1.0.1");
    let pin = ContentDigest::of(INTERFACE);

    registry.register(first, abi, INTERFACE, |n| n).unwrap();
    assert_eq!(
        registry.resolve(second, abi, pin).err(),
        Some(RegistryError::Unregistered)
    );
    assert_eq!(
        registry.register(first, abi, b"other", |_| 0),
        Err(RegistryError::Duplicate)
    );
    assert_eq!(
        registry
            .resolve(first, abi, ContentDigest::of(b"other"))
            .err(),
        Some(RegistryError::InterfaceMismatch)
    );
    registry.register(second, abi, INTERFACE, |_| 9).unwrap();
    assert_eq!(registry.resolve(first, abi, pin).unwrap()(3), 3);
    assert_eq!(registry.resolve(second, abi, pin).unwrap()(3), 9);
}

#[test]
fn invalid_entries_leave_the_slot_free_and_lookup_is_passive() {
    let pack = release(b"fixture");
    let abi = FeatureAbi::RecallMetadataV1;
    let mut registry = Registry::<(), ()>::default();
    let zero = PackId("0".repeat(64).parse().unwrap());
    assert_eq!(
        registry.register(zero, abi, INTERFACE, |_| ()),
        Err(RegistryError::InvalidPin)
    );
    assert_eq!(
        registry.register(pack, abi, b"", |_| ()),
        Err(RegistryError::InvalidPin)
    );
    registry
        .register(pack, abi, INTERFACE, |_| panic!("unexpected factory call"))
        .unwrap();
    assert!(
        registry
            .resolve(pack, abi, ContentDigest::of(INTERFACE))
            .is_ok()
    );
}

#[test]
fn optional_channels_follow_the_build_and_never_fall_back_to_recall() {
    let mut registry = Registry::<(), u8>::default();
    let pack = release(b"multi-channel fixture");
    let pin = ContentDigest::of(INTERFACE);
    registry
        .register(pack, FeatureAbi::RecallMetadataV1, INTERFACE, |_| 1)
        .unwrap();

    for (abi, enabled) in [
        (FeatureAbi::WorkStateV1, cfg!(feature = "work-state")),
        (FeatureAbi::SessionContextV1, cfg!(feature = "session-context")),
    ] {
        if enabled {
            assert_eq!(
                registry.resolve(pack, abi, pin).err(),
                Some(RegistryError::Unregistered)
            );
            registry.register(pack, abi, INTERFACE, |_| 2).unwrap();
            assert_eq!(registry.resolve(pack, abi, pin).unwrap()(()), 2);
        } else {
            assert_eq!(
                registry.register(pack, abi, INTERFACE, |_| 2),
                Err(RegistryError::FeatureDisabled)
            );
            assert_eq!(
                registry.resolve(pack, abi, pin).err(),
                Some(RegistryError::FeatureDisabled)
            );
        }
    }
}
