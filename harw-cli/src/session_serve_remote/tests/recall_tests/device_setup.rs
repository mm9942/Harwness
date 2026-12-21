//! Device-specific setup is local and read-only, even before the first mount.

use super::*;
use crate::{
    personal_uia_provision::{device_list::inspect, provision_fixture},
    session_serve_remote::personal_uia::StoreSlot,
};

async fn list(home: &Path, device: &DeviceId) -> TestResult<Value> {
    Ok(serde_json::to_value(inspect(home, device).await?)?)
}

#[tokio::test]
async fn device_list_checks_the_exact_owner_slot_and_grant_without_mounting() -> TestResult {
    let root = tempfile::tempdir()?;
    let home = root.path().join("home");
    let profile = harw_home::profile_dir(&home, &harw_home::active_profile_name(&home))?;
    let remote = profile
        .join(crate::session_serve::STATE_DIR_NAME)
        .join("remote");
    private_dir(&remote)?;
    let gateway = wrapped_node("setup-gateway", 40)?;
    let phone = wrapped_node("setup-phone", 41)?;
    let peer = wrapped_node("setup-peer", 42)?;
    let outsider = wrapped_node("setup-outsider", 43)?;
    let tenant = TenantId::try_from_str("setup-tenant")?;
    let a = DeviceId::try_from_str("a")?;
    let b = DeviceId::try_from_str("b")?;
    let c = DeviceId::try_from_str("c")?;
    enroll_devices(
        &remote,
        &tenant,
        &[
            (&phone, a.clone(), OWNER, 1),
            (&peer, b.clone(), OWNER, 2),
            (&outsider, c.clone(), OTHER_OWNER, 3),
        ],
    )?;
    let _socket = persona::owner_socket(&home, &gateway)?;
    for (name, role) in [("fixture-uia", "user-interface"), ("worker", "worker")] {
        let agent = profile.join("agents").join(name);
        fs::create_dir_all(&agent)?;
        fs::write(
            agent.join("definition.toml"),
            format!(
                r#"schema = "harwness.agent/v1"
id = "harwness.agent.{name}@1"
version = "1.0.0"
role = "{role}"
specialization = "fixture"
name = "Studio"
description = "Private fixture text"
"#
            ),
        )?;
    }
    fs::write(
        profile.join("config.toml"),
        format!("active_uia_definition = {DEFINITION:?}\n"),
    )?;
    let state = remote.join(STORE);
    let initial = inspect(&home, &a).await?;
    assert!(initial.text().contains("provision-personal"));
    let initial = serde_json::to_value(initial)?;
    assert_eq!(
        initial["definitions"],
        json!([{
            "definition_id": DEFINITION, "display_name": "Studio",
            "selected_for_profile": true, "provisioned": false,
        }])
    );
    assert_eq!(initial["instances"], json!([]));
    assert!(!state.exists());
    assert!(
        list(&home, &DeviceId::try_from_str("unknown")?)
            .await
            .is_err()
    );

    let mut first = provision_fixture(&home, &a, DEFINITION).await?;
    let mut second = provision_fixture(&home, &a, DEFINITION).await?;
    let catalog = PersonalUiaCatalog::open(&state.join("catalog"))?;
    let next = NonZeroU64::new(2).ok_or("missing next revision")?;
    first.model_route = Some(PersonalUiaModelRoute {
        provider: ProviderId::try_from_str(PROVIDER)?,
        model: ModelId::try_from_str(MODEL)?,
    });
    first.config_revision = next;
    catalog.compare_and_set(Some(NonZeroU64::MIN), &first)?;
    second.config_revision = next;
    second.definition.revision = next;
    second.definition.digest = ContentDigest::of(b"different snapshot");
    catalog.compare_and_set(Some(NonZeroU64::MIN), &second)?;
    let slot = state.join(StoreSlot::Independent.relative_root(&second.instance)?);

    let registry = Arc::new(Registry::open(remote.clone())?);
    let member = registry.owner_provisioning_membership(&a)?;
    let grants = PersonalUiaGrantStore::from_maintenance_directory(
        open_private(&state.join("grants"))?,
        first.instance.clone(),
        gateway.id.clone(),
        first.coordinator_key,
        registry,
    )?;
    let until = Timestamp::now().checked_add(SignedDuration::from_secs(600))?;
    let revision = grants.grant(&member, None, until, &[AssistantCapability::Discover])?;
    let original = grants.administrative_state(&a)?;
    let report = inspect(&home, &a).await?;
    let text = report.text();
    assert!(text.contains("Verbindung ungeprüft") && text.contains("configure-personal-model"));
    let view = report.instance(&first.instance.instance_id)?;
    let detail_text = view.text();
    assert!(detail_text.contains("Modellbindung fest"));
    assert!(detail_text.contains(until.to_string().as_str()));
    assert!(detail_text.contains("Gespeicherte Rechte für Ansicht"));
    assert_eq!(
        serde_json::to_value(view)?,
        json!({
            "version": 1, "scope": "local_personal_uia_instance",
            "device": a, "runtime_verified": false,
            "instance_id": first.instance.instance_id, "definition_id": DEFINITION,
            "definition_current": true, "model_configured": true, "device_grant": "selection",
            "model_binding": "fixed", "config_revision": 2,
            "grant": { "revision": 1, "expires_at": until, "permissions": ["discover"] }
        })
    );
    let other = serde_json::to_value(report.instance(&second.instance.instance_id)?)?;
    assert_eq!(other["model_binding"], "unconfigured");
    assert_eq!(other["definition_current"], false);
    assert_eq!(other.get("grant"), Some(&Value::Null));
    assert!(
        report
            .instance(&AssistantInstanceId::parse("unknown")?)
            .is_err()
    );
    let report = serde_json::to_value(report)?;
    assert_eq!(report["runtime_verified"], false);
    assert_eq!(report["definitions"][0]["provisioned"], true);
    assert_eq!(
        report["instances"],
        json!([
            {
                "instance_id": first.instance.instance_id, "definition_id": DEFINITION,
                "definition_current": true, "model_configured": true, "device_grant": "selection"
            },
            {
                "instance_id": second.instance.instance_id, "definition_id": DEFINITION,
                "definition_current": false, "model_configured": false, "device_grant": "missing"
            }
        ])
    );
    for private in [
        OWNER,
        first.canonical_session.as_str(),
        MODEL,
        PROVIDER,
        "Private fixture text",
        "capabilities",
    ] {
        assert!(!report.to_string().contains(private));
        assert!(!text.contains(private));
        assert!(!detail_text.contains(private));
    }
    assert!(!detail_text.contains(second.instance.instance_id.as_str()));
    let peer_report = inspect(&home, &b).await?;
    let peer_view = serde_json::to_value(peer_report.instance(&first.instance.instance_id)?)?;
    assert_eq!(peer_view["device_grant"], "missing");
    assert_eq!(peer_view.get("grant"), Some(&Value::Null));
    assert_eq!(
        serde_json::to_value(peer_report)?["instances"][0]["device_grant"],
        "missing"
    );
    assert!(list(&home, &c).await.is_err());
    assert!(report.get("missing_catalog_instances").is_none());
    check_partial_catalog(&home, &state, &a, &c, [&first, &second], &report).await?;
    assert_eq!(grants.administrative_state(&a)?, original);
    assert!(grants.administrative_state(&b)?.is_none());
    assert!(fs::read_dir(slot.join("grants"))?.next().is_none());
    assert!(!remote.join("host").exists());
    assert!(fs::read_dir(state.join("transcripts"))?.next().is_none());
    assert!(fs::read_dir(slot.join("transcripts"))?.next().is_none());
    first.profile_policy = Some(harw_session_host::uia_catalog::PersonalUiaProfilePolicy {
        device_choices: None,
        owner_device: b,
        membership_revision: 2,
        destinations: [(
            PROVIDER.to_owned(),
            ContentDigest::of(b"private destination"),
        )]
        .into(),
    });
    first.config_revision = NonZeroU64::new(3).ok_or("missing policy revision")?;
    catalog.compare_and_set(Some(next), &first)?;
    let retired = grants.revoke(&a, revision)?;
    let revoked = inspect(&home, &a).await?;
    assert!(revoked.text().contains("grant-personal"));
    let view = revoked.instance(&first.instance.instance_id)?;
    assert!(view.text().contains("folgt dem Profil"));
    assert!(!view.text().contains("Gespeicherte Rechte"));
    let details = serde_json::to_value(view)?;
    assert_eq!(details["model_binding"], "follow_profile");
    assert_eq!(details["config_revision"], 3);
    assert_eq!(details["device_grant"], "revoked");
    assert_eq!(
        details["grant"],
        json!({"revision": retired, "expires_at": until, "permissions": []})
    );
    for private in [
        PROVIDER,
        MODEL,
        "owner_device",
        "destinations",
        "membership_revision",
    ] {
        assert!(!details.to_string().contains(private));
    }
    assert_eq!(
        serde_json::to_value(revoked)?["instances"][0]["device_grant"],
        "revoked"
    );
    Ok(())
}

async fn check_partial_catalog(
    home: &Path,
    state: &Path,
    device: &DeviceId,
    outsider: &DeviceId,
    [first, second]: [&PersonalUiaRecord; 2],
    complete: &Value,
) -> TestResult {
    let path = |record: &PersonalUiaRecord| -> TestResult<std::path::PathBuf> {
        let name = ContentDigest::of(&serde_json::to_vec(&record.instance)?);
        Ok(state.join("catalog").join(format!("{name}.json")))
    };
    let primary = path(first)?;
    let sibling = path(second)?;
    let original = fs::read(&primary)?;
    let additional = fs::read(&sibling)?;

    // The primary still has a real grant. A roster ID alone cannot report it.
    fs::remove_file(&primary)?;
    let partial = inspect(home, device).await?;
    assert!(partial.instance(&first.instance.instance_id).is_err());
    let exact = serde_json::to_value(partial.instance(&second.instance.instance_id)?)?;
    assert_eq!(exact["instance_id"], second.instance.instance_id.as_str());
    assert_eq!(exact.get("grant"), Some(&Value::Null));
    assert!(
        !exact
            .to_string()
            .contains(first.instance.instance_id.as_str())
    );
    let text = partial.text();
    assert!(
        text.contains("Katalogeintrag fehlt") && text.contains(first.instance.instance_id.as_str())
    );
    assert!(!text.contains("Freigabe für Auswahl"));
    let partial = serde_json::to_value(partial)?;
    assert_eq!(
        partial["missing_catalog_instances"],
        json!([first.instance.instance_id])
    );
    assert_eq!(partial["instances"], json!([complete["instances"][1]]));
    assert_eq!(partial["definitions"][0]["provisioned"], true);
    assert_eq!(
        partial["profile_has_capacity"],
        complete["profile_has_capacity"]
    );
    assert_eq!(partial["runtime_verified"], false);
    assert!(!primary.exists());
    assert!(list(home, outsider).await.is_err());

    fs::remove_file(&sibling)?;
    let missing = inspect(home, device).await?;
    let text = missing.text();
    assert!(!text.contains("provision-personal") && !text.contains("Keine Instanz eingerichtet"));
    let missing = serde_json::to_value(missing)?;
    assert_eq!(missing["instances"], json!([]));
    assert_eq!(
        missing["definitions"][0].get("provisioned"),
        Some(&Value::Null)
    );
    assert_eq!(
        missing["missing_catalog_instances"],
        json!([first.instance.instance_id, second.instance.instance_id])
    );
    assert!(!primary.exists() && !sibling.exists());

    fixture_key(&primary, &original)?;
    let one = list(home, device).await?;
    assert_eq!(one["instances"], json!([complete["instances"][0]]));
    assert_eq!(
        one["missing_catalog_instances"],
        json!([second.instance.instance_id])
    );

    // A malformed or misbound row still invalidates the entire report.
    fixture_key(&sibling, b"{")?;
    assert!(list(home, device).await.is_err());
    let mut wrong: Value = serde_json::from_slice(&additional)?;
    wrong["record"]["coordinator_key"] = serde_json::to_value([9_u8; 32])?;
    fs::write(&sibling, serde_json::to_vec(&wrong)?)?;
    assert!(list(home, device).await.is_err());
    fs::write(&sibling, additional)?;
    assert_eq!(&list(home, device).await?, complete);
    Ok(())
}
