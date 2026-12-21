use super::*;
use harw_protocol::uia::{AssistantInstanceRef, CoordinatorRef};
use harw_types::DeviceId;
use std::{fs::Permissions, os::unix::fs::PermissionsExt};

fn choice(model: &str, effort: Option<&str>) -> AssistantModelChoice {
    AssistantModelChoice {
        provider: "gateway".into(),
        model: model.into(),
        effort: effort.map(str::to_owned),
    }
}

#[test]
fn catalog_accepts_exact_review_once_and_fences_old_scope() -> Result<(), Box<dyn std::error::Error>>
{
    let dir = tempfile::Builder::new()
        .permissions(Permissions::from_mode(0o700))
        .tempdir()?;
    let catalog = PersonalUiaCatalog::open(dir.path())?;
    let mut record = crate::uia_catalog::tests::test_record()?;
    let grant = NonZeroU64::MIN;
    record.model_route = Some(PersonalUiaModelRoute {
        provider: ProviderId::try_from_str("gateway")?,
        model: ModelId::try_from_str("first")?,
    });
    let second = choice("other", Some("high"));
    record.profile_policy = Some(PersonalUiaProfilePolicy {
        owner_device: DeviceId::try_from_str("owner")?,
        membership_revision: 1,
        destinations: [("gateway".to_owned(), ContentDigest::of(b"approved"))].into(),
        device_choices: Some(PersonalUiaDeviceChoices {
            approved_revision: record.config_revision,
            approved: vec![choice("first", None), second.clone()],
            selected: 0,
        }),
    });
    let request = AssistantSettingsRequest {
        instance: AssistantInstanceRef {
            key: record.instance.clone(),
            coordinator: CoordinatorRef {
                node: record.coordinator_node.clone(),
                key_fingerprint: record.coordinator_key,
                epoch: NonZeroU64::MIN,
            },
        },
        definition: record.definition.clone(),
        config_revision: record.config_revision,
        change: None,
    };
    catalog.compare_and_set(None, &record)?;
    let (_, review) = record.prepare_settings(&request, grant)?;
    assert!(review.change_request(&choice("first", None)).is_err());
    assert!(
        review
            .change_request(&choice("other", Some("max")))
            .is_err()
    );
    let change = review.change_request(&second)?;
    assert!(
        record
            .prepare_settings(&change, grant.checked_add(1).ok_or("grant")?)
            .is_err()
    );
    let (next, applied) = record.prepare_settings(&change, grant)?;
    assert!(applied.validate_for(&change).is_ok());
    assert_eq!(next.device_effort(), Some(ReasoningEffort::High));
    assert!(next.same_route_authority(&record));
    assert!(next.settings_scope()? == record.settings_scope()?);
    assert!(catalog.try_commit_settings(&record, &next).is_err());
    catalog.install_profile_route_guard(|_| true)?;
    let mut wrong = next.clone();
    wrong.canonical_session = harw_types::SessionId::try_from_str("foreign")?;
    assert!(catalog.try_commit_settings(&record, &wrong).is_err());
    catalog.try_commit_settings(&record, &next)?;
    assert!(catalog.try_commit_settings(&record, &next).is_err());
    let mut changed = next.clone();
    changed
        .profile_policy
        .as_mut()
        .ok_or("policy")?
        .destinations
        .insert("gateway".to_owned(), ContentDigest::of(b"changed"));
    assert!(next.settings_scope()? != changed.settings_scope()?);
    assert!(!changed.same_route_authority(&next));
    Ok(())
}
