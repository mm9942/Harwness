use std::{fs::Permissions, os::unix::fs::PermissionsExt as _};

use harw_protocol::uia::{AssistantInstanceRef, CoordinatorRef};
use harw_types::{ModelId, ProviderId};

use super::{LifecycleChange::*, *};
use crate::uia_catalog::{PersonalUiaModelRoute, tests::test_record};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

fn setup() -> TestResult<(tempfile::TempDir, PersonalUiaCatalog, PersonalUiaRecord)> {
    let dir = tempfile::Builder::new()
        .permissions(Permissions::from_mode(0o700))
        .tempdir()?;
    let catalog = PersonalUiaCatalog::open(dir.path())?;
    let mut record = test_record()?;
    record.model_route = Some(PersonalUiaModelRoute {
        provider: ProviderId::try_from_str("local")?,
        model: ModelId::try_from_str("model")?,
    });
    catalog.compare_and_set(None, &record)?;
    Ok((dir, catalog, record))
}

fn live(record: &PersonalUiaRecord, epoch: NonZeroU64) -> AssistantInstanceRef {
    AssistantInstanceRef {
        key: record.instance.clone(),
        coordinator: CoordinatorRef {
            node: record.coordinator_node.clone(),
            key_fingerprint: record.coordinator_key,
            epoch,
        },
    }
}

#[test]
fn legacy_bytes_and_history_survive_a_pause_but_write_authority_does_not() -> TestResult {
    let (dir, catalog, original) = setup()?;
    let epoch = NonZeroU64::MIN;
    let instance = live(&original, epoch);
    let encoded = serde_json::to_string(&original)?;
    assert!(!encoded.contains("lifecycle"));
    let old: PersonalUiaRecord = serde_json::from_str(&encoded)?;
    assert!(old.is_active());
    assert_eq!(encoded, serde_json::to_string(&old)?);
    assert!(catalog.current_turn_route(&original));
    assert!(
        catalog
            .change_lifecycle(&original, Retire, epoch, None)
            .is_err()
    );
    let paused = catalog.change_lifecycle(&original, Pause, epoch, None)?;
    assert!(
        catalog
            .change_lifecycle(&original, Pause, epoch, None)
            .is_err()
    );
    assert!(catalog.read_for_coordinator(&instance)?.as_ref() == Some(&paused));
    assert!(!catalog.current_turn_route(&paused));
    assert!(
        catalog
            .with_current_delivery(&instance, &original, || Ok(()))
            .is_err()
    );
    assert!(
        catalog
            .with_current_turn(
                &instance,
                original.config_revision,
                &original.canonical_session,
                &original.definition,
                original.model_route.as_ref().ok_or("route")?,
                || Ok(()),
            )
            .is_err()
    );
    let intended = paused.lifecycle_successor(Resume, epoch, None)?;
    assert!(
        catalog
            .compare_and_set(Some(paused.config_revision), &intended)
            .is_err()
    );
    let reopened = PersonalUiaCatalog::open(dir.path())?;
    let active = reopened.change_lifecycle(&paused, Resume, epoch, None)?;
    assert!(catalog.current_turn_route(&active));
    assert!(active == intended);
    assert!(active.canonical_session == original.canonical_session);
    assert!(active.config_revision > paused.config_revision);
    assert!(
        catalog
            .change_lifecycle(&paused, Retire, epoch, None)
            .is_err()
    );
    let stopped = reopened.change_lifecycle(&active, Pause, epoch, None)?;
    let retired = reopened.change_lifecycle(&stopped, Retire, epoch, None)?;
    assert!(catalog.read_for_coordinator(&instance)?.is_none());
    assert!(catalog.read(&original.instance)?.as_ref() == Some(&retired));
    assert!(
        catalog
            .change_lifecycle(&retired, Resume, epoch, None)
            .is_err()
    );
    assert!(catalog.compare_and_set(None, &original).is_err());
    Ok(())
}

#[test]
fn release_can_only_move_forward_to_the_exact_receiver_and_transcript() -> TestResult {
    let (dir, catalog, original) = setup()?;
    let first = NonZeroU64::MIN;
    let next = first.checked_add(1).ok_or("epoch")?;
    let old = Some(ContentDigest::of(b"previous host"));
    let recipient = ContentDigest::of(b"new host");
    let local = Some(recipient);
    let checkpoint = ContentDigest::of(b"canonical state");
    let release = Release {
        recipient,
        checkpoint,
    };
    let claim = Accept { checkpoint };
    assert!(
        catalog
            .change_lifecycle(&original, release, first, old)
            .is_err()
    );
    let paused = catalog.change_lifecycle(&original, Pause, first, old)?;
    assert!(
        catalog
            .change_lifecycle(&paused, release, first, local)
            .is_err()
    );
    assert!(
        catalog
            .change_lifecycle(&paused, release, first, None)
            .is_err()
    );
    let released = catalog.change_lifecycle(&paused, release, first, old)?;
    assert!(
        catalog
            .read_for_coordinator(&live(&original, first))?
            .is_none()
    );
    assert!(
        catalog
            .change_lifecycle(&released, Resume, next, old)
            .is_err()
    );
    assert!(
        catalog
            .change_lifecycle(&released, claim, next, old)
            .is_err()
    );
    assert!(
        catalog
            .change_lifecycle(&released, claim, first, local)
            .is_err()
    );
    assert!(
        catalog
            .change_lifecycle(
                &released,
                Accept {
                    checkpoint: ContentDigest::of(b"old transcript"),
                },
                next,
                local
            )
            .is_err()
    );
    let receiver = PersonalUiaCatalog::open(dir.path())?;
    let accepted = receiver.change_lifecycle(&released, claim, next, local)?;
    assert!(!accepted.is_active());
    assert!(
        receiver
            .change_lifecycle(&released, claim, next, local)
            .is_err()
    );
    assert!(
        receiver
            .change_lifecycle(&accepted, Resume, next, old)
            .is_err()
    );
    assert!(
        receiver
            .change_lifecycle(&accepted, Resume, first, local)
            .is_err()
    );
    let resumed = receiver.change_lifecycle(&accepted, Resume, next, local)?;
    assert!(resumed.is_active());
    assert_eq!(resumed.lifecycle.host, local);
    assert!(
        receiver
            .read_for_coordinator(&live(&original, next))?
            .is_none()
    );
    receiver.install_custody_guard(move |record| record.lifecycle.host == local)?;
    assert!(receiver.install_custody_guard(|_| true).is_err());
    assert!(
        receiver
            .read_for_coordinator(&live(&original, first))?
            .is_none()
    );
    assert!(
        receiver
            .read_for_coordinator(&live(&original, next))?
            .as_ref()
            == Some(&resumed)
    );
    assert!(resumed.instance == original.instance);
    assert!(resumed.canonical_session == original.canonical_session);
    assert!(resumed.coordinator_key == original.coordinator_key);
    let mut unpinned = resumed.clone();
    unpinned.lifecycle = Default::default();
    unpinned.config_revision = resumed.config_revision.checked_add(1).ok_or("revision")?;
    assert!(
        receiver
            .compare_and_set(Some(resumed.config_revision), &unpinned)
            .is_err()
    );
    Ok(())
}

#[test]
fn a_busy_catalog_and_exhausted_revision_never_publish_a_transition() -> TestResult {
    let (_dir, catalog, original) = setup()?;
    let epoch = NonZeroU64::MIN;
    let _reader = catalog.try_read_lock()?;
    assert!(matches!(
        catalog.change_lifecycle(&original, Pause, epoch, None),
        Err(HostError::Busy(_))
    ));
    assert!(catalog.read(&original.instance)?.as_ref() == Some(&original));
    let exhausted = PersonalUiaRecord {
        config_revision: NonZeroU64::MAX,
        ..original
    };
    assert!(exhausted.lifecycle_successor(Pause, epoch, None).is_err());
    Ok(())
}
