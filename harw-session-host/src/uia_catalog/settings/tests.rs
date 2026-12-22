use super::*;
use crate::uia_catalog::LifecycleChange;
use harw_protocol::uia::{AssistantInstanceRef, AssistantSettingsChange, CoordinatorRef};
use harw_types::DeviceId;
use std::{fs::Permissions, os::unix::fs::PermissionsExt};

fn choice(model: &str, effort: Option<&str>) -> AssistantModelChoice {
    AssistantModelChoice {
        provider: "gateway".into(),
        model: model.into(),
        effort: effort.map(str::to_owned),
    }
}

fn route(model: &str) -> Result<PersonalUiaModelRoute, Box<dyn std::error::Error>> {
    Ok(PersonalUiaModelRoute {
        provider: ProviderId::try_from_str("gateway")?,
        model: ModelId::try_from_str(model)?,
    })
}

fn policy(
    device_choices: Option<PersonalUiaDeviceChoices>,
) -> Result<PersonalUiaProfilePolicy, Box<dyn std::error::Error>> {
    Ok(PersonalUiaProfilePolicy {
        owner_device: DeviceId::try_from_str("owner")?,
        membership_revision: 1,
        destinations: [("gateway".to_owned(), ContentDigest::of(b"approved"))].into(),
        device_choices,
    })
}

fn request(record: &PersonalUiaRecord) -> AssistantSettingsRequest {
    AssistantSettingsRequest {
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
    record.model_route = Some(route("first")?);
    let second = choice("other", Some("high"));
    record.profile_policy = Some(policy(Some(PersonalUiaDeviceChoices {
        approved_revision: record.config_revision,
        approved: vec![choice("first", None), second.clone()],
        selected: 0,
    }))?);
    let request = request(&record);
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

#[test]
fn view_without_a_menu_survives_revisions_but_not_a_new_binding()
-> Result<(), Box<dyn std::error::Error>> {
    let grant = NonZeroU64::MIN;
    let mut fixed = crate::uia_catalog::tests::test_record()?;
    fixed.model_route = Some(route("first")?);
    let mut following = fixed.clone();
    following.profile_policy = Some(policy(None)?);
    assert!(fixed.settings_scope()? != following.settings_scope()?);

    let menu = PersonalUiaDeviceChoices {
        approved_revision: fixed.config_revision,
        approved: vec![choice("first", None)],
        selected: 0,
    };
    for record in [&fixed, &following] {
        let scope = record.settings_scope()?;
        let paused = record.lifecycle_successor(LifecycleChange::Pause, NonZeroU64::MIN, None)?;
        let resumed = paused.lifecycle_successor(LifecycleChange::Resume, NonZeroU64::MIN, None)?;
        assert!(resumed.config_revision != record.config_revision);
        assert!(paused.settings_scope()? == scope);
        assert!(resumed.settings_scope()? == scope);

        let mut changed = record.clone();
        changed.definition.digest = ContentDigest::of(b"changed");
        assert!(changed.settings_scope()? != scope);
        let mut changed = record.clone();
        changed.canonical_session = harw_types::SessionId::try_from_str("foreign")?;
        assert!(changed.settings_scope()? != scope);
        let mut changed = record.clone();
        changed.profile_policy = Some(policy(Some(menu.clone()))?);
        assert!(changed.settings_scope()? != scope);

        // The longer lifetime never turns the view into a permission to change.
        let mut request = request(record);
        let (_, view) = record.prepare_settings(&request, grant)?;
        assert!(view.choices.is_empty());
        request.change = Some(AssistantSettingsChange {
            grant_revision: grant,
            choice: choice("other", None),
        });
        assert!(record.prepare_settings(&request, grant).is_err());
    }

    let mut rerouted = fixed.clone();
    rerouted.model_route = Some(route("other")?);
    assert!(rerouted.settings_scope()? != fixed.settings_scope()?);
    let mut followed = following.clone();
    followed.model_route = Some(route("other")?);
    followed.config_revision = followed.config_revision.checked_add(1).ok_or("revision")?;
    assert!(followed.settings_scope()? == following.settings_scope()?);

    let mut changed = following.clone();
    changed
        .profile_policy
        .as_mut()
        .ok_or("policy")?
        .destinations
        .insert("gateway".to_owned(), ContentDigest::of(b"changed"));
    assert!(changed.settings_scope()? != following.settings_scope()?);
    let mut changed = following.clone();
    changed
        .profile_policy
        .as_mut()
        .ok_or("policy")?
        .membership_revision = 2;
    assert!(changed.settings_scope()? != following.settings_scope()?);
    Ok(())
}

#[test]
fn menu_scope_keeps_its_stored_bytes() -> Result<(), Box<dyn std::error::Error>> {
    let mut record = crate::uia_catalog::tests::test_record()?;
    record.model_route = Some(route("first")?);
    record.profile_policy = Some(policy(Some(PersonalUiaDeviceChoices {
        approved_revision: record.config_revision,
        approved: vec![choice("first", None), choice("other", Some("high"))],
        selected: 0,
    }))?);
    // Stored permanent grants hold exactly this digest.
    let stored = ContentDigest::of(&serde_json::to_vec(&(
        "harw.personal-uia.device-settings/v1",
        &record.instance,
        &record.coordinator_node,
        record.coordinator_key,
        &record.definition,
        &record.canonical_session,
        record.route_authority(),
        None::<NonZeroU64>,
    ))?);
    assert!(record.settings_scope()? == stored);
    record.config_revision = record.config_revision.checked_add(1).ok_or("revision")?;
    assert!(record.settings_scope()? == stored);
    Ok(())
}
